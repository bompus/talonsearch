//! Shared TLS, URL parsing, atomic checkpoint persistence, and multi-table `TalonEngine`
//! bootstrap helpers used by both `talonsearch-pg-cdc` and `talonsearch-mysql-cdc`.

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
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::{default_threads, TalonEngine};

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

/// Parses an optional `--flag[=true|false|1|0]` CLI boolean value.
pub fn parse_bool_flag(inline_val: Option<&str>, flag_name: &str) -> bool {
    match inline_val {
        None => true,
        Some(v) if v.eq_ignore_ascii_case("true") || v == "1" => true,
        Some(v) if v.eq_ignore_ascii_case("false") || v == "0" => false,
        Some(other) => {
            eprintln!("invalid boolean value for {flag_name}: {other}");
            std::process::exit(2);
        }
    }
}

/// The flags of a command line, read one at a time as `--flag value` or `--flag=value`. A value that
/// is missing or malformed ends the program with status 2.
#[derive(Debug)]
pub struct Flags {
    args: std::vec::IntoIter<String>,
    flag: String,
    inline: Option<String>,
}

impl Flags {
    /// `args` starts after the program's name.
    pub fn new(args: Vec<String>) -> Self {
        Self { args: args.into_iter(), flag: String::new(), inline: None }
    }

    /// Moves to the next flag and returns its name.
    pub fn next_flag(&mut self) -> Option<String> {
        let arg = self.args.next()?;
        (self.flag, self.inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
            None => (arg, None),
        };
        Some(self.flag.clone())
    }

    /// The current flag's value.
    pub fn value(&mut self) -> String {
        self.inline.take().or_else(|| self.args.next()).unwrap_or_else(|| {
            eprintln!("missing value for {}", self.flag);
            std::process::exit(2);
        })
    }

    /// The current flag's value as a number.
    pub fn number<T: std::str::FromStr>(&mut self) -> T {
        let v = self.value();
        v.parse().unwrap_or_else(|_| {
            eprintln!("invalid {}: {v}", self.flag);
            std::process::exit(2);
        })
    }

    /// Whether the current flag is on; see `parse_bool_flag`.
    pub fn is_on(&self) -> bool {
        parse_bool_flag(self.inline.as_deref(), &self.flag)
    }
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

fn decode_base64_pem(input: &str) -> io::Result<Vec<u8>> {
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
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid base64 byte in PEM certificate",
                ));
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
            let der = decode_base64_pem(&b64)?;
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

/// Persists `bytes` atomically (`write` -> `sync_all` -> `rename` -> parent dir `sync_all`).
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
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }
    }
    Ok(())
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
) -> io::Result<Vec<(TableMapping, Arc<TalonEngine>)>> {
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
                    eprintln!(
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
