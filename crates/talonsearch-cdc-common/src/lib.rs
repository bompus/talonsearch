//! What following PostgreSQL and MySQL has in common: addresses, TLS, saved files, rows and writes.

#![forbid(unsafe_code)]

pub mod followed;
pub mod net;
pub mod ops;
pub mod rows;

pub use crate::rows::{
    Column, ColumnKind, ColumnPredicate, DecimalLiteral, PredicateValue, RowLayout, RowPredicate,
    RowReader, SkippedRows, TableMapping,
};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::fs;
use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use talonsearch_core::own_file::create_anew;
use talonsearch_core::{default_threads, TalonEngine};
use zeroize::{Zeroize as _, ZeroizeOnDrop};

/// Tables, each with the index it goes to.
pub type TableEngines = Vec<(TableMapping, Arc<TalonEngine>)>;

/// The threads that merge the files of an index while it follows a database. Few, as this goes on all the time.
pub fn default_cdc_threads() -> usize {
    default_threads().clamp(1, 2)
}

/// TLS verification mode shared by PostgreSQL and MySQL/MariaDB CDC connectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SslMode {
    Disable,
    #[default]
    Prefer,
    Require,
    /// Encrypt TLS without verifying the server certificate (explicit opt-in for self-signed dev servers).
    NoVerify,
}

impl SslMode {
    pub fn parse(s: &str) -> io::Result<Self> {
        match s {
            "disable" => Ok(Self::Disable),
            "prefer" => Ok(Self::Prefer),
            "require" | "verify-ca" | "verify-full" => Ok(Self::Require),
            "no-verify" => Ok(Self::NoVerify),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "invalid sslmode {s:?} (expected: disable, prefer, require, verify-ca, verify-full, no-verify)"
                ),
            )),
        }
    }
}

/// Connection options from a `postgres://`, `postgresql://`, `mysql://`, or `mariadb://` URL.
/// `None` where it does not name one.
#[derive(Default, PartialEq, Eq)]
pub struct ParsedDbUrl {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub database: Option<String>,
    pub ssl_mode: Option<SslMode>,
    pub ssl_root_cert: Option<PathBuf>,
}

/// Redacts an optional password for `fmt::Debug` output.
pub fn redact_password(password: &Option<String>) -> Option<&'static str> {
    password.as_ref().map(|_| "[REDACTED]")
}

impl std::fmt::Debug for ParsedDbUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedDbUrl")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &redact_password(&self.password))
            .field("database", &self.database)
            .field("ssl_mode", &self.ssl_mode)
            .field("ssl_root_cert", &self.ssl_root_cert)
            .finish()
    }
}

impl Drop for ParsedDbUrl {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

impl ZeroizeOnDrop for ParsedDbUrl {}

/// Decodes `%XX` percent-encoded sequences in a URL component.
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a database connection URL matching one of `schemes` (e.g. `&["postgres://", "postgresql://"]`).
pub fn parse_db_url(
    url: &str,
    schemes: &[&str],
    sslmode_keys: &[&str],
    rootcert_keys: &[&str],
) -> io::Result<ParsedDbUrl> {
    let rest = schemes.iter().find_map(|prefix| url.strip_prefix(prefix)).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid database URL: expected one of {}", schemes.join(", ")),
        )
    })?;

    let (before_query, query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    let (authority, path) = match before_query.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (before_query, None),
    };
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };

    let mut parsed = ParsedDbUrl::default();
    if let Some(ui) = userinfo {
        match ui.split_once(':') {
            Some((u, p)) => {
                if !u.is_empty() {
                    parsed.user = Some(percent_decode(u));
                }
                parsed.password = Some(percent_decode(p));
            }
            None => {
                if !ui.is_empty() {
                    parsed.user = Some(percent_decode(ui));
                }
            }
        }
    }

    let is_kind = |pair: &str| pair.starts_with("target_session_attrs=");
    if hostport.contains(',') || query.is_some_and(|q| q.split('&').any(is_kind)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a database url names one server, without target_session_attrs. For several, put a proxy such as HAProxy in front, which always leads to the right one",
        ));
    }
    if !hostport.is_empty() {
        if let Some(bracket_end) = hostport.strip_prefix('[').and_then(|s| s.find(']')) {
            parsed.host = Some(hostport[1..=bracket_end].to_owned());
            if let Some(port_s) = hostport[bracket_end + 2..].strip_prefix(':') {
                parsed.port = Some(port_s.parse::<u16>().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid port in URL (percent-encode `/`, `@` and `:` in the password)",
                    )
                })?);
            }
        } else if let Some((h, p)) = hostport.rsplit_once(':') {
            if !h.is_empty() {
                parsed.host = Some(percent_decode(h));
            }
            if !p.is_empty() {
                parsed.port = Some(p.parse::<u16>().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid port in URL (percent-encode `/`, `@` and `:` in the password)",
                    )
                })?);
            }
        } else {
            parsed.host = Some(percent_decode(hostport));
        }
    }

    if let Some(db) = path {
        let db = db.trim_matches('/');
        if !db.is_empty() {
            parsed.database = Some(percent_decode(db));
        }
    }

    if let Some(q) = query {
        for pair in q.split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            let val = percent_decode(v);
            if val.is_empty() {
                continue;
            }
            if sslmode_keys.contains(&k) {
                parsed.ssl_mode = Some(SslMode::parse(&val)?);
            } else if rootcert_keys.contains(&k) {
                parsed.ssl_root_cert = Some(PathBuf::from(val));
            }
        }
    }
    Ok(parsed)
}

#[derive(Debug)]
struct NoCertVerifier;

impl ServerCertVerifier for NoCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
        ]
    }
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for part in bytes.chunks(3) {
        let bits =
            part.iter().fold(0u32, |bits, &b| bits << 8 | u32::from(b)) << (8 * (3 - part.len()));
        for i in 0..4 {
            let at = (bits >> (18 - 6 * i)) as usize & 63;
            out.push(if i <= part.len() { char::from(BASE64[at]) } else { '=' });
        }
    }
    out
}

/// Skips white space, and `=` wherever it is.
pub fn decode_base64(input: &str) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &b in input.as_bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid base64"));
            }
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

/// Parses one or more `BEGIN CERTIFICATE` PEM blocks into `CertificateDer` entries.
pub fn parse_pem_certificates(pem_text: &str) -> io::Result<Vec<CertificateDer<'static>>> {
    let mut certs = Vec::new();
    let mut in_cert = false;
    let mut b64 = String::new();
    for line in pem_text.lines() {
        let trimmed = line.trim();
        if trimmed == "-----BEGIN CERTIFICATE-----" {
            in_cert = true;
            b64.clear();
        } else if trimmed == "-----END CERTIFICATE-----" && in_cert {
            let der = decode_base64(&b64)?;
            certs.push(CertificateDer::from(der));
            in_cert = false;
            b64.clear();
        } else if in_cert {
            b64.push_str(trimmed);
        }
    }
    if certs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no PEM CERTIFICATE blocks found in the file with root certificates",
        ));
    }
    Ok(certs)
}

/// Builds a pure-Rust `rustls` `ClientConfig` (ring provider). The certificate must come from an authority in
/// `root_cert`, or without that file from one of the public ones.
#[expect(deprecated, reason = "ring provider keeps pure-Rust build without aws-lc-sys")]
pub fn build_tls_config(
    ssl_mode: SslMode,
    root_cert: Option<&Path>,
) -> io::Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::other(e.to_string()))?;
    if ssl_mode == SslMode::NoVerify {
        let cfg = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertVerifier))
            .with_no_client_auth();
        return Ok(Arc::new(cfg));
    }
    Ok(Arc::new(builder.with_root_certificates(trusted(root_cert)?).with_no_client_auth()))
}

/// The public authorities, or only those in the file, as with `psql` and `mysql`.
fn trusted(root_cert: Option<&Path>) -> io::Result<RootCertStore> {
    let Some(pem_path) = root_cert else {
        return Ok(RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()));
    };
    let mut roots = RootCertStore::empty();
    for cert in parse_pem_certificates(&fs::read_to_string(pem_path)?)? {
        roots.add(cert).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid CA cert in {}: {e}", pem_path.display()),
            )
        })?;
    }
    Ok(roots)
}

/// Puts `bytes` in the place of a file in one step, which a power loss does not undo. After an error,
/// the next call writes a new file, so it does not rely on what a failed sync has left.
pub fn write_atomic_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    // Added to the whole name: `a.fill` and `a.checkpoint` may be written at the same time.
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    {
        let mut f = create_anew(Path::new(&tmp))?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    talonsearch_core::sync_dir(parent.unwrap_or(Path::new(".")))
}

/// Connects to a database. A host name that does not resolve is reported as `HostUnreachable`, since
/// name lookups fail for a while when a network or its DNS server goes away.
pub fn connect_tcp(host: &str, port: u16) -> io::Result<TcpStream> {
    let addrs = (host, port).to_socket_addrs().map_err(|e| {
        io::Error::new(io::ErrorKind::HostUnreachable, format!("cannot look up {host}: {e}"))
    })?;
    TcpStream::connect(&addrs.collect::<Vec<_>>()[..])
}

/// `true` when the network or the server went away, which waiting may fix.
pub fn is_connection_error(err: &io::Error) -> bool {
    use io::ErrorKind as K;
    matches!(
        err.kind(),
        K::UnexpectedEof
            | K::ConnectionReset
            | K::ConnectionAborted
            | K::ConnectionRefused
            | K::BrokenPipe
            | K::TimedOut
            // What a read that hits its timeout returns on Unix.
            | K::WouldBlock
            | K::Interrupted
            | K::NotConnected
            | K::HostUnreachable
            | K::NetworkUnreachable
            | K::NetworkDown
            | K::AddrNotAvailable
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_has_the_values_of_its_standard() {
        // RFC 4648, section 10, and both signs that are not letters or digits.
        for (raw, text) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
            (b"\xfb\xff\xfe", "+//+"),
        ] {
            assert_eq!(encode_base64(raw), text);
            assert_eq!(decode_base64(text).unwrap(), raw);
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(decode_base64(&encode_base64(&all)).unwrap(), all);
        assert!(decode_base64("Zm9v-").is_err());
    }

    /// Of an authority made for this test, whose key was not kept.
    const OWN_AUTHORITY: &str = "-----BEGIN CERTIFICATE-----\n\
        MIIBezCCASGgAwIBAgIUYX7MdTcnt8cDK+K9bZYFyv7rUhswCgYIKoZIzj0EAwIw\n\
        EjEQMA4GA1UEAwwHVGVzdCBDQTAgFw0yNjEyMjgxOTU5MDlaGA8yMTI2MTIwNDE5\n\
        NTkwOVowEjEQMA4GA1UEAwwHVGVzdCBDQTBZMBMGByqGSM49AgEGCCqGSM49AwEH\n\
        A0IABHI3GKhqugUDrR9Cl/UrQIrys/l0RhQ8AWL4/AS/s3J9EQpjMD+zNvIJlgDE\n\
        EBdkLPMyqvhQNJhRL/BEH+67zZejUzBRMB0GA1UdDgQWBBT01VO1TpFDxorflWSb\n\
        45ZZ283jqTAfBgNVHSMEGDAWgBT01VO1TpFDxorflWSb45ZZ283jqTAPBgNVHRMB\n\
        Af8EBTADAQH/MAoGCCqGSM49BAMCA0gAMEUCIAvxFIYSTKa/NpvdUQghXam9bK50\n\
        jCnvMvoWrkFik6mxAiEAvtPi/bcnuNAO+7qnCmvTdke+QADF2tYK+hnmUx0Rs6k=\n\
        -----END CERTIFICATE-----\n";

    #[test]
    fn an_own_authority_takes_the_place_of_the_public_ones() {
        let file = std::env::temp_dir().join(format!("talon_authority_{}", std::process::id()));
        fs::write(&file, OWN_AUTHORITY).unwrap();
        assert_eq!(trusted(Some(&file)).unwrap().len(), 1);
        assert_eq!(trusted(None).unwrap().len(), webpki_roots::TLS_SERVER_ROOTS.len());
        fs::remove_file(&file).unwrap();
    }

    #[test]
    fn files_that_differ_in_extension_have_their_own_temporary_file() {
        let dir = std::env::temp_dir().join(format!("talon_atomic_{}", std::process::id()));
        // A folder in the way of the temporary file of `a.fill`.
        fs::create_dir_all(dir.join("a.fill.tmp")).unwrap();
        assert!(write_atomic_file(&dir.join("a.fill"), b"1").is_err());
        write_atomic_file(&dir.join("a.checkpoint"), b"2").unwrap();
        assert_eq!(fs::read(dir.join("a.checkpoint")).unwrap(), b"2");
        #[cfg(unix)]
        {
            // A folder of someone else can have links in it.
            fs::write(dir.join("theirs"), b"3").unwrap();
            std::os::unix::fs::symlink("theirs", dir.join("b.checkpoint.tmp")).unwrap();
            write_atomic_file(&dir.join("b.checkpoint"), b"4").unwrap();
            assert_eq!(fs::read(dir.join("theirs")).unwrap(), b"3");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parsed_db_url_redacts_password_in_debug_and_zeroizes_on_drop() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<ParsedDbUrl>();

        let secret = "s3cr3t-db-p@ssw0rd";
        let parsed = parse_db_url(
            &format!("postgres://alice:{secret}@db.example.com:5432/app"),
            &["postgres://"],
            &["sslmode"],
            &["sslrootcert"],
        )
        .unwrap();
        let debug = format!("{parsed:?}");
        assert!(!debug.contains(secret), "debug output leaked password: {debug}");
        assert!(debug.contains("[REDACTED]"), "debug output missing redaction marker: {debug}");

        let no_pw = ParsedDbUrl::default();
        let no_pw_debug = format!("{no_pw:?}");
        assert!(no_pw_debug.contains("password: None"), "{no_pw_debug}");
        assert!(!no_pw_debug.contains("[REDACTED]"), "{no_pw_debug}");
    }
}
