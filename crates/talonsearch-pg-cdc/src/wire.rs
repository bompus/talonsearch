//! Synchronous PostgreSQL v3 wire-protocol client with TLS (`rustls`), `SCRAM-SHA-256`
//! authentication, snapshot-consistent `COPY ... TO STDOUT` initial backfill, and
//! `replication=database` logical streaming (`pgoutput` v1).

use crate::pgoutput::{format_lsn, parse_lsn};
use crate::{CdcProcessor, TableMapping};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme,
    StreamOwned,
};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use talonsearch_core::doc::DocInput;

const PG_EPOCH_UNIX_SECS: i64 = 946_684_800;
const PG_SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
const BACKFILL_SEGMENT_BATCH: usize = 65_536;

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

/// Parsed fields extracted from a `postgres://` / `postgresql://` connection URL.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedPgUrl {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub database: Option<String>,
    pub ssl_mode: Option<SslMode>,
    pub ssl_root_cert: Option<PathBuf>,
}

fn percent_decode(s: &str) -> String {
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

/// Parses a `postgres://` or `postgresql://` connection URI without external URL crates.
pub fn parse_pg_url(url: &str) -> io::Result<ParsedPgUrl> {
    let rest = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid PostgreSQL URL: expected postgres:// or postgresql:// scheme",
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

    let mut parsed = ParsedPgUrl::default();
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
                        format!("invalid port in URL: {port_s}"),
                    )
                })?);
            }
        } else if let Some((h, p)) = hostport.rsplit_once(':') {
            if !h.is_empty() {
                parsed.host = Some(percent_decode(h));
            }
            if !p.is_empty() {
                parsed.port = Some(p.parse::<u16>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("invalid port in URL: {p}"))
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
            match k {
                "sslmode" if !val.is_empty() => parsed.ssl_mode = Some(SslMode::parse(&val)?),
                "sslrootcert" if !val.is_empty() => parsed.ssl_root_cert = Some(PathBuf::from(val)),
                _ => {}
            }
        }
    }
    Ok(parsed)
}

/// Connection parameters for a PostgreSQL logical-replication stream.
#[derive(Debug, Clone)]
pub struct PgReplConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub database: String,
    pub slot: String,
    pub publication: String,
    pub ssl_mode: SslMode,
    pub ssl_root_cert: Option<PathBuf>,
    pub create_slot: bool,
    pub failover_slot: bool,
    pub backfill: bool,
    pub compact_every: Option<u64>,
    pub threads: usize,
    pub max_commits: Option<u64>,
    pub print_ready: bool,
    /// Maximum reconnect backoff in milliseconds on transient stream errors (default 30,000 ms).
    pub reconnect_max_ms: u64,
    /// Maximum reconnect attempts (`None` = unlimited bounded backoff, `Some(0)` = fail immediately).
    pub max_reconnects: Option<u32>,
}

enum PgTransport {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for PgTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for PgTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

struct PgStream(BufReader<PgTransport>);

impl PgStream {
    fn new(transport: PgTransport) -> Self {
        Self(BufReader::with_capacity(64 * 1024, transport))
    }
}

impl Read for PgStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for PgStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.get_mut().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.get_mut().flush()
    }
}

/// Validates a PostgreSQL identifier used in SQL/replication commands (`slot`, `publication`, table/column).
///
/// # Errors
/// Returns `InvalidInput` if empty, > 63 bytes, or outside ASCII alphanumeric and `_`.
pub fn validate_pg_ident(ident: &str, label: &str) -> io::Result<()> {
    if ident.is_empty()
        || ident.len() > 63
        || !ident.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid PostgreSQL {label}: {ident:?} (allowed: ASCII letters, digits, '_')"),
        ));
    }
    Ok(())
}

/// Encodes a PostgreSQL v3 `StartupMessage` (with optional `replication=database`).
#[must_use]
pub fn encode_startup_message(user: &str, database: &str, replication: bool) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196_608u32.to_be_bytes());
    let mut pairs = vec![("user", user), ("database", database)];
    if replication {
        pairs.push(("replication", "database"));
    }
    for (k, v) in pairs {
        body.extend_from_slice(k.as_bytes());
        body.push(0);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
    }
    body.push(0);
    let total_len = u32::try_from(body.len() + 4).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// Encodes a PostgreSQL `StandbyStatusUpdate` (`'r'`) wrapped in a `CopyData` (`'d'`) frame.
#[must_use]
pub fn encode_standby_status_update(
    written_lsn: u64,
    flushed_lsn: u64,
    applied_lsn: u64,
    client_time_pg_us: i64,
    reply_requested: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 4 + 34);
    out.push(b'd');
    out.extend_from_slice(&(4u32 + 34u32).to_be_bytes());
    out.push(b'r');
    out.extend_from_slice(&written_lsn.to_be_bytes());
    out.extend_from_slice(&flushed_lsn.to_be_bytes());
    out.extend_from_slice(&applied_lsn.to_be_bytes());
    out.extend_from_slice(&client_time_pg_us.to_be_bytes());
    out.push(u8::from(reply_requested));
    out
}

fn pg_now_micros() -> i64 {
    let unix_us = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_micros();
    let unix_i64 = i64::try_from(unix_us).unwrap_or(i64::MAX);
    unix_i64.saturating_sub(PG_EPOCH_UNIX_SECS.saturating_mul(1_000_000))
}

fn send_standby_ack(stream: &mut PgStream, written_lsn: u64, flushed_lsn: u64) -> io::Result<()> {
    let ack = encode_standby_status_update(
        written_lsn.max(flushed_lsn),
        flushed_lsn,
        flushed_lsn,
        pg_now_micros(),
        false,
    );
    stream.write_all(&ack)?;
    stream.flush()
}

const MAX_PG_FRAME_BYTES: usize = 256 * 1024 * 1024;

/// Reads a framed PostgreSQL backend message. If `allow_idle_timeout` is true, a `WouldBlock`/
/// `TimedOut` on byte 0 returns `Ok(None)` so the caller can send a keepalive safely; a timeout
/// *mid-frame* is always returned as an error to prevent permanent stream desynchronization.
fn read_pg_frame_opt(
    stream: &mut PgStream,
    allow_idle_timeout: bool,
) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut hdr = [0u8; 5];
    if allow_idle_timeout {
        loop {
            match stream.read(&mut hdr[..1]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "PostgreSQL connection closed",
                    ));
                }
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
        stream.read_exact(&mut hdr[1..])?;
    } else {
        stream.read_exact(&mut hdr)?;
    }
    let tag = hdr[0];
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if !(4..=MAX_PG_FRAME_BYTES).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid PostgreSQL frame length: {len}"),
        ));
    }
    let mut payload = vec![0u8; len - 4];
    stream.read_exact(&mut payload)?;
    Ok(Some((tag, payload)))
}

fn read_pg_frame(stream: &mut PgStream) -> io::Result<(u8, Vec<u8>)> {
    read_pg_frame_opt(stream, false)?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected empty PostgreSQL frame")
    })
}

fn write_pg_msg(stream: &mut PgStream, tag: u8, body: &[u8]) -> io::Result<()> {
    let len = u32::try_from(4 + body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "PostgreSQL message too long"))?;
    stream.write_all(&[tag])?;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn write_simple_query(stream: &mut PgStream, sql: &str) -> io::Result<()> {
    let mut body = Vec::with_capacity(sql.len() + 1);
    body.extend_from_slice(sql.as_bytes());
    body.push(0);
    write_pg_msg(stream, b'Q', &body)
}

fn parse_error_response(payload: &[u8]) -> (String, String) {
    let mut code = String::new();
    let mut message = String::new();
    let mut i = 0;
    while i < payload.len() {
        let field = payload[i];
        i += 1;
        if field == 0 {
            break;
        }
        let start = i;
        while i < payload.len() && payload[i] != 0 {
            i += 1;
        }
        let val = String::from_utf8_lossy(&payload[start..i]).into_owned();
        if i < payload.len() {
            i += 1;
        }
        match field {
            b'C' => code = val,
            b'M' => message = val,
            _ => {}
        }
    }
    (code, message)
}

fn parse_data_row(payload: &[u8]) -> Option<Vec<Option<String>>> {
    if payload.len() < 2 {
        return None;
    }
    let ncols = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    let mut cols = Vec::with_capacity(ncols);
    let mut c = 2usize;
    for _ in 0..ncols {
        if c + 4 > payload.len() {
            return None;
        }
        let len = i32::from_be_bytes(payload[c..c + 4].try_into().ok()?);
        c += 4;
        if len < 0 {
            cols.push(None);
        } else {
            let n = len as usize;
            if c + n > payload.len() {
                return None;
            }
            cols.push(Some(String::from_utf8_lossy(&payload[c..c + n]).into_owned()));
            c += n;
        }
    }
    Some(cols)
}

type PgRow = Vec<Option<String>>;
type PgQueryResult = (Vec<PgRow>, Option<(String, String)>);

fn wait_for_query_rows(stream: &mut PgStream) -> io::Result<PgQueryResult> {
    let mut rows = Vec::new();
    let mut err = None;
    loop {
        let (tag, payload) = read_pg_frame(stream)?;
        match tag {
            b'D' => {
                if let Some(r) = parse_data_row(&payload) {
                    rows.push(r);
                }
            }
            b'E' => err = Some(parse_error_response(&payload)),
            b'Z' => return Ok((rows, err)),
            _ => {}
        }
    }
}

// --- Pure-Rust SCRAM-SHA-256 (RFC 5802 / 7677) using sha2 ---

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        k_block[..32].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut salt_1 = Vec::with_capacity(salt.len() + 4);
    salt_1.extend_from_slice(salt);
    salt_1.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &salt_1);
    let mut acc = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for (a, b) in acc.iter_mut().zip(u.iter()) {
            *a ^= *b;
        }
    }
    acc
}

fn generate_client_nonce() -> io::Result<String> {
    let mut raw = [0u8; 18];
    getrandom::fill(&mut raw)
        .map_err(|e| io::Error::other(format!("OS CSPRNG failed for SCRAM nonce: {e}")))?;
    Ok(B64.encode(raw))
}

fn scram_sha256_auth(stream: &mut PgStream, password: &str, mechanisms: &[u8]) -> io::Result<()> {
    let has_scram = mechanisms.split(|&b| b == 0).any(|m| m == b"SCRAM-SHA-256");
    if !has_scram {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "server did not offer SCRAM-SHA-256 SASL mechanism",
        ));
    }

    let c_nonce = generate_client_nonce()?;
    let client_first_bare = format!("n=,r={c_nonce}");
    let client_first_msg = format!("n,,{client_first_bare}");

    // Send SASLInitialResponse ('p')
    let mech = b"SCRAM-SHA-256\0";
    let mut init_body = Vec::with_capacity(mech.len() + 4 + client_first_msg.len());
    init_body.extend_from_slice(mech);
    init_body.extend_from_slice(&(client_first_msg.len() as u32).to_be_bytes());
    init_body.extend_from_slice(client_first_msg.as_bytes());
    write_pg_msg(stream, b'p', &init_body)?;

    // Read AuthenticationSASLContinue (tag 'R', code 11)
    let (tag, payload) = read_pg_frame(stream)?;
    if tag == b'E' {
        let (c, m) = parse_error_response(&payload);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("SCRAM error ({c}): {m}"),
        ));
    }
    if tag != b'R'
        || payload.len() < 4
        || u32::from_be_bytes(payload[0..4].try_into().unwrap()) != 11
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected AuthenticationSASLContinue",
        ));
    }
    let server_first = std::str::from_utf8(&payload[4..])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 SCRAM challenge"))?;

    let mut r_val = None;
    let mut s_val = None;
    let mut i_val = None;
    for part in server_first.split(',') {
        if let Some(v) = part.strip_prefix("r=") {
            r_val = Some(v);
        } else if let Some(v) = part.strip_prefix("s=") {
            s_val = Some(v);
        } else if let Some(v) = part.strip_prefix("i=") {
            i_val = v.parse::<u32>().ok();
        }
    }
    let (Some(combined_nonce), Some(salt_b64), Some(iters)) = (r_val, s_val, i_val) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed SCRAM server-first-message",
        ));
    };
    if !combined_nonce.starts_with(&c_nonce) || iters == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "invalid SCRAM nonce/iterations",
        ));
    }
    let salt = B64
        .decode(salt_b64)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

    let salted_pw = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iters);
    let client_key = hmac_sha256(&salted_pw, b"Client Key");
    let stored_key: [u8; 32] = Sha256::digest(client_key).into();
    let server_key = hmac_sha256(&salted_pw, b"Server Key");

    let client_final_no_proof = format!("c=biws,r={combined_nonce}");
    let auth_msg = format!("{client_first_bare},{server_first},{client_final_no_proof}");
    let client_sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
    let mut proof = [0u8; 32];
    for idx in 0..32 {
        proof[idx] = client_key[idx] ^ client_sig[idx];
    }
    let expected_server_sig = B64.encode(hmac_sha256(&server_key, auth_msg.as_bytes()));
    let client_final = format!("{client_final_no_proof},p={}", B64.encode(proof));

    // Send SASLResponse ('p')
    write_pg_msg(stream, b'p', client_final.as_bytes())?;

    // Read AuthenticationSASLFinal (tag 'R', code 12) and verify server signature
    let (tag, payload) = read_pg_frame(stream)?;
    if tag == b'E' {
        let (c, m) = parse_error_response(&payload);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("SCRAM auth failed ({c}): {m}"),
        ));
    }
    if tag != b'R'
        || payload.len() < 4
        || u32::from_be_bytes(payload[0..4].try_into().unwrap()) != 12
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected AuthenticationSASLFinal"));
    }
    let server_final = std::str::from_utf8(&payload[4..])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 SCRAM server-final"))?;
    let server_sig = server_final.strip_prefix("v=").unwrap_or("");
    if server_sig != expected_server_sig {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "SCRAM-SHA-256 server signature verification failed",
        ));
    }
    Ok(())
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

fn parse_pem_certificates(pem_text: &str) -> io::Result<Vec<CertificateDer<'static>>> {
    let mut certs = Vec::new();
    let mut in_cert = false;
    let mut b64 = String::new();
    for line in pem_text.lines() {
        let trimmed = line.trim();
        if trimmed == "-----BEGIN CERTIFICATE-----" {
            in_cert = true;
            b64.clear();
        } else if trimmed == "-----END CERTIFICATE-----" && in_cert {
            let der = B64.decode(&b64).map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("invalid PEM cert base64: {e}"))
            })?;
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
            "no PEM CERTIFICATE blocks found in --sslrootcert file",
        ));
    }
    Ok(certs)
}

fn load_root_certs(root_cert_path: Option<&Path>) -> io::Result<RootCertStore> {
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(p) = root_cert_path {
        let pem = fs::read_to_string(p)?;
        for cert in parse_pem_certificates(&pem)? {
            roots.add(cert).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid CA cert in {}: {e}", p.display()),
                )
            })?;
        }
    }
    Ok(roots)
}

fn connect_pg(cfg: &PgReplConfig, replication: bool) -> io::Result<PgStream> {
    let tcp = TcpStream::connect(format!("{}:{}", cfg.host, cfg.port))?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(Duration::from_secs(30)))?;

    let mut stream = match cfg.ssl_mode {
        SslMode::Disable => PgStream::new(PgTransport::Plain(tcp)),
        SslMode::Prefer | SslMode::Require | SslMode::NoVerify => {
            let mut tcp = tcp;
            tcp.write_all(&PG_SSL_REQUEST)?;
            tcp.flush()?;
            let mut resp = [0u8; 1];
            tcp.read_exact(&mut resp)?;
            if resp[0] == b'S' {
                #[expect(
                    deprecated,
                    reason = "ring provider keeps cross-compilation free of CMake/C build toolchains"
                )]
                let provider = rustls::crypto::ring::default_provider();
                let builder = ClientConfig::builder_with_provider(Arc::new(provider))
                    .with_safe_default_protocol_versions()
                    .map_err(io::Error::other)?;
                let tls_cfg = if cfg.ssl_mode == SslMode::NoVerify {
                    builder
                        .dangerous()
                        .with_custom_certificate_verifier(Arc::new(NoCertVerifier))
                        .with_no_client_auth()
                } else {
                    let roots = load_root_certs(cfg.ssl_root_cert.as_deref())?;
                    builder.with_root_certificates(roots).with_no_client_auth()
                };
                let server_name = ServerName::try_from(cfg.host.clone()).map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("invalid TLS host: {e}"))
                })?;
                let conn = ClientConnection::new(Arc::new(tls_cfg), server_name)
                    .map_err(io::Error::other)?;
                PgStream::new(PgTransport::Tls(Box::new(StreamOwned::new(conn, tcp))))
            } else if matches!(cfg.ssl_mode, SslMode::Require | SslMode::NoVerify) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "PostgreSQL server rejected TLS",
                ));
            } else {
                PgStream::new(PgTransport::Plain(tcp))
            }
        }
    };

    let startup = encode_startup_message(&cfg.user, &cfg.database, replication);
    stream.write_all(&startup)?;
    stream.flush()?;

    loop {
        let (tag, payload) = read_pg_frame(&mut stream)?;
        match tag {
            b'R' => {
                if payload.len() < 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated Authentication message",
                    ));
                }
                let auth_code = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                match auth_code {
                    0 => {}
                    3 => {
                        let pw = cfg.password.as_deref().unwrap_or("");
                        let mut body = Vec::with_capacity(pw.len() + 1);
                        body.extend_from_slice(pw.as_bytes());
                        body.push(0);
                        write_pg_msg(&mut stream, b'p', &body)?;
                    }
                    10 => {
                        let pw = cfg.password.as_deref().unwrap_or("");
                        scram_sha256_auth(&mut stream, pw, &payload[4..])?;
                    }
                    other => {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!(
                                "unsupported PostgreSQL auth code {other} (supported: trust=0, cleartext=3, scram-sha-256=10)"
                            ),
                        ));
                    }
                }
            }
            b'E' => {
                let (code, msg) = parse_error_response(&payload);
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("PostgreSQL startup error ({code}): {msg}"),
                ));
            }
            b'Z' => return Ok(stream),
            _ => {}
        }
    }
}

/// Parses one RFC-4180 CSV line emitted by PostgreSQL `COPY ... TO STDOUT (FORMAT csv, NULL '\N')`.
pub fn parse_pg_csv_row(line: &str) -> Vec<Option<String>> {
    let s = line.trim_end_matches(['\r', '\n']);
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut cols = Vec::with_capacity(8);
    let mut i = 0usize;

    loop {
        if i < len && bytes[i] == b'"' {
            i += 1;
            let mut val = String::new();
            while i < len {
                if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        val.push('"');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    let start = i;
                    while i < len && bytes[i] != b'"' {
                        i += 1;
                    }
                    val.push_str(&s[start..i]);
                }
            }
            cols.push(Some(val));
            if i < len && bytes[i] == b',' {
                i += 1;
                continue;
            }
            break;
        }
        let start = i;
        while i < len && bytes[i] != b',' {
            i += 1;
        }
        let raw = &s[start..i];
        if raw == "\\N" {
            cols.push(None);
        } else {
            cols.push(Some(raw.to_owned()));
        }
        if i < len && bytes[i] == b',' {
            i += 1;
            continue;
        }
        break;
    }
    cols
}

fn validate_backfill_where(expr: &str) -> io::Result<()> {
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

fn build_backfill_copy_sql(m: &TableMapping) -> io::Result<(String, bool)> {
    validate_pg_ident(&m.schema, "schema")?;
    validate_pg_ident(&m.table, "table")?;
    validate_pg_ident(&m.id_col, "id_col")?;
    validate_pg_ident(&m.title_col, "title_col")?;

    let mut select_exprs = vec![format!("\"{}\"", m.id_col), format!("\"{}\"", m.title_col)];
    for (opt, label) in [
        (&m.code_col, "code_col"),
        (&m.body_col, "body_col"),
        (&m.tenant_id_col, "tenant_id_col"),
        (&m.category_col, "category_col"),
        (&m.status_col, "status_col"),
        (&m.year_col, "year_col"),
    ] {
        if let Some(col) = opt {
            validate_pg_ident(col, label)?;
            select_exprs.push(format!("\"{col}\""));
        } else {
            select_exprs.push("NULL".to_owned());
        }
    }

    let has_soft_delete = if let Some(ref sd_col) = m.soft_delete_col {
        validate_pg_ident(sd_col, "soft_delete_col")?;
        select_exprs.push(format!("\"{sd_col}\""));
        true
    } else {
        false
    };

    let where_clause = if let Some(ref expr) = m.backfill_where {
        validate_backfill_where(expr)?;
        format!(" WHERE ({})", expr.trim())
    } else {
        String::new()
    };

    let sql = format!(
        "COPY (SELECT {} FROM \"{}\".\"{}\"{}) TO STDOUT (FORMAT csv, HEADER false, NULL '\\N')",
        select_exprs.join(", "),
        m.schema,
        m.table,
        where_clause
    );
    Ok((sql, has_soft_delete))
}

fn build_create_slot_sql(slot: &str, failover: bool) -> String {
    if failover {
        format!("CREATE_REPLICATION_SLOT {slot} LOGICAL pgoutput (FAILOVER)")
    } else {
        format!("CREATE_REPLICATION_SLOT {slot} LOGICAL pgoutput")
    }
}

fn is_retryable_pg_sqlstate(code: &str) -> bool {
    code.starts_with("08")
        || matches!(code, "57P01" | "57P02" | "57P03" | "57P04" | "53300" | "40001")
}

fn is_retryable_stream_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::TimedOut
            | io::ErrorKind::Interrupted
            | io::ErrorKind::NotConnected
    ) {
        return true;
    }
    if matches!(
        err.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData | io::ErrorKind::AlreadyExists
    ) {
        return false;
    }
    let msg = err.to_string();
    if let Some(start) = msg.rfind('(') {
        if let Some(end) = msg[start + 1..].find(')') {
            let code = &msg[start + 1..start + 1 + end];
            if code.len() == 5 && code.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return is_retryable_pg_sqlstate(code);
            }
        }
    }
    false
}

fn next_backoff_ms(cur_ms: u64, max_ms: u64) -> u64 {
    let cap = max_ms.max(500);
    cur_ms.saturating_mul(2).min(cap)
}

fn backfill_table(
    sql_stream: &mut PgStream,
    m: &TableMapping,
    threads: usize,
    processor: &mut CdcProcessor,
) -> io::Result<u64> {
    let (copy_sql, has_soft_delete) = build_backfill_copy_sql(m)?;
    let sd_val = m.soft_delete_value.as_deref().unwrap_or("t");
    let target_engine =
        Arc::clone(processor.engine_for_table(&m.schema, &m.table).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("no TalonEngine registered for {}.{}", m.schema, m.table),
            )
        })?);
    write_simple_query(sql_stream, &copy_sql)?;

    // Stream directly into immutable sorted L1 segments (zero WAL write, zero L0 memtable, zero JSONL).
    // Buffer `CopyData` bytes across frames until a complete CSV record (outside quotes) ends at `\n`.
    let mut batch: Vec<DocInput> = Vec::with_capacity(BACKFILL_SEGMENT_BATCH);
    let mut row_buf: Vec<u8> = Vec::with_capacity(1024);
    let mut in_quotes = false;
    let mut loaded = 0u64;
    let mut row_num = 0u64;
    let mut err: Option<(String, String)> = None;

    let push_csv_record = |raw_row: &[u8],
                           batch: &mut Vec<DocInput>,
                           loaded: &mut u64,
                           row_num: &mut u64|
     -> io::Result<()> {
        if raw_row.is_empty() {
            return Ok(());
        }
        *row_num += 1;
        let line = std::str::from_utf8(raw_row).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("COPY backfill row {row_num} contains invalid UTF-8: {e}"),
            )
        })?;
        let mut cols = parse_pg_csv_row(line).into_iter();
        let expected_cols = if has_soft_delete { 9 } else { 8 };
        let next_s = |it: &mut std::vec::IntoIter<Option<String>>| -> io::Result<String> {
            it.next()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "COPY backfill row {row_num} has fewer than {expected_cols} columns"
                        ),
                    )
                })
                .map(Option::unwrap_or_default)
        };
        let id_str = next_s(&mut cols)?;
        let id = id_str.parse::<u64>().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "COPY backfill row {row_num} has non-u64 id {id_str:?} (UUID/string PKs are not supported)"
                ),
            )
        })?;
        let title = next_s(&mut cols)?;
        let code = next_s(&mut cols)?;
        let body = next_s(&mut cols)?;
        let tenant_raw = next_s(&mut cols)?;
        let tenant_id = if tenant_raw.is_empty() {
            0
        } else {
            tenant_raw.parse::<u32>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("COPY backfill row {row_num} has invalid u32 tenant_id {tenant_raw:?}"),
                )
            })?
        };
        let category = next_s(&mut cols)?;
        let status = next_s(&mut cols)?;
        let year_raw = next_s(&mut cols)?;
        let year = if year_raw.is_empty() {
            0
        } else {
            year_raw.parse::<u32>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("COPY backfill row {row_num} has invalid u32 year {year_raw:?}"),
                )
            })?
        };
        if has_soft_delete {
            let sd_raw = next_s(&mut cols)?;
            if sd_raw == sd_val {
                return Ok(());
            }
        }
        batch.push(DocInput { id, title, code, body, tenant_id, category, status, year });
        if batch.len() >= BACKFILL_SEGMENT_BATCH {
            let n = batch.len() as u64;
            target_engine.ingest_segment_from_docs(batch, threads)?;
            batch.clear();
            *loaded += n;
        }
        Ok(())
    };

    loop {
        let (tag, payload) = read_pg_frame(sql_stream)?;
        match tag {
            b'd' => {
                for &b in &payload {
                    if b == b'"' {
                        in_quotes = !in_quotes;
                    }
                    row_buf.push(b);
                    if b == b'\n' && !in_quotes {
                        push_csv_record(&row_buf, &mut batch, &mut loaded, &mut row_num)?;
                        row_buf.clear();
                    }
                }
            }
            b'c' => {
                if !row_buf.is_empty() {
                    push_csv_record(&row_buf, &mut batch, &mut loaded, &mut row_num)?;
                    row_buf.clear();
                }
            }
            b'E' => err = Some(parse_error_response(&payload)),
            b'Z' => break,
            _ => {}
        }
    }
    if let Some((c, msg)) = err {
        return Err(io::Error::other(format!("COPY backfill failed ({c}): {msg}")));
    }
    if !batch.is_empty() {
        let n = batch.len() as u64;
        target_engine.ingest_segment_from_docs(&batch, threads)?;
        loaded += n;
    }
    Ok(loaded)
}

fn run_snapshot_backfill(
    cfg: &PgReplConfig,
    snapshot_name: Option<&str>,
    consistent_lsn: Option<u64>,
    processor: &mut CdcProcessor,
) -> io::Result<u64> {
    if let Some(snap) = snapshot_name {
        if !snap.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsafe PostgreSQL snapshot id",
            ));
        }
    }
    let started = Instant::now();
    let mut sql_stream = connect_pg(cfg, false)?;
    write_simple_query(
        &mut sql_stream,
        "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY",
    )?;
    if let (_, Some((c, m))) = wait_for_query_rows(&mut sql_stream)? {
        return Err(io::Error::other(format!("BEGIN snapshot failed ({c}): {m}")));
    }
    if let Some(snap) = snapshot_name {
        write_simple_query(&mut sql_stream, &format!("SET TRANSACTION SNAPSHOT '{snap}'"))?;
        if let (_, Some((c, m))) = wait_for_query_rows(&mut sql_stream)? {
            return Err(io::Error::other(format!("SET TRANSACTION SNAPSHOT failed ({c}): {m}")));
        }
    }

    let mappings = processor.mappings().to_vec();
    let threads = cfg.threads.max(1);
    let mut total_loaded = 0u64;
    for m in &mappings {
        total_loaded += backfill_table(&mut sql_stream, m, threads, processor)?;
    }

    write_simple_query(&mut sql_stream, "COMMIT")?;
    let _ = wait_for_query_rows(&mut sql_stream)?;
    let _ = sql_stream.write_all(&[b'X', 0, 0, 0, 4]);
    let _ = sql_stream.flush();

    if total_loaded > 0 {
        processor.compact_all(threads)?;
        processor.stats.backfilled += total_loaded;
        eprintln!(
            "talonsearch-pg-cdc: backfilled {total_loaded} docs across {} engine(s) in {:.1} ms",
            processor.engines().len(),
            started.elapsed().as_secs_f64() * 1000.0,
        );
    }
    if let Some(lsn) = consistent_lsn {
        processor.record_checkpoint(lsn)?;
    }
    Ok(total_loaded)
}

/// Connects to PostgreSQL with TLS/SCRAM-SHA-256 support, optionally creates the logical
/// replication slot (with optional PG 17+ `FAILOVER`), runs a snapshot-consistent `COPY`
/// backfill, and streams `pgoutput` frames into `processor` with bounded reconnect backoff.
///
/// # Errors
/// Returns an `io::Error` if connection, TLS, authentication, slot creation, backfill,
/// replication streaming, or index updates fail permanently.
pub fn run_replication_stream(cfg: &PgReplConfig, processor: &mut CdcProcessor) -> io::Result<()> {
    validate_pg_ident(&cfg.slot, "slot")?;
    validate_pg_ident(&cfg.publication, "publication")?;

    let mut backfill_done = processor.last_lsn() > 0;
    let mut commits_total = 0u64;
    let mut backoff_ms = 500u64;
    let mut reconnects = 0u32;

    loop {
        let session_started = Instant::now();
        let commits_before = commits_total;
        match run_replication_session(cfg, processor, &mut backfill_done, &mut commits_total) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if !is_retryable_stream_error(&e) {
                    return Err(e);
                }
                if let Some(max_r) = cfg.max_reconnects {
                    if reconnects >= max_r {
                        return Err(e);
                    }
                }
                if commits_total > commits_before
                    || session_started.elapsed() >= Duration::from_secs(5)
                {
                    backoff_ms = 500;
                    reconnects = 0;
                }
                reconnects = reconnects.saturating_add(1);
                eprintln!(
                    "talonsearch-pg-cdc: transient stream disconnect ({e}); reconnecting in {backoff_ms} ms (attempt {reconnects})"
                );
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = next_backoff_ms(backoff_ms, cfg.reconnect_max_ms);
            }
        }
    }
}

fn run_replication_session(
    cfg: &PgReplConfig,
    processor: &mut CdcProcessor,
    backfill_done: &mut bool,
    commits_total: &mut u64,
) -> io::Result<()> {
    let mut stream = connect_pg(cfg, true)?;

    // 1. Optionally create logical replication slot (keeping exported snapshot alive for exact backfill).
    let mut ran_exact_backfill = false;
    if cfg.create_slot {
        let sql = build_create_slot_sql(&cfg.slot, cfg.failover_slot);
        write_simple_query(&mut stream, &sql)?;
        let (rows, err) = wait_for_query_rows(&mut stream)?;
        if let Some((code, msg)) = err {
            if code != "42710" {
                return Err(io::Error::other(format!(
                    "CREATE_REPLICATION_SLOT failed ({code}): {msg}"
                )));
            }
        } else if cfg.backfill && !*backfill_done && processor.last_lsn() == 0 {
            if let Some(row) = rows.first() {
                let raw_lsn = row.get(1).and_then(|o| o.as_deref()).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "CREATE_REPLICATION_SLOT returned no consistent_point LSN",
                    )
                })?;
                let consistent = parse_lsn(raw_lsn).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid consistent_point LSN '{raw_lsn}': {e}"),
                    )
                })?;
                if let Some(Some(snap_name)) = row.get(2) {
                    run_snapshot_backfill(cfg, Some(snap_name), Some(consistent), processor)?;
                    *backfill_done = true;
                    ran_exact_backfill = true;
                }
            }
        }
    }

    // Pre-created slot backfill (e.g. Patroni permanent failover slot): run REPEATABLE READ COPY
    // without skipping the slot's confirmed_flush_lsn so concurrent commits replay idempotently.
    if cfg.backfill && !*backfill_done && !ran_exact_backfill && processor.last_lsn() == 0 {
        run_snapshot_backfill(cfg, None, None, processor)?;
        *backfill_done = true;
    }

    // 2. Start streaming from persisted/backfilled checkpoint LSN (or 0/0 for pre-created slot)
    let start_lsn = format_lsn(processor.last_lsn());
    let start_sql = format!(
        "START_REPLICATION SLOT {} LOGICAL {} (proto_version '1', publication_names '{}')",
        cfg.slot, start_lsn, cfg.publication
    );
    write_simple_query(&mut stream, &start_sql)?;

    loop {
        let (tag, payload) = read_pg_frame(&mut stream)?;
        match tag {
            b'W' => break,
            b'E' => {
                let (code, msg) = parse_error_response(&payload);
                return Err(io::Error::other(format!("START_REPLICATION failed ({code}): {msg}")));
            }
            _ => {}
        }
    }

    eprintln!(
        "talonsearch-pg-cdc: streaming {}:{} db={} slot={} pub={} from lsn={start_lsn}",
        cfg.host, cfg.port, cfg.database, cfg.slot, cfg.publication
    );
    if cfg.print_ready {
        println!("READY lsn={start_lsn} backfilled={}", processor.stats.backfilled);
        let _ = io::stdout().flush();
    }

    // 3. Consume CopyData ('d') XLogData + PrimaryKeepalive loop
    let mut written_lsn = processor.last_lsn();

    loop {
        let Some((tag, payload)) = read_pg_frame_opt(&mut stream, true)? else {
            send_standby_ack(&mut stream, written_lsn, processor.last_lsn())?;
            continue;
        };

        match tag {
            b'd' => {
                if payload.is_empty() {
                    continue;
                }
                match payload[0] {
                    b'w' => {
                        if payload.len() < 25 {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "truncated XLogData payload",
                            ));
                        }
                        let wal_start =
                            u64::from_be_bytes(payload[1..9].try_into().expect("8-byte slice"));
                        let wal_end =
                            u64::from_be_bytes(payload[9..17].try_into().expect("8-byte slice"));
                        written_lsn = written_lsn.max(wal_start).max(wal_end);
                        let prev_commits = processor.stats.commits;
                        processor.apply_raw_message(&payload[25..])?;
                        if processor.stats.commits > prev_commits {
                            *commits_total += processor.stats.commits - prev_commits;
                            if let Some(every) = cfg.compact_every {
                                if every > 0 && (*commits_total).is_multiple_of(every) {
                                    processor.compact_all_tiered(cfg.threads.max(1))?;
                                }
                            }
                            send_standby_ack(&mut stream, written_lsn, processor.last_lsn())?;
                            if let Some(max_c) = cfg.max_commits {
                                if *commits_total >= max_c {
                                    stream.write_all(&[b'c', 0, 0, 0, 4, b'X', 0, 0, 0, 4])?;
                                    stream.flush()?;
                                    return Ok(());
                                }
                            }
                        }
                    }
                    b'k' => {
                        if payload.len() < 18 {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "truncated PrimaryKeepalive payload",
                            ));
                        }
                        let wal_end =
                            u64::from_be_bytes(payload[1..9].try_into().expect("8-byte slice"));
                        // When no transaction is open and no ops are buffered, advance the durable
                        // checkpoint to `wal_end` so PostgreSQL can recycle WAL even while mapped
                        // tables are idle on a busy primary.
                        if processor.is_idle() && wal_end > processor.last_lsn() {
                            processor.record_checkpoint(wal_end)?;
                        }
                        written_lsn = written_lsn.max(processor.last_lsn());
                        if payload[17] != 0 {
                            send_standby_ack(&mut stream, written_lsn, processor.last_lsn())?;
                        }
                    }
                    _ => {}
                }
            }
            b'c' => return Ok(()),
            b'E' => {
                let (code, msg) = parse_error_response(&payload);
                return Err(io::Error::other(format!("PostgreSQL stream error ({code}): {msg}")));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_encoding_scram_csv_and_ident_validation() {
        assert!(validate_pg_ident("talon_slot_1", "slot").is_ok());
        assert!(validate_pg_ident("bad;drop", "slot").is_err());
        assert!(validate_pg_ident("", "slot").is_err());

        // G3: PG 17+ FAILOVER slot SQL + retry classification + backoff cap
        assert_eq!(
            build_create_slot_sql("cms_slot", false),
            "CREATE_REPLICATION_SLOT cms_slot LOGICAL pgoutput"
        );
        assert_eq!(
            build_create_slot_sql("cms_slot", true),
            "CREATE_REPLICATION_SLOT cms_slot LOGICAL pgoutput (FAILOVER)"
        );
        assert!(is_retryable_stream_error(&io::Error::new(io::ErrorKind::UnexpectedEof, "eof")));
        assert!(is_retryable_stream_error(&io::Error::other(
            "PostgreSQL stream error (57P01): terminating connection"
        )));
        assert!(!is_retryable_stream_error(&io::Error::other(
            "START_REPLICATION failed (28P01): password auth failed"
        )));
        assert!(!is_retryable_stream_error(&io::Error::new(io::ErrorKind::InvalidInput, "bad")));
        assert_eq!(next_backoff_ms(500, 30_000), 1_000);
        assert_eq!(next_backoff_ms(20_000, 30_000), 30_000);

        // G2: backfill_where + soft_delete_col COPY SQL generation & validation
        let sample_map = TableMapping {
            schema: "public".into(),
            table: "pages".into(),
            id_col: "id".into(),
            title_col: "title".into(),
            code_col: Some("full_path".into()),
            body_col: None,
            tenant_id_col: None,
            category_col: Some("kind".into()),
            status_col: None,
            year_col: None,
            index_dir: Some("pages".into()),
            index_schema: None,
            backfill_where: Some("del = false".into()),
            soft_delete_col: Some("del".into()),
            soft_delete_value: Some("t".into()),
        };
        let (copy_sql, has_sd) = build_backfill_copy_sql(&sample_map).unwrap();
        assert!(has_sd);
        assert!(copy_sql.contains("\"del\""));
        assert!(copy_sql.contains("WHERE (del = false)"));
        assert!(validate_backfill_where("del = false; DROP TABLE pages").is_err());
        assert!(validate_backfill_where("   ").is_err());

        let msg = encode_startup_message("postgres", "app", true);
        let len = u32::from_be_bytes([msg[0], msg[1], msg[2], msg[3]]) as usize;
        assert_eq!(len, msg.len());
        assert_eq!(u32::from_be_bytes([msg[4], msg[5], msg[6], msg[7]]), 196_608);

        let ack = encode_standby_status_update(0x100, 0x90, 0x90, 42, false);
        assert_eq!(ack[0], b'd');
        assert_eq!(ack[5], b'r');
        assert_eq!(ack.len(), 39);

        // RFC 7677 SCRAM-SHA-256 test vector check (PBKDF2-HMAC-SHA256)
        let salt = B64.decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let dk = pbkdf2_hmac_sha256(b"pencil", &salt, 4096);
        let client_key = hmac_sha256(&dk, b"Client Key");
        let stored_key: [u8; 32] = Sha256::digest(client_key).into();
        let auth_msg = "n=user,r=rOprNGfwEbeRWgbNEkqO,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096,c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let client_sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
        let mut proof = [0u8; 32];
        for i in 0..32 {
            proof[i] = client_key[i] ^ client_sig[i];
        }
        assert_eq!(B64.encode(proof), "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=");

        // PostgreSQL CSV parser handles quotes, escaped quotes, commas, and \N NULLs
        let row = parse_pg_csv_row("42,\"Title, \"\"Quoted\"\"\",\\N,body,7,law,active,2026\n");
        assert_eq!(row[0].as_deref(), Some("42"));
        assert_eq!(row[1].as_deref(), Some("Title, \"Quoted\""));
        assert_eq!(row[2], None);
        assert_eq!(row[7].as_deref(), Some("2026"));

        // Connection URL parsing
        let u = parse_pg_url(
            "postgresql://alice:p%40ss@db.example.com:6432/prod?sslmode=require&sslrootcert=/etc/ca.pem",
        )
        .unwrap();
        assert_eq!(u.user.as_deref(), Some("alice"));
        assert_eq!(u.password.as_deref(), Some("p@ss"));
        assert_eq!(u.host.as_deref(), Some("db.example.com"));
        assert_eq!(u.port, Some(6432));
        assert_eq!(u.database.as_deref(), Some("prod"));
        assert_eq!(u.ssl_mode, Some(SslMode::Require));
        assert_eq!(u.ssl_root_cert.as_deref(), Some(Path::new("/etc/ca.pem")));
    }
}
