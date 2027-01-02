//! Decodes binlog column values into the text a `SELECT` returns for them, so a row looks the
//! same whether it was copied or streamed.

use serde_json::{json, Map, Value};
use talonsearch_core::changed_number;
use talonsearch_core::codec::text_of;

/// Renders seconds since 1970 as `YYYY-MM-DD HH:MM:SS` in UTC.
pub(crate) fn utc_datetime(secs: u32) -> String {
    if secs == 0 {
        return "0000-00-00 00:00:00".to_owned();
    }
    let (days, s) = (i64::from(secs / 86_400), secs % 86_400);
    // Days to civil date (Howard Hinnant's algorithm), counting years from March.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}", s / 3_600, s / 60 % 60, s % 60)
}

/// Renders the packed fraction of a `DATETIME(fsp)`, `TIMESTAMP(fsp)` value, with its point.
pub(crate) fn fraction(bytes: &[u8], fsp: u8) -> String {
    if fsp == 0 || bytes.is_empty() {
        return String::new();
    }
    let v = bytes.iter().fold(0u32, |v, b| (v << 8) | u32::from(*b));
    let digits = format!("{v:0width$}", width = bytes.len() * 2);
    format!(".{}", digits.get(..usize::from(fsp)).unwrap_or(&digits))
}

/// Renders a packed `DECIMAL(precision, scale)`.
pub(crate) fn decimal(bytes: &[u8], precision: usize, scale: usize) -> Option<String> {
    const LEFT_BYTES: [usize; 10] = [0, 1, 1, 2, 2, 3, 3, 4, 4, 4];
    let mut buf = bytes.to_vec();
    let negative = buf.first()? & 0x80 == 0;
    buf[0] ^= 0x80;
    if negative {
        for b in &mut buf {
            *b = !*b;
        }
    }
    let mut pos = 0usize;
    let mut take = |digits: usize| -> Option<String> {
        let n = LEFT_BYTES[digits];
        let v = buf.get(pos..pos + n)?.iter().fold(0u32, |v, b| (v << 8) | u32::from(*b));
        pos += n;
        Some(format!("{v:0digits$}"))
    };
    let whole = precision.checked_sub(scale)?;
    let mut text = String::new();
    if !whole.is_multiple_of(9) {
        text.push_str(&take(whole % 9)?);
    }
    for _ in 0..whole / 9 {
        text.push_str(&take(9)?);
    }
    let trimmed = text.trim_start_matches('0');
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(if trimmed.is_empty() { "0" } else { trimmed });
    if scale > 0 {
        out.push('.');
        for _ in 0..scale / 9 {
            out.push_str(&take(9)?);
        }
        if !scale.is_multiple_of(9) {
            out.push_str(&take(scale % 9)?);
        }
    }
    Some(out)
}

fn le(b: &[u8], at: usize, n: usize) -> Option<u64> {
    Some(b.get(at..at + n)?.iter().rev().fold(0u64, |v, x| (v << 8) | u64::from(*x)))
}

/// MySQL's variable-length size: seven bits per byte, low bits first.
fn var_len(b: &[u8], mut at: usize) -> Option<(usize, usize)> {
    let mut len = 0usize;
    for shift in (0..35).step_by(7) {
        let x = *b.get(at)?;
        at += 1;
        len |= usize::from(x & 0x7F) << shift;
        if x & 0x80 == 0 {
            return Some((len, at));
        }
    }
    None
}

/// Decodes MySQL's binary JSON. Returns `None` for malformed input.
pub(crate) fn binary_json(b: &[u8]) -> Option<Value> {
    if b.is_empty() {
        return Some(Value::Null);
    }
    // Every value, key and string, and the list of entries of every object and array, takes up bytes of its
    // own, so a valid document never decodes to more than it holds. A malformed one can point many entries at
    // the same bytes.
    let mut budget = b.len();
    json_value(b[0], &b[1..], 0, &mut budget)
}

fn json_value(kind: u8, b: &[u8], depth: usize, budget: &mut usize) -> Option<Value> {
    *budget = budget.checked_sub(1)?;
    if depth > 100 {
        return None;
    }
    Some(match kind {
        0x00..=0x03 => json_container(kind, b, depth, budget)?,
        0x04 => json_literal(*b.first()?)?,
        0x05 => json!(le(b, 0, 2)? as u16 as i16),
        0x06 => json!(le(b, 0, 2)?),
        0x07 => json!(le(b, 0, 4)? as u32 as i32),
        0x08 => json!(le(b, 0, 4)?),
        0x09 => json!(le(b, 0, 8)? as i64),
        0x0A => json!(le(b, 0, 8)?),
        0x0B => json!(f64::from_bits(le(b, 0, 8)?)),
        0x0C => {
            let (len, at) = var_len(b, 0)?;
            *budget = budget.checked_sub(len)?;
            json!(text_of(b.get(at..at + len)?))
        }
        // Opaque: a MySQL column type, then its bytes. Decimals are the common case.
        0x0F => {
            let (len, at) = var_len(b, 1)?;
            *budget = budget.checked_sub(len)?;
            let raw = b.get(at..at + len)?;
            if b[0] == 246 && len > 2 {
                let text = decimal(&raw[2..], usize::from(raw[0]), usize::from(raw[1]))?;
                match changed_number(text.as_bytes()) {
                    Some(number) => json!(number),
                    None => serde_json::from_str(&text).ok()?,
                }
            } else {
                Value::Null
            }
        }
        _ => return None,
    })
}

const fn json_literal(v: u8) -> Option<Value> {
    match v {
        0 => Some(Value::Null),
        1 => Some(Value::Bool(true)),
        2 => Some(Value::Bool(false)),
        _ => None,
    }
}

/// Reads an object or array. Its entries hold offsets from the start of the container.
fn json_container(kind: u8, b: &[u8], depth: usize, budget: &mut usize) -> Option<Value> {
    let is_object = matches!(kind, 0x00 | 0x01);
    let w = if matches!(kind, 0x01 | 0x03) { 4 } else { 2 };
    let count = le(b, 0, w)? as usize;
    let keys_at = 2 * w;
    let vals_at = keys_at + if is_object { count.checked_mul(w + 2)? } else { 0 };
    if vals_at.checked_add(count.checked_mul(1 + w)?)? > b.len() {
        return None;
    }
    // The byte with the type of each value is counted with the value.
    *budget = budget.checked_sub(vals_at + count * w)?;
    let value = |i: usize, budget: &mut usize| -> Option<Value> {
        let at = vals_at + i * (1 + w);
        let t = b[at];
        // Small numbers and literals sit in the entry itself instead of behind an offset.
        let inline = matches!(t, 0x04..=0x06) || (w == 4 && matches!(t, 0x07 | 0x08));
        if inline {
            return json_value(t, &b[at + 1..], depth + 1, budget);
        }
        json_value(t, b.get(le(b, at + 1, w)? as usize..)?, depth + 1, budget)
    };
    if !is_object {
        return (0..count).map(|i| value(i, budget)).collect::<Option<Vec<_>>>().map(Value::Array);
    }
    let mut out = Map::new();
    for i in 0..count {
        let at = keys_at + i * (w + 2);
        let (off, len) = (le(b, at, w)? as usize, le(b, at + w, 2)? as usize);
        let key = text_of(b.get(off..off + len)?).into_owned();
        *budget = budget.checked_sub(len)?;
        out.insert(key, value(i, budget)?);
    }
    Some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimals_match_the_reference_encoding() {
        // From the format's own documentation: 1234567890.1234 as DECIMAL(14,4).
        let pos = [0x81, 0x0D, 0xFB, 0x38, 0xD2, 0x04, 0xD2];
        assert_eq!(decimal(&pos, 14, 4).unwrap(), "1234567890.1234");
        let neg = [0x7E, 0xF2, 0x04, 0xC7, 0x2D, 0xFB, 0x2D];
        assert_eq!(decimal(&neg, 14, 4).unwrap(), "-1234567890.1234");
        assert_eq!(decimal(&[0x80, 0x00, 0x00, 0x00, 0x05], 10, 2).unwrap(), "0.05");
        assert!(decimal(&[0x80], 10, 2).is_none());
    }

    #[test]
    fn timestamps_and_fractions() {
        assert_eq!(utc_datetime(1_772_355_600), "2026-03-01 09:00:00");
        assert_eq!(utc_datetime(951_782_400), "2000-02-29 00:00:00");
        assert_eq!(utc_datetime(0), "0000-00-00 00:00:00");
        assert_eq!(fraction(&[0x04, 0xCE], 3), ".123");
        assert_eq!(fraction(&[], 0), "");
    }

    #[test]
    fn binary_json_objects_arrays_and_scalars() {
        // {"a": 1, "b": "xy"} as a small object.
        let obj = [
            0x00, 2, 0, 24, 0, // type, count, size
            18, 0, 1, 0, 19, 0, 1, 0, // keys: offset, length
            0x05, 1, 0, 0x0C, 20, 0, // values: inline int16, string at 20
            b'a', b'b', 2, b'x', b'y',
        ];
        assert_eq!(binary_json(&obj).unwrap(), json!({"a": 1, "b": "xy"}));
        // [true, null, -2]
        let arr = [0x02, 3, 0, 13, 0, 0x04, 1, 0, 0x04, 0, 0, 0x05, 0xFE, 0xFF];
        assert_eq!(binary_json(&arr).unwrap(), json!([true, null, -2]));
        assert!(binary_json(&obj[..12]).is_none());
        assert!(binary_json(&[0x02, 255, 255, 0, 0]).is_none());
        // 16 levels of arrays whose 8 entries all point at the same child: 8^16 values if followed.
        let mut bomb = vec![0x02u8];
        for _ in 0..16 {
            bomb.extend([8, 0, 28, 0]);
            for _ in 0..8 {
                bomb.extend([0x02, 28, 0]);
            }
        }
        bomb.extend([0, 0, 4, 0]);
        assert!(binary_json(&bomb).is_none());
        // Many entries sharing one large decimal.
        let mut shared = vec![0x02u8, 20, 0, 0, 0];
        for _ in 0..20 {
            shared.extend([0x0F, 64, 0]);
        }
        shared.extend([246, 102, 65, 0]);
        shared.extend([0x80; 100]);
        assert!(binary_json(&shared).is_none());
        // Many entries sharing one small object, {"": 1}.
        let mut objects = vec![0x02u8, 20, 0, 0, 0];
        for _ in 0..20 {
            objects.extend([0x00, 64, 0]);
        }
        objects.extend([1, 0, 11, 0, 11, 0, 0, 0, 0x05, 1, 0]);
        assert!(binary_json(&objects).is_none());
        // The object alone, which has no byte to spare.
        let one = [&[0x00][..], &objects[65..]].concat();
        assert_eq!(binary_json(&one).unwrap().to_string(), r#"{"":1}"#);
    }
}
