//! Reads JSON in which no object names a field twice, and no whole number is too long to be kept.
//!
//! `serde_json::Value` keeps the last of two values without a word. The text before it could be a
//! filter, or anything else that the program which sent it relied on. And it makes a float of a whole
//! number that 64 bits do not hold, which can be another number: the filter of another customer's sync.

use crate::answer::plain_bytes;
use crate::fields::MAX_FIELDS;
use crate::mapping::kind_of;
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

/// Whether something in the text can be a number with an exponent or of 16 signs. All others stay as they are: 15
/// digits always come back from a float.
#[expect(clippy::needless_bitwise_bool, reason = "so that the compiler takes many bytes at once")]
fn has_long_number(raw: &[u8]) -> bool {
    let is_part = |b: &u8| matches!(b, b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E');
    let ends = raw.get(1..).unwrap_or_default();
    let has_exponent = raw.iter().zip(ends).fold(false, |found, (digit, sign)| {
        found | ((digit.is_ascii_digit() | (*digit == b'.')) & (sign | 0x20 == b'e'))
    });
    // One of 16 signs has one of these places.
    has_exponent
        || raw.as_chunks::<16>().0.iter().enumerate().any(|(at, part)| {
            let end = 16 * at + 15;
            is_part(&part[15])
                && raw[end..].iter().take_while(|b| is_part(b)).count()
                    + raw[..end].iter().rev().take_while(|b| is_part(b)).count()
                    >= 16
        })
}

/// The first number in a JSON text that is another one once it is read.
pub fn changed_number(raw: &[u8]) -> Option<&str> {
    if !has_long_number(raw) {
        return None;
    }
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

/// Serde's reader of texts. In a web page it is the one of bytes, or the page would download all of it twice.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn reader(text: &str) -> serde_json::Deserializer<serde_json::de::StrRead<'_>> {
    serde_json::Deserializer::from_str(text)
}
#[cfg(target_family = "wasm")]
pub(crate) fn reader(text: &str) -> serde_json::Deserializer<serde_json::de::SliceRead<'_>> {
    serde_json::Deserializer::from_slice(text.as_bytes())
}

/// As `serde_json::from_str`, with [`reader`].
pub fn from_text<'a, T: Deserialize<'a>>(text: &'a str) -> serde_json::Result<T> {
    let mut reader = reader(text);
    let value = T::deserialize(&mut reader)?;
    reader.end().map(|()| value)
}

/// Reads a JSON text whose fields are known, with what `read_json` refuses in the parts that are `Asked`.
pub fn read_asked<T: DeserializeOwned>(raw: &[u8]) -> Result<T, String> {
    if let Some(number) = changed_number(raw) {
        return Err(more_digits(number));
    }
    // One look at the whole text is less work than one at each part.
    std::str::from_utf8(raw)
        .map_or_else(|_| serde_json::from_slice(raw), from_text)
        .map_err(|e| e.to_string())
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

/// Reads a document, or a part of a request, of a type with `#[serde(remote = "Self")]`. Without this, a list of its values such as
/// `[7, "mug"]` would be one too.
macro_rules! only_from_an_object {
    ($doc:ty) => {
        $crate::json::only_from_an_object!($doc, "a document as an object");
    };
    ($doc:ty, $expected:literal) => {
        impl<'de> serde::Deserialize<'de> for $doc {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct Fields;
                impl<'de> serde::de::Visitor<'de> for Fields {
                    type Value = $doc;

                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str($expected)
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

/// A filter in the caller's own names, which only the index can read. Null is wrong too: it can be what is left of a
/// customer, and must not find the documents of all of them.
#[derive(Debug, Default)]
pub struct AskedFilter {
    /// All names, one after the other.
    names: String,
    /// Where the name of each field is, and what is wanted of it, in the order of the names.
    fields: Vec<(Range<usize>, Wish)>,
    /// Why it cannot be read.
    wrong: Option<String>,
}

/// What a filter wants of one field.
#[derive(Debug)]
pub(crate) enum Wish {
    /// A value, or a list of which one is enough.
    One(Value),
    /// All of these, in the order of the keys.
    All(Vec<(Key, Value)>),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Key {
    All,
    Exists,
    Max,
    Min,
    Not,
    Unknown(String),
}

impl AskedFilter {
    /// Calls `each` with every field. The error is a value that is no object.
    pub(crate) fn read(
        self,
        mut each: impl FnMut(&str, Wish) -> Result<(), String>,
    ) -> Result<(), String> {
        if let Some(wrong) = self.wrong {
            return Err(wrong);
        }
        self.fields.into_iter().try_for_each(|(name, given)| each(&self.names[name], given))
    }
}

impl From<Value> for AskedFilter {
    fn from(value: Value) -> Self {
        let wrong = |why| Self { wrong: Some(why), ..Self::default() };
        Self::deserialize(&value).unwrap_or_else(|e| wrong(e.to_string()))
    }
}

impl<'de> Deserialize<'de> for AskedFilter {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Asks<'de> for Fields {
            type Value = AskedFilter;

            fn one(self, value: Value) -> AskedFilter {
                AskedFilter { wrong: Some(no_object(&value)), ..AskedFilter::default() }
            }

            fn object<A: MapAccess<'de>>(self, mut map: A) -> Result<AskedFilter, A::Error> {
                // Room for the names of most filters.
                let mut names = String::with_capacity(64);
                let mut fields = Vec::<(Range<usize>, Wish)>::new();
                while let Some(name) = map.next_key_seed(AddTo(&mut names))? {
                    let place = fields
                        .binary_search_by(|(at, _)| names[at.clone()].cmp(&names[name.clone()]));
                    let Err(at) = place else {
                        return Err(repeated(&names[name]));
                    };
                    // Each one moves those after it, so an endless filter would take very long.
                    if fields.len() == MAX_FIELDS {
                        return Err(A::Error::custom(format!(
                            "`filter` names more than {MAX_FIELDS} fields, and an index has no more"
                        )));
                    }
                    fields.insert(at, (name, map.next_value()?));
                }
                Ok(AskedFilter { names, fields, wrong: None })
            }
        }
        d.deserialize_any(Asking(Fields))
    }
}

impl<'de> Deserialize<'de> for Wish {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Conditions;
        impl<'de> Asks<'de> for Conditions {
            type Value = Wish;

            fn one(self, value: Value) -> Wish {
                Wish::One(value)
            }

            fn object<A: MapAccess<'de>>(self, mut map: A) -> Result<Wish, A::Error> {
                let mut all = Vec::<(Key, Value)>::new();
                while let Some(key) = map.next_key::<Key>()? {
                    let Err(at) = all.binary_search_by(|(other, _)| other.cmp(&key)) else {
                        return Err(repeated(key.name()));
                    };
                    if all.len() == MOST_KEYS {
                        return Err(A::Error::custom(
                            "a field in `filter` takes `all`, `exists`, `max`, `min` and `not`",
                        ));
                    }
                    all.insert(at, (key, map.next_value_seed(Any::<true>)?));
                }
                Ok(Wish::All(all))
            }
        }
        d.deserialize_any(Asking(Conditions))
    }
}

/// More than there are, so that the index can say which one it does not know.
const MOST_KEYS: usize = 16;

fn no_object(value: &Value) -> String {
    format!("`filter` must be an object, not {}; leave it out for all documents", kind_of(value))
}

fn repeated<E: Error>(name: &str) -> E {
    E::custom(format!("duplicate field `{name}`"))
}

impl Key {
    fn name(&self) -> &str {
        match self {
            Self::All => "all",
            Self::Exists => "exists",
            Self::Max => "max",
            Self::Min => "min",
            Self::Not => "not",
            Self::Unknown(name) => name,
        }
    }
}

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Name;
        impl Visitor<'_> for Name {
            type Value = Key;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a name")
            }

            fn visit_str<E>(self, name: &str) -> Result<Key, E> {
                Ok(match name {
                    "all" => Key::All,
                    "exists" => Key::Exists,
                    "max" => Key::Max,
                    "min" => Key::Min,
                    "not" => Key::Not,
                    name => Key::Unknown(name.to_owned()),
                })
            }
        }
        d.deserialize_str(Name)
    }
}

/// Adds a text to another one, and gives its place there.
struct AddTo<'a>(&'a mut String);

impl<'de> DeserializeSeed<'de> for AddTo<'_> {
    type Value = Range<usize>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Range<usize>, D::Error> {
        d.deserialize_str(self)
    }
}

impl Visitor<'_> for AddTo<'_> {
    type Value = Range<usize>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a name")
    }

    fn visit_str<E>(self, text: &str) -> Result<Range<usize>, E> {
        let from = self.0.len();
        self.0.push_str(text);
        Ok(from..self.0.len())
    }
}

/// What is made of an object, and of any other value.
trait Asks<'de> {
    type Value;
    fn one(self, value: Value) -> Self::Value;
    fn object<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error>;
}

struct Asking<T>(T);

impl<'de, T: Asks<'de>> Visitor<'de> for Asking<T> {
    type Value = T::Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Any::<true>.expecting(f)
    }

    fn visit_bool<E: Error>(self, v: bool) -> Result<T::Value, E> {
        Any::<true>.visit_bool(v).map(|v| self.0.one(v))
    }

    fn visit_i64<E: Error>(self, v: i64) -> Result<T::Value, E> {
        Any::<true>.visit_i64(v).map(|v| self.0.one(v))
    }

    fn visit_u64<E: Error>(self, v: u64) -> Result<T::Value, E> {
        Any::<true>.visit_u64(v).map(|v| self.0.one(v))
    }

    fn visit_f64<E: Error>(self, v: f64) -> Result<T::Value, E> {
        Any::<true>.visit_f64(v).map(|v| self.0.one(v))
    }

    fn visit_str<E: Error>(self, v: &str) -> Result<T::Value, E> {
        Any::<true>.visit_str(v).map(|v| self.0.one(v))
    }

    fn visit_unit<E: Error>(self) -> Result<T::Value, E> {
        Ok(self.0.one(Value::Null))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, items: A) -> Result<T::Value, A::Error> {
        Any::<true>.visit_seq(items).map(|v| self.0.one(v))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T::Value, A::Error> {
        self.0.object(map)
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
                return Err(repeated(&name));
            }
            if out.insert(name, fields.next_value_seed(self)?).is_some() {
                return Err(A::Error::custom("duplicate field"));
            }
        }
        Ok(Value::Object(out))
    }
}

/// Where the text ends that begins at `at`, behind its last quote. `None` for one with an escape too.
#[inline]
pub(crate) fn text_end(json: &[u8], at: usize) -> Option<usize> {
    if *json.get(at)? != b'"' {
        return None;
    }
    let end = at + 1 + plain_bytes(&json[at + 1..]);
    (*json.get(end)? == b'"').then_some(end + 1)
}

/// The whole number that begins at `at`, and where it ends. `None` for a long one, or with a sign or decimals.
#[inline]
pub(crate) fn short_number(json: &[u8], at: usize) -> Option<(u64, usize)> {
    let digits = json.get(at..)?.iter().take_while(|b| b.is_ascii_digit()).count();
    let end = at + digits;
    let is_right = matches!(digits, 1..=18) && (digits == 1 || json[at] != b'0');
    if !is_right || matches!(json.get(end), Some(b'.' | b'e' | b'E')) {
        return None;
    }
    Some((json[at..end].iter().fold(0, |n, b| n * 10 + u64::from(b - b'0')), end))
}

/// Where the value in an object ends that begins at `at`. `None` when it is none that the engine writes: a text,
/// a whole number, a decimal, `true`, `false` or `null`.
#[inline]
pub(crate) fn value_end(json: &[u8], at: usize) -> Option<usize> {
    if *json.get(at)? == b'"' {
        return text_end(json, at);
    }
    let end = at + json[at..].iter().position(|b| matches!(b, b',' | b'}'))?;
    let word = &json[at..end];
    let digits = word.strip_prefix(b"-").unwrap_or(word);
    let whole = digits.iter().take_while(|b| b.is_ascii_digit()).count();
    let rest = &digits[whole..];
    let has_decimals =
        || rest.len() > 1 && rest[0] == b'.' && rest[1..].iter().all(u8::is_ascii_digit);
    let is_number =
        whole > 0 && (whole == 1 || digits[0] != b'0') && (rest.is_empty() || has_decimals());
    (is_number || matches!(word, b"true" | b"false" | b"null")).then_some(end)
}

/// Calls `each` with the names of an object and the JSON of their values, when it is one that the engine
/// writes: without white space, and with the values that `value_end` takes. `None` for any other, after it was
/// called for the fields before.
pub(crate) fn plain_fields<'a>(
    json: &'a str,
    mut each: impl FnMut(&'a str, &'a str),
) -> Option<()> {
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
        at = value_end(bytes, colon + 1)?;
        each(&json[name + 1..colon - 1], &json[colon + 1..at]);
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
    from_text(json).map(|Fields(fields)| fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write;

    #[test]
    fn a_long_number_is_found_wherever_it_is() {
        for number in [
            "0",
            "-1",
            "123456789012345",
            "1234567890123456",
            "9007199254740993",
            "18446744073709551616",
            "1e3",
            "1E19",
            "1.e5",
            "123456789.1234",
            "1234567890.123456789",
            "-99999999999999999999",
            "12345678901234567890.5",
            "2.5e-7",
        ] {
            for before in 0..40 {
                for after in ["", ",", " ,\"a\":1", "}                                "] {
                    let text = format!("{}{number}{after}", " ".repeat(before));
                    let found = next_changed(text.as_bytes(), 0).map(|at| &text[at]);
                    assert_eq!(changed_number(text.as_bytes()), found, "{text}");
                }
            }
        }
        assert!(changed_number(b"").is_none() && !has_long_number(b"123456789012345"));
    }

    #[test]
    fn a_filter_is_read_in_the_order_of_its_names() {
        let read = |text: &str| -> Result<String, String> {
            let asked: AskedFilter = read_asked(text.as_bytes())?;
            let mut out = String::new();
            asked
                .read(|name, wish| write!(out, "{name}: {wish:?}; ").map_err(|e| e.to_string()))?;
            Ok(out)
        };
        let whole = read(r#"{"b":[1,"x"],"a":{"min":1,"all":null,"\u006eot":{"c":2}},"":"é\n"}"#);
        let wanted = r#": One(String("é\n")); a: All([(All, Null), (Min, Number(1)), (Not, Object {"c": Number(2)})]); b: One(Array [Number(1), String("x")]); "#;
        assert_eq!(whole.unwrap(), wanted);
        assert_eq!(read("{}").unwrap(), "");
        for (text, wanted) in [
            (r#"{"a":1,"b":2,"\u0061":3}"#, "duplicate field `a` at line 1"),
            (r#"{"a":{"min":1,"max":2,"min":3}}"#, "duplicate field `min` at line 1"),
            (r#"{"a":{"x":1,"y":2,"x":3}}"#, "duplicate field `x` at line 1"),
            (r#"{"a":[{"x":1,"x":3}]}"#, "duplicate field `x` at line 1"),
            // Not the same as no filter, which would let all documents through.
            ("null", "`filter` must be an object, not null"),
            ("[1]", "`filter` must be an object, not"),
            ("7", "`filter` must be an object, not"),
            (r#""a""#, "`filter` must be an object, not"),
            (r#"{"a":9007199254740993.5}"#, "9007199254740993.5 has more digits"),
        ] {
            let why = read(text).unwrap_err();
            assert!(why.starts_with(wanted), "{text}: {why}");
        }
        let why = AskedFilter::from(Value::Null).read(|_, _| Ok(())).unwrap_err();
        assert!(why.contains("must be an object, not null"), "{why}");
    }

    /// Whoever sends them in the worst order gets an answer at once.
    #[test]
    fn a_filter_with_more_names_than_there_can_be_is_refused_before_it_is_read() {
        let names = |n: usize| {
            let all: Vec<String> = (0..n).rev().map(|i| format!("\"{i:06}\":1")).collect();
            format!("{{{}}}", all.join(","))
        };
        let read = |text: &str| read_asked::<AskedFilter>(text.as_bytes());
        assert!(read(&names(MAX_FIELDS)).is_ok());
        let many = names(300_000);
        for (text, wanted) in [
            (many.clone(), "`filter` names more than 1024 fields"),
            (
                format!("{{\"a\":{many}}}"),
                "a field in `filter` takes `all`, `exists`, `max`, `min` and `not`",
            ),
        ] {
            let started = std::time::Instant::now();
            let why = read(&text).unwrap_err();
            assert!(why.starts_with(wanted), "{why}");
            let value = serde_json::from_str::<Value>(&text).unwrap();
            let why = AskedFilter::from(value).read(|_, _| Ok(())).unwrap_err();
            assert!(why.starts_with(wanted), "{why}");
            assert!(started.elapsed().as_secs() < 5);
        }
    }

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
