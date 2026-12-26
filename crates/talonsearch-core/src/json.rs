//! Reads JSON in which no object names a field twice.
//!
//! `serde_json::Value` keeps the last of two values without a word. The text before it could be a
//! filter, or anything else that the program which sent it relied on.

use serde::de::{DeserializeSeed, Error, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Number, Value};
use std::fmt;

/// A JSON value. Reading one fails when an object in it, at any depth, repeats a field.
#[derive(Debug, Default)]
pub struct UniqueFields(pub Value);

/// Reads the whole text. The error names a repeated field, and says where it is.
pub fn read_json(raw: &[u8]) -> serde_json::Result<Value> {
    let mut text = serde_json::Deserializer::from_slice(raw);
    let read = Any::<false>.deserialize(&mut text).and_then(|v| text.end().map(|()| v));
    // Keeping each name at hand for an error takes time, so only a wrong text is read that way.
    read.or_else(|_| serde_json::from_slice(raw).map(|UniqueFields(v)| v))
}

/// The same for an object.
pub fn read_json_object(raw: &[u8]) -> serde_json::Result<Map<String, Value>> {
    match read_json(raw)? {
        Value::Object(fields) => Ok(fields),
        // For the error of a value that is no object.
        other => serde_json::from_value(other),
    }
}

impl<'de> Deserialize<'de> for UniqueFields {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Any::<true>.deserialize(d).map(Self)
    }
}

/// Reads any value. With `NAMED`, the error for a repeated field names it.
#[derive(Clone, Copy)]
struct Any<const NAMED: bool>;

impl<'de, const NAMED: bool> DeserializeSeed<'de> for Any<NAMED> {
    type Value = Value;

    #[inline]
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de, const NAMED: bool> Visitor<'de> for Any<NAMED> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    #[inline]
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    #[inline]
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    #[inline]
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    #[inline]
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(Number::from_f64(v).map_or(Value::Null, Value::Number))
    }

    #[inline]
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    #[inline]
    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    #[inline]
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    #[inline]
    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(item) = items.next_element_seed(self)? {
            out.push(item);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(name) = fields.next_key::<String>()? {
            if NAMED && out.contains_key(&name) {
                return Err(A::Error::custom(format!("duplicate field `{name}`")));
            }
            if out.insert(name, fields.next_value_seed(self)?).is_some() {
                return Err(A::Error::custom("duplicate field"));
            }
        }
        Ok(Value::Object(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_a_repeated_field_at_every_depth_and_reads_all_else_as_serde_json_does() {
        for (text, field, place) in [
            (r#"{"a":1,"a":1}"#, "a", "line 1 column 10"),
            ("{\"a\":{\"b\":1,\n\"b\":2}}", "b", "line 2 column 3"),
            (r#"[{"a":[{"b":{},"c":0,"b":{}}]}]"#, "b", "line 1 column 24"),
            (r#"{"a":1,"\u0061":2}"#, "a", "line 1 column 15"),
        ] {
            let why = read_json(text.as_bytes()).unwrap_err().to_string();
            assert_eq!(why, format!("duplicate field `{field}` at {place}"), "{text}");
        }
        for text in [
            r#"{"a":[1,-1,1.5,1e300,18446744073709551615,null,true,"\u00e9\n"],"b":{"a":{"a":{}}}}"#,
            "[]",
            " 7 ",
            "",
            "{} x",
            r#"{"a":1,}"#,
            "[1e999]",
            &"[".repeat(200),
        ] {
            let same = |r: serde_json::Result<Value>| r.map_err(|e| e.to_string());
            let plain = same(serde_json::from_slice(text.as_bytes()));
            assert_eq!(same(read_json(text.as_bytes())), plain, "{text}");
        }
        assert!(read_json_object(b"[1]").unwrap_err().to_string().contains("expected a map"));
    }
}
