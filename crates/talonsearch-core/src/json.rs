//! Reads JSON in which no object names a field twice, and no whole number is too long to be kept.
//!
//! `serde_json::Value` keeps the last of two values without a word. The text before it could be a
//! filter, or anything else that the program which sent it relied on. And it makes a float of a whole
//! number that 64 bits do not hold, which can be another number: the filter of another customer's sync.

use crate::number::{self, is_doubtful};
use serde::de::{DeserializeOwned, DeserializeSeed, Error, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use serde_json::{Map, Number, Value};
use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

/// Reads the whole text. The error names a repeated field, and says where it is, or a number that would
/// become another one.
pub fn read_json(raw: &[u8]) -> serde_json::Result<Value> {
    read::<false>(raw).or_else(|_| {
        // Looking at the numbers, or keeping each name at hand for an error, takes time. So only a text that is
        // wrong, or has numbers of such a size, is read that way.
        changed_number(raw)
            .map_or_else(|| read::<true>(raw), |number| Err(Error::custom(more_digits(number))))
    })
}

fn read<const CAREFUL: bool>(raw: &[u8]) -> serde_json::Result<Value> {
    let mut text = serde_json::Deserializer::from_slice(raw);
    let value = Any::<CAREFUL>.deserialize(&mut text)?;
    text.end().map(|()| value)
}

/// Whether a number in a value, which was read without a look at its text, can have been another one.
pub(crate) fn has_doubtful(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.is_f64() && n.as_f64().is_some_and(is_doubtful),
        Value::Array(list) => list.iter().any(has_doubtful),
        _ => false,
    }
}

/// The next number in a JSON text from `at` on that is another one once it is read: a whole one, or a
/// decimal that can be a moment.
fn next_changed(raw: &[u8], mut at: usize) -> Option<Range<usize>> {
    while at < raw.len() {
        if raw[at] == b'"' {
            at += 1;
            while raw.get(at).is_some_and(|&b| b != b'"') {
                at += if raw[at] == b'\\' { 2 } else { 1 };
            }
        } else if raw[at] == b'-' || raw[at].is_ascii_digit() {
            let is_part = |b: &&u8| matches!(b, b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E');
            let len = raw[at..].iter().take_while(is_part).count();
            let number = std::str::from_utf8(&raw[at..at + len]).ok()?;
            if number::changes(number) {
                return Some(at..at + len);
            }
            at += len;
        }
        at += 1;
    }
    None
}

/// The first number in a JSON text that is another one once it is read.
pub fn changed_number(raw: &[u8]) -> Option<&str> {
    std::str::from_utf8(&raw[next_changed(raw, 0)?]).ok()
}

/// The JSON text with each number that would become another one as a text.
pub fn with_all_digits(json: &str) -> Cow<'_, str> {
    let (mut out, mut done) = (String::new(), 0);
    while let Some(number) = next_changed(json.as_bytes(), done) {
        out.extend([&json[done..number.start], "\"", &json[number.clone()], "\""]);
        done = number.end;
    }
    if done == 0 {
        return Cow::Borrowed(json);
    }
    out.push_str(&json[done..]);
    Cow::Owned(out)
}

/// The same for an object.
pub fn read_json_object(raw: &[u8]) -> serde_json::Result<Map<String, Value>> {
    match read_json(raw)? {
        Value::Object(fields) => Ok(fields),
        // For the error of a value that is no object.
        other => serde_json::from_value(other),
    }
}

/// Reads a JSON text whose fields are known, with what `read_json` refuses in the parts that are `Asked`.
pub fn read_asked<T: DeserializeOwned>(raw: &[u8]) -> Result<T, String> {
    if let Some(number) = changed_number(raw) {
        return Err(more_digits(number));
    }
    serde_json::from_slice(raw).map_err(|e| e.to_string())
}

pub(crate) fn more_digits(number: &str) -> String {
    format!("{number} has more digits than a number keeps exactly; send it as text")
}

/// What a caller asks for in its own names, which only the index can read. Nothing for null.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Asked(pub Option<Value>);

impl<'de> Deserialize<'de> for Asked {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = Any::<true>.deserialize(d)?;
        Ok(Self(Some(value).filter(|value| !value.is_null())))
    }
}

/// Reads a document of a type with `#[serde(remote = "Self")]`. Without this, a list of its values such as
/// `[7, "mug"]` would be one too.
macro_rules! only_from_an_object {
    ($doc:ty) => {
        impl<'de> serde::Deserialize<'de> for $doc {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct Fields;
                impl<'de> serde::de::Visitor<'de> for Fields {
                    type Value = $doc;

                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("a document as an object")
                    }

                    #[inline]
                    fn visit_map<A: serde::de::MapAccess<'de>>(
                        self,
                        fields: A,
                    ) -> Result<$doc, A::Error> {
                        <$doc>::deserialize(serde::de::value::MapAccessDeserializer::new(fields))
                    }
                }
                d.deserialize_map(Fields)
            }
        }
    };
}
pub(crate) use only_from_an_object;

/// A filter in the caller's own names, which only the index can read. A null stays one, as that is an error: it can
/// be what is left of a customer, and must not find the documents of all of them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AskedFilter(pub Option<Value>);

impl<'de> Deserialize<'de> for AskedFilter {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Any::<true>.deserialize(d).map(|value| Self(Some(value)))
    }
}

/// Reads any value. With `CAREFUL`, the error for a repeated field names it. Without, a very large number is
/// an error too.
#[derive(Clone, Copy)]
pub(crate) struct Any<const CAREFUL: bool>;

impl<'de, const CAREFUL: bool> DeserializeSeed<'de> for Any<CAREFUL> {
    type Value = Value;

    #[inline]
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de, const CAREFUL: bool> Visitor<'de> for Any<CAREFUL> {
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
    fn visit_f64<E: Error>(self, v: f64) -> Result<Value, E> {
        if !CAREFUL && is_doubtful(v) {
            return Err(E::custom("a number to look at"));
        }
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
            if CAREFUL && out.contains_key(&name) {
                return Err(A::Error::custom(format!("duplicate field `{name}`")));
            }
            if out.insert(name, fields.next_value_seed(self)?).is_some() {
                return Err(A::Error::custom("duplicate field"));
            }
        }
        Ok(Value::Object(out))
    }
}

/// Calls `each` with the names of an object and the JSON of their values, when it is one that the engine
/// writes: without white space, and with texts, whole numbers, decimals, `true`, `false` and `null` alone.
/// `None` for any other, after it was called for the fields before.
fn plain_fields<'a>(json: &'a str, mut each: impl FnMut(&'a str, &'a str)) -> Option<()> {
    /// Where the text ends that begins at `at`, behind its last quote.
    fn text_end(bytes: &[u8], at: usize) -> Option<usize> {
        let is_end = |&b: &u8| b == b'"' || b == b'\\' || b < b' ';
        let end = at + 1 + bytes.get(at + 1..)?.iter().position(is_end)?;
        (bytes[at] == b'"' && bytes[end] == b'"').then_some(end + 1)
    }
    let bytes = json.as_bytes();
    let mut at = 0;
    loop {
        if *bytes.get(at)? != if at == 0 { b'{' } else { b',' } {
            return None;
        }
        let name = at + 1;
        let colon = text_end(bytes, name)?;
        if *bytes.get(colon)? != b':' {
            return None;
        }
        let value = colon + 1;
        let end = if *bytes.get(value)? == b'"' {
            text_end(bytes, value)?
        } else {
            let end = value + bytes[value..].iter().position(|b| matches!(b, b',' | b'}'))?;
            let word = &bytes[value..end];
            if !matches!(word, b"true" | b"false" | b"null") {
                let digits = word.strip_prefix(b"-").unwrap_or(word);
                let whole = digits.iter().take_while(|b| b.is_ascii_digit()).count();
                let rest = &digits[whole..];
                let has_decimals =
                    rest.len() > 1 && rest[0] == b'.' && rest[1..].iter().all(u8::is_ascii_digit);
                if whole == 0
                    || (whole > 1 && digits[0] == b'0')
                    || !(rest.is_empty() || has_decimals)
                {
                    return None;
                }
            }
            end
        };
        each(&json[name + 1..colon - 1], &json[value..end]);
        at = end;
        if *bytes.get(at)? == b'}' {
            return (at + 1 == bytes.len()).then_some(());
        }
    }
}

/// Levels of lists and objects that a value in a document can have. The document is one more, and `serde_json` reads
/// no more than all of these.
const MOST_LEVELS: usize = 126;

/// Whether a value that was read by itself has more levels than one in a document can have.
pub(crate) fn is_too_deep(json: &[u8]) -> bool {
    if json.len() <= 2 * MOST_LEVELS || !matches!(json[0], b'[' | b'{') {
        return false;
    }
    let (mut levels, mut at) = (0, 0);
    while at < json.len() {
        match json[at] {
            b'[' | b'{' => levels += 1,
            b']' | b'}' => levels -= 1,
            b'"' => {
                at += 1;
                while json.get(at).is_some_and(|&b| b != b'"') {
                    at += if json[at] == b'\\' { 2 } else { 1 };
                }
            }
            _ => {}
        }
        if levels > MOST_LEVELS {
            return true;
        }
        at += 1;
    }
    false
}

/// JSON without line breaks, so that a document fits on one line. Those in a text are escapes, and any other is a
/// space that a program has put between the values.
pub(crate) fn on_one_line(json: &str) -> Cow<'_, str> {
    let is_break = |b: &u8| matches!(b, b'\n' | b'\r');
    if json.as_bytes().iter().any(is_break) {
        json.replace(['\n', '\r'], " ").into()
    } else {
        json.into()
    }
}

/// The names of an object and the JSON of their values, in their order.
pub(crate) fn fields_of(json: &str) -> serde_json::Result<Vec<(Cow<'_, str>, &str)>> {
    struct Fields<'a>(Vec<(Cow<'a, str>, &'a str)>);
    impl<'de: 'a, 'a> Deserialize<'de> for Fields<'a> {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_map(Self(Vec::new()))
        }
    }
    impl<'de: 'a, 'a> Visitor<'de> for Fields<'a> {
        type Value = Self;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self, A::Error> {
            #[derive(Deserialize)]
            struct Name<'a>(#[serde(borrow)] Cow<'a, str>);
            while let Some((Name(name), value)) = map.next_entry::<Name<'de>, &'de RawValue>()? {
                self.0.push((name, value.get()));
            }
            Ok(self)
        }
    }
    let mut fields = Vec::new();
    if json.is_empty()
        || plain_fields(json, |name, value| fields.push((Cow::Borrowed(name), value))).is_some()
    {
        return Ok(fields);
    }
    serde_json::from_str(json).map(|Fields(fields)| fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_object_is_an_error() {
        let whole = r#"{"a":"b","c":1.5,"d":true}"#;
        assert_eq!(fields_of(whole).unwrap().len(), 3);
        for end in 1..whole.len() {
            assert!(fields_of(&whole[..end]).is_err(), "{end}");
        }
    }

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
            // Large ones that are kept as they are, or are no whole numbers.
            "[18446744073709551616,-36893488147419103232,1e20,1.2345678901234567e19]",
            "[1704067199.9999,12345678901234.5678,1704067199999.9,1.7040672e9,-1704067199.123]",
            r#"["18446744073709551617\"18446744073709551617"]"#,
        ] {
            let same = |r: serde_json::Result<Value>| r.map_err(|e| e.to_string());
            let plain = same(serde_json::from_slice(text.as_bytes()));
            assert_eq!(same(read_json(text.as_bytes())), plain, "{text}");
        }
        for wrong in [
            "18446744073709551617",
            "-9223372036854775810",
            &"9".repeat(40),
            "12345678901234567890.5",
            "170141183460469231731687303715884105727",
            "1704067199.999999999",
            "1704067199.1239999999",
            "1704067199999.99999",
            "1.704067199999999999e9",
        ] {
            for text in [wrong.to_owned(), format!(r#"{{"a":"\"","b":[1,{wrong}]}}"#)] {
                let why = read_json(text.as_bytes()).unwrap_err().to_string();
                assert!(why.starts_with(&format!("{wrong} has more digits")), "{why}");
            }
        }
        assert!(read_json_object(b"[1]").unwrap_err().to_string().contains("expected a map"));
    }
}
