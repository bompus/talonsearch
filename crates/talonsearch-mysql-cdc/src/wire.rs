//! Synchronous pure-Rust MySQL 5.7/8.x & MariaDB 10.x/11.x wire-protocol client with TLS
//! (`rustls`), `mysql_native_password` + `caching_sha2_password` authentication, automatic
//! `INFORMATION_SCHEMA` column introspection, consistent-snapshot `SELECT` backfill, and
//! `COM_REGISTER_SLAVE` + `COM_BINLOG_DUMP` row-based CDC streaming.

use crate::{BinlogCheckpoint, MysqlCdcProcessor, TableMapping};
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
use std::time::Duration;
use talonsearch_core::doc::DocInput;

const BACKFILL_SEGMENT_BATCH: usize = 65_536;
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

/// Parsed fields extracted from a `mysql://` or `mariadb://` connection URL.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedMysqlUrl {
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

/// Parses a `mysql://` or `mariadb://` connection URI without external URL crates.
pub fn parse_mysql_url(url: &str) -> io::Result<ParsedMysqlUrl> {
    let rest = url.strip_prefix("mysql://").or_else(|| url.strip_prefix("mariadb://")).ok_or_else(
        || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MySQL URL: expected mysql:// or mariadb:// scheme",
            )
        },
    )?;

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

    let mut parsed = ParsedMysqlUrl::default();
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
                "sslmode" | "ssl-mode" if !val.is_empty() => {
                    parsed.ssl_mode = Some(SslMode::parse(&val)?);
                }
                "sslrootcert" | "ssl-ca" if !val.is_empty() => {
                    parsed.ssl_root_cert = Some(PathBuf::from(val));
                }
                _ => {}
            }
        }
    }
    Ok(parsed)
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
}

/// Minimal FIPS 180-4 SHA-1 implementation for `mysql_native_password` challenge-response auth
/// (avoids adding an external `sha1` crate to the workspace).
#[expect(clippy::many_single_char_names, reason = "standard FIPS 180-4 SHA-1 variable names")]
pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp =
                a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

/// Computes `mysql_native_password` token: `SHA1(pw) XOR SHA1(scramble || SHA1(SHA1(pw)))`.
pub fn mysql_native_password_token(password: &str, scramble: &[u8]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let stage1 = sha1_digest(password.as_bytes());
    let stage2 = sha1_digest(&stage1);
    let mut combined = Vec::with_capacity(scramble.len() + 20);
    combined.extend_from_slice(scramble);
    combined.extend_from_slice(&stage2);
    let mask = sha1_digest(&combined);
    let mut out = vec![0u8; 20];
    for i in 0..20 {
        out[i] = stage1[i] ^ mask[i];
    }
    out
}

/// Computes `caching_sha2_password` fast-auth token: `SHA256(pw) XOR SHA256(SHA256(SHA256(pw)) || scramble)`.
pub fn caching_sha2_password_token(password: &str, scramble: &[u8]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let stage1 = Sha256::digest(password.as_bytes());
    let stage2 = Sha256::digest(stage1);
    let mut hasher = Sha256::new();
    hasher.update(stage2);
    hasher.update(scramble);
    let mask = hasher.finalize();
    let mut out = vec![0u8; 32];
    for i in 0..32 {
        out[i] = stage1[i] ^ mask[i];
    }
    out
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
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
        ]
    }
}

fn load_pem_certs(path: &Path) -> io::Result<Vec<CertificateDer<'static>>> {
    let raw = fs::read_to_string(path)?;
    let mut certs = Vec::new();
    let mut in_cert = false;
    let mut b64 = String::new();
    for line in raw.lines() {
        let t = line.trim();
        if t == "-----BEGIN CERTIFICATE-----" {
            in_cert = true;
            b64.clear();
        } else if t == "-----END CERTIFICATE-----" {
            in_cert = false;
            let der = decode_base64_simple(&b64)?;
            certs.push(CertificateDer::from(der));
        } else if in_cert {
            b64.push_str(t);
        }
    }
    if certs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("no PEM certificates found in {}", path.display()),
        ));
    }
    Ok(certs)
}

fn decode_base64_simple(input: &str) -> io::Result<Vec<u8>> {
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

#[expect(deprecated, reason = "ring provider keeps pure-Rust build without aws-lc-sys")]
fn build_tls_config(ssl_mode: SslMode, root_cert: Option<&Path>) -> io::Result<Arc<ClientConfig>> {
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
    let mut roots = RootCertStore::empty();
    if let Some(pem) = root_cert {
        for cert in load_pem_certs(pem)? {
            roots
                .add(cert)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    Ok(Arc::new(builder.with_root_certificates(roots).with_no_client_auth()))
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
    Closed,
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
            Self::Closed => Err(io::Error::new(io::ErrorKind::NotConnected, "closed transport")),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
            Self::Closed => Err(io::Error::new(io::ErrorKind::NotConnected, "closed transport")),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
            Self::Closed => Ok(()),
        }
    }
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
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, msg)
}

struct MysqlConn {
    reader: BufReader<Transport>,
    is_tls: bool,
    deprecate_eof: bool,
    server_version: String,
}

impl MysqlConn {
    fn connect(cfg: &MysqlReplConfig) -> io::Result<Self> {
        let tcp = TcpStream::connect((cfg.host.as_str(), cfg.port))?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(Duration::from_secs(60)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(30)))?;

        let mut conn = Self {
            reader: BufReader::with_capacity(64 * 1024, Transport::Plain(tcp)),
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

            let tls_cfg = build_tls_config(cfg.ssl_mode, cfg.ssl_root_cert.as_deref())?;
            let server_name = ServerName::try_from(cfg.host.clone()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid TLS host {}", cfg.host),
                )
            })?;
            let plain = match std::mem::replace(conn.reader.get_mut(), Transport::Closed) {
                Transport::Plain(s) => s,
                Transport::Tls(_) | Transport::Closed => unreachable!(),
            };
            let client_conn = ClientConnection::new(tls_cfg, server_name)
                .map_err(|e| io::Error::other(e.to_string()))?;
            conn.reader = BufReader::with_capacity(
                64 * 1024,
                Transport::Tls(Box::new(StreamOwned::new(client_conn, plain))),
            );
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
                    match self.reader.read(&mut hdr[..1]) {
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
                self.reader.read_exact(&mut hdr[1..])?;
            } else {
                self.reader.read_exact(&mut hdr)?;
            }
            first_chunk = false;
            let len =
                usize::from(hdr[0]) | (usize::from(hdr[1]) << 8) | (usize::from(hdr[2]) << 16);
            last_seq = hdr[3];
            let start = assembled.len();
            assembled.resize(start + len, 0);
            if len > 0 {
                self.reader.read_exact(&mut assembled[start..])?;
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
        let stream = self.reader.get_mut();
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
    fn query_text_stream<F>(&mut self, sql: &str, mut on_row: F) -> io::Result<Vec<String>>
    where
        F: FnMut(Vec<Option<String>>) -> io::Result<()>,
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
        for _ in 0..col_count {
            let (col_pkt, _) = self.read_packet()?;
            cols.push(parse_column_def_name(&col_pkt)?);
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
            on_row(parse_text_row(&rpkt, col_count)?)?;
        }
        Ok(cols)
    }

    /// Executes a `COM_QUERY` text-protocol SELECT/SHOW and returns `(column_names, rows)`.
    #[expect(clippy::type_complexity, reason = "returns column headers and nullable text cells")]
    fn query_text(&mut self, sql: &str) -> io::Result<(Vec<String>, Vec<Vec<Option<String>>>)> {
        let mut rows = Vec::new();
        let cols = self.query_text_stream(sql, |row| {
            rows.push(row);
            Ok(())
        })?;
        Ok((cols, rows))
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
        Ok(BinlogCheckpoint { file, pos, gtid })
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

fn parse_column_def_name(pkt: &[u8]) -> io::Result<String> {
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
    Ok(name)
}

fn parse_text_row(pkt: &[u8], col_count: usize) -> io::Result<Vec<Option<String>>> {
    let mut pos = 0usize;
    let mut out = Vec::with_capacity(col_count);
    for _ in 0..col_count {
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
            out.push(Some(String::from_utf8_lossy(&pkt[pos..pos + len]).into_owned()));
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

fn validate_backfill_where(expr: &str) -> io::Result<()> {
    if expr.contains(';') || expr.contains("--") || expr.contains("/*") || expr.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe SQL characters in backfill_where: {expr:?}"),
        ));
    }
    Ok(())
}

fn parse_enum_labels(column_type: &str) -> Option<Vec<String>> {
    let trimmed = column_type.trim();
    if trimmed.len() < 7
        || !trimmed.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("enum("))
        || !trimmed.ends_with(')')
    {
        return None;
    }
    let inner = &trimmed[5..trimmed.len() - 1];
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

fn introspect_table_columns(
    conn: &mut MysqlConn,
    processor: &mut MysqlCdcProcessor,
) -> io::Result<()> {
    let mappings: Vec<(String, String)> =
        processor.mappings().iter().map(|m| (m.schema.clone(), m.table.clone())).collect();
    for (schema, table) in mappings {
        validate_sql_ident(&schema, "schema")?;
        validate_sql_ident(&table, "table")?;
        let sql = format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = '{schema}' AND TABLE_NAME = '{table}' \
             ORDER BY ORDINAL_POSITION"
        );
        if let Ok((_, rows)) = conn.query_text(&sql) {
            if !rows.is_empty() {
                let mut cols = Vec::with_capacity(rows.len());
                let mut unsigned = Vec::with_capacity(rows.len());
                let mut enums = Vec::with_capacity(rows.len());
                for r in rows {
                    let cname = r.first().and_then(Clone::clone).unwrap_or_default();
                    let raw_type = r.get(1).and_then(|o| o.as_deref()).unwrap_or("");
                    let ctype_low = raw_type.to_ascii_lowercase();
                    cols.push(cname);
                    unsigned.push(ctype_low.contains("unsigned"));
                    enums.push(parse_enum_labels(raw_type));
                }
                processor.set_table_metadata(&schema, &table, cols, unsigned, enums);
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
    let snap_ckpt = conn.show_master_status()?;
    conn.exec_cmd("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
    conn.exec_cmd("START TRANSACTION WITH CONSISTENT SNAPSHOT")?;

    let mappings: Vec<TableMapping> = processor.mappings().to_vec();
    for m in &mappings {
        validate_sql_ident(&m.schema, "schema")?;
        validate_sql_ident(&m.table, "table")?;
        validate_sql_ident(&m.id_col, "id_col")?;
        validate_sql_ident(&m.title_col, "title_col")?;
        let mut select_cols = vec![format!("`{}`", m.id_col), format!("`{}`", m.title_col)];
        let push_opt = |cols: &mut Vec<String>,
                        opt: &Option<String>,
                        label: &str|
         -> io::Result<Option<usize>> {
            if let Some(c) = opt.as_deref() {
                validate_sql_ident(c, label)?;
                let idx = cols.len();
                cols.push(format!("`{c}`"));
                Ok(Some(idx))
            } else {
                Ok(None)
            }
        };
        let code_i = push_opt(&mut select_cols, &m.code_col, "code_col")?;
        let body_i = push_opt(&mut select_cols, &m.body_col, "body_col")?;
        let tenant_i = push_opt(&mut select_cols, &m.tenant_id_col, "tenant_id_col")?;
        let cat_i = push_opt(&mut select_cols, &m.category_col, "category_col")?;
        let status_i = push_opt(&mut select_cols, &m.status_col, "status_col")?;
        let year_i = push_opt(&mut select_cols, &m.year_col, "year_col")?;
        let soft_i = push_opt(&mut select_cols, &m.soft_delete_col, "soft_delete_col")?;
        let soft_val = m.soft_delete_value.as_deref().unwrap_or("1");

        let where_sql = if let Some(ref expr) = m.backfill_where {
            validate_backfill_where(expr)?;
            format!(" WHERE ({expr})")
        } else {
            String::new()
        };
        let sql = format!(
            "SELECT {} FROM `{}`.`{}`{where_sql}",
            select_cols.join(", "),
            m.schema,
            m.table
        );
        let target_eng = processor
            .engine_for_table(&m.schema, &m.table)
            .cloned()
            .unwrap_or_else(|| Arc::clone(processor.engine()));

        let mut batch: Vec<DocInput> = Vec::with_capacity(BACKFILL_SEGMENT_BATCH);
        let mut backfilled_here: u64 = 0;
        let _ = conn.query_text_stream(&sql, |row| {
            if let Some(si) = soft_i {
                if row.get(si).and_then(|o| o.as_deref()) == Some(soft_val) {
                    return Ok(());
                }
            }
            let Some(id) =
                row.first().and_then(|o| o.as_deref()).and_then(|s| s.parse::<u64>().ok())
            else {
                return Ok(());
            };
            let cell = |opt_i: Option<usize>| -> String {
                opt_i.and_then(|i| row.get(i)).and_then(Clone::clone).unwrap_or_default()
            };
            let cell_u32 = |opt_i: Option<usize>| -> u32 {
                let s = cell(opt_i);
                let t = s.trim();
                t.parse::<u32>()
                    .ok()
                    .or_else(|| t.get(..4).and_then(|p| p.parse::<u32>().ok()))
                    .unwrap_or(0)
            };
            batch.push(DocInput {
                id,
                title: row.get(1).and_then(Clone::clone).unwrap_or_default(),
                code: cell(code_i),
                body: cell(body_i),
                tenant_id: cell_u32(tenant_i),
                category: cell(cat_i),
                status: cell(status_i),
                year: cell_u32(year_i),
            });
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
    processor.compact_all(threads)?;
    processor.record_checkpoint(snap_ckpt.clone())?;
    Ok(snap_ckpt)
}

fn run_replication_session(
    cfg: &MysqlReplConfig,
    processor: &mut MysqlCdcProcessor,
    did_backfill: &mut bool,
    printed_ready: &mut bool,
) -> io::Result<()> {
    let mut conn = MysqlConn::connect(cfg)?;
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
        (tip.file, tip.pos.max(4))
    };

    // Enable CRC32 checksums matching server setting, and advertise MariaDB EOF/binlog capability.
    let _ = conn.exec_cmd("SET @master_binlog_checksum = @@global.binlog_checksum");
    if conn.server_version.to_ascii_lowercase().contains("mariadb") {
        let _ = conn.exec_cmd("SET @mariadb_slave_capability = 4");
    }

    conn.register_slave(cfg.server_id)?;
    conn.send_binlog_dump(cfg.server_id, &start_file, start_pos)?;

    if cfg.print_ready && !*printed_ready {
        println!("READY");
        let _ = io::stdout().flush();
        *printed_ready = true;
    }

    let mut last_compacted_commit = processor.stats.commits;
    loop {
        if let Some(max_c) = cfg.max_commits {
            if processor.stats.commits >= max_c {
                return Ok(());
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
                if let Some(every) = cfg.compact_every {
                    if every > 0
                        && processor.stats.commits > last_compacted_commit
                        && processor.stats.commits.is_multiple_of(every)
                    {
                        processor.compact_all_tiered(cfg.threads)?;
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

fn is_retryable_error(err: &io::Error) -> bool {
    !matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData
    )
}

/// Runs the MySQL/MariaDB binlog CDC stream with bounded exponential reconnect backoff on
/// transient network/server disconnects.
pub fn run_replication_stream(
    cfg: &MysqlReplConfig,
    processor: &mut MysqlCdcProcessor,
) -> io::Result<()> {
    let mut did_backfill = false;
    let mut printed_ready = false;
    let mut attempts: u32 = 0;
    let max_backoff = cfg.reconnect_max_ms.max(250);

    loop {
        let commits_before = processor.stats.commits;
        match run_replication_session(cfg, processor, &mut did_backfill, &mut printed_ready) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if !is_retryable_error(&e) || cfg.max_reconnects == Some(0) {
                    return Err(e);
                }
                if processor.stats.commits > commits_before {
                    attempts = 0;
                }
                attempts = attempts.saturating_add(1);
                if let Some(limit) = cfg.max_reconnects {
                    if attempts > limit {
                        return Err(e);
                    }
                }
                let exp = attempts.saturating_sub(1).min(10);
                let delay_ms = (500u64.saturating_mul(1u64 << exp)).min(max_backoff);
                eprintln!(
                    "talonsearch-mysql-cdc: transient error ({e}); reconnecting in {delay_ms} ms (attempt {attempts})..."
                );
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binlog::{
        EVENT_FORMAT_DESC, EVENT_QUERY, EVENT_ROTATE, EVENT_TABLE_MAP, EVENT_WRITE_ROWS_V2,
        EVENT_XID, MYSQL_TYPE_LONG, MYSQL_TYPE_VARCHAR,
    };
    use std::net::TcpListener;
    use talonsearch_core::parser::parse_query;
    use talonsearch_core::schema::IndexSchema;
    use talonsearch_core::TalonEngine;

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
        assert!(validate_backfill_where("del = 0").is_ok());
        assert!(validate_backfill_where("del = 0; DROP TABLE x").is_err());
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
            id_col: "id".into(),
            title_col: "title".into(),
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
        let mut proc = MysqlCdcProcessor::new(
            Arc::clone(&eng),
            vec![map],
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
        };

        run_replication_stream(&cfg, &mut proc).unwrap();
        srv.join().unwrap();

        let resp = eng.search(&parse_query("mariadb binlog", 5));
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(resp.hits[0].id, 77);
        assert_eq!(proc.checkpoint().file, "mariadb-bin.000007");
        assert_eq!(proc.checkpoint().pos, 291);

        drop((proc, eng));
        let _ = fs::remove_dir_all(&root);
    }
}
