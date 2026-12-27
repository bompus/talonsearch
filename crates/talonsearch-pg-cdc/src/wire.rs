//! Synchronous PostgreSQL v3 wire-protocol client with TLS (`rustls`), `SCRAM-SHA-256`
//! authentication, snapshot-consistent `COPY ... TO STDOUT` initial backfill, and
//! `replication=database` logical streaming (`pgoutput` v1).

use crate::limit::Limit;
use crate::pgoutput::{format_lsn, parse_lsn};
use crate::{pg_kind, CdcProcessor, TableMapping};
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::{digest, hmac, pbkdf2};
use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use talonsearch_cdc_common::followed::{OnRow, ReadRows};
use talonsearch_cdc_common::net::{keep_connected, DbStream as PgStream};
use talonsearch_cdc_common::{
    connect_within, decode_base64, encode_base64, is_connection_error, parse_db_url,
    validate_backfill_where, Column, RowReader,
};
pub use talonsearch_cdc_common::{ParsedDbUrl as ParsedPgUrl, SslMode};
use talonsearch_core::doc::DocInput;

const PG_EPOCH_UNIX_SECS: i64 = 946_684_800;
const PG_SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
const BACKFILL_SEGMENT_BATCH: usize = 65_536;

/// Parses a `postgres://` or `postgresql://` connection URI without external URL crates.
pub fn parse_pg_url(url: &str) -> io::Result<ParsedPgUrl> {
    parse_db_url(url, &["postgres://", "postgresql://"], &["sslmode"], &["sslrootcert"])
}

/// Which servers of an address are wanted, as `target_session_attrs` names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Servers {
    #[default]
    Primary,
    Standby,
    PreferStandby,
    Any,
}

impl Servers {
    pub fn parse(text: &str) -> io::Result<Self> {
        Ok(match text {
            "primary" | "read-write" => Self::Primary,
            "standby" | "read-only" => Self::Standby,
            "prefer-standby" => Self::PreferStandby,
            "any" => Self::Any,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "target_session_attrs is `{text}`, and can be primary, standby, prefer-standby or any"
                    ),
                ))
            }
        })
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
    /// Read and stream only from this server state, as `server_identity` returned it. A different one ends the
    /// session as a dropped connection does.
    pub expect_server: Option<ServerIdentity>,
    /// Further servers of the address. Queries go to the first one of the kind that `servers` names.
    pub others: Vec<(String, u16)>,
    /// All servers of the address, which stays when one of them is chosen.
    pub address: String,
    pub servers: Option<Servers>,
    /// Ends the session once the saved position is past this one, from which another server can be
    /// followed. 0 for never.
    pub leave_at: Option<Arc<AtomicU64>>,
}

impl PgReplConfig {
    /// One for each server of the address, whatever its kind.
    pub fn each(&self) -> Vec<Self> {
        let first = std::iter::once((self.host.clone(), self.port));
        first
            .chain(self.others.iter().cloned())
            .map(|(host, port)| Self {
                host,
                port,
                others: Vec::new(),
                servers: None,
                ..self.clone()
            })
            .collect()
    }

    /// How long this server may take to answer. One of several must not keep the others waiting.
    pub fn within(&self) -> Option<Duration> {
        self.address.contains(',').then_some(Duration::from_secs(5))
    }
}

/// Which database cluster a server belongs to, and which timeline it is on. Every promotion of a
/// standby starts a new timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerIdentity {
    /// The same for a primary and its standbys.
    pub system: String,
    /// The branch of the history, which a promotion starts.
    pub timeline: u32,
    /// When the server was started, which no other one has.
    pub instance: String,
    pub is_standby: bool,
}

/// A replication slot of a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub name: String,
    /// It has the changes from here on.
    pub position: u64,
    /// `false` for one that is lost, and for a copy on a standby.
    pub is_usable: bool,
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
/// the position that a standby has received too.
fn send_standby_ack(stream: &mut PgStream, lsn: u64) -> io::Result<()> {
    let ack = encode_standby_status_update(lsn, lsn, lsn, pg_now_micros(), false);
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

// --- Pure-Rust SCRAM-SHA-256 (RFC 5802 / 7677) using ring ---

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&k, msg).as_ref().try_into().expect("HMAC-SHA256 tag is 32 bytes")
}

fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    let iters = NonZeroU32::new(iterations.max(1)).expect("non-zero iterations");
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, iters, salt, password, &mut out);
    out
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

    let salted_pw = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iters);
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
    let kind = match cfg.servers {
        _ if cfg.expect_server.is_some() => None,
        None | Some(Servers::Any) => None,
        kind => kind,
    };
    if cfg.others.is_empty() && kind.is_none() {
        return connect_one(cfg, replication);
    }
    // Of the kind, else any that a preference allows.
    let mut second = None;
    let mut last = io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "no server is of the kind that target_session_attrs names",
    );
    for at in cfg.each() {
        let opened = connect_one(&at, replication).and_then(|mut stream| {
            let is_standby = kind.is_some() && is_in_recovery(&mut stream)?;
            Ok((stream, is_standby))
        });
        match (opened, kind) {
            (Err(e), _) => last = e,
            (Ok((stream, _)), None) => return Ok(stream),
            (Ok((stream, is_standby)), Some(kind)) => {
                if is_standby == (kind != Servers::Primary) {
                    return Ok(stream);
                }
                if kind == Servers::PreferStandby {
                    second.get_or_insert(stream);
                }
            }
        }
    }
    second.ok_or(last)
}

fn is_in_recovery(stream: &mut PgStream) -> io::Result<bool> {
    let answer = column(stream, "SELECT pg_is_in_recovery()::text")?;
    Ok(answer.first().is_some_and(|a| a == "true"))
}

fn connect_one(cfg: &PgReplConfig, replication: bool) -> io::Result<PgStream> {
    let tcp = connect_within(&cfg.host, cfg.port, cfg.within())?;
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

fn build_backfill_copy_sql(m: &TableMapping, select: &[Column]) -> io::Result<String> {
    validate_pg_ident(&m.schema, "schema")?;
    validate_pg_ident(&m.table, "table")?;
    let where_clause = if let Some(ref expr) = m.backfill_where {
        validate_backfill_where(expr)?;
        format!(" WHERE ({})", expr.trim())
    } else {
        String::new()
    };
    let cols: Vec<String> = select.iter().map(|c| quote_pg_ident(&c.name)).collect();
    Ok(format!(
        "COPY (SELECT {} FROM \"{}\".\"{}\"{}) TO STDOUT (FORMAT csv, HEADER false, NULL '\\N')",
        cols.join(", "),
        m.schema,
        m.table,
        where_clause
    ))
}

/// Quotes any identifier for use in SQL.
pub fn quote_pg_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn query_table_columns(stream: &mut PgStream, m: &TableMapping) -> io::Result<Vec<Column>> {
    validate_pg_ident(&m.schema, "schema")?;
    validate_pg_ident(&m.table, "table")?;
    let sql = format!(
        "SELECT attname, atttypid::int8 FROM pg_attribute WHERE attrelid = '\"{}\".\"{}\"'::regclass AND attnum > 0 AND NOT attisdropped ORDER BY attnum",
        m.schema, m.table
    );
    write_simple_query(stream, &sql)?;
    let (rows, err) = wait_for_query_rows(stream)?;
    if let Some((c, msg)) = err {
        return Err(io::Error::other(format!("cannot read table columns ({c}): {msg}")));
    }
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let mut it = r.into_iter();
            let name = it.next()??;
            let oid = it.next()??.parse().ok()?;
            Some(Column { name, kind: pg_kind(oid) })
        })
        .collect())
}

/// Runs one SQL query and passes each row to `on_row` as it arrives. The session can only read
/// unless `writable`.
pub fn query_rows(
    cfg: &PgReplConfig,
    sql: &str,
    writable: bool,
    on_row: impl FnMut(&[Column], Vec<Option<String>>) -> io::Result<()>,
) -> io::Result<()> {
    run_query(open_session(cfg, writable)?, sql, writable, on_row)
}

/// The same for what a server knows at once, so one that is gone keeps nobody waiting.
fn ask_catalog(
    cfg: &PgReplConfig,
    sql: &str,
    writable: bool,
    on_row: impl FnMut(&[Column], Vec<Option<String>>) -> io::Result<()>,
) -> io::Result<()> {
    let stream = open_session(cfg, writable)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    run_query(stream, sql, writable, on_row)
}

fn run_query(
    mut stream: PgStream,
    sql: &str,
    writable: bool,
    on_row: impl FnMut(&[Column], Vec<Option<String>>) -> io::Result<()>,
) -> io::Result<()> {
    if writable {
        write_simple_query(&mut stream, sql)?;
    } else {
        write_single_statement(&mut stream, sql, None)?;
    }
    read_rows(&mut stream, on_row)?;
    let _ = stream.write_all(&[b'X', 0, 0, 0, 4]);
    let _ = stream.flush();
    Ok(())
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
    // A query may think for longer than the replication read timeout before its first row.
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
                if let Some(row) = parse_data_row(&payload) {
                    on_row(&cols, row)?;
                }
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

/// Looks up the mapped tables whose OID is not known yet, on a connection that is open.
fn unknown_oids(
    stream: &mut PgStream,
    processor: &CdcProcessor,
) -> io::Result<Vec<(TableMapping, u32)>> {
    let mut found = Vec::new();
    for m in processor.tables_without_oid() {
        let rows = walsender_rows(stream, &table_oid_sql(&m.schema, &m.table))?;
        let oid = rows.first().and_then(|r| r.first()?.as_deref()?.parse().ok());
        found.extend(oid.map(|oid| (m, oid)));
    }
    Ok(found)
}

fn table_oid_sql(schema: &str, table: &str) -> String {
    format!(
        "SELECT c.oid::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = '{}' AND c.relname = '{}'",
        schema.replace('\'', "''"),
        table.replace('\'', "''")
    )
}

/// Reads one row by primary key, for changes that leave out a value the index does not hold.
fn fetch_row(
    stream: &mut PgStream,
    m: &TableMapping,
    reader: &RowReader,
    id: &str,
) -> io::Result<Option<DocInput>> {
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
        if !reader.is_deleted(&layout, cell) {
            out = Some(reader.read_doc(&layout, cell)?);
        }
        Ok(())
    })?;
    Ok(out)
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
    // A standby shows a commit as soon as it has it.
    if is_in_recovery(stream)? {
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
    fn session(&self) -> MutexGuard<'_, Option<(PgStream, Instant)>> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fetch(
        &self,
        m: &TableMapping,
        reader: &RowReader,
        id: &str,
        xid: u32,
    ) -> io::Result<(Option<DocInput>, u64)> {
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

fn build_create_slot_sql(slot: &str, failover: bool) -> String {
    if failover {
        format!("CREATE_REPLICATION_SLOT {slot} LOGICAL pgoutput (FAILOVER)")
    } else {
        format!("CREATE_REPLICATION_SLOT {slot} LOGICAL pgoutput")
    }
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

fn backfill_table(
    sql_stream: &mut PgStream,
    m: &TableMapping,
    threads: usize,
    processor: &mut CdcProcessor,
) -> io::Result<u64> {
    let label = format!("{}.{}", m.schema, m.table);
    let (reader, engine_idx) = processor.targets.table(&label).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("no mapping registered for {label}"))
    })?;
    let have = query_table_columns(sql_stream, m)?;
    let select = reader.select_list(&label, &have, false)?;
    let layout = reader.layout(&label, &select, false)?;
    let copy_sql = build_backfill_copy_sql(m, &select)?;
    let target_engine = &processor.targets.engines()[engine_idx];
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
        let row = parse_pg_csv_row(line);
        if row.len() < select.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("COPY backfill row {row_num} has fewer than {} columns", select.len()),
            ));
        }
        let cell = |i: usize| row.get(i).and_then(|v| v.as_deref()).map(Cow::Borrowed);
        if reader.is_deleted(&layout, cell) {
            return Ok(());
        }
        batch.push(reader.read_doc(&layout, cell)?);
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
    if snapshot_name.is_none() {
        // The slot may have been read past a commit that is not visible yet.
        wait_for_running(&mut sql_stream)?;
    }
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

    // Of the same moment as the rows, so that a table that is replaced while they are read is noticed.
    for (m, oid) in unknown_oids(&mut sql_stream, processor)? {
        processor.set_oid(&m.schema, &m.table, oid);
    }
    let mappings = processor.targets.mappings().to_vec();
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
        processor.targets.compact_all(threads)?;
        processor.stats.backfilled += total_loaded;
        talonsearch_core::log!(
            "talonsearch-pg-cdc: backfilled {total_loaded} docs across {} engine(s) in {:.1} ms",
            processor.targets.engines().len(),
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
///
/// `on_stream` runs each time the server accepts the stream.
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

    let mut backfill_done = processor.last_lsn() > 0;
    let mut commits_total = 0u64;
    let mut slot_seen = None;
    keep_connected(
        "talonsearch-pg-cdc",
        cfg.reconnect_max_ms,
        cfg.max_reconnects,
        is_retryable_stream_error,
        |progress| {
            let before = commits_total;
            let ended = run_replication_session(
                cfg,
                processor,
                &rows,
                &mut backfill_done,
                &mut commits_total,
                &mut slot_seen,
                &mut || {
                    progress.accepted();
                    on_stream();
                },
            );
            // The next stream may come from another server, which has newer rows.
            rows.close();
            progress.applied = commits_total > before;
            let saved = processor.end_session();
            ended.and(saved)
        },
    )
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

/// Fails when the slot was dropped or recreated since `saved`, or since this process first saw it
/// at `seen`, because the changes made in between are lost. The server is only ever told of positions already saved,
/// so a slot further ahead than those is a new one under the old name.
fn check_slot_kept(
    stream: &mut PgStream,
    cfg: &PgReplConfig,
    saved: u64,
    seen: &mut Option<u64>,
) -> io::Result<()> {
    write_simple_query(stream, &slot_position_sql(cfg))?;
    let (rows, err) = wait_for_query_rows(stream)?;
    if let Some((code, msg)) = err {
        return Err(io::Error::other(format!("cannot read the replication slot ({code}): {msg}")));
    }
    let slot = rows.into_iter().next().map(slot_position_of).transpose()?;
    let why = match (*seen, slot) {
        (_, Some(now)) if saved > 0 && now > saved.max(seen.unwrap_or(0)) => "was recreated",
        // Not created yet, or seen for the first time.
        (None, _) => {
            *seen = slot;
            return Ok(());
        }
        (Some(_), None) => "no longer exists",
        (Some(first), Some(now)) if now > first.max(saved) => "was recreated",
        _ => return Ok(()),
    };
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "replication slot {} {why}, so changes were missed. `talonsearch serve` rereads its tables when started again; for talonsearch-pg-cdc, delete the index and its checkpoint and start with --backfill",
            cfg.slot
        ),
    ))
}

fn slot_position_sql(cfg: &PgReplConfig) -> String {
    format!(
        "SELECT confirmed_flush_lsn::text FROM pg_replication_slots WHERE slot_name = '{}' AND confirmed_flush_lsn IS NOT NULL AND wal_status IS DISTINCT FROM 'lost'",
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

fn instance(stream: &mut PgStream) -> io::Result<(String, bool)> {
    // The same text whatever the settings of the role.
    let both =
        "SELECT extract(epoch FROM pg_postmaster_start_time())::text, pg_is_in_recovery()::text";
    let mut row = walsender_rows(stream, both)?.pop().unwrap_or_default().into_iter().flatten();
    match (row.next(), row.next()) {
        (Some(started), Some(is_standby)) => Ok((started, is_standby == "true")),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "the server did not say who it is")),
    }
}

/// Ends a session that reached another server than the checks before it did, or one that has been promoted.
fn expect_server(stream: &mut PgStream, want: &ServerIdentity) -> io::Result<()> {
    let (instance, is_standby) = instance(stream)?;
    let why = if instance != want.instance {
        TOOK_OVER
    } else if is_standby != want.is_standby {
        PROMOTED
    } else {
        return Ok(());
    };
    Err(io::Error::new(io::ErrorKind::ConnectionAborted, why))
}

/// Looks whether the server still is what following it began with, and may be told a position.
fn check_server(stream: &mut PgStream, want: Option<&ServerIdentity>) -> io::Result<()> {
    want.map_or(Ok(()), |want| expect_server(stream, want))?;
    check_not_standby(stream)
}

const TOOK_OVER: &str = "another server took over";
const PROMOTED: &str = "the standby has become the primary";
const MOVING: &str = "another server is ready";

/// `true` when following only goes on in another way, and nothing is wrong.
pub fn is_moving(err: &io::Error) -> bool {
    [PROMOTED, MOVING].contains(&err.to_string().as_str())
}

/// The slots of a server that the role sees.
pub fn slots(cfg: &PgReplConfig) -> io::Result<Vec<Slot>> {
    // `synced` came with 17.
    let sql = "SELECT slot_name, coalesce(confirmed_flush_lsn, '0/0')::text, \
               (confirmed_flush_lsn IS NOT NULL AND wal_status IS DISTINCT FROM 'lost' AND NOT (pg_is_in_recovery() \
               AND coalesce((to_jsonb(s)->>'synced')::boolean, false)))::text \
               FROM pg_replication_slots s WHERE slot_type = 'logical' AND database = current_database()";
    let mut out = Vec::new();
    ask_catalog(cfg, sql, false, |_, row| {
        let mut row = row.into_iter();
        let name = row.next().flatten().unwrap_or_default();
        let position = slot_position_of(vec![row.next().flatten()])?;
        let is_usable = row.next().flatten().is_some_and(|v| v == "true");
        out.push(Slot { name, position, is_usable });
        Ok(())
    })?;
    Ok(out)
}

/// Makes the slot, in place of one that is there. From PostgreSQL 17 on it can move to a standby that takes
/// over. It can wait for long, for transactions of others or for a snapshot, and gives up when `is_over`.
pub fn make_slot(cfg: &PgReplConfig, is_standby: bool, is_over: &AtomicBool) -> io::Result<()> {
    let name = &cfg.slot;
    validate_pg_ident(name, "slot")?;
    let mut version = 0u32;
    ask_catalog(cfg, "SELECT current_setting('server_version_num')", false, |_, row| {
        version = row.first().and_then(|v| v.as_deref()?.parse().ok()).unwrap_or(0);
        Ok(())
    })?;
    if is_standby && version < 160_000 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a standby can be followed from PostgreSQL 16 on; name the primary in the url, or set `every` on the source to poll instead",
        ));
    }
    let failover = if version >= 170_000 && !is_standby { ", failover => true" } else { "" };
    let drop = format!(
        "SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE slot_name = '{name}'"
    );
    ask_catalog(cfg, &drop, true, |_, _| Ok(()))?;
    let mut stream = open_session(cfg, true)?;
    // So that the server gives the slot up too when this goes away, and its name is free again. It came with
    // PostgreSQL 14, and not every system has it.
    write_simple_query(&mut stream, "SET client_connection_check_interval = '1s'")?;
    wait_for_query_rows(&mut stream)?;
    let sql = format!("SELECT pg_create_logical_replication_slot('{name}', 'pgoutput'{failover})");
    write_simple_query(&mut stream, &sql)?;
    while !stream.is_ready_within(Duration::from_millis(250), READ_TIMEOUT)? {
        if is_over.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "following has ended"));
        }
    }
    read_rows(&mut stream, |_, _| Ok(())).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "live sync needs wal_level=logical and a role with REPLICATION; set `every` on the source to poll instead. Cannot create replication slot {name}: {e}"
            ),
        )
    })
}

/// Drops a slot that only this data directory uses. Fine when it is gone. Fails while a program uses it,
/// while it is a copy, and when the address leads to another cluster than `expect_server` names.
pub fn drop_unused_slot(cfg: &PgReplConfig, name: &str) -> io::Result<()> {
    validate_pg_ident(name, "slot")?;
    let at = PgReplConfig { expect_server: None, servers: None, others: Vec::new(), ..cfg.clone() };
    let now = server_identity(&at)?;
    let is_cluster = cfg.expect_server.as_ref().is_some_and(|s| s.system == now.system);
    let at = PgReplConfig { expect_server: Some(now), ..at };
    let mut is_free = true;
    let sql = format!(
        "SELECT (NOT active AND NOT (pg_is_in_recovery() AND coalesce((to_jsonb(s)->>'synced')::boolean, false)))::text \
         FROM pg_replication_slots s WHERE slot_name = '{name}'"
    );
    ask_catalog(&at, &sql, false, |_, row| {
        is_free = row.first().is_some_and(|v| v.as_deref() == Some("true"));
        Ok(())
    })?;
    if !is_cluster || !is_free {
        return Err(io::Error::from(io::ErrorKind::ResourceBusy));
    }
    // This fails too when a program has begun to use it.
    let sql = format!("SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE slot_name = '{name}'");
    ask_catalog(&at, &sql, true, |_, _| Ok(()))
}

/// Whether a standby has nothing yet that its former primary changed after `new` took over from that.
pub fn is_before_split(cfg: &PgReplConfig, new: &PgReplConfig, timeline: u32) -> io::Result<bool> {
    let Some(now) = &new.expect_server else { return Ok(false) };
    let end = timeline_end(new, now, timeline)?;
    Ok(end.is_some_and(|end| log_end(cfg).is_ok_and(|at| at <= end)))
}

/// Has a primary write the snapshot that a new slot on a standby waits for, or at least something, after
/// which it writes one by itself.
pub fn ask_for_snapshot(primary: &PgReplConfig) {
    for sql in [
        "SELECT pg_log_standby_snapshot()",
        "SELECT pg_logical_emit_message(true, 'talonsearch', '')",
    ] {
        if query_rows(primary, sql, true, |_, _| Ok(())).is_ok() {
            return;
        }
    }
}

/// Waits until a standby shows everything from before `lsn`. A primary always does, but for commits that
/// `wait_for_commits` waits for.
pub fn wait_for_replay(cfg: &PgReplConfig, lsn: u64) -> io::Result<()> {
    if cfg.expect_server.as_ref().is_none_or(|s| !s.is_standby) {
        return Ok(());
    }
    let started = Instant::now();
    let mut is_said = false;
    while log_end(cfg)? < lsn {
        if !is_said && started.elapsed() >= Duration::from_secs(5) {
            is_said = true;
            talonsearch_core::log!(
                "talonsearch: waiting until the standby has replayed what the indexes already have"
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Says which server this is.
pub fn server_identity(cfg: &PgReplConfig) -> io::Result<ServerIdentity> {
    let mut stream = connect_pg(cfg, true)?;
    let row = walsender_rows(&mut stream, "IDENTIFY_SYSTEM")?.pop().unwrap_or_default();
    let mut row = row.into_iter().flatten();
    let (Some(system), Some(Ok(timeline))) = (row.next(), row.next().map(|t| t.parse())) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the server did not say which system and timeline it is on",
        ));
    };
    let (instance, is_standby) = instance(&mut stream)?;
    Ok(ServerIdentity { system, timeline, instance, is_standby })
}

/// Fails when the server takes this program for one of its standbys.
pub fn check_followable(cfg: &PgReplConfig) -> io::Result<()> {
    check_not_standby(&mut connect_pg(cfg, true)?)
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
    expect_server(&mut stream, now)?;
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
    let mut stream = connect_pg(cfg, true)?;
    if let Some(want) = &cfg.expect_server {
        expect_server(&mut stream, want)?;
    }
    let rows = walsender_rows(&mut stream, LOG_END)?;
    slot_position_of(rows.into_iter().next().unwrap_or_default())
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
    backfill_done: &mut bool,
    commits_total: &mut u64,
    slot_seen: &mut Option<u64>,
    on_stream: &mut dyn FnMut(),
) -> io::Result<()> {
    processor.begin_session();
    let mut stream = connect_pg(cfg, true)?;
    if let Some(want) = &cfg.expect_server {
        expect_server(&mut stream, want)?;
    }
    check_not_standby(&mut stream)?;
    check_slot_kept(&mut stream, cfg, processor.last_lsn(), slot_seen)?;

    // 1. Optionally create logical replication slot (keeping exported snapshot alive for exact backfill).
    if cfg.create_slot {
        let sql = build_create_slot_sql(&cfg.slot, cfg.failover_slot);
        write_simple_query(&mut stream, &sql)?;
        let (rows, err) = wait_for_query_rows(&mut stream)?;
        if err.is_none() {
            let point = rows.first().and_then(|r| r.get(1)?.as_deref());
            *slot_seen = point.and_then(|l| parse_lsn(l).ok());
        }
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
                }
            }
        }
    }

    // Pre-created slot backfill (e.g. Patroni permanent failover slot): run REPEATABLE READ COPY
    // without skipping the slot's confirmed_flush_lsn so concurrent commits replay idempotently.
    if cfg.backfill && !*backfill_done && processor.last_lsn() == 0 {
        run_snapshot_backfill(cfg, None, None, processor)?;
        *backfill_done = true;
    }

    // Before streaming, so that a table that is replaced from now on is noticed.
    for (m, oid) in unknown_oids(&mut stream, processor)? {
        processor.assume_oid(&m.schema, &m.table, oid);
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
    check_slot_is_there(rows, processor.last_lsn())?;

    talonsearch_core::log!(
        "talonsearch-pg-cdc: streaming {}:{} db={} slot={} pub={} from lsn={start_lsn}",
        cfg.host,
        cfg.port,
        cfg.database,
        cfg.slot,
        cfg.publication
    );
    on_stream();
    if cfg.print_ready {
        let _ = writeln!(
            std::io::stdout(),
            "READY lsn={start_lsn} backfilled={}",
            processor.stats.backfilled
        );
        let _ = io::stdout().flush();
    }

    // The setting that makes this a standby can change at any time, and the server releases the commits
    // that wait for one by the same position that keeps the slot. So each time, in this order: save, look,
    // tell what was saved before the look. A commit made after the change is never among that, as it was
    // saved after the look that found the change.
    let tell = |stream: &mut PgStream, saved: u64| {
        rows.ask(|sql| check_server(sql, cfg.expect_server.as_ref()))?;
        send_standby_ack(stream, saved)
    };

    // 3. Consume CopyData ('d') XLogData + PrimaryKeepalive loop
    let mut told = processor.last_lsn();
    let mut told_at = None;
    let tells_in = |saved: u64, told: u64, at: Option<Instant>| {
        let rest = at.map_or(Duration::ZERO, |at| TELL_EVERY.saturating_sub(at.elapsed()));
        (saved > told).then_some(rest)
    };

    loop {
        // Between two messages there are five things to do, each at its own time. Each round does all that
        // are due, the long one last, and then waits for the next one or a message. So none waits for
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
            let waits = [
                processor.saves_in(quiet),
                processor.settles_in(),
                tells_in(processor.last_lsn(), told, told_at),
                processor.looks_in(),
                processor.targets.read_in(),
            ];
            let leave_at = cfg.leave_at.as_ref().map_or(0, |at| at.load(Ordering::Relaxed));
            if leave_at > 0 && processor.last_lsn() >= leave_at {
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, MOVING));
            }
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
            send_standby_ack(&mut stream, told)?;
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
                        let prev_commits = processor.stats.commits;
                        processor.apply_raw_message(&payload[25..])?;
                        if processor.stats.commits > prev_commits {
                            *commits_total += processor.stats.commits - prev_commits;
                            if let Some(every) = cfg.compact_every {
                                if every > 0 && (*commits_total).is_multiple_of(every) {
                                    processor.targets.compact_all_tiered(cfg.threads.max(1))?;
                                }
                            }
                            if let Some(max_c) = cfg.max_commits {
                                if *commits_total >= max_c {
                                    processor.end_session()?;
                                    tell(&mut stream, processor.last_lsn())?;
                                    stream.write_all(&[b'c', 0, 0, 0, 4, b'X', 0, 0, 0, 4])?;
                                    stream.flush()?;
                                    return Ok(());
                                }
                            }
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
                        if payload[17] != 0 {
                            send_standby_ack(&mut stream, told)?;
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
        for kind in [io::ErrorKind::HostUnreachable, io::ErrorKind::NetworkDown] {
            assert!(is_retryable_stream_error(&io::Error::from(kind)));
        }
        let e = connect_within("no-such-host.invalid", 5432, None).unwrap_err();
        assert!(is_retryable_stream_error(&e), "{e}");
        for (msg, lost) in [
            ("START_REPLICATION failed (42704): replication slot \"s\" does not exist", true),
            ("START_REPLICATION failed (55000): can no longer access replication slot \"s\"", true),
            ("START_REPLICATION failed (28P01): password auth failed", false),
            ("query failed (42704): type \"x\" does not exist", false),
        ] {
            assert_eq!(is_slot_lost(&io::Error::other(msg)), lost, "{msg}");
        }

        // G2: backfill_where + soft_delete_col COPY SQL generation & validation
        let sample_map = TableMapping {
            schema: "public".into(),
            table: "pages".into(),
            id_col: Some("id".into()),
            title_col: Some("title".into()),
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
            columns: None,
        };
        let select = ["id", "ti\"tle", "del"]
            .map(|n| Column { name: n.into(), kind: talonsearch_cdc_common::ColumnKind::Text });
        let copy_sql = build_backfill_copy_sql(&sample_map, &select).unwrap();
        assert!(copy_sql.contains("\"ti\"\"tle\""));
        assert!(copy_sql.contains("\"del\""));
        assert!(copy_sql.contains("WHERE (del = false)"));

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
        let dk = pbkdf2_hmac_sha256(b"pencil", &salt, 4096);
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
