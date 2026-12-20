//! Minimal synchronous PostgreSQL v3 wire-protocol client for `replication=database`
//! logical streaming (`CREATE_REPLICATION_SLOT`, `START_REPLICATION`, `CopyBoth`,
//! `XLogData`, `PrimaryKeepalive`, and `StandbyStatusUpdate`).

use crate::pgoutput::format_lsn;
use crate::CdcProcessor;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// PostgreSQL epoch (2000-01-01T00:00:00Z) offset from Unix epoch in seconds.
const PG_EPOCH_UNIX_SECS: i64 = 946_684_800;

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
    pub create_slot: bool,
    pub max_commits: Option<u64>,
    pub print_ready: bool,
}

/// Validates a PostgreSQL identifier used in replication commands (`slot` / `publication`).
///
/// # Errors
/// Returns `InvalidInput` if the identifier is empty, longer than 63 bytes, or contains
/// characters outside ASCII alphanumeric and `_`.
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

/// Encodes a PostgreSQL v3 `StartupMessage` with `replication=database`.
#[must_use]
pub fn encode_startup_message(user: &str, database: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196_608u32.to_be_bytes()); // protocol 3.0
    for (k, v) in [("user", user), ("database", database), ("replication", "database")] {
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
    out.push(b'd'); // CopyData
    out.extend_from_slice(&(4u32 + 34u32).to_be_bytes());
    out.push(b'r'); // Standby status update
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

fn read_pg_frame<R: Read>(reader: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 5];
    reader.read_exact(&mut hdr)?;
    let tag = hdr[0];
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len < 4 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid PostgreSQL frame length"));
    }
    let payload_len = len - 4;
    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload)?;
    Ok((tag, payload))
}

fn write_simple_query<W: Write>(writer: &mut W, sql: &str) -> io::Result<()> {
    let len = u32::try_from(4 + sql.len() + 1)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "SQL command too long"))?;
    writer.write_all(b"Q")?;
    writer.write_all(&len.to_be_bytes())?;
    writer.write_all(sql.as_bytes())?;
    writer.write_all(&[0])?;
    writer.flush()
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

fn wait_for_ready<R: Read>(reader: &mut R) -> io::Result<Option<(String, String)>> {
    let mut err: Option<(String, String)> = None;
    loop {
        let (tag, payload) = read_pg_frame(reader)?;
        match tag {
            b'Z' => return Ok(err),
            b'E' => err = Some(parse_error_response(&payload)),
            _ => {}
        }
    }
}

/// Connects to PostgreSQL over TCP with `replication=database`, optionally creates the
/// logical replication slot, executes `START_REPLICATION`, and streams `pgoutput` frames
/// directly into `processor` (updating `lsn.checkpoint` and acking `StandbyStatusUpdate`
/// back to PostgreSQL on every commit and keepalive).
///
/// # Errors
/// Returns an `io::Error` if connection, authentication, slot creation, replication startup,
/// or index updates fail.
pub fn run_replication_stream(cfg: &PgReplConfig, processor: &mut CdcProcessor) -> io::Result<()> {
    validate_pg_ident(&cfg.slot, "slot")?;
    validate_pg_ident(&cfg.publication, "publication")?;

    let addr = format!("{}:{}", cfg.host, cfg.port);
    let stream = TcpStream::connect(&addr)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;

    let writer_stream = stream.try_clone()?;
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let mut writer = BufWriter::with_capacity(16 * 1024, writer_stream);

    // 1. Startup + authentication handshake
    let startup = encode_startup_message(&cfg.user, &cfg.database);
    writer.write_all(&startup)?;
    writer.flush()?;

    loop {
        let (tag, payload) = read_pg_frame(&mut reader)?;
        match tag {
            b'R' => {
                if payload.len() < 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated Authentication message",
                    ));
                }
                let auth_code =
                    u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                match auth_code {
                    0 => {} // AuthenticationOk
                    3 => {
                        let pw = cfg.password.as_deref().unwrap_or("");
                        let len = u32::try_from(4 + pw.len() + 1).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidInput, "password too long")
                        })?;
                        writer.write_all(b"p")?;
                        writer.write_all(&len.to_be_bytes())?;
                        writer.write_all(pw.as_bytes())?;
                        writer.write_all(&[0])?;
                        writer.flush()?;
                    }
                    other => {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!(
                                "unsupported PostgreSQL authentication method code {other} (supported: trust=0, cleartext=3)"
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
            b'Z' => break, // ReadyForQuery
            _ => {}        // ParameterStatus, BackendKeyData, NoticeResponse
        }
    }

    // 2. Optionally create the logical replication slot (idempotent on SQLSTATE 42710)
    if cfg.create_slot {
        let sql = format!("CREATE_REPLICATION_SLOT {} LOGICAL pgoutput", cfg.slot);
        write_simple_query(&mut writer, &sql)?;
        if let Some((code, msg)) = wait_for_ready(&mut reader)? {
            if code != "42710" {
                return Err(io::Error::other(format!(
                    "CREATE_REPLICATION_SLOT failed ({code}): {msg}"
                )));
            }
        }
    }

    // 3. Start streaming from the processor's persisted checkpoint LSN (or 0/0)
    let start_lsn = format_lsn(processor.last_lsn());
    let start_sql = format!(
        "START_REPLICATION SLOT {} LOGICAL {} (proto_version '1', publication_names '{}')",
        cfg.slot, start_lsn, cfg.publication
    );
    write_simple_query(&mut writer, &start_sql)?;

    // Wait for CopyBothResponse ('W')
    loop {
        let (tag, payload) = read_pg_frame(&mut reader)?;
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
        println!("READY lsn={start_lsn}");
        let _ = io::stdout().flush();
    }

    // 4. Consume CopyData ('d') XLogData + PrimaryKeepalive loop
    let mut written_lsn = processor.last_lsn();
    let mut commits_this_session = 0u64;

    loop {
        let (tag, payload) = match read_pg_frame(&mut reader) {
            Ok(frame) => frame,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                let flushed = processor.last_lsn();
                let ack = encode_standby_status_update(
                    written_lsn.max(flushed),
                    flushed,
                    flushed,
                    pg_now_micros(),
                    false,
                );
                writer.write_all(&ack)?;
                writer.flush()?;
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
                            let flushed = processor.last_lsn();
                            let ack = encode_standby_status_update(
                                written_lsn.max(flushed),
                                flushed,
                                flushed,
                                pg_now_micros(),
                                false,
                            );
                            writer.write_all(&ack)?;
                            writer.flush()?;
                            if let Some(max_c) = cfg.max_commits {
                                if commits_this_session >= max_c {
                                    // Cleanly send CopyDone ('c') and Terminate ('X')
                                    writer.write_all(&[b'c', 0, 0, 0, 4, b'X', 0, 0, 0, 4])?;
                                    writer.flush()?;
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
                        let reply_req = payload[17] != 0;
                        written_lsn = written_lsn.max(wal_end);
                        if reply_req {
                            let flushed = processor.last_lsn();
                            let ack = encode_standby_status_update(
                                written_lsn.max(flushed),
                                flushed,
                                flushed,
                                pg_now_micros(),
                                false,
                            );
                            writer.write_all(&ack)?;
                            writer.flush()?;
                        }
                    }
                    _ => {}
                }
            }
            b'c' => return Ok(()), // CopyDone from server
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
    fn wire_encoding_and_ident_validation() {
        assert!(validate_pg_ident("talon_slot_1", "slot").is_ok());
        assert!(validate_pg_ident("bad;drop", "slot").is_err());
        assert!(validate_pg_ident("", "slot").is_err());

        let msg = encode_startup_message("postgres", "app");
        let len = u32::from_be_bytes([msg[0], msg[1], msg[2], msg[3]]) as usize;
        assert_eq!(len, msg.len());
        assert_eq!(u32::from_be_bytes([msg[4], msg[5], msg[6], msg[7]]), 196_608);

        let ack = encode_standby_status_update(0x100, 0x90, 0x90, 42, false);
        assert_eq!(ack[0], b'd');
        assert_eq!(ack[5], b'r');
        assert_eq!(ack.len(), 39);
    }
}
