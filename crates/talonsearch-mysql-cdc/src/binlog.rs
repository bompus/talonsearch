//! Pure-Rust MySQL 5.7/8.x and MariaDB 10.x/11.x Binlog v4 Row-Based Replication (RBR) decoder.
//!
//! Decodes raw binlog event frames (`19`-byte header + payload + optional `4`-byte CRC32 checksum):
//! - `FORMAT_DESCRIPTION_EVENT` (`15`) — negotiates checksum algorithm
//! - `ROTATE_EVENT` (`4`) — tracks binlog filename and next position
//! - `QUERY_EVENT` (`2`) — `BEGIN` / `COMMIT` / `ROLLBACK` / `TRUNCATE`
//! - `XID_EVENT` (`16`) — transaction commit boundary
//! - `GTID_EVENT` (`33`, MySQL) & `MARIADB_GTID_EVENT` (`162`, MariaDB)
//! - `TABLE_MAP_EVENT` (`19`) — column types, per-type metadata, nullability, optional column names
//! - `WRITE_ROWS_EVENTv1/v2` (`23`/`30`), `UPDATE_ROWS_EVENTv1/v2` (`24`/`31`), `DELETE_ROWS_EVENTv1/v2` (`25`/`32`)
//! - `HEARTBEAT_EVENT` (`27`/`41`)

use crate::ddl::{closing, comment_len};
use crate::values::{binary_json, decimal, fraction, utc_datetime};
use rustc_hash::{FxHashMap, FxHashSet};
use std::fmt::{self, Write as _};

pub const EVENT_HEADER_LEN: usize = 19;

// Binlog v4 event type codes
pub const EVENT_QUERY: u8 = 2;
pub const EVENT_ROTATE: u8 = 4;
pub const EVENT_FORMAT_DESC: u8 = 15;
pub const EVENT_XID: u8 = 16;
pub const EVENT_TABLE_MAP: u8 = 19;
pub const EVENT_WRITE_ROWS_V1: u8 = 23;
pub const EVENT_UPDATE_ROWS_V1: u8 = 24;
pub const EVENT_DELETE_ROWS_V1: u8 = 25;
pub const EVENT_HEARTBEAT: u8 = 27;
pub const EVENT_WRITE_ROWS_V2: u8 = 30;
pub const EVENT_UPDATE_ROWS_V2: u8 = 31;
pub const EVENT_DELETE_ROWS_V2: u8 = 32;
pub const EVENT_GTID: u8 = 33;
pub const EVENT_XA_PREPARE: u8 = 38;
pub const EVENT_PARTIAL_UPDATE_ROWS_V2: u8 = 39;
pub const EVENT_TRANSACTION_PAYLOAD: u8 = 40;
pub const EVENT_HEARTBEAT_V2: u8 = 41;
pub const EVENT_MARIADB_GTID: u8 = 162;
pub const EVENT_MARIADB_START_ENCRYPTION: u8 = 164;
pub const EVENT_MARIADB_QUERY_COMPRESSED: u8 = 165;
pub const EVENT_MARIADB_WRITE_ROWS_COMPRESSED_V1: u8 = 166;
pub const EVENT_MARIADB_UPDATE_ROWS_COMPRESSED_V1: u8 = 167;
pub const EVENT_MARIADB_DELETE_ROWS_COMPRESSED_V1: u8 = 168;
pub const EVENT_MARIADB_WRITE_ROWS_COMPRESSED_V2: u8 = 169;
pub const EVENT_MARIADB_UPDATE_ROWS_COMPRESSED_V2: u8 = 170;
pub const EVENT_MARIADB_DELETE_ROWS_COMPRESSED_V2: u8 = 171;

// MySQL field type codes (protocol / binlog)
pub const MYSQL_TYPE_DECIMAL: u8 = 0;
pub const MYSQL_TYPE_TINY: u8 = 1;
pub const MYSQL_TYPE_SHORT: u8 = 2;
pub const MYSQL_TYPE_LONG: u8 = 3;
pub const MYSQL_TYPE_FLOAT: u8 = 4;
pub const MYSQL_TYPE_DOUBLE: u8 = 5;
pub const MYSQL_TYPE_NULL: u8 = 6;
pub const MYSQL_TYPE_TIMESTAMP: u8 = 7;
pub const MYSQL_TYPE_LONGLONG: u8 = 8;
pub const MYSQL_TYPE_INT24: u8 = 9;
pub const MYSQL_TYPE_DATE: u8 = 10;
pub const MYSQL_TYPE_TIME: u8 = 11;
pub const MYSQL_TYPE_DATETIME: u8 = 12;
pub const MYSQL_TYPE_YEAR: u8 = 13;
pub const MYSQL_TYPE_VARCHAR: u8 = 15;
pub const MYSQL_TYPE_BIT: u8 = 16;
pub const MYSQL_TYPE_TIMESTAMP2: u8 = 17;
pub const MYSQL_TYPE_DATETIME2: u8 = 18;
pub const MYSQL_TYPE_TIME2: u8 = 19;
pub const MYSQL_TYPE_JSON: u8 = 245;
pub const MYSQL_TYPE_NEWDECIMAL: u8 = 246;
pub const MYSQL_TYPE_ENUM: u8 = 247;
pub const MYSQL_TYPE_SET: u8 = 248;
pub const MYSQL_TYPE_TINY_BLOB: u8 = 249;
pub const MYSQL_TYPE_MEDIUM_BLOB: u8 = 250;
pub const MYSQL_TYPE_LONG_BLOB: u8 = 251;
pub const MYSQL_TYPE_BLOB: u8 = 252;
pub const MYSQL_TYPE_VAR_STRING: u8 = 253;
pub const MYSQL_TYPE_STRING: u8 = 254;
pub const MYSQL_TYPE_GEOMETRY: u8 = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChecksumAlg {
    #[default]
    None,
    Crc32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RowValue {
    /// Column was absent from the binlog event's `present_bm` (for example, from a writer session
    /// still using `binlog_row_image=MINIMAL`), distinct from an explicit SQL `NULL`.
    Omitted,
    Null,
    Int(i64),
    Uint(u64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl RowValue {
    pub fn as_text(&self) -> Option<std::borrow::Cow<'_, str>> {
        match self {
            Self::Omitted | Self::Null => None,
            Self::Int(v) => Some(std::borrow::Cow::Owned(v.to_string())),
            Self::Uint(v) => Some(std::borrow::Cow::Owned(v.to_string())),
            Self::Float(v) => Some(std::borrow::Cow::Owned(v.to_string())),
            Self::Text(s) => Some(std::borrow::Cow::Borrowed(s.as_str())),
            Self::Bytes(b) => Some(String::from_utf8_lossy(b)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TableMapInfo {
    pub table_id: u64,
    pub schema: String,
    pub table: String,
    pub column_types: Vec<u8>,
    pub column_meta: Vec<u16>,
    /// Optional column names extracted from MySQL 8.0+ `binlog_row_metadata=FULL`.
    pub column_names: Option<Vec<String>>,
    /// Per-column unsigned hint (from `TABLE_MAP` optional metadata or external `INFORMATION_SCHEMA`).
    pub unsigned_flags: Vec<bool>,
    /// Whether the event itself said which columns are unsigned.
    pub has_signedness: bool,
    /// The names of an `ENUM` or `SET` column, from the event or `INFORMATION_SCHEMA.COLUMNS`.
    pub labels: Vec<Option<Vec<String>>>,
}

#[derive(Debug, Clone)]
pub struct EventHeader {
    pub timestamp: u32,
    pub event_type: u8,
    pub server_id: u32,
    pub event_length: u32,
    pub next_position: u32,
    pub flags: u16,
}

#[derive(Debug, Clone)]
pub enum BinlogEvent {
    FormatDescription {
        binlog_version: u16,
        server_version: String,
        checksum: ChecksumAlg,
    },
    Rotate {
        next_position: u64,
        next_file: String,
    },
    Query {
        schema: String,
        query: String,
        escapes: Escapes,
    },
    Xid {
        xid: u64,
    },
    /// The rows before it wait for an `XA COMMIT`, unless it is all in `one_phase`. `xid` is as in that
    /// statement.
    XaPrepare {
        xid: String,
        one_phase: bool,
    },
    Gtid {
        gtid: String,
        starts_tx: bool,
    },
    TableMap(TableMapInfo),
    WriteRows {
        table_id: u64,
        rows: Vec<Vec<RowValue>>,
    },
    UpdateRows {
        table_id: u64,
        rows: Vec<(Vec<RowValue>, Vec<RowValue>)>,
    },
    DeleteRows {
        table_id: u64,
        rows: Vec<Vec<RowValue>>,
    },
    Heartbeat,
    Ignored {
        event_type: u8,
    },
}

#[derive(Debug, Clone)]
pub struct DecodeError(pub String);

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DecodeError {}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    const fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_u8(&mut self) -> Result<u8, DecodeError> {
        if self.pos >= self.buf.len() {
            return Err(DecodeError("unexpected EOF reading u8".to_owned()));
        }
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if n > self.remaining() {
            return Err(DecodeError(format!(
                "unexpected EOF reading {n} bytes (remaining {})",
                self.remaining()
            )));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn read_u16_le(&mut self) -> Result<u16, DecodeError> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u16_be(&mut self) -> Result<u16, DecodeError> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn read_u24_le(&mut self) -> Result<u32, DecodeError> {
        let b = self.read_bytes(3)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], 0]))
    }

    fn read_i24_le(&mut self) -> Result<i32, DecodeError> {
        let u = self.read_u24_le()?;
        Ok(if (u & 0x0080_0000) != 0 { (u | 0xFF00_0000) as i32 } else { u as i32 })
    }

    fn read_u32_le(&mut self) -> Result<u32, DecodeError> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u48_le(&mut self) -> Result<u64, DecodeError> {
        let b = self.read_bytes(6)?;
        Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], 0, 0]))
    }

    fn read_u64_le(&mut self) -> Result<u64, DecodeError> {
        let b = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn read_lenenc_int(&mut self) -> Result<u64, DecodeError> {
        let first = self.read_u8()?;
        match first {
            0..=0xFA => Ok(u64::from(first)),
            0xFC => Ok(u64::from(self.read_u16_le()?)),
            0xFD => Ok(u64::from(self.read_u24_le()?)),
            0xFE => self.read_u64_le(),
            _ => Err(DecodeError(format!("invalid lenenc integer prefix 0x{first:02x}"))),
        }
    }
}

/// Stateful Binlog v4 decoder remembering checksum mode and active `TABLE_MAP_EVENT` layouts.
#[derive(Debug, Default)]
pub struct BinlogDecoder {
    pub checksum: ChecksumAlg,
    pub table_maps: FxHashMap<u64, TableMapInfo>,
    /// Optional set of tracked `schema.table` keys; unmapped tables skip row decoding completely.
    pub tracked_tables: Option<FxHashSet<String>>,
    /// `true` when MySQL/MariaDB reports `@@global.lower_case_table_names != 0`.
    pub case_insensitive_tables: bool,
    /// Optional external unsigned flags per `schema.table` (populated from `INFORMATION_SCHEMA`).
    pub table_unsigned: FxHashMap<String, Vec<bool>>,
    /// Optional external ENUM value labels per `schema.table` (populated from `INFORMATION_SCHEMA`).
    pub table_labels: FxHashMap<String, Vec<Option<Vec<String>>>>,
}

impl BinlogDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Restricts row decoding to the listed `schema.table` keys (unmapped tables are skipped in O(1)).
    pub fn set_tracked_tables(&mut self, tables: FxHashSet<String>) {
        self.tracked_tables = Some(tables);
    }

    /// Registers column unsigned flags for `schema.table` (e.g. from `INFORMATION_SCHEMA.COLUMNS`).
    pub fn set_table_unsigned(&mut self, schema: &str, table: &str, unsigned: Vec<bool>) {
        self.table_unsigned.insert(format!("{schema}.{table}"), unsigned);
    }

    /// Registers 1-based ENUM value labels per column for `schema.table`.
    pub fn set_table_labels(&mut self, schema: &str, table: &str, enums: Vec<Option<Vec<String>>>) {
        self.table_labels.insert(format!("{schema}.{table}"), enums);
    }

    /// Decodes one complete Binlog v4 event frame (starting at the 19-byte header).
    pub fn decode_event(
        &mut self,
        frame: &[u8],
    ) -> Result<(EventHeader, BinlogEvent), DecodeError> {
        if frame.len() < EVENT_HEADER_LEN {
            return Err(DecodeError(format!(
                "binlog frame shorter than 19-byte header ({} bytes)",
                frame.len()
            )));
        }
        let mut hr = Reader::new(frame);
        let header = EventHeader {
            timestamp: hr.read_u32_le()?,
            event_type: hr.read_u8()?,
            server_id: hr.read_u32_le()?,
            event_length: hr.read_u32_le()?,
            next_position: hr.read_u32_le()?,
            flags: hr.read_u16_le()?,
        };

        if (header.event_length as usize) < EVENT_HEADER_LEN {
            return Err(DecodeError(format!(
                "a binlog event says that it has {} bytes, less than its header",
                header.event_length
            )));
        }
        let Some(raw_event) = frame.get(..header.event_length as usize) else {
            return Err(DecodeError(format!(
                "a binlog event says that it has {} bytes, but only {} arrived",
                header.event_length,
                frame.len()
            )));
        };

        // FORMAT_DESCRIPTION_EVENT carries its own checksum alg byte right before the trailing 4-byte CRC32.
        if header.event_type == EVENT_FORMAT_DESC {
            let ev = self.decode_format_desc(raw_event)?;
            return Ok((header, ev));
        }

        // Artificial ROTATE_EVENT (timestamp == 0, next_position == 0) sent at stream start and
        // after FLUSH LOGS: MariaDB 10.2+ and MySQL 8+ append a 4-byte CRC32 even on artificial
        // rotates (including before FORMAT_DESCRIPTION_EVENT arrives), whereas MySQL 5.6 omits it.
        // Self-verify the trailing CRC32 so both server behaviors strip cleanly without corrupting
        // the binlog filename.
        let is_artificial_rotate =
            header.event_type == EVENT_ROTATE && header.timestamp == 0 && header.next_position == 0;
        let payload = if is_artificial_rotate {
            if raw_event.len() >= EVENT_HEADER_LEN + 8 + 4 {
                let body_end = raw_event.len() - 4;
                let expected = u32::from_le_bytes([
                    raw_event[body_end],
                    raw_event[body_end + 1],
                    raw_event[body_end + 2],
                    raw_event[body_end + 3],
                ]);
                if crc32fast::hash(&raw_event[..body_end]) == expected {
                    &raw_event[EVENT_HEADER_LEN..body_end]
                } else {
                    &raw_event[EVENT_HEADER_LEN..]
                }
            } else {
                &raw_event[EVENT_HEADER_LEN..]
            }
        } else if self.checksum == ChecksumAlg::Crc32 {
            if raw_event.len() < EVENT_HEADER_LEN + 4 {
                return Err(DecodeError("binlog event too short for CRC32 trailer".to_owned()));
            }
            let body_end = raw_event.len() - 4;
            let expected = u32::from_le_bytes([
                raw_event[body_end],
                raw_event[body_end + 1],
                raw_event[body_end + 2],
                raw_event[body_end + 3],
            ]);
            let actual = crc32fast::hash(&raw_event[..body_end]);
            if actual != expected {
                return Err(DecodeError(format!(
                    "binlog CRC32 mismatch on event type {}: expected 0x{expected:08x}, got 0x{actual:08x}",
                    header.event_type
                )));
            }
            &raw_event[EVENT_HEADER_LEN..body_end]
        } else {
            &raw_event[EVENT_HEADER_LEN..]
        };

        let ev = match header.event_type {
            EVENT_ROTATE => decode_rotate(payload)?,
            EVENT_QUERY => decode_query(payload)?,
            EVENT_XID => decode_xid(payload)?,
            EVENT_XA_PREPARE => decode_xa_prepare(payload)?,
            EVENT_GTID => decode_mysql_gtid(payload)?,
            EVENT_MARIADB_GTID => decode_mariadb_gtid(payload, header.server_id)?,
            EVENT_TABLE_MAP => {
                let mut tm = decode_table_map(payload)?;
                let key = format!("{}.{}", tm.schema, tm.table);
                // Always evict any previous mapping for this reused table_id.
                self.table_maps.remove(&tm.table_id);
                let tracked_key = match &self.tracked_tables {
                    None => Some(key.clone()),
                    Some(tracked) if tracked.contains(&key) => Some(key.clone()),
                    Some(tracked) if self.case_insensitive_tables => {
                        tracked.iter().find(|t| t.eq_ignore_ascii_case(&key)).cloned()
                    }
                    Some(_) => None,
                };
                if let Some(lookup_key) = tracked_key {
                    // What the event says is right for its rows. The columns read from the server may
                    // have moved since.
                    let ext_u = self.table_unsigned.get(&lookup_key).or_else(|| {
                        self.case_insensitive_tables
                            .then(|| {
                                self.table_unsigned
                                    .iter()
                                    .find(|(k, _)| k.eq_ignore_ascii_case(&lookup_key))
                                    .map(|(_, v)| v)
                            })
                            .flatten()
                    });
                    if let Some(ext_u) = ext_u {
                        if !tm.has_signedness && ext_u.len() == tm.column_types.len() {
                            tm.unsigned_flags.clone_from(ext_u);
                        }
                    }
                    let known = self.table_labels.get(&lookup_key).or_else(|| {
                        self.case_insensitive_tables
                            .then(|| {
                                self.table_labels
                                    .iter()
                                    .find(|(k, _)| k.eq_ignore_ascii_case(&lookup_key))
                                    .map(|(_, v)| v)
                            })
                            .flatten()
                    });
                    if let Some(known) = known {
                        if tm.labels.iter().all(Option::is_none)
                            && known.len() == tm.column_types.len()
                        {
                            tm.labels.clone_from(known);
                        }
                    }
                    self.table_maps.insert(tm.table_id, tm.clone());
                }
                BinlogEvent::TableMap(tm)
            }
            EVENT_WRITE_ROWS_V1 | EVENT_WRITE_ROWS_V2 => {
                let is_v2 = header.event_type == EVENT_WRITE_ROWS_V2;
                let (table_id, rows) = self.decode_write_or_delete_rows(payload, is_v2)?;
                BinlogEvent::WriteRows { table_id, rows }
            }
            EVENT_DELETE_ROWS_V1 | EVENT_DELETE_ROWS_V2 => {
                let is_v2 = header.event_type == EVENT_DELETE_ROWS_V2;
                let (table_id, rows) = self.decode_write_or_delete_rows(payload, is_v2)?;
                BinlogEvent::DeleteRows { table_id, rows }
            }
            EVENT_UPDATE_ROWS_V1 | EVENT_UPDATE_ROWS_V2 => {
                let is_v2 = header.event_type == EVENT_UPDATE_ROWS_V2;
                let (table_id, rows) = self.decode_update_rows(payload, is_v2)?;
                BinlogEvent::UpdateRows { table_id, rows }
            }
            EVENT_PARTIAL_UPDATE_ROWS_V2 => {
                return Err(DecodeError(
                    "unsupported MySQL PARTIAL_UPDATE_ROWS_EVENT (39): disable binlog_row_value_options=PARTIAL_JSON"
                        .to_owned(),
                ));
            }
            EVENT_TRANSACTION_PAYLOAD => {
                return Err(DecodeError(
                    "unsupported MySQL TRANSACTION_PAYLOAD_EVENT (40): disable binlog_transaction_compression=ON"
                        .to_owned(),
                ));
            }
            EVENT_MARIADB_START_ENCRYPTION => {
                return Err(DecodeError(
                    "unsupported MariaDB START_ENCRYPTION_EVENT (164): encrypted binlog streams are not supported"
                        .to_owned(),
                ));
            }
            EVENT_MARIADB_QUERY_COMPRESSED
            | EVENT_MARIADB_WRITE_ROWS_COMPRESSED_V1
            | EVENT_MARIADB_UPDATE_ROWS_COMPRESSED_V1
            | EVENT_MARIADB_DELETE_ROWS_COMPRESSED_V1
            | EVENT_MARIADB_WRITE_ROWS_COMPRESSED_V2
            | EVENT_MARIADB_UPDATE_ROWS_COMPRESSED_V2
            | EVENT_MARIADB_DELETE_ROWS_COMPRESSED_V2 => {
                return Err(DecodeError(format!(
                    "unsupported MariaDB compressed binlog event ({}): disable log_bin_compress=ON",
                    header.event_type
                )));
            }
            EVENT_HEARTBEAT | EVENT_HEARTBEAT_V2 => BinlogEvent::Heartbeat,
            other => BinlogEvent::Ignored { event_type: other },
        };
        Ok((header, ev))
    }

    fn decode_format_desc(&mut self, raw_event: &[u8]) -> Result<BinlogEvent, DecodeError> {
        let payload = &raw_event[EVENT_HEADER_LEN..];
        let mut r = Reader::new(payload);
        let binlog_version = r.read_u16_le()?;
        let sv_bytes = r.read_bytes(50)?;
        let sv_end = sv_bytes.iter().position(|&b| b == 0).unwrap_or(sv_bytes.len());
        let server_version = String::from_utf8_lossy(&sv_bytes[..sv_end]).into_owned();
        let _create_ts = r.read_u32_le()?;
        let _header_len = r.read_u8()?;

        // In MySQL 5.6.1+ / MariaDB 5.3+, the last 5 bytes are `[checksum_alg: u8, crc32: u32]`
        // when CRC32 is enabled (alg == 1), verified by checking CRC32 over `raw_event[..len-4]`.
        let mut checksum = ChecksumAlg::None;
        if raw_event.len() >= EVENT_HEADER_LEN + 57 + 5 {
            let alg_idx = raw_event.len() - 5;
            if raw_event[alg_idx] == 1 {
                let expected = u32::from_le_bytes([
                    raw_event[raw_event.len() - 4],
                    raw_event[raw_event.len() - 3],
                    raw_event[raw_event.len() - 2],
                    raw_event[raw_event.len() - 1],
                ]);
                let actual = crc32fast::hash(&raw_event[..raw_event.len() - 4]);
                if actual == expected {
                    checksum = ChecksumAlg::Crc32;
                }
            }
        }
        self.checksum = checksum;
        Ok(BinlogEvent::FormatDescription { binlog_version, server_version, checksum })
    }

    fn decode_write_or_delete_rows(
        &self,
        payload: &[u8],
        is_v2: bool,
    ) -> Result<(u64, Vec<Vec<RowValue>>), DecodeError> {
        let mut r = Reader::new(payload);
        let table_id = r.read_u48_le()?;
        let _flags = r.read_u16_le()?;
        if is_v2 {
            let extra_len = r.read_u16_le()? as usize;
            if extra_len < 2 {
                return Err(DecodeError(format!("invalid v2 rows extra_data_len {extra_len}")));
            }
            let _ = r.read_bytes(extra_len - 2)?;
        }
        let col_count = r.read_lenenc_int()?;
        let present = r.read_bytes(bitmap_len(col_count)?)?;
        let Some(tm) = self.table_maps.get(&table_id) else {
            return Ok((table_id, Vec::new()));
        };
        let most = most_rows(tm, col_count, &[present], r.remaining())?;
        let mut rows = Vec::new();
        while r.remaining() > 0 {
            if rows.len() == most {
                return Err(too_many_rows(tm));
            }
            rows.push(decode_single_row(&mut r, tm, present)?);
        }
        Ok((table_id, rows))
    }

    #[expect(clippy::type_complexity, reason = "returns table_id and (before, after) row pairs")]
    fn decode_update_rows(
        &self,
        payload: &[u8],
        is_v2: bool,
    ) -> Result<(u64, Vec<(Vec<RowValue>, Vec<RowValue>)>), DecodeError> {
        let mut r = Reader::new(payload);
        let table_id = r.read_u48_le()?;
        let _flags = r.read_u16_le()?;
        if is_v2 {
            let extra_len = r.read_u16_le()? as usize;
            if extra_len < 2 {
                return Err(DecodeError(format!("invalid v2 rows extra_data_len {extra_len}")));
            }
            let _ = r.read_bytes(extra_len - 2)?;
        }
        let col_count = r.read_lenenc_int()?;
        let present_before = r.read_bytes(bitmap_len(col_count)?)?;
        let present_after = r.read_bytes(bitmap_len(col_count)?)?;
        let Some(tm) = self.table_maps.get(&table_id) else {
            return Ok((table_id, Vec::new()));
        };
        let most = most_rows(tm, col_count, &[present_before, present_after], r.remaining())?;
        let mut pairs = Vec::new();
        while r.remaining() > 0 {
            if pairs.len() == most {
                return Err(too_many_rows(tm));
            }
            let before = decode_single_row(&mut r, tm, present_before)?;
            let after = decode_single_row(&mut r, tm, present_after)?;
            pairs.push((before, after));
        }
        Ok((table_id, pairs))
    }
}

/// More than any table of MySQL or MariaDB has.
pub(crate) const MAX_COLUMNS: u64 = 4096;

fn bitmap_len(col_count: u64) -> Result<usize, DecodeError> {
    if col_count > MAX_COLUMNS {
        return Err(DecodeError(format!("rows with {col_count} columns")));
    }
    Ok((col_count as usize).div_ceil(8))
}

/// How many rows an event can have at most, or pairs of rows with two bitmaps. A column that is not sent has no
/// bytes and still takes memory, so a small event could fill all of it.
fn most_rows(
    tm: &TableMapInfo,
    col_count: u64,
    present: &[&[u8]],
    len: usize,
) -> Result<usize, DecodeError> {
    /// What the values of the columns that are not sent may come to in one event.
    const NOT_SENT: usize = 4_000_000;
    let columns = tm.column_types.len();
    if col_count != columns as u64 {
        return Err(DecodeError(format!(
            "rows of {}.{} have {col_count} columns, and its map has {columns}",
            tm.schema, tm.table
        )));
    }
    let sent: usize = present.iter().map(|bm| count_present(bm, columns)).sum();
    if sent == 0 && len > 0 {
        return Err(DecodeError(format!("rows of {}.{} without columns", tm.schema, tm.table)));
    }
    let not_sent = present.len() * columns - sent;
    Ok(NOT_SENT.checked_div(not_sent).unwrap_or(usize::MAX))
}

fn too_many_rows(tm: &TableMapInfo) -> DecodeError {
    DecodeError(format!(
        "one event has too many rows of {}.{} without all columns; following it needs binlog_row_image=FULL",
        tm.schema, tm.table
    ))
}

fn count_present(present_bm: &[u8], col_count: usize) -> usize {
    (0..col_count).filter(|&i| bitmap_is_set(present_bm, i)).count()
}

fn decode_rotate(payload: &[u8]) -> Result<BinlogEvent, DecodeError> {
    let mut r = Reader::new(payload);
    let next_position = r.read_u64_le()?;
    let name_bytes = r.read_bytes(r.remaining())?;
    let next_file = String::from_utf8_lossy(name_bytes).trim_end_matches('\0').to_owned();
    Ok(BinlogEvent::Rotate { next_position, next_file })
}

fn decode_query(payload: &[u8]) -> Result<BinlogEvent, DecodeError> {
    let mut r = Reader::new(payload);
    let _thread_id = r.read_u32_le()?;
    let _exec_time = r.read_u32_le()?;
    let schema_len = r.read_u8()? as usize;
    let _err_code = r.read_u16_le()?;
    let status_vars_len = r.read_u16_le()? as usize;
    let (escapes, charset) = read_status(r.read_bytes(status_vars_len)?);
    let schema = String::from_utf8_lossy(r.read_bytes(schema_len)?).into_owned();
    let _nul = r.read_u8()?;
    let query = statement_text(r.read_bytes(r.remaining())?, charset, escapes);
    Ok(BinlogEvent::Query { schema, query, escapes })
}

/// Whether a backslash in a text means the next character itself, by the quotes of the text. With
/// `ANSI_QUOTES`, double quotes are around names, where it never does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Escapes {
    pub single: bool,
    pub double: bool,
}

/// Reads the SQL mode and the character set of the client from the status variables of a statement, up to
/// the first one of another kind. Both servers write the others after these.
fn read_status(vars: &[u8]) -> (Escapes, u16) {
    const ANSI_QUOTES: u64 = 1 << 2;
    const NO_BACKSLASH_ESCAPES: u64 = 1 << 20;
    let mut r = Reader::new(vars);
    let (mut mode, mut charset) = (0, 0);
    while let Ok(kind) = r.read_u8() {
        let read = match kind {
            0 | 3 => r.read_bytes(4).map(drop), // flags, AUTO_INCREMENT
            1 => r.read_u64_le().map(|m| mode = m),
            4 => r.read_u16_le().map(|c| charset = c),
            6 => r.read_u8().and_then(|len| r.read_bytes(usize::from(len))).map(drop), // catalog
            _ => break,
        };
        if read.is_err() || kind == 4 {
            break;
        }
    }
    let single = mode & NO_BACKSLASH_ESCAPES == 0;
    (Escapes { single, double: single && mode & ANSI_QUOTES == 0 }, charset)
}

/// The text of a statement. In some character sets, the second byte of a character can be that of a backslash
/// or a backtick. There, each character of two bytes becomes U+FFFD. A first byte without a fitting second one
/// stands alone, as for the server. The characters of four bytes in gb18030 have only digits in ASCII.
///
/// A backslash in a text escapes one byte for the server, also when that is the first one of a character.
/// The second one is then read on its own.
fn statement_text(text: &[u8], charset: u16, escapes: Escapes) -> String {
    // The numbers of the collations. MariaDB adds 1024 for those with NO PAD.
    let is_character: fn(u8, u8) -> bool = match charset & !1024 {
        // big5
        1 | 84 => |a, b| matches!((a, b), (0xA1..=0xF9, 0x40..=0x7E | 0xA1..=0xFE)),
        // sjis, cp932
        13 | 88 | 95 | 96 => {
            |a, b| matches!((a, b), (0x81..=0x9F | 0xE0..=0xFC, 0x40..=0x7E | 0x80..=0xFC))
        }
        // gbk, gb18030
        28 | 87 | 248..=250 => |a, b| matches!((a, b), (0x81..=0xFE, 0x40..=0x7E | 0x80..=0xFE)),
        _ => return String::from_utf8_lossy(text).into_owned(),
    };
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    // The sign that ends the text or name around `rest`, and whether a backslash escapes in it.
    let mut quote: Option<(u8, bool)> = None;
    while let [a, after @ ..] = rest {
        if let Some(len) = comment_len(rest).filter(|_| quote.is_none()) {
            out.extend(&rest[..len]);
            rest = &rest[len..];
            continue;
        }
        rest = after;
        match (after, quote) {
            ([b, after @ ..], _) if is_character(*a, *b) => {
                out.extend("\u{FFFD}".as_bytes());
                rest = after;
                continue;
            }
            ([b, after @ ..], Some((_, true))) if *a == b'\\' => {
                out.push(*a);
                out.extend(if b.is_ascii() {
                    std::slice::from_ref(b)
                } else {
                    "\u{FFFD}".as_bytes()
                });
                rest = after;
                continue;
            }
            (_, Some((end, _))) if *a == end => quote = None,
            (_, None) => {
                let in_it = (*a == b'\'' && escapes.single) || (*a == b'"' && escapes.double);
                quote = closing(*a).map(|end| (end, in_it));
            }
            _ => {}
        }
        out.push(*a);
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_xid(payload: &[u8]) -> Result<BinlogEvent, DecodeError> {
    let mut r = Reader::new(payload);
    let xid = r.read_u64_le()?;
    Ok(BinlogEvent::Xid { xid })
}

fn decode_xa_prepare(payload: &[u8]) -> Result<BinlogEvent, DecodeError> {
    let mut r = Reader::new(payload);
    let one_phase = r.read_u8()? != 0;
    let format = r.read_u32_le()?;
    let gtrid_len = r.read_u32_le()? as usize;
    let bqual_len = r.read_u32_le()? as usize;
    let mut part = |len| {
        Ok(r.read_bytes(len)?.iter().fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        }))
    };
    let xid = format!("X'{}',X'{}',{format}", part(gtrid_len)?, part(bqual_len)?);
    Ok(BinlogEvent::XaPrepare { xid, one_phase })
}

fn decode_mysql_gtid(payload: &[u8]) -> Result<BinlogEvent, DecodeError> {
    let mut r = Reader::new(payload);
    let _flags = r.read_u8()?;
    let sid = r.read_bytes(16)?;
    let gno = r.read_u64_le()?;
    let uuid = format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}:{gno}",
        sid[0], sid[1], sid[2], sid[3],
        sid[4], sid[5],
        sid[6], sid[7],
        sid[8], sid[9],
        sid[10], sid[11], sid[12], sid[13], sid[14], sid[15]
    );
    Ok(BinlogEvent::Gtid { gtid: uuid, starts_tx: false })
}

fn decode_mariadb_gtid(payload: &[u8], server_id: u32) -> Result<BinlogEvent, DecodeError> {
    let mut r = Reader::new(payload);
    let seq_no = r.read_u64_le()?;
    let domain_id = r.read_u32_le()?;
    let flags = r.read_u8()?;
    // FL_STANDALONE = 0x01: standalone statement (not a multi-event transaction group).
    // When FL_STANDALONE is clear, MariaDB starts a transaction group without emitting QUERY("BEGIN").
    Ok(BinlogEvent::Gtid {
        gtid: format!("{domain_id}-{server_id}-{seq_no}"),
        starts_tx: (flags & 0x01) == 0,
    })
}

fn decode_table_map(payload: &[u8]) -> Result<TableMapInfo, DecodeError> {
    let mut r = Reader::new(payload);
    let table_id = r.read_u48_le()?;
    let _flags = r.read_u16_le()?;
    let schema_len = r.read_u8()? as usize;
    let schema = String::from_utf8_lossy(r.read_bytes(schema_len)?).into_owned();
    let _ = r.read_u8()?; // NUL
    let table_len = r.read_u8()? as usize;
    let table = String::from_utf8_lossy(r.read_bytes(table_len)?).into_owned();
    let _ = r.read_u8()?; // NUL

    let col_count = r.read_lenenc_int()?;
    if col_count > MAX_COLUMNS {
        return Err(DecodeError(format!("the table {schema}.{table} has {col_count} columns")));
    }
    let col_count = col_count as usize;
    let column_types = r.read_bytes(col_count)?.to_vec();
    let meta_len = r.read_lenenc_int()? as usize;
    let meta_bytes = r.read_bytes(meta_len)?;
    let mut mr = Reader::new(meta_bytes);
    let mut column_meta = Vec::with_capacity(col_count);
    for &ct in &column_types {
        let m = match ct {
            MYSQL_TYPE_FLOAT
            | MYSQL_TYPE_DOUBLE
            | MYSQL_TYPE_TINY_BLOB
            | MYSQL_TYPE_MEDIUM_BLOB
            | MYSQL_TYPE_LONG_BLOB
            | MYSQL_TYPE_BLOB
            | MYSQL_TYPE_JSON
            | MYSQL_TYPE_GEOMETRY
            | MYSQL_TYPE_TIMESTAMP2
            | MYSQL_TYPE_DATETIME2
            | MYSQL_TYPE_TIME2 => u16::from(mr.read_u8()?),
            MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_BIT => mr.read_u16_le()?,
            MYSQL_TYPE_NEWDECIMAL | MYSQL_TYPE_STRING | MYSQL_TYPE_ENUM | MYSQL_TYPE_SET => {
                mr.read_u16_be()?
            }
            _ => 0,
        };
        column_meta.push(m);
    }
    let null_bm_len = col_count.div_ceil(8);
    let _null_bitmap = r.read_bytes(null_bm_len)?;

    // Optional metadata: SIGNEDNESS (0x01), and with binlog_row_metadata=FULL also COLUMN_NAME (0x04),
    // SET_STR_VALUE (0x05) and ENUM_STR_VALUE (0x06).
    let mut unsigned_flags = vec![false; col_count];
    let mut has_signedness = false;
    let mut labels = vec![None; col_count];
    let mut column_names: Option<Vec<String>> = None;
    let mut is_read = [false; 7];
    while r.remaining() > 0 {
        let field_type = r.read_u8()?;
        if is_read.get_mut(usize::from(field_type)).is_some_and(|was| std::mem::replace(was, true))
        {
            return Err(DecodeError(format!(
                "the map of {schema}.{table} has its field {field_type} twice"
            )));
        }
        let field_len = r.read_lenenc_int()? as usize;
        let field_data = r.read_bytes(field_len)?;
        match field_type {
            0x01 => {
                // SIGNEDNESS bitmap (MSB-first per byte over numeric columns only).
                has_signedness = true;
                let mut bit_idx = 0usize;
                for (ci, &ct) in column_types.iter().enumerate() {
                    if is_numeric_signedness_col(ct) {
                        let byte = field_data.get(bit_idx / 8).copied().unwrap_or(0);
                        let is_unsigned = (byte & (0x80 >> (bit_idx % 8))) != 0;
                        unsigned_flags[ci] = is_unsigned;
                        bit_idx += 1;
                    }
                }
            }
            0x04 => {
                // COLUMN_NAME: sequence of lenenc-prefixed UTF-8 strings.
                let mut nr = Reader::new(field_data);
                let mut names = Vec::with_capacity(col_count);
                while nr.remaining() > 0 {
                    let nlen = nr.read_lenenc_int()? as usize;
                    let nbytes = nr.read_bytes(nlen)?;
                    names.push(String::from_utf8_lossy(nbytes).into_owned());
                }
                if names.len() == col_count {
                    column_names = Some(names);
                }
            }
            0x05 | 0x06 => {
                // For each such column, how many names it has, then the names.
                let kind = if field_type == 0x05 { MYSQL_TYPE_SET } else { MYSQL_TYPE_ENUM };
                let mut nr = Reader::new(field_data);
                let columns = column_types.iter().zip(&column_meta).zip(&mut labels);
                for ((&ct, &meta), labels) in columns {
                    if ct == kind || (ct == MYSQL_TYPE_STRING && (meta >> 8) as u8 == kind) {
                        let mut names = Vec::new();
                        for _ in 0..nr.read_lenenc_int()? {
                            let len = nr.read_lenenc_int()? as usize;
                            // Each value in a row becomes a copy of it. 255 characters is the longest.
                            if len > 255 * 4 {
                                return Err(DecodeError(format!(
                                    "a name of {len} bytes in an ENUM or SET of {schema}.{table}"
                                )));
                            }
                            names.push(String::from_utf8_lossy(nr.read_bytes(len)?).into_owned());
                        }
                        *labels = Some(names);
                    }
                }
            }
            _ => {}
        }
    }

    Ok(TableMapInfo {
        table_id,
        schema,
        table,
        column_types,
        column_meta,
        column_names,
        unsigned_flags,
        has_signedness,
        labels,
    })
}

const fn is_numeric_signedness_col(ct: u8) -> bool {
    matches!(
        ct,
        MYSQL_TYPE_TINY
            | MYSQL_TYPE_SHORT
            | MYSQL_TYPE_INT24
            | MYSQL_TYPE_LONG
            | MYSQL_TYPE_LONGLONG
            | MYSQL_TYPE_FLOAT
            | MYSQL_TYPE_DOUBLE
            | MYSQL_TYPE_NEWDECIMAL
            | MYSQL_TYPE_DECIMAL
            | MYSQL_TYPE_YEAR
    )
}

#[inline]
fn bitmap_is_set(bm: &[u8], idx: usize) -> bool {
    let byte = bm.get(idx / 8).copied().unwrap_or(0);
    (byte & (1u8 << (idx % 8))) != 0
}

fn decode_single_row(
    r: &mut Reader<'_>,
    tm: &TableMapInfo,
    present_bm: &[u8],
) -> Result<Vec<RowValue>, DecodeError> {
    let col_count = tm.column_types.len();
    let null_bm = r.read_bytes(count_present(present_bm, col_count).div_ceil(8))?;
    let mut vals = Vec::with_capacity(col_count);
    let mut p_idx = 0usize;
    for i in 0..col_count {
        if !bitmap_is_set(present_bm, i) {
            vals.push(RowValue::Omitted);
            continue;
        }
        let is_null = bitmap_is_set(null_bm, p_idx);
        p_idx += 1;
        if is_null {
            vals.push(RowValue::Null);
            continue;
        }
        let ct = tm.column_types[i];
        let meta = tm.column_meta[i];
        let unsigned = tm.unsigned_flags.get(i).copied().unwrap_or(false);
        let labels = tm.labels.get(i).and_then(|o| o.as_deref());
        vals.push(decode_field_value(r, ct, meta, unsigned, labels)?);
    }
    Ok(vals)
}

/// The name of an `ENUM` value as a query gives it. 0 stands for a value that was not allowed.
fn enum_value(v: u64, labels: Option<&[String]>) -> RowValue {
    match (v, labels) {
        (0, Some(_)) => RowValue::Text(String::new()),
        (_, Some(l)) if v <= l.len() as u64 => RowValue::Text(l[v as usize - 1].clone()),
        _ => RowValue::Uint(v),
    }
}

/// The names of a `SET` value as a query gives them. Each has a bit, the first the lowest.
fn set_value(bytes: &[u8], labels: Option<&[String]>) -> RowValue {
    let bits = bytes.iter().rev().fold(0u64, |v, b| (v << 8) | u64::from(*b));
    let Some(labels) = labels else {
        return RowValue::Uint(bits);
    };
    let has = |i: usize| i < 64 && bits & (1 << i) != 0;
    let names = labels.iter().enumerate().filter(|(i, _)| has(*i)).map(|(_, l)| l.as_str());
    RowValue::Text(names.collect::<Vec<_>>().join(","))
}

fn decode_field_value(
    r: &mut Reader<'_>,
    col_type: u8,
    meta: u16,
    unsigned: bool,
    labels: Option<&[String]>,
) -> Result<RowValue, DecodeError> {
    match col_type {
        MYSQL_TYPE_NULL => Ok(RowValue::Null),
        MYSQL_TYPE_TINY => {
            let b = r.read_u8()?;
            Ok(if unsigned {
                RowValue::Uint(u64::from(b))
            } else {
                RowValue::Int(i64::from(b as i8))
            })
        }
        MYSQL_TYPE_SHORT => {
            let v = r.read_u16_le()?;
            Ok(if unsigned {
                RowValue::Uint(u64::from(v))
            } else {
                RowValue::Int(i64::from(v as i16))
            })
        }
        MYSQL_TYPE_INT24 => Ok(if unsigned {
            RowValue::Uint(u64::from(r.read_u24_le()?))
        } else {
            RowValue::Int(i64::from(r.read_i24_le()?))
        }),
        MYSQL_TYPE_LONG => {
            let v = r.read_u32_le()?;
            Ok(if unsigned {
                RowValue::Uint(u64::from(v))
            } else {
                RowValue::Int(i64::from(v as i32))
            })
        }
        MYSQL_TYPE_LONGLONG => {
            let v = r.read_u64_le()?;
            Ok(if unsigned { RowValue::Uint(v) } else { RowValue::Int(v as i64) })
        }
        MYSQL_TYPE_FLOAT => {
            let v = f32::from_bits(r.read_u32_le()?);
            // Go through text so 12.1 does not become 12.100000381469727.
            Ok(RowValue::Float(v.to_string().parse().unwrap_or(f64::from(v))))
        }
        MYSQL_TYPE_DOUBLE => {
            let v = f64::from_bits(r.read_u64_le()?);
            Ok(RowValue::Float(v))
        }
        MYSQL_TYPE_YEAR => {
            let b = r.read_u8()?;
            let yr = if b == 0 { 0u64 } else { 1900 + u64::from(b) };
            Ok(RowValue::Uint(yr))
        }
        MYSQL_TYPE_TIMESTAMP => {
            let secs = r.read_u32_le()?;
            Ok(RowValue::Text(utc_datetime(secs)))
        }
        MYSQL_TYPE_TIMESTAMP2 => {
            let b = r.read_bytes(4)?;
            let secs = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
            let fsp_bytes = fsp_byte_len(meta as u8);
            let frac = fraction(r.read_bytes(fsp_bytes)?, meta as u8);
            Ok(RowValue::Text(format!("{}{frac}", utc_datetime(secs))))
        }
        MYSQL_TYPE_DATE => {
            let raw = r.read_u24_le()?;
            let day = raw & 0x1F;
            let month = (raw >> 5) & 0x0F;
            let year = raw >> 9;
            Ok(RowValue::Text(format!("{year:04}-{month:02}-{day:02}")))
        }
        MYSQL_TYPE_TIME => {
            let raw = r.read_i24_le()?;
            let (sign, v) = (if raw < 0 { "-" } else { "" }, raw.unsigned_abs());
            Ok(RowValue::Text(format!(
                "{sign}{:02}:{:02}:{:02}",
                v / 10_000,
                v / 100 % 100,
                v % 100
            )))
        }
        MYSQL_TYPE_TIME2 => {
            // The time and its fraction form one big-endian number, offset so negatives sort first.
            let frac_len = fsp_byte_len(meta as u8);
            let b = r.read_bytes(3 + frac_len)?;
            let bits = 8 * frac_len;
            let raw = b.iter().fold(0i64, |v, x| (v << 8) | i64::from(*x)) - (0x0080_0000 << bits);
            let (sign, v) = (if raw < 0 { "-" } else { "" }, raw.unsigned_abs());
            let frac = fraction(&v.to_be_bytes()[8 - frac_len..], meta as u8);
            let v = v >> bits;
            Ok(RowValue::Text(format!(
                "{sign}{:02}:{:02}:{:02}{frac}",
                (v >> 12) & 0x3FF,
                (v >> 6) & 0x3F,
                v & 0x3F
            )))
        }
        MYSQL_TYPE_DATETIME => {
            let raw = r.read_u64_le()?;
            let date = raw / 1_000_000;
            let year = date / 10_000;
            let month = (date / 100) % 100;
            let day = date % 100;
            let time = raw % 1_000_000;
            Ok(RowValue::Text(format!(
                "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
                time / 10_000,
                time / 100 % 100,
                time % 100
            )))
        }
        MYSQL_TYPE_DATETIME2 => {
            let b = r.read_bytes(5)?;
            let fsp_bytes = fsp_byte_len(meta as u8);
            let frac = fraction(r.read_bytes(fsp_bytes)?, meta as u8);
            let mut val: u64 = 0;
            for &byte in b {
                val = (val << 8) | u64::from(byte);
            }
            // Bit 39 is sign (1 for positive dates); bits 38..22 hold `year * 13 + month`.
            let packed = val & ((1u64 << 39) - 1);
            let ym = packed >> 22;
            let year = ym / 13;
            let month = ym % 13;
            let day = (packed >> 17) & 0x1F;
            let (hour, min, sec) = ((packed >> 12) & 0x1F, (packed >> 6) & 0x3F, packed & 0x3F);
            Ok(RowValue::Text(format!(
                "{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}{frac}"
            )))
        }
        MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING => {
            let len =
                if meta < 256 { usize::from(r.read_u8()?) } else { usize::from(r.read_u16_le()?) };
            let bytes = r.read_bytes(len)?;
            Ok(RowValue::Text(String::from_utf8_lossy(bytes).into_owned()))
        }
        MYSQL_TYPE_STRING => {
            // In TABLE_MAP metadata (big-endian u16): real_type = hi byte, max_len = lo byte
            // (with high length bits folded into real_type when max_len >= 256).
            let hi = (meta >> 8) as u8;
            let lo = (meta & 0xFF) as u8;
            let (real_type, max_len) = if (hi & 0x30) == 0x30 {
                (hi, usize::from(lo))
            } else {
                (hi | 0x30, usize::from(lo) | (((usize::from(hi) & 0x30) ^ 0x30) << 4))
            };
            match real_type {
                MYSQL_TYPE_ENUM => {
                    let v = match max_len {
                        1 => u64::from(r.read_u8()?),
                        2 => u64::from(r.read_u16_le()?),
                        _ => return Err(DecodeError(format!("unsupported ENUM len {max_len}"))),
                    };
                    Ok(enum_value(v, labels))
                }
                MYSQL_TYPE_SET => Ok(set_value(r.read_bytes(max_len)?, labels)),
                _ => {
                    let len = if max_len < 256 {
                        usize::from(r.read_u8()?)
                    } else {
                        usize::from(r.read_u16_le()?)
                    };
                    let bytes = r.read_bytes(len)?;
                    Ok(RowValue::Text(String::from_utf8_lossy(bytes).into_owned()))
                }
            }
        }
        MYSQL_TYPE_ENUM => {
            let v = match meta & 0xFF {
                1 => u64::from(r.read_u8()?),
                2 => u64::from(r.read_u16_le()?),
                n => return Err(DecodeError(format!("unsupported ENUM size {n}"))),
            };
            Ok(enum_value(v, labels))
        }
        MYSQL_TYPE_SET => {
            let n = usize::from(meta & 0xFF);
            Ok(set_value(r.read_bytes(n)?, labels))
        }
        MYSQL_TYPE_BIT => {
            let nbits = usize::from((meta >> 8) * 8 + (meta & 0xFF));
            let nbytes = nbits.div_ceil(8);
            let b = r.read_bytes(nbytes)?;
            let mut v = 0u64;
            for &byte in b {
                v = (v << 8) | u64::from(byte);
            }
            Ok(RowValue::Uint(v))
        }
        MYSQL_TYPE_TINY_BLOB
        | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB
        | MYSQL_TYPE_BLOB
        | MYSQL_TYPE_JSON
        | MYSQL_TYPE_GEOMETRY => {
            let len = match meta {
                1 => usize::from(r.read_u8()?),
                2 => usize::from(r.read_u16_le()?),
                3 => r.read_u24_le()? as usize,
                4 => r.read_u32_le()? as usize,
                _ => return Err(DecodeError(format!("invalid BLOB length prefix size {meta}"))),
            };
            let bytes = r.read_bytes(len)?;
            if col_type == MYSQL_TYPE_BLOB
                || col_type == MYSQL_TYPE_TINY_BLOB
                || col_type == MYSQL_TYPE_MEDIUM_BLOB
                || col_type == MYSQL_TYPE_LONG_BLOB
            {
                Ok(RowValue::Text(String::from_utf8_lossy(bytes).into_owned()))
            } else if col_type == MYSQL_TYPE_JSON {
                binary_json(bytes)
                    .map(|v| RowValue::Text(v.to_string()))
                    .ok_or_else(|| DecodeError("malformed binary JSON value".to_owned()))
            } else {
                Ok(RowValue::Bytes(bytes.to_vec()))
            }
        }
        MYSQL_TYPE_NEWDECIMAL => {
            let precision = usize::from((meta >> 8) & 0xFF);
            let scale = usize::from(meta & 0xFF);
            let int_digits = precision.saturating_sub(scale);
            let bin_len = decimal_part_bytes(int_digits) + decimal_part_bytes(scale);
            let bytes = r.read_bytes(bin_len)?;
            decimal(bytes, precision, scale)
                .map(RowValue::Text)
                .ok_or_else(|| DecodeError("malformed DECIMAL value".to_owned()))
        }
        other => Err(DecodeError(format!("unsupported MySQL binlog column type {other}"))),
    }
}

const fn fsp_byte_len(fsp: u8) -> usize {
    match fsp {
        0 => 0,
        1 | 2 => 1,
        3 | 4 => 2,
        _ => 3,
    }
}

const fn decimal_part_bytes(digits: usize) -> usize {
    const DIG2BYTES: [usize; 10] = [0, 1, 1, 2, 2, 3, 3, 4, 4, 4];
    (digits / 9) * 4 + DIG2BYTES[digits % 9]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut f = vec![1, 0, 0, 0, kind, 1, 0, 0, 0];
        f.extend(((EVENT_HEADER_LEN + body.len()) as u32).to_le_bytes());
        f.extend([1, 0, 0, 0, 0, 0]);
        f.extend(body);
        f
    }

    /// The map of a table `s.t`, whose columns are of one byte each.
    fn map(columns: usize) -> Vec<u8> {
        let mut p = vec![7, 0, 0, 0, 0, 0, 0, 0, 1, b's', 0, 1, b't', 0, 0xFC];
        p.extend((columns as u16).to_le_bytes());
        p.extend(vec![MYSQL_TYPE_TINY; columns]);
        p.push(0);
        p.extend(vec![0xFF; columns.div_ceil(8)]);
        p
    }

    fn rows(columns: usize, present: &[&[u8]], rows: &[u8]) -> Vec<u8> {
        let mut p = vec![7, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0xFC];
        p.extend((columns as u16).to_le_bytes());
        p.extend(present.concat());
        p.extend(rows);
        p
    }

    fn error_of(map: &[u8], kind: u8, body: &[u8]) -> String {
        let mut d = BinlogDecoder::new();
        d.decode_event(&event(EVENT_TABLE_MAP, map)).unwrap();
        d.decode_event(&event(kind, body)).unwrap_err().0
    }

    #[test]
    fn a_statement_says_where_a_backslash_escapes() {
        let flags = [0, 0, 0, 0, 0];
        let mode =
            |m: u32| [&[1][..], &m.to_le_bytes(), &[0; 4], &[6, 3, b's', b't', b'd']].concat();
        for (vars, single, double) in [
            (vec![], true, true),
            (vec![1, 0, 0, 0x10], true, true),
            ([&flags[..], &mode(0x5000_0020)].concat(), true, true),
            ([&flags[..], &mode(0x0010_0000)].concat(), false, false),
            (mode(4), true, false),
        ] {
            let mut p = vec![0; 11];
            p.extend((vars.len() as u16).to_le_bytes());
            p.extend(&vars);
            p.extend(b"\0DROP TABLE a");
            let got = decode_query(&p).unwrap();
            let want = Escapes { single, double };
            assert!(
                matches!(&got, BinlogEvent::Query { escapes, query, .. } if *escapes == want && query == "DROP TABLE a"),
                "{vars:?}: {got:?}"
            );
        }
    }

    #[test]
    fn the_second_byte_of_a_character_is_no_backslash_or_quote() {
        let read = |charset: u16, sign: &[u8]| {
            // As MySQL and MariaDB write them, with an AUTO_INCREMENT between.
            let mut vars = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 6, 3, b's', b't', b'd'];
            vars.extend([3, 2, 0, 1, 0, 4]);
            vars.extend([charset.to_le_bytes(), charset.to_le_bytes(), [255, 0]].concat());
            vars.extend([12, 1, b's', 0]);
            let mut p = vec![0; 11];
            p.extend((vars.len() as u16).to_le_bytes());
            p.extend(vars);
            p.extend(b"\0ALTER TABLE a COMMENT '");
            p.extend(sign);
            p.extend(b"', COMMENT ' TABLE b', RENAME c");
            let BinlogEvent::Query { query, escapes, .. } = decode_query(&p).unwrap() else {
                panic!("no statement")
            };
            let ddl = crate::ddl::read(&query, escapes);
            ddl.replaced.iter().map(|n| n.key("")).collect::<Vec<_>>().join(" ")
        };
        let (big5, sjis) = ([1, 84, 1025, 1108], [13, 88, 95, 96, 1037, 1112, 1119, 1120]);
        let gb = [28, 87, 1052, 1111, 248, 249, 250];
        for (charsets, signs) in [
            // The last ones are a first byte alone. The quote after it ends the text.
            (&big5[..], &[&[0xA5, 0x5C][..], &[0xF9, 0x5C], &[0xA5]][..]),
            (&sjis, &[&[0x95, 0x5C], &[0xFC, 0x5C], &[0xB1], &[0xDF], &[0x95]]),
            (&gb, &[&[0xBF, 0x5C], &[0x81, 0x5C], &[0xFE, 0x5C], &[0xBF]]),
            (&gb[4..], &[&[0x81, 0x30, 0x81, 0x30], &[0x81, 0x30, 0x81, 0x30, 0xBF, 0x5C]]),
            // Here the backslash is one, and escapes itself.
            (&sjis, &[&[0xB1, 0x5C, 0x5C]]),
            (&big5, &[&[0x81, 0x5C, 0x5C]]),
            // A backslash escapes the first byte alone, and the second one is a backslash again.
            (&sjis, &[&[0x5C, 0x95, 0x5C, 0x27], &[0x5C, 0x95, 0x5C, 0x95, 0x95, 0x5C]]),
            (&gb, &[&[0x5C, 0xBF, 0x5C, 0x27], &[0x5C, 0x27, 0xBF, 0x5C]]),
            // Not in a name, and a quote in a comment begins no text.
            (
                &sjis,
                &[
                    b"', ADD `\\\x95\x60 TABLE b` int /* it's */ COMMENT '",
                    b"' -- it's \x95\n COMMENT '\\\x95\x5C'",
                ],
            ),
            (&[33, 45, 255, 8, 0], &[&[0xC3, 0xA9], &[0xE9, 0x5C, 0x5C]]),
        ] {
            for charset in charsets {
                for sign in signs {
                    assert_eq!(read(*charset, sign), ".c", "{charset} {sign:x?}");
                }
            }
        }
    }

    #[test]
    fn wrong_lengths_and_counts_are_errors() {
        let mut short = event(EVENT_FORMAT_DESC, &[0; 60]);
        short[9] = 18;
        let e = BinlogDecoder::new().decode_event(&short).unwrap_err().0;
        assert!(e.contains("less than its header"), "{e}");
        short[9] = 200;
        let e = BinlogDecoder::new().decode_event(&short).unwrap_err().0;
        assert!(e.contains("200 bytes, but only"), "{e}");

        // 2^64 - 1 columns.
        let mut many = map(0)[..14].to_vec();
        many.extend([0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0]);
        let e = decode_table_map(&many).unwrap_err().0;
        assert!(e.contains("18446744073709551615 columns"), "{e}");
        assert!(decode_table_map(&map(4096)).is_ok());
        assert!(decode_table_map(&map(4097)).unwrap_err().0.contains("4097 columns"));
        // As many bytes of metadata.
        let mut long = map(0)[..14].to_vec();
        long.extend([0, 0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        assert!(decode_table_map(&long).unwrap_err().0.contains("unexpected EOF"));

        let e = decode_table_map(&[&map(1)[..], &[1, 0], &[1, 0]].concat()).unwrap_err().0;
        assert!(e.contains("its field 1 twice"), "{e}");

        let mut names = vec![7, 0, 0, 0, 0, 0, 0, 0, 1, b's', 0, 1, b't', 0, 1];
        names.extend([MYSQL_TYPE_STRING, 2, MYSQL_TYPE_ENUM, 1, 0, 0x06, 0xFC]);
        names.extend(1025u16.to_le_bytes());
        names.extend([1, 0xFC]);
        names.extend(1021u16.to_le_bytes());
        names.extend([b'x'; 1021]);
        assert!(decode_table_map(&names).unwrap_err().0.contains("a name of 1021 bytes"));
    }

    #[test]
    fn rows_that_would_take_much_more_memory_than_bytes_are_errors() {
        for (kind, bitmaps) in [(EVENT_WRITE_ROWS_V2, 1), (EVENT_UPDATE_ROWS_V2, 2)] {
            // They would never end.
            let none = vec![&[0u8][..]; bitmaps];
            let e = error_of(&map(1), kind, &rows(1, &none, &[1]));
            assert!(e.contains("without columns"), "{e}");
            let two = vec![&[3u8][..]; bitmaps];
            let e = error_of(&map(1), kind, &rows(2, &two, &[0, 1, 1, 0, 1, 1]));
            assert!(e.contains("have 2 columns, and its map has 1"), "{e}");
            // One column of 4,096 is sent, and NULL.
            let mut one = [0u8; 512];
            one[0] = 1;
            let e =
                error_of(&map(4096), kind, &rows(4096, &vec![&one[..]; bitmaps], &vec![1; 20_000]));
            assert!(e.contains("too many rows"), "{e}");
        }
        // As many rows with all columns are fine, and a few without.
        let mut d = BinlogDecoder::new();
        d.decode_event(&event(EVENT_TABLE_MAP, &map(8))).unwrap();
        for (present, count) in [(0xFF, 1_000_000), (1, 100_000)] {
            let body = rows(8, &[&[present]], &vec![0xFF; count]);
            let (_, ev) = d.decode_event(&event(EVENT_WRITE_ROWS_V2, &body)).unwrap();
            assert!(matches!(ev, BinlogEvent::WriteRows { rows, .. } if rows.len() == count));
        }
    }

    #[test]
    fn a_table_map_says_what_its_rows_mean() {
        // year, int unsigned, int, enum('a','b'), set('x','y','z')
        let mut p = vec![7, 0, 0, 0, 0, 0, 0, 0, 1, b's', 0, 1, b't', 0, 5];
        p.extend([MYSQL_TYPE_YEAR, MYSQL_TYPE_LONG, MYSQL_TYPE_LONG]);
        p.extend([MYSQL_TYPE_STRING, MYSQL_TYPE_STRING]);
        p.extend([4, MYSQL_TYPE_ENUM, 1, MYSQL_TYPE_SET, 1]);
        p.push(0); // no column can be NULL
                   // The year has a bit of its own, and is unsigned.
        p.extend([0x01, 1, 0b1100_0000]);
        p.extend([0x05, 7, 3, 1, b'x', 1, b'y', 1, b'z']);
        p.extend([0x06, 5, 2, 1, b'a', 1, b'b']);
        let tm = decode_table_map(&p).unwrap();
        assert!(tm.has_signedness);
        assert_eq!(tm.unsigned_flags, [true, true, false, false, false]);

        let row = [0, 126, 255, 255, 255, 255, 255, 255, 255, 255, 2, 0b101];
        let row = decode_single_row(&mut Reader::new(&row), &tm, &[0xFF]).unwrap();
        let text = |i: usize| row[i].as_text().unwrap().into_owned();
        assert_eq!([0, 1, 2, 3, 4].map(text), ["2026", "4294967295", "-1", "b", "x,z"]);

        let names = ["a".to_owned(), "b".to_owned()];
        assert_eq!(enum_value(0, Some(&names)), RowValue::Text(String::new()));
        assert_eq!(enum_value(3, Some(&names)), RowValue::Uint(3));
        assert_eq!(enum_value(1, None), RowValue::Uint(1));
        assert_eq!(set_value(&[0], Some(&names)), RowValue::Text(String::new()));
        assert_eq!(set_value(&[0, 1], None), RowValue::Uint(256));
    }
}
