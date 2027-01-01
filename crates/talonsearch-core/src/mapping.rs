//! Translates between a caller's documents and the engine's fixed fields.
//!
//! [`DocMapper`] is built from an [`IndexSchema`] and applied wherever JSON or SQL rows enter or
//! leave the engine, so every transport accepts the same field names, IDs and stored extras.

use crate::analyzer::damerau_levenshtein_bounded;
use crate::answer::write_text;
use crate::doc::{
    deserialize_null_default, missing_tenant, DocInput, FieldWeights, FilterSpec, GroupBy,
    GroupField, HitGroup, SearchHit, SearchResponse, DEFAULT_GROUP_LIMIT, MAX_GROUP_LIMIT,
};
use crate::fields::{FieldList, Group, Role};
use crate::html;
use crate::id_key::IdKey;
use crate::json::{
    fields_of, is_too_deep, on_one_line, read_json, read_json_object, short_number, text_end,
    value_end, Any, Asked, AskedFilter, Wish,
};
use crate::own::{self, After, OwnCount, OwnSort, SortKey};
use crate::schema::IndexSchema;
use crate::segment::{DocInputBorrowed, Extra};
use crate::text_query::FieldNames;
use rayon::prelude::*;
use serde::de::{DeserializeSeed, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

pub const MAX_KEY_BYTES: usize = 512;

/// As many fields as an index usually has at the most.
const FEW_FIELDS: usize = 32;

/// `Number.MAX_SAFE_INTEGER`: JavaScript rounds whole numbers above it.
pub(crate) const MAX_JS_INTEGER: u64 = (1 << 53) - 1;

/// A parsed document with the label used for it in errors.
type LabeledDoc = (String, Map<String, Value>);

/// A document named by a caller: the engine's ID and, on string-ID indexes, the original one.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "u64")]
pub struct DocRef {
    pub id: u64,
    pub key: String,
}

impl From<u64> for DocRef {
    fn from(id: u64) -> Self {
        Self { id, key: String::new() }
    }
}

impl DocRef {
    /// `false` when `doc` only shares this reference's hash.
    pub fn names(&self, doc: &DocInput) -> bool {
        self.key.is_empty() || doc.key == self.key
    }

    /// For a message that can go to a log, which a text ID stays out of: it can be an email address.
    pub fn for_log(id: u64, key: &str) -> String {
        if key.is_empty() {
            format!("the ID {id}")
        } else {
            "a text ID".into()
        }
    }
}

/// Reads and writes documents, filters and searches in the caller's field names.
#[derive(Debug, Clone)]
pub struct DocMapper {
    plain: bool,
    fields: FieldList,
    /// Each name of `fields` as it stands before a value: `,"name":`.
    names: Vec<String>,
    /// The places of the fields in the order of their names, which `DocInput::extra` has.
    by_name: Vec<usize>,
    /// Where each field is in `by_name`.
    ranks: Vec<usize>,
    /// The place of the only field of each group, if it has one.
    alone: [Option<usize>; 4],
    /// The caller's numbers come from JavaScript.
    js_numbers: bool,
    /// Whether reads on this index require a customer filter.
    require_customer_filter: bool,
    /// With text IDs.
    id_key: Option<IdKey>,
    /// Made once, as every search of such a program needs it.
    for_javascript: OnceLock<Arc<Self>>,
}

const P1: u64 = 0x9E37_79B1_85EB_CA87;
const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const P3: u64 = 0x1656_67B1_9E37_79F9;
const P4: u64 = 0x85EB_CA77_C2B2_AE63;
const P5: u64 = 0x27D4_EB2F_1656_67C5;

const fn round(acc: u64, v: u64) -> u64 {
    acc.wrapping_add(v.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1)
}

/// XXH64 of `data` with seed 0. It is the same everywhere, as checksums and names that are stored have it.
pub fn xxh64(data: &[u8]) -> u64 {
    let mut hash = Xxh64::new();
    let (stripes, rest) = data.as_chunks();
    hash.stripes(stripes);
    hash.end(rest)
}

/// [`xxh64`] of bytes that come in parts, so that they need not be in memory together.
pub(crate) struct Xxh64 {
    lanes: [u64; 4],
    /// The bytes of `lanes`.
    hashed: u64,
    /// The first `held` bytes wait for the rest of their stripe.
    stripe: [u8; 32],
    held: usize,
}

impl Xxh64 {
    pub(crate) const fn new() -> Self {
        let lanes = [P1.wrapping_add(P2), P2, 0, 0u64.wrapping_sub(P1)];
        Self { lanes, hashed: 0, stripe: [0; 32], held: 0 }
    }

    pub(crate) fn finish(self) -> u64 {
        self.end(&self.stripe[..self.held])
    }

    fn stripes(&mut self, stripes: &[[u8; 32]]) {
        let mut lanes = self.lanes;
        for stripe in stripes {
            for (acc, lane) in lanes.iter_mut().zip(stripe.as_chunks::<8>().0) {
                *acc = round(*acc, u64::from_le_bytes(*lane));
            }
        }
        self.lanes = lanes;
        self.hashed += stripes.len() as u64 * 32;
    }

    /// The hash with `rest`, which is less than a stripe, after the stripes so far.
    fn end(&self, rest: &[u8]) -> u64 {
        let v = self.lanes;
        let mut h = if self.hashed > 0 {
            let mut h = v[0]
                .rotate_left(1)
                .wrapping_add(v[1].rotate_left(7))
                .wrapping_add(v[2].rotate_left(12))
                .wrapping_add(v[3].rotate_left(18));
            for acc in v {
                h = (h ^ round(0, acc)).wrapping_mul(P1).wrapping_add(P4);
            }
            h
        } else {
            P5
        };
        h = h.wrapping_add(self.hashed + rest.len() as u64);
        let (words, mut tail) = rest.as_chunks::<8>();
        for w in words {
            h = (h ^ round(0, u64::from_le_bytes(*w)))
                .rotate_left(27)
                .wrapping_mul(P1)
                .wrapping_add(P4);
        }
        if let Some((w, more)) = tail.split_first_chunk::<4>() {
            h = (h ^ u64::from(u32::from_le_bytes(*w)).wrapping_mul(P1))
                .rotate_left(23)
                .wrapping_mul(P2)
                .wrapping_add(P3);
            tail = more;
        }
        for &b in tail {
            h = (h ^ u64::from(b).wrapping_mul(P5)).rotate_left(11).wrapping_mul(P1);
        }
        h = (h ^ (h >> 33)).wrapping_mul(P2);
        h = (h ^ (h >> 29)).wrapping_mul(P3);
        h ^ (h >> 32)
    }
}

impl std::io::Write for Xxh64 {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let mut rest = data;
        if self.held > 0 {
            let (now, later) = rest.split_at(rest.len().min(32 - self.held));
            self.stripe[self.held..][..now.len()].copy_from_slice(now);
            self.held += now.len();
            if self.held < 32 {
                return Ok(data.len());
            }
            let stripe = self.stripe;
            self.stripes(&[stripe]);
            rest = later;
        }
        let (stripes, rest) = rest.as_chunks();
        self.stripes(stripes);
        self.stripe[..rest.len()].copy_from_slice(rest);
        self.held = rest.len();
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) const fn kind_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// `clean` turns a text into the one that `html` shows. Each text of a list is a page of its own.
fn text_of(name: &str, v: &Value, clean: bool) -> Result<String, String> {
    match v {
        Value::Null => Ok(String::new()),
        Value::String(s) if clean => Ok(html::to_text(s).into_owned()),
        Value::String(s) => Ok(s.clone()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Array(items) => {
            let parts: Vec<String> =
                items.iter().map(|i| text_of(name, i, clean)).collect::<Result<_, _>>()?;
            Ok(parts
                .iter()
                .filter(|p| !p.is_empty())
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" "))
        }
        Value::Object(_) => Err(format!("`{name}` must be text, not an object")),
    }
}

/// Integers may arrive as numbers, whole floats or digit strings (database drivers send all three).
fn u64_of(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64().or_else(|| {
            let f = n.as_f64()?;
            #[expect(
                clippy::cast_sign_loss,
                clippy::cast_possible_truncation,
                reason = "range checked"
            )]
            let whole =
                (f >= 0.0 && f.fract() == 0.0 && f <= 9_007_199_254_740_991.0).then_some(f as u64);
            whole
        }),
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                .then(|| t.parse().ok())
                .flatten()
        }
        _ => None,
    }
}

fn u32_of(name: &str, v: &Value) -> Result<u32, String> {
    let customer = match v {
        Value::Null => Some(0),
        Value::String(s) => {
            // SQLite accepts these six ASCII spaces around a number.
            let digits = s.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
            if digits.is_empty() {
                Some(0)
            } else if digits.bytes().all(|b| b.is_ascii_digit()) {
                digits.parse().ok()
            } else {
                None
            }
        }
        _ => u64_of(v).and_then(|n| u32::try_from(n).ok()),
    };
    customer.ok_or_else(|| {
        let hint = if v.is_string() {
            "; a `customer` that is a text can be a `filter` instead"
        } else {
            ""
        };
        format!("`{name}` must be a whole number from 0 to 4294967295, got {v}{hint}")
    })
}

/// The one of `known` that `name` is probably a slip for.
pub fn closest<'a>(name: &str, known: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let low = name.to_ascii_lowercase();
    known
        .filter_map(|k| {
            if k.eq_ignore_ascii_case(&low) {
                return Some((0, k));
            }
            damerau_levenshtein_bounded(&low, &k.to_ascii_lowercase(), 2).map(|d| (d, k))
        })
        .filter(|&(d, k)| usize::from(d) * 2 < k.len().max(low.len()))
        .min_by_key(|&(d, _)| d)
        .map(|(_, k)| k)
}

/// The known option that a wrong name stands for: the nearest one, or what it means elsewhere.
pub fn meant_option<'a>(
    bad: &str,
    known: impl Iterator<Item = &'a str> + Clone,
) -> Option<&'a str> {
    let same = match bad {
        "query" => "q",
        "snippets" => "highlight",
        "sort_by" => "sort",
        "need_facets" => "facets",
        "field_weights" => "weights",
        _ => bad,
    };
    known
        .clone()
        .find(|k| *k == same)
        .or_else(|| closest(bad, known.clone()))
        .or_else(|| known.clone().find(|k| bad.len() >= 4 && k.contains(bad)))
}

/// Names the nearest option instead of all of them, for an unknown one that looks like a slip.
pub fn spelling_hint(error: &str) -> Option<String> {
    let (bad, known) = error.strip_prefix("unknown field `")?.split_once('`')?;
    let near = meant_option(bad, known.split('`').skip(1).step_by(2))?;
    Some(format!("unknown field `{bad}`; did you mean `{near}`?"))
}

pub(crate) fn parse_extra(extra: &str) -> Map<String, Value> {
    try_parse_extra(extra).unwrap_or_default()
}

/// `None` when it cannot be read, such as with a number that is too large.
pub(crate) fn try_parse_extra(extra: &str) -> Option<Map<String, Value>> {
    if extra.is_empty() {
        return Some(Map::new());
    }
    crate::json::from_text(extra).ok()
}

/// `text.starts_with(name)`, with less work for a name of 8 to 16 bytes, as most have with their quotes and colon.
#[inline]
fn starts_with(text: &[u8], name: &[u8]) -> bool {
    match (name.first_chunk::<8>(), name.last_chunk::<8>(), text.get(..name.len())) {
        (Some(first), Some(last), Some(start)) if name.len() <= 16 => {
            start.first_chunk() == Some(first) && start.last_chunk() == Some(last)
        }
        (_, _, start) => start == Some(name),
    }
}

/// Maximum nesting depth of `any` / `all` filter combinators.
pub(crate) const MAX_FILTER_DEPTH: usize = 4;
/// Maximum total branch count across all `any` / `all` groups in one filter.
pub(crate) const MAX_FILTER_BRANCHES: usize = 64;

impl DocMapper {
    /// For documents of no index yet. With text IDs it makes up a key, so the numbers it gives them are not
    /// those of an index, which has its own mapper.
    pub fn new(schema: &IndexSchema) -> Self {
        Self::with_key(schema, schema.fields.has_text_ids().then(IdKey::random))
    }

    /// `id_key` is there if and only if the IDs are texts.
    pub(crate) fn with_key(schema: &IndexSchema, id_key: Option<IdKey>) -> Self {
        let id_key = id_key.filter(|_| schema.fields.has_text_ids());
        let alone = Group::ALL.map(|group| {
            let mut found =
                schema.fields.iter().zip(0..).filter(|((_, r), _)| r.group == Some(group));
            let (first, more) = (found.next(), found.next());
            first.filter(|_| more.is_none()).map(|(_, at)| at)
        });
        let (plain, fields) = (schema.is_plain(), schema.fields.clone());
        let names: Vec<_> =
            fields.iter().map(|(name, _)| format!(",{}:", Value::from(name))).collect();
        let mut by_name: Vec<_> = (0..names.len()).collect();
        crate::sort::unstable_by(&mut by_name, |&a, &b| {
            fields.at(a).map(|(name, _)| name).cmp(&fields.at(b).map(|(name, _)| name))
        });
        let mut ranks = vec![0; names.len()];
        by_name.iter().zip(0..).for_each(|(&at, rank)| ranks[at] = rank);
        let (js_numbers, for_javascript) = (false, OnceLock::new());
        let require_customer_filter = schema.require_customer_filter;
        Self {
            plain,
            fields,
            names,
            by_name,
            ranks,
            alone,
            js_numbers,
            require_customer_filter,
            id_key,
            for_javascript,
        }
    }

    pub(crate) const fn fields(&self) -> &FieldList {
        &self.fields
    }

    /// The same mapper for input from JavaScript. It refuses a number as an ID when JavaScript may
    /// have rounded it, since two documents could then have the same one. Text is always exact.
    pub fn for_javascript(&self) -> &Arc<Self> {
        let make = || Arc::new(Self { js_numbers: true, ..self.clone() });
        self.for_javascript.get_or_init(make)
    }

    /// `true` for an index without settings, whose documents have an ID, a title and a body.
    pub const fn is_plain(&self) -> bool {
        self.plain
    }

    #[inline]
    fn field_position(&self, name: &str) -> Option<usize> {
        if self.by_name.len() <= FEW_FIELDS {
            return self.fields.place_of(name, 0);
        }
        let rank =
            self.by_name.binary_search_by(|&at| self.fields.at(at).unwrap().0.cmp(name)).ok()?;
        Some(self.by_name[rank])
    }

    /// Whether documents may have a field `name`.
    pub fn has_field(&self, name: &str) -> bool {
        self.field_position(name).is_some()
    }

    /// What the values of a `filter`, `number` or `date` are.
    pub fn kind_of(&self, name: &str) -> Option<own::FieldKind> {
        self.fields.at(self.field_position(name)?)?.1.kind
    }

    /// The different values that a document has in a field to filter by, as `plain_values` gives them.
    pub fn filter_values(&self, doc: &DocInput, name: &str) -> Vec<Value> {
        self.plain_values(name, parse_extra(&doc.extra).get(name).unwrap_or(&Value::Null))
    }

    /// What a value for a field to filter by stands for: its different values in order, and every date as
    /// `2026-03-01T09:30:00.000Z`, so that their texts are in the order of time. Nothing for a wrong one.
    pub fn plain_values(&self, name: &str, value: &Value) -> Vec<Value> {
        self.fields.own.find(name).map_or_else(Vec::new, |(_, kind)| own::plain_values(kind, value))
    }

    pub const fn has_string_ids(&self) -> bool {
        self.id_key.is_some()
    }

    pub(crate) const fn id_key(&self) -> Option<IdKey> {
        self.id_key
    }

    /// Field name callers use for the document ID.
    pub fn id_name(&self) -> &str {
        self.fields.id()
    }

    /// The names of all fields, in the order of the settings.
    pub fn known_fields(&self) -> Vec<&str> {
        self.fields.names().collect()
    }

    /// The names that `@name` in the text of a search can have: those of the groups, and of a field that
    /// is alone in its group.
    pub(crate) fn text_fields(&self) -> Vec<&str> {
        let alone = Group::ALL.into_iter().filter_map(|group| self.alone(group));
        let mut names: Vec<&str> = Group::ALL.into_iter().map(Group::word).collect();
        for name in alone {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }

    /// The only field of a group. The index does not know which of several has a word.
    fn alone(&self, group: Group) -> Option<&str> {
        self.fields.at(self.alone[group as usize]?).map(|(name, _)| name)
    }

    /// Fields to read from a table: `(name, required)`. Those of an index without settings are read when
    /// the table has them.
    pub fn source_columns(&self) -> Vec<(String, bool)> {
        let is_required = |name: &str| !self.plain || name == "id";
        self.fields.names().map(|name| (name.to_owned(), is_required(name))).collect()
    }

    /// A misspelled field would be kept and never found, so it is refused.
    fn unknown_field(&self, bad: &str) -> String {
        match closest(bad, self.fields.names()) {
            Some(near) => format!("unknown field `{bad}`; did you mean `{near}`?"),
            None => format!(
                "unknown field `{bad}`; `fields` of the index has {}. Add it there: \"keep\" returns it, \"text\" searches it, \"filter\", \"number\" and \"date\" filter by it",
                self.known_fields().join(", ")
            ),
        }
    }

    /// Resolves an ID value to the engine's `u64` and, for string IDs, the caller's key.
    pub fn parse_id(&self, v: &Value) -> Result<(u64, String), String> {
        let name = self.id_name();
        #[expect(clippy::cast_precision_loss, reason = "2^53 - 1 is exact as f64")]
        if self.js_numbers && v.as_f64().is_some_and(|n| n.abs() > MAX_JS_INTEGER as f64) {
            return Err(format!(
                "`{name}` {v} is beyond {MAX_JS_INTEGER}, so JavaScript may have rounded it; use text IDs, written `\"{name}\": \"text_id\"` in `fields`, and send them as strings"
            ));
        }
        if let Some(id_key) = &self.id_key {
            let key = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                other => return Err(format!("`{name}` must be a string, not {}", kind_of(other))),
            };
            if key.is_empty() || key.len() > MAX_KEY_BYTES {
                return Err(format!("`{name}` must be 1 to {MAX_KEY_BYTES} bytes long"));
            }
            return Ok((id_key.number_of(&key), key));
        }
        u64_of(v).map(|id| (id, String::new())).ok_or_else(|| {
            let hint =
                if v.is_string() { format!("; {}", self.text_id_hint()) } else { String::new() };
            format!("`{name}` must be a non-negative whole number, got {v}{hint}")
        })
    }

    /// How to say that the IDs are texts.
    pub fn text_id_hint(&self) -> String {
        // Without settings, the line of the ID alone would leave out the other two.
        let others = if self.plain { ", \"title\": \"title\", \"body\": \"text\"" } else { "" };
        format!("for text IDs, write \"{}\": \"text_id\"{others} in `fields`", self.id_name())
    }

    /// Whether the caller can have meant this number. JavaScript may have rounded a larger one.
    pub const fn is_exact(&self, id: u64) -> bool {
        !self.js_numbers || id <= MAX_JS_INTEGER
    }

    pub fn parse_ref(&self, v: &Value) -> Result<DocRef, String> {
        self.parse_id(v).map(|(id, key)| DocRef { id, key })
    }

    /// Parses an array of IDs.
    pub fn parse_ids(&self, v: &Value) -> Result<Vec<DocRef>, String> {
        let Value::Array(items) = v else {
            return Err(format!("expected an array of IDs, got {}", kind_of(v)));
        };
        items.iter().map(|i| self.parse_ref(i)).collect()
    }

    /// Converts one caller document.
    pub fn read_doc(&self, src: &Map<String, Value>) -> Result<DocInput, String> {
        let mut reading = Reading::new(self, true);
        let mut fields = src.iter();
        while let Some((name, value)) = fields.next() {
            let Some(at) = self.field_position(name) else {
                return Err(self.unknown_field(name));
            };
            let given = match value {
                Value::String(text) => Given::Text(Cow::Borrowed(text)),
                other => Given::Other(other.clone()),
            };
            if let Err(error) = reading.add(at, given) {
                // An unknown name takes precedence over a wrong value anywhere in the document.
                if let Some((bad, _)) = fields.find(|(name, _)| !self.has_field(name)) {
                    return Err(self.unknown_field(bad));
                }
                return Err(error);
            }
        }
        reading.finish().map(DocInputBorrowed::into_owned)
    }

    /// `read_doc` for the text of a document. `None` for one that is wrong, and for some that are right, which
    /// `parse_docs` reads.
    ///
    /// With `checked`, somebody else looks at the values of the own fields.
    pub(crate) fn read_text<'a>(
        &self,
        text: &'a [u8],
        checked: bool,
        order: &mut Order,
    ) -> Option<DocInputBorrowed<'a>> {
        let (doc, end) = self.read_first(text, !checked, order)?;
        (after_space(text, end) == text.len()).then_some(doc)
    }

    /// The same for the document that a text begins with, and where it ends.
    fn read_first<'a, J: Json + ?Sized>(
        &self,
        raw: &'a J,
        checks: bool,
        order: &mut Order,
    ) -> Option<(DocInputBorrowed<'a>, usize)> {
        let mut reading = Reading::new(self, checks);
        let end = if self.names.len() <= 128 {
            let mut seen = 0u128;
            self.each_field(raw, order, |place, at| {
                let bit = 1u128.checked_shl(u32::try_from(place).ok()?)?;
                if seen & bit != 0 {
                    return None;
                }
                seen |= bit;
                reading.add(place, given_at(raw, at)?).ok()
            })?
        } else {
            let mut seen = [0u128; crate::fields::MAX_FIELDS.div_ceil(128)];
            self.each_field(raw, order, |place, at| {
                let word = seen.get_mut(place / 128)?;
                let bit = 1u128 << (place % 128);
                if *word & bit != 0 {
                    return None;
                }
                *word |= bit;
                reading.add(place, given_at(raw, at)?).ok()
            })?
        };
        Some((reading.finish().ok()?, end))
    }

    /// Calls `each` for the fields of the object that a text begins with: with their place in the list, and with
    /// that of the value, which it moves behind it. Gives the end of the object.
    #[inline]
    fn each_field(
        &self,
        json: &(impl Json + ?Sized),
        order: &mut Order,
        mut each: impl FnMut(usize, &mut usize) -> Option<()>,
    ) -> Option<usize> {
        let raw = json.bytes();
        let mut at = after_space(raw, 0);
        if *raw.get(at)? != b'{' {
            return None;
        }
        at = after_space(raw, at + 1);
        if *raw.get(at)? == b'}' {
            return Some(at + 1);
        }
        let mut last = 0;
        loop {
            let mut next = order.get(last).map_or(last, |&next| next.into());
            // Without the comma before the name.
            let name = self.names.get(next).map(|name| &name.as_bytes()[1..]);
            let place = if let Some(name) = name.filter(|name| starts_with(&raw[at..], name)) {
                at += name.len();
                next
            } else {
                let end = text_end(raw, at)?;
                let name = json.text(at + 1..end - 1)?;
                at = after_space(raw, end) + 1;
                if raw[at - 1..].first() != Some(&b':') {
                    return None;
                }
                next = self.field_position(name)?;
                if let (Some(after), Ok(next)) = (order.get_mut(last), next.try_into()) {
                    *after = next;
                }
                next
            };
            last = place + 1;
            at = after_space(raw, at);
            each(place, &mut at)?;
            if raw.get(at..)?.starts_with(b",\"") {
                at += 1;
                continue;
            }
            at = after_space(raw, at) + 1;
            match raw.get(at - 1)? {
                b',' => at = after_space(raw, at),
                b'}' => return Some(at),
                _ => return None,
            }
        }
    }

    /// Applies a partial document to `doc`. Only the fields present in `patch` change, and never the ID.
    pub fn apply_patch(
        &self,
        doc: &mut DocInput,
        patch: &Map<String, Value>,
    ) -> Result<(), String> {
        let id = self.id_name();
        self.apply_row(doc, patch.iter().filter(|(name, _)| *name != id))
    }

    /// Changes the fields of `row`. Another ID makes it another document.
    pub fn apply_row<'a>(
        &self,
        doc: &mut DocInput,
        row: impl IntoIterator<Item = (&'a String, &'a Value)>,
    ) -> Result<(), String> {
        *doc = self.with_row(doc, row)?;
        Ok(())
    }

    /// Builds the updated document without changing the previous one.
    pub fn with_row<'a>(
        &self,
        doc: &DocInput,
        row: impl IntoIterator<Item = (&'a String, &'a Value)>,
    ) -> Result<DocInput, String> {
        try_parse_extra(&doc.extra)
            .ok_or("its stored fields cannot be read, so an update would lose them; send the whole document")?;
        let Ok(Value::Object(mut whole)) = serde_json::to_value(Written(self, doc, true)) else {
            return Err("the document cannot be read".to_owned());
        };
        whole.extend(row.into_iter().map(|(name, v)| (name.clone(), v.clone())));
        self.read_doc(&whole)
    }

    /// Splits a JSON object, JSON array or NDJSON payload into objects with a label for errors.
    fn split_payload(raw: &[u8]) -> Result<Vec<LabeledDoc>, String> {
        let trimmed = raw.trim_ascii();
        let object = |label: String, v: Value| match v {
            Value::Object(m) => Ok((label, m)),
            other => Err(format!("{label}: expected an object, got {}", kind_of(&other))),
        };
        if trimmed.starts_with(b"[") {
            let items = match read_json(trimmed) {
                Ok(Value::Array(items)) => items,
                Ok(_) => Vec::new(),
                Err(e) => return Err(format!("invalid JSON array: {e}")),
            };
            return items
                .into_iter()
                .enumerate()
                .map(|(i, v)| object(format!("document {}", i + 1), v))
                .collect();
        }
        let first = trimmed.split(|&b| b == b'\n').next().unwrap_or(trimmed).trim_ascii();
        if trimmed.contains(&b'\n') && first.starts_with(b"{") && first.ends_with(b"}") {
            return trimmed
                .split(|&b| b == b'\n')
                .enumerate()
                .filter(|(_, l)| !l.trim_ascii().is_empty())
                .map(|(i, l)| {
                    let label = format!("line {}", i + 1);
                    let v = read_json(l).map_err(|e| format!("{label}: {e}"))?;
                    object(label, v)
                })
                .collect();
        }
        let v = read_json(trimmed).map_err(|e| format!("invalid JSON document: {e}"))?;
        Ok(vec![object("document".to_owned(), v)?])
    }

    fn locate(&self, label: &str, doc: &Map<String, Value>, msg: &str) -> String {
        doc.get(self.id_name())
            .map_or_else(|| format!("{label}: {msg}"), |id| format!("{label} (id {id}): {msg}"))
    }

    /// Reads a large JSON array of documents on several threads. `None` when it is small, or needs
    /// another way of reading, or is wrong.
    pub fn parse_large_array(&self, array: &str) -> Option<Vec<DocInput>> {
        if !self.plain {
            let read = |piece: &str| {
                let mut docs = Vec::new();
                let mut order = NEXT_IN_LIST;
                let doc = |at| {
                    let (doc, len) = self.read_first(&piece[at..], true, &mut order)?;
                    Some((doc.into_owned(), len))
                };
                items(piece.as_bytes(), doc, |doc, _| {
                    docs.push(doc);
                    true
                })?;
                Some(docs)
            };
            return parse_in_pieces(array, read);
        }
        let docs = parse_in_pieces(array, parse_plain_list)?;
        docs.iter().all(|doc| self.is_exact(doc.id)).then_some(docs)
    }

    /// Parses a JSON object, JSON array or NDJSON payload of documents.
    pub fn parse_docs(&self, raw: &[u8]) -> Result<Vec<DocInput>, String> {
        let text = std::str::from_utf8(raw.trim_ascii());
        if let Some(docs) = text.ok().and_then(|text| self.parse_large_array(text)) {
            return Ok(docs);
        }
        if self.plain {
            if let Some(docs) = parse_plain_docs(raw) {
                if docs.iter().all(|doc| self.is_exact(doc.id)) {
                    return Ok(docs);
                }
            }
        }
        let read =
            |(label, m): &LabeledDoc| self.read_doc(m).map_err(|e| self.locate(label, m, &e));
        let items = Self::split_payload(raw)?;
        #[cfg(target_family = "wasm")]
        {
            items.iter().map(read).collect()
        }
        #[cfg(not(target_family = "wasm"))]
        if items.len() >= 256 {
            items.par_iter().map(read).collect()
        } else {
            items.iter().map(read).collect()
        }
    }

    /// The document of a text that has one, by the way that explains what is wrong.
    pub(crate) fn parse_one(&self, text: &[u8]) -> Result<DocInput, String> {
        self.read_doc(&read_json_object(text).map_err(|e| e.to_string())?)
    }

    /// Explains an error in a line without keeping the documents before it.
    pub(crate) fn check_line(&self, line: &[u8]) -> Result<(), String> {
        struct Check<'a>(&'a DocMapper);
        impl<'de> Visitor<'de> for Check<'_> {
            type Value = Result<(), String>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a list of documents")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Self::Value, A::Error> {
                let mut result = Ok(());
                let mut number = 0;
                // Finish reading even after a field error. A syntax error anywhere in the list
                // takes precedence, and its column counts from the start of the line.
                while let Some(value) = list.next_element_seed(Any::<true>)? {
                    number += 1;
                    if result.is_ok() {
                        result = self.0.numbered_doc(number, &value).map(drop);
                    }
                }
                Ok(result)
            }
        }
        if !line.starts_with(b"[") {
            return self.parse_docs(line).map(drop);
        }
        if let Some(number) = crate::json::changed_number(line) {
            return Err(format!("invalid JSON array: {}", crate::json::more_digits(number)));
        }
        let mut text = serde_json::Deserializer::from_slice(line);
        text.deserialize_seq(Check(self))
            .and_then(|result| text.end().map(|()| result))
            .map_err(|e| format!("invalid JSON array: {e}"))?
    }

    fn numbered_doc(&self, number: usize, value: &Value) -> Result<DocInput, String> {
        let label = format!("document {number}");
        let Value::Object(doc) = value else {
            return Err(format!("{label}: expected an object, got {}", kind_of(value)));
        };
        self.read_doc(doc).map_err(|e| self.locate(&label, doc, &e))
    }

    /// Converts already-parsed JSON (one document or an array) into documents.
    pub fn docs_from_value(&self, v: Value) -> Result<Vec<DocInput>, String> {
        let items = match v {
            Value::Array(a) => a,
            one => vec![one],
        };
        items.iter().enumerate().map(|(i, v)| self.numbered_doc(i + 1, v)).collect()
    }

    /// Fields to change in a document. Their values are checked here, because only this mapper knows
    /// whether they come from JavaScript.
    pub fn patch(
        &self,
        (id, key): (u64, String),
        fields: Map<String, Value>,
    ) -> Result<DocPatch, String> {
        for (name, kind) in self.fields.own.iter() {
            if let Some(value) = fields.get(name) {
                own::check(name, kind, value, self.js_numbers)?;
            }
        }
        Ok(DocPatch { id, key, fields })
    }

    /// Parses partial documents (each with its ID) for `TalonEngine::update`.
    pub fn parse_patches(&self, raw: &[u8]) -> Result<Vec<DocPatch>, String> {
        Self::split_payload(raw)?
            .into_iter()
            .map(|(label, m)| {
                let id = m
                    .get(self.id_name())
                    .ok_or_else(|| format!("{label}: missing required field `{}`", self.id_name()))
                    .and_then(|v| self.parse_id(v).map_err(|e| format!("{label}: {e}")))?;
                self.patch(id, m).map_err(|e| format!("{label}: {e}"))
            })
            .collect()
    }

    /// Builds a document from a SQL text row. `cols` and `vals` run in parallel.
    pub fn read_text_row<'a>(
        &self,
        cols: impl Iterator<Item = &'a str>,
        vals: impl Iterator<Item = Option<&'a str>>,
    ) -> Result<DocInput, String> {
        self.read_owned_text_row(cols, vals.map(|v| v.map(str::to_owned)))
    }

    /// As [`Self::read_text_row`] for a reader that owns the cells.
    pub fn read_owned_text_row<'a>(
        &self,
        cols: impl Iterator<Item = &'a str>,
        vals: impl Iterator<Item = Option<String>>,
    ) -> Result<DocInput, String> {
        let m: Map<String, Value> = cols
            .zip(vals)
            .map(|(c, v)| (c.to_owned(), v.map_or(Value::Null, Value::String)))
            .collect();
        self.read_doc(&m).map_err(|e| self.locate("row", &m, &e))
    }

    /// The value of the field at a place as it was sent. `kept` is what `extra` of the document has for it.
    fn sent<'a>(
        &self,
        doc: &'a DocInput,
        kept: Option<Sent<'a>>,
        at: usize,
        role: &Role,
    ) -> Option<Sent<'a>> {
        if role.is_id {
            return Some(if role.has_text_ids {
                Sent::Text(&doc.key)
            } else {
                Sent::Number(doc.id)
            });
        }
        if kept.is_some() {
            return kept;
        }
        if role.is_customer {
            return (doc.tenant_id > 0).then_some(Sent::Number(doc.tenant_id.into()));
        }
        let group = role.group?;
        let text = match group {
            Group::Title => &doc.title,
            Group::Code => &doc.code,
            Group::Text => &doc.body,
            Group::Heading => &doc.heading,
        };
        // Of several fields, or of HTML, the text is not what was sent.
        let is_whole = !text.is_empty() && !role.is_html && self.alone[group as usize] == Some(at);
        is_whole.then_some(Sent::Text(text))
    }

    /// Whether the schema defines any `private` text fields.
    pub fn has_private(&self) -> bool {
        self.fields.has_private()
    }

    /// Derives the companion full-view document by appending all `private` text fields (stripping
    /// HTML when declared `private html`) onto `body`.
    pub(crate) fn doc_with_private(&self, doc: &DocInput) -> DocInput {
        let mut out = doc.clone();
        if !self.fields.has_private() || doc.extra.is_empty() {
            return out;
        }
        let mut extra_texts: Vec<String> = Vec::new();
        for (name, role) in self.fields.private_fields() {
            let val = self.value_of(doc, name);
            if let Ok(text) = text_of(name, &val, role.is_html) {
                if !text.is_empty() {
                    extra_texts.push(text);
                }
            }
        }
        if !extra_texts.is_empty() {
            if !out.body.is_empty() {
                out.body.push('\n');
            }
            for (i, text) in extra_texts.iter().enumerate() {
                if i > 0 {
                    out.body.push('\n');
                }
                out.body.push_str(text);
            }
        }
        out
    }

    /// Calls `each` with every value of a document as it was sent, in the order of the list, and with the JSON of
    /// its name and the colon, omitting `private` fields when `include_private` is `false`.
    pub(crate) fn each_sent_for(
        &self,
        doc: &DocInput,
        include_private: bool,
        mut each: impl FnMut(&str, &str, Sent<'_>),
    ) {
        let mut places = [(0, 0); FEW_FIELDS];
        let all = self.kept_places(&doc.extra, &mut places).is_none().then(|| Kept::of(doc));
        for (at, ((name, role), json)) in self.fields.iter().zip(&self.names).enumerate() {
            if role.is_private && !include_private {
                continue;
            }
            let kept = match &all {
                Some(all) => all.get(name),
                None => places.get(at).filter(|(_, end)| *end > 0).map(|&(start, end)| {
                    let named = &doc.extra[start as usize..end as usize];
                    Sent::Other { json: &named[json.len() - 1..], named: Some(named) }
                }),
            };
            if let Some(sent) = self.sent(doc, kept, at, role) {
                each(name, json, sent);
            }
        }
    }

    /// Finds the fields that `extra` has, each with where its name begins and its value ends, at its place in
    /// the list. `None` when the list is long, or `extra` is not as `Reading` writes it.
    fn kept_places(&self, extra: &str, found: &mut [(u32, u32); FEW_FIELDS]) -> Option<()> {
        let extra = extra.as_bytes();
        if self.names.len() > FEW_FIELDS || extra.len() > u32::MAX as usize {
            return None;
        }
        let (mut places, mut at) = (self.by_name.iter(), 0);
        while at < extra.len() {
            if extra[at] != if at == 0 { b'{' } else { b',' } {
                return None;
            }
            let start = at + 1;
            let field = &extra[start..];
            // Without the comma before it.
            let name = |place: usize| &self.names[place].as_bytes()[1..];
            let place = *places.find(|&&place| starts_with(field, name(place)))?;
            at = value_end(extra, start + name(place).len())?;
            found[place] = (start as u32, at as u32);
            if *extra.get(at)? == b'}' {
                return (at + 1 == extra.len()).then_some(());
            }
        }
        Some(())
    }

    /// The value of the field `name` as it was sent, or null.
    pub fn value_of(&self, doc: &DocInput, name: &str) -> Value {
        let field = self.field_position(name).and_then(|at| Some((at, self.fields.at(at)?.1)));
        let kept = |at: usize| {
            let mut places = [(0, 0); FEW_FIELDS];
            if self.kept_places(&doc.extra, &mut places).is_some() {
                let (start, end) = places[at];
                if end == 0 {
                    return None;
                }
                let start = start as usize + self.names[at].len() - 1;
                return Some(Sent::Other { json: &doc.extra[start..end as usize], named: None });
            }
            let fields = fields_of(&doc.extra).ok()?;
            let (_, json) = fields.iter().rfind(|(own, _)| own == name)?;
            Some(Sent::Other { json, named: None })
        };
        match field.and_then(|(at, role)| self.sent(doc, kept(at), at, role)) {
            Some(Sent::Number(number)) => number.into(),
            Some(Sent::Text(text)) => text.into(),
            Some(Sent::Other { json, .. }) => crate::json::from_text(json).unwrap_or_default(),
            None => Value::Null,
        }
    }

    /// Whether `@name` searches this field and no other.
    pub fn is_searched_alone(&self, name: &str) -> bool {
        !name.contains([' ', '\t', '\n', ',', '(', ')'])
            && Group::ALL.into_iter().any(|group| self.alone(group) == Some(name))
    }

    /// Reads a filter of the caller: for a field to filter by a value, an array of which one is enough, or
    /// an object with `all`, `not`, `exists`, and for numbers and dates `min` and `max`; for the customer a
    /// value or an array; for the primary ID a value, an array, or `{"not": ...}`; and `any` / `all`
    /// arrays of nested filter objects for disjunctive / combined clauses.
    pub fn read_filter(&self, filter: impl Into<AskedFilter>) -> Result<FilterSpec, String> {
        let mut branches = 0usize;
        self.read_filter_inner(filter.into(), 0, &mut branches)
    }

    fn read_filter_inner(
        &self,
        filter: AskedFilter,
        depth: usize,
        branches: &mut usize,
    ) -> Result<FilterSpec, String> {
        let mut spec = FilterSpec::default();
        let mut own = Vec::new();
        let parse_id_list = |v: Value| -> Result<(Vec<u64>, Option<Vec<String>>), String> {
            let items = match v {
                Value::Array(list) => list,
                single => vec![single],
            };
            let mut ids = Vec::with_capacity(items.len());
            let mut keys = self.has_string_ids().then(|| Vec::with_capacity(items.len()));
            for item in &items {
                let (id, key) = self.parse_id(item).map_err(|e| format!("filter {e}"))?;
                ids.push(id);
                if let Some(ref mut ks) = keys {
                    ks.push(key);
                }
            }
            ids.sort_unstable();
            ids.dedup();
            if let Some(ref mut ks) = keys {
                ks.sort_unstable();
                ks.dedup();
            }
            Ok((ids, keys))
        };
        filter.read(|name, given| {
            if let Some((name, kind)) = self.fields.own.named(name) {
                own::read_filter(name, kind, given, self.js_numbers, &mut own)?;
            } else if self.fields.customer() == Some(name) {
                let one = |v: &Value| {
                    // Read as "no filter", it would find the documents of every customer.
                    let is_missing =
                        v.is_null() || v.as_str().is_some_and(|text| text.trim().is_empty());
                    if is_missing {
                        Err(self.missing_customer(name))
                    } else {
                        u32_of(name, v)
                    }
                };
                match &given {
                    Wish::One(Value::Array(list)) => {
                        spec.tenant_ids = Some(list.iter().map(one).collect::<Result<_, _>>()?);
                    }
                    Wish::All(_) => {
                        return Err(format!("filter `{name}` takes a value or an array"))
                    }
                    Wish::One(v) => spec.tenant_id = Some(one(v)?),
                }
            } else if self.id_name() == name {
                match given {
                    Wish::One(v) => {
                        let (ids, keys) = parse_id_list(v)?;
                        let dst = spec.id_filter_mut();
                        dst.ids = Some(ids);
                        dst.id_keys = keys;
                    }
                    Wish::All(mut pairs) => {
                        if pairs.len() == 1 && pairs[0].0 == crate::json::Key::Not {
                            let (_, v) = pairs.remove(0);
                            let (ids, keys) = parse_id_list(v)?;
                            if !ids.is_empty() {
                                let dst = spec.id_filter_mut();
                                dst.exclude_ids = Some(ids);
                                dst.exclude_id_keys = keys;
                            }
                        } else {
                            return Err(format!(
                                "filter `{name}` takes a value, an array of values, or {{\"not\": ...}}"
                            ));
                        }
                    }
                }
            } else if name == "any" || name == "all" {
                if depth >= MAX_FILTER_DEPTH {
                    return Err(format!(
                        "filter `{name}` nesting exceeds the limit of {MAX_FILTER_DEPTH} levels"
                    ));
                }
                let Wish::One(Value::Array(items)) = given else {
                    return Err(format!(
                        "filter `{name}` must be a non-empty array of filter objects"
                    ));
                };
                if items.is_empty() {
                    return Err(format!(
                        "filter `{name}` must be a non-empty array of filter objects"
                    ));
                }
                if branches.saturating_add(items.len()) > MAX_FILTER_BRANCHES {
                    return Err(format!(
                        "filter has more than {MAX_FILTER_BRANCHES} branches across `any`/`all`"
                    ));
                }
                *branches += items.len();
                let mut parsed = Vec::with_capacity(items.len());
                for item in items {
                    if !item.is_object() {
                        return Err(format!(
                            "each item in filter `{name}` must be a filter object, not {}",
                            kind_of(&item)
                        ));
                    }
                    let branch =
                        self.read_filter_inner(AskedFilter::from(item), depth + 1, branches)?;
                    if branch.is_empty() {
                        return Err(format!(
                            "each item in filter `{name}` must have at least one filter condition"
                        ));
                    }
                    parsed.push(branch);
                }
                if name == "any" {
                    spec.push_any_group(parsed);
                } else {
                    for branch in parsed {
                        if branch.has_only_own_local() && branch.own.is_empty() {
                            if let Some(groups) = branch.any {
                                spec.extend_any_groups(*groups);
                            }
                        } else {
                            spec.push_any_group(vec![branch]);
                        }
                    }
                }
            } else {
                return Err(self.not_filterable(name));
            }
            Ok(())
        })?;
        spec.own = own.into();
        Ok(spec)
    }

    /// Refuses filters that have no value once they are JSON, and are sent by their names alone, when one
    /// names the customer or no field to filter by. Nothing may be found only because it went missing.
    pub fn refuse_unset_filters(&self, names: &[String]) -> Result<(), String> {
        names.iter().try_for_each(|name| {
            self.check_filterable(name)?;
            if self.fields.customer() == Some(name) {
                return Err(self.missing_customer(name));
            }
            Ok(())
        })
    }

    fn missing_customer(&self, name: &str) -> String {
        if self.require_customer_filter {
            format!(
                "filter `{name}` has no value and is required by this index's `require_customer_filter` setting"
            )
        } else {
            missing_tenant(name)
        }
    }

    /// An error when a search cannot filter by `name`.
    pub fn check_filterable(&self, name: &str) -> Result<(), String> {
        if self.has_filter(name) {
            Ok(())
        } else {
            Err(self.not_filterable(name))
        }
    }

    /// Whether a search can filter by `name`.
    pub fn has_filter(&self, name: &str) -> bool {
        self.kind_of(name).is_some()
            || self.fields.customer() == Some(name)
            || self.id_name() == name
    }

    /// The names of the fields that a filter is about.
    pub fn names_in_filter(&self, filter: &FilterSpec) -> Vec<String> {
        let mut names = Vec::new();
        self.collect_filter_names(filter, &mut names);
        // A range with something left out or repeated across `any` branches is deduplicated.
        names.sort();
        names.dedup();
        names
    }

    fn collect_filter_names(&self, filter: &FilterSpec, names: &mut Vec<String>) {
        if filter.has_ids_local() {
            names.push(self.id_name().to_owned());
        }
        let by_customer = filter.tenant_id.is_some() || filter.tenant_ids.is_some();
        if by_customer {
            if let Some(customer) = self.fields.customer() {
                names.push(customer.to_owned());
            }
        }
        names.extend(filter.own.iter().map(|own| own.name().to_owned()));
        for group in filter.any_groups() {
            for branch in group {
                self.collect_filter_names(branch, names);
            }
        }
    }

    fn not_filterable(&self, name: &str) -> String {
        let own = self.fields.own.iter().map(|(name, _)| name);
        let names: Vec<&str> =
            std::iter::once(self.id_name()).chain(self.fields.customer()).chain(own).collect();
        if self.has_field(name) {
            return format!(
                "cannot filter by `{name}`; add `filter`, `number` or `date` to it in `fields`"
            );
        }
        let hint = match closest(name, names.iter().copied()) {
            Some(near) => format!("; did you mean `{near}`?"),
            None => format!("; the fields to filter by are {}", names.join(", ")),
        };
        format!("unknown filter field `{name}`{hint}")
    }

    /// Reads the facets that a caller asks for: `["brand", { "field": "price", "buckets": [10, 50] }]`.
    pub fn read_facets(&self, given: &Value) -> Result<Vec<OwnCount>, String> {
        own::read_counts(&self.fields.own, given, self.js_numbers)
    }

    /// Reads the order that a caller asks for: `["price", "-created_at"]`.
    pub fn read_sort(&self, given: &Value) -> Result<Vec<OwnSort>, String> {
        own::read_sort(&self.fields.own, self.id_name(), given)
    }

    /// Reads `sort` and `after`, the values of the last hit before the page.
    pub fn read_order(
        &self,
        sort: &Asked,
        after: &Asked,
        offset: usize,
    ) -> Result<(Vec<OwnSort>, Vec<After>), String> {
        let sorts = sort.0.as_ref().map_or(Ok(Vec::new()), |sort| self.read_sort(sort))?;
        let Some(after) = &after.0 else { return Ok((sorts, Vec::new())) };
        if offset > 0 {
            return Err("a search takes `after` or `offset`, not both".to_owned());
        }
        let after = own::read_after(&sorts, after, self.js_numbers, |v| self.parse_ref(v))?;
        Ok((sorts, after))
    }

    /// Reads `group_by`: either a field name (`"page_url"`) or an object (`{ "field": "page_url", "limit": 2 }`).
    #[cold]
    #[inline(never)]
    pub fn read_group_by(&self, given: &Value) -> Result<GroupBy, String> {
        let (field_name, limit) = match given {
            Value::String(name) => (name.as_str(), DEFAULT_GROUP_LIMIT),
            Value::Object(obj) => {
                for key in obj.keys() {
                    if key != "field" && key != "limit" {
                        let hint = closest(key, ["field", "limit"].into_iter())
                            .map_or_else(String::new, |near| format!("; did you mean `{near}`?"));
                        return Err(format!("unknown field `{key}` in `group_by`{hint}"));
                    }
                }
                let field_val = obj
                    .get("field")
                    .ok_or_else(|| "`group_by` object is missing required `field`".to_owned())?;
                let Value::String(name) = field_val else {
                    return Err(format!(
                        "`group_by.field` must be a field name string, not {}",
                        kind_of(field_val)
                    ));
                };
                let limit = match obj.get("limit") {
                    None | Some(Value::Null) => DEFAULT_GROUP_LIMIT,
                    Some(v) => {
                        let Some(n) = v.as_u64().and_then(|n| usize::try_from(n).ok()) else {
                            return Err(format!(
                                "`group_by.limit` must be an integer from 1 to {MAX_GROUP_LIMIT}, got {v}"
                            ));
                        };
                        if n == 0 || n > MAX_GROUP_LIMIT {
                            return Err(format!(
                                "invalid `group_by.limit`: {n}; must be from 1 to {MAX_GROUP_LIMIT}"
                            ));
                        }
                        n
                    }
                };
                (name.as_str(), limit)
            }
            _ => {
                return Err(format!(
                    "`group_by` must be a field name or `{{\"field\": ..., \"limit\": ...}}`, not {}",
                    kind_of(given)
                ));
            }
        };
        if field_name.is_empty() {
            return Err("`group_by` field name must not be empty".to_owned());
        }
        let field = if let Some((_, kind)) = self.fields.own.find(field_name) {
            GroupField::Own(field_name.to_owned(), kind)
        } else if self.fields.customer() == Some(field_name) {
            GroupField::Customer(field_name.to_owned())
        } else {
            return Err(self.not_groupable(field_name));
        };
        Ok(GroupBy { field, limit })
    }

    fn not_groupable(&self, name: &str) -> String {
        let own = self.fields.own.iter().map(|(name, _)| name);
        let names: Vec<&str> = self.fields.customer().into_iter().chain(own).collect();
        if self.has_field(name) {
            return format!(
                "cannot group by `{name}`; add `filter`, `number`, `date` or `customer` to it in `fields`"
            );
        }
        let hint = match closest(name, names.iter().copied()) {
            Some(near) => format!("; did you mean `{near}`?"),
            None if names.is_empty() => "; `fields` of the index has none to group by. Add it there as a \"filter\", \"number\", \"date\" or \"customer\"".to_owned(),
            None => format!("; the fields to group by are {}", names.join(", ")),
        };
        format!("unknown `group_by` field `{name}`{hint}")
    }

    /// As every way to search does, for a request without a text.
    #[cfg(test)]
    pub(crate) fn read_search(&self, mut req: Value) -> crate::SearchRequest {
        req["q"] = "x".into();
        serde_json::from_value::<crate::SearchBody>(req).unwrap().into_search_request(self).unwrap()
    }

    /// Reads how much words count in each field: `{ "name": 5, "summary": 0 }`. The others count as the
    /// settings say.
    pub fn read_weights(&self, given: &Value) -> Result<FieldWeights, String> {
        let Value::Object(given) = given else {
            return Err(format!("`weights` must be an object of fields, not {}", kind_of(given)));
        };
        let mut weights = self.fields.weights;
        let mut seen: [Option<(&str, f64)>; 4] = [None; 4];
        for (name, v) in given {
            let group = self.fields.role(name).and_then(|role| role.group);
            let group = group.or_else(|| Group::ALL.into_iter().find(|group| group.word() == name));
            let group = group.ok_or_else(|| {
                format!(
                    "`weights` has `{name}`, which is no field to search in; those are {}",
                    self.text_fields().join(", ")
                )
            })?;
            let weight = v.as_f64().filter(|w| *w >= 0.0 && *w <= f64::from(f32::MAX));
            let weight = weight
                .ok_or_else(|| format!("`weights.{name}` must be a number from 0 on, not {v}"))?;
            let before = seen[group as usize].replace((name, weight));
            if let Some((other, _)) =
                before.filter(|(_, other)| other.to_bits() != weight.to_bits())
            {
                return Err(format!(
                    "`{other}` and `{name}` are both `{}` in `fields`, and those share a weight",
                    group.word()
                ));
            }
            *group.weight(&mut weights) = weight as f32;
        }
        Ok(weights)
    }
}

impl FieldNames for DocMapper {
    fn find(&self, name: &str) -> Option<[bool; 4]> {
        let mut groups = Group::ALL.into_iter();
        let by_name = groups.clone().find(|group| self.alone(*group) == Some(name));
        let found = by_name.or_else(|| groups.find(|group| group.word() == name))?;
        Some(Group::ALL.map(|group| group == found))
    }

    fn all(&self) -> Vec<&str> {
        self.text_fields()
    }

    fn has_heading(&self) -> bool {
        self.fields.iter().any(|(_, role)| role.group == Some(Group::Heading))
    }
}

/// The place in the list of the field that came after each other one, in the last document that was read. At 0 is
/// that of the first field, and at `n + 1` the one after the field at `n`. A guess, which saves looking for a name.
pub(crate) type Order = [u8; 64];

/// That of a document whose fields come as in the list.
const NEXT_IN_LIST: Order = {
    let (mut order, mut at) = ([0; 64], 0);
    while at < order.len() {
        order[at] = at as u8;
        at += 1;
    }
    order
};

/// A document whose fields come one after the other.
struct Reading<'m, 'a> {
    mapper: &'m DocMapper,
    /// Whether to look at the values of own fields.
    checks: bool,
    doc: DocInputBorrowed<'a>,
    has_id: bool,
    /// The texts of each group, with the place of their field in the list.
    texts: [Vec<(usize, String)>; 4],
    has_texts: bool,
    /// What `Written` would not give back as it was sent, with the places of the fields in the list.
    lost: Vec<(usize, Given<'a>)>,
}

/// A value of a document, whose text can be part of a longer one.
pub(crate) enum Given<'a> {
    Text(Cow<'a, str>),
    Other(Value),
}

impl From<Given<'_>> for Value {
    fn from(given: Given<'_>) -> Self {
        match given {
            Given::Text(text) => Self::String(text.into_owned()),
            Given::Other(value) => value,
        }
    }
}

impl<'m, 'a> Reading<'m, 'a> {
    fn new(mapper: &'m DocMapper, checks: bool) -> Self {
        let (doc, texts) = (DocInputBorrowed::default(), Default::default());
        Self { mapper, checks, doc, has_id: false, texts, has_texts: false, lost: Vec::new() }
    }

    const fn text_mut(&mut self, group: Group) -> &mut Cow<'a, str> {
        match group {
            Group::Title => &mut self.doc.title,
            Group::Code => &mut self.doc.code,
            Group::Text => &mut self.doc.body,
            Group::Heading => &mut self.doc.heading,
        }
    }

    /// Adds the field at a place in the list.
    fn add(&mut self, at: usize, given: Given<'a>) -> Result<(), String> {
        let Some((name, role)) = self.mapper.fields.at(at) else { return Ok(()) };
        let group = role.group.filter(|group| self.mapper.alone[*group as usize] == Some(at));
        let is_whole = !role.is_html && !role.is_id && role.kind.is_none();
        let value = match (given, group) {
            (Given::Text(text), Some(group))
                if is_whole && (!text.is_empty() || self.mapper.plain) =>
            {
                *self.text_mut(group) = text;
                return Ok(());
            }
            // Most own fields have a short text, which stays as it is.
            (Given::Text(text), _)
                if role.kind.is_none_or(|kind| own::is_plain_text(kind, &text))
                    && role.group.is_none()
                    && !role.is_customer
                    && !role.is_id =>
            {
                self.lost.push((at, Given::Text(text)));
                return Ok(());
            }
            (given, _) => Value::from(given),
        };
        if let Some(kind) = role.kind.filter(|_| self.checks) {
            own::check(name, kind, &value, self.mapper.js_numbers)?;
        }
        if role.is_id {
            let (id, key) = self.mapper.parse_id(&value)?;
            (self.doc.id, self.doc.key) = (id, key.into());
            self.has_id = true;
        }
        if role.is_customer {
            self.doc.tenant_id = u32_of(name, &value)?;
        }
        if let Some(group) = role.group {
            let text = if role.is_id {
                // As it comes back, which can be 7 for a 7.0.
                if self.doc.key.is_empty() {
                    self.doc.id.to_string()
                } else {
                    self.doc.key.to_string()
                }
            } else {
                text_of(name, &value, role.is_html)?
            };
            if !text.is_empty() {
                self.texts[group as usize].push((at, text));
                self.has_texts = true;
            }
        } else if role.is_private {
            text_of(name, &value, role.is_html)?;
        }
        let is_lost = if role.is_customer {
            // Without a customer it is 0 too.
            self.doc.tenant_id == 0 || value != self.doc.tenant_id
        } else {
            !(role.is_id || self.mapper.plain && value.is_null())
        };
        if is_lost {
            self.lost.push((at, Given::Other(value)));
        }
        Ok(())
    }

    fn finish(mut self) -> Result<DocInputBorrowed<'a>, String> {
        if !self.has_id {
            return Err(format!("missing required field `{}`", self.mapper.id_name()));
        }
        if self.has_texts {
            for (group, mut texts) in Group::ALL.into_iter().zip(std::mem::take(&mut self.texts)) {
                if texts.is_empty() {
                    continue;
                }
                crate::sort::unstable_by(&mut texts, |a, b| a.0.cmp(&b.0));
                let mut texts = texts.into_iter().map(|(_, text)| text);
                if let Some(first) = texts.next() {
                    let joined = texts.fold(first, |all, text| all + "\n" + &text);
                    *self.text_mut(group) = joined.into();
                }
            }
        }
        if !self.lost.is_empty() {
            // In the order that `Map` has.
            if self.lost.len() > 1 && !self.lost.is_sorted_by_key(|(at, _)| self.mapper.ranks[*at])
            {
                crate::sort::unstable_by(&mut self.lost, |a, b| {
                    self.mapper.ranks[a.0].cmp(&self.mapper.ranks[b.0])
                });
            }
            let mut extra = Vec::with_capacity(128);
            for (at, given) in &self.lost {
                let name = &self.mapper.names[*at];
                match given {
                    Given::Text(text) => write_text(&mut extra, name, text),
                    Given::Other(Value::Number(n)) if n.as_u64().is_some() => {
                        extra.extend_from_slice(name.as_bytes());
                        crate::query::push_number(&mut extra, n.as_u64().unwrap());
                    }
                    Given::Other(value) => {
                        extra.extend_from_slice(name.as_bytes());
                        serde_json::to_writer(&mut extra, value).map_err(|e| e.to_string())?;
                    }
                }
            }
            // Each name has a comma before it.
            extra[0] = b'{';
            extra.push(b'}');
            let extra = String::from_utf8(extra).map_err(|e| e.to_string())?;
            self.doc.extra = Extra::Json(extra.into());
        }
        Ok(self.doc)
    }
}

/// The bytes of JSON, and parts of it that have to be UTF-8. Of a `str` that is known, and not checked again.
trait Json {
    fn bytes(&self) -> &[u8];
    fn text(&self, at: Range<usize>) -> Option<&str>;
}

impl Json for str {
    fn bytes(&self) -> &[u8] {
        self.as_bytes()
    }

    #[inline]
    fn text(&self, at: Range<usize>) -> Option<&str> {
        self.get(at)
    }
}

impl Json for [u8] {
    fn bytes(&self) -> &[u8] {
        self
    }

    #[inline]
    fn text(&self, at: Range<usize>) -> Option<&str> {
        std::str::from_utf8(&self[at]).ok()
    }
}

/// Where something other than white space begins, from `at` on.
#[inline]
fn after_space(raw: &[u8], at: usize) -> usize {
    // What JSON calls white space, which is less than `trim_ascii_start` takes.
    let is_space = |b: &&u8| matches!(b, b' ' | b'\n' | b'\t' | b'\r');
    at + raw.get(at..).map_or(0, |rest| rest.iter().take_while(is_space).count())
}

/// Reads the value that begins at `at`, and moves that behind it.
#[inline]
fn given_at<'a, J: Json + ?Sized>(json: &'a J, at: &mut usize) -> Option<Given<'a>> {
    let raw = json.bytes();
    // Most values are a text without an escape.
    if let Some(end) = text_end(raw, *at) {
        let text = json.text(*at + 1..end - 1)?;
        *at = end;
        return Some(Given::Text(Cow::Borrowed(text)));
    }
    if let Some((number, end)) = short_number(raw, *at) {
        *at = end;
        return Some(Given::Other(number.into()));
    }
    let raw = raw.get(*at..)?;
    let mut rest = serde_json::Deserializer::from_slice(raw);
    let given = AnyGiven::<false>.deserialize(&mut rest).ok()?;
    let end = rest.into_iter::<IgnoredAny>().byte_offset();
    *at += end;
    // The whole document is read then, which says what is wrong.
    (!is_too_deep(&raw[..end])).then_some(given)
}

/// Reads a value as `Any` does, but borrows its text.
pub(crate) struct AnyGiven<const CAREFUL: bool>;

impl<'de, const CAREFUL: bool> DeserializeSeed<'de> for AnyGiven<CAREFUL> {
    type Value = Given<'de>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Given<'de>, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de, const CAREFUL: bool> Visitor<'de> for AnyGiven<CAREFUL> {
    type Value = Given<'de>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_borrowed_str<E>(self, text: &'de str) -> Result<Given<'de>, E> {
        Ok(Given::Text(Cow::Borrowed(text)))
    }

    fn visit_str<E>(self, text: &str) -> Result<Given<'de>, E> {
        Ok(Given::Text(Cow::Owned(text.to_owned())))
    }

    fn visit_bool<E: Error>(self, v: bool) -> Result<Given<'de>, E> {
        Any::<CAREFUL>.visit_bool(v).map(Given::Other)
    }

    fn visit_i64<E: Error>(self, v: i64) -> Result<Given<'de>, E> {
        Any::<CAREFUL>.visit_i64(v).map(Given::Other)
    }

    fn visit_u64<E: Error>(self, v: u64) -> Result<Given<'de>, E> {
        Any::<CAREFUL>.visit_u64(v).map(Given::Other)
    }

    fn visit_f64<E: Error>(self, v: f64) -> Result<Given<'de>, E> {
        Any::<CAREFUL>.visit_f64(v).map(Given::Other)
    }

    fn visit_unit<E: Error>(self) -> Result<Given<'de>, E> {
        Ok(Given::Other(Value::Null))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, items: A) -> Result<Given<'de>, A::Error> {
        Any::<CAREFUL>.visit_seq(items).map(Given::Other)
    }

    fn visit_map<A: MapAccess<'de>>(self, fields: A) -> Result<Given<'de>, A::Error> {
        Any::<CAREFUL>.visit_map(fields).map(Given::Other)
    }
}

/// Reads only what decides where a document of a file goes: its ID, its customer, and the own fields that
/// order the disk. Whether the rest is right turns out when all of it is read.
pub(crate) struct Places<'m> {
    mapper: &'m DocMapper,
    /// What each field of the list decides.
    decides: Vec<Decides>,
    /// The key of a document without own fields.
    none: SortKey,
    /// That of the first document. The others in a file mostly have their fields in the same one.
    order: OnceLock<Order>,
}

#[derive(Clone, Copy, PartialEq)]
enum Decides {
    Nothing,
    Id,
    Customer,
    /// This part of the key.
    Order(usize, own::FieldKind),
}

impl<'m> Places<'m> {
    pub(crate) fn new(mapper: &'m DocMapper) -> Self {
        let order = mapper.fields.disk_places().map(|at| mapper.fields.own.iter().nth(at?));
        let decides = mapper.fields.iter().map(|(name, role)| {
            let part = order.iter().position(|own| own.is_some_and(|(own, _)| own == name));
            match (part, role.kind) {
                _ if role.is_id => Decides::Id,
                _ if role.is_customer => Decides::Customer,
                (Some(part), Some(kind)) => Decides::Order(part, kind),
                _ => Decides::Nothing,
            }
        });
        let none = order.map(|own| own.map_or(0, |(_, kind)| own::empty_key(kind)));
        Self { mapper, decides: decides.collect(), none, order: OnceLock::new() }
    }

    /// The order that the fields of the next document probably have.
    pub(crate) fn order(&self) -> Order {
        self.order.get().copied().unwrap_or(NEXT_IN_LIST)
    }

    pub(crate) fn read(&self, text: &[u8]) -> Option<(u64, (u32, SortKey))> {
        let (mut id, mut customer, mut key) = (None, 0, self.none);
        let mut order = self.order();
        let end = self.mapper.each_field(text, &mut order, |place, at| {
            let decides = self.decides[place];
            if decides == Decides::Nothing {
                *at = if let Some(end) = text_end(text, *at) {
                    end
                } else {
                    *at + first::<IgnoredAny>(text.get(*at..)?)?.1
                };
                return Some(());
            }
            let value = match (given_at(text, at)?, decides) {
                // Most are one text.
                (Given::Text(text), Decides::Order(part, own::FieldKind::Text)) => {
                    key[part] = own::text_key(&text);
                    return Some(());
                }
                (given, _) => Value::from(given),
            };
            match decides {
                Decides::Id => id = Some(self.mapper.parse_id(&value).ok()?.0),
                Decides::Customer => customer = u32_of("customer", &value).ok()?,
                Decides::Order(part, kind) => {
                    key[part] = own::key_of_value(kind, &value).unwrap_or(self.none[part]);
                }
                Decides::Nothing => {}
            }
            Some(())
        })?;
        self.order.get_or_init(|| order);
        (after_space(text, end) == text.len()).then_some((id?, (customer, key)))
    }
}

/// Bytes of JSON that are worth a thread.
const PIECE_BYTES: usize = 32 * 1024;

/// Reads a large array of documents on several threads. It is cut where one document seems to end
/// and the next to begin, which can also be inside a text. Such a cut leaves the piece before it
/// unfinished, so when every piece is whole documents, every cut was right. `None` otherwise.
fn parse_in_pieces(
    array: &str,
    read: impl Fn(&str) -> Option<Vec<DocInput>> + Sync,
) -> Option<Vec<DocInput>> {
    let mut rest = array.strip_prefix('[')?.strip_suffix(']')?;
    let size = PIECE_BYTES.max(rest.len() / (2 * crate::default_threads()));
    let mut pieces = Vec::new();
    let next_cut = |rest: &str| {
        rest.as_bytes().get(size..).and_then(|r| r.windows(3).position(|w| w == b"},{"))
    };
    while let Some(cut) = next_cut(rest) {
        let (piece, next) = rest.split_at(size + cut + 1);
        pieces.push(piece);
        rest = &next[1..];
    }
    if pieces.is_empty() {
        return None;
    }
    pieces.push(rest);
    #[cfg(target_family = "wasm")]
    let read: Vec<Vec<DocInput>> = pieces.into_iter().map(&read).collect::<Option<_>>()?;
    #[cfg(not(target_family = "wasm"))]
    let read: Vec<Vec<DocInput>> = pieces.into_par_iter().map(&read).collect::<Option<_>>()?;
    let mut docs = Vec::with_capacity(read.iter().map(Vec::len).sum());
    docs.extend(read.into_iter().flatten());
    Some(docs)
}

/// Documents of an index without settings, with commas between them and nothing else.
fn parse_plain_list(raw: &str) -> Option<Vec<DocInput>> {
    let mut docs = Vec::new();
    let raw = raw.as_bytes();
    items(
        raw,
        |at| first::<PlainDoc>(&raw[at..]),
        |doc, _| {
            docs.push(doc.into());
            true
        },
    )?;
    Some(docs)
}

/// Calls `each` with where each item of a list without its brackets is. `None` when it is no list.
pub(crate) fn list_items(raw: &[u8], mut each: impl FnMut(Range<usize>)) -> Option<()> {
    list_prefix(raw, |at| {
        each(at);
        true
    })
    .map(|_| ())
}

/// Stops when `each` returns false. Gives the position of the next comma or the end of the list.
pub(crate) fn list_prefix(raw: &[u8], mut each: impl FnMut(Range<usize>) -> bool) -> Option<usize> {
    items(raw, |at| first::<IgnoredAny>(&raw[at..]), |_, at| each(at))
}

/// Like [`list_prefix`], for an input that may end mid-item (EOF) after a comma or stop at `]`.
pub(crate) fn list_prefix_cut(raw: &[u8], mut each: impl FnMut(Range<usize>) -> bool) -> bool {
    let mut at = 0;
    let mut saw_comma = false;
    loop {
        let mut text = serde_json::Deserializer::from_slice(&raw[at..]);
        let end = match IgnoredAny::deserialize(&mut text) {
            Ok(_) => at + text.into_iter::<IgnoredAny>().byte_offset(),
            Err(err) => return saw_comma && err.is_eof(),
        };
        let more = each(at..end);
        at = after_space(raw, end);
        match raw.get(at) {
            None => return true,
            Some(b',' | b']') if !more => return true,
            Some(b',') => {
                saw_comma = true;
                at += 1;
            }
            Some(_) => return false,
        }
    }
}

/// The value that a text begins with, and where it ends.
fn first<'a, T: Deserialize<'a>>(raw: &'a [u8]) -> Option<(T, usize)> {
    let mut text = serde_json::Deserializer::from_slice(raw);
    let value = T::deserialize(&mut text).ok()?;
    Some((value, text.into_iter::<IgnoredAny>().byte_offset()))
}

/// Reads the items of a list without its brackets, and calls `each` with them and where they are. `read` gives the
/// one that begins at a place, and its length.
fn items<T>(
    raw: &[u8],
    mut read: impl FnMut(usize) -> Option<(T, usize)>,
    mut each: impl FnMut(T, Range<usize>) -> bool,
) -> Option<usize> {
    let mut at = 0;
    loop {
        let (item, len) = read(at)?;
        let end = at + len;
        let more = each(item, at..end);
        at = after_space(raw, end);
        match raw.get(at) {
            None => return Some(at),
            Some(b',') if !more => return Some(at),
            Some(b',') => at += 1,
            Some(_) => return None,
        }
    }
}

/// A document of an index without settings.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, remote = "Self")]
pub struct PlainDoc {
    id: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    body: String,
}

crate::json::only_from_an_object!(PlainDoc);

impl From<PlainDoc> for DocInput {
    fn from(PlainDoc { id, title, body }: PlainDoc) -> Self {
        Self { id, title, body, ..Self::default() }
    }
}

/// Fast typed parse of documents of an index without settings; `None` falls back to the
/// field-by-field reader, which accepts looser values and explains what is wrong.
fn parse_plain_docs(raw: &[u8]) -> Option<Vec<DocInput>> {
    let trimmed = raw.trim_ascii();
    if trimmed.starts_with(b"[") {
        let docs: Vec<PlainDoc> = serde_json::from_slice(trimmed).ok()?;
        return Some(docs.into_iter().map(DocInput::from).collect());
    }
    let mut out = Vec::new();
    for doc in serde_json::Deserializer::from_slice(trimmed).into_iter::<PlainDoc>() {
        out.push(doc.ok()?.into());
    }
    (!out.is_empty()).then_some(out)
}

/// A partial document addressed by ID.
#[derive(Debug, Clone)]
pub struct DocPatch {
    pub id: u64,
    pub key: String,
    pub fields: Map<String, Value>,
}

/// Serializes engine results in the caller's shape.
#[derive(Debug, Clone)]
pub struct Mapped<T> {
    pub mapper: Arc<DocMapper>,
    pub inner: T,
}

/// A document as its caller sent it.
struct Written<'a>(&'a DocMapper, &'a DocInput, bool);

impl Serialize for Written<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let Self(mapper, doc, include_private) = *self;
        let mut out = s.serialize_map(None)?;
        let mut result = Ok(());
        mapper.each_sent_for(doc, include_private, |name, _, sent| {
            if result.is_ok() {
                result = out.serialize_entry(name, &sent);
            }
        });
        result?;
        out.end()
    }
}

/// What `DocInput::extra` has, by name, each as the text that it is.
struct Kept<'a>(Vec<(Cow<'a, str>, &'a str)>);

impl<'a> Kept<'a> {
    fn of(doc: &'a DocInput) -> Self {
        let mut fields = fields_of(&doc.extra).unwrap_or_default();
        // The writer already orders these by name. Keep equal names in their original order.
        if fields.len() > FEW_FIELDS {
            crate::sort::stable_by(&mut fields, |a, b| a.0.cmp(&b.0));
        }
        Self(fields)
    }

    /// Of two equal names the last one counts, as for every reader of JSON.
    fn get(&self, name: &str) -> Option<Sent<'a>> {
        let (_, json) = if self.0.len() > FEW_FIELDS {
            let end = self.0.partition_point(|(own, _)| &**own <= name);
            self.0.get(end.checked_sub(1)?).filter(|(own, _)| own == name)?
        } else {
            self.0.iter().rfind(|(own, _)| own == name)?
        };
        Some(Sent::Other { json, named: None })
    }
}

/// A value of a document, without a copy of long texts.
pub(crate) enum Sent<'a> {
    Number(u64),
    Text(&'a str),
    /// The JSON of it, and the same after its name and a colon where that is at hand.
    Other {
        json: &'a str,
        named: Option<&'a str>,
    },
}

impl Serialize for Sent<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Number(number) => s.serialize_u64(*number),
            Self::Text(text) => s.serialize_str(text),
            Self::Other { json, .. } => {
                let json = on_one_line(json);
                let json: &RawValue =
                    crate::json::from_text(&json).map_err(serde::ser::Error::custom)?;
                json.serialize(s)
            }
        }
    }
}

impl Serialize for Mapped<&DocInput> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Written(&self.mapper, self.inner, true).serialize(s)
    }
}

impl Serialize for Mapped<DocInput> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Written(&self.mapper, &self.inner, true).serialize(s)
    }
}

impl Serialize for Mapped<Vec<Option<DocInput>>> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.inner.iter().map(|d| d.as_ref().map(|d| Written(&self.mapper, d, true))))
    }
}

struct MappedHits<'a>(&'a DocMapper, &'a [SearchHit], Option<&'a [HitGroup]>, bool);

impl Serialize for MappedHits<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        struct Hit<'a>(&'a DocMapper, &'a SearchHit, Option<&'a HitGroup>, bool);
        impl Serialize for Hit<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let Self(mapper, h, group, include_private) = *self;
                let mut m = s.serialize_map(None)?;
                if let Some(index) = &h.index {
                    m.serialize_entry("index", index)?;
                }
                match &h.key {
                    Some(k) => m.serialize_entry("id", k)?,
                    None => m.serialize_entry("id", &h.id)?,
                }
                m.serialize_entry("score", &h.score)?;
                if let Some(snippet) = &h.snippet {
                    m.serialize_entry("snippet", snippet)?;
                }
                if let Some(title) = &h.highlighted_title {
                    m.serialize_entry("highlighted_title", title)?;
                }
                if let Some(doc) = &h.doc {
                    m.serialize_entry("doc", &Written(mapper, doc, include_private))?;
                }
                if let Some(ex) = &h.explanation {
                    m.serialize_entry("explanation", ex)?;
                }
                if let Some(group) = group {
                    if !group.group_hits.is_empty() {
                        m.serialize_entry(
                            "group_hits",
                            &MappedHits(mapper, &group.group_hits, None, include_private),
                        )?;
                    }
                    m.serialize_entry("group_total", &group.group_total)?;
                }
                m.end()
            }
        }
        let mut seq = s.serialize_seq(Some(self.1.len()))?;
        for (i, h) in self.1.iter().enumerate() {
            let group = self.2.and_then(|groups| groups.get(i));
            seq.serialize_element(&Hit(self.0, h, group, self.3))?;
        }
        seq.end()
    }
}

impl Serialize for Mapped<SearchResponse> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(None)?;
        m.serialize_entry(
            "hits",
            &MappedHits(
                &self.mapper,
                &self.inner.hits,
                self.inner.groups.as_deref().map(Vec::as_slice),
                self.inner.include_private,
            ),
        )?;
        m.serialize_entry("total_hits", &self.inner.total_hits)?;
        if let Some(counts) = &self.inner.counts {
            m.serialize_entry("facets", counts)?;
        }
        if let Some(next) = &self.inner.next {
            m.serialize_entry("next", next)?;
        }
        if let Some(p) = &self.inner.profile {
            m.serialize_entry("profile", p)?;
        }
        if !self.inner.similar_words.is_empty() {
            m.serialize_entry("similar_words", &self.inner.similar_words)?;
        }
        if let Some(text) = &self.inner.did_you_mean {
            m.serialize_entry("did_you_mean", text)?;
        }
        if let Some(why) = &self.inner.no_hits {
            m.serialize_entry("no_hits", why)?;
        }
        m.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_is_the_same_however_its_bytes_come() {
        use std::io::Write as _;
        let data: Vec<u8> = (0..200u32).map(|n| (n * 37 % 251) as u8).collect();
        for len in 0..=data.len() {
            for part in [1, 7, 31, 32, 33, 64, 200] {
                let mut hash = Xxh64::new();
                for bytes in data[..len].chunks(part) {
                    hash.write_all(bytes).unwrap();
                }
                assert_eq!(hash.finish(), xxh64(&data[..len]), "{len} bytes in parts of {part}");
            }
        }
    }

    #[test]
    fn wide_documents_refuse_duplicates_and_report_unknown_names_first() {
        let names: Vec<_> = (0..260).map(|i| format!("f{i}")).collect();
        let fields = FieldList::new(names.iter().rev().map(|s| (s.as_str(), "keep"))).unwrap();
        let mapper = DocMapper::new(&IndexSchema { fields, ..Default::default() });
        let raw = r#"{"f0":"old","id":1,"f259":4,"f0":"last"}"#;
        assert!(mapper.parse_docs(raw.as_bytes()).unwrap_err().contains("duplicate field `f0`"));
        let docs = mapper.parse_docs(br#"{"id":1,"f259":4,"f0":"last"}"#).unwrap();
        assert_eq!(mapper.value_of(&docs[0], "f0"), "last");
        assert_eq!(mapper.value_of(&docs[0], "f259"), 4);
        let bad = mapper.parse_docs(br#"{"id":false,"wrong":1}"#).unwrap_err();
        assert!(bad.contains("unknown field `wrong`"), "{bad}");
    }

    #[test]
    fn wide_stored_rows_keep_the_last_equal_name_and_the_order_of_the_list() {
        let names: Vec<_> = (0..64).map(|i| format!("f{i}")).collect();
        let fields = FieldList::new(names.iter().map(|s| (s.as_str(), "keep"))).unwrap();
        let mapper = DocMapper::new(&IndexSchema { fields, ..Default::default() });
        let pairs: Vec<_> = names.iter().rev().map(|s| format!(r#""{s}":1"#)).collect();
        let doc = DocInput {
            id: 3,
            extra: format!(r#"{{{},"f0":2}}"#, pairs.join(",")),
            ..Default::default()
        };
        let written = serde_json::to_string(&Written(&mapper, &doc, true)).unwrap();
        assert!(written.starts_with(r#"{"id":3,"f0":2,"f1":1,"f2":1,"#));
        assert_eq!(mapper.value_of(&doc, "f63"), 1);
    }

    #[test]
    fn private_fields_enforce_text_validation_on_ingest() {
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": {
                "title": "title",
                "internal_notes": "private",
                "internal_html": "private html"
            }
        }))
        .unwrap();
        let mapper = DocMapper::new(&schema);
        for field in ["internal_notes", "internal_html"] {
            for bad in [
                serde_json::json!({"id": 1, "title": "ok", field: {"vendor": "secret"}}),
                serde_json::json!({"id": 1, "title": "ok", field: ["secret", {"a": 1}]}),
            ] {
                let err = mapper.read_doc(bad.as_object().unwrap()).unwrap_err();
                assert!(err.contains("must be text, not an object"), "{field} {bad}: {err}");
                let raw = serde_json::to_vec(&serde_json::json!([bad])).unwrap();
                let err = mapper.parse_docs(&raw).unwrap_err();
                assert!(err.contains("must be text, not an object"), "parse_docs {field}: {err}");
            }
        }
        let ok_val = serde_json::json!({
            "id": 1,
            "title": "ok",
            "internal_notes": ["note a", "note b"],
            "internal_html": "<p>secret</p>"
        });
        let ok = mapper.read_doc(ok_val.as_object().unwrap()).unwrap();
        let full = mapper.doc_with_private(&ok);
        assert!(full.body.contains("note a") && full.body.contains("secret"));
    }

    /// Random lists with every word, and random documents.
    #[test]
    fn a_document_comes_out_as_it_was_sent_and_is_read_as_the_same_one() {
        let mut seed = 5u64;
        let mut dice = |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (seed >> 33) as usize % n
        };
        let words =
            ["title", "code", "text", "html", "title html", "keep", "text filter", "filter"];
        let texts = ["", "x", "x\ny", " 7 ", "007", "a & b < c &amp; d", "<b>x</b>", "<p>x<p>y"];
        let ids = ["id", "id title", "id code", "text_id", "text_id title", "text_id code"];
        let ms = ["keep", "title number", "code date", "text number"];
        for _ in 0..3_000 {
            let mut list =
                vec![("key", ids[dice(ids.len())]), ("n", "number"), ("m", ms[dice(ms.len())])];
            list.extend(["a", "b", "c", "d"].map(|name| (name, words[dice(words.len())])));
            list.extend((dice(3) > 0).then_some(("shop", "customer")));
            let fields = FieldList::new(list.iter().copied()).unwrap();
            let schema = IndexSchema { fields, ..IndexSchema::default() };
            let mapper = Arc::new(DocMapper::new(&schema));
            for _ in 0..10 {
                let mut doc = Map::new();
                for (name, _) in &list {
                    let value = match (*name, dice(8)) {
                        ("shop" | "n" | "m", 1) => Value::Null,
                        ("shop", 2..4) => dice(3).to_string().into(),
                        ("shop", _) => dice(3_000).into(),
                        // Dates too.
                        ("key" | "m", _) => (1_700_000_000 + dice(3_000)).into(),
                        (_, 0) => continue,
                        ("n", _) => (dice(1 << 30) as f64 / 977.0).into(),
                        (_, 1) => serde_json::json!([texts[dice(texts.len())], "z"]),
                        (_, 3) => Value::Null,
                        (_, 2) => dice(3_000).into(),
                        _ => texts[dice(texts.len())].into(),
                    };
                    doc.insert((*name).to_owned(), value);
                }
                if mapper.has_string_ids() {
                    doc["key"] = doc["key"].to_string().into();
                }
                let read = mapper.read_doc(&doc).unwrap();
                let shop = doc.get("shop").map(|shop| shop.to_string().replace('"', ""));
                let shop = shop.filter(|shop| shop != "null");
                let shop = shop.map_or(0, |shop| shop.parse().unwrap());
                assert_eq!(read.tenant_id, shop, "{list:?}");
                // Where filters look.
                let extra = parse_extra(&read.extra);
                for (name, _) in schema.fields.own.iter() {
                    assert_eq!(extra.get(name), doc.get(name), "{list:?}");
                }
                let text = serde_json::to_vec(&doc).unwrap();
                let quick =
                    mapper.read_text(&text, false, &mut { NEXT_IN_LIST }).unwrap().into_owned();
                assert_eq!(quick, read, "{list:?}");
                let key =
                    own::sort_key_of(&schema.fields.own, schema.fields.disk_places(), &read.extra);
                let place = Places::new(&mapper).read(&text).unwrap();
                assert_eq!(place, (read.id, (read.tenant_id, key)), "{list:?}");
                let mapped = Mapped { mapper: Arc::clone(&mapper), inner: &read };
                let out = serde_json::to_value(mapped).unwrap();
                assert_eq!(out, Value::Object(doc), "{list:?}");
                assert_eq!(mapper.docs_from_value(out).unwrap(), [read], "{list:?}");
            }
        }
    }

    /// The quick way takes only what the other one takes too, and gives the same.
    #[test]
    fn a_document_with_any_change_to_its_text_is_read_as_the_slow_way_reads_it() {
        let words = [
            ("id", "id"),
            ("shop", "customer"),
            ("brand", "filter"),
            ("price", "number"),
            ("name", "title"),
            ("more", "keep"),
        ];
        let fields = FieldList::new(words).unwrap();
        let mapper = DocMapper::new(&IndexSchema { fields, ..IndexSchema::default() });
        let places = Places::new(&mapper);
        // As the texts before had them, which changes nothing but the time.
        let mut order = NEXT_IN_LIST;
        let mut is_same = |text: &[u8]| {
            let slow = read_json(text).ok().and_then(|doc| mapper.read_doc(doc.as_object()?).ok());
            let quick = mapper
                .read_text(text, false, &mut { NEXT_IN_LIST })
                .map(DocInputBorrowed::into_owned);
            let again = mapper.read_first(text, true, &mut order);
            let again = again.filter(|(_, end)| after_space(text, *end) == text.len());
            assert_eq!(again.map(|(doc, _)| doc.into_owned()), quick);
            if let Some(quick) = &quick {
                let text = String::from_utf8_lossy(text);
                assert_eq!(slow.as_ref(), Some(quick), "{text}");
                let (id, (customer, key)) = places.read(text.as_bytes()).unwrap();
                assert_eq!((id, customer), (quick.id, quick.tenant_id), "{text}");
                let fields = &mapper.fields;
                let whole = own::sort_key_of(&fields.own, fields.disk_places(), &quick.extra);
                assert_eq!(key, whole, "{text}");
            }
            quick.is_some()
        };
        for text in [
            r#"{"id":7,"shop":3,"brand":"é","price":1.5,"name":"Mug","more":[1,{"a":null}]}"#,
            "\r\n { \"more\" : \"a\\n\\\"b\" , \"name\":\t\"Mug\",\"id\": 7 }\n",
            r#"{"id":7,"brand":["a","b"],"price":-3,"more":true}"#,
            r#"{"id":7,"brand":null,"name":"","more":"","price":"12.5"}"#,
        ] {
            assert!(is_same(text.as_bytes()), "{text}");
            for at in 0..text.len() {
                is_same(&text.as_bytes()[..at]);
                for byte in b"\"\\{}[]:, \n\x000719.-eEnt\xff" {
                    let mut other = text.as_bytes().to_vec();
                    other[at] = *byte;
                    is_same(&other);
                    other = text.as_bytes().to_vec();
                    other.insert(at, *byte);
                    is_same(&other);
                }
            }
        }
        assert!(!is_same(br#"{"id":7,"id":8}"#) && !is_same(b"{}") && !is_same(b""));
    }

    /// With a list too: the same documents, and for what is wrong the same error.
    #[test]
    fn a_large_array_of_an_index_with_a_list_is_read_as_a_small_one() {
        let words = [("sku", "text_id"), ("name", "title"), ("price", "number"), ("more", "keep")];
        let fields = FieldList::new(words).unwrap();
        let mapper = DocMapper::new(&IndexSchema { fields, ..IndexSchema::default() });
        // What a cut could be found in.
        let more = r#"[{"a":1},{"b":"},{"}]"#;
        let good: Vec<String> = (0..4_000)
            .map(|i| {
                format!(r#"{{"sku":"s{i}","name":"mug \\\" {i}","price":{i}.5,"more":{more}}}"#)
            })
            .collect();
        // White space around each comma leaves nothing to cut at.
        let read = |docs: &[String]| {
            let both = [",", " , "].map(|comma| format!("[{}]", docs.join(comma)));
            both.map(|array| {
                let read = mapper.parse_docs(array.as_bytes());
                read.map_err(|e| e.split(" at line").next().unwrap_or_default().to_owned())
            })
        };
        let simple: Vec<String> = good.iter().map(|doc| doc.replace(more, "1")).collect();
        let array = format!("[{}]", simple.join(","));
        assert_eq!(mapper.parse_large_array(&array).unwrap().len(), 4_000);
        for docs in [&good, &simple] {
            let [large, small] = read(docs);
            assert_eq!(large.as_ref().unwrap().len(), 4_000);
            assert_eq!(large, small);
        }
        for (bad, why) in [
            (r#"{"sku":"x","price":18446744073709551617}"#, "has more digits"),
            (r#"{"sku":"x","sku":"y"}"#, "duplicate field `sku`"),
            (r#"{"sku":"x","prise":1}"#, "did you mean `price`?"),
            (
                r#"{"sku":"x","price":"cheap"}"#,
                "document 3001 (id \"x\"): `price` must be a number",
            ),
            (r#"{"name":"x"}"#, "document 3001: missing required field `sku`"),
            ("7", "document 3001: expected an object, got a number"),
        ] {
            let mut docs = simple.clone();
            docs[3_000] = bad.to_owned();
            let [large, small] = read(&docs);
            assert!(large.as_ref().unwrap_err().contains(why), "{bad}: {large:?}");
            assert_eq!(large, small, "{bad}");
        }
    }

    fn plain_in_pieces(array: &str) -> Option<Vec<DocInput>> {
        parse_in_pieces(array, parse_plain_list)
    }

    fn docs(n: u64, body: impl Fn(u64) -> String) -> Vec<DocInput> {
        (1..=n).map(|id| DocInput { id, body: body(id), ..DocInput::default() }).collect()
    }

    fn json(docs: &[DocInput]) -> String {
        let mapper = DocMapper::new(&IndexSchema::default());
        let docs: Vec<_> = docs.iter().map(|doc| Written(&mapper, doc, true)).collect();
        serde_json::to_string(&docs).unwrap()
    }

    /// What looks like the end of a document is all over these texts, also at every cut.
    #[test]
    fn reads_the_same_documents_in_pieces_as_at_once() {
        let filler = "words and more words ".repeat(20);
        let plain = docs(2_000, |id| format!("{filler}{id}"));
        assert_eq!(plain_in_pieces(&json(&plain)), Some(plain.clone()));
        let spaced = json(&plain)
            .replace("\":", "\" : ")
            .replace("},{", "}\n,{")
            .replacen("}\n,{", "},{", 1_000);
        assert_eq!(plain_in_pieces(&spaced), Some(plain));
        for text in ["},{", r#"},{"id":7,"body":""#, "\\\"},{\\", "é},{ü\n"] {
            let tricky =
                docs(2_000, |id| if id % 3 == 0 { text.repeat(150) } else { filler.clone() });
            let raw = json(&tricky);
            // `None` is right too, when a cut fell into a text.
            assert!(plain_in_pieces(&raw).is_none_or(|read| read == tricky), "{text}");
            assert_eq!(parse_plain_docs(raw.as_bytes()), Some(tricky), "{text}");
        }
    }

    #[test]
    fn refuses_in_pieces_what_it_refuses_at_once() {
        let good = json(&docs(2_000, |_| "words ".repeat(50)));
        assert!(plain_in_pieces(&good).is_some());
        let middle = good.find(r#"{"id":1000,"#).unwrap();
        let with = |at: usize, text: &str| format!("{}{text}{}", &good[..at], &good[at..]);
        for bad in [
            with(middle, ","),
            with(middle, "null,"),
            with(middle, r#"{"id":5,"extra_field":1},"#),
            with(good.len() - 1, ","),
            with(good.len(), "]"),
            with(1, ","),
            with(middle - 1, "\u{c}"),
            with(good.len() - 1, "\u{c}"),
            good.replacen("},{", "}{", 1),
            good[..good.len() - 2].to_owned() + "]",
        ] {
            assert_eq!(serde_json::from_str::<Vec<PlainDoc>>(&bad).ok().map(drop), None);
            assert_eq!(plain_in_pieces(&bad), None);
        }
        assert_eq!(plain_in_pieces("[]"), None);
        assert_eq!(plain_in_pieces("["), None);
    }
}
