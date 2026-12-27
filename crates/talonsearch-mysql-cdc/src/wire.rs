//! Synchronous pure-Rust MySQL 5.7/8.x & MariaDB 10.x/11.x wire-protocol client with TLS
//! (`rustls`), `mysql_native_password` + `caching_sha2_password` authentication, automatic
//! `INFORMATION_SCHEMA` column introspection, consistent-snapshot `SELECT` backfill, and
//! `COM_REGISTER_SLAVE` + `COM_BINLOG_DUMP` row-based CDC streaming.

use crate::binlog::MYSQL_TYPE_BIT;
use crate::{mysql_kind, BinlogCheckpoint, MysqlCdcProcessor, TableMapping};
use ring::digest;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use talonsearch_cdc_common::followed::{OnRow, ReadRows};
use talonsearch_cdc_common::net::{keep_connected, DbStream};
use talonsearch_cdc_common::ops::SAVE_EVERY;
use talonsearch_cdc_common::{
    connect_tcp, is_connection_error, parse_db_url, validate_backfill_where, Column, ColumnKind,
    RowLayout,
};
pub use talonsearch_cdc_common::{ParsedDbUrl as ParsedMysqlUrl, SslMode};
use talonsearch_core::doc::DocInput;

const BACKFILL_SEGMENT_BATCH: usize = 65_536;
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// The binlog stores `TIMESTAMP` in UTC, so copied rows must show it in UTC too.
const SQL_UTC: &str = "SET SESSION time_zone = '+00:00'";
const MAX_PACKET_PAYLOAD: usize = 0x00FF_FFFF;

// Client capability flags (MySQL / MariaDB Protocol v10)
const CLIENT_LONG_PASSWORD: u32 = 0x0000_0001;
const CLIENT_LONG_FLAG: u32 = 0x0000_0004;
const CLIENT_CONNECT_WITH_DB: u32 = 0x0000_0008;
const CLIENT_PROTOCOL_41: u32 = 0x0000_0200;
const CLIENT_SSL: u32 = 0x0000_0800;
const CLIENT_TRANSACTIONS: u32 = 0x0000_2000;
const CLIENT_SECURE_CONNECTION: u32 = 0x0000_8000;
const CLIENT_PLUGIN_AUTH: u32 = 0x0008_0000;
const CLIENT_DEPRECATE_EOF: u32 = 0x0100_0000;

// Commands
const COM_QUERY: u8 = 0x03;
const COM_BINLOG_DUMP: u8 = 0x12;
const COM_REGISTER_SLAVE: u8 = 0x15;

/// Parses a `mysql://` or `mariadb://` connection URI without external URL crates.
pub fn parse_mysql_url(url: &str) -> io::Result<ParsedMysqlUrl> {
    parse_db_url(
        url,
        &["mysql://", "mariadb://"],
        &["sslmode", "ssl-mode"],
        &["sslrootcert", "ssl-ca"],
    )
}

/// Connection parameters for a MySQL / MariaDB binlog CDC stream.
#[derive(Debug, Clone)]
pub struct MysqlReplConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub database: Option<String>,
    pub server_id: u32,
    pub binlog_file: Option<String>,
    pub binlog_pos: Option<u64>,
    pub ssl_mode: SslMode,
    pub ssl_root_cert: Option<PathBuf>,
    pub backfill: bool,
    pub compact_every: Option<u64>,
    pub threads: usize,
    pub max_commits: Option<u64>,
    pub print_ready: bool,
    pub reconnect_max_ms: u64,
    pub max_reconnects: Option<u32>,
    /// Read and stream only from this server, as `server_identity` named it. Another one ends the session as
    /// a dropped connection does.
    pub expect_server: Option<String>,
}

/// Computes SHA-1 digest via `ring` for `mysql_native_password` challenge-response auth.
pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let d = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, data);
    d.as_ref().try_into().expect("SHA-1 digest is 20 bytes")
}

/// Computes `mysql_native_password` token: `SHA1(pw) XOR SHA1(scramble || SHA1(SHA1(pw)))`.
pub fn mysql_native_password_token(password: &str, scramble: &[u8]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let stage1 = sha1_digest(password.as_bytes());
    let stage2 = sha1_digest(&stage1);
    let mut ctx = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(scramble);
    ctx.update(&stage2);
    let mask = ctx.finish();
    stage1.iter().zip(mask.as_ref()).map(|(&a, &b)| a ^ b).collect()
}

/// Computes `caching_sha2_password` fast-auth token: `SHA256(pw) XOR SHA256(SHA256(SHA256(pw)) || scramble)`.
pub fn caching_sha2_password_token(password: &str, scramble: &[u8]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let stage1 = digest::digest(&digest::SHA256, password.as_bytes());
    let stage2 = digest::digest(&digest::SHA256, stage1.as_ref());
    let mut ctx = digest::Context::new(&digest::SHA256);
    ctx.update(stage2.as_ref());
    ctx.update(scramble);
    let mask = ctx.finish();
    stage1.as_ref().iter().zip(mask.as_ref()).map(|(&a, &b)| a ^ b).collect()
}

struct HandshakeV10 {
    server_version: String,
    capabilities: u32,
    scramble: Vec<u8>,
    auth_plugin: String,
}

fn parse_handshake_v10(pkt: &[u8]) -> io::Result<HandshakeV10> {
    if pkt.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "empty MySQL handshake"));
    }
    if pkt[0] == 0xFF {
        return Err(parse_err_packet(pkt));
    }
    if pkt[0] != 10 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported MySQL protocol version {}", pkt[0]),
        ));
    }
    let mut pos = 1;
    let sv_end = pkt[pos..]
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unterminated server version"))?;
    let server_version = String::from_utf8_lossy(&pkt[pos..pos + sv_end]).into_owned();
    pos += sv_end + 1;
    if pos + 4 + 8 + 1 + 2 > pkt.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated handshake v10"));
    }
    pos += 4; // connection_id
    let mut scramble = pkt[pos..pos + 8].to_vec();
    pos += 8;
    pos += 1; // filler
    let cap_lo = u16::from_le_bytes([pkt[pos], pkt[pos + 1]]);
    pos += 2;
    let mut capabilities = u32::from(cap_lo);
    let mut auth_plugin = "mysql_native_password".to_owned();

    if pos < pkt.len() {
        if pos + 1 + 2 + 2 + 1 + 10 > pkt.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated handshake v10 ext"));
        }
        pos += 1; // charset
        pos += 2; // status flags
        let cap_hi = u16::from_le_bytes([pkt[pos], pkt[pos + 1]]);
        pos += 2;
        capabilities |= u32::from(cap_hi) << 16;
        let auth_len = pkt[pos] as usize;
        pos += 1;
        pos += 10; // reserved
        if (capabilities & CLIENT_SECURE_CONNECTION) != 0 && pos < pkt.len() {
            let part2_len = auth_len.saturating_sub(8).max(13).min(pkt.len() - pos);
            let part2 = &pkt[pos..pos + part2_len];
            let trimmed = part2.strip_suffix(&[0]).unwrap_or(part2);
            scramble.extend_from_slice(trimmed);
            pos += part2_len;
        }
        if (capabilities & CLIENT_PLUGIN_AUTH) != 0 && pos < pkt.len() {
            let end = pkt[pos..].iter().position(|&b| b == 0).unwrap_or(pkt.len() - pos);
            let name = String::from_utf8_lossy(&pkt[pos..pos + end]).into_owned();
            if !name.is_empty() {
                auth_plugin = name;
            }
        }
    }
    Ok(HandshakeV10 { server_version, capabilities, scramble, auth_plugin })
}

fn parse_err_packet(pkt: &[u8]) -> io::Error {
    if pkt.len() < 3 {
        return io::Error::other("MySQL server error packet");
    }
    let code = u16::from_le_bytes([pkt[1], pkt[2]]);
    let msg = if pkt.len() >= 9 && pkt[3] == b'#' {
        let state = String::from_utf8_lossy(&pkt[4..9]);
        let body = String::from_utf8_lossy(&pkt[9..]);
        format!("MySQL error {code} (SQLSTATE {state}): {body}")
    } else {
        let body = String::from_utf8_lossy(&pkt[3..]);
        format!("MySQL error {code}: {body}")
    };
    let kind = match code {
        1045 | 1044 | 1142 | 1227 => io::ErrorKind::PermissionDenied,
        1236 => io::ErrorKind::InvalidData, // binlog purged / missing
        // Too many connections, shutting down, lock waits, read-only and closed connections: what a
        // busy, restarting or replaced server says.
        1040 | 1053 | 1203 | 1205 | 1213 | 1290 | 1836 | 1927 | 4031 => {
            io::ErrorKind::ConnectionAborted
        }
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, msg)
}

struct MysqlConn {
    stream: DbStream,
    is_tls: bool,
    deprecate_eof: bool,
    server_version: String,
}

impl MysqlConn {
    fn connect(cfg: &MysqlReplConfig) -> io::Result<Self> {
        let tcp = connect_tcp(&cfg.host, cfg.port)?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(READ_TIMEOUT))?;
        tcp.set_write_timeout(Some(Duration::from_secs(30)))?;

        let mut conn = Self {
            stream: DbStream::plain(tcp),
            is_tls: false,
            deprecate_eof: false,
            server_version: String::new(),
        };

        let (hs_pkt, mut seq) = conn.read_packet()?;
        let hs = parse_handshake_v10(&hs_pkt)?;
        conn.server_version = hs.server_version;

        let mut client_caps = CLIENT_LONG_PASSWORD
            | CLIENT_LONG_FLAG
            | CLIENT_PROTOCOL_41
            | CLIENT_TRANSACTIONS
            | CLIENT_SECURE_CONNECTION
            | CLIENT_PLUGIN_AUTH;
        if cfg.database.as_deref().is_some_and(|d| !d.is_empty()) {
            client_caps |= CLIENT_CONNECT_WITH_DB;
        }
        if (hs.capabilities & CLIENT_DEPRECATE_EOF) != 0 {
            client_caps |= CLIENT_DEPRECATE_EOF;
            conn.deprecate_eof = true;
        }

        let server_ssl = (hs.capabilities & CLIENT_SSL) != 0;
        let use_tls = match cfg.ssl_mode {
            SslMode::Disable => false,
            SslMode::Prefer => server_ssl,
            SslMode::Require | SslMode::NoVerify => {
                if !server_ssl {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "MySQL server does not advertise TLS (CLIENT_SSL) but --sslmode requires TLS",
                    ));
                }
                true
            }
        };

        if use_tls {
            client_caps |= CLIENT_SSL;
            let mut ssl_req = Vec::with_capacity(32);
            ssl_req.extend_from_slice(&client_caps.to_le_bytes());
            ssl_req.extend_from_slice(&(16u32 * 1024 * 1024).to_le_bytes());
            ssl_req.push(45); // utf8mb4_general_ci
            ssl_req.extend_from_slice(&[0u8; 23]);
            seq = seq.wrapping_add(1);
            conn.write_packet(seq, &ssl_req)?;

            let root_cert = cfg.ssl_root_cert.as_deref();
            conn.stream = conn.stream.start_tls(&cfg.host, cfg.ssl_mode, root_cert)?;
            conn.is_tls = true;
        }

        let pw = cfg.password.as_deref().unwrap_or("");
        let auth_resp = compute_auth_response(&hs.auth_plugin, pw, &hs.scramble);

        let mut resp = Vec::with_capacity(128);
        resp.extend_from_slice(&client_caps.to_le_bytes());
        resp.extend_from_slice(&(16u32 * 1024 * 1024).to_le_bytes());
        resp.push(45); // utf8mb4
        resp.extend_from_slice(&[0u8; 23]);
        resp.extend_from_slice(cfg.user.as_bytes());
        resp.push(0);
        resp.push(auth_resp.len() as u8);
        resp.extend_from_slice(&auth_resp);
        if let Some(db) = cfg.database.as_deref() {
            if !db.is_empty() {
                resp.extend_from_slice(db.as_bytes());
                resp.push(0);
            }
        }
        resp.extend_from_slice(hs.auth_plugin.as_bytes());
        resp.push(0);

        seq = seq.wrapping_add(1);
        conn.write_packet(seq, &resp)?;

        // Complete auth handshake (handles OK, ERR, AuthSwitchRequest 0xFE, and caching_sha2_password 0x01).
        loop {
            let (pkt, srv_seq) = conn.read_packet()?;
            seq = srv_seq;
            if pkt.is_empty() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty auth reply"));
            }
            match pkt[0] {
                0x00 => break,
                0xFF => return Err(parse_err_packet(&pkt)),
                0xFE => {
                    // AuthSwitchRequest: [0xFE][plugin_name\0][scramble...]
                    let rest = &pkt[1..];
                    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
                    let plugin = String::from_utf8_lossy(&rest[..end]).into_owned();
                    let new_scramble =
                        rest.get(end + 1..).map_or(&[][..], |s| s.strip_suffix(&[0]).unwrap_or(s));
                    let switched = compute_auth_response(&plugin, pw, new_scramble);
                    seq = seq.wrapping_add(1);
                    conn.write_packet(seq, &switched)?;
                }
                0x01 => {
                    // AuthMoreData for caching_sha2_password: 0x03 = fast auth OK, 0x04 = full auth required.
                    if pkt.get(1) == Some(&0x03) {
                        continue; // Followed by final OK packet.
                    }
                    if pkt.get(1) == Some(&0x04) {
                        if !conn.is_tls {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "MySQL caching_sha2_password full auth requires TLS (--sslmode prefer/require)",
                            ));
                        }
                        let mut plain_pw = Vec::with_capacity(pw.len() + 1);
                        plain_pw.extend_from_slice(pw.as_bytes());
                        plain_pw.push(0);
                        seq = seq.wrapping_add(1);
                        conn.write_packet(seq, &plain_pw)?;
                    } else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("unexpected auth_more_data packet: {pkt:02x?}"),
                        ));
                    }
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected auth response tag 0x{other:02x}"),
                    ));
                }
            }
        }

        Ok(conn)
    }

    /// Reads one MySQL packet. If `allow_idle_timeout` is true, `WouldBlock`/`TimedOut` on byte 0
    /// of the first 4-byte header returns `Ok(None)` safely; any timeout mid-packet is returned
    /// as an error to prevent stream desynchronization.
    fn read_packet_opt(&mut self, allow_idle_timeout: bool) -> io::Result<Option<(Vec<u8>, u8)>> {
        let mut assembled = Vec::new();
        let mut last_seq;
        let mut first_chunk = true;
        loop {
            let mut hdr = [0u8; 4];
            if first_chunk && allow_idle_timeout {
                loop {
                    match self.stream.read(&mut hdr[..1]) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "MySQL connection closed",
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
                self.stream.read_exact(&mut hdr[1..])?;
            } else {
                self.stream.read_exact(&mut hdr)?;
            }
            first_chunk = false;
            let len =
                usize::from(hdr[0]) | (usize::from(hdr[1]) << 8) | (usize::from(hdr[2]) << 16);
            last_seq = hdr[3];
            let start = assembled.len();
            assembled.resize(start + len, 0);
            if len > 0 {
                self.stream.read_exact(&mut assembled[start..])?;
            }
            if len < MAX_PACKET_PAYLOAD {
                break;
            }
        }
        Ok(Some((assembled, last_seq)))
    }

    fn read_packet(&mut self) -> io::Result<(Vec<u8>, u8)> {
        self.read_packet_opt(false)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "empty MySQL packet"))
    }

    fn write_packet(&mut self, mut seq: u8, payload: &[u8]) -> io::Result<()> {
        let mut offset = 0usize;
        let stream = &mut self.stream;
        loop {
            let chunk_len = (payload.len() - offset).min(MAX_PACKET_PAYLOAD);
            let hdr = [
                (chunk_len & 0xFF) as u8,
                ((chunk_len >> 8) & 0xFF) as u8,
                ((chunk_len >> 16) & 0xFF) as u8,
                seq,
            ];
            stream.write_all(&hdr)?;
            if chunk_len > 0 {
                stream.write_all(&payload[offset..offset + chunk_len])?;
            }
            offset += chunk_len;
            seq = seq.wrapping_add(1);
            if chunk_len < MAX_PACKET_PAYLOAD {
                break;
            }
        }
        stream.flush()
    }

    fn exec_cmd(&mut self, sql: &str) -> io::Result<()> {
        let mut payload = Vec::with_capacity(1 + sql.len());
        payload.push(COM_QUERY);
        payload.extend_from_slice(sql.as_bytes());
        self.write_packet(0, &payload)?;
        let (pkt, _) = self.read_packet()?;
        if pkt.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty query response"));
        }
        if pkt[0] == 0xFF {
            return Err(parse_err_packet(&pkt));
        }
        Ok(())
    }

    /// Executes a `COM_QUERY` text-protocol SELECT/SHOW and streams each row to `on_row`
    /// without materializing the full result set in memory.
    fn query_text_stream<F>(&mut self, sql: &str, mut on_row: F) -> io::Result<Vec<Column>>
    where
        F: FnMut(&[Column], Vec<Option<String>>) -> io::Result<()>,
    {
        let mut payload = Vec::with_capacity(1 + sql.len());
        payload.push(COM_QUERY);
        payload.extend_from_slice(sql.as_bytes());
        self.write_packet(0, &payload)?;

        let (first, _) = self.read_packet()?;
        if first.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty resultset"));
        }
        if first[0] == 0xFF {
            return Err(parse_err_packet(&first));
        }
        if first[0] == 0x00 {
            return Ok(Vec::new());
        }
        let (col_count, _) = read_lenenc_slice(&first)?;
        let col_count = col_count as usize;
        let mut cols = Vec::with_capacity(col_count);
        let mut is_bit = Vec::with_capacity(col_count);
        for _ in 0..col_count {
            let (col_pkt, _) = self.read_packet()?;
            let (col, col_type) = parse_column_def(&col_pkt)?;
            cols.push(col);
            is_bit.push(col_type == MYSQL_TYPE_BIT);
        }
        if !self.deprecate_eof {
            let (eof, _) = self.read_packet()?;
            if eof.first() == Some(&0xFF) {
                return Err(parse_err_packet(&eof));
            }
        }

        loop {
            let (rpkt, _) = self.read_packet()?;
            if rpkt.is_empty() {
                break;
            }
            if rpkt[0] == 0xFF {
                return Err(parse_err_packet(&rpkt));
            }
            if rpkt[0] == 0xFE && rpkt.len() < 9 {
                break;
            }
            on_row(&cols, parse_text_row(&rpkt, &is_bit)?)?;
        }
        Ok(cols)
    }

    /// Executes a `COM_QUERY` text-protocol SELECT/SHOW and returns `(column_names, rows)`.
    #[expect(clippy::type_complexity, reason = "returns column headers and nullable text cells")]
    fn query_text(&mut self, sql: &str) -> io::Result<(Vec<String>, Vec<Vec<Option<String>>>)> {
        let mut rows = Vec::new();
        let cols = self.query_text_stream(sql, |_, row| {
            rows.push(row);
            Ok(())
        })?;
        Ok((cols.into_iter().map(|c| c.name).collect(), rows))
    }

    fn verify_binlog_settings(&mut self) -> io::Result<()> {
        let (_, rows) =
            self.query_text("SELECT @@global.binlog_format, @@global.binlog_row_image")?;
        let Some(row) = rows.first() else {
            return Ok(());
        };
        let fmt = row.first().and_then(|o| o.as_deref()).unwrap_or("");
        let img = row.get(1).and_then(|o| o.as_deref()).unwrap_or("");
        if !fmt.eq_ignore_ascii_case("ROW") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "MySQL/MariaDB server has binlog_format={fmt:?}; talonsearch-mysql-cdc requires binlog_format=ROW"
                ),
            ));
        }
        if !img.eq_ignore_ascii_case("FULL") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "MySQL/MariaDB server has binlog_row_image={img:?}; talonsearch-mysql-cdc requires binlog_row_image=FULL"
                ),
            ));
        }
        Ok(())
    }

    fn register_slave(&mut self, server_id: u32) -> io::Result<()> {
        let mut p = Vec::with_capacity(24);
        p.push(COM_REGISTER_SLAVE);
        p.extend_from_slice(&server_id.to_le_bytes());
        p.push(0); // hostname len
        p.push(0); // user len
        p.push(0); // password len
        p.extend_from_slice(&0u16.to_le_bytes()); // port
        p.extend_from_slice(&0u32.to_le_bytes()); // recovery rank
        p.extend_from_slice(&0u32.to_le_bytes()); // master_id
        self.write_packet(0, &p)?;
        let (pkt, _) = self.read_packet()?;
        if pkt.first() == Some(&0xFF) {
            return Err(parse_err_packet(&pkt));
        }
        Ok(())
    }

    fn send_binlog_dump(&mut self, server_id: u32, file: &str, pos: u64) -> io::Result<()> {
        let mut p = Vec::with_capacity(11 + file.len());
        p.push(COM_BINLOG_DUMP);
        p.extend_from_slice(&(pos.max(4) as u32).to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes()); // flags (0 = continuous stream)
        p.extend_from_slice(&server_id.to_le_bytes());
        p.extend_from_slice(file.as_bytes());
        self.write_packet(0, &p)
    }

    /// See the function of this name.
    fn visible_position(&mut self) -> io::Result<BinlogCheckpoint> {
        // MariaDB knows the position of a snapshot.
        self.exec_cmd("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
        self.exec_cmd("START TRANSACTION WITH CONSISTENT SNAPSHOT")?;
        let of_snapshot = self.status("binlog_snapshot_%")?;
        self.exec_cmd("COMMIT")?;
        let value = |name: &str| of_snapshot.get(name).filter(|v| !v.is_empty());
        if let (Some(file), Some(pos)) =
            (value("binlog_snapshot_file"), value("binlog_snapshot_position"))
        {
            if let Ok(pos) = pos.parse() {
                return Ok(BinlogCheckpoint {
                    file: file.clone(),
                    pos,
                    ..BinlogCheckpoint::default()
                });
            }
        }
        let end = self.show_master_status()?;
        self.wait_for_commits()?;
        Ok(end)
    }

    /// Waits until MySQL shows every commit that is in the binlog now.
    fn wait_for_commits(&mut self) -> io::Result<()> {
        let mut waited = Waited::default();
        let (_, rows) = self.query_text("SELECT @@global.gtid_mode")?;
        if rows.first().and_then(|r| r.first()?.as_deref()) == Some("ON") {
            // A transaction has its GTID from before it is written until others see it.
            let began = self.owned_gtids()?;
            while !began.is_disjoint(&self.owned_gtids()?) {
                waited.a_moment();
            }
            return Ok(());
        }
        // Without GTIDs, MySQL only counts the commits that wait for a standby, which end in order.
        let mut count = || -> io::Result<(u64, u64)> {
            let status = self.status("rpl_semi_sync_%")?;
            let sum = |ends: &[&str]| {
                let of = |(name, _): &(&String, &String)| ends.iter().any(|e| name.ends_with(e));
                status.iter().filter(of).filter_map(|(_, v)| v.parse::<u64>().ok()).sum()
            };
            Ok((sum(&["_wait_sessions"]), sum(&["_yes_tx", "_no_tx"])))
        };
        let (waiting, ended) = count()?;
        loop {
            let (now, ended_now) = count()?;
            if now == 0 || ended_now >= ended + waiting {
                break;
            }
            waited.a_moment();
        }
        // The rest of a commit takes no time worth naming, but nothing says when it is done.
        std::thread::sleep(Duration::from_secs(1));
        Ok(())
    }

    /// Each as `uuid:number#thread`, from `uuid:7#45:8#46, uuid:3#47`.
    fn owned_gtids(&mut self) -> io::Result<HashSet<String>> {
        let (_, rows) = self.query_text("SELECT @@global.gtid_owned")?;
        let text = rows.into_iter().next().and_then(|r| r.into_iter().next()?).unwrap_or_default();
        Ok(text
            .split(',')
            .filter_map(|of_one| of_one.trim().split_once(':'))
            .flat_map(|(uuid, all)| all.split(':').map(move |n| format!("{uuid}:{n}")))
            .collect())
    }

    /// Status variables by their name in small letters.
    fn status(&mut self, pattern: &str) -> io::Result<HashMap<String, String>> {
        let (_, rows) = self.query_text(&format!("SHOW STATUS LIKE '{pattern}'"))?;
        let pair = |row: Vec<Option<String>>| {
            let mut row = row.into_iter();
            Some((row.next()??.to_ascii_lowercase(), row.next()??))
        };
        Ok(rows.into_iter().filter_map(pair).collect())
    }

    fn show_master_status(&mut self) -> io::Result<BinlogCheckpoint> {
        // MySQL 8.4 removed SHOW MASTER STATUS in favor of SHOW BINARY LOG STATUS.
        let res = self
            .query_text("SHOW BINARY LOG STATUS")
            .or_else(|_| self.query_text("SHOW MASTER STATUS"))?;
        let (_, rows) = res;
        let row = rows.first().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "SHOW MASTER/BINARY LOG STATUS returned 0 rows (is log_bin=ON on the server?)",
            )
        })?;
        let file = row.first().and_then(Clone::clone).unwrap_or_default();
        let pos =
            row.get(1).and_then(|o| o.as_deref()).and_then(|s| s.parse::<u64>().ok()).unwrap_or(4);
        let gtid = row.get(4).and_then(Clone::clone).filter(|s| !s.is_empty());
        Ok(BinlogCheckpoint { file, pos, gtid, time: 0 })
    }
}

fn compute_auth_response(plugin: &str, password: &str, scramble: &[u8]) -> Vec<u8> {
    if plugin == "caching_sha2_password" {
        caching_sha2_password_token(password, scramble)
    } else {
        mysql_native_password_token(password, scramble)
    }
}

fn read_lenenc_slice(buf: &[u8]) -> io::Result<(u64, usize)> {
    let first = *buf
        .first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "empty lenenc int"))?;
    match first {
        0..=0xFA => Ok((u64::from(first), 1)),
        0xFC if buf.len() >= 3 => Ok((u64::from(u16::from_le_bytes([buf[1], buf[2]])), 3)),
        0xFD if buf.len() >= 4 => {
            Ok((u64::from(u32::from_le_bytes([buf[1], buf[2], buf[3], 0])), 4))
        }
        0xFE if buf.len() >= 9 => Ok((
            u64::from_le_bytes([buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8]]),
            9,
        )),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "malformed lenenc integer")),
    }
}

/// Returns the column and its type byte.
fn parse_column_def(pkt: &[u8]) -> io::Result<(Column, u8)> {
    // ColumnDefinition41: catalog, schema, table, org_table, name (5th lenenc string).
    let mut pos = 0usize;
    let mut name = String::new();
    for field_idx in 0..5 {
        let (len, consumed) = read_lenenc_slice(&pkt[pos..])?;
        pos += consumed;
        let len = len as usize;
        if pos + len > pkt.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated column def"));
        }
        if field_idx == 4 {
            name = String::from_utf8_lossy(&pkt[pos..pos + len]).into_owned();
        }
        pos += len;
    }
    // org_name (lenenc), then 0x0c, charset (2), length (4) and the type byte.
    let (len, consumed) = read_lenenc_slice(&pkt[pos..])?;
    let type_byte = pkt.get(pos + consumed + len as usize + 7).copied().unwrap_or(253);
    Ok((Column { name, kind: mysql_kind(type_byte) }, type_byte))
}

/// A `BIT` comes as bytes, and becomes the number that the binlog has for it.
fn parse_text_row(pkt: &[u8], is_bit: &[bool]) -> io::Result<Vec<Option<String>>> {
    let mut pos = 0usize;
    let mut out = Vec::with_capacity(is_bit.len());
    for is_bit in is_bit {
        if pos >= pkt.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated text row"));
        }
        if pkt[pos] == 0xFB {
            out.push(None);
            pos += 1;
        } else {
            let (len, consumed) = read_lenenc_slice(&pkt[pos..])?;
            pos += consumed;
            let len = len as usize;
            if pos + len > pkt.len() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated text cell"));
            }
            let raw = &pkt[pos..pos + len];
            out.push(Some(if *is_bit {
                raw.iter().fold(0u64, |v, b| (v << 8) | u64::from(*b)).to_string()
            } else {
                String::from_utf8_lossy(raw).into_owned()
            }));
            pos += len;
        }
    }
    Ok(out)
}

fn validate_sql_ident(name: &str, label: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 128
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid MySQL {label} identifier: {name:?}"),
        ));
    }
    Ok(())
}

/// The names in `enum('a','b')` or `set('a','b')`.
fn parse_labels(column_type: &str) -> Option<Vec<String>> {
    let (kind, inner) = column_type.trim().strip_suffix(')')?.split_once('(')?;
    if !kind.eq_ignore_ascii_case("enum") && !kind.eq_ignore_ascii_case("set") {
        return None;
    }
    let bytes = inner.as_bytes();
    let mut labels = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'\'' {
            break;
        }
        i += 1;
        let mut val = String::new();
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    val.push('\'');
                    i += 2;
                    continue;
                }
                i += 1;
                break;
            }
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                val.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            let ch = inner[i..].chars().next().unwrap();
            val.push(ch);
            i += ch.len_utf8();
        }
        labels.push(val);
    }
    (!labels.is_empty()).then_some(labels)
}

/// Identifies the server. Binlog positions mean nothing on any other one.
pub fn server_identity(cfg: &MysqlReplConfig) -> io::Result<String> {
    identify(&mut MysqlConn::connect(cfg)?)
}

fn identify(conn: &mut MysqlConn) -> io::Result<String> {
    // MariaDB has no server_uuid. The nodes of a Galera cluster can all have the same server_id, but each
    // writes a binlog of its own.
    let of_node =
        "SELECT CONCAT_WS('-', 'id', @@server_id, @@global.wsrep_node_name, @@hostname, @@port) \
                   FROM DUAL WHERE @@global.wsrep_on";
    let mut ask = |sql| conn.query_text(sql).ok().filter(|(_, rows)| !rows.is_empty());
    let (_, rows) = match ask("SELECT @@server_uuid").or_else(|| ask(of_node)) {
        Some(found) => found,
        None => conn.query_text("SELECT CONCAT('id-', @@server_id)")?,
    };
    rows.into_iter().next().and_then(|r| r.into_iter().next().flatten()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "the server did not say which one it is")
    })
}

/// Connects, and fails when the address leads to another server than `expect_server`. That can be so for
/// a moment, so every connection checks it.
fn connect_expected(cfg: &MysqlReplConfig) -> io::Result<MysqlConn> {
    let mut conn = MysqlConn::connect(cfg)?;
    if let Some(want) = &cfg.expect_server {
        if identify(&mut conn)? != *want {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "another server took over",
            ));
        }
    }
    Ok(conn)
}

/// A binlog position before which every later query sees all changes. The end of the binlog is not such a
/// one: a commit is in it before others see it, for as long as the server waits for a standby.
pub fn visible_position(cfg: &MysqlReplConfig) -> io::Result<BinlogCheckpoint> {
    let mut conn = connect_expected(cfg)?;
    // The file must be from before this second, or a binlog that begins again after the position could have the
    // same time. One that is newer for another reason only has the tables read once more.
    let (_, rows) = conn.query_text("SELECT UNIX_TIMESTAMP()")?;
    let now: Option<u32> = rows.first().and_then(|r| r.first()?.as_deref()?.parse().ok());
    Ok(BinlogCheckpoint { time: now.map_or(0, |now| now - 1), ..conn.visible_position()? })
}

/// Waits until queries see all changes before a position that was followed to.
pub fn wait_until_visible(cfg: &MysqlReplConfig, to: &BinlogCheckpoint) -> io::Result<()> {
    wait_until_seen(&mut connect_expected(cfg)?, to)
}

fn wait_until_seen(conn: &mut MysqlConn, to: &BinlogCheckpoint) -> io::Result<()> {
    let place = |c: &BinlogCheckpoint| (c.file.len(), c.file.clone(), c.pos);
    let mut waited = Waited::default();
    // A position past the end is of a binlog that was started again, which following it will tell.
    while place(&conn.show_master_status()?) >= place(to)
        && place(&conn.visible_position()?) < place(to)
    {
        waited.a_moment();
    }
    Ok(())
}

/// Says after a while why nothing happens.
#[derive(Default)]
struct Waited(u32);

impl Waited {
    fn a_moment(&mut self) {
        std::thread::sleep(Duration::from_millis(50));
        self.0 += 1;
        if self.0 == 100 {
            talonsearch_core::log!(
                "talonsearch: waiting for changes that the database has committed but does not show yet, as while it waits for a standby"
            );
        }
    }
}

/// Quotes any identifier for use in SQL.
pub fn quote_mysql_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Runs one SQL query in a read-only session and passes each row to `on_row` as it arrives.
pub fn query_rows(
    cfg: &MysqlReplConfig,
    sql: &str,
    on_row: impl FnMut(&[Column], Vec<Option<String>>) -> io::Result<()>,
) -> io::Result<()> {
    open_session(cfg)?.query_text_stream(sql, on_row).map(|_| ())
}

fn open_session(cfg: &MysqlReplConfig) -> io::Result<MysqlConn> {
    let mut conn = connect_expected(cfg)?;
    // A query may think for longer than the replication read timeout before its first row.
    conn.stream.set_read_timeout(None)?;
    conn.exec_cmd(SQL_UTC)?;
    conn.exec_cmd("SET SESSION TRANSACTION READ ONLY")?;
    // Past its limit, by default 1,024 bytes on MySQL, GROUP_CONCAT cuts text without an error.
    conn.exec_cmd("SET SESSION group_concat_max_len = @@max_allowed_packet")?;
    Ok(conn)
}

/// How long the connection for a followed query stays open without a use. A firewall may drop one that
/// waits for much longer.
const ROWS_IDLE: Duration = Duration::from_secs(10);

/// Reads the rows of followed queries over one connection, which opens with the first.
struct Rows<'a> {
    cfg: &'a MysqlReplConfig,
    /// The changes before this must be visible.
    seen: Option<BinlogCheckpoint>,
    conn: Option<(MysqlConn, Instant)>,
}

impl ReadRows for Rows<'_> {
    fn wait_until_visible(&mut self) -> io::Result<()> {
        let Some(to) = self.seen.take() else { return Ok(()) };
        self.conn.take_if(|(_, used)| used.elapsed() >= ROWS_IDLE);
        if let Some((mut conn, _)) = self.conn.take() {
            match wait_until_seen(&mut conn, &to) {
                Err(e) if is_connection_error(&e) => {}
                done => {
                    self.conn = Some((conn, Instant::now()));
                    return done;
                }
            }
        }
        let mut conn = open_session(self.cfg)?;
        wait_until_seen(&mut conn, &to)?;
        self.conn = Some((conn, Instant::now()));
        Ok(())
    }

    fn rows(&mut self, sql: &str, on_row: &mut OnRow<'_>) -> io::Result<()> {
        // After an error, the connection may still have rows to send.
        let mut conn = match self.conn.take() {
            Some((conn, _)) => conn,
            None => open_session(self.cfg)?,
        };
        conn.query_text_stream(sql, &mut *on_row)?;
        self.conn = Some((conn, Instant::now()));
        Ok(())
    }
}

fn introspect_table_columns(
    conn: &mut MysqlConn,
    processor: &mut MysqlCdcProcessor,
) -> io::Result<()> {
    let mappings: Vec<(String, String)> =
        processor.targets.mappings().iter().map(|m| (m.schema.clone(), m.table.clone())).collect();
    for (schema, table) in mappings {
        validate_sql_ident(&schema, "schema")?;
        validate_sql_ident(&table, "table")?;
        let sql = format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, CHARACTER_SET_NAME FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = '{schema}' AND TABLE_NAME = '{table}' \
             ORDER BY ORDINAL_POSITION"
        );
        if let Ok((_, rows)) = conn.query_text(&sql) {
            if !rows.is_empty() {
                let mut cols = Vec::with_capacity(rows.len());
                let mut types = Vec::with_capacity(rows.len());
                let mut unsigned = Vec::with_capacity(rows.len());
                let mut labels = Vec::with_capacity(rows.len());
                let mut charsets = Vec::new();
                let label = format!("{schema}.{table}");
                let id_name = processor.targets.table(&label).map(|(r, _)| r.id_name().to_owned());
                for r in rows {
                    let cname = r.first().and_then(Clone::clone).unwrap_or_default();
                    let raw_type = r.get(1).and_then(|o| o.as_deref()).unwrap_or("");
                    let ctype_low = raw_type.to_ascii_lowercase();
                    let is_id = id_name.as_ref().is_some_and(|id| id.eq_ignore_ascii_case(&cname));
                    if is_id && ctype_low.starts_with("binary") {
                        // The binlog leaves zero bytes at the end out, and a query does not.
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "{label}: the ID column {cname} is {raw_type}, whose values differ between a copy and a change; use a column of another type, such as varbinary or varchar"
                            ),
                        ));
                    }
                    if let Some(charset) = r.get(2).cloned().flatten() {
                        charsets.push((cname.to_lowercase(), charset));
                    }
                    cols.push(cname);
                    unsigned.push(ctype_low.contains("unsigned"));
                    labels.push(parse_labels(raw_type));
                    types.push(raw_type.to_owned());
                }
                processor.set_table_metadata(&schema, &table, cols, types, unsigned, labels);
                processor.set_charsets(&label, charsets);
            }
        }
    }
    Ok(())
}

fn run_consistent_backfill(
    conn: &mut MysqlConn,
    processor: &mut MysqlCdcProcessor,
    threads: usize,
) -> io::Result<BinlogCheckpoint> {
    // Capture binlog position BEFORE starting the REPEATABLE READ snapshot so any concurrent
    // commits between capture and snapshot start are replayed idempotently (at-least-once)
    // instead of being silently skipped.
    let snap_ckpt = processor.copy_from(conn.visible_position()?)?;
    conn.exec_cmd(SQL_UTC)?;
    conn.exec_cmd("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
    conn.exec_cmd("START TRANSACTION WITH CONSISTENT SNAPSHOT")?;

    let mappings: Vec<TableMapping> = processor.targets.mappings().to_vec();
    for m in &mappings {
        validate_sql_ident(&m.schema, "schema")?;
        validate_sql_ident(&m.table, "table")?;
        let label = format!("{}.{}", m.schema, m.table);
        let (reader, engine_idx) = processor.targets.table(&label).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("no mapping registered for {label}"),
            )
        })?;
        let have: Vec<Column> = processor
            .columns_of(&m.schema, &m.table)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "cannot read the columns of {label}; check that it exists and is readable"
                    ),
                )
            })?
            .iter()
            .map(|n| Column { name: n.clone(), kind: ColumnKind::Text })
            .collect();
        let select = reader.select_list(&label, &have, true)?;

        let where_sql = if let Some(ref expr) = m.backfill_where {
            validate_backfill_where(expr)?;
            format!(" WHERE ({expr})")
        } else {
            String::new()
        };
        let names: Vec<String> = select.iter().map(|c| quote_mysql_ident(&c.name)).collect();
        let sql =
            format!("SELECT {} FROM `{}`.`{}`{where_sql}", names.join(", "), m.schema, m.table);
        let target_eng = &processor.targets.engines()[engine_idx];

        let mut batch: Vec<DocInput> = Vec::with_capacity(BACKFILL_SEGMENT_BATCH);
        let mut backfilled_here: u64 = 0;
        let mut layout: Option<RowLayout> = None;
        let _ = conn.query_text_stream(&sql, |cols, row| {
            let layout = match &layout {
                Some(l) => l,
                None => layout.insert(reader.layout(&label, cols, true)?),
            };
            let cell = |i: usize| row.get(i).and_then(|v| v.as_deref()).map(Cow::Borrowed);
            if reader.is_deleted(layout, cell) {
                return Ok(());
            }
            batch.push(reader.read_doc(layout, cell)?);
            backfilled_here += 1;
            if batch.len() >= BACKFILL_SEGMENT_BATCH {
                target_eng.ingest_segment_from_docs(&batch, threads)?;
                batch.clear();
            }
            Ok(())
        })?;
        processor.stats.backfilled += backfilled_here;
        if !batch.is_empty() {
            target_eng.ingest_segment_from_docs(&batch, threads)?;
        }
    }

    conn.exec_cmd("COMMIT")?;
    processor.targets.compact_all(threads)?;
    processor.record_checkpoint(snap_ckpt.clone())?;
    processor.end_copy()?;
    Ok(snap_ckpt)
}

fn run_replication_session(
    cfg: &MysqlReplConfig,
    processor: &mut MysqlCdcProcessor,
    did_backfill: &mut bool,
    printed_ready: &mut bool,
    on_stream: &mut dyn FnMut(),
) -> io::Result<()> {
    processor.begin_session();
    let mut conn = connect_expected(cfg)?;
    conn.verify_binlog_settings()?;
    introspect_table_columns(&mut conn, processor)?;

    if cfg.backfill && !*did_backfill && processor.checkpoint().file.is_empty() {
        let _ = run_consistent_backfill(&mut conn, processor, cfg.threads)?;
        *did_backfill = true;
    }

    let (start_file, start_pos) = if !processor.checkpoint().file.is_empty() {
        (processor.checkpoint().file.clone(), processor.checkpoint().pos.max(4))
    } else if let Some(ref f) = cfg.binlog_file {
        (f.clone(), cfg.binlog_pos.unwrap_or(4).max(4))
    } else {
        let tip = conn.show_master_status()?;
        // Or a connection lost before the first commit would go on from a later tip.
        processor.record_checkpoint(tip.clone())?;
        (tip.file, tip.pos.max(4))
    };

    // Enable CRC32 checksums matching server setting, and advertise MariaDB EOF/binlog capability.
    let _ = conn.exec_cmd("SET @master_binlog_checksum = @@global.binlog_checksum");
    if conn.server_version.to_ascii_lowercase().contains("mariadb") {
        let _ = conn.exec_cmd("SET @mariadb_slave_capability = 4");
    }

    conn.register_slave(cfg.server_id)?;
    conn.send_binlog_dump(cfg.server_id, &start_file, start_pos)?;
    // The server answers at once, even when idle: with the reason it refuses, or with the name of the file and
    // then its beginning, which tells whether the position is still one of it.
    let mut accepted = false;
    let mut last_compacted_commit = processor.stats.commits;
    let mut rows = Rows { cfg, seen: None, conn: None };
    loop {
        if let Some(max_c) = cfg.max_commits {
            if processor.stats.commits >= max_c {
                return Ok(());
            }
        }
        if !processor.is_saved() && !conn.stream.is_ready_within(SAVE_EVERY, READ_TIMEOUT)? {
            processor.save_checkpoint()?;
        }
        // Not before the stream is there, which counts as having caught up: a comparison that fails would
        // be forgotten.
        if let Some(wait) = processor.targets.read_in().filter(|_| accepted) {
            if wait.is_zero() {
                rows.seen = processor.after_reading().cloned();
                processor.read_followed(&mut rows)?;
                continue;
            }
            if !conn.stream.is_ready_within(wait.min(READ_TIMEOUT), READ_TIMEOUT)? {
                continue;
            }
        }
        let Some((pkt, _)) = conn.read_packet_opt(true)? else {
            continue;
        };
        if pkt.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty binlog packet"));
        }
        match pkt[0] {
            0x00 => {
                processor.apply_raw_event(&pkt[1..])?;
                if !accepted && processor.knows_file() {
                    accepted = true;
                    on_stream();
                    if cfg.print_ready && !*printed_ready {
                        let _ = writeln!(std::io::stdout(), "READY");
                        let _ = io::stdout().flush();
                        *printed_ready = true;
                    }
                }
                if let Some(every) = cfg.compact_every {
                    if every > 0
                        && processor.stats.commits > last_compacted_commit
                        && processor.stats.commits.is_multiple_of(every)
                    {
                        processor.targets.compact_all_tiered(cfg.threads)?;
                        last_compacted_commit = processor.stats.commits;
                    }
                }
            }
            0xFE if pkt.len() < 9 => return Ok(()),
            0xFF => return Err(parse_err_packet(&pkt)),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected binlog stream packet header 0x{other:02x}"),
                ));
            }
        }
    }
}

/// Runs the MySQL/MariaDB binlog CDC stream with bounded exponential reconnect backoff on
/// transient network/server disconnects.
pub fn run_replication_stream(
    cfg: &MysqlReplConfig,
    processor: &mut MysqlCdcProcessor,
    on_stream: &mut dyn FnMut(),
) -> io::Result<()> {
    let mut did_backfill = false;
    let mut printed_ready = false;
    keep_connected(
        "talonsearch-mysql-cdc",
        cfg.reconnect_max_ms,
        cfg.max_reconnects,
        is_connection_error,
        |progress| {
            let before = processor.stats.commits;
            let ended = run_replication_session(
                cfg,
                processor,
                &mut did_backfill,
                &mut printed_ready,
                &mut || {
                    progress.accepted();
                    on_stream();
                },
            );
            progress.applied = processor.stats.commits > before;
            // Also after an error, or it would look as if nothing had come since the last save.
            let saved = processor.save_checkpoint();
            ended.and(saved)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binlog::{
        EVENT_FORMAT_DESC, EVENT_QUERY, EVENT_ROTATE, EVENT_TABLE_MAP, EVENT_WRITE_ROWS_V2,
        EVENT_XID, MYSQL_TYPE_LONG, MYSQL_TYPE_VARCHAR,
    };
    use std::fs;
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use talonsearch_core::parser::parse_query;
    use talonsearch_core::schema::IndexSchema;
    use talonsearch_core::TalonEngine;

    #[test]
    fn only_a_missing_or_busy_server_is_worth_waiting_for() {
        for (code, wait) in [(1040, true), (1053, true), (1290, true), (1054, false), (1146, false)]
        {
            let mut pkt = vec![0xFF];
            pkt.extend_from_slice(&u16::to_le_bytes(code));
            pkt.extend_from_slice(b"#HY000message");
            assert_eq!(is_connection_error(&parse_err_packet(&pkt)), wait, "{code}");
        }
    }

    #[test]
    fn sha1_auth_tokens_and_url_parsing() {
        // FIPS 180-4 test vector for "abc"
        let abc = sha1_digest(b"abc");
        let mut hex = String::with_capacity(40);
        for b in abc {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d");

        let tok = mysql_native_password_token("secret", b"12345678901234567890");
        assert_eq!(tok.len(), 20);
        assert_eq!(mysql_native_password_token("", b"12345678901234567890"), Vec::<u8>::new());

        let sha2_tok = caching_sha2_password_token("secret", b"12345678901234567890");
        assert_eq!(sha2_tok.len(), 32);

        let u =
            parse_mysql_url("mariadb://repl:p%40ss@db.internal:3307/hr?sslmode=require").unwrap();
        assert_eq!(u.host.as_deref(), Some("db.internal"));
        assert_eq!(u.port, Some(3307));
        assert_eq!(u.user.as_deref(), Some("repl"));
        assert_eq!(u.password.as_deref(), Some("p@ss"));
        assert_eq!(u.database.as_deref(), Some("hr"));
        assert_eq!(u.ssl_mode, Some(SslMode::Require));
    }

    fn write_pkt(s: &mut TcpStream, seq: u8, payload: &[u8]) {
        let len = payload.len();
        let hdr = [(len & 0xFF) as u8, ((len >> 8) & 0xFF) as u8, ((len >> 16) & 0xFF) as u8, seq];
        s.write_all(&hdr).unwrap();
        s.write_all(payload).unwrap();
        s.flush().unwrap();
    }

    fn read_pkt(s: &mut TcpStream) -> (Vec<u8>, u8) {
        let mut hdr = [0u8; 4];
        s.read_exact(&mut hdr).unwrap();
        let len = usize::from(hdr[0]) | (usize::from(hdr[1]) << 8) | (usize::from(hdr[2]) << 16);
        let mut buf = vec![0u8; len];
        s.read_exact(&mut buf).unwrap();
        (buf, hdr[3])
    }

    fn binlog_frame(ev_type: u8, ts: u32, next_pos: u32, payload: &[u8]) -> Vec<u8> {
        let total = 19 + payload.len();
        let mut out = Vec::with_capacity(1 + total);
        out.push(0x00); // binlog OK stream tag
        out.extend_from_slice(&ts.to_le_bytes());
        out.push(ev_type);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&next_pos.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn mock_mysql_tcp_handshake_auth_and_binlog_dump_end_to_end() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let scramble = *b"0123456789abcdefghij";
        let expected_token = mysql_native_password_token("pw123", &scramble);

        let srv = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            // 1. Send HandshakeV10
            let mut hs = Vec::new();
            hs.push(10);
            hs.extend_from_slice(b"11.4.2-MariaDB-mock\0");
            hs.extend_from_slice(&7u32.to_le_bytes());
            hs.extend_from_slice(&scramble[..8]);
            hs.push(0);
            let caps = CLIENT_LONG_PASSWORD
                | CLIENT_PROTOCOL_41
                | CLIENT_SECURE_CONNECTION
                | CLIENT_PLUGIN_AUTH
                | CLIENT_DEPRECATE_EOF;
            hs.extend_from_slice(&(caps as u16).to_le_bytes());
            hs.push(45);
            hs.extend_from_slice(&2u16.to_le_bytes());
            hs.extend_from_slice(&((caps >> 16) as u16).to_le_bytes());
            hs.push(21);
            hs.extend_from_slice(&[0u8; 10]);
            hs.extend_from_slice(&scramble[8..]);
            hs.push(0);
            hs.extend_from_slice(b"mysql_native_password\0");
            write_pkt(&mut sock, 0, &hs);

            // 2. Read handshake response & verify password token
            let (auth_pkt, seq) = read_pkt(&mut sock);
            assert!(auth_pkt.windows(expected_token.len()).any(|w| w == expected_token.as_slice()));
            write_pkt(&mut sock, seq.wrapping_add(1), &[0x00, 0, 0, 2, 0, 0, 0]); // OK

            // 3. Handle COM_QUERY / COM_REGISTER_SLAVE / COM_BINLOG_DUMP
            loop {
                let (cmd, _) = read_pkt(&mut sock);
                match cmd[0] {
                    COM_QUERY => {
                        let sql = std::str::from_utf8(&cmd[1..]).unwrap_or("");
                        if sql.contains("binlog_format") {
                            write_pkt(&mut sock, 1, &[2]);
                            let col_def = |name: &str| {
                                let mut c = Vec::new();
                                for s in ["def", "", "", "", name] {
                                    c.push(s.len() as u8);
                                    c.extend_from_slice(s.as_bytes());
                                }
                                c.push(0);
                                c
                            };
                            write_pkt(&mut sock, 2, &col_def("binlog_format"));
                            write_pkt(&mut sock, 3, &col_def("binlog_row_image"));
                            let mut r = Vec::new();
                            r.push(3);
                            r.extend_from_slice(b"ROW");
                            r.push(4);
                            r.extend_from_slice(b"FULL");
                            write_pkt(&mut sock, 4, &r);
                            write_pkt(&mut sock, 5, &[0xFE, 0, 0, 2, 0, 0, 0]);
                        } else if sql.contains("INFORMATION_SCHEMA.COLUMNS") {
                            // 2-column resultset: (COLUMN_NAME, COLUMN_TYPE)
                            write_pkt(&mut sock, 1, &[2]);
                            let col_def = |name: &str| {
                                let mut c = Vec::new();
                                for s in ["def", "", "", "", name] {
                                    c.push(s.len() as u8);
                                    c.extend_from_slice(s.as_bytes());
                                }
                                c.push(0);
                                c
                            };
                            write_pkt(&mut sock, 2, &col_def("COLUMN_NAME"));
                            write_pkt(&mut sock, 3, &col_def("COLUMN_TYPE"));
                            let row = |a: &str, b: &str| {
                                let mut r = Vec::new();
                                r.push(a.len() as u8);
                                r.extend_from_slice(a.as_bytes());
                                r.push(b.len() as u8);
                                r.extend_from_slice(b.as_bytes());
                                r
                            };
                            write_pkt(&mut sock, 4, &row("id", "int unsigned"));
                            write_pkt(&mut sock, 5, &row("title", "varchar(120)"));
                            write_pkt(&mut sock, 6, &[0xFE, 0, 0, 2, 0, 0, 0]);
                        } else {
                            write_pkt(&mut sock, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                        }
                    }
                    COM_REGISTER_SLAVE => {
                        write_pkt(&mut sock, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                    }
                    COM_BINLOG_DUMP => {
                        // Stream Rotate -> FDE -> BEGIN -> TableMap -> WriteRows -> XID -> EOF
                        let mut rot = Vec::new();
                        rot.extend_from_slice(&4u64.to_le_bytes());
                        rot.extend_from_slice(b"mariadb-bin.000007");
                        write_pkt(&mut sock, 1, &binlog_frame(EVENT_ROTATE, 0, 0, &rot));

                        let mut fde = Vec::new();
                        fde.extend_from_slice(&4u16.to_le_bytes());
                        fde.extend_from_slice(&[0u8; 50]);
                        fde.extend_from_slice(&1u32.to_le_bytes());
                        fde.push(19);
                        write_pkt(&mut sock, 2, &binlog_frame(EVENT_FORMAT_DESC, 1, 100, &fde));

                        let mut q = vec![0u8; 13];
                        q[8] = 3; // schema len
                        q.extend_from_slice(b"app\0BEGIN");
                        write_pkt(&mut sock, 3, &binlog_frame(EVENT_QUERY, 1, 140, &q));

                        let mut tm = Vec::new();
                        tm.extend_from_slice(&55u64.to_le_bytes()[..6]);
                        tm.extend_from_slice(&1u16.to_le_bytes());
                        tm.push(3);
                        tm.extend_from_slice(b"app\0");
                        tm.push(4);
                        tm.extend_from_slice(b"docs\0");
                        tm.push(2);
                        tm.extend_from_slice(&[MYSQL_TYPE_LONG, MYSQL_TYPE_VARCHAR]);
                        tm.push(2);
                        tm.extend_from_slice(&120u16.to_le_bytes());
                        tm.push(0b11);
                        write_pkt(&mut sock, 4, &binlog_frame(EVENT_TABLE_MAP, 1, 200, &tm));

                        let mut wr = Vec::new();
                        wr.extend_from_slice(&55u64.to_le_bytes()[..6]);
                        wr.extend_from_slice(&1u16.to_le_bytes());
                        wr.extend_from_slice(&2u16.to_le_bytes());
                        wr.push(2);
                        wr.push(0b11);
                        wr.push(0); // null bm
                        wr.extend_from_slice(&77u32.to_le_bytes());
                        let title = b"MariaDB Live Binlog Doc";
                        wr.push(title.len() as u8);
                        wr.extend_from_slice(title);
                        write_pkt(&mut sock, 5, &binlog_frame(EVENT_WRITE_ROWS_V2, 1, 260, &wr));

                        write_pkt(
                            &mut sock,
                            6,
                            &binlog_frame(EVENT_XID, 1, 291, &99u64.to_le_bytes()),
                        );
                        write_pkt(&mut sock, 7, &[0xFE, 0, 0, 2, 0]);
                        break;
                    }
                    _ => break,
                }
            }
        });

        let root = std::env::temp_dir().join(format!("talon_mysql_wire_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let eng = Arc::new(TalonEngine::create_empty(&root, IndexSchema::default()).unwrap());
        let map = TableMapping {
            schema: "app".into(),
            table: "docs".into(),
            id_col: Some("id".into()),
            title_col: Some("title".into()),
            code_col: None,
            body_col: None,
            tenant_id_col: None,
            category_col: None,
            status_col: None,
            year_col: None,
            columns: None,
            index_dir: None,
            index_schema: None,
            backfill_where: None,
            soft_delete_col: None,
            soft_delete_value: None,
        };
        let mut proc = MysqlCdcProcessor::new_multi(
            vec![(map, Arc::clone(&eng))],
            Some(root.join("binlog.checkpoint")),
        )
        .unwrap();
        let cfg = MysqlReplConfig {
            host: "127.0.0.1".into(),
            port,
            user: "repl".into(),
            password: Some("pw123".into()),
            database: Some("app".into()),
            server_id: 947_201,
            binlog_file: Some("mariadb-bin.000007".into()),
            binlog_pos: Some(4),
            ssl_mode: SslMode::Disable,
            ssl_root_cert: None,
            backfill: false,
            compact_every: None,
            threads: 1,
            max_commits: Some(1),
            print_ready: false,
            reconnect_max_ms: 1000,
            max_reconnects: Some(0),
            expect_server: None,
        };

        run_replication_stream(&cfg, &mut proc, &mut || {}).unwrap();
        srv.join().unwrap();

        let resp = eng.search(&parse_query("mariadb binlog", 5)).unwrap();
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(resp.hits[0].id, 77);
        assert_eq!(proc.checkpoint().file, "mariadb-bin.000007");
        assert_eq!(proc.checkpoint().pos, 291);

        drop((proc, eng));
        let _ = fs::remove_dir_all(&root);
    }
}
