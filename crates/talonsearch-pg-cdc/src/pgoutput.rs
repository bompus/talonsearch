//! PostgreSQL `pgoutput` logical-replication v1 binary wire decoder.
//!
//! Reference: PostgreSQL Logical Streaming Replication Protocol (`pgoutput` format).

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError(pub String);

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pgoutput decode error: {}", self.0)
    }
}
impl std::error::Error for DecodeError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    pub flags: u8,
    pub name: String,
    pub type_oid: u32,
    pub type_mod: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TupleValue {
    Null,
    UnchangedToast,
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgOutputMsg {
    Begin {
        final_lsn: u64,
        commit_ts_us: i64,
        xid: u32,
    },
    Commit {
        flags: u8,
        commit_lsn: u64,
        end_lsn: u64,
        commit_ts_us: i64,
    },
    Relation {
        rel_id: u32,
        namespace: String,
        name: String,
        replica_identity: u8,
        columns: Vec<ColumnDef>,
    },
    Insert {
        rel_id: u32,
        tuple: Vec<TupleValue>,
    },
    Update {
        rel_id: u32,
        old_tuple: Option<Vec<TupleValue>>,
        new_tuple: Vec<TupleValue>,
    },
    Delete {
        rel_id: u32,
        key_tuple: Vec<TupleValue>,
    },
    Truncate {
        rel_ids: Vec<u32>,
    },
    Other(u8),
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// How many of `count` items the rest of the message can have when each takes `bytes` or more. Room is
    /// made for no more, whatever the message says.
    fn at_most(&self, count: usize, bytes: usize) -> usize {
        count.min((self.buf.len() - self.pos) / bytes)
    }

    fn read_u8(&mut self) -> Result<u8, DecodeError> {
        if self.pos >= self.buf.len() {
            return Err(DecodeError("unexpected EOF reading u8".into()));
        }
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }

    fn read_u16(&mut self) -> Result<u16, DecodeError> {
        if self.pos + 2 > self.buf.len() {
            return Err(DecodeError("unexpected EOF reading u16".into()));
        }
        let v = u16::from_be_bytes(self.buf[self.pos..self.pos + 2].try_into().unwrap());
        self.pos += 2;
        Ok(v)
    }

    fn read_u32(&mut self) -> Result<u32, DecodeError> {
        if self.pos + 4 > self.buf.len() {
            return Err(DecodeError("unexpected EOF reading u32".into()));
        }
        let v = u32::from_be_bytes(self.buf[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(v)
    }

    fn read_i32(&mut self) -> Result<i32, DecodeError> {
        Ok(self.read_u32()? as i32)
    }

    fn read_u64(&mut self) -> Result<u64, DecodeError> {
        if self.pos + 8 > self.buf.len() {
            return Err(DecodeError("unexpected EOF reading u64".into()));
        }
        let v = u64::from_be_bytes(self.buf[self.pos..self.pos + 8].try_into().unwrap());
        self.pos += 8;
        Ok(v)
    }

    fn read_i64(&mut self) -> Result<i64, DecodeError> {
        Ok(self.read_u64()? as i64)
    }

    fn read_cstr(&mut self) -> Result<String, DecodeError> {
        let start = self.pos;
        while self.pos < self.buf.len() && self.buf[self.pos] != 0 {
            self.pos += 1;
        }
        if self.pos >= self.buf.len() {
            return Err(DecodeError("unterminated cstr".into()));
        }
        let s = String::from_utf8_lossy(&self.buf[start..self.pos]).into_owned();
        self.pos += 1;
        Ok(s)
    }

    fn read_tuple(&mut self) -> Result<Vec<TupleValue>, DecodeError> {
        let ncols = usize::from(self.read_u16()?);
        let mut vals = Vec::with_capacity(self.at_most(ncols, 1));
        for _ in 0..ncols {
            let kind = self.read_u8()?;
            match kind {
                b'n' => vals.push(TupleValue::Null),
                b'u' => vals.push(TupleValue::UnchangedToast),
                b't' => {
                    let len = self.read_u32()? as usize;
                    if self.pos + len > self.buf.len() {
                        return Err(DecodeError("tuple text value truncated".into()));
                    }
                    let s =
                        String::from_utf8_lossy(&self.buf[self.pos..self.pos + len]).into_owned();
                    self.pos += len;
                    vals.push(TupleValue::Text(s));
                }
                other => {
                    return Err(DecodeError(format!("unknown tuple column tag: 0x{other:02x}")));
                }
            }
        }
        Ok(vals)
    }
}

/// Decode one `pgoutput` v1 binary message payload (the body inside PostgreSQL `XLogData`).
pub fn decode_pgoutput(payload: &[u8]) -> Result<PgOutputMsg, DecodeError> {
    let mut c = Cursor::new(payload);
    let tag = c.read_u8()?;
    match tag {
        b'B' => Ok(PgOutputMsg::Begin {
            final_lsn: c.read_u64()?,
            commit_ts_us: c.read_i64()?,
            xid: c.read_u32()?,
        }),
        b'C' => Ok(PgOutputMsg::Commit {
            flags: c.read_u8()?,
            commit_lsn: c.read_u64()?,
            end_lsn: c.read_u64()?,
            commit_ts_us: c.read_i64()?,
        }),
        b'R' => {
            let rel_id = c.read_u32()?;
            let namespace = c.read_cstr()?;
            let name = c.read_cstr()?;
            let replica_identity = c.read_u8()?;
            let ncols = usize::from(c.read_u16()?);
            let mut columns = Vec::with_capacity(c.at_most(ncols, 10));
            for _ in 0..ncols {
                columns.push(ColumnDef {
                    flags: c.read_u8()?,
                    name: c.read_cstr()?,
                    type_oid: c.read_u32()?,
                    type_mod: c.read_i32()?,
                });
            }
            Ok(PgOutputMsg::Relation { rel_id, namespace, name, replica_identity, columns })
        }
        b'I' => {
            let rel_id = c.read_u32()?;
            let sub = c.read_u8()?;
            if sub != b'N' {
                return Err(DecodeError(format!("expected 'N' in Insert, got 0x{sub:02x}")));
            }
            let tuple = c.read_tuple()?;
            Ok(PgOutputMsg::Insert { rel_id, tuple })
        }
        b'U' => {
            let rel_id = c.read_u32()?;
            let sub = c.read_u8()?;
            let (old_tuple, new_tuple) = if sub == b'K' || sub == b'O' {
                let old = c.read_tuple()?;
                let n = c.read_u8()?;
                if n != b'N' {
                    return Err(DecodeError(format!(
                        "expected 'N' after old tuple, got 0x{n:02x}"
                    )));
                }
                (Some(old), c.read_tuple()?)
            } else if sub == b'N' {
                (None, c.read_tuple()?)
            } else {
                return Err(DecodeError(format!("unexpected Update tag: 0x{sub:02x}")));
            };
            Ok(PgOutputMsg::Update { rel_id, old_tuple, new_tuple })
        }
        b'D' => {
            let rel_id = c.read_u32()?;
            let sub = c.read_u8()?;
            if sub != b'K' && sub != b'O' {
                return Err(DecodeError(format!("expected 'K'/'O' in Delete, got 0x{sub:02x}")));
            }
            let key_tuple = c.read_tuple()?;
            Ok(PgOutputMsg::Delete { rel_id, key_tuple })
        }
        b'T' => {
            let nrels = c.read_u32()? as usize;
            let _opts = c.read_u8()?;
            let mut rel_ids = Vec::with_capacity(c.at_most(nrels, 4));
            for _ in 0..nrels {
                rel_ids.push(c.read_u32()?);
            }
            Ok(PgOutputMsg::Truncate { rel_ids })
        }
        other => Ok(PgOutputMsg::Other(other)),
    }
}

/// Format a PostgreSQL 64-bit LSN into standard `HEX_HI/HEX_LO` string form (`0/16B3748`).
pub fn format_lsn(lsn: u64) -> String {
    format!("{:X}/{:X}", lsn >> 32, lsn & 0xffff_ffff)
}

/// Parse a PostgreSQL `HEX_HI/HEX_LO` LSN string into `u64`.
pub fn parse_lsn(s: &str) -> Result<u64, DecodeError> {
    let (hi_s, lo_s) =
        s.trim().split_once('/').ok_or_else(|| DecodeError(format!("invalid LSN: {s}")))?;
    let hi = u64::from_str_radix(hi_s, 16).map_err(|e| DecodeError(e.to_string()))?;
    let lo = u64::from_str_radix(lo_s, 16).map_err(|e| DecodeError(e.to_string()))?;
    Ok((hi << 32) | (lo & 0xffff_ffff))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_is_made_for_no_more_than_the_message_can_have() {
        let mut c = Cursor::new(&[0xff; 42]);
        assert_eq!(usize::from(c.read_u16().unwrap()), 65_535);
        assert_eq!((c.at_most(65_535, 1), c.at_most(65_535, 10), c.at_most(3, 10)), (40, 4, 3));
        c.pos = 42;
        assert_eq!(c.at_most(65_535, 1), 0);
    }
}
