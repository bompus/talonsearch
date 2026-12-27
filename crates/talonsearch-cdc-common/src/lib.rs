//! Shared TLS, URL parsing, atomic checkpoint persistence, and multi-table `TalonEngine`
//! bootstrap helpers used by both `talonsearch-pg-cdc` and `talonsearch-mysql-cdc`.

pub mod args;
pub mod followed;
pub mod net;
pub mod ops;
pub mod rows;

pub use crate::rows::{Column, ColumnKind, RowLayout, RowReader, TableMapping};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::{default_threads, TalonEngine};

/// Tables, each with the index it goes to. Tables with the same engine share one.
pub type TableEngines = Vec<(TableMapping, Arc<TalonEngine>)>;

/// Bounded default worker thread count for long-lived CDC daemons (`min(vCPUs, 2)`).
/// Keeps steady RSS low on multi-core hosts and small VPSs; pass `--threads N` to override.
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
                    "invalid --sslmode {s:?} (expected: disable, prefer, require, verify-ca, verify-full, no-verify)"
                ),
            )),
        }
    }
}

/// Connection options from a `postgres://`, `postgresql://`, `mysql://`, or `mariadb://` URL, or
/// from environment variables or flags. `None` where the source does not name one.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedDbUrl {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub database: Option<String>,
    pub ssl_mode: Option<SslMode>,
    pub ssl_root_cert: Option<PathBuf>,
    /// The servers after the first one, as in `host1:5432,host2`.
    pub others: Vec<(String, Option<u16>)>,
    /// `target_session_attrs`.
    pub session: Option<String>,
}

impl ParsedDbUrl {
    /// Fills in from `base` whatever `self` leaves out.
    #[must_use]
    pub fn or(self, base: Self) -> Self {
        Self {
            host: self.host.or(base.host),
            port: self.port.or(base.port),
            user: self.user.or(base.user),
            password: self.password.or(base.password),
            database: self.database.or(base.database),
            ssl_mode: self.ssl_mode.or(base.ssl_mode),
            ssl_root_cert: self.ssl_root_cert.or(base.ssl_root_cert),
            others: if self.others.is_empty() { base.others } else { self.others },
            session: self.session.or(base.session),
        }
    }
}

/// Reads connection options from the environment variables with these names.
pub fn db_env(
    [host, port, user, password, database, ssl_mode]: [&str; 6],
) -> io::Result<ParsedDbUrl> {
    Ok(ParsedDbUrl {
        host: env_value(host),
        port: match env_value(port) {
            Some(v) => Some(v.parse().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("invalid {port}: {v}"))
            })?),
            None => None,
        },
        user: env_value(user),
        password: env_value(password),
        database: env_value(database),
        ssl_mode: env_value(ssl_mode).map(|v| SslMode::parse(&v)).transpose()?,
        ssl_root_cert: None,
        ..ParsedDbUrl::default()
    })
}

/// The environment variable's value, or `None` when it is unset or empty.
pub fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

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

/// Reads `host`, `host:port` or `[address]:port`.
fn host_and_port(text: &str) -> io::Result<(String, Option<u16>)> {
    let in_brackets = text.strip_prefix('[').and_then(|s| s.split_once(']'));
    let (host, port) = if let Some((address, rest)) = in_brackets {
        (address.to_owned(), rest.strip_prefix(':').unwrap_or(""))
    } else {
        let (host, port) = text.rsplit_once(':').unwrap_or((text, ""));
        (percent_decode(host), port)
    };
    if port.is_empty() {
        return Ok((host, None));
    }
    let port = port.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid port in URL (percent-encode `/`, `@`, `,` and `:` in the password)",
        )
    })?;
    Ok((host, Some(port)))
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

    let (hostport, others) = hostport.split_once(',').unwrap_or((hostport, ""));
    for other in others.split(',').filter(|o| !o.is_empty()) {
        parsed.others.push(host_and_port(other)?);
    }
    if !hostport.is_empty() {
        let (host, port) = host_and_port(hostport)?;
        parsed.host = (!host.is_empty()).then_some(host);
        parsed.port = port;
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
            if k == "target_session_attrs" {
                parsed.session = Some(val);
            } else if sslmode_keys.contains(&k) {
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

/// Builds a pure-Rust `rustls` `ClientConfig` (ring provider, WebPKI roots + optional custom CA).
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
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(pem_path) = root_cert {
        let pem = fs::read_to_string(pem_path)?;
        for cert in parse_pem_certificates(&pem)? {
            roots.add(cert).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid CA cert in {}: {e}", pem_path.display()),
                )
            })?;
        }
    }
    Ok(Arc::new(builder.with_root_certificates(roots).with_no_client_auth()))
}

/// Refuses a `backfill_where` that is empty or could end the query it is put into.
pub fn validate_backfill_where(expr: &str) -> io::Result<()> {
    let trimmed = expr.trim();
    if trimmed.is_empty()
        || trimmed.contains(';')
        || trimmed.contains("--")
        || trimmed.contains("/*")
        || trimmed.contains("*/")
        || trimmed.contains('\0')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe or empty backfill_where expression: {expr:?}"),
        ));
    }
    Ok(())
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
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    talonsearch_core::sync_dir(parent.unwrap_or(Path::new(".")))
}

fn parse_json<T: serde::de::DeserializeOwned>(text: &str) -> io::Result<T> {
    serde_json::from_str(text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Opens the indexes named in a mapping file, which holds one `TableMapping` or an array of them.
/// Tables with the same index share it. `schema_path` is the schema for indexes that do not exist yet and
/// have none of their own.
pub fn open_mapping_file(
    bin_name: &str,
    base_dir: &Path,
    mapping_path: &Path,
    schema_path: Option<&Path>,
) -> io::Result<TableEngines> {
    let raw = fs::read_to_string(mapping_path)?;
    let mappings: Vec<TableMapping> =
        if raw.trim_start().starts_with('[') { parse_json(&raw)? } else { vec![parse_json(&raw)?] };
    let default_schema = match schema_path {
        Some(p) => parse_json(&fs::read_to_string(p)?)?,
        None => IndexSchema::default(),
    };
    fs::create_dir_all(base_dir)?;
    let mut opened_engines: HashMap<PathBuf, Arc<TalonEngine>> = HashMap::new();
    let mut table_engines = Vec::with_capacity(mappings.len());

    for m in mappings {
        let target_dir = match m.index_dir.as_deref() {
            Some(rel) if !rel.is_empty() => {
                let p = Path::new(rel);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    base_dir.join(p)
                }
            }
            _ => base_dir.to_path_buf(),
        };
        let eng = if let Some(existing) = opened_engines.get(&target_dir) {
            Arc::clone(existing)
        } else {
            let e = if target_dir.join("manifest.json").exists() {
                if schema_path.is_some() || m.index_schema.is_some() {
                    talonsearch_core::log!(
                        "{bin_name}: WARNING — schema config is ignored because index '{}' already exists",
                        target_dir.display()
                    );
                }
                Arc::new(TalonEngine::open(&target_dir)?)
            } else {
                let sc = m.index_schema.as_ref().unwrap_or(&default_schema).clone();
                Arc::new(TalonEngine::create_empty(&target_dir, sc)?)
            };
            opened_engines.insert(target_dir, Arc::clone(&e));
            e
        };
        table_engines.push((m, eng));
    }
    Ok(table_engines)
}

/// Connects to a database. A host name that does not resolve is reported as `HostUnreachable`, since
/// name lookups fail for a while when a network or its DNS server goes away.
pub fn connect_tcp(host: &str, port: u16) -> io::Result<TcpStream> {
    connect_within(host, port, None)
}

/// The same for at most the time `within` for each address of the host.
pub fn connect_within(host: &str, port: u16, within: Option<Duration>) -> io::Result<TcpStream> {
    let addrs = (host, port).to_socket_addrs().map_err(|e| {
        io::Error::new(io::ErrorKind::HostUnreachable, format!("cannot look up {host}: {e}"))
    })?;
    let addrs: Vec<_> = addrs.collect();
    let Some(within) = within else { return TcpStream::connect(&addrs[..]) };
    let mut last = io::Error::from(io::ErrorKind::HostUnreachable);
    for addr in &addrs {
        match TcpStream::connect_timeout(addr, within) {
            Err(e) => last = e,
            stream => return stream,
        }
    }
    Err(last)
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
    fn an_address_can_name_several_servers() {
        let parse = |url: &str| parse_db_url(url, &["pg://"], &["sslmode"], &[]);
        let u = parse("pg://u:p%2C@a:1,b,[::1]:3/d?target_session_attrs=prefer-standby").unwrap();
        assert_eq!((u.host.as_deref(), u.port), (Some("a"), Some(1)));
        assert_eq!(u.others, [("b".to_owned(), None), ("::1".to_owned(), Some(3))]);
        assert_eq!((u.password.as_deref(), u.database.as_deref()), (Some("p,"), Some("d")));
        assert_eq!(u.session.as_deref(), Some("prefer-standby"));
        let one = parse("pg://[::1]:3/d").unwrap();
        assert_eq!((one.host.as_deref(), one.port, one.others.len()), (Some("::1"), Some(3), 0));
        assert!(parse("pg://a:1,b:x/d").is_err() && parse("pg://a:p@ss:x/d").is_err());
    }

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

    #[test]
    fn a_backfill_condition_cannot_end_its_query() {
        assert!(validate_backfill_where("del = false").is_ok());
        for bad in ["", "   ", "a = 0; DROP TABLE x", "a = 0 --", "a /*", "a */ b", "a\0"] {
            assert!(validate_backfill_where(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn files_that_differ_in_extension_have_their_own_temporary_file() {
        let dir = std::env::temp_dir().join(format!("talon_atomic_{}", std::process::id()));
        // A folder in the way of the temporary file of `a.fill`.
        fs::create_dir_all(dir.join("a.fill.tmp")).unwrap();
        assert!(write_atomic_file(&dir.join("a.fill"), b"1").is_err());
        write_atomic_file(&dir.join("a.checkpoint"), b"2").unwrap();
        assert_eq!(fs::read(dir.join("a.checkpoint")).unwrap(), b"2");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_later_source_replaces_only_what_it_names() {
        let parse = |url| parse_db_url(url, &["db://"], &["sslmode"], &[]).unwrap();
        let conn = parse("db://a:pw@one:1/x?sslmode=require");
        let conn = parse("db://two").or(conn);
        assert_eq!(conn, parse("db://a:pw@two:1/x?sslmode=require"));
        // An empty password is still a password.
        let conn = parse("db://b:@:2/y?sslmode=disable").or(conn);
        assert_eq!(conn, parse("db://b:@two:2/y?sslmode=disable"));
    }
}
