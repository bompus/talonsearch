//! Synchronous PostgreSQL v3 wire-protocol client with TLS (`rustls`), `SCRAM-SHA-256`
//! authentication and `replication=database` logical streaming (`pgoutput` v1).

use crate::limit::Limit;
use crate::pgoutput::{format_lsn, parse_lsn};
use crate::{pg_kind, CdcProcessor, TableMapping};
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::{digest, hmac, pbkdf2};
use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use talonsearch_cdc_common::followed::{OnRow, ReadRows};
use talonsearch_cdc_common::net::DbStream as PgStream;
use talonsearch_cdc_common::ops::COMPACT_EVERY;
use talonsearch_cdc_common::{
    connect_tcp, decode_base64, default_cdc_threads, encode_base64, is_connection_error,
    parse_db_url, Column, RowReader,
};
pub use talonsearch_cdc_common::{ParsedDbUrl as ParsedPgUrl, SslMode};
use talonsearch_core::codec::text_of;
use talonsearch_core::doc::DocInput;
use zeroize::{Zeroize as _, ZeroizeOnDrop};

const PG_EPOCH_UNIX_SECS: i64 = 946_684_800;
const PG_SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
/// Parses a `postgres://` or `postgresql://` connection URI without external URL crates.
pub fn parse_pg_url(url: &str) -> io::Result<ParsedPgUrl> {
    parse_db_url(url, &["postgres://", "postgresql://"], &["sslmode"], &["sslrootcert"])
}

/// Connection parameters for a PostgreSQL logical-replication stream.
#[derive(Clone)]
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
    /// Read and stream only from this server state, as `server_identity` returned it. A different one ends the
    /// session as a dropped connection does.
    pub expect_server: Option<ServerIdentity>,
    /// For questions that follow each other at once. `None` opens a session for each.
    pub kept: Option<Arc<KeptSession>>,
}

impl std::fmt::Debug for PgReplConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgReplConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &talonsearch_cdc_common::redact_password(&self.password))
            .field("database", &self.database)
            .field("slot", &self.slot)
            .field("publication", &self.publication)
            .field("ssl_mode", &self.ssl_mode)
            .field("ssl_root_cert", &self.ssl_root_cert)
            .field("expect_server", &self.expect_server)
            .field("kept", &self.kept)
            .finish()
    }
}

impl Drop for PgReplConfig {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

impl ZeroizeOnDrop for PgReplConfig {}

/// A read-only session that is open for the next question. A session is with one server all the time, which
/// was checked when it was opened.
#[derive(Debug, Default)]
pub struct KeptSession(Mutex<Option<PgStream>>);

impl KeptSession {
    fn end(&self) {
        if let Some(mut stream) = self.0.lock().unwrap_or_else(PoisonError::into_inner).take() {
            end_session(&mut stream);
        }
    }
}

impl Drop for KeptSession {
    fn drop(&mut self) {
        self.end();
    }
}

/// Without this, the server logs that it lost its client.
fn end_session(stream: &mut PgStream) {
    let _ = stream.write_all(&[b'X', 0, 0, 0, 4]);
}

impl PgReplConfig {
    /// Call before anything long, during which the server may close it.
    pub fn end_kept_session(&self) {
        if let Some(kept) = &self.kept {
            kept.end();
        }
    }
}

/// Which database cluster a server belongs to, and which timeline it is on. Every promotion of a
/// standby starts a new timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerIdentity {
    /// The same for a primary and its standbys.
    pub system: String,
    pub timeline: u32,
    instance: String,
    pub is_standby: bool,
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

/// The `application_name` of every connection, by which the server also knows its standbys. A name that is
/// given at the start wins over those that a role, a database or the server's configuration sets, and stays.
const APPLICATION_NAME: &str = "talonsearch";

/// Encodes a PostgreSQL v3 `StartupMessage` (with optional `replication=database`).
#[must_use]
pub fn encode_startup_message(user: &str, database: &str, replication: bool) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196_608u32.to_be_bytes());
    let mut pairs =
        vec![("user", user), ("database", database), ("application_name", APPLICATION_NAME)];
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

/// Tells the server that all before `lsn` is saved, and nothing of what came after: a commit can wait for
/// the position that a standby has received too. When `reply_requested` is true, asks the server for an
/// immediate `PrimaryKeepalive` to verify peer liveness.
fn send_standby_ack(stream: &mut PgStream, lsn: u64, reply_requested: bool) -> io::Result<()> {
    let ack = encode_standby_status_update(lsn, lsn, lsn, pg_now_micros(), reply_requested);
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

/// Sends one statement through the extended protocol, which refuses a second one. That keeps a
/// query from ending the read-only transaction it runs in. `param` is the text of `$1`, which gets
/// its type from its place in the statement.
fn write_single_statement(stream: &mut PgStream, sql: &str, param: Option<&str>) -> io::Result<()> {
    let mut parse = vec![0]; // unnamed statement
    parse.extend_from_slice(sql.as_bytes());
    parse.extend_from_slice(&[0, 0, 0]); // end of text, no parameter types
    write_pg_msg(stream, b'P', &parse)?;
    let mut bind = vec![0; 4]; // unnamed portal and statement, parameters as text
    bind.extend_from_slice(&u16::from(param.is_some()).to_be_bytes());
    if let Some(text) = param {
        bind.extend_from_slice(&(text.len() as u32).to_be_bytes());
        bind.extend_from_slice(text.as_bytes());
    }
    bind.extend_from_slice(&[0, 0]); // results as text
    write_pg_msg(stream, b'B', &bind)?;
    write_pg_msg(stream, b'D', b"P\0")?;
    write_pg_msg(stream, b'E', &[0; 5])?; // unnamed portal, no row limit
    write_pg_msg(stream, b'S', &[])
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

/// A row that is left out would look like one that was deleted.
fn data_row(payload: &[u8]) -> io::Result<PgRow> {
    parse_data_row(payload).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the server sent a row with fewer columns than it says",
        )
    })
}

fn parse_data_row(payload: &[u8]) -> Option<PgRow> {
    if payload.len() < 2 {
        return None;
    }
    let ncols = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    // Each column takes 4 bytes or more.
    let mut cols = Vec::with_capacity(ncols.min((payload.len() - 2) / 4));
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
            cols.push(Some(text_of(&payload[c..c + n]).into_owned()));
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
                rows.push(data_row(&payload)?);
            }
            b'E' => err = Some(parse_error_response(&payload)),
            b'Z' => return Ok((rows, err)),
            _ => {}
        }
    }
}

// --- Pure-Rust SCRAM-SHA-256 (RFC 5802 / 7677) using ring ---

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&k, msg).as_ref().try_into().expect("HMAC-SHA256 tag is 32 bytes")
}

fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> io::Result<[u8; 32]> {
    const MAX_ITERATIONS: u32 = 1_000_000;
    if iterations > MAX_ITERATIONS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("SCRAM requested {iterations} iterations; maximum is {MAX_ITERATIONS}"),
        ));
    }
    let mut out = [0u8; 32];
    let iters = NonZeroU32::new(iterations.max(1)).expect("non-zero iterations");
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, iters, salt, password, &mut out);
    Ok(out)
}

fn generate_client_nonce() -> io::Result<String> {
    let mut raw = [0u8; 18];
    SystemRandom::new()
        .fill(&mut raw)
        .map_err(|_| io::Error::other("the system gave no random bytes for the SCRAM nonce"))?;
    Ok(encode_base64(&raw))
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
    let salt = decode_base64(salt_b64)?;

    let salted_pw = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iters)?;
    let client_key = hmac_sha256(&salted_pw, b"Client Key");
    let stored_key: [u8; 32] = digest::digest(&digest::SHA256, &client_key)
        .as_ref()
        .try_into()
        .expect("SHA-256 digest is 32 bytes");
    let server_key = hmac_sha256(&salted_pw, b"Server Key");

    let client_final_no_proof = format!("c=biws,r={combined_nonce}");
    let auth_msg = format!("{client_first_bare},{server_first},{client_final_no_proof}");
    let client_sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
    let mut proof = [0u8; 32];
    for idx in 0..32 {
        proof[idx] = client_key[idx] ^ client_sig[idx];
    }
    let expected_server_sig = encode_base64(hmac_sha256(&server_key, auth_msg.as_bytes()).as_ref());
    let client_final = format!("{client_final_no_proof},p={}", encode_base64(&proof));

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

fn connect_pg(cfg: &PgReplConfig, replication: bool) -> io::Result<PgStream> {
    let tcp = connect_tcp(&cfg.host, cfg.port)?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(READ_TIMEOUT))?;

    let mut stream = PgStream::plain(tcp);
    if cfg.ssl_mode != SslMode::Disable {
        stream.write_all(&PG_SSL_REQUEST)?;
        stream.flush()?;
        let mut resp = [0u8; 1];
        stream.read_exact(&mut resp)?;
        if resp[0] == b'S' {
            stream = stream.start_tls(&cfg.host, cfg.ssl_mode, cfg.ssl_root_cert.as_deref())?;
        } else if cfg.ssl_mode != SslMode::Prefer {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the server has no TLS, which `sslmode` asks for",
            ));
        }
    }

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
                    // A machine in between can say that there is no TLS, and ask for this. The others do not
                    // send the password itself. With `disable`, somebody has decided to do without TLS, as in a
                    // network that encrypts everything by itself.
                    3 if stream.is_open_to_others() && cfg.ssl_mode != SslMode::Disable => {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "the server asks for the password as plain text on a connection without TLS, where others in the network could read it, so it was not sent. Turn on TLS in the server and put `sslmode=require` in the `url`, or have the server ask with `scram-sha-256` instead of `password` in its pg_hba.conf. If the network itself encrypts, as a VPN does, `sslmode=disable` sends it",
                        ));
                    }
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

/// Quotes any identifier for use in SQL.
pub fn quote_pg_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Runs one SQL query and passes each row to `on_row` as it arrives. The session can only read
/// unless `writable`.
pub fn query_rows(
    cfg: &PgReplConfig,
    sql: &str,
    writable: bool,
    on_row: impl FnMut(&[Column], Vec<Option<String>>) -> io::Result<()>,
) -> io::Result<()> {
    if !writable {
        return ask(cfg, |stream| {
            write_single_statement(stream, sql, None)?;
            read_rows(stream, on_row)
        });
    }
    let mut stream = open_session(cfg, true)?;
    write_simple_query(&mut stream, sql)?;
    read_rows(&mut stream, on_row)?;
    end_session(&mut stream);
    Ok(())
}

/// Asks something over the kept session, or a new one.
fn ask<T>(
    cfg: &PgReplConfig,
    question: impl FnOnce(&mut PgStream) -> io::Result<T>,
) -> io::Result<T> {
    let kept = || cfg.kept.as_ref().map(|k| k.0.lock().unwrap_or_else(PoisonError::into_inner));
    let mut stream = match kept().and_then(|mut k| k.take()) {
        Some(stream) => stream,
        None => open_session(cfg, false)?,
    };
    // After an error, the session may still have an answer to send.
    let answer = question(&mut stream)?;
    match kept() {
        Some(mut kept) => *kept = Some(stream),
        None => end_session(&mut stream),
    }
    Ok(answer)
}

/// The same for what a server knows at once, so that one that says nothing more is not waited for.
fn ask_soon<T>(
    cfg: &PgReplConfig,
    within: Duration,
    question: impl FnOnce(&mut PgStream) -> io::Result<T>,
) -> io::Result<T> {
    ask(cfg, |stream| {
        stream.set_read_timeout(Some(within))?;
        let answer = question(stream)?;
        stream.set_read_timeout(None)?;
        Ok(answer)
    })
}

fn open_session(cfg: &PgReplConfig, writable: bool) -> io::Result<PgStream> {
    let mut stream = connect_pg(cfg, false)?;
    if let Some(want) = &cfg.expect_server {
        expect_server(&mut stream, want)?;
    }
    if !writable {
        write_simple_query(&mut stream, "SET default_transaction_read_only = on")?;
        if let (_, Some((code, msg))) = wait_for_query_rows(&mut stream)? {
            return Err(io::Error::other(format!(
                "cannot open a read-only session ({code}): {msg}"
            )));
        }
    }
    // A query may think for longer than that before its first row.
    stream.set_read_timeout(None)?;
    Ok(stream)
}

/// Passes on the rows of a query that was sent. Afterwards the session is ready for another query,
/// but not after an error.
fn read_rows(
    stream: &mut PgStream,
    mut on_row: impl FnMut(&[Column], Vec<Option<String>>) -> io::Result<()>,
) -> io::Result<()> {
    let mut cols: Vec<Column> = Vec::new();
    loop {
        let (tag, payload) = read_pg_frame(stream)?;
        match tag {
            b'T' => cols = parse_row_description(&payload),
            b'D' => {
                on_row(&cols, data_row(&payload)?)?;
            }
            b'E' => {
                let (code, msg) = parse_error_response(&payload);
                return Err(io::Error::other(format!("query failed ({code}): {msg}")));
            }
            b'Z' => return Ok(()),
            _ => {}
        }
    }
}

fn read_oid(stream: &mut PgStream) -> io::Result<Option<u32>> {
    let mut oid = None;
    read_rows(stream, |_, row| {
        oid = row.into_iter().next().flatten().and_then(|v| v.parse().ok());
        Ok(())
    })?;
    Ok(oid)
}

fn table_oid_sql(schema: &str, table: &str) -> String {
    format!(
        "SELECT c.oid::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = '{}' AND c.relname = '{}'",
        schema.replace('\'', "''"),
        table.replace('\'', "''")
    )
}

/// Reads one row by primary key, for changes that leave out a value the index does not hold. Inside is
/// what is wrong with the row, and around it what is wrong with the connection.
fn fetch_row(
    stream: &mut PgStream,
    m: &TableMapping,
    reader: &RowReader,
    id: &str,
) -> io::Result<io::Result<Option<DocInput>>> {
    let sql = format!(
        "SELECT * FROM {}.{} WHERE {} = $1",
        quote_pg_ident(&m.schema),
        quote_pg_ident(&m.table),
        quote_pg_ident(reader.id_name())
    );
    write_single_statement(stream, &sql, Some(id))?;
    let mut out = None;
    read_rows(stream, |cols, row| {
        let layout = reader.layout(&m.table, cols, false)?;
        let cell = |i: usize| row.get(i).and_then(|v| v.as_deref()).map(Cow::Borrowed);
        if !reader.is_excluded(&layout, cell) {
            out = Some(reader.read_doc(&layout, cell));
        }
        Ok(())
    })?;
    Ok(out.transpose())
}

/// Waits until queries see every commit that is in the server's log now. Call before reading a table
/// whose changes up to here are not sent again.
pub fn wait_for_commits(cfg: &PgReplConfig) -> io::Result<()> {
    wait_for_running(&mut open_session(cfg, false)?)
}

/// The first column of what a query returns.
fn column(stream: &mut PgStream, sql: &str) -> io::Result<Vec<String>> {
    let rows = walsender_rows(stream, sql)?;
    Ok(rows.into_iter().filter_map(|row| row.into_iter().next().flatten()).collect())
}

const OWN_STANDBY: &str = "the database takes this program for one of its standbys";

/// `true` when the server has commits wait for the follower, until its settings are changed.
pub fn is_own_standby(err: &io::Error) -> bool {
    err.to_string().starts_with(OWN_STANDBY)
}

/// Fails when `synchronous_standby_names` includes this program. The server would have commits wait for
/// it, which waits for these to become visible, and would count it as a copy of the data. The server
/// compares the names with that of the replication connection. Every role may see them.
fn check_not_standby(stream: &mut PgStream) -> io::Result<()> {
    // Nobody waits for a standby of a standby.
    let sql = "SELECT CASE WHEN pg_is_in_recovery() THEN '' ELSE current_setting('synchronous_standby_names') END";
    let names = column(stream, sql)?.pop().unwrap_or_default();
    if names.is_empty() || !includes_standby(&names, APPLICATION_NAME) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{OWN_STANDBY}, so its commits would wait for an index: synchronous_standby_names is `{names}`. Name only the real standbys there, without `*` or `{APPLICATION_NAME}`, and run SELECT pg_reload_conf()"
        ),
    ))
}

/// Reads `a, "b c"`, `2 (a, b)`, `FIRST 2 (a, b)` or `ANY 2 (a, b)`, in which `*` is every name.
fn includes_standby(names: &str, name: &str) -> bool {
    let list = match names.find(['(', '"']) {
        Some(at) if names[at..].starts_with('(') => &names[at + 1..],
        _ => names,
    };
    let is_it = |found: &str| found == "*" || found.eq_ignore_ascii_case(name);
    let (mut found, mut is_quoted) = (String::new(), false);
    for c in list.chars() {
        match c {
            // A quote in a name is doubled, which leaves a name without it. Such a one is not ours.
            '"' => is_quoted = !is_quoted,
            ',' | ')' if !is_quoted => {
                if is_it(&found) {
                    return true;
                }
                found.clear();
            }
            c if c.is_whitespace() && !is_quoted => {}
            c => found.push(c),
        }
    }
    !found.is_empty() && is_it(&found)
}

/// How often a wait looks whether the settings of the server have changed, so that it would not end.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

fn wait_for_running(stream: &mut PgStream) -> io::Result<()> {
    // A standby shows a commit as soon as it has replayed it.
    if instance(stream)?.1 {
        return Ok(());
    }
    // Nothing tells which transactions are being committed, so this waits for all that write. Each has
    // a lock on its own number until others see it. One that was prepared may stay for days, and is
    // sent when it is committed.
    let running = "SELECT transactionid::text FROM pg_locks \
                   WHERE locktype = 'transactionid' AND mode = 'ExclusiveLock' \
                   AND granted AND pid IS NOT NULL";
    let began = column(stream, running)?;
    if began.is_empty() {
        return Ok(());
    }
    // Only a standby holds a commit up for longer than a moment.
    let has_standby =
        column(stream, "SHOW synchronous_standby_names")?.first().is_some_and(|n| !n.is_empty());
    let started = Instant::now();
    let mut looked = started;
    let mut is_said = false;
    while column(stream, running)?.iter().any(|xid| began.contains(xid)) {
        if !has_standby && started.elapsed() >= Duration::from_secs(1) {
            break;
        }
        if looked.elapsed() >= LOOK_AGAIN {
            check_not_standby(stream)?;
            looked = Instant::now();
        }
        if !is_said && started.elapsed() >= Duration::from_secs(5) {
            is_said = true;
            talonsearch_core::log!(
                "talonsearch: waiting for open transactions to end before a table is read, as the database may have committed changes that it does not show yet"
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a change that was sent may take to become visible, before the connection for the changes
/// would end for lack of an answer. The change is then sent again.
const VISIBLE_WITHIN: Duration = Duration::from_secs(20);

/// Waits until queries see what the transactions did. The server sends the changes of a commit before
/// that, for as long as it waits for a standby.
fn wait_until_visible(stream: &mut PgStream, xids: &[u32]) -> io::Result<()> {
    let sql = "SELECT pg_snapshot_xmax(s)::text, \
               array_to_string(ARRAY(SELECT pg_snapshot_xip(s)), ' ') FROM pg_current_snapshot() s";
    // Of the 64 bits, a change has the lower half.
    let low = |text: Option<&str>| text.unwrap_or("").parse::<u64>().unwrap_or(0) as u32;
    let started = Instant::now();
    let mut looked = started;
    loop {
        write_single_statement(stream, sql, None)?;
        let mut is_visible = false;
        read_rows(stream, |_, row| {
            let cell = |i: usize| row.get(i).and_then(|v| v.as_deref());
            let running: Vec<u32> =
                cell(1).unwrap_or("").split(' ').map(|x| low(Some(x))).collect();
            let next = low(cell(0));
            // Numbers start again from the beginning, so only their distance tells which is later.
            let is_later = |xid: &u32| xid.wrapping_sub(next) < 1 << 31;
            is_visible = !xids.iter().any(|xid| is_later(xid) || running.contains(xid));
            Ok(())
        })?;
        if is_visible {
            return Ok(());
        }
        if looked.elapsed() >= LOOK_AGAIN {
            check_not_standby(stream)?;
            looked = Instant::now();
        }
        if started.elapsed() > VISIBLE_WITHIN {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "a committed change is not visible yet, as while the server waits for a standby",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How long the connection for single rows stays open without a read. A firewall or the server may
/// drop one that waits for much longer.
const ROW_SESSION_IDLE: Duration = Duration::from_secs(10);

/// Reads single rows over one connection, which opens with the first.
pub(crate) struct RowSource {
    cfg: PgReplConfig,
    /// The open session, and when it was last used.
    session: Mutex<Option<(PgStream, Instant)>>,
    /// The last transaction that was found visible. It stays so for every later query.
    visible: AtomicU32,
}

/// Reads the rows of followed queries over the connection of a `RowSource`.
pub(crate) struct Rows<'a> {
    pub(crate) source: &'a RowSource,
    /// The transactions that must be visible.
    pub(crate) seen: &'a [u32],
    pub(crate) limit: Option<&'a mut Limit>,
}

impl ReadRows for Rows<'_> {
    fn wait_until_visible(&mut self) -> io::Result<()> {
        self.source.ask(|stream| wait_until_visible(stream, self.seen))
    }

    fn rows(&mut self, sql: &str, on_row: &mut OnRow<'_>) -> io::Result<()> {
        // After an error, the connection may still have rows to send.
        let taken = self.source.session().take();
        let mut stream = match taken {
            Some((stream, _)) => stream,
            None => open_session(&self.source.cfg, false)?,
        };
        write_single_statement(&mut stream, sql, None)?;
        read_rows(&mut stream, on_row)?;
        *self.source.session() = Some((stream, Instant::now()));
        Ok(())
    }

    fn before_compare(&mut self) -> io::Result<()> {
        // Until the end is known, any failover means reading everything again.
        self.limit.as_mut().map_or(Ok(()), |l| l.open())
    }

    fn after_compare(&mut self) -> io::Result<()> {
        self.before_write()?;
        if let Some(limit) = &mut self.limit {
            limit.close();
        }
        Ok(())
    }

    fn before_write(&mut self) -> io::Result<()> {
        if self.limit.is_none() {
            return Ok(());
        }
        let mut end = 0;
        self.rows(LOG_END, &mut |_, row| {
            end = slot_position_of(row)?;
            Ok(())
        })?;
        self.limit.as_mut().map_or(Ok(()), |l| l.raise(end))
    }
}

impl RowSource {
    #[cfg(test)]
    pub(crate) fn for_test(cfg: PgReplConfig) -> Self {
        Self { cfg, session: Mutex::new(None), visible: AtomicU32::new(0) }
    }

    fn session(&self) -> MutexGuard<'_, Option<(PgStream, Instant)>> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fetch(
        &self,
        m: &TableMapping,
        reader: &RowReader,
        id: &str,
        xid: u32,
    ) -> io::Result<(io::Result<Option<DocInput>>, u64)> {
        self.read(xid, |stream| {
            let doc = fetch_row(stream, m, reader, id)?;
            // After the row, which may be newer than the change that asked for it. Only `serve` compares it.
            let mut read_to = 0;
            if self.cfg.expect_server.is_some() {
                write_single_statement(stream, LOG_END, None)?;
                read_rows(stream, |_, row| {
                    read_to = slot_position_of(row)?;
                    Ok(())
                })?;
            }
            Ok((doc, read_to))
        })
    }

    fn oid(&self, m: &TableMapping, xid: u32) -> io::Result<Option<u32>> {
        self.read(xid, |stream| {
            write_single_statement(stream, &table_oid_sql(&m.schema, &m.table), None)?;
            read_oid(stream)
        })
    }

    /// The tables above and below a relation in its tree of partitions.
    fn tree(&self, rel_id: u32) -> io::Result<Vec<String>> {
        let sql = format!(
            "WITH RECURSIVE up AS (SELECT {rel_id}::oid AS oid UNION ALL SELECT i.inhparent FROM up \
             JOIN pg_class c ON c.oid = up.oid AND c.relispartition JOIN pg_inherits i ON i.inhrelid = up.oid), \
             down AS (SELECT {rel_id}::oid AS oid UNION ALL SELECT i.inhrelid FROM down \
             JOIN pg_inherits i ON i.inhparent = down.oid JOIN pg_class c ON c.oid = i.inhrelid AND c.relispartition) \
             SELECT n.nspname || '.' || c.relname FROM (SELECT oid FROM up UNION SELECT oid FROM down) t \
             JOIN pg_class c ON c.oid = t.oid JOIN pg_namespace n ON n.oid = c.relnamespace WHERE t.oid <> {rel_id}"
        );
        self.ask(|stream| {
            write_single_statement(stream, &sql, None)?;
            let mut names = Vec::new();
            read_rows(stream, |_, row| {
                names.extend(row.into_iter().flatten());
                Ok(())
            })?;
            Ok(names)
        })
    }

    /// Current non-dropped SQL column names of `schema.table`, used when a WAL `Relation` omits
    /// optional default mapped columns (for example, a newly added stored generated `title`).
    fn table_columns(&self, schema: &str, table: &str, xid: u32) -> io::Result<Vec<String>> {
        let sql = format!(
            "SELECT a.attname FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
             WHERE n.nspname = '{}' AND c.relname = '{}' ORDER BY a.attnum",
            schema.replace('\'', "''"),
            table.replace('\'', "''")
        );
        let run = |stream: &mut PgStream| {
            write_single_statement(stream, &sql, None)?;
            let mut names = Vec::new();
            read_rows(stream, |_, row| {
                names.extend(row.into_iter().flatten());
                Ok(())
            })?;
            Ok(names)
        };
        if xid != 0 {
            self.read(xid, run)
        } else {
            self.ask(run)
        }
    }

    /// Reads once the changes of the transaction `xid` are visible.
    fn read<T>(&self, xid: u32, ask: impl Fn(&mut PgStream) -> io::Result<T>) -> io::Result<T> {
        self.ask(|stream| {
            if self.visible.load(Ordering::Relaxed) != xid {
                wait_until_visible(stream, &[xid])?;
                self.visible.store(xid, Ordering::Relaxed);
            }
            ask(stream)
        })
    }

    /// Uses the open session, or a new one if that fails.
    fn ask<T>(&self, ask: impl Fn(&mut PgStream) -> io::Result<T>) -> io::Result<T> {
        self.close_idle();
        let mut session = self.session();
        // A session that failed is gone. A new one tells whether the row is at fault.
        if let Some((mut stream, _)) = session.take() {
            match ask(&mut stream) {
                Ok(found) => {
                    *session = Some((stream, Instant::now()));
                    return Ok(found);
                }
                Err(e) if e.kind() == io::ErrorKind::TimedOut || is_own_standby(&e) => {
                    return Err(e)
                }
                Err(_) => {}
            }
        }
        let mut stream = open_session(&self.cfg, false)?;
        let found = ask(&mut stream)?;
        *session = Some((stream, Instant::now()));
        Ok(found)
    }

    fn close_idle(&self) {
        self.session().take_if(|(_, used)| used.elapsed() >= ROW_SESSION_IDLE);
    }

    fn close(&self) {
        *self.session() = None;
    }
}

fn parse_row_description(payload: &[u8]) -> Vec<Column> {
    let mut out = Vec::new();
    let mut rest = payload.get(2..).unwrap_or(&[]);
    while let Some(end) = rest.iter().position(|&b| b == 0) {
        // name, table OID (4), column number (2), type OID (4), size (2), modifier (4), format (2)
        let Some(meta) = rest.get(end + 1..end + 19) else {
            break;
        };
        let oid = u32::from_be_bytes([meta[6], meta[7], meta[8], meta[9]]);
        let name = String::from_utf8_lossy(&rest[..end]).into_owned();
        out.push(Column { name, kind: pg_kind(oid) });
        rest = &rest[end + 19..];
    }
    out
}

fn is_retryable_pg_sqlstate(code: &str) -> bool {
    code.starts_with("08")
        || matches!(
            code,
            "57P01" | "57P02" | "57P03" | "57P04" | "53300" | "40001" | "25006" | "55006"
        )
}

/// `true` for errors that a server restart or failover causes and waiting can fix.
pub fn is_retryable_stream_error(err: &io::Error) -> bool {
    if is_connection_error(err) {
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

/// Follows the changes from the saved position on until the connection ends, and saves how far that was.
/// `on_stream` runs when the server has accepted.
pub fn run_replication_stream(
    cfg: &PgReplConfig,
    processor: &mut CdcProcessor,
    on_stream: &mut dyn FnMut(),
) -> io::Result<()> {
    validate_pg_ident(&cfg.slot, "slot")?;
    validate_pg_ident(&cfg.publication, "publication")?;

    let rows = Arc::new(RowSource {
        cfg: cfg.clone(),
        session: Mutex::default(),
        visible: AtomicU32::default(),
    });
    let source = Arc::clone(&rows);
    processor.set_fetch_row(Arc::new(move |m, reader, id, xid| source.fetch(m, reader, id, xid)));
    let source = Arc::clone(&rows);
    processor.set_fetch_oid(Arc::new(move |m, xid| source.oid(m, xid)));
    let source = Arc::clone(&rows);
    processor.set_fetch_tree(Arc::new(move |rel_id| source.tree(rel_id)));
    let source = Arc::clone(&rows);
    processor.set_fetch_cols(Arc::new(move |schema, table, xid| {
        source.table_columns(schema, table, xid)
    }));

    let ended = run_replication_session(cfg, processor, &rows, on_stream);
    rows.close();
    let saved = processor.end_session();
    ended.and(saved)
}

/// Fails when a slot begins after `saved`, as someone moved it or made it again while tables were read, which
/// can take hours. PostgreSQL then begins there too, and says nothing about the changes in between. Call when
/// the server has begun to send, since nobody else can move the slot from then on, and before anything is
/// acknowledged, which moves it.
fn check_slot_is_there(rows: &RowSource, saved: u64) -> io::Result<()> {
    let sql = slot_position_sql(&rows.cfg);
    let begins = rows.ask(|stream| {
        write_single_statement(stream, &sql, None)?;
        let mut at = None;
        read_rows(stream, |_, row| {
            at = Some(slot_position_of(row)?);
            Ok(())
        })?;
        Ok(at)
    })?;
    if saved == 0 || begins.is_some_and(|at| at <= saved) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "replication slot {} was moved or made again, so changes were missed",
            rows.cfg.slot
        ),
    ))
}

/// Finds only a slot that can be followed from this database. One that conflicted with what a standby had to
/// replay counts as `lost` too.
fn slot_position_sql(cfg: &PgReplConfig) -> String {
    format!(
        "SELECT COALESCE(confirmed_flush_lsn, '0/0')::text FROM pg_replication_slots WHERE slot_name = '{}' AND wal_status IS DISTINCT FROM 'lost' AND plugin = 'pgoutput' AND database = current_database()",
        cfg.slot
    )
}

fn slot_position_of(row: Vec<Option<String>>) -> io::Result<u64> {
    parse_lsn(&row.into_iter().next().flatten().unwrap_or_default())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// Runs one command on a replication connection and returns its rows.
fn walsender_rows(stream: &mut PgStream, sql: &str) -> io::Result<Vec<PgRow>> {
    write_simple_query(stream, sql)?;
    match wait_for_query_rows(stream)? {
        (rows, None) => Ok(rows),
        (_, Some((code, msg))) => Err(io::Error::other(format!("{sql} failed ({code}): {msg}"))),
    }
}

/// When the server was started, to the microsecond, and whether it is a standby. This only tells whether one more
/// connection for queries is with the server that this session began with, as those cannot ask for the timeline of
/// a standby. Whether that is the server a saved position is from, and may be told a new one, is for `identify`.
fn instance(stream: &mut PgStream) -> io::Result<(String, bool)> {
    // The same text whatever the settings of the role.
    let sql =
        "SELECT extract(epoch FROM pg_postmaster_start_time())::text, pg_is_in_recovery()::text";
    let mut row = walsender_rows(stream, sql)?.pop().unwrap_or_default().into_iter().flatten();
    match (row.next(), row.next()) {
        (Some(started), Some(is_standby)) => Ok((started, is_standby == "true")),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "the server did not say who it is")),
    }
}

/// Ends a session that reached another server than the checks before it did, or a standby that took over.
fn expect_server(stream: &mut PgStream, want: &ServerIdentity) -> io::Result<()> {
    let (instance, is_standby) = instance(stream)?;
    same_server(instance == want.instance && is_standby == want.is_standby)
}

/// The same on a replication connection, with the system and the timeline.
fn expect_identity(stream: &mut PgStream, want: &ServerIdentity) -> io::Result<()> {
    same_server(identify(stream)? == *want)
}

fn same_server(is_same: bool) -> io::Result<()> {
    if is_same {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::ConnectionAborted, "another server took over"))
}

/// Fails when the kept session is with another server than the one that is expected now.
pub fn check_kept_session(cfg: &PgReplConfig) -> io::Result<()> {
    let Some(want) = &cfg.expect_server else { return Ok(()) };
    ask_soon(cfg, READ_TIMEOUT, |stream| expect_server(stream, want))
}

fn identify(stream: &mut PgStream) -> io::Result<ServerIdentity> {
    let mut row = walsender_rows(stream, "IDENTIFY_SYSTEM")?.pop().unwrap_or_default().into_iter();
    let (system, timeline) = (row.next().flatten(), row.next().flatten());
    let (instance, is_standby) = instance(stream)?;
    match (system, timeline.and_then(|t| t.parse().ok())) {
        (Some(system), Some(timeline)) => {
            Ok(ServerIdentity { system, timeline, instance, is_standby })
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the server did not say which system and timeline it is on",
        )),
    }
}

/// Identifies the server. Fails when it would take the follower for a standby.
pub fn server_identity(cfg: &PgReplConfig) -> io::Result<ServerIdentity> {
    let mut stream = connect_pg(cfg, true)?;
    let identity = identify(&mut stream)?;
    check_not_standby(&mut stream)?;
    Ok(identity)
}

/// Waits until a standby has all from before `lsn`. Fails when it is not what it was any more: it can also
/// change its timeline while it goes on, when its own primary does.
pub fn wait_for_replay(cfg: &PgReplConfig, want: &ServerIdentity, lsn: u64) -> io::Result<()> {
    let mut stream = connect_pg(cfg, true)?;
    let mut is_said = false;
    loop {
        expect_identity(&mut stream, want)?;
        let end = walsender_rows(&mut stream, LOG_END)?;
        if slot_position_of(end.into_iter().next().unwrap_or_default())? >= lsn {
            return Ok(());
        }
        if !std::mem::replace(&mut is_said, true) {
            talonsearch_core::log!(
                "talonsearch: waiting until the standby has what the indexes already have"
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Where the server's history left `timeline`, or `None` when it was never on it. Changes after
/// that point on the old timeline do not exist on this server.
pub fn timeline_end(
    cfg: &PgReplConfig,
    now: &ServerIdentity,
    timeline: u32,
) -> io::Result<Option<u64>> {
    // Timelines only go up, and the first one has no history to ask for.
    if now.timeline <= timeline {
        return Ok(None);
    }
    let mut stream = connect_pg(cfg, true)?;
    expect_identity(&mut stream, now)?;
    let rows = walsender_rows(&mut stream, &format!("TIMELINE_HISTORY {}", now.timeline))?;
    let text = rows.into_iter().next().and_then(|r| r.into_iter().nth(1)?).unwrap_or_default();
    Ok(parse_timeline_end(&text, timeline))
}

/// Each line of a history file is a timeline, the position it ended at, and a reason.
fn parse_timeline_end(history: &str, timeline: u32) -> Option<u64> {
    history.lines().find_map(|l| {
        let mut words = l.split_whitespace();
        (words.next()?.parse::<u32>().ok()? == timeline).then_some(())?;
        parse_lsn(words.next()?).ok()
    })
}

const LOG_END: &str = "SELECT (CASE WHEN pg_is_in_recovery() THEN pg_last_wal_replay_lsn() \
                       ELSE pg_current_wal_insert_lsn() END)::text";

/// The end of the server's change log. Everything a query could have read lies before it.
pub fn log_end(cfg: &PgReplConfig) -> io::Result<u64> {
    log_end_within(cfg, READ_TIMEOUT)
}

fn log_end_within(cfg: &PgReplConfig, within: Duration) -> io::Result<u64> {
    ask_soon(cfg, within, |stream| {
        let rows = walsender_rows(stream, LOG_END)?;
        slot_position_of(rows.into_iter().next().unwrap_or_default())
    })
}

/// `true` when the slot was dropped, recreated or invalidated, so the tables must be read again.
pub fn is_slot_lost(err: &io::Error) -> bool {
    // 42704: no such slot or publication. 55000: the server deleted changes the slot still needed.
    let codes = ["(42704)", "(55000)"];
    err.kind() == io::ErrorKind::NotFound || {
        let msg = err.to_string();
        msg.starts_with("START_REPLICATION") && codes.iter().any(|c| msg.contains(c))
    }
}

/// How far the replication slot has been acknowledged, or `None` when there is no usable slot.
pub fn slot_position(cfg: &PgReplConfig) -> io::Result<Option<u64>> {
    validate_pg_ident(&cfg.slot, "slot")?;
    let mut out = None;
    query_rows(cfg, &slot_position_sql(cfg), false, |_, row| {
        out = Some(slot_position_of(row)?);
        Ok(())
    })?;
    Ok(out)
}

/// How often the server is told what is saved, by which it deletes old parts of its log.
const TELL_EVERY: Duration = Duration::from_secs(1);

fn run_replication_session(
    cfg: &PgReplConfig,
    processor: &mut CdcProcessor,
    rows: &RowSource,
    on_stream: &mut dyn FnMut(),
) -> io::Result<()> {
    processor.begin_session();
    let mut stream = connect_pg(cfg, true)?;
    if let Some(want) = &cfg.expect_server {
        expect_identity(&mut stream, want)?;
    }
    check_not_standby(&mut stream)?;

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
    check_slot_is_there(rows, processor.last_lsn())?;

    talonsearch_core::log!(
        "talonsearch: streaming {}:{} db={} slot={} pub={} from lsn={start_lsn}",
        cfg.host,
        cfg.port,
        cfg.database,
        cfg.slot,
        cfg.publication
    );
    processor.publish_health(&[]);
    let mut last_heartbeat = Instant::now();
    let mut last_server_frame = Instant::now();
    let mut peer_probed = false;
    let peer_timed_out = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "PostgreSQL replication stream timed out waiting for server frame or keepalive",
        )
    };
    on_stream();

    // The setting that makes this a standby can change at any time, and the server releases the commits
    // that wait for one by the same position that keeps the slot. So each time, in this order: save, look,
    // tell what was saved before the look. A commit made after the change is never among that, as it was
    // saved after the look that found the change.
    let tell = |stream: &mut PgStream, saved: u64| {
        rows.ask(|stream| {
            // One that took over is followed by another slot and other rules.
            if let Some(want) = cfg.expect_server.as_ref().filter(|want| want.is_standby) {
                expect_server(stream, want)?;
            }
            check_not_standby(stream)
        })?;
        send_standby_ack(stream, saved, false)
    };

    let mut told = processor.last_lsn();
    let mut told_at = None;
    let tells_in = |saved: u64, told: u64, at: Option<Instant>| {
        let rest = at.map_or(Duration::ZERO, |at| TELL_EVERY.saturating_sub(at.elapsed()));
        (saved > told).then_some(rest)
    };

    loop {
        // Between two messages there are periodic tasks to do, each at its own time. Each round does all
        // that are due, the long one last, and then waits for the next one or a message. So none waits for
        // the time of another, and messages have their turn between two readings.
        let mut quiet = Duration::ZERO;
        loop {
            let is_due = |wait: Option<Duration>| wait.is_some_and(|wait| wait.is_zero());
            if is_due(processor.saves_in(quiet)) {
                processor.save()?;
            }
            if is_due(processor.settles_in()) {
                processor.settle()?;
            }
            if is_due(tells_in(processor.last_lsn(), told, told_at)) {
                told = processor.last_lsn();
                told_at = Some(Instant::now());
                tell(&mut stream, told)?;
            }
            if is_due(processor.looks_in()) {
                processor.look_again()?;
            }
            if is_due(processor.targets.read_in()) {
                processor.read_followed(rows)?;
            }
            if last_server_frame.elapsed() >= processor.peer_liveness_timeout {
                if stream.is_ready_within(Duration::from_millis(1), READ_TIMEOUT)? {
                    break;
                }
                return Err(peer_timed_out());
            }
            if !peer_probed && last_server_frame.elapsed() >= processor.peer_probe_after {
                rows.close_idle();
                send_standby_ack(&mut stream, told, true)?;
                peer_probed = true;
            }
            if last_heartbeat.elapsed() >= processor.heartbeat_every {
                processor.publish_health(&[]);
                last_heartbeat = Instant::now();
            }
            let probe_wait = (!peer_probed)
                .then(|| processor.peer_probe_after.saturating_sub(last_server_frame.elapsed()));
            let peer_wait =
                Some(processor.peer_liveness_timeout.saturating_sub(last_server_frame.elapsed()));
            let hb_wait = Some(processor.heartbeat_every.saturating_sub(last_heartbeat.elapsed()));
            let waits = [
                processor.saves_in(quiet),
                processor.settles_in(),
                tells_in(processor.last_lsn(), told, told_at),
                processor.looks_in(),
                processor.targets.read_in(),
                probe_wait,
                peer_wait,
                hb_wait,
            ];
            // The read below waits no longer than its timeout, and then all this comes again.
            let Some(next) = waits.into_iter().flatten().min().filter(|w| *w < READ_TIMEOUT) else {
                break;
            };
            // A socket takes no wait of zero.
            let next = next.max(Duration::from_millis(1));
            if stream.is_ready_within(next, READ_TIMEOUT)? {
                break;
            }
            quiet += next;
        }
        let Some((tag, payload)) = read_pg_frame_opt(&mut stream, true)? else {
            rows.close_idle();
            if last_server_frame.elapsed() >= processor.peer_liveness_timeout {
                return Err(peer_timed_out());
            }
            let reply_requested =
                !peer_probed && last_server_frame.elapsed() >= processor.peer_probe_after;
            if reply_requested {
                peer_probed = true;
            }
            processor.publish_health(&[]);
            last_heartbeat = Instant::now();
            send_standby_ack(&mut stream, told, reply_requested)?;
            continue;
        };
        last_server_frame = Instant::now();
        peer_probed = false;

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
                        let before = processor.stats.commits;
                        processor.apply_raw_message(&payload[25..])?;
                        let commits = processor.stats.commits;
                        if commits > before {
                            last_heartbeat = Instant::now();
                            if commits.is_multiple_of(COMPACT_EVERY) {
                                processor.targets.compact_all_tiered(default_cdc_threads())?;
                            }
                        } else if last_heartbeat.elapsed() >= processor.heartbeat_every {
                            processor.publish_health(&[]);
                            last_heartbeat = Instant::now();
                        }
                    }
                    b'k' => {
                        rows.close_idle();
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
                        if processor.targets.is_idle() {
                            processor.arrived(wal_end)?;
                        }
                        // A keepalive proves liveness and WAL progression, not a completed sync.
                        processor.publish_health(&[]);
                        last_heartbeat = Instant::now();
                        if payload[17] != 0 {
                            send_standby_ack(&mut stream, told, false)?;
                        }
                    }
                    _ => {}
                }
            }
            // A clean end: the server is shutting down or switching over.
            b'c' => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the server ended the stream",
                ))
            }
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
    use std::path::Path;

    /// A server that answers so many questions and then says nothing more, with its connections still open.
    fn silent_after(answers: usize, row: &'static [u8]) -> PgReplConfig {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut left = answers;
            let mut open = Vec::new();
            for client in listener.incoming() {
                let mut client = client.unwrap();
                let mut len = [0; 4];
                client.read_exact(&mut len).unwrap();
                let mut startup = vec![0; u32::from_be_bytes(len) as usize - 4];
                client.read_exact(&mut startup).unwrap();
                let ready = b"Z\0\0\0\x05I";
                client.write_all(b"R\0\0\0\x08\0\0\0\0").unwrap();
                client.write_all(ready).unwrap();
                let mut head = [0; 5];
                while left > 0 && client.read_exact(&mut head).is_ok() {
                    let len = u32::from_be_bytes(head[1..].try_into().unwrap());
                    let mut text = vec![0; len as usize - 4];
                    client.read_exact(&mut text).unwrap();
                    left -= 1;
                    if text.starts_with(b"SELECT") {
                        client.write_all(row).unwrap();
                    }
                    client.write_all(ready).unwrap();
                }
                open.push(client);
            }
        });
        PgReplConfig {
            host: "127.0.0.1".into(),
            port,
            user: "u".into(),
            password: None,
            database: "d".into(),
            slot: "s".into(),
            publication: "p".into(),
            ssl_mode: SslMode::Disable,
            ssl_root_cert: None,
            expect_server: None,
            kept: Some(Arc::default()),
        }
    }

    #[test]
    fn a_server_that_says_nothing_more_is_not_waited_for() {
        // It has answered the start of a session, and in the second round one question more.
        for answered in [0, 1] {
            let cfg = silent_after(1 + answered, b"D\0\0\0\x0e\0\x01\0\0\0\x040/1F");
            let ask = || log_end_within(&cfg, Duration::from_millis(200));
            for _ in 0..answered {
                assert_eq!(ask().unwrap(), 0x1F);
            }
            let started = Instant::now();
            let e = ask().unwrap_err();
            assert!(is_retryable_stream_error(&e), "{e}");
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    }

    #[test]
    fn a_row_with_too_few_columns_is_not_left_out() {
        let cfg = silent_after(9, b"D\0\0\0\x0e\0\x02\0\0\0\x040/1F");
        let e = log_end_within(&cfg, Duration::from_secs(5)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        let e = query_rows(&cfg, "SELECT 1", true, |_, _| Ok(())).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
    }

    /// Connects to a server without TLS that asks for the password as plain text, and gives the error and what
    /// the server got.
    fn ask_for_plain_password(on: std::net::IpAddr, ssl_mode: SslMode) -> (io::Error, Vec<u8>) {
        let listener = std::net::TcpListener::bind((on, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let message = |client: &mut std::net::TcpStream| {
                let mut len = [0; 4];
                client.read_exact(&mut len).unwrap();
                let mut rest = vec![0; u32::from_be_bytes(len) as usize - 4];
                client.read_exact(&mut rest).unwrap();
                rest
            };
            if message(&mut client).len() == 4 {
                client.write_all(b"N").unwrap();
                message(&mut client);
            }
            client.write_all(b"R\0\0\0\x08\0\0\0\x03").unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let mut got = Vec::new();
            client.read_to_end(&mut got).unwrap();
            got
        });
        let host = on.to_string();
        let password = Some("secret".to_owned());
        let mut cfg = silent_after(0, b"");
        cfg.host = host;
        cfg.port = port;
        cfg.password = password;
        cfg.ssl_mode = ssl_mode;
        (connect_pg(&cfg, false).unwrap_err(), server.join().unwrap())
    }

    #[test]
    fn the_password_does_not_go_through_a_network_as_plain_text() {
        for mode in [SslMode::Prefer, SslMode::Disable] {
            let (_, got) = ask_for_plain_password(std::net::Ipv4Addr::LOCALHOST.into(), mode);
            assert_eq!(got, b"p\0\0\0\x0bsecret\0", "on this computer");
        }
        // The address of this computer in its network. No packet is sent for it.
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        if socket.connect("192.0.2.1:9").is_err() {
            return println!("SKIPPED: this computer has no network");
        }
        let here = socket.local_addr().unwrap().ip();
        let (e, got) = ask_for_plain_password(here, SslMode::Prefer);
        assert_eq!(got, b"");
        for way_out in ["sslmode=require", "scram-sha-256", "sslmode=disable"] {
            assert!(e.to_string().contains(way_out), "{e}");
        }
        assert!(!is_retryable_stream_error(&e), "{e}");
        // Whoever writes this has decided it, for a network that encrypts by itself.
        let (_, got) = ask_for_plain_password(here, SslMode::Disable);
        assert_eq!(got, b"p\0\0\0\x0bsecret\0");
    }

    #[test]
    fn standby_names_are_read_as_the_server_does() {
        for (names, is_in) in [
            ("*", true),
            ("one, *", true),
            ("ANY 1 (one, \"*\")", true),
            ("FIRST 2 (one, Search)", true),
            ("2(one,\"search\")", true),
            ("one, two", false),
            ("\"search, too\", \"(search)\"", false),
            ("ANY 1 (search_2)", false),
        ] {
            assert_eq!(includes_standby(names, "search"), is_in, "{names}");
        }
        // Most connections have no name.
        assert!(!includes_standby("ANY 1 (one, two)", "") && includes_standby("*", ""));
    }

    #[test]
    fn a_history_file_tells_where_a_timeline_ended() {
        let h = "1\t0/3000148\tno recovery target specified\n\n2\t1/A0\tbefore 2026-12-21\n";
        assert_eq!(parse_timeline_end(h, 1), Some(0x300_0148));
        assert_eq!(parse_timeline_end(h, 2), Some(0x1_0000_00A0));
        assert_eq!(parse_timeline_end(h, 3), None);
    }

    #[test]
    fn scram_refuses_more_than_one_million_iterations() {
        let err = pbkdf2_hmac_sha256(b"", b"", 1_000_001).unwrap_err();
        assert_eq!(err.to_string(), "SCRAM requested 1000001 iterations; maximum is 1000000");
    }

    #[test]
    fn wire_encoding_scram_and_ident_validation() {
        assert!(validate_pg_ident("talon_slot_1", "slot").is_ok());
        assert!(validate_pg_ident("bad;drop", "slot").is_err());
        assert!(validate_pg_ident("", "slot").is_err());

        assert!(is_retryable_stream_error(&io::Error::new(io::ErrorKind::UnexpectedEof, "eof")));
        assert!(is_retryable_stream_error(&io::Error::other(
            "PostgreSQL stream error (57P01): terminating connection"
        )));
        assert!(!is_retryable_stream_error(&io::Error::other(
            "START_REPLICATION failed (28P01): password auth failed"
        )));
        assert!(!is_retryable_stream_error(&io::Error::new(io::ErrorKind::InvalidInput, "bad")));
        for kind in [io::ErrorKind::HostUnreachable, io::ErrorKind::NetworkDown] {
            assert!(is_retryable_stream_error(&io::Error::from(kind)));
        }
        let e = connect_tcp("no-such-host.invalid", 5432).unwrap_err();
        assert!(is_retryable_stream_error(&e), "{e}");
        for (msg, lost) in [
            ("START_REPLICATION failed (42704): replication slot \"s\" does not exist", true),
            ("START_REPLICATION failed (55000): can no longer access replication slot \"s\"", true),
            ("START_REPLICATION failed (28P01): password auth failed", false),
            ("query failed (42704): type \"x\" does not exist", false),
        ] {
            assert_eq!(is_slot_lost(&io::Error::other(msg)), lost, "{msg}");
        }

        let msg = encode_startup_message("postgres", "app", true);
        let len = u32::from_be_bytes([msg[0], msg[1], msg[2], msg[3]]) as usize;
        assert_eq!(len, msg.len());
        assert_eq!(u32::from_be_bytes([msg[4], msg[5], msg[6], msg[7]]), 196_608);
        for is_replication in [true, false] {
            let msg = encode_startup_message("postgres", "app", is_replication);
            let name = b"\0application_name\0talonsearch\0";
            assert!(msg.windows(name.len()).any(|w| w == name));
        }

        let ack = encode_standby_status_update(0x100, 0x90, 0x90, 42, false);
        assert_eq!(ack[0], b'd');
        assert_eq!(ack[5], b'r');
        assert_eq!(ack.len(), 39);

        // RFC 7677 SCRAM-SHA-256 test vector check (PBKDF2-HMAC-SHA256)
        let salt = decode_base64("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let dk = pbkdf2_hmac_sha256(b"pencil", &salt, 4096).unwrap();
        let client_key = hmac_sha256(&dk, b"Client Key");
        let stored_key: [u8; 32] =
            digest::digest(&digest::SHA256, &client_key).as_ref().try_into().unwrap();
        let auth_msg = "n=user,r=rOprNGfwEbeRWgbNEkqO,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096,c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let client_sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
        let mut proof = [0u8; 32];
        for i in 0..32 {
            proof[i] = client_key[i] ^ client_sig[i];
        }
        assert_eq!(encode_base64(&proof), "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=");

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

    #[test]
    fn pg_repl_config_redacts_password_in_debug_and_zeroizes_on_drop() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<PgReplConfig>();

        let secret = "pg-s3cr3t-p@ss";
        let mut cfg = PgReplConfig {
            host: "127.0.0.1".into(),
            port: 5432,
            user: "repl".into(),
            password: Some(secret.into()),
            database: "app".into(),
            slot: "s".into(),
            publication: "p".into(),
            ssl_mode: SslMode::Prefer,
            ssl_root_cert: None,
            expect_server: None,
            kept: None,
        };
        let debug = format!("{cfg:?}");
        assert!(!debug.contains(secret), "debug output leaked password: {debug}");
        assert!(debug.contains("[REDACTED]"), "debug output missing redaction marker: {debug}");

        cfg.password = None;
        let no_pw_debug = format!("{cfg:?}");
        assert!(no_pw_debug.contains("password: None"), "{no_pw_debug}");
        assert!(!no_pw_debug.contains("[REDACTED]"), "{no_pw_debug}");
    }

    fn pg_data_row(cols: &[&str]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&(cols.len() as u16).to_be_bytes());
        for col in cols {
            body.extend_from_slice(&(col.len() as i32).to_be_bytes());
            body.extend_from_slice(col.as_bytes());
        }
        let mut frame = Vec::with_capacity(5 + body.len());
        frame.push(b'D');
        frame.extend_from_slice(&((4 + body.len()) as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        frame
    }

    fn pg_row_desc(col_name: &str) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&1u16.to_be_bytes());
        body.extend_from_slice(col_name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0u32.to_be_bytes()); // table oid
        body.extend_from_slice(&1u16.to_be_bytes()); // col num
        body.extend_from_slice(&25u32.to_be_bytes()); // text oid
        body.extend_from_slice(&(-1i16).to_be_bytes()); // size
        body.extend_from_slice(&(-1i32).to_be_bytes()); // modifier
        body.extend_from_slice(&0u16.to_be_bytes()); // format
        let mut frame = Vec::with_capacity(5 + body.len());
        frame.push(b'T');
        frame.extend_from_slice(&((4 + body.len()) as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        frame
    }

    #[test]
    fn expect_server_is_enforced_on_sql_helper_connections() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let saw_user_sql = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&saw_user_sql);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(mut client) = client else { break };
                let mut len = [0u8; 4];
                if client.read_exact(&mut len).is_err() {
                    continue;
                }
                let mut startup = vec![0u8; u32::from_be_bytes(len) as usize - 4];
                if client.read_exact(&mut startup).is_err() {
                    continue;
                }
                let ready = b"Z\0\0\0\x05I";
                let _ = client.write_all(b"R\0\0\0\x08\0\0\0\0");
                let _ = client.write_all(ready);
                let mut head = [0u8; 5];
                while client.read_exact(&mut head).is_ok() {
                    let tag = head[0];
                    let msg_len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
                    let mut body = vec![0u8; msg_len - 4];
                    if client.read_exact(&mut body).is_err() {
                        break;
                    }
                    match tag {
                        b'Q' => {
                            let sql = String::from_utf8_lossy(&body);
                            if sql.contains("pg_postmaster_start_time") {
                                let _ =
                                    client.write_all(&pg_data_row(&["1700000000.123", "false"]));
                            } else if sql.contains("pg_current_wal_insert_lsn") {
                                let _ = client.write_all(&pg_data_row(&["0/2A"]));
                            } else if sql.contains("USER_MARKER") {
                                flag.store(true, Ordering::SeqCst);
                                let _ = client.write_all(&pg_row_desc("val"));
                                let _ = client.write_all(&pg_data_row(&["matched"]));
                            }
                            let _ = client.write_all(ready);
                        }
                        b'P' => {
                            let sql = String::from_utf8_lossy(&body);
                            if sql.contains("USER_MARKER") {
                                flag.store(true, Ordering::SeqCst);
                            }
                        }
                        b'S' => {
                            let _ = client.write_all(&pg_row_desc("val"));
                            let _ = client.write_all(&pg_data_row(&["matched"]));
                            let _ = client.write_all(ready);
                        }
                        b'X' => break,
                        _ => {}
                    }
                }
            }
        });

        let matching = ServerIdentity {
            system: "sys-1".into(),
            timeline: 1,
            instance: "1700000000.123".into(),
            is_standby: false,
        };
        let wrong_instance =
            ServerIdentity { instance: "1700009999.000".into(), ..matching.clone() };
        let promoted = ServerIdentity { is_standby: true, ..matching.clone() };

        let base_cfg = |expect: ServerIdentity| PgReplConfig {
            host: "127.0.0.1".into(),
            port,
            user: "u".into(),
            password: None,
            database: "d".into(),
            slot: "s".into(),
            publication: "p".into(),
            ssl_mode: SslMode::Disable,
            ssl_root_cert: None,
            expect_server: Some(expect),
            kept: None,
        };

        // Mismatched instance or standby-role flip must reject SQL helpers before sending user SQL.
        for bad in [wrong_instance, promoted] {
            let cfg = base_cfg(bad);
            for writable in [false, true] {
                let err =
                    query_rows(&cfg, "SELECT 'USER_MARKER'", writable, |_, _| Ok(())).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted, "{err}");
            }
            let err = slot_position(&cfg).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted, "{err}");
            let err = log_end(&cfg).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted, "{err}");
        }
        assert!(
            !saw_user_sql.load(Ordering::SeqCst),
            "user SQL must never reach a mismatched server"
        );

        // Matching server identity succeeds across read-only query, writable query, and log_end.
        let ok_cfg = base_cfg(matching);
        for writable in [false, true] {
            let mut got = Vec::new();
            query_rows(&ok_cfg, "SELECT 'USER_MARKER'", writable, |_, row| {
                got.push(row);
                Ok(())
            })
            .unwrap();
            assert_eq!(got, vec![vec![Some("matched".to_owned())]]);
        }
        assert_eq!(log_end(&ok_cfg).unwrap(), 0x2A);
        assert!(saw_user_sql.load(Ordering::SeqCst));
    }

    #[test]
    fn long_transaction_advances_only_heartbeat_before_commit_and_acceptance_keeps_last_sync_ms() {
        use std::sync::mpsc;
        use talonsearch_core::{IndexSchema, TalonEngine, WriterHealthState};

        fn pg_frame(tag: u8, body: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(5 + body.len());
            out.push(tag);
            out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
            out.extend_from_slice(body);
            out
        }
        fn xlog_data(wal_start: u64, pgoutput_msg: &[u8]) -> Vec<u8> {
            let mut body = Vec::with_capacity(25 + pgoutput_msg.len());
            body.push(b'w');
            body.extend_from_slice(&wal_start.to_be_bytes());
            body.extend_from_slice(&wal_start.to_be_bytes());
            body.extend_from_slice(&0i64.to_be_bytes());
            body.extend_from_slice(pgoutput_msg);
            pg_frame(b'd', &body)
        }
        fn accept_within(
            listener: &std::net::TcpListener,
            timeout: Duration,
        ) -> Option<std::net::TcpStream> {
            let _ = listener.set_nonblocking(true);
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(timeout));
                        return Some(stream);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return None,
                }
            }
            None
        }
        let read_startup = |client: &mut std::net::TcpStream| -> io::Result<()> {
            let mut len = [0; 4];
            client.read_exact(&mut len)?;
            let mut buf = vec![0; u32::from_be_bytes(len) as usize - 4];
            client.read_exact(&mut buf)
        };
        let read_msg = |client: &mut std::net::TcpStream| -> io::Result<u8> {
            let mut head = [0; 5];
            client.read_exact(&mut head)?;
            let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
            let mut buf = vec![0; len - 4];
            client.read_exact(&mut buf)?;
            Ok(head[0])
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (srv_go, wait_srv_go) = mpsc::channel();
        let (mid_tx_ready, wait_mid_tx) = mpsc::channel();
        let (send_commit, wait_commit) = mpsc::channel();

        let srv = std::thread::spawn(move || {
            let Some(mut repl) = accept_within(&listener, Duration::from_secs(5)) else { return };
            if read_startup(&mut repl).is_err() {
                return;
            }
            if repl.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I").is_err() {
                return;
            }
            if read_msg(&mut repl).ok() != Some(b'Q') {
                return;
            }
            if repl.write_all(&pg_frame(b'C', b"SELECT 0\0")).is_err()
                || repl.write_all(b"Z\0\0\0\x05I").is_err()
            {
                return;
            }
            if read_msg(&mut repl).ok() != Some(b'Q') {
                return;
            }
            if repl.write_all(&pg_frame(b'W', &[0, 0, 0])).is_err() {
                return;
            }

            let Some(mut check) = accept_within(&listener, Duration::from_secs(5)) else { return };
            let check_srv = std::thread::spawn(move || {
                if read_startup(&mut check).is_err() {
                    return;
                }
                let _ = check.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I");
                let mut head = [0; 5];
                while check.read_exact(&mut head).is_ok() {
                    let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
                    let mut buf = vec![0; len - 4];
                    if check.read_exact(&mut buf).is_err() {
                        break;
                    }
                    if matches!(head[0], b'Q' | b'S') {
                        let _ = check.write_all(&pg_frame(b'C', b"SELECT 0\0"));
                        let _ = check.write_all(b"Z\0\0\0\x05I");
                    }
                }
            });

            let mut begin = vec![b'B'];
            begin.extend_from_slice(&0x2000u64.to_be_bytes());
            begin.extend_from_slice(&0i64.to_be_bytes());
            begin.extend_from_slice(&1u32.to_be_bytes());
            let _ = repl.write_all(&xlog_data(0x1F00, &begin));

            let mut rel = vec![b'R'];
            rel.extend_from_slice(&1u32.to_be_bytes());
            rel.extend_from_slice(b"public\0t\0");
            rel.push(b'd');
            rel.extend_from_slice(&2u16.to_be_bytes());
            rel.push(1);
            rel.extend_from_slice(b"id\0");
            rel.extend_from_slice(&20u32.to_be_bytes());
            rel.extend_from_slice(&(-1i32).to_be_bytes());
            rel.push(0);
            rel.extend_from_slice(b"title\0");
            rel.extend_from_slice(&25u32.to_be_bytes());
            rel.extend_from_slice(&(-1i32).to_be_bytes());
            let _ = repl.write_all(&xlog_data(0x1F10, &rel));

            let insert_row = |id: &str| {
                let mut msg = vec![b'I'];
                msg.extend_from_slice(&1u32.to_be_bytes());
                msg.push(b'N');
                msg.extend_from_slice(&2u16.to_be_bytes());
                msg.push(b't');
                msg.extend_from_slice(&(id.len() as u32).to_be_bytes());
                msg.extend_from_slice(id.as_bytes());
                msg.push(b't');
                msg.extend_from_slice(&3u32.to_be_bytes());
                msg.extend_from_slice(b"mug");
                msg
            };
            let _ = repl.write_all(&xlog_data(0x1F20, &insert_row("1")));
            if wait_srv_go.recv_timeout(Duration::from_secs(5)).is_err() {
                let _ = check_srv.join();
                return;
            }
            std::thread::sleep(Duration::from_millis(35));
            let _ = repl.write_all(&xlog_data(0x1F30, &insert_row("2")));
            let _ = mid_tx_ready.send(());
            if wait_commit.recv_timeout(Duration::from_secs(5)).is_err() {
                let _ = check_srv.join();
                return;
            }

            let mut commit = vec![b'C', 0];
            commit.extend_from_slice(&0x2000u64.to_be_bytes());
            commit.extend_from_slice(&0x2040u64.to_be_bytes());
            commit.extend_from_slice(&0i64.to_be_bytes());
            let _ = repl.write_all(&xlog_data(0x2040, &commit));
            let _ = repl.write_all(&pg_frame(b'c', &[]));
            let _ = check_srv.join();
        });

        let dir = std::env::temp_dir().join(format!("talon_pg_wire_hb_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = Arc::new(TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap());
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let seeded_sync = 1_700_000_000_000u64;
        engine.set_writer_health(WriterHealthState::Stale, 100, seeded_sync, 0x1000);

        let map =
            TableMapping { schema: "public".into(), table: "t".into(), ..TableMapping::default() };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        proc.set_heartbeat_every(Duration::from_millis(15));
        let cfg = PgReplConfig {
            host: "127.0.0.1".into(),
            port,
            user: "u".into(),
            password: None,
            database: "d".into(),
            slot: "s".into(),
            publication: "p".into(),
            ssl_mode: SslMode::Disable,
            ssl_root_cert: None,
            expect_server: None,
            kept: None,
        };

        let (stream_started, wait_stream_started) = mpsc::channel();
        let observer_dir = dir.clone();
        let observer = std::thread::spawn(move || {
            let obs_reader = TalonEngine::open_read_only_live(&observer_dir).unwrap();
            let accepted_hb = wait_stream_started
                .recv_timeout(Duration::from_secs(5))
                .expect("stream did not start within 5s");
            wait_mid_tx
                .recv_timeout(Duration::from_secs(5))
                .expect("mid-tx signal not received within 5s");
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut mid = obs_reader.writer_health().unwrap();
            while mid.heartbeat_ms <= accepted_hb && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
                mid = obs_reader.writer_health().unwrap();
            }
            assert!(mid.heartbeat_ms > accepted_hb, "mid-tx heartbeat must advance");
            assert_eq!(
                mid.last_sync_ms, seeded_sync,
                "mid-tx heartbeat must preserve last_sync_ms"
            );
            assert_eq!(mid.source_lsn, 0x1000, "mid-tx heartbeat must preserve source_lsn");
            let _ = send_commit.send(());
        });

        let stream_res = {
            let mut on_stream = || {
                let h = reader.writer_health().unwrap();
                assert_eq!(h.state, WriterHealthState::Ready);
                assert_eq!(
                    h.last_sync_ms, seeded_sync,
                    "stream acceptance must preserve last_sync_ms"
                );
                let _ = srv_go.send(());
                let _ = stream_started.send(h.heartbeat_ms);
            };
            run_replication_stream(&cfg, &mut proc, &mut on_stream)
        };
        drop(stream_started);
        drop(srv_go);
        let stream_err = stream_res.expect_err("mock CopyDone must end stream with UnexpectedEof");
        assert_eq!(
            stream_err.kind(),
            io::ErrorKind::UnexpectedEof,
            "unexpected stream error before CopyDone: {stream_err}"
        );
        observer.join().unwrap();
        srv.join().unwrap();

        let after = reader.writer_health().unwrap();
        assert_eq!(after.source_lsn, 0x2040);
        assert!(after.last_sync_ms > seeded_sync, "commit must advance last_sync_ms");

        drop((proc, reader, engine));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn advancing_keepalive_updates_cursor_without_advancing_last_sync_ms() {
        use std::sync::{mpsc, Arc};
        use talonsearch_core::{IndexSchema, TalonEngine, WriterHealthState};

        fn pg_frame(tag: u8, body: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(5 + body.len());
            out.push(tag);
            out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
            out.extend_from_slice(body);
            out
        }
        fn keepalive(wal_end: u64) -> Vec<u8> {
            let mut body = Vec::with_capacity(18);
            body.push(b'k');
            body.extend_from_slice(&wal_end.to_be_bytes());
            body.extend_from_slice(&0i64.to_be_bytes());
            body.push(0); // reply not requested
            pg_frame(b'd', &body)
        }
        fn xlog_data(lsn: u64, pgoutput_msg: &[u8]) -> Vec<u8> {
            let mut body = Vec::with_capacity(25 + pgoutput_msg.len());
            body.push(b'w');
            body.extend_from_slice(&lsn.to_be_bytes());
            body.extend_from_slice(&lsn.to_be_bytes());
            body.extend_from_slice(&0i64.to_be_bytes());
            body.extend_from_slice(pgoutput_msg);
            pg_frame(b'd', &body)
        }
        fn accept_within(
            listener: &std::net::TcpListener,
            timeout: Duration,
        ) -> Option<std::net::TcpStream> {
            let _ = listener.set_nonblocking(true);
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(timeout));
                        return Some(stream);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return None,
                }
            }
            None
        }
        let read_startup = |client: &mut std::net::TcpStream| -> io::Result<()> {
            let mut len = [0; 4];
            client.read_exact(&mut len)?;
            let mut buf = vec![0; u32::from_be_bytes(len) as usize - 4];
            client.read_exact(&mut buf)
        };
        let read_msg = |client: &mut std::net::TcpStream| -> io::Result<u8> {
            let mut head = [0; 5];
            client.read_exact(&mut head)?;
            let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
            let mut buf = vec![0; len - 4];
            client.read_exact(&mut buf)?;
            Ok(head[0])
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send_commit, wait_commit) = mpsc::channel();
        let (ka_sent, wait_ka_sent) = mpsc::channel();

        let srv = std::thread::spawn(move || {
            let Some(mut repl) = accept_within(&listener, Duration::from_secs(5)) else { return };
            if read_startup(&mut repl).is_err()
                || repl.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I").is_err()
                || read_msg(&mut repl).ok() != Some(b'Q')
                || repl.write_all(&pg_frame(b'C', b"SELECT 0\0")).is_err()
                || repl.write_all(b"Z\0\0\0\x05I").is_err()
                || read_msg(&mut repl).ok() != Some(b'Q')
                || repl.write_all(&pg_frame(b'W', &[0, 0, 0])).is_err()
            {
                return;
            }
            let Some(mut check) = accept_within(&listener, Duration::from_secs(5)) else { return };
            let check_srv = std::thread::spawn(move || {
                if read_startup(&mut check).is_err() {
                    return;
                }
                let _ = check.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I");
                let mut head = [0; 5];
                while check.read_exact(&mut head).is_ok() {
                    let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
                    let mut buf = vec![0; len - 4];
                    if check.read_exact(&mut buf).is_err() {
                        break;
                    }
                    if matches!(head[0], b'Q' | b'S') {
                        let _ = check.write_all(&pg_frame(b'C', b"SELECT 0\0"));
                        let _ = check.write_all(b"Z\0\0\0\x05I");
                    }
                }
            });

            // Send an advancing keepalive before any commit arrives.
            let _ = repl.write_all(&keepalive(0x1500));
            let _ = ka_sent.send(());
            if wait_commit.recv_timeout(Duration::from_secs(5)).is_err() {
                let _ = check_srv.join();
                return;
            }

            // Follow with an actual applied mapped-row commit.
            let mut begin = vec![b'B'];
            begin.extend_from_slice(&0x2000u64.to_be_bytes());
            begin.extend_from_slice(&0i64.to_be_bytes());
            begin.extend_from_slice(&1u32.to_be_bytes());
            let _ = repl.write_all(&xlog_data(0x1F00, &begin));
            let mut rel = vec![b'R'];
            rel.extend_from_slice(&1u32.to_be_bytes());
            rel.extend_from_slice(b"public\0t\0");
            rel.push(b'd');
            rel.extend_from_slice(&2u16.to_be_bytes());
            rel.push(1);
            rel.extend_from_slice(b"id\0");
            rel.extend_from_slice(&20u32.to_be_bytes());
            rel.extend_from_slice(&(-1i32).to_be_bytes());
            rel.push(0);
            rel.extend_from_slice(b"title\0");
            rel.extend_from_slice(&25u32.to_be_bytes());
            rel.extend_from_slice(&(-1i32).to_be_bytes());
            let _ = repl.write_all(&xlog_data(0x1F10, &rel));
            let mut ins = vec![b'I'];
            ins.extend_from_slice(&1u32.to_be_bytes());
            ins.push(b'N');
            ins.extend_from_slice(&2u16.to_be_bytes());
            ins.push(b't');
            ins.extend_from_slice(&1u32.to_be_bytes());
            ins.extend_from_slice(b"1");
            ins.push(b't');
            ins.extend_from_slice(&3u32.to_be_bytes());
            ins.extend_from_slice(b"mug");
            let _ = repl.write_all(&xlog_data(0x1F20, &ins));
            let mut commit = vec![b'C', 0];
            commit.extend_from_slice(&0x2000u64.to_be_bytes());
            commit.extend_from_slice(&0x2040u64.to_be_bytes());
            commit.extend_from_slice(&0i64.to_be_bytes());
            let _ = repl.write_all(&xlog_data(0x2040, &commit));
            let _ = repl.write_all(&pg_frame(b'c', &[]));
            let _ = check_srv.join();
        });

        let dir =
            std::env::temp_dir().join(format!("talon_pg_wire_ka_nosync_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = Arc::new(TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap());
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        // Fresh session: last_sync_ms == 0, source_lsn == 0.
        engine.record_stream_health(false, WriterHealthState::Stale, 100, false, None);

        let map =
            TableMapping { schema: "public".into(), table: "t".into(), ..TableMapping::default() };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        let cfg = PgReplConfig {
            host: "127.0.0.1".into(),
            port,
            user: "u".into(),
            password: None,
            database: "d".into(),
            slot: "s".into(),
            publication: "p".into(),
            ssl_mode: SslMode::Disable,
            ssl_root_cert: None,
            expect_server: None,
            kept: None,
        };

        let obs_dir = dir.clone();
        let obs = std::thread::spawn(move || {
            let obs_reader = TalonEngine::open_read_only_live(&obs_dir).unwrap();
            wait_ka_sent.recv_timeout(Duration::from_secs(5)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut h = obs_reader.writer_health().unwrap();
            while h.source_lsn != 0x1500 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
                h = obs_reader.writer_health().unwrap();
            }
            assert_eq!(h.state, WriterHealthState::Ready);
            assert_eq!(h.source_lsn, 0x1500, "keepalive must advance source_lsn");
            assert!(h.heartbeat_ms > 100, "keepalive must advance heartbeat_ms");
            assert_eq!(
                h.last_sync_ms, 0,
                "advancing keepalive must NOT advance last_sync_ms without an applied sync"
            );
            let _ = send_commit.send(());
        });

        let mut on_stream = || {};
        let stream_err = run_replication_stream(&cfg, &mut proc, &mut on_stream)
            .expect_err("mock CopyDone must end stream with UnexpectedEof");
        assert_eq!(stream_err.kind(), io::ErrorKind::UnexpectedEof);
        obs.join().unwrap();
        srv.join().unwrap();

        let after = reader.writer_health().unwrap();
        assert_eq!(after.source_lsn, 0x2040);
        assert!(after.last_sync_ms > 0, "subsequent applied commit must advance last_sync_ms");

        drop((proc, reader, engine));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peer_liveness_probes_idle_peer_and_times_out_silent_peer() {
        use std::sync::{mpsc, Arc};
        use talonsearch_core::{IndexSchema, TalonEngine, WriterHealthState};

        fn pg_frame(tag: u8, body: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(5 + body.len());
            out.push(tag);
            out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
            out.extend_from_slice(body);
            out
        }
        fn keepalive(wal_end: u64) -> Vec<u8> {
            let mut body = Vec::with_capacity(18);
            body.push(b'k');
            body.extend_from_slice(&wal_end.to_be_bytes());
            body.extend_from_slice(&0i64.to_be_bytes());
            body.push(0);
            pg_frame(b'd', &body)
        }
        fn accept_within(
            listener: &std::net::TcpListener,
            timeout: Duration,
        ) -> Option<std::net::TcpStream> {
            let _ = listener.set_nonblocking(true);
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(timeout));
                        return Some(stream);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return None,
                }
            }
            None
        }
        fn read_startup(client: &mut std::net::TcpStream) -> io::Result<()> {
            let mut len = [0; 4];
            client.read_exact(&mut len)?;
            let mut buf = vec![0; u32::from_be_bytes(len) as usize - 4];
            client.read_exact(&mut buf)
        }
        fn read_msg(client: &mut std::net::TcpStream) -> io::Result<(u8, Vec<u8>)> {
            let mut head = [0; 5];
            client.read_exact(&mut head)?;
            let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
            let mut buf = vec![0; len - 4];
            client.read_exact(&mut buf)?;
            Ok((head[0], buf))
        }
        fn start_session(
            listener: &std::net::TcpListener,
        ) -> Option<(std::net::TcpStream, std::thread::JoinHandle<()>)> {
            let mut repl = accept_within(listener, Duration::from_secs(5))?;
            read_startup(&mut repl).ok()?;
            repl.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I").ok()?;
            if read_msg(&mut repl).ok()?.0 != b'Q' {
                return None;
            }
            repl.write_all(&pg_frame(b'C', b"SELECT 0\0")).ok()?;
            repl.write_all(b"Z\0\0\0\x05I").ok()?;
            if read_msg(&mut repl).ok()?.0 != b'Q' {
                return None;
            }
            repl.write_all(&pg_frame(b'W', &[0, 0, 0])).ok()?;
            let mut check = accept_within(listener, Duration::from_secs(5))?;
            let check_srv = std::thread::spawn(move || {
                if read_startup(&mut check).is_err() {
                    return;
                }
                let _ = check.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I");
                while let Ok((tag, _)) = read_msg(&mut check) {
                    if matches!(tag, b'Q' | b'S') {
                        let _ = check.write_all(&pg_frame(b'C', b"SELECT 0\0"));
                        let _ = check.write_all(b"Z\0\0\0\x05I");
                    }
                }
            });
            Some((repl, check_srv))
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (silent_done_tx, silent_done_rx) = mpsc::channel();
        let (probes_tx, probes_rx) = mpsc::channel();

        let srv = std::thread::spawn(move || {
            // Session 1: idle peer answers `reply_requested = true` probes with PrimaryKeepalive
            // across longer than `peer_liveness_timeout` (120ms), then ends cleanly on CopyDone.
            let Some((mut repl1, check1)) = start_session(&listener) else { return };
            let mut answered = 0usize;
            while answered < 5 {
                let Ok((tag, payload)) = read_msg(&mut repl1) else { break };
                if tag == b'd' && payload.len() >= 34 && payload[0] == b'r' && payload[33] == 1 {
                    answered += 1;
                    let _ = repl1.write_all(&keepalive(0x1200 + (answered as u64) * 0x10));
                }
            }
            let _ = probes_tx.send(answered);
            let _ = repl1.write_all(&pg_frame(b'c', &[]));
            drop(repl1);
            let _ = check1.join();

            // Session 2: peer receives the probe (`reply_requested = 1`) and withholds any frame.
            let Some((mut repl2, check2)) = start_session(&listener) else { return };
            let mut saw_probe = false;
            while let Ok((tag, payload)) = read_msg(&mut repl2) {
                if tag == b'd' && payload.len() >= 34 && payload[0] == b'r' && payload[33] == 1 {
                    saw_probe = true;
                    break;
                }
            }
            let _ = probes_tx.send(usize::from(saw_probe));
            let _ = silent_done_rx.recv_timeout(Duration::from_secs(5));
            drop(repl2);
            let _ = check2.join();
        });

        let dir =
            std::env::temp_dir().join(format!("talon_pg_peer_liveness_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = Arc::new(TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap());
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        engine.record_stream_health(false, WriterHealthState::Stale, 100, false, None);

        let map =
            TableMapping { schema: "public".into(), table: "t".into(), ..TableMapping::default() };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        proc.set_heartbeat_every(Duration::from_millis(25));
        proc.set_peer_probe_after(Duration::from_millis(30));
        proc.set_peer_liveness_timeout(Duration::from_millis(120));

        let cfg = PgReplConfig {
            host: "127.0.0.1".into(),
            port,
            user: "u".into(),
            password: None,
            database: "d".into(),
            slot: "s".into(),
            publication: "p".into(),
            ssl_mode: SslMode::Disable,
            ssl_root_cert: None,
            expect_server: None,
            kept: None,
        };

        // Session 1 stays healthy past peer_liveness_timeout because the peer answers probes.
        let mut on_stream = || {};
        let err1 = run_replication_stream(&cfg, &mut proc, &mut on_stream)
            .expect_err("mock CopyDone ends session 1 with UnexpectedEof");
        assert_eq!(err1.kind(), io::ErrorKind::UnexpectedEof, "unexpected err1: {err1}");
        assert_eq!(probes_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 5);
        let h1 = reader.writer_health().unwrap();
        assert_eq!(h1.state, WriterHealthState::Ready);
        assert_eq!(h1.source_lsn, 0x1250);
        assert_eq!(h1.last_sync_ms, 0, "probe keepalives must not advance last_sync_ms");

        // Session 2 withholds frames after probe and times out into the Stale/reconnect path.
        let map2 =
            TableMapping { schema: "public".into(), table: "t".into(), ..TableMapping::default() };
        let mut proc2 = CdcProcessor::new_multi(vec![(map2, Arc::clone(&engine))], None).unwrap();
        proc2.set_heartbeat_every(Duration::from_millis(25));
        proc2.set_peer_probe_after(Duration::from_millis(30));
        proc2.set_peer_liveness_timeout(Duration::from_millis(120));
        let started = Instant::now();
        let err2 = run_replication_stream(&cfg, &mut proc2, &mut on_stream)
            .expect_err("silent PostgreSQL peer must time out instead of publishing Ready forever");
        let elapsed = started.elapsed();
        assert_eq!(err2.kind(), io::ErrorKind::TimedOut, "expected TimedOut, got {err2}");
        assert!(
            talonsearch_cdc_common::is_connection_error(&err2),
            "peer timeout must trigger stale/reconnect path"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "silent peer should time out promptly, took {elapsed:?}"
        );
        assert_eq!(probes_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        engine.record_stream_health(false, WriterHealthState::Stale, 999, false, None);
        assert_eq!(reader.writer_health().unwrap().state, WriterHealthState::Stale);

        let _ = silent_done_tx.send(());
        srv.join().unwrap();
        drop((proc, reader, engine));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
