//! Reads the values of own fields from JSON.

use super::{
    DiskOrder, FieldKind, OwnFields, MAX_TEXT_VALUE_BYTES, MAX_VALUES_PER_FIELD, SORTED_BY,
};
use crate::json::{changed_number, fields_of, has_doubtful, is_too_deep, short_number};
use crate::mapping::{kind_of, AnyGiven, Given, MAX_JS_INTEGER};
use crate::number::{self, Read};
use crate::segment::pack_status_key;
use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::fmt;
use std::ops::Deref;

const NO_MOMENT: &str = "a number is a date only as the seconds or milliseconds since 1970 of a day after March 1973; send others as \"1970-01-31\", and null for none";

const DAY: i64 = 86_400_000;

/// The values of one field of a document, each once and in order. Without any, it has none.
#[derive(Debug, PartialEq)]
pub(crate) enum Values<'a> {
    Texts(List<Cow<'a, str>>),
    Numbers(List<f64>),
}

/// Most documents have one value in a field, which needs no memory of its own.
#[derive(Debug, PartialEq)]
pub(crate) enum List<T> {
    One([T; 1]),
    Any(Vec<T>),
}

impl<T> Deref for List<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match self {
            Self::One(one) => one,
            Self::Any(list) => list,
        }
    }
}

/// The values of a field that has one text or number of the usual kind. Gives back what takes a closer look.
fn read_one(kind: FieldKind, given: Given<'_>) -> Result<Values<'_>, Given<'_>> {
    match given {
        Given::Text(text)
            if kind == FieldKind::Text && (1..=MAX_TEXT_VALUE_BYTES).contains(&text.len()) =>
        {
            Ok(Values::Texts(List::One([text])))
        }
        Given::Other(Value::Number(ref number)) if kind == FieldKind::Number => {
            let small = number.as_f64().filter(|number| number.abs() < number::EXACT);
            small.map(|number| Values::Numbers(List::One([number + 0.0]))).ok_or(given)
        }
        _ => Err(given),
    }
}

/// The number that a value stands for, and with a date without a time the last moment of it. `None` for
/// a value that is empty, an error for one that is something else.
type Moment = Result<Option<(f64, f64)>, String>;

/// What JavaScript may have rounded, as in `DocMapper::parse_id`.
fn is_rounded(value: &Value, js: bool) -> bool {
    js && value.as_f64().is_some_and(|n| n.abs() > MAX_JS_INTEGER as f64)
}

fn rounded(value: &Value) -> String {
    format!(
        "is {value}, which is beyond {MAX_JS_INTEGER}, so JavaScript may have rounded it; send it as text to a field that is a `filter`"
    )
}

fn too_long(written: &str) -> String {
    format!(
        "is {written}, which has more digits than a number keeps exactly; make the field a `filter` and send it as text"
    )
}

/// A number, or a text of one, as database drivers send decimals.
fn number(value: &Value) -> Moment {
    let wrong = || format!("must be a number, got {value}");
    // Most are small enough to have a float of their own.
    if let Some(small) = value.as_f64().filter(|number| number.abs() < number::EXACT) {
        return Ok(Some((small + 0.0, small + 0.0)));
    }
    let written = match value {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_owned(),
        _ => return Err(wrong()),
    };
    if written.is_empty() {
        return Ok(None);
    }
    let read = match number::read(&written) {
        Read::Is(read) => read,
        Read::NoNumber => return Err(wrong()),
        // Others next to it would become the same one.
        Read::Changes => return Err(too_long(&written)),
    };
    // -0 is 0.
    let read = read + 0.0;
    Ok(Some((read, read)))
}

/// Days from 1970 to a date, by the rules that calendars have now.
const fn days(year: i64, month: i64, day: i64) -> i64 {
    // Years that begin in March, so that a leap day is the last.
    let year = if month <= 2 { year - 1 } else { year };
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    365 * year + year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400) + of_year
        - 719_468
}

/// The first and the last millisecond of a year, a month, a day or a moment: `2026`, `2026-03`,
/// `2026-03-01`, `2026-03-01T09:30`, `2026-03-01 09:30:00.123+02:00`. UTC when it names no zone.
fn iso(text: &str) -> Option<(i64, i64)> {
    struct Rest<'a>(&'a [u8]);
    impl Rest<'_> {
        fn digits(&mut self, count: usize) -> Option<i64> {
            let (digits, rest) = self.0.split_at_checked(count)?;
            self.0 = rest;
            let all = digits.iter().all(u8::is_ascii_digit);
            all.then(|| digits.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0')))
        }

        fn skip(&mut self, wanted: &[u8]) -> bool {
            let found = self.0.first().is_some_and(|b| wanted.contains(b));
            self.0 = &self.0[usize::from(found)..];
            found
        }
    }

    let mut rest = Rest(text.as_bytes());
    let year = rest.digits(4)?;
    if rest.0.is_empty() {
        return Some((days(year, 1, 1) * DAY, days(year + 1, 1, 1) * DAY - 1));
    }
    let month = rest.skip(b"-").then(|| rest.digits(2))??;
    if !(1..=12).contains(&month) {
        return None;
    }
    let first = days(year, month, 1);
    let next_month = days(year + month / 12, month % 12 + 1, 1);
    if rest.0.is_empty() {
        return Some((first * DAY, next_month * DAY - 1));
    }
    let day = rest.skip(b"-").then(|| rest.digits(2))??;
    if !(1..=next_month - first).contains(&day) {
        return None;
    }
    let start = (first + day - 1) * DAY;
    if rest.0.is_empty() {
        return Some((start, start + DAY - 1));
    }
    let hour = rest.skip(b"Tt ").then(|| rest.digits(2))??;
    let minute = rest.skip(b":").then(|| rest.digits(2))??;
    let (mut second, mut thousandths) = (0, 0);
    if rest.skip(b":") {
        second = rest.digits(2)?;
        if rest.skip(b".,") {
            let count = rest.0.iter().take_while(|b| b.is_ascii_digit()).count();
            let (digits, after) = rest.0.split_at(count);
            rest.0 = after;
            // Finer ones are cut off.
            let digit = |at| digits.get(at).map_or(0, |d: &u8| i64::from(d - b'0'));
            thousandths = digit(0) * 100 + digit(1) * 10 + digit(2);
            if count == 0 {
                return None;
            }
        }
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut at = start + ((hour * 60 + minute) * 60 + second) * 1000 + thousandths;
    if rest.0.is_empty() || rest.0.eq_ignore_ascii_case(b"z") {
        return Some((at, at));
    }
    rest.skip(b" ");
    let is_west = rest.0.starts_with(b"-");
    let hours = rest.skip(b"+-").then(|| rest.digits(2))??;
    rest.skip(b":");
    let minutes = if rest.0.is_empty() { 0 } else { rest.digits(2)? };
    if !rest.0.is_empty() || hours > 23 || minutes > 59 {
        return None;
    }
    let ahead = (hours * 60 + minutes) * 60_000;
    at += if is_west { ahead } else { -ahead };
    is_in_calendar(at as f64 / 1000.0).then_some((at, at))
}

/// Whether the year of a moment has four digits, as in every date that is read.
pub(super) fn is_in_calendar(seconds: f64) -> bool {
    let start = |year| (days(year, 1, 1) * DAY / 1000) as f64;
    start(0) <= seconds && seconds < start(10_000)
}

/// The year, the month and the day of a number of days since 1970, the other way round than `days`.
const fn civil(day: i64) -> (i64, i64, i64) {
    let day = day + 719_468;
    let of_era = day.rem_euclid(146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let first = (153 * month + 2) / 5;
    let year = year + day.div_euclid(146_097) * 400;
    if month < 10 {
        (year, month + 3, of_year - first + 1)
    } else {
        (year + 1, month - 9, of_year - first + 1)
    }
}

/// A date as text, in UTC: `2026-03-01T09:30:00Z`, with thousandths if it has some.
pub(super) fn iso_text(seconds: f64) -> String {
    let ms = (seconds * 1000.0).round() as i64;
    let ((year, month, day), of_day) = (civil(ms.div_euclid(DAY)), ms.rem_euclid(DAY));
    let (hour, minute) = (of_day / 3_600_000, of_day / 60_000 % 60);
    let (second, thousandths) = (of_day / 1000 % 60, of_day % 1000);
    let rest = if thousandths == 0 { String::new() } else { format!(".{thousandths:03}") };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{rest}Z")
}

/// A stretch of the calendar in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Period {
    Hour,
    Day,
    /// From Monday on.
    Week,
    Month,
    Quarter,
    Year,
}

impl Period {
    /// The number of the period that a moment is in. They follow each other.
    pub(super) fn of(self, seconds: f64) -> i64 {
        if self == Self::Hour {
            (seconds / 3600.0).floor() as i64
        } else {
            self.of_day((seconds / 86_400.0).floor() as i64)
        }
    }

    /// The same for a day, by its number since 1970. For all but `Hour`.
    pub(super) fn of_day(self, day: i64) -> i64 {
        let months = || {
            let (year, month, _) = civil(day);
            year * 12 + month - 1
        };
        match self {
            Self::Hour | Self::Day => day,
            // 1970 began on a Thursday.
            Self::Week => (day + 3).div_euclid(7),
            Self::Month => months(),
            Self::Quarter => months().div_euclid(3),
            Self::Year => civil(day).0,
        }
    }

    /// When the period with a number begins.
    pub(crate) fn start(self, number: i64) -> f64 {
        let month = |n: i64| days(n.div_euclid(12), n.rem_euclid(12) + 1, 1) * 24;
        let hours = match self {
            Self::Hour => number,
            Self::Day => number * 24,
            Self::Week => (number * 7 - 3) * 24,
            Self::Month => month(number),
            Self::Quarter => month(number * 3),
            Self::Year => month(number * 12),
        };
        hours as f64 * 3600.0
    }
}

/// A date in seconds since 1970, to the millisecond.
fn date(value: &Value) -> Moment {
    let seconds = |ms: i64| ms as f64 / 1000.0;
    let wrong = |why: &str| Err(format!("must be a date, got {value}; {why}"));
    let text = match value {
        Value::String(s) => s.trim(),
        Value::Number(_) => "",
        _ => return wrong("send it as \"2026-03-01\" or \"2026-03-01T09:30:00Z\""),
    };
    // MySQL writes no date so where a column cannot be null.
    if value.is_string() && (text.is_empty() || text.starts_with("0000-00-00")) {
        return Ok(None);
    }
    let written = if value.is_number() { value.to_string() } else { text.to_owned() };
    match number::epoch_ms(&written).map(|ms| (ms, ms)).or_else(|| iso(text)) {
        Some((first, last)) => Ok(Some((seconds(first), seconds(last)))),
        None if value.is_number() || matches!(number::read(text), Read::Is(_)) => wrong(NO_MOMENT),
        None => wrong("send it as \"2026-03-01\" or \"2026-03-01T09:30:00Z\""),
    }
}

/// A text value. Numbers and yes or no are taken as they are written.
fn text(value: &Value) -> Result<Cow<'_, str>, String> {
    let text = match value {
        Value::String(s) => Cow::Borrowed(s.as_str()),
        Value::Number(n) if !number::is_kept(n) => return Err(too_long(&n.to_string())),
        Value::Number(_) | Value::Bool(_) => Cow::Owned(value.to_string()),
        _ => return Err(format!("must be text, not {}", kind_of(value))),
    };
    if text.len() > MAX_TEXT_VALUE_BYTES {
        return Err(format!(
            "has a value of {} bytes; the most is {MAX_TEXT_VALUE_BYTES}",
            text.len()
        ));
    }
    Ok(text)
}

/// The first and the last number that a value given to a filter stands for. A date without a time is
/// all of that day, month or year. `None` when it is empty.
pub(super) fn span(kind: FieldKind, value: &Value, js: bool) -> Moment {
    if is_rounded(value, js) {
        return Err(rounded(value));
    }
    match kind {
        FieldKind::Date => date(value),
        _ => number(value),
    }
}

/// A text given to a filter.
pub(super) fn text_of(value: Value, js: bool) -> Result<String, String> {
    if is_rounded(&value, js) {
        return Err(rounded(&value));
    }
    if let Cow::Owned(text) = text(&value)? {
        return Ok(text);
    }
    match value {
        Value::String(text) => Ok(text),
        value => Err(format!("must be text, not {}", kind_of(&value))),
    }
}

/// The values that a document has in a field: one, a list of them, or none. Null and empty text are no
/// values. The error does not name the field.
pub(crate) fn read(kind: FieldKind, value: &Value, js: bool) -> Result<Values<'_>, String> {
    let list = if let Value::Array(list) = value { list } else { std::slice::from_ref(value) };
    let given = list.iter().filter(|v| !v.is_null());
    let (values, count) = if kind == FieldKind::Text {
        let mut texts = Vec::with_capacity(list.len());
        for value in given {
            if is_rounded(value, js) {
                return Err(rounded(value));
            }
            let text = text(value)?;
            if !text.is_empty() {
                texts.push(text);
            }
        }
        crate::sort::unstable(&mut texts);
        texts.dedup();
        let count = texts.len();
        (Values::Texts(List::Any(texts)), count)
    } else {
        let mut numbers = Vec::with_capacity(list.len());
        for value in given {
            let Some((first, last)) = span(kind, value, js)? else { continue };
            if kind == FieldKind::Date && is_no_day(first, last) {
                return Err(format!("must be a date, got {value}; it needs a day"));
            }
            numbers.push(first);
        }
        crate::sort::unstable_by(&mut numbers, f64::total_cmp);
        numbers.dedup();
        let count = numbers.len();
        (Values::Numbers(List::Any(numbers)), count)
    };
    if count > MAX_VALUES_PER_FIELD {
        return Err(format!(
            "has {count} different values in one document; the most is {MAX_VALUES_PER_FIELD}"
        ));
    }
    Ok(values)
}

/// Whether a date is a whole month or year.
fn is_no_day(first: f64, last: f64) -> bool {
    last - first > 86_400.0
}

/// For [`crate::DocMapper::plain_values`].
pub(crate) fn plain_values(kind: FieldKind, value: &Value) -> Vec<Value> {
    match read(kind, value, false) {
        Ok(Values::Texts(texts)) => texts.iter().map(|text| Value::from(text.as_ref())).collect(),
        Ok(Values::Numbers(numbers)) => {
            let plain = |&n| match super::to_value(kind, n) {
                // Those with thousandths have more characters.
                Value::String(date) if date.len() == "2026-03-01T09:30:00Z".len() => {
                    date.replace('Z', ".000Z").into()
                }
                value => value,
            };
            numbers.iter().map(plain).collect()
        }
        Err(_) => Vec::new(),
    }
}

/// Whether a value is a text that a field of this kind takes as it is.
pub(crate) fn is_plain_text(kind: FieldKind, text: &str) -> bool {
    kind == FieldKind::Text && text.len() <= MAX_TEXT_VALUE_BYTES
}

/// Checks a value of the field `name` in a document.
pub(crate) fn check(name: &str, kind: FieldKind, value: &Value, js: bool) -> Result<(), String> {
    // Most have one value of the usual kind.
    let is_right = match value {
        Value::String(text) => is_plain_text(kind, text),
        Value::Number(number) if kind == FieldKind::Number => {
            number.as_f64().is_some_and(|number| number.abs() < number::EXACT)
        }
        _ => false,
    };
    if is_right {
        return Ok(());
    }
    read(kind, value, js).map(drop).map_err(|why| format!("`{name}` {why}"))
}

/// `read_extra` for a document to be written, with its title, code and body. `texts_in` is from
/// `texts_in_filters`: such a text has to be in `extra` too, which is where filters look. Only a program that
/// makes a document by itself leaves it out.
pub(crate) fn read_new(
    fields: &OwnFields,
    texts_in: [Option<usize>; 4],
    texts: [&str; 4],
    extra: &Extras<'_>,
    mut each: impl FnMut(usize, Values<'_>),
) -> Result<(), String> {
    let mut seen = 0u128;
    read_extra(fields, extra, |at, values| {
        seen |= 1 << at;
        each(at, values);
    })?;
    let mut places = texts_in.into_iter().zip(texts);
    let missing =
        places.find_map(|(at, text)| at.filter(|at| !text.is_empty() && seen >> at & 1 == 0));
    missing.and_then(|at| fields.iter().nth(at)).map_or(Ok(()), |(name, _)| {
        Err(format!(
            "`{name}` has a value but is missing in `extra`, where filters look for it; put it in both"
        ))
    })
}

/// A value that nobody needs, but which `parse_extra` can read. `IgnoredAny` takes others too, such as `1e400`.
struct Skipped;

impl<'de> Deserialize<'de> for Skipped {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Any;
        impl<'de> Visitor<'de> for Any {
            type Value = Skipped;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any value")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Skipped, E> {
                Ok(Skipped)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Skipped, E> {
                Ok(Skipped)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Skipped, E> {
                Ok(Skipped)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Skipped, E> {
                Ok(Skipped)
            }
            fn visit_str<E>(self, _: &str) -> Result<Skipped, E> {
                Ok(Skipped)
            }
            fn visit_unit<E>(self) -> Result<Skipped, E> {
                Ok(Skipped)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Skipped, A::Error> {
                while list.next_element::<Skipped>()?.is_some() {}
                Ok(Skipped)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Skipped, A::Error> {
                while map.next_entry::<Skipped, Skipped>()?.is_some() {}
                Ok(Skipped)
            }
        }
        d.deserialize_any(Any)
    }
}

/// The fields that `DocInput::extra` has, each with its JSON.
pub(crate) struct Extras<'a> {
    pub(crate) json: &'a str,
    pub(crate) fields: serde_json::Result<Vec<(Cow<'a, str>, &'a str)>>,
}

impl<'a> Extras<'a> {
    pub(crate) fn read(json: &'a str) -> Self {
        let fields = if json.is_empty() { Ok(Vec::new()) } else { fields_of(json) };
        Self { json, fields }
    }
}

/// Calls `each` with the place and the values of every own field that `extra` has. Passes over what cannot be
/// read, and gives the first reason.
pub(crate) fn read_extra(
    fields: &OwnFields,
    extra: &Extras<'_>,
    mut each: impl FnMut(usize, Values<'_>),
) -> Result<(), String> {
    if fields.is_empty() {
        return Ok(());
    }
    let wrong =
        |e: &dyn fmt::Display| format!("the extra fields of a document cannot be read: {e}");
    let (mut done, mut is_doubtful, mut seen) = (Ok(()), false, 0u128);
    for (name, json) in extra.fields.as_ref().map_err(|e| wrong(e))? {
        let Some((at, kind)) = fields.find(name) else {
            if !json.starts_with('"') || json.contains('\\') {
                serde_json::from_str::<Skipped>(json).map_err(|e| wrong(&e))?;
                if is_too_deep(json.as_bytes()) {
                    return Err(wrong(&"recursion limit exceeded"));
                }
            }
            continue;
        };
        // `parse_extra` would show the last value only, and a filter find both.
        if seen >> at & 1 == 1 {
            return Err(wrong(&format!("duplicate field `{name}`")));
        }
        seen |= 1 << at;
        let text = json.strip_prefix('"').and_then(|text| text.strip_suffix('"'));
        let given = if let Some(text) = text.filter(|text| !text.contains('\\')) {
            Given::Text(text.into())
        } else if let Some((number, _)) =
            short_number(json.as_bytes(), 0).filter(|(_, end)| *end == json.len())
        {
            Given::Other(number.into())
        } else {
            let mut value = serde_json::Deserializer::from_str(json);
            AnyGiven::<true>.deserialize(&mut value).map_err(|e| wrong(&e))?
        };
        is_doubtful |= matches!(&given, Given::Other(value) if has_doubtful(value));
        let value = match read_one(kind, given) {
            Ok(values) => {
                each(at, values);
                continue;
            }
            Err(given) => Value::from(given),
        };
        match read(kind, &value, false) {
            Ok(values) => each(at, values),
            Err(why) if done.is_ok() => done = Err(format!("`{name}` {why}")),
            Err(_) => {}
        }
    }
    // Of a document that a program made by itself. All others were read with a look at this.
    if is_doubtful && done.is_ok() {
        if let Some(number) = changed_number(extra.json.as_bytes()) {
            done = Err(format!(
                "{number} has more digits than a number keeps exactly; send it as text"
            ));
        }
    }
    done
}

/// Where a document goes among those of the same customer: by its fields in `disk_places`. Texts that
/// are equal are together, numbers and dates begin with the largest.
pub(crate) type SortKey = [u64; SORTED_BY];

/// The part of a key for the first text and the largest number of a document. Without a value it is the
/// first among texts and the last among numbers.
pub(crate) fn text_key(text: &str) -> u64 {
    pack_status_key(text)
}

/// As `text_key`.
pub(super) fn number_key(number: Option<f64>) -> u64 {
    number.map_or(u64::MAX, |number| {
        let bits = number.to_bits();
        // In the order of the numbers, then the other way round.
        !(if bits >> 63 == 0 { bits | 1 << 63 } else { !bits })
    })
}

/// The part for a document without a value.
pub(crate) fn empty_key(kind: FieldKind) -> u64 {
    if kind == FieldKind::Text {
        text_key("")
    } else {
        number_key(None)
    }
}

/// The key of a document with these extra fields.
pub(crate) fn sort_key_of(fields: &OwnFields, order: DiskOrder, extra: &str) -> SortKey {
    let mut key = empty_sort_key(fields, order);
    // What cannot be read was refused when the document came in.
    let _ = read_extra(fields, &Extras::read(extra), |at, values| {
        add_to_key(&mut key, order, at, &values);
    });
    key
}

/// The part of a key for the value of one field. `None` when it cannot be read.
pub(crate) fn key_of_value(kind: FieldKind, value: &Value) -> Option<u64> {
    read(kind, value, false).ok().map(|values| key_of_values(&values))
}

fn empty_sort_key(fields: &OwnFields, order: DiskOrder) -> SortKey {
    let kind_at = |at: usize| fields.iter().nth(at).map(|(_, kind)| kind);
    order.map(|field| field.and_then(kind_at).map_or(0, empty_key))
}

fn add_to_key(key: &mut SortKey, order: DiskOrder, at: usize, values: &Values<'_>) {
    let Some(part) = order.iter().position(|field| *field == Some(at)) else { return };
    key[part] = key_of_values(values);
}

fn key_of_values(values: &Values<'_>) -> u64 {
    match values {
        Values::Texts(texts) => text_key(texts.first().map_or("", |t| t)),
        Values::Numbers(numbers) => number_key(numbers.last().copied()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn one(kind: FieldKind, value: Value) -> Result<f64, String> {
        match read(kind, &value, false)? {
            Values::Numbers(numbers) if numbers.len() == 1 => Ok(numbers[0]),
            other => Err(format!("{other:?}")),
        }
    }

    #[test]
    fn dates_are_read_as_text_seconds_and_milliseconds() {
        let at = 1_772_357_400.0; // 2026-03-01T09:30:00Z
        for same in [
            json!("2026-03-01T09:30:00Z"),
            json!("2026-03-01 09:30"),
            json!("2026-03-01T09:30:00.000z"),
            json!("2026-03-01 11:30:00+02"),
            json!("2026-03-01T04:00:00-05:30"),
            json!("2026-03-01 04:00:00 -0530"),
            json!(1_772_357_400),
            json!("1772357400"),
            json!(1_772_357_400_000_u64),
        ] {
            assert_eq!(one(FieldKind::Date, same.clone()), Ok(at), "{same}");
        }
        for (text, seconds) in [
            ("1970-01-01", 0.0),
            ("1969-12-31T23:59:59.5Z", -0.5),
            ("2000-02-29", 951_782_400.0),
            ("0000-03-01", -62_162_035_200.0),
            ("9999-12-31", 253_402_214_400.0),
            ("2026-03-01T09:30:00.123456Z", at + 0.123),
        ] {
            assert_eq!(one(FieldKind::Date, json!(text)), Ok(seconds), "{text}");
        }
        for wrong in [
            json!(2026),
            json!(20_260_301),
            json!("20260301"),
            json!(0),
            json!(-1),
            json!(1_772_357_400_000_000_u64),
            json!("2026"),
            json!("2026-03"),
            json!("2026-02-29"),
            json!("2026-13-01"),
            json!("0000-00-00"),
            json!("2026-03-01T"),
            json!("2026-03-01T24:00"),
            json!("2026-03-01T09:30:00."),
            json!("2026-03-01T09:30:00+"),
            json!("2026-03-01T09:30:00+02:00x"),
            json!("03/01/2026"),
            json!("yesterday"),
            json!("é026-03-01"),
            json!(true),
            json!({}),
        ] {
            assert!(one(FieldKind::Date, wrong.clone()).is_err(), "{wrong}");
        }
    }

    /// The same moment is the same value, however it was sent, also just before midnight.
    #[test]
    fn what_is_finer_than_a_millisecond_is_cut_off() {
        let midnight = 1_704_067_200.0;
        for same in [
            json!("2023-12-31T23:59:59.9999Z"),
            json!("2023-12-31T23:59:59.999Z"),
            json!(1_704_067_199.999_9),
            json!("1704067199.9999"),
            json!(1_704_067_199.999),
            json!(1_704_067_199_999.9),
            json!("1704067199.999999999"),
            json!("1704067199999.99999"),
            json!(1_704_067_199_999_u64),
        ] {
            assert_eq!(one(FieldKind::Date, same.clone()), Ok(midnight - 0.001), "{same}");
        }
        assert_eq!(one(FieldKind::Date, json!("1969-12-31T23:59:59.9999Z")), Ok(-0.001));
        // Every millisecond is itself in seconds, whose last digits are not exact.
        for ms in (1_704_067_100_000..1_704_067_200_000_i64).step_by(7) {
            let seconds = ms as f64 / 1000.0;
            assert_eq!(one(FieldKind::Date, json!(seconds)), Ok(seconds));
        }
    }

    /// Against a count of the days one by one.
    #[test]
    fn days_follow_the_calendar() {
        let mut at = days(1, 1, 1);
        for year in 1..=2400i64 {
            let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            let lengths =
                [31, if is_leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
            for (month, length) in (1..).zip(lengths) {
                assert_eq!(days(year, month, 1), at, "{year}-{month}");
                at += length;
                assert_eq!(days(year, month, length), at - 1);
            }
        }
        assert_eq!(days(1970, 1, 1), 0);
        for day in (-719_000..2_900_000).step_by(17) {
            let (year, month, of_month) = civil(day);
            assert_eq!(days(year, month, of_month), day);
        }
    }

    #[test]
    fn periods_begin_where_the_calendar_says() {
        use Period::{Day, Hour, Month, Quarter, Week, Year};
        let at = |text: &str| iso(text).unwrap().0 as f64 / 1000.0;
        for (period, moment, start) in [
            (Hour, "2026-03-01T09:59:59.9", "2026-03-01T09:00:00Z"),
            (Day, "2026-03-01T23:59", "2026-03-01T00:00:00Z"),
            (Week, "2026-03-01T23:59", "2026-02-23T00:00:00Z"),
            (Week, "2026-03-02", "2026-03-02T00:00:00Z"),
            (Month, "2024-02-29T12:00", "2024-02-01T00:00:00Z"),
            (Quarter, "2024-12-31", "2024-10-01T00:00:00Z"),
            (Year, "1969-12-31", "1969-01-01T00:00:00Z"),
            (Week, "1969-12-31", "1969-12-29T00:00:00Z"),
        ] {
            assert_eq!(iso_text(period.start(period.of(at(moment)))), start, "{moment}");
        }
        assert_eq!(iso_text(at("2026-03-01T09:30:00.120Z")), "2026-03-01T09:30:00.120Z");
        for period in [Hour, Day, Week, Month, Quarter, Year] {
            for number in (period.of(at("1899-11-05"))..).take(3_000) {
                let (start, next) = (period.start(number), period.start(number + 1));
                assert_eq!((period.of(start), period.of(next - 0.001)), (number, number));
                assert_eq!(period.of(next), number + 1);
            }
        }
    }

    #[test]
    fn a_date_without_a_time_is_all_of_it_in_a_filter() {
        let span = |text: &str| span(FieldKind::Date, &json!(text), false).unwrap().unwrap();
        assert_eq!(span("1970-01-01"), (0.0, 86_399.999));
        assert_eq!(span("1970-01"), (0.0, 31.0 * 86_400.0 - 0.001));
        assert_eq!(span("1970"), (0.0, 365.0 * 86_400.0 - 0.001));
        assert_eq!(span("1970-12").1, span("1970").1);
        assert_eq!(span("1970-01-01T00:00"), (0.0, 0.0));
    }

    #[test]
    fn numbers_are_exact_or_refused() {
        for (given, number) in [
            (json!(12.5), 12.5),
            (json!("12.50"), 12.5),
            (json!(" -3 "), -3.0),
            (json!(0.1), 0.1),
            (json!("1e3"), 1000.0),
            (json!(9_007_199_254_740_992_u64), 9_007_199_254_740_992.0),
        ] {
            assert_eq!(one(FieldKind::Number, given.clone()), Ok(number), "{given}");
        }
        assert_eq!(one(FieldKind::Number, json!(-0.0)).unwrap().to_bits(), 0);
        for wrong in [
            json!(9_007_199_254_740_993_u64),
            json!("9007199254740993"),
            json!("1234567890123456789012345678901234567890"),
            json!("123456789012345678901234567890e10"),
            json!("12,5"),
            json!("inf"),
            json!("NaN"),
            json!("1e999"),
            json!("€5"),
            json!(true),
            json!([[1]]),
        ] {
            assert!(one(FieldKind::Number, wrong.clone()).is_err(), "{wrong}");
        }
        let from_js = |kind, value: Value| read(kind, &value, true).map(drop);
        assert!(from_js(FieldKind::Number, json!(9_007_199_254_740_991_u64)).is_ok());
        for kind in [FieldKind::Number, FieldKind::Text] {
            let refused = from_js(kind, json!(9_007_199_254_740_992_u64)).unwrap_err();
            assert!(refused.contains("rounded"), "{refused}");
        }
        assert!(from_js(FieldKind::Text, json!("9007199254740993")).is_ok());
    }

    #[test]
    fn lists_have_each_value_once_and_empty_ones_are_none() {
        let list = json!(["b", null, "a", "", "b", 7, true]);
        let texts = ["7", "a", "b", "true"].map(Cow::from).to_vec();
        assert_eq!(read(FieldKind::Text, &list, false), Ok(Values::Texts(List::Any(texts))));
        let list = json!([3, "1", null, "", 3.0]);
        assert_eq!(
            read(FieldKind::Number, &list, false),
            Ok(Values::Numbers(List::Any(vec![1.0, 3.0])))
        );
        for none in [json!(null), json!(""), json!([]), json!([null, ""])] {
            for kind in FieldKind::ALL {
                let count = match read(kind, &none, false).unwrap() {
                    Values::Texts(texts) => texts.len(),
                    Values::Numbers(numbers) => numbers.len(),
                };
                assert_eq!(count, 0, "{none}");
            }
        }
    }

    #[test]
    fn documents_at_the_limits_pass_and_one_more_is_refused() {
        let text = |bytes: usize| read(FieldKind::Text, &json!("x".repeat(bytes)), false).is_ok();
        assert!(text(MAX_TEXT_VALUE_BYTES) && !text(MAX_TEXT_VALUE_BYTES + 1));
        let list =
            |n: usize| read(FieldKind::Number, &json!((0..n).collect::<Vec<_>>()), false).is_ok();
        assert!(list(MAX_VALUES_PER_FIELD) && !list(MAX_VALUES_PER_FIELD + 1));
        assert!(read(FieldKind::Number, &json!(vec![1; 10_000]), false).is_ok());
    }

    #[test]
    fn the_keys_of_numbers_begin_with_the_largest() {
        let numbers = [1e300, 5.5, 5.0, 0.0, -1.0, -2.5, f64::MIN];
        let keys: Vec<u64> = numbers.iter().map(|&n| number_key(Some(n))).collect();
        assert!(keys.is_sorted() && *keys.last().unwrap() < number_key(None));
    }
}
