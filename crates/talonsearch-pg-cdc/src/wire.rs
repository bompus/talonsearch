//! Synchronous PostgreSQL v3 wire-protocol client with TLS (`rustls`), `SCRAM-SHA-256`
//! authentication, snapshot-consistent `COPY ... TO STDOUT` initial backfill, and
//! `replication=database` logical streaming (`pgoutput` v1).

use crate::pgoutput::{format_lsn, parse_lsn};
use crate::{CdcProcessor, TableMapping};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use talonsearch_core::doc::DocInput;

const PG_EPOCH_UNIX_SECS: i64 = 946_684_800;
const PG_SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
const BACKFILL_BATCH_SIZE: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SslMode {
    Disable,
    #[default]
    Prefer,
    Require,
}

impl SslMode {
    pub fn parse(s: &str) -> io::Result<Self> {
        match s {
            "disable" => Ok(Self::Disable),
            "prefer" => Ok(Self::Prefer),
            "require" => Ok(Self::Require),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid --sslmode {s:?} (expected: disable, prefer, require)"),
            )),
        }
    }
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
    pub create_slot: bool,
    pub backfill: bool,
    pub max_commits: Option<u64>,
    pub print_ready: bool,
}

enum PgStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for PgStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for PgStream {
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

fn read_pg_frame(stream: &mut PgStream) -> io::Result<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr)?;
    let tag = hdr[0];
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len < 4 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid PostgreSQL frame length"));
    }
    let mut payload = vec![0u8; len - 4];
    stream.read_exact(&mut payload)?;
    Ok((tag, payload))
}

fn write_simple_query(stream: &mut PgStream, sql: &str) -> io::Result<()> {
    let len = u32::try_from(4 + sql.len() + 1)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "SQL command too long"))?;
    stream.write_all(b"Q")?;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(sql.as_bytes())?;
    stream.write_all(&[0])?;
    stream.flush()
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

fn generate_client_nonce() -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let pid = std::process::id();
    let mut h = Sha256::new();
    h.update(t.to_le_bytes());
    h.update(pid.to_le_bytes());
    let digest = h.finalize();
    B64.encode(&digest[..18])
}

fn scram_sha256_auth(stream: &mut PgStream, password: &str, mechanisms: &[u8]) -> io::Result<()> {
    let has_scram = mechanisms.split(|&b| b == 0).any(|m| m == b"SCRAM-SHA-256");
    if !has_scram {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "server did not offer SCRAM-SHA-256 SASL mechanism",
        ));
    }

    let c_nonce = generate_client_nonce();
    let client_first_bare = format!("n=,r={c_nonce}");
    let client_first_msg = format!("n,,{client_first_bare}");

    // Send SASLInitialResponse ('p')
    let mech = b"SCRAM-SHA-256\0";
    let body_len = mech.len() + 4 + client_first_msg.len();
    stream.write_all(b"p")?;
    stream.write_all(&(u32::try_from(4 + body_len).unwrap_or(u32::MAX)).to_be_bytes())?;
    stream.write_all(mech)?;
    stream.write_all(&(client_first_msg.len() as u32).to_be_bytes())?;
    stream.write_all(client_first_msg.as_bytes())?;
    stream.flush()?;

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
    stream.write_all(b"p")?;
    stream.write_all(&(u32::try_from(4 + client_final.len()).unwrap_or(u32::MAX)).to_be_bytes())?;
    stream.write_all(client_final.as_bytes())?;
    stream.flush()?;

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

fn connect_pg(cfg: &PgReplConfig, replication: bool) -> io::Result<PgStream> {
    let tcp = TcpStream::connect(format!("{}:{}", cfg.host, cfg.port))?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(Duration::from_secs(30)))?;

    let mut stream = match cfg.ssl_mode {
        SslMode::Disable => PgStream::Plain(tcp),
        SslMode::Prefer | SslMode::Require => {
            let mut tcp = tcp;
            tcp.write_all(&PG_SSL_REQUEST)?;
            tcp.flush()?;
            let mut resp = [0u8; 1];
            tcp.read_exact(&mut resp)?;
            if resp[0] == b'S' {
                let roots =
                    RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                #[expect(
                    deprecated,
                    reason = "ring provider keeps cross-compilation free of CMake/C build toolchains"
                )]
                let provider = rustls::crypto::ring::default_provider();
                let tls_cfg = ClientConfig::builder_with_provider(Arc::new(provider))
                    .with_safe_default_protocol_versions()
                    .map_err(io::Error::other)?
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                let server_name = ServerName::try_from(cfg.host.clone()).map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("invalid TLS host: {e}"))
                })?;
                let conn = ClientConnection::new(Arc::new(tls_cfg), server_name)
                    .map_err(io::Error::other)?;
                PgStream::Tls(Box::new(StreamOwned::new(conn, tcp)))
            } else if cfg.ssl_mode == SslMode::Require {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "PostgreSQL server rejected TLS (sslmode=require)",
                ));
            } else {
                PgStream::Plain(tcp)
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
                        let len = u32::try_from(4 + pw.len() + 1).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidInput, "password too long")
                        })?;
                        stream.write_all(b"p")?;
                        stream.write_all(&len.to_be_bytes())?;
                        stream.write_all(pw.as_bytes())?;
                        stream.write_all(&[0])?;
                        stream.flush()?;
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

fn backfill_table(
    sql_stream: &mut PgStream,
    m: &TableMapping,
    processor: &mut CdcProcessor,
) -> io::Result<u64> {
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

    let copy_sql = format!(
        "COPY (SELECT {} FROM \"{}\".\"{}\") TO STDOUT (FORMAT csv, HEADER false, NULL '\\N')",
        select_exprs.join(", "),
        m.schema,
        m.table
    );
    write_simple_query(sql_stream, &copy_sql)?;

    let mut batch: Vec<DocInput> = Vec::with_capacity(BACKFILL_BATCH_SIZE);
    let mut loaded = 0u64;
    let mut err: Option<(String, String)> = None;

    loop {
        let (tag, payload) = read_pg_frame(sql_stream)?;
        match tag {
            b'd' => {
                if let Ok(line) = std::str::from_utf8(&payload) {
                    let cols = parse_pg_csv_row(line);
                    if cols.len() >= 8 {
                        let get_s = |idx: usize| cols[idx].clone().unwrap_or_default();
                        if let Ok(id) = get_s(0).parse::<u64>() {
                            batch.push(DocInput {
                                id,
                                title: get_s(1),
                                code: get_s(2),
                                body: get_s(3),
                                tenant_id: get_s(4).parse::<u32>().unwrap_or(0),
                                category: get_s(5),
                                status: get_s(6),
                                year: get_s(7).parse::<u32>().unwrap_or(0),
                            });
                            if batch.len() >= BACKFILL_BATCH_SIZE {
                                let n = processor
                                    .engine()
                                    .upsert_batch_live(std::mem::take(&mut batch))?;
                                loaded += n as u64;
                            }
                        }
                    }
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
        let n = processor.engine().upsert_batch_live(batch)?;
        loaded += n as u64;
    }
    Ok(loaded)
}

fn run_snapshot_backfill(
    cfg: &PgReplConfig,
    snapshot_name: &str,
    consistent_lsn: u64,
    processor: &mut CdcProcessor,
) -> io::Result<u64> {
    if !snapshot_name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "unsafe PostgreSQL snapshot id"));
    }
    let mut sql_stream = connect_pg(cfg, false)?;
    write_simple_query(
        &mut sql_stream,
        "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY",
    )?;
    if let (_, Some((c, m))) = wait_for_query_rows(&mut sql_stream)? {
        return Err(io::Error::other(format!("BEGIN snapshot failed ({c}): {m}")));
    }
    write_simple_query(&mut sql_stream, &format!("SET TRANSACTION SNAPSHOT '{snapshot_name}'"))?;
    if let (_, Some((c, m))) = wait_for_query_rows(&mut sql_stream)? {
        return Err(io::Error::other(format!("SET TRANSACTION SNAPSHOT failed ({c}): {m}")));
    }

    let mappings = processor.mappings().to_vec();
    let mut total_loaded = 0u64;
    for m in &mappings {
        total_loaded += backfill_table(&mut sql_stream, m, processor)?;
    }

    write_simple_query(&mut sql_stream, "COMMIT")?;
    let _ = wait_for_query_rows(&mut sql_stream)?;
    let _ = sql_stream.write_all(&[b'X', 0, 0, 0, 4]);
    let _ = sql_stream.flush();

    if total_loaded > 0 {
        processor.engine().compact(4)?;
        processor.stats.backfilled += total_loaded;
    }
    processor.record_checkpoint(consistent_lsn)?;
    Ok(total_loaded)
}

/// Connects to PostgreSQL with TLS/SCRAM-SHA-256 support, optionally creates the logical
/// replication slot and runs a snapshot-consistent `COPY` backfill, then executes
/// `START_REPLICATION` and streams `pgoutput` frames into `processor`.
///
/// # Errors
/// Returns an `io::Error` if connection, TLS, authentication, slot creation, backfill,
/// replication streaming, or index updates fail.
pub fn run_replication_stream(cfg: &PgReplConfig, processor: &mut CdcProcessor) -> io::Result<()> {
    validate_pg_ident(&cfg.slot, "slot")?;
    validate_pg_ident(&cfg.publication, "publication")?;

    let mut stream = connect_pg(cfg, true)?;

    // 1. Optionally create logical replication slot (keeping snapshot alive for backfill if requested)
    if cfg.create_slot {
        let sql = format!("CREATE_REPLICATION_SLOT {} LOGICAL pgoutput", cfg.slot);
        write_simple_query(&mut stream, &sql)?;
        let (rows, err) = wait_for_query_rows(&mut stream)?;
        if let Some((code, msg)) = err {
            if code != "42710" {
                return Err(io::Error::other(format!(
                    "CREATE_REPLICATION_SLOT failed ({code}): {msg}"
                )));
            }
        } else if cfg.backfill && processor.last_lsn() == 0 {
            if let Some(row) = rows.first() {
                let consistent = row
                    .get(1)
                    .and_then(|o| o.as_deref())
                    .and_then(|s| parse_lsn(s).ok())
                    .unwrap_or(0);
                if let Some(Some(snap_name)) = row.get(2) {
                    run_snapshot_backfill(cfg, snap_name, consistent, processor)?;
                }
            }
        }
    }

    // 2. Start streaming from persisted/backfilled checkpoint LSN (or 0/0)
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

    if cfg.print_ready {
        println!("READY lsn={start_lsn} backfilled={}", processor.stats.backfilled);
        let _ = io::stdout().flush();
    }

    // 3. Consume CopyData ('d') XLogData + PrimaryKeepalive loop
    let mut written_lsn = processor.last_lsn();
    let mut commits_this_session = 0u64;

    loop {
        let (tag, payload) = match read_pg_frame(&mut stream) {
            Ok(frame) => frame,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                send_standby_ack(&mut stream, written_lsn, processor.last_lsn())?;
                continue;
            }
            Err(e) => return Err(e),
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
                            commits_this_session += processor.stats.commits - prev_commits;
                            send_standby_ack(&mut stream, written_lsn, processor.last_lsn())?;
                            if let Some(max_c) = cfg.max_commits {
                                if commits_this_session >= max_c {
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
                        written_lsn = written_lsn.max(wal_end);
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
    }
}
