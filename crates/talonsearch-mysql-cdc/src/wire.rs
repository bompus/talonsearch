//! Synchronous pure-Rust MySQL 5.7/8.x & MariaDB 10.x/11.x wire-protocol client with TLS
//! (`rustls`), `mysql_native_password` + `caching_sha2_password` authentication, automatic
//! `INFORMATION_SCHEMA` column introspection, and
//! `COM_REGISTER_SLAVE` + `COM_BINLOG_DUMP` row-based CDC streaming.

use crate::binlog::{MAX_COLUMNS, MYSQL_TYPE_BIT};
use crate::{
    is_supported_where_charset, is_unsupported_binlog_where_type, is_virtual_generated_extra,
    mysql_kind, mysql_kind_by_name, mysql_where_fk_problems, read_again,
    unsupported_where_binlog_type_error, unsupported_where_charset_error,
    unsupported_where_column_type, unsupported_where_column_type_error,
    unsupported_where_id_column, unsupported_where_id_column_error,
    unsupported_where_virtual_generated_error, BinlogCheckpoint, MysqlCdcProcessor,
};
use ring::digest;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use talonsearch_cdc_common::followed::{OnRow, ReadRows};
use talonsearch_cdc_common::net::DbStream;
use talonsearch_cdc_common::ops::{COMPACT_EVERY, SAVE_EVERY};
use talonsearch_cdc_common::{
    connect_tcp, default_cdc_threads, is_connection_error, parse_db_url, Column, ColumnKind,
};
pub use talonsearch_cdc_common::{ParsedDbUrl as ParsedMysqlUrl, SslMode};
use talonsearch_core::codec::text_of;
use zeroize::{Zeroize as _, ZeroizeOnDrop};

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
#[derive(Clone)]
pub struct MysqlReplConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub database: Option<String>,
    pub server_id: u32,
    pub ssl_mode: SslMode,
    pub ssl_root_cert: Option<PathBuf>,
    /// Read and stream only from this server, as `server_identity` named it. Another one ends the session as
    /// a dropped connection does.
    pub expect_server: Option<String>,
}

impl std::fmt::Debug for MysqlReplConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MysqlReplConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &talonsearch_cdc_common::redact_password(&self.password))
            .field("database", &self.database)
            .field("server_id", &self.server_id)
            .field("ssl_mode", &self.ssl_mode)
            .field("ssl_root_cert", &self.ssl_root_cert)
            .field("expect_server", &self.expect_server)
            .finish()
    }
}

impl Drop for MysqlReplConfig {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

impl ZeroizeOnDrop for MysqlReplConfig {}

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
                        "MySQL server does not advertise TLS (CLIENT_SSL) but `sslmode` requires TLS",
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
                                "MySQL caching_sha2_password full auth requires TLS (`sslmode=prefer` or `require`)",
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
        let col_count = column_count(&first)?;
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

    fn verify_binlog_settings(&mut self) -> io::Result<bool> {
        let (_, rows) = self.query_text(
            "SELECT @@global.binlog_format, @@global.binlog_row_image, @@global.lower_case_table_names",
        )?;
        let Some(row) = rows.first() else {
            return Ok(false);
        };
        let fmt = row.first().and_then(|o| o.as_deref()).unwrap_or("");
        let img = row.get(1).and_then(|o| o.as_deref()).unwrap_or("");
        if !fmt.eq_ignore_ascii_case("ROW") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "MySQL/MariaDB server has binlog_format={fmt:?}; following it needs binlog_format=ROW"
                ),
            ));
        }
        if !img.eq_ignore_ascii_case("FULL") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "MySQL/MariaDB server has binlog_row_image={img:?}; following it needs binlog_row_image=FULL"
                ),
            ));
        }
        let case_insensitive = row
            .get(2)
            .and_then(|o| o.as_deref())
            .and_then(|s| s.trim().parse::<u32>().ok())
            .is_some_and(|v| v != 0);
        Ok(case_insensitive)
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

/// The number of columns of an answer, from its first packet.
fn column_count(pkt: &[u8]) -> io::Result<usize> {
    let (count, _) = read_lenenc_slice(pkt)?;
    if count > MAX_COLUMNS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the database says that its answer has {count} columns"),
        ));
    }
    Ok(count as usize)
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
        if len > pkt.len() - pos {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated column def"));
        }
        if field_idx == 4 {
            name = String::from_utf8_lossy(&pkt[pos..pos + len]).into_owned();
        }
        pos += len;
    }
    // org_name (lenenc), then 0x0c, charset (2), length (4) and the type byte.
    let (len, consumed) = read_lenenc_slice(&pkt[pos..])?;
    let rest = pkt.get((pos + consumed).saturating_add(len as usize)..).unwrap_or_default();
    let type_byte = rest.get(7).copied().unwrap_or(253);
    // After the type come the flags, of which 32 is `unsigned`.
    let is_bool = matches!(rest.get(3..9), Some([1, 0, 0, 0, 1, flags]) if flags & 32 == 0);
    let kind = if is_bool { ColumnKind::Bool } else { mysql_kind(type_byte) };
    Ok((Column { name, kind }, type_byte))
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
            if len > pkt.len() - pos {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated text cell"));
            }
            let raw = &pkt[pos..pos + len];
            out.push(Some(if *is_bit {
                raw.iter().fold(0u64, |v, b| (v << 8) | u64::from(*b)).to_string()
            } else {
                text_of(raw).into_owned()
            }));
            pos += len;
        }
    }
    Ok(out)
}

/// A text in a query. What a backslash in quotes means depends on the settings of the server.
pub fn quote_mysql_literal(s: &str) -> String {
    if !s.contains('\\') {
        return format!("'{}'", s.replace('\'', "''"));
    }
    let mut out = "_utf8mb4 x'".to_owned();
    for b in s.bytes() {
        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{b:02x}"));
    }
    out + "'"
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
            i += usize::from(bytes[i] == b'\\' && i + 1 < bytes.len());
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
        let sql = format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, CHARACTER_SET_NAME, EXTRA FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} \
             ORDER BY ORDINAL_POSITION",
            quote_mysql_literal(&schema),
            quote_mysql_literal(&table)
        );
        if let Ok((_, rows)) = conn.query_text(&sql) {
            if !rows.is_empty() {
                let mut cols = Vec::with_capacity(rows.len());
                let mut types = Vec::with_capacity(rows.len());
                let mut unsigned = Vec::with_capacity(rows.len());
                let mut labels = Vec::with_capacity(rows.len());
                let mut charsets = Vec::new();
                let mut virtual_cols = Vec::new();
                let label = format!("{schema}.{table}");
                if processor.needs_revalidation(&label) {
                    return Err(read_again(&format!(
                        "{label} was recreated and must be revalidated"
                    )));
                }
                let reader = processor.targets.table(&label).map(|(reader, _)| reader.clone());
                for r in rows {
                    let cname = r.first().and_then(Clone::clone).unwrap_or_default();
                    let raw_type = r.get(1).and_then(|o| o.as_deref()).unwrap_or("");
                    let ctype_low = raw_type.to_ascii_lowercase();
                    let extra = r.get(3).and_then(|o| o.as_deref()).unwrap_or("");
                    let is_virtual = is_virtual_generated_extra(extra);
                    if is_virtual {
                        virtual_cols.push(cname.clone());
                    }
                    let id = reader.as_ref().filter(|r| r.id_name().eq_ignore_ascii_case(&cname));
                    if let Some(reader) = id {
                        if reader.row_predicate().is_some() {
                            let cs = r.get(2).and_then(|o| o.as_deref());
                            if let Some(reason) = unsupported_where_id_column(raw_type, cs) {
                                return Err(unsupported_where_id_column_error(
                                    &label, &cname, raw_type, reason,
                                ));
                            }
                        }
                        if ctype_low.starts_with("binary") {
                            // The binlog leaves zero bytes at the end out, and a query does not.
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!(
                                    "{label}: the ID column {cname} is {raw_type}, whose values differ between a copy and a change; use a column of another type, such as varbinary or varchar"
                                ),
                            ));
                        }
                        reader.check_id(&label, mysql_kind_by_name(raw_type))?;
                    }
                    if let Some(reader) = reader.as_ref() {
                        if let Some(pred) = reader.row_predicate() {
                            if is_unsupported_binlog_where_type(raw_type) {
                                return Err(unsupported_where_binlog_type_error(
                                    &label, &cname, raw_type,
                                ));
                            }
                            if is_virtual {
                                if pred.columns().any(|c| c.eq_ignore_ascii_case(&cname)) {
                                    return Err(unsupported_where_virtual_generated_error(
                                        &label, &cname, true,
                                    ));
                                }
                                if reader.mapped_columns().any(|c| c.eq_ignore_ascii_case(&cname)) {
                                    return Err(unsupported_where_virtual_generated_error(
                                        &label, &cname, false,
                                    ));
                                }
                            }
                            if pred.value_columns().any(|c| c.eq_ignore_ascii_case(&cname)) {
                                if let Some(reason) = unsupported_where_column_type(raw_type) {
                                    return Err(unsupported_where_column_type_error(
                                        &label, &cname, raw_type, reason,
                                    ));
                                }
                                if let Some(charset) = r.get(2).and_then(|o| o.as_deref()) {
                                    if !is_supported_where_charset(charset) {
                                        return Err(unsupported_where_charset_error(
                                            &label, &cname, charset,
                                        ));
                                    }
                                }
                            }
                        }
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
                processor.set_virtual_columns(&label, virtual_cols);
                if let Some(reader) = reader.as_ref() {
                    if let Some(pred) = reader.row_predicate() {
                        let fk_sql = format!(
                            "SELECT kcu.COLUMN_NAME, rc.CONSTRAINT_NAME, rc.DELETE_RULE, rc.UPDATE_RULE \
                             FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE kcu \
                             JOIN INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS rc \
                               ON rc.CONSTRAINT_SCHEMA = kcu.CONSTRAINT_SCHEMA \
                              AND rc.CONSTRAINT_NAME = kcu.CONSTRAINT_NAME \
                              AND rc.TABLE_NAME = kcu.TABLE_NAME \
                             WHERE kcu.TABLE_SCHEMA = {} AND kcu.TABLE_NAME = {} \
                               AND kcu.REFERENCED_TABLE_NAME IS NOT NULL",
 quote_mysql_literal(&schema), quote_mysql_literal(&table)
                        );
                        let (_, fk_rows) = conn.query_text(&fk_sql)?;
                        let where_cols: Vec<&str> = pred.columns().collect();
                        let mapped_cols: Vec<&str> = reader.mapped_columns().collect();
                        let problems = mysql_where_fk_problems(
                            &label,
                            reader.id_name(),
                            &where_cols,
                            &mapped_cols,
                            &conn.server_version,
                            fk_rows.iter().map(|r| {
                                (
                                    r.first().and_then(|o| o.as_deref()).unwrap_or(""),
                                    r.get(1).and_then(|o| o.as_deref()).unwrap_or("foreign key"),
                                    r.get(2).and_then(|o| o.as_deref()).unwrap_or(""),
                                    r.get(3).and_then(|o| o.as_deref()).unwrap_or(""),
                                )
                            }),
                        );
                        if let Some(problem) = problems.into_iter().next() {
                            return Err(io::Error::new(io::ErrorKind::InvalidInput, problem));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn run_replication_session(
    cfg: &MysqlReplConfig,
    processor: &mut MysqlCdcProcessor,
    on_stream: &mut dyn FnMut(),
) -> io::Result<()> {
    processor.begin_session();
    let mut conn = connect_expected(cfg)?;
    let case_insensitive_tables = conn.verify_binlog_settings()?;
    processor.set_case_insensitive_tables(case_insensitive_tables);
    introspect_table_columns(&mut conn, processor)?;

    let at = processor.checkpoint();
    let (start_file, start_pos) = (at.file.clone(), at.pos.max(4));

    // Enable CRC32 checksums matching server setting, and advertise MariaDB EOF/binlog capability.
    let _ = conn.exec_cmd("SET @master_binlog_checksum = @@global.binlog_checksum");
    if conn.server_version.to_ascii_lowercase().contains("mariadb") {
        let _ = conn.exec_cmd("SET @mariadb_slave_capability = 4");
    }
    // Request periodic server binlog heartbeats so idle sessions prove peer liveness.
    // MySQL 8.0.26+/8.4 reads `@source_heartbeat_period`; MySQL <=8.0 and MariaDB read `@master_heartbeat_period`.
    let hb_ns = processor.server_heartbeat_every.as_nanos();
    let _ = conn.exec_cmd(&format!("SET @source_heartbeat_period = {hb_ns}"));
    let _ = conn.exec_cmd(&format!("SET @master_heartbeat_period = {hb_ns}"));

    conn.register_slave(cfg.server_id)?;
    conn.send_binlog_dump(cfg.server_id, &start_file, start_pos)?;
    // The server answers at once, even when idle: with the reason it refuses, or with the name of the file and
    // then its beginning, which tells whether the position is still one of it.
    let mut accepted = false;
    let mut last_heartbeat = Instant::now();
    let mut last_server_packet = Instant::now();
    let mut rows = Rows { cfg, seen: None, conn: None };
    let peer_timed_out = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "MySQL binlog stream timed out waiting for server packet or heartbeat",
        )
    };
    loop {
        if !processor.is_saved() {
            let peer_wait =
                processor.peer_liveness_timeout.saturating_sub(last_server_packet.elapsed());
            let save_wait = SAVE_EVERY.min(peer_wait).max(Duration::from_millis(1));
            if !conn.stream.is_ready_within(save_wait, READ_TIMEOUT)? {
                processor.save_checkpoint()?;
            }
        }
        // Not before the stream is there, which counts as having caught up: a comparison that fails would
        // be forgotten.
        let followed_wait = processor.targets.read_in().filter(|_| accepted);
        if followed_wait.is_some_and(|w| w.is_zero()) {
            rows.seen = processor.after_reading().cloned();
            processor.read_followed(&mut rows)?;
            let peer_expired = last_server_packet.elapsed() >= processor.peer_liveness_timeout;
            if peer_expired
                && !conn.stream.is_ready_within(Duration::from_millis(1), READ_TIMEOUT)?
            {
                return Err(peer_timed_out());
            }
            if !peer_expired && last_heartbeat.elapsed() >= processor.heartbeat_every {
                processor.publish_health(&[]);
                last_heartbeat = Instant::now();
            }
            continue;
        }
        // Bound every idle wait by the followed-query deadline, local heartbeat interval, and peer-liveness timeout
        // so a silently dropped TCP connection exits through the stale/reconnect path instead of publishing Ready forever.
        let peer_wait =
            processor.peer_liveness_timeout.saturating_sub(last_server_packet.elapsed());
        if peer_wait.is_zero() {
            if !conn.stream.is_ready_within(Duration::from_millis(1), READ_TIMEOUT)? {
                return Err(peer_timed_out());
            }
        } else {
            let mut step = peer_wait.min(READ_TIMEOUT);
            if let Some(wait) = followed_wait {
                step = step.min(wait);
            }
            if accepted {
                let hb_wait = processor.heartbeat_every.saturating_sub(last_heartbeat.elapsed());
                if hb_wait.is_zero() {
                    processor.publish_health(&[]);
                    last_heartbeat = Instant::now();
                    continue;
                }
                step = step.min(hb_wait);
            }
            let step = step.max(Duration::from_millis(1));
            if !conn.stream.is_ready_within(step, READ_TIMEOUT)? {
                // The wait can end just before a packet lands, on a coarse or loaded
                // timer: recheck readiness once before declaring the peer dead, as
                // the expired-wait branch above already does.
                if last_server_packet.elapsed() >= processor.peer_liveness_timeout
                    && !conn.stream.is_ready_within(Duration::from_millis(1), READ_TIMEOUT)?
                {
                    return Err(peer_timed_out());
                }
                if accepted && last_heartbeat.elapsed() >= processor.heartbeat_every {
                    processor.publish_health(&[]);
                    last_heartbeat = Instant::now();
                }
                continue;
            }
        }
        let Some((pkt, _)) = conn.read_packet_opt(true)? else {
            if last_server_packet.elapsed() >= processor.peer_liveness_timeout
                && !conn.stream.is_ready_within(Duration::from_millis(1), READ_TIMEOUT)?
            {
                return Err(peer_timed_out());
            }
            if accepted && last_heartbeat.elapsed() >= processor.heartbeat_every {
                processor.publish_health(&[]);
                last_heartbeat = Instant::now();
            }
            continue;
        };
        last_server_packet = Instant::now();
        if pkt.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty binlog packet"));
        }
        match pkt[0] {
            0x00 => {
                let before = processor.stats.commits;
                let before_pub = processor.health_publications();
                processor.apply_raw_event(&pkt[1..])?;
                let commits = processor.stats.commits;
                if !accepted && processor.knows_file() {
                    accepted = true;
                    processor.publish_health(&[]);
                    last_heartbeat = Instant::now();
                    on_stream();
                } else if accepted && processor.health_publications() > before_pub {
                    last_heartbeat = Instant::now();
                } else if accepted && last_heartbeat.elapsed() >= processor.heartbeat_every {
                    processor.publish_health(&[]);
                    last_heartbeat = Instant::now();
                }
                if commits > before && commits.is_multiple_of(COMPACT_EVERY) {
                    processor.targets.compact_all_tiered(default_cdc_threads())?;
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

/// Follows the changes from the saved position on until the connection ends, and saves how far that was.
/// `on_stream` runs when the server has accepted.
pub fn run_replication_stream(
    cfg: &MysqlReplConfig,
    processor: &mut MysqlCdcProcessor,
    on_stream: &mut dyn FnMut(),
) -> io::Result<()> {
    let ended = run_replication_session(cfg, processor, on_stream);
    // Also after an error, or it would look as if nothing had come since the last save.
    let saved = processor.save_checkpoint();
    ended.and(saved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binlog::{
        EVENT_FORMAT_DESC, EVENT_HEARTBEAT, EVENT_QUERY, EVENT_ROTATE, EVENT_TABLE_MAP,
        EVENT_WRITE_ROWS_V2, EVENT_XID, MYSQL_TYPE_LONG, MYSQL_TYPE_VARCHAR,
    };
    use crate::TableMapping;
    use std::fs;
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use talonsearch_core::parser::parse_query;
    use talonsearch_core::schema::IndexSchema;
    use talonsearch_core::TalonEngine;

    #[test]
    fn labels_of_an_enum_are_read_as_they_are_written() {
        for (written, labels) in [
            ("enum('a','b c')", vec!["a", "b c"]),
            (r"set('it''s','x\\y','\é')", vec!["it's", r"x\y", "é"]),
        ] {
            assert_eq!(parse_labels(written).unwrap(), labels, "{written}");
        }
        assert_eq!(parse_labels("int(11)"), None);
    }

    #[test]
    fn a_length_past_the_end_of_an_answer_is_an_error() {
        let endless = [0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        let after_a_text = [&[1, b'x'][..], &endless].concat();
        assert!(parse_text_row(&after_a_text, &[false, false]).is_err());
        assert!(parse_column_def(&after_a_text).is_err());
        let named = [&[0, 0, 0, 0, 1, b'x'][..], &endless].concat();
        assert_eq!(parse_column_def(&named).unwrap().1, 253);
        assert_eq!(column_count(&[0xFC, 0, 16]).unwrap(), 4096);
        assert!(column_count(&[0xFC, 1, 16]).unwrap_err().to_string().contains("4097 columns"));
        assert!(column_count(&endless).is_err());
    }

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
            soft_delete_col: None,
            row_predicate: None,
            ..TableMapping::default()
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
            ssl_mode: SslMode::Disable,
            ssl_root_cert: None,
            expect_server: None,
        };

        let start = BinlogCheckpoint {
            file: "mariadb-bin.000007".into(),
            pos: 4,
            ..BinlogCheckpoint::default()
        };
        proc.record_checkpoint(start).unwrap();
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

    #[test]
    fn mysql_repl_config_redacts_password_in_debug_and_zeroizes_on_drop() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<MysqlReplConfig>();

        let secret = "mysql-s3cr3t-p@ss";
        let mut cfg = MysqlReplConfig {
            host: "127.0.0.1".into(),
            port: 3306,
            user: "repl".into(),
            password: Some(secret.into()),
            database: Some("app".into()),
            server_id: 1,
            ssl_mode: SslMode::Prefer,
            ssl_root_cert: None,
            expect_server: None,
        };
        let debug = format!("{cfg:?}");
        assert!(!debug.contains(secret), "debug output leaked password: {debug}");
        assert!(debug.contains("[REDACTED]"), "debug output missing redaction marker: {debug}");

        cfg.password = None;
        let no_pw_debug = format!("{cfg:?}");
        assert!(no_pw_debug.contains("password: None"), "{no_pw_debug}");
        assert!(!no_pw_debug.contains("[REDACTED]"), "{no_pw_debug}");
    }

    #[test]
    fn expect_server_is_enforced_on_sql_helper_connections() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let saw_user_sql = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&saw_user_sql);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let scramble = *b"0123456789abcdefghij";

        std::thread::spawn(move || {
            let col_def = |name: &str| {
                let mut c = Vec::new();
                for s in ["def", "", "", "", name] {
                    c.push(s.len() as u8);
                    c.extend_from_slice(s.as_bytes());
                }
                c.push(0);
                c
            };
            let send_one_cell = |sock: &mut TcpStream, col: &str, val: &str| {
                write_pkt(sock, 1, &[1]);
                write_pkt(sock, 2, &col_def(col));
                let mut row = Vec::with_capacity(1 + val.len());
                row.push(val.len() as u8);
                row.extend_from_slice(val.as_bytes());
                write_pkt(sock, 3, &row);
                write_pkt(sock, 4, &[0xFE, 0, 0, 2, 0, 0, 0]);
            };

            for incoming in listener.incoming() {
                let Ok(mut sock) = incoming else { break };
                let mut hs = Vec::new();
                hs.push(10);
                hs.extend_from_slice(b"8.4.0-mock\0");
                hs.extend_from_slice(&1u32.to_le_bytes());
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

                let mut hdr = [0u8; 4];
                if sock.read_exact(&mut hdr).is_err() {
                    continue;
                }
                let len =
                    usize::from(hdr[0]) | (usize::from(hdr[1]) << 8) | (usize::from(hdr[2]) << 16);
                let mut auth_body = vec![0u8; len];
                if sock.read_exact(&mut auth_body).is_err() {
                    continue;
                }
                write_pkt(&mut sock, hdr[3].wrapping_add(1), &[0x00, 0, 0, 2, 0, 0, 0]);

                while sock.read_exact(&mut hdr).is_ok() {
                    let plen = usize::from(hdr[0])
                        | (usize::from(hdr[1]) << 8)
                        | (usize::from(hdr[2]) << 16);
                    let mut cmd = vec![0u8; plen];
                    if sock.read_exact(&mut cmd).is_err() {
                        break;
                    }
                    if cmd.first() != Some(&COM_QUERY) {
                        break;
                    }
                    let sql = std::str::from_utf8(&cmd[1..]).unwrap_or("");
                    if sql.contains("@@server_uuid") {
                        send_one_cell(&mut sock, "@@server_uuid", "server-a-uuid");
                    } else if sql.starts_with("SET ") {
                        write_pkt(&mut sock, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                    } else if sql.contains("USER_MARKER") {
                        flag.store(true, Ordering::SeqCst);
                        send_one_cell(&mut sock, "val", "matched");
                    } else {
                        write_pkt(&mut sock, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                    }
                }
            }
        });

        let cfg = |expect: &str| MysqlReplConfig {
            host: "127.0.0.1".into(),
            port,
            user: "repl".into(),
            password: None,
            database: Some("app".into()),
            server_id: 1,
            ssl_mode: SslMode::Disable,
            ssl_root_cert: None,
            expect_server: Some(expect.to_owned()),
        };

        // Mismatched server identity fails with ConnectionAborted before sending user SQL.
        let wrong = cfg("server-b-uuid");
        let err = query_rows(&wrong, "SELECT 'USER_MARKER'", |_, _| Ok(())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted, "{err}");
        let err = visible_position(&wrong).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted, "{err}");
        assert!(
            !saw_user_sql.load(Ordering::SeqCst),
            "user SQL must never reach a mismatched server"
        );

        // Matching server identity succeeds.
        let ok = cfg("server-a-uuid");
        let mut got = Vec::new();
        query_rows(&ok, "SELECT 'USER_MARKER'", |_, row| {
            got.push(row);
            Ok(())
        })
        .unwrap();
        assert_eq!(got, vec![vec![Some("matched".to_owned())]]);
        assert!(saw_user_sql.load(Ordering::SeqCst));
    }

    #[test]
    fn idle_followed_query_stream_refreshes_heartbeat_without_advancing_last_sync_ms() {
        use std::sync::mpsc;
        use talonsearch_cdc_common::followed::{Dialect, FollowedQuery, FollowedTable};
        use talonsearch_core::WriterHealthState;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (allow_eof, wait_eof) = mpsc::channel();

        let srv = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut hs = Vec::new();
            hs.push(10);
            hs.extend_from_slice(b"11.4.0-MariaDB\0");
            hs.extend_from_slice(&1u32.to_le_bytes());
            hs.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
            hs.push(0);
            hs.extend_from_slice(&0xF7FFu16.to_le_bytes());
            hs.push(45);
            hs.extend_from_slice(&2u16.to_le_bytes());
            hs.extend_from_slice(&0x8000u16.to_le_bytes());
            hs.push(21);
            hs.extend_from_slice(&[0u8; 10]);
            hs.extend_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 0]);
            hs.extend_from_slice(b"mysql_native_password\0");
            write_pkt(&mut sock, 0, &hs);
            let _ = read_pkt(&mut sock);
            write_pkt(&mut sock, 2, &[0x00, 0, 0, 2, 0, 0, 0]);

            loop {
                let (pkt, _) = read_pkt(&mut sock);
                match pkt[0] {
                    COM_QUERY => {
                        let sql = std::str::from_utf8(&pkt[1..]).unwrap_or("");
                        if sql.contains("binlog_format") {
                            write_pkt(&mut sock, 1, &[2]);
                            write_pkt(
                                &mut sock,
                                2,
                                b"\x03def\0\0\0\x01a\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            write_pkt(
                                &mut sock,
                                3,
                                b"\x03def\0\0\0\x01b\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            write_pkt(&mut sock, 4, b"\x03ROW\x04FULL");
                            write_pkt(&mut sock, 5, &[0xFE, 0, 0, 2, 0, 0, 0]);
                        } else if sql.contains("INFORMATION_SCHEMA.COLUMNS") {
                            write_pkt(&mut sock, 1, &[3]);
                            write_pkt(
                                &mut sock,
                                2,
                                b"\x03def\0\0\0\x01a\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            write_pkt(
                                &mut sock,
                                3,
                                b"\x03def\0\0\0\x01b\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            write_pkt(
                                &mut sock,
                                4,
                                b"\x03def\0\0\0\x01c\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            let row = |a: &str, b: &str, c: &str| {
                                let mut r = Vec::new();
                                for s in [a, b, c] {
                                    r.push(s.len() as u8);
                                    r.extend_from_slice(s.as_bytes());
                                }
                                r
                            };
                            write_pkt(&mut sock, 5, &row("id", "int unsigned", "utf8mb4"));
                            write_pkt(&mut sock, 6, &[0xFE, 0, 0, 2, 0, 0, 0]);
                        } else {
                            write_pkt(&mut sock, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                        }
                    }
                    COM_REGISTER_SLAVE => {
                        write_pkt(&mut sock, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                    }
                    COM_BINLOG_DUMP => {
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

                        let _ = wait_eof.recv_timeout(Duration::from_secs(5));
                        write_pkt(&mut sock, 3, &[0xFE, 0, 0, 2, 0]);
                        break;
                    }
                    _ => break,
                }
            }
        });

        let root = std::env::temp_dir().join(format!("talon_mysql_idle_hb_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let eng = Arc::new(TalonEngine::create_empty(&root, IndexSchema::default()).unwrap());
        let reader = TalonEngine::open_read_only_live(&root).unwrap();
        let seeded_sync = 1_700_000_000_000u64;
        let seeded_cursor = (7u64 << 32) | 4;
        eng.set_writer_health(WriterHealthState::Stale, 100, seeded_sync, seeded_cursor);

        let mut proc = MysqlCdcProcessor::new_multi(Vec::new(), None).unwrap();
        proc.set_heartbeat_every(Duration::from_millis(20));
        proc.record_checkpoint(BinlogCheckpoint {
            file: "mariadb-bin.000007".into(),
            pos: 4,
            ..BinlogCheckpoint::default()
        })
        .unwrap();
        let hour = Duration::from_secs(3600);
        proc.follow_query(FollowedQuery {
            engine: Arc::clone(&eng),
            query: "SELECT id FROM app.docs".into(),
            dialect: Dialect::MySql,
            tables: vec![FollowedTable {
                schema: "app".into(),
                table: "docs".into(),
                column: "id".into(),
            }],
            compare: Arc::new(|_| Ok(true)),
            compare_every: hour,
            compare_in: hour,
            skipped: talonsearch_cdc_common::SkippedRows::default(),
        });

        let cfg = MysqlReplConfig {
            host: "127.0.0.1".into(),
            port,
            user: "repl".into(),
            password: Some("pw123".into()),
            database: Some("app".into()),
            server_id: 947_202,
            ssl_mode: SslMode::Disable,
            ssl_root_cert: None,
            expect_server: None,
        };

        let (accepted_tx, accepted_rx) = mpsc::channel();
        let obs_root = root.clone();
        let obs = std::thread::spawn(move || {
            let obs_reader = TalonEngine::open_read_only_live(&obs_root).unwrap();
            let accepted_hb = accepted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut now_h = obs_reader.writer_health().unwrap();
            while now_h.heartbeat_ms <= accepted_hb && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                now_h = obs_reader.writer_health().unwrap();
            }
            assert!(now_h.heartbeat_ms > accepted_hb, "idle followed-query stream must heartbeat");
            assert_eq!(
                now_h.last_sync_ms, seeded_sync,
                "idle heartbeat must preserve last_sync_ms"
            );
            assert_eq!(now_h.source_lsn, seeded_cursor, "idle heartbeat must preserve source_lsn");
            let _ = allow_eof.send(());
        });

        let mut on_stream = || {
            let h = reader.writer_health().unwrap();
            assert_eq!(h.state, WriterHealthState::Ready);
            assert_eq!(h.last_sync_ms, seeded_sync, "stream acceptance must preserve last_sync_ms");
            let _ = accepted_tx.send(h.heartbeat_ms);
        };
        run_replication_stream(&cfg, &mut proc, &mut on_stream).unwrap();
        obs.join().unwrap();
        srv.join().unwrap();

        drop((proc, reader, eng));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn deferred_commits_during_owed_comparison_still_advance_heartbeat() {
        use std::sync::{mpsc, Mutex};
        use talonsearch_cdc_common::followed::{Dialect, FollowedQuery, FollowedTable};
        use talonsearch_core::WriterHealthState;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (cmp_started_tx, cmp_started_rx) = mpsc::channel();
        let (allow_cmp_done_tx, allow_cmp_done_rx) = mpsc::channel();
        let allow_cmp_done_rx = Mutex::new(allow_cmp_done_rx);
        let (allow_eof_tx, allow_eof_rx) = mpsc::channel();

        let srv = std::thread::spawn(move || {
            let send_handshake = |sock: &mut TcpStream| -> bool {
                let mut hs = Vec::new();
                hs.push(10);
                hs.extend_from_slice(b"11.4.0-MariaDB\0");
                hs.extend_from_slice(&1u32.to_le_bytes());
                hs.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
                hs.push(0);
                hs.extend_from_slice(&0xF7FFu16.to_le_bytes());
                hs.push(45);
                hs.extend_from_slice(&2u16.to_le_bytes());
                hs.extend_from_slice(&0x8100u16.to_le_bytes());
                hs.push(21);
                hs.extend_from_slice(&[0u8; 10]);
                hs.extend_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 0]);
                hs.extend_from_slice(b"mysql_native_password\0");
                write_pkt(sock, 0, &hs);
                let _ = read_pkt(sock);
                write_pkt(sock, 2, &[0x00, 0, 0, 2, 0, 0, 0]);
                true
            };
            let (mut sock, _) = listener.accept().unwrap();
            send_handshake(&mut sock);

            // Handle any helper Rows connection (e.g. wait_until_visible) concurrently.
            let helper = std::thread::spawn(move || {
                let _ = listener.set_nonblocking(true);
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut hs_sock, _)) => {
                            let _ = hs_sock.set_nonblocking(false);
                            let _ = hs_sock.set_read_timeout(Some(Duration::from_secs(2)));
                            send_handshake(&mut hs_sock);
                            loop {
                                let mut hdr = [0u8; 4];
                                if hs_sock.read_exact(&mut hdr).is_err() {
                                    break;
                                }
                                let len = u32::from(hdr[0])
                                    | (u32::from(hdr[1]) << 8)
                                    | (u32::from(hdr[2]) << 16);
                                let mut payload = vec![0u8; len as usize];
                                if hs_sock.read_exact(&mut payload).is_err() {
                                    break;
                                }
                                if payload.first() == Some(&COM_QUERY) {
                                    let sql = std::str::from_utf8(&payload[1..]).unwrap_or("");
                                    if sql.contains("binlog_snapshot_") {
                                        write_pkt(&mut hs_sock, 1, &[2]);
                                        write_pkt(
                                            &mut hs_sock,
                                            2,
                                            b"\x03def\0\0\0\x0dVariable_name\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                                        );
                                        write_pkt(
                                            &mut hs_sock,
                                            3,
                                            b"\x03def\0\0\0\x05Value\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                                        );
                                        let row = |k: &str, v: &str| {
                                            let mut r = Vec::new();
                                            r.push(k.len() as u8);
                                            r.extend_from_slice(k.as_bytes());
                                            r.push(v.len() as u8);
                                            r.extend_from_slice(v.as_bytes());
                                            r
                                        };
                                        write_pkt(
                                            &mut hs_sock,
                                            4,
                                            &row("binlog_snapshot_file", "mariadb-bin.000007"),
                                        );
                                        write_pkt(
                                            &mut hs_sock,
                                            5,
                                            &row("binlog_snapshot_position", "999999"),
                                        );
                                        write_pkt(&mut hs_sock, 6, &[0xFE, 0, 0, 2, 0, 0, 0]);
                                    } else if sql.contains("MASTER STATUS")
                                        || sql.contains("BINARY LOG STATUS")
                                    {
                                        write_pkt(&mut hs_sock, 1, &[2]);
                                        write_pkt(
                                            &mut hs_sock,
                                            2,
                                            b"\x03def\0\0\0\x04File\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                                        );
                                        write_pkt(
                                            &mut hs_sock,
                                            3,
                                            b"\x03def\0\0\0\x08Position\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                                        );
                                        let mut row = Vec::new();
                                        let f = b"mariadb-bin.000007";
                                        row.push(f.len() as u8);
                                        row.extend_from_slice(f);
                                        let p = b"999999";
                                        row.push(p.len() as u8);
                                        row.extend_from_slice(p);
                                        write_pkt(&mut hs_sock, 4, &row);
                                        write_pkt(&mut hs_sock, 5, &[0xFE, 0, 0, 2, 0, 0, 0]);
                                    } else {
                                        write_pkt(&mut hs_sock, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                                    }
                                }
                            }
                            break;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            loop {
                let (pkt, _) = read_pkt(&mut sock);
                match pkt[0] {
                    COM_QUERY => {
                        let sql = std::str::from_utf8(&pkt[1..]).unwrap_or("");
                        if sql.contains("binlog_format") {
                            write_pkt(&mut sock, 1, &[2]);
                            write_pkt(
                                &mut sock,
                                2,
                                b"\x03def\0\0\0\x01a\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            write_pkt(
                                &mut sock,
                                3,
                                b"\x03def\0\0\0\x01b\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            write_pkt(&mut sock, 4, b"\x03ROW\x04FULL");
                            write_pkt(&mut sock, 5, &[0xFE, 0, 0, 2, 0, 0, 0]);
                        } else if sql.contains("INFORMATION_SCHEMA.COLUMNS") {
                            write_pkt(&mut sock, 1, &[3]);
                            write_pkt(
                                &mut sock,
                                2,
                                b"\x03def\0\0\0\x01a\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            write_pkt(
                                &mut sock,
                                3,
                                b"\x03def\0\0\0\x01b\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            write_pkt(
                                &mut sock,
                                4,
                                b"\x03def\0\0\0\x01c\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            let row = |a: &str, b: &str, c: &str| {
                                let mut r = Vec::new();
                                for s in [a, b, c] {
                                    r.push(s.len() as u8);
                                    r.extend_from_slice(s.as_bytes());
                                }
                                r
                            };
                            write_pkt(&mut sock, 5, &row("id", "int unsigned", "utf8mb4"));
                            write_pkt(&mut sock, 6, &[0xFE, 0, 0, 2, 0, 0, 0]);
                        } else {
                            write_pkt(&mut sock, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                        }
                    }
                    COM_REGISTER_SLAVE => {
                        write_pkt(&mut sock, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                    }
                    COM_BINLOG_DUMP => {
                        let mut seq = 1u8;
                        let mut rot = Vec::new();
                        rot.extend_from_slice(&4u64.to_le_bytes());
                        rot.extend_from_slice(b"mariadb-bin.000007");
                        write_pkt(&mut sock, seq, &binlog_frame(EVENT_ROTATE, 0, 0, &rot));
                        seq = seq.wrapping_add(1);

                        let mut fde = Vec::new();
                        fde.extend_from_slice(&4u16.to_le_bytes());
                        fde.extend_from_slice(&[0u8; 50]);
                        fde.extend_from_slice(&1u32.to_le_bytes());
                        fde.push(19);
                        write_pkt(&mut sock, seq, &binlog_frame(EVENT_FORMAT_DESC, 1, 100, &fde));
                        seq = seq.wrapping_add(1);

                        // Trigger an owed comparison on followed table app.docs via TRUNCATE.
                        let mut q = vec![0u8; 13];
                        q[8] = 3;
                        q.extend_from_slice(b"app\0TRUNCATE TABLE docs");
                        write_pkt(&mut sock, seq, &binlog_frame(EVENT_QUERY, 1, 150, &q));
                        seq = seq.wrapping_add(1);

                        // Stream frequent XID commits every 8ms (< heartbeat_every = 25ms) until
                        // the observer confirms heartbeat_ms advanced while last_sync_ms/source_lsn stayed fixed.
                        for i in 1..=200u32 {
                            if allow_eof_rx.try_recv().is_ok() {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(8));
                            let pos = 150 + i * 20;
                            write_pkt(
                                &mut sock,
                                seq,
                                &binlog_frame(EVENT_XID, 1, pos, &u64::from(i).to_le_bytes()),
                            );
                            seq = seq.wrapping_add(1);
                        }
                        let _ = allow_eof_rx.recv_timeout(Duration::from_secs(2));
                        write_pkt(&mut sock, seq, &[0xFE, 0, 0, 2, 0]);
                        break;
                    }
                    _ => break,
                }
            }
            let _ = helper.join();
        });

        let root =
            std::env::temp_dir().join(format!("talon_mysql_deferred_hb_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let eng = Arc::new(TalonEngine::create_empty(&root, IndexSchema::default()).unwrap());
        let reader = TalonEngine::open_read_only_live(&root).unwrap();
        let seeded_sync = 1_700_000_000_000u64;
        let seeded_cursor = (7u64 << 32) | 4;
        eng.set_writer_health(WriterHealthState::Stale, 100, seeded_sync, seeded_cursor);

        let mut proc = MysqlCdcProcessor::new_multi(Vec::new(), None).unwrap();
        proc.set_heartbeat_every(Duration::from_millis(25));
        proc.record_checkpoint(BinlogCheckpoint {
            file: "mariadb-bin.000007".into(),
            pos: 4,
            ..BinlogCheckpoint::default()
        })
        .unwrap();
        proc.follow_query(FollowedQuery {
            engine: Arc::clone(&eng),
            query: "SELECT id FROM app.docs".into(),
            dialect: Dialect::MySql,
            tables: vec![FollowedTable {
                schema: "app".into(),
                table: "docs".into(),
                column: "id".into(),
            }],
            compare: Arc::new(move |_| {
                let _ = cmp_started_tx.send(());
                let _ = allow_cmp_done_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                Ok(true)
            }),
            compare_every: Duration::from_secs(3600),
            compare_in: Duration::from_secs(3600),
            skipped: talonsearch_cdc_common::SkippedRows::default(),
        });

        let cfg = MysqlReplConfig {
            host: "127.0.0.1".into(),
            port,
            user: "repl".into(),
            password: Some("pw123".into()),
            database: Some("app".into()),
            server_id: 947_203,
            ssl_mode: SslMode::Disable,
            ssl_root_cert: None,
            expect_server: None,
        };

        let (accepted_tx, accepted_rx) = mpsc::channel();
        let obs_root = root.clone();
        let obs = std::thread::spawn(move || {
            let obs_reader = TalonEngine::open_read_only_live(&obs_root).unwrap();
            let _accepted_hb = accepted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            cmp_started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("owed comparison must start before asserting deferred-commit heartbeats");
            let hb_at_cmp_start = obs_reader.writer_health().unwrap().heartbeat_ms;
            // Even while frequent deferred commits arrive before the owed comparison completes,
            // heartbeat_ms must advance while last_sync_ms and source_lsn stay at the applied boundary.
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut h = obs_reader.writer_health().unwrap();
            while h.heartbeat_ms <= hb_at_cmp_start && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
                h = obs_reader.writer_health().unwrap();
            }
            assert!(
                h.heartbeat_ms > hb_at_cmp_start,
                "frequent deferred commits must not suppress periodic heartbeats during owed comparison"
            );
            assert_eq!(h.last_sync_ms, seeded_sync, "deferred commits must preserve last_sync_ms");
            assert_eq!(h.source_lsn, seeded_cursor, "deferred commits must preserve source_lsn");
            let _ = allow_cmp_done_tx.send(());
            let _ = allow_eof_tx.send(());
        });

        let mut on_stream = || {
            let h = reader.writer_health().unwrap();
            let _ = accepted_tx.send(h.heartbeat_ms);
        };
        run_replication_stream(&cfg, &mut proc, &mut on_stream).unwrap();
        obs.join().unwrap();
        srv.join().unwrap();

        drop((proc, reader, eng));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn peer_liveness_accepts_server_heartbeats_and_times_out_silent_peer() {
        use std::sync::mpsc;
        use talonsearch_core::WriterHealthState;

        let handshake_and_accept = |sock: &mut TcpStream| -> Vec<String> {
            let mut hs = Vec::new();
            hs.push(10);
            hs.extend_from_slice(b"8.4.0\0");
            hs.extend_from_slice(&1u32.to_le_bytes());
            hs.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
            hs.push(0);
            hs.extend_from_slice(&0xF7FFu16.to_le_bytes());
            hs.push(45);
            hs.extend_from_slice(&2u16.to_le_bytes());
            hs.extend_from_slice(&0x8100u16.to_le_bytes());
            hs.push(21);
            hs.extend_from_slice(&[0u8; 10]);
            hs.extend_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 0]);
            hs.extend_from_slice(b"mysql_native_password\0");
            write_pkt(sock, 0, &hs);
            let _ = read_pkt(sock);
            write_pkt(sock, 2, &[0x00, 0, 0, 2, 0, 0, 0]);

            let mut queries = Vec::new();
            loop {
                let (pkt, _) = read_pkt(sock);
                match pkt[0] {
                    COM_QUERY => {
                        let sql = std::str::from_utf8(&pkt[1..]).unwrap_or("").to_owned();
                        if sql.contains("binlog_format") {
                            write_pkt(sock, 1, &[2]);
                            write_pkt(
                                sock,
                                2,
                                b"\x03def\0\0\0\x01a\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            write_pkt(
                                sock,
                                3,
                                b"\x03def\0\0\0\x01b\0\x0c\x21\0\x10\0\0\0\xfd\0\0\0\0\0",
                            );
                            write_pkt(sock, 4, b"\x03ROW\x04FULL");
                            write_pkt(sock, 5, &[0xFE, 0, 0, 2, 0, 0, 0]);
                        } else {
                            write_pkt(sock, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                        }
                        queries.push(sql);
                    }
                    COM_REGISTER_SLAVE => {
                        write_pkt(sock, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                    }
                    COM_BINLOG_DUMP => {
                        let mut rot = Vec::new();
                        rot.extend_from_slice(&4u64.to_le_bytes());
                        rot.extend_from_slice(b"mysql-bin.000009");
                        write_pkt(sock, 1, &binlog_frame(EVENT_ROTATE, 0, 0, &rot));

                        let mut fde = Vec::new();
                        fde.extend_from_slice(&4u16.to_le_bytes());
                        fde.extend_from_slice(&[0u8; 50]);
                        fde.extend_from_slice(&1u32.to_le_bytes());
                        fde.push(19);
                        write_pkt(sock, 2, &binlog_frame(EVENT_FORMAT_DESC, 1, 100, &fde));
                        break;
                    }
                    _ => break,
                }
            }
            queries
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_silent_tx, done_silent_rx) = mpsc::channel();

        let srv = std::thread::spawn(move || {
            // Session 1: idle server sends periodic EVENT_HEARTBEAT frames every 25ms, twenty
            // times inside the 500ms peer_liveness_timeout, for over twice that timeout, then
            // closes cleanly on EOF. The wide margins keep a descheduled server or client
            // thread on a loaded runner from opening a real gap in the packet stream.
            let (mut sock1, _) = listener.accept().unwrap();
            let queries = handshake_and_accept(&mut sock1);
            assert!(
                queries.iter().any(|q| q.contains("@source_heartbeat_period = 25000000")),
                "expected @source_heartbeat_period request, got {queries:?}"
            );
            assert!(
                queries.iter().any(|q| q.contains("@master_heartbeat_period = 25000000")),
                "expected @master_heartbeat_period request, got {queries:?}"
            );
            let mut seq = 3u8;
            for i in 1..=48u32 {
                std::thread::sleep(Duration::from_millis(25));
                write_pkt(
                    &mut sock1,
                    seq,
                    &binlog_frame(EVENT_HEARTBEAT, 0, 100 + i * 10, b"mysql-bin.000009"),
                );
                seq = seq.wrapping_add(1);
            }
            write_pkt(&mut sock1, seq, &[0xFE, 0, 0, 2, 0]);

            // Session 2: server accepts the dump then goes silently dark (socket stays open, zero packets).
            let (mut sock2, _) = listener.accept().unwrap();
            let _ = handshake_and_accept(&mut sock2);
            let _ = done_silent_rx.recv_timeout(Duration::from_secs(5));
            drop(sock2);
        });

        let root =
            std::env::temp_dir().join(format!("talon_mysql_peer_live_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let eng = Arc::new(TalonEngine::create_empty(&root, IndexSchema::default()).unwrap());
        let reader = TalonEngine::open_read_only_live(&root).unwrap();
        eng.record_stream_health(false, WriterHealthState::Stale, 100, false, None);

        let map =
            TableMapping { schema: "app".into(), table: "t".into(), ..TableMapping::default() };
        let mut proc = MysqlCdcProcessor::new_multi(vec![(map, Arc::clone(&eng))], None).unwrap();
        proc.set_server_heartbeat_every(Duration::from_millis(25));
        proc.set_heartbeat_every(Duration::from_millis(30));
        proc.set_peer_liveness_timeout(Duration::from_millis(500));
        proc.record_checkpoint(BinlogCheckpoint {
            file: "mysql-bin.000009".into(),
            pos: 4,
            ..BinlogCheckpoint::default()
        })
        .unwrap();

        let cfg = MysqlReplConfig {
            host: "127.0.0.1".into(),
            port,
            user: "repl".into(),
            password: Some("pw123".into()),
            database: Some("app".into()),
            server_id: 947_204,
            ssl_mode: SslMode::Disable,
            ssl_root_cert: None,
            expect_server: None,
        };

        // Session 1 runs ~1.2s (> twice the 500ms peer_liveness_timeout) and succeeds because
        // heartbeats arrive every 25ms.
        let mut on_stream = || {};
        run_replication_stream(&cfg, &mut proc, &mut on_stream)
            .expect("idle server sending heartbeats must stay healthy past peer_liveness_timeout");
        let h1 = reader.writer_health().unwrap();
        assert_eq!(h1.state, WriterHealthState::Ready);
        assert_eq!(h1.source_lsn, (9u64 << 32) | 0x0244);
        assert_eq!(h1.last_sync_ms, 0, "server heartbeats must not advance last_sync_ms");

        // Session 2 goes silent after Rotate+FDE and must fail promptly with TimedOut (connection error).
        let started = Instant::now();
        let err = run_replication_stream(&cfg, &mut proc, &mut on_stream)
            .expect_err("silently hung MySQL peer must time out instead of looping forever");
        let elapsed = started.elapsed();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "expected TimedOut, got {err}");
        assert!(
            talonsearch_cdc_common::is_connection_error(&err),
            "peer timeout must trigger stale/reconnect path"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "silent peer should time out promptly, took {elapsed:?}"
        );
        // Simulate caller's reconnect handler marking stream stale on connection error.
        eng.record_stream_health(false, WriterHealthState::Stale, 999, false, None);
        assert_eq!(reader.writer_health().unwrap().state, WriterHealthState::Stale);

        let _ = done_silent_tx.send(());
        srv.join().unwrap();
        drop((proc, reader, eng));
        let _ = fs::remove_dir_all(&root);
    }
}
