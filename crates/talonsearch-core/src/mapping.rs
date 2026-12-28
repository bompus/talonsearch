//! Translates between a caller's documents and the engine's fixed fields.
//!
//! [`DocMapper`] is built from an [`IndexSchema`] and applied wherever JSON or SQL rows enter or
//! leave the engine, so every transport accepts the same field names, IDs and stored extras.

use crate::analyzer::damerau_levenshtein_bounded;
use crate::doc::{missing_tenant, DocInput, FilterSpec, SearchHit, SearchResponse};
use crate::html;
use crate::json::{read_json, read_json_object};
use crate::own::{self, OwnCount, OwnFields, OwnFilter, OwnSort};
use crate::schema::{IdType, IndexSchema, UnknownFields};
use crate::text_query::{BuiltIn, FieldNames};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

pub const MAX_KEY_BYTES: usize = 512;

/// `Number.MAX_SAFE_INTEGER`: JavaScript rounds whole numbers above it.
pub(crate) const MAX_JS_INTEGER: u64 = (1 << 53) - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Id,
    Title,
    Code,
    Body,
    Tenant,
    Category,
    Status,
    Year,
}

const SLOTS: [Slot; 8] = [
    Slot::Id,
    Slot::Tenant,
    Slot::Category,
    Slot::Status,
    Slot::Year,
    Slot::Code,
    Slot::Title,
    Slot::Body,
];

impl Slot {
    const fn name(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Title => "title",
            Self::Code => "code",
            Self::Body => "body",
            Self::Tenant => "tenant_id",
            Self::Category => "category",
            Self::Status => "status",
            Self::Year => "year",
        }
    }

    const fn filterable(self) -> bool {
        matches!(self, Self::Tenant | Self::Category | Self::Status | Self::Year)
    }
}

#[derive(Debug, Clone)]
struct SlotMap {
    slot: Slot,
    sources: Vec<String>,
    mapped: bool,
}

impl SlotMap {
    fn single(&self) -> Option<&str> {
        match self.sources.as_slice() {
            [one] => Some(one),
            _ => None,
        }
    }
}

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
}

/// Filter keys that are not themselves fields.
pub(crate) const FILTER_KEYS: [&str; 7] = [
    "tenant_ids",
    "statuses",
    "exclude_statuses",
    "categories",
    "exclude_categories",
    "year_min",
    "year_max",
];

/// Reads and writes documents, filters and queries in the caller's field names.
#[derive(Debug, Clone)]
pub struct DocMapper {
    plain: bool,
    id_type: IdType,
    unknown: UnknownFields,
    /// Ordered as `SLOTS`.
    slots: Vec<SlotMap>,
    stored: Vec<String>,
    /// Fields that hold HTML.
    html: Vec<String>,
    own: OwnFields,
    /// The caller's numbers come from JavaScript.
    js_numbers: bool,
    /// Made once, as every search of such a program needs it.
    for_javascript: OnceLock<Arc<Self>>,
}

/// XXH64 of `data` with seed 0: a fixed, documented hash, because string IDs are stored under it.
pub fn xxh64(data: &[u8]) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;
    let round =
        |acc: u64, v: u64| acc.wrapping_add(v.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
    let (stripes, rest) = data.as_chunks::<32>();
    let mut h = if data.len() >= 32 {
        let mut v = [P1.wrapping_add(P2), P2, 0, 0u64.wrapping_sub(P1)];
        for stripe in stripes {
            for (acc, lane) in v.iter_mut().zip(stripe.as_chunks::<8>().0) {
                *acc = round(*acc, u64::from_le_bytes(*lane));
            }
        }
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
    h = h.wrapping_add(data.len() as u64);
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
    if v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()) {
        return Ok(0);
    }
    u64_of(v).and_then(|n| u32::try_from(n).ok()).ok_or_else(|| {
        let hint = if v.is_string() && name != "year" {
            "; map text identifiers to `category` or `status` instead"
        } else {
            ""
        };
        format!("`{name}` must be a whole number from 0 to 4294967295, got {v}{hint}")
    })
}

/// The year of an ISO date or timestamp such as `2026-03-01T09:00:00Z`.
pub fn iso_year(v: &Value) -> Option<u32> {
    let b = v.as_str()?.trim().as_bytes();
    (b.len() >= 7
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit))
    .then(|| b[..4].iter().fold(0, |y, d| y * 10 + u32::from(d - b'0')))
}

fn year_of(name: &str, v: &Value) -> Result<u32, String> {
    iso_year(v).map_or_else(
        || u32_of(name, v).map_err(|_| format!("`{name}` must be a year or an ISO date, got {v}")),
        Ok,
    )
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
    serde_json::from_str(extra).ok()
}

fn extra_string(extra: &Map<String, Value>) -> String {
    if extra.is_empty() {
        String::new()
    } else {
        serde_json::to_string(extra).unwrap_or_default()
    }
}

fn join_sources<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    parts.filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n")
}

/// Finds texts for the fields of an exported document that feed joined texts, by trying.
struct Joins<'a> {
    mapper: &'a DocMapper,
    doc: &'a DocInput,
    /// The fields of each joined text, and its lines, all of which end.
    joined: Vec<(&'a [String], &'a str)>,
    /// What each field says so far, as `DocMapper::text` gives it. Empty for one that is not there.
    texts: FxHashMap<&'a str, Cow<'a, str>>,
    /// So many more tries.
    left: u32,
}

impl<'a> Joins<'a> {
    /// Gives a text to each field that has none yet, so that the texts from the join `n` on come out right,
    /// of which the fields from `at` on give `rest`.
    fn solve(&mut self, n: usize, at: usize, rest: &'a str) -> bool {
        let Some(&(fields, _)) = self.joined.get(n) else { return true };
        let Some(name) = fields.get(at).map(String::as_str) else {
            let next = self.joined.get(n + 1).map_or("", |join| join.1);
            return rest.is_empty() && self.solve(n + 1, 0, next);
        };
        if let Some(text) = self.texts.get(name) {
            if text.is_empty() {
                return self.solve(n, at + 1, rest);
            }
            let rest = rest.strip_prefix(&**text).and_then(|rest| rest.strip_prefix('\n'));
            return rest.is_some_and(|rest| self.solve(n, at + 1, rest));
        }
        // As many lines as there are for a text, since the first of several gets those of all, but as few as
        // there are for a number. The last field takes what is left.
        let is_number = self.mapper.numbers_of(self.doc).any(|(of, ..)| of == name);
        let is_last = at + 1 == fields.len();
        let mut end = if is_number && !is_last { 0 } else { rest.len() };
        loop {
            if self.left == 0 {
                return false;
            }
            self.left -= 1;
            let text = rest[..end].strip_suffix('\n').unwrap_or("");
            // No number has so long a text, apart from white space.
            let can_be = !is_number
                || (text.trim().len() < 200
                    && self.mapper.value_for(self.doc, name, text).is_some());
            // A field with an empty text gives no line.
            if can_be && (end == 0 || !text.is_empty()) {
                self.texts.insert(name, Cow::Borrowed(text));
                if self.solve(n, at + 1, &rest[end..]) {
                    return true;
                }
                self.texts.remove(name);
            }
            let next = if is_last {
                None
            } else if is_number {
                rest[end..].find('\n').map(|n| end + n + 1)
            } else {
                end.checked_sub(1).map(|end| rest[..end].rfind('\n').map_or(0, |n| n + 1))
            };
            let Some(next) = next else { return false };
            end = next;
        }
    }
}

impl DocMapper {
    pub fn new(schema: &IndexSchema) -> Self {
        let f = &schema.fields;
        let slots = SLOTS
            .iter()
            .map(|&slot| {
                let src = match slot {
                    Slot::Id => &f.id,
                    Slot::Title => &f.title,
                    Slot::Code => &f.code,
                    Slot::Body => &f.body,
                    Slot::Tenant => &f.tenant_id,
                    Slot::Category => &f.category,
                    Slot::Status => &f.status,
                    Slot::Year => &f.year,
                };
                let mapped = !src.is_empty();
                let sources = if mapped { src.0.clone() } else { vec![slot.name().to_owned()] };
                SlotMap { slot, sources, mapped }
            })
            .collect();
        Self {
            plain: schema.is_plain(),
            id_type: schema.id_type,
            unknown: schema.unknown_fields,
            slots,
            stored: schema.stored.clone(),
            html: schema.html.clone(),
            own: schema.filters.clone(),
            js_numbers: false,
            for_javascript: OnceLock::new(),
        }
    }

    /// The same mapper for input from JavaScript. It refuses a number as an ID when JavaScript may
    /// have rounded it, since two documents could then have the same one. Text is always exact.
    pub fn for_javascript(&self) -> &Arc<Self> {
        let make = || Arc::new(Self { js_numbers: true, ..self.clone() });
        self.for_javascript.get_or_init(make)
    }

    /// `true` when documents already use the engine's own names and need no translation.
    pub const fn is_plain(&self) -> bool {
        self.plain
    }

    /// Whether `name` is one of the fields in `filters`.
    pub fn is_filter(&self, name: &str) -> bool {
        self.own.find(name).is_some()
    }

    /// The different values that a document has in a field in `filters`, as `plain_values` gives them.
    pub fn filter_values(&self, doc: &DocInput, name: &str) -> Vec<Value> {
        self.plain_values(name, parse_extra(&doc.extra).get(name).unwrap_or(&Value::Null))
    }

    /// What a value for a field in `filters` stands for: its different values in order, and every date as
    /// `2026-03-01T09:30:00.000Z`, so that their texts are in the order of time. Nothing for a wrong one.
    pub fn plain_values(&self, name: &str, value: &Value) -> Vec<Value> {
        self.own.find(name).map_or_else(Vec::new, |(_, kind)| own::plain_values(kind, value))
    }

    pub fn has_string_ids(&self) -> bool {
        self.id_type == IdType::String
    }

    fn slot(&self, slot: Slot) -> &SlotMap {
        self.slots.iter().find(|m| m.slot == slot).unwrap_or(&self.slots[0])
    }

    /// Field name callers use for the document ID.
    pub fn id_name(&self) -> &str {
        self.slot(Slot::Id).sources.first().map_or("id", String::as_str)
    }

    /// Every field name a document may carry, without duplicates.
    pub fn known_fields(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        let given = self.slots.iter().flat_map(|m| &m.sources).chain(&self.stored);
        for name in given.map(String::as_str).chain(self.own.iter().map(|(name, _)| name)) {
            if !out.contains(&name) {
                out.push(name);
            }
        }
        out
    }

    /// The names that `@name` in the text of a search can have.
    pub(crate) fn text_fields(&self) -> Vec<&str> {
        let text = |m: &&SlotMap| matches!(m.slot, Slot::Title | Slot::Code | Slot::Body);
        let mut out = Vec::new();
        for m in self.slots.iter().filter(text) {
            out.push(m.slot.name());
            out.extend(m.sources.iter().map(String::as_str).filter(|s| *s != m.slot.name()));
        }
        out
    }

    /// Fields to read from a table: `(name, required)`. Names the schema mentions are required;
    /// engine names it leaves out are read only when the table has them.
    pub fn source_columns(&self) -> Vec<(String, bool)> {
        let mut out: Vec<(String, bool)> = Vec::new();
        let mentioned = self
            .slots
            .iter()
            .flat_map(|m| m.sources.iter().map(|s| (s, m.mapped || m.slot == Slot::Id)))
            .map(|(s, required)| (s.as_str(), required))
            .chain(self.stored.iter().map(|s| (s.as_str(), true)))
            .chain(self.own.iter().map(|(s, _)| (s, true)));
        for (name, required) in mentioned {
            match out.iter_mut().find(|(n, _)| n == name) {
                Some(have) => have.1 |= required,
                None => out.push((name.to_owned(), required)),
            }
        }
        out
    }

    fn check_known(&self, doc: &Map<String, Value>) -> Result<(), String> {
        if self.unknown != UnknownFields::Error {
            return Ok(());
        }
        let known = self.known_fields();
        let Some(bad) = doc.keys().find(|k| !known.contains(&k.as_str())) else {
            return Ok(());
        };
        let hint = closest(bad, known.iter().copied()).map_or_else(
            || {
                format!(
                    "; this index accepts {}. Map it in `fields`, list it in `stored` or `filters`, or set `unknown_fields` to \"ignore\" or \"store\"",
                    known.join(", ")
                )
            },
            |c| format!("; did you mean `{c}`?"),
        );
        Err(format!("unknown field `{bad}`{hint}"))
    }

    /// Resolves an ID value to the engine's `u64` and, for string IDs, the caller's key.
    pub fn parse_id(&self, v: &Value) -> Result<(u64, String), String> {
        let name = self.id_name();
        #[expect(clippy::cast_precision_loss, reason = "2^53 - 1 is exact as f64")]
        if self.js_numbers && v.as_f64().is_some_and(|n| n.abs() > MAX_JS_INTEGER as f64) {
            return Err(format!(
                "`{name}` {v} is beyond {MAX_JS_INTEGER}, so JavaScript may have rounded it; use text IDs (`\"id_type\": \"string\"`) and send them as strings"
            ));
        }
        if self.has_string_ids() {
            let key = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                other => return Err(format!("`{name}` must be a string, not {}", kind_of(other))),
            };
            if key.is_empty() || key.len() > MAX_KEY_BYTES {
                return Err(format!("`{name}` must be 1 to {MAX_KEY_BYTES} bytes long"));
            }
            return Ok((xxh64(key.as_bytes()), key));
        }
        u64_of(v).map(|id| (id, String::new())).ok_or_else(|| {
            let hint = if v.is_string() {
                "; create the index with `id_type: \"string\"` to use text IDs"
            } else {
                ""
            };
            format!("`{name}` must be a non-negative whole number, got {v}{hint}")
        })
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

    fn text(&self, name: &str, v: &Value) -> Result<String, String> {
        text_of(name, v, self.html.iter().any(|h| h == name))
    }

    fn set_slot(
        &self,
        doc: &mut DocInput,
        slot: Slot,
        name: &str,
        v: &Value,
    ) -> Result<(), String> {
        match slot {
            Slot::Id => {}
            Slot::Tenant => doc.tenant_id = u32_of(name, v)?,
            Slot::Year => doc.year = year_of(name, v)?,
            Slot::Category => doc.category = text_of(name, v, false)?,
            Slot::Status => doc.status = text_of(name, v, false)?,
            Slot::Code => doc.code = self.text(name, v)?,
            Slot::Title => doc.title = self.text(name, v)?,
            Slot::Body => doc.body = self.text(name, v)?,
        }
        Ok(())
    }

    fn set_joined(doc: &mut DocInput, slot: Slot, text: String) {
        match slot {
            Slot::Title => doc.title = text,
            Slot::Code => doc.code = text,
            _ => doc.body = text,
        }
    }

    /// `true` when `name` is returned from the stored extras rather than an engine field.
    fn keeps(&self, name: &str) -> bool {
        self.stored.iter().any(|s| s == name)
            || self.own.find(name).is_some()
            || (self.unknown == UnknownFields::Store
                && !self.slots.iter().any(|m| m.sources.iter().any(|s| s == name)))
    }

    /// Checks the values of own fields that a document or a part of one has.
    fn check_own(&self, doc: &Map<String, Value>) -> Result<(), String> {
        self.own.iter().try_for_each(|(name, kind)| {
            doc.get(name).map_or(Ok(()), |v| own::check(name, kind, v, self.js_numbers))
        })
    }

    /// Converts one caller document.
    pub fn read_doc(&self, src: &Map<String, Value>) -> Result<DocInput, String> {
        self.check_known(src)?;
        self.check_own(src)?;
        let id_name = self.id_name();
        let id_val =
            src.get(id_name).ok_or_else(|| format!("missing required field `{id_name}`"))?;
        let (id, key) = self.parse_id(id_val)?;
        let mut doc = DocInput { id, key, ..DocInput::default() };
        let mut extra: Map<String, Value> = src
            .iter()
            .filter(|(k, _)| self.keeps(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for m in &self.slots {
            if let Some(name) = m.single() {
                if let Some(v) = src.get(name) {
                    self.set_slot(&mut doc, m.slot, name, v)?;
                    if m.slot == Slot::Year && !self.plain && iso_year(v).is_some() {
                        extra.insert(name.to_owned(), v.clone());
                    }
                }
            } else {
                let parts: Vec<String> = m
                    .sources
                    .iter()
                    .filter_map(|s| src.get(s).map(|v| self.text(s, v)))
                    .collect::<Result<_, _>>()?;
                Self::set_joined(&mut doc, m.slot, join_sources(parts.iter().map(String::as_str)));
            }
        }
        doc.extra = extra_string(&extra);
        Ok(doc)
    }

    /// Applies a partial document to `doc`. Only the fields present in `patch` change.
    pub fn apply_patch(
        &self,
        doc: &mut DocInput,
        patch: &Map<String, Value>,
    ) -> Result<(), String> {
        self.check_known(patch)?;
        self.check_own(patch)?;
        let mut extra = try_parse_extra(&doc.extra)
            .ok_or("its stored fields cannot be read, so an update would lose them; send the whole document")?;
        for (k, v) in patch {
            if self.keeps(k) {
                extra.insert(k.clone(), v.clone());
            }
        }
        for m in &self.slots {
            if m.slot == Slot::Id {
                continue;
            }
            if let Some(name) = m.single() {
                if let Some(v) = patch.get(name) {
                    self.set_slot(doc, m.slot, name, v)?;
                    if m.slot == Slot::Year {
                        if !self.plain && iso_year(v).is_some() {
                            extra.insert(name.to_owned(), v.clone());
                        } else if !self.keeps(name) {
                            extra.remove(name);
                        }
                    }
                }
                continue;
            }
            let touched: Vec<&str> =
                m.sources.iter().map(String::as_str).filter(|s| patch.contains_key(*s)).collect();
            if touched.is_empty() {
                continue;
            }
            let mut parts = Vec::with_capacity(m.sources.len());
            for s in &m.sources {
                let v = patch.get(s).or_else(|| extra.get(s)).ok_or_else(|| {
                    format!(
                        "updating `{}` also needs `{s}`, because both feed `{}`; send both, or add `{s}` to `stored`",
                        touched[0],
                        m.slot.name()
                    )
                });
                // A source listed in `stored` but absent from the document was never set.
                match v {
                    Ok(v) => parts.push(self.text(s, v)?),
                    Err(_) if self.keeps(s) => {}
                    Err(e) => return Err(e),
                }
            }
            Self::set_joined(doc, m.slot, join_sources(parts.iter().map(String::as_str)));
        }
        doc.extra = extra_string(&extra);
        Ok(())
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
    pub fn parse_large_array(&self, array: &[u8]) -> Option<Vec<DocInput>> {
        let exact = |d: &DocInput| !self.js_numbers || d.id <= MAX_JS_INTEGER;
        self.plain.then(|| parse_in_pieces(array))?.filter(|docs| docs.iter().all(exact))
    }

    /// Parses a JSON object, JSON array or NDJSON payload of documents.
    pub fn parse_docs(&self, raw: &[u8]) -> Result<Vec<DocInput>, String> {
        if self.plain {
            let exact = |d: &DocInput| !self.js_numbers || d.id <= MAX_JS_INTEGER;
            if let Some(docs) = parse_plain_docs(raw).filter(|docs| docs.iter().all(exact)) {
                return Ok(docs);
            }
        }
        let read =
            |(label, m): &LabeledDoc| self.read_doc(m).map_err(|e| self.locate(label, m, &e));
        let items = Self::split_payload(raw)?;
        if items.len() >= 256 {
            items.par_iter().map(read).collect()
        } else {
            items.iter().map(read).collect()
        }
    }

    /// Appends the documents of one NDJSON line to `out`. Any line but a single valid object goes
    /// through `parse_docs`, which takes arrays and explains what is wrong.
    pub(crate) fn parse_line(&self, line: &str, out: &mut Vec<DocInput>) -> Result<(), String> {
        if let Some(doc) =
            read_json_object(line.as_bytes()).ok().and_then(|m| self.read_doc(&m).ok())
        {
            out.push(doc);
        } else {
            out.append(&mut self.parse_docs(line.as_bytes())?);
        }
        Ok(())
    }

    /// Converts already-parsed JSON (one document or an array) into documents.
    pub fn docs_from_value(&self, v: Value) -> Result<Vec<DocInput>, String> {
        let items = match v {
            Value::Array(a) => a,
            one => vec![one],
        };
        items
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let label = format!("document {}", i + 1);
                let Value::Object(m) = v else {
                    return Err(format!("{label}: expected an object, got {}", kind_of(v)));
                };
                self.read_doc(m).map_err(|e| self.locate(&label, m, &e))
            })
            .collect()
    }

    /// Fields to change in a document. Their values are checked here, because only this mapper knows
    /// whether they come from JavaScript.
    pub fn patch(
        &self,
        (id, key): (u64, String),
        fields: Map<String, Value>,
    ) -> Result<DocPatch, String> {
        self.check_own(&fields)?;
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
        let m: Map<String, Value> = cols
            .zip(vals)
            .map(|(c, v)| (c.to_owned(), v.map_or(Value::Null, |s| Value::String(s.to_owned()))))
            .collect();
        self.read_doc(&m).map_err(|e| self.locate("row", &m, &e))
    }

    /// Writes a document in the caller's shape.
    pub(crate) fn write_doc(&self, doc: &DocInput) -> Map<String, Value> {
        let mut out = Map::new();
        let extra = parse_extra(&doc.extra);
        let id = if self.has_string_ids() { Value::from(doc.key.clone()) } else { doc.id.into() };
        out.insert(self.id_name().to_owned(), id);
        for m in &self.slots {
            let v: Value = match m.slot {
                Slot::Id => continue,
                Slot::Tenant => doc.tenant_id.into(),
                Slot::Year if doc.year == 0 && !self.plain => Value::Null,
                Slot::Year => doc.year.into(),
                Slot::Category => doc.category.clone().into(),
                Slot::Status => doc.status.clone().into(),
                Slot::Code => doc.code.clone().into(),
                Slot::Title => doc.title.clone().into(),
                Slot::Body => doc.body.clone().into(),
            };
            if !m.mapped && !self.plain && (v == 0 || v == "" || v.is_null()) {
                continue;
            }
            if let Some(name) = m.single() {
                out.entry(name.to_owned()).or_insert(v);
            } else if !m.sources.iter().all(|s| self.keeps(s)) {
                out.insert(m.slot.name().to_owned(), v);
            }
        }
        out.extend(extra);
        out
    }

    /// The fields that numbers of `doc` come from, with the slot and the number.
    fn numbers_of(&self, doc: &DocInput) -> impl Iterator<Item = (&str, Slot, u64)> {
        let id = (!self.has_string_ids()).then_some((Slot::Id, doc.id));
        let others = [(Slot::Tenant, doc.tenant_id.into()), (Slot::Year, doc.year.into())];
        id.into_iter()
            .chain(others)
            .filter_map(|(slot, n)| self.slot(slot).single().map(|name| (name, slot, n)))
    }

    /// What the field `name` can have, so that `text` gives `text` and its numbers are those of `doc`. An
    /// empty text stands for no field.
    fn value_for(&self, doc: &DocInput, name: &str, text: &str) -> Option<Value> {
        let is_html = !text.is_empty() && self.html.iter().any(|h| h == name);
        let raw = if is_html { html::from_text(text) } else { text.to_owned() };
        self.raw_value_for(doc, name, raw)
    }

    fn raw_value_for(&self, doc: &DocInput, name: &str, raw: String) -> Option<Value> {
        let mut numbers = self.numbers_of(doc).filter(|(of, ..)| *of == name).peekable();
        if numbers.peek().is_none() {
            return Some(raw.into());
        }
        // Longer than any number, apart from white space.
        if raw.trim().len() > 40 {
            return None;
        }
        let numbers: Vec<(Slot, u64)> = numbers.map(|(_, slot, n)| (slot, n)).collect();
        let is_right = |value: &Value| {
            numbers.iter().all(|&(slot, n)| match slot {
                Slot::Id => self.parse_id(value).is_ok_and(|(id, _)| id == n),
                Slot::Tenant => u32_of(name, value).is_ok_and(|of| u64::from(of) == n),
                // The text of a date would have been stored.
                _ => {
                    iso_year(value).is_none()
                        && year_of(name, value).is_ok_and(|of| u64::from(of) == n)
                }
            })
        };
        // Such as 7.0, which is a number only without quotes.
        let number = serde_json::from_str::<serde_json::Number>(&raw).ok();
        let is_written_so = |number: &serde_json::Number| {
            let text = number.to_string();
            text == raw
        };
        let number = number.filter(is_written_so).map(Value::Number);
        [Some(Value::from(raw)), number].into_iter().flatten().find(is_right)
    }

    /// The document as `read_doc` takes it to make the same one. `write_doc` can have fields in it that
    /// a document must not have, such as `body` where several fields feed it. Also says whether it makes the
    /// same one, which it cannot when the fields of `doc` contradict each other.
    pub(crate) fn export_doc(&self, doc: &DocInput) -> Result<(Map<String, Value>, bool), String> {
        let mut out: Map<String, Value> = if doc.extra.is_empty() {
            Map::new()
        } else {
            serde_json::from_str(&doc.extra).map_err(|e| e.to_string())?
        };
        // Those before it are as they came, and the others as `html` shows them.
        let alone = [
            (Slot::Id, if self.has_string_ids() { &doc.key } else { "" }),
            (Slot::Category, &doc.category),
            (Slot::Status, &doc.status),
            (Slot::Title, &doc.title),
            (Slot::Code, &doc.code),
            (Slot::Body, &doc.body),
        ];
        for (slot, text) in alone {
            let Some(name) = self.slot(slot).single() else { continue };
            // Leaving it out says the same.
            if text.is_empty() || out.contains_key(name) {
                continue;
            }
            let value = if matches!(slot, Slot::Id | Slot::Category | Slot::Status) {
                self.raw_value_for(doc, name, text.to_owned())
            } else {
                self.value_for(doc, name, text)
            };
            out.insert(name.to_owned(), value.unwrap_or_else(|| text.to_owned().into()));
        }
        let is_joined = self.slots.iter().any(|m| m.sources.len() > 1);
        if is_joined {
            self.export_joined(doc, &mut out)?;
        }
        for (name, slot, n) in self.numbers_of(doc) {
            if n > 0 || slot == Slot::Id {
                out.entry(name).or_insert_with(|| n.into());
            }
        }
        // Where each field feeds one thing, nothing can contradict.
        let feeds_one = |m: &SlotMap| {
            m.single().is_some_and(|name| {
                !self.slots.iter().any(|of| of.slot != m.slot && of.sources[0] == name)
            })
        };
        let is_same = (!is_joined && self.slots.iter().all(feeds_one))
            || self.read_doc(&out).is_ok_and(|read| {
                // A program can have left out what is stored of a field that is searched too.
                read == DocInput { extra: read.extra.clone(), ..doc.clone() }
            });
        Ok((out, is_same))
    }

    /// Adds the fields that only joined texts still have.
    fn export_joined(&self, doc: &DocInput, out: &mut Map<String, Value>) -> Result<(), String> {
        let lines: Vec<(&SlotMap, String)> = self
            .slots
            .iter()
            .filter(|m| m.sources.len() > 1)
            .map(|m| {
                let text = match m.slot {
                    Slot::Title => &doc.title,
                    Slot::Code => &doc.code,
                    _ => &doc.body,
                };
                (m, if text.is_empty() { String::new() } else { format!("{text}\n") })
            })
            .collect();
        let mut texts = FxHashMap::default();
        for name in lines.iter().flat_map(|(m, _)| &m.sources) {
            if let Some(value) = out.get(name) {
                texts.insert(name.as_str(), Cow::Owned(self.text(name, value)?));
            } else if self.keeps(name) || self.is_text_alone(name) {
                texts.insert(name, Cow::Borrowed(""));
            }
        }
        let known = texts.len();
        let joined: Vec<(&[String], &str)> =
            lines.iter().map(|(m, lines)| (&m.sources[..], lines.as_str())).collect();
        let first = joined.first().map_or("", |join| join.1);
        let mut joins = Joins { mapper: self, doc, joined, texts, left: 200_000 };
        if !joins.solve(0, 0, first) {
            // Then some text is there twice, and as little as possible is lost.
            debug_assert_eq!(joins.texts.len(), known);
            for (m, lines) in &lines {
                let is_open = |name: &&String| !joins.texts.contains_key(name.as_str());
                if let Some(name) = m.sources.iter().find(is_open) {
                    joins.texts.insert(name, lines.strip_suffix('\n').unwrap_or("").into());
                }
            }
        }
        for (name, text) in joins.texts {
            if !text.is_empty() && !out.contains_key(name) {
                if let Some(value) = self.value_for(doc, name, &text) {
                    out.insert(name.to_owned(), value);
                }
            }
        }
        Ok(())
    }

    /// Whether a text of its own comes from the field `name`.
    fn is_text_alone(&self, name: &str) -> bool {
        let is_number = |slot| match slot {
            Slot::Id => !self.has_string_ids(),
            Slot::Tenant | Slot::Year => true,
            _ => false,
        };
        self.slots.iter().any(|m| !is_number(m.slot) && m.single() == Some(name))
    }

    /// Translates a caller filter into a [`FilterSpec`].
    ///
    /// Engine keys (`tenant_ids`, `year_min`, ...) pass through. Any filterable field name also
    /// takes a value, an array of values, `{"not": ...}`, or `{"min": .., "max": ..}` for years.
    /// The fields in `filters` also take `{"all": [..]}` and `{"exists": true}`, and numbers and
    /// dates `min` and `max`.
    pub fn read_filter(&self, v: Value) -> Result<FilterSpec, String> {
        let Value::Object(src) = v else {
            return Err(format!(
                "`filter` must be an object, not {}; leave it out for all documents",
                kind_of(&v)
            ));
        };
        let (mut out, mut own) = (Map::new(), Vec::new());
        for (k, v) in src {
            self.filter_entry(&mut out, &mut own, &k, v)?;
        }
        let built_in = serde_json::from_value(Value::Object(out));
        let built_in: FilterSpec = built_in.map_err(|e| format!("invalid filter: {e}"))?;
        Ok(FilterSpec { own: own.into(), ..built_in })
    }

    /// The field that the filter key `k` stands for. An engine key wins only when the caller has not
    /// given that name to a field.
    fn filter_slot(&self, k: &str) -> Option<&SlotMap> {
        let mut slots = self.slots.iter().filter(|m| m.slot.filterable());
        slots
            .clone()
            .find(|m| m.sources[0] == k && m.slot.name() == k)
            .or_else(|| slots.clone().find(|m| m.sources[0] == k))
            .or_else(|| slots.find(|m| m.slot.name() == k))
    }

    /// Whether the caller has a field of their own called `name` that a filter can ask for.
    pub fn has_filter(&self, name: &str) -> bool {
        let is_built_in = |m: &SlotMap| m.slot.filterable() && m.sources[0] == name;
        self.is_filter(name) || (!self.plain && self.slots.iter().any(is_built_in))
    }

    /// Whether the filter key `k` says which tenant to search.
    pub fn is_tenant_filter(&self, k: &str) -> bool {
        self.filter_slot(k).map_or(k == "tenant_ids", |m| m.slot == Slot::Tenant)
    }

    /// Conditions on own fields go to `own`, the others to `out`.
    fn filter_entry(
        &self,
        out: &mut Map<String, Value>,
        own: &mut Vec<OwnFilter>,
        k: &str,
        v: Value,
    ) -> Result<(), String> {
        // A blank tenant or year would read as 0, which is a real tenant and no year limit at all.
        let blank = |v: &Value| match v {
            _ if self.is_tenant_filter(k)
                && (v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty())) =>
            {
                Err(missing_tenant(k))
            }
            Value::Null => Err(format!("filter `{k}` cannot be null")),
            Value::String(s) if s.trim().is_empty() => {
                Err(format!("filter `{k}` needs a number, got an empty string"))
            }
            _ => Ok(()),
        };
        let mut put = |key: &str, v: Value| match out.insert(key.to_owned(), v) {
            Some(_) => Err(format!("filter sets `{key}` twice (once through `{k}`)")),
            None => Ok(()),
        };
        if let Some(found) = own::read_filter(&self.own, k, &v, self.js_numbers) {
            own.append(&mut found?);
            return Ok(());
        }
        let Some(m) = self.filter_slot(k) else {
            if FILTER_KEYS.contains(&k) {
                // Query strings and loosely typed callers send numbers as text.
                let v = match (k, v) {
                    (_, Value::Null) => return blank(&Value::Null),
                    ("year_min" | "year_max", v) => {
                        blank(&v)?;
                        year_of(k, &v)?.into()
                    }
                    ("tenant_ids", Value::Array(a)) => a
                        .iter()
                        .map(|t| blank(t).and_then(|()| u32_of(k, t)))
                        .collect::<Result<Vec<_>, _>>()?
                        .into(),
                    ("tenant_ids", v) => {
                        blank(&v)?;
                        v
                    }
                    (_, v) => v,
                };
                return put(k, v);
            }
            let names: Vec<&str> = self
                .slots
                .iter()
                .filter(|m| m.slot.filterable())
                .map(|m| m.sources[0].as_str())
                .chain(self.own.iter().map(|(name, _)| name))
                .collect();
            let known = self.known_fields();
            return Err(if known.contains(&k) {
                format!("cannot filter on `{k}`; filterable fields are {}", names.join(", "))
            } else {
                let hint = closest(k, names.iter().copied().chain(FILTER_KEYS))
                    .map_or_else(|| ".".to_owned(), |c| format!("; did you mean `{c}`?"));
                format!(
                    "unknown filter field `{k}`{hint} Filterable fields are {}",
                    names.join(", ")
                )
            });
        };
        let slot = m.slot;
        let one = |v: &Value| -> Result<Value, String> {
            match slot {
                Slot::Tenant => blank(v).and_then(|()| u32_of(k, v)).map(Value::from),
                Slot::Year => blank(v).and_then(|()| year_of(k, v)).map(Value::from),
                _ if v.is_null() => Err(format!("filter `{k}` cannot be null")),
                _ => text_of(k, v, false).map(Value::from),
            }
        };
        let many = |v: &Value| -> Result<Value, String> {
            match v {
                Value::Array(a) => {
                    a.iter().map(one).collect::<Result<Vec<_>, _>>().map(Value::from)
                }
                single => Ok(Value::from(vec![one(single)?])),
            }
        };
        match (slot, v) {
            (Slot::Year, Value::Object(range)) => {
                if range.is_empty() {
                    return Err(format!("filter `{k}` needs `min` or `max`"));
                }
                for (rk, rv) in range {
                    let key = match rk.as_str() {
                        "min" => "year_min",
                        "max" => "year_max",
                        _ => return Err(format!("filter `{k}` takes `min` and `max`, not `{rk}`")),
                    };
                    put(key, one(&rv)?)?;
                }
                Ok(())
            }
            (Slot::Year, Value::Array(_)) => {
                Err(format!("filter `{k}` takes one year or {{\"min\", \"max\"}}, not an array"))
            }
            (Slot::Year, v) => {
                let y = one(&v)?;
                put("year_min", y.clone())?;
                put("year_max", y)
            }
            (Slot::Status | Slot::Category, Value::Object(mut o)) => {
                let key =
                    if slot == Slot::Status { "exclude_statuses" } else { "exclude_categories" };
                match (o.remove("not"), o.is_empty()) {
                    (Some(v), true) => put(key, many(&v)?),
                    _ => Err(format!("filter `{k}` takes a value, an array or {{\"not\": ...}}")),
                }
            }
            (_, Value::Object(_)) => Err(format!("filter `{k}` takes a value or an array")),
            (_, v @ Value::Array(_)) => {
                let key = match slot {
                    Slot::Tenant => "tenant_ids",
                    Slot::Status => "statuses",
                    _ => "categories",
                };
                put(key, many(&v)?)
            }
            (_, v) => put(slot.name(), one(&v)?),
        }
    }

    /// Reads the facets that a caller asks for: `["brand", { "field": "price", "buckets": [10, 50] }]`.
    pub fn read_facets(&self, given: &Value) -> Result<Vec<OwnCount>, String> {
        own::read_counts(&self.own, given, self.js_numbers)
    }

    /// Reads the order that a caller asks for: `["price", "-created_at"]`.
    pub fn read_sort(&self, given: &Value) -> Result<Vec<OwnSort>, String> {
        own::read_sort(&self.own, self.id_name(), given)
    }

    /// Reads `sort` and `after`.
    fn rewrite_sort(&self, req: &mut Map<String, Value>) -> Result<(), String> {
        let mut sorts = Vec::new();
        if let Some(given) = req.remove("sort").filter(|given| !given.is_null()) {
            if req.get("sort_by").is_some_and(|by| !by.is_null()) {
                return Err("a search takes `sort` or `sort_by`, not both".to_owned());
            }
            sorts = self.read_sort(&given)?;
            req.insert("sort".to_owned(), own::inner::to_value(&sorts)?);
        }
        let Some(after) = req.remove("after").filter(|after| !after.is_null()) else {
            return Ok(());
        };
        if req.get("offset").and_then(Value::as_u64).is_some_and(|offset| offset > 0) {
            return Err("a search takes `after` or `offset`, not both".to_owned());
        }
        let id = |v: &Value| self.parse_id(v).map(|(id, _)| id);
        let after = own::read_after(&sorts, &after, self.js_numbers, id)?;
        req.insert("after".to_owned(), own::inner::to_value(&after)?);
        Ok(())
    }

    /// As every way to search does, for a request without a text.
    #[cfg(test)]
    pub(crate) fn read_search(&self, mut req: Value) -> crate::doc::ParsedSearchRequest {
        req["query"] = "x".into();
        self.rewrite_search(&mut req).unwrap();
        serde_json::from_value(req).unwrap()
    }

    /// Rewrites a JSON search request in place: `filter`, `facets`, `sort`, `after` and `field_weights`.
    pub fn rewrite_search(&self, req: &mut Value) -> Result<(), String> {
        let Value::Object(o) = req else {
            return Ok(());
        };
        if let Some(f) = o.get_mut("filter").filter(|f| !f.is_null()) {
            let spec = self.read_filter(f.take())?;
            *f = serde_json::to_value(spec).map_err(|e| e.to_string())?;
        }
        if let Some(facets) = o.remove("facets").filter(|facets| !facets.is_null()) {
            o.insert("facets".to_owned(), own::inner::to_value(&self.read_facets(&facets)?)?);
        }
        self.rewrite_sort(o)?;
        if let Some(Value::Object(w)) = o.get_mut("field_weights") {
            let mut out = Map::new();
            for (k, v) in std::mem::take(w) {
                let name = self
                    .slots
                    .iter()
                    .filter(|m| matches!(m.slot, Slot::Title | Slot::Code | Slot::Body))
                    .find(|m| m.sources.contains(&k))
                    .map_or(k.as_str(), |m| m.slot.name());
                if out.insert(name.to_owned(), v).is_some() {
                    return Err(format!("field_weights sets `{name}` twice (once through `{k}`)"));
                }
            }
            *w = out;
        }
        Ok(())
    }
}

impl FieldNames for DocMapper {
    fn find(&self, name: &str) -> Option<[bool; 3]> {
        let own = [Slot::Title, Slot::Code, Slot::Body].map(|slot| {
            let is_named =
                |m: &SlotMap| m.slot.name() == name || m.sources.iter().any(|s| s == name);
            self.slots.iter().any(|m| m.slot == slot && is_named(m))
        });
        if own.contains(&true) {
            Some(own)
        } else {
            BuiltIn.find(name)
        }
    }

    fn all(&self) -> Vec<&str> {
        self.text_fields()
    }
}

/// Bytes of JSON that are worth a thread.
const PIECE_BYTES: usize = 32 * 1024;

/// Reads a large array of documents on several threads. It is cut where one document seems to end
/// and the next to begin, which can also be inside a text. Such a cut leaves the piece before it
/// unfinished, so when every piece is whole documents, every cut was right. `None` otherwise.
fn parse_in_pieces(array: &[u8]) -> Option<Vec<DocInput>> {
    let mut rest = array.strip_prefix(b"[")?.strip_suffix(b"]")?;
    let size = PIECE_BYTES.max(rest.len() / (2 * crate::default_threads()));
    let mut pieces = Vec::new();
    while let Some(cut) = rest.get(size..).and_then(|r| r.windows(3).position(|w| w == b"},{")) {
        let (piece, next) = rest.split_at(size + cut + 1);
        pieces.push(piece);
        rest = &next[1..];
    }
    if pieces.is_empty() {
        return None;
    }
    pieces.push(rest);
    let read: Vec<Vec<DocInput>> = pieces.into_par_iter().map(parse_list).collect::<Option<_>>()?;
    let mut docs = Vec::with_capacity(read.iter().map(Vec::len).sum());
    docs.extend(read.into_iter().flatten());
    Some(docs)
}

/// Documents with commas between them, and nothing else.
fn parse_list(mut raw: &[u8]) -> Option<Vec<DocInput>> {
    let mut docs = Vec::new();
    loop {
        let mut values = serde_json::Deserializer::from_slice(raw).into_iter::<DocInput>();
        docs.push(values.next()?.ok()?);
        raw = &raw[values.byte_offset()..];
        // What JSON calls white space, which is less than `trim_ascii_start` takes.
        while let [b' ' | b'\n' | b'\t' | b'\r', after @ ..] = raw {
            raw = after;
        }
        if raw.is_empty() {
            return Some(docs);
        }
        raw = raw.strip_prefix(b",")?;
    }
}

/// Fast typed parse for payloads that already use the engine's names; `None` falls back to the
/// field-by-field reader, which accepts looser values and explains what is wrong.
fn parse_plain_docs(raw: &[u8]) -> Option<Vec<DocInput>> {
    let trimmed = raw.trim_ascii();
    if trimmed.starts_with(b"[") {
        if let Some(docs) = parse_in_pieces(trimmed) {
            return Some(docs);
        }
        return serde_json::from_slice(trimmed).ok();
    }
    let mut out = Vec::new();
    for doc in serde_json::Deserializer::from_slice(trimmed).into_iter::<DocInput>() {
        out.push(doc.ok()?);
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

impl Serialize for Mapped<&DocInput> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.mapper.plain {
            self.inner.serialize(s)
        } else {
            self.mapper.write_doc(self.inner).serialize(s)
        }
    }
}

impl Serialize for Mapped<DocInput> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Mapped { mapper: Arc::clone(&self.mapper), inner: &self.inner }.serialize(s)
    }
}

impl Serialize for Mapped<Vec<Option<DocInput>>> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.mapper.plain {
            return self.inner.serialize(s);
        }
        s.collect_seq(self.inner.iter().map(|d| d.as_ref().map(|d| self.mapper.write_doc(d))))
    }
}

struct MappedHits<'a>(&'a DocMapper, &'a [SearchHit]);

impl Serialize for MappedHits<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        struct Hit<'a>(&'a DocMapper, &'a SearchHit);
        impl Serialize for Hit<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let Self(mapper, h) = self;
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
                    m.serialize_entry("doc", &mapper.write_doc(doc))?;
                }
                if let Some(ex) = &h.explanation {
                    m.serialize_entry("explanation", ex)?;
                }
                m.end()
            }
        }
        let mut seq = s.serialize_seq(Some(self.1.len()))?;
        for h in self.1 {
            seq.serialize_element(&Hit(self.0, h))?;
        }
        seq.end()
    }
}

impl Serialize for Mapped<SearchResponse> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.mapper.plain {
            return self.inner.serialize(s);
        }
        let mut m = s.serialize_map(None)?;
        m.serialize_entry("hits", &MappedHits(&self.mapper, &self.inner.hits))?;
        m.serialize_entry("total_hits", &self.inner.total_hits)?;
        if let Some(f) = &self.inner.facets {
            m.serialize_entry("facets", f)?;
        }
        if let Some(counts) = &self.inner.counts {
            m.serialize_entry("counts", counts)?;
        }
        if let Some(next) = &self.inner.next {
            m.serialize_entry("next", next)?;
        }
        if let Some(p) = &self.inner.profile {
            m.serialize_entry("profile", p)?;
        }
        if !self.inner.corrected.is_empty() {
            m.serialize_entry("corrected", &self.inner.corrected)?;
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

    /// Reads `doc` as a schema with `fields` does, exports it and reads that.
    fn out_and_in(schema: &IndexSchema, doc: &Map<String, Value>) -> Option<(DocInput, DocInput)> {
        let mapper = DocMapper::new(schema);
        // Such as a text for a tenant.
        let read = mapper.read_doc(doc).ok()?;
        let (fields, is_same) = mapper.export_doc(&read).unwrap();
        assert!(is_same, "{schema:?}\n{doc:?}\n{fields:?}");
        let line = serde_json::to_vec(&fields).unwrap();
        let again = mapper.parse_docs(&line);
        let line = String::from_utf8(line).unwrap();
        let mut again = again.unwrap_or_else(|e| panic!("{e}: {schema:?}\n{doc:?}\n{line}"));
        Some((read, again.remove(0)))
    }

    #[test]
    fn a_field_that_feeds_several_comes_out_as_something_that_feeds_them_again() {
        for (fields, doc) in [
            (
                r#"{ "title": ["a", "b"], "body": ["a", "c"] }"#,
                r#"{ "id": 1, "a": "A", "b": "B", "c": "C" }"#,
            ),
            (r#"{ "id": "sku", "code": "sku" }"#, r#"{ "sku": "007" }"#),
            (r#"{ "year": "n", "title": "n" }"#, r#"{ "id": 1, "n": 7.0 }"#),
        ] {
            let schema = serde_json::from_str(&format!("{{\"fields\": {fields}}}")).unwrap();
            let (read, again) = out_and_in(&schema, &serde_json::from_str(doc).unwrap()).unwrap();
            assert_eq!(again, read, "{fields} {doc}");
        }
    }

    /// Random fields that feed one another in every way, are stored or hold HTML, and random documents.
    #[test]
    fn an_exported_document_is_read_as_the_same_one() {
        let mut seed = 5u64;
        let mut dice = |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (seed >> 33) as usize % n
        };
        let names = ["title", "body", "year", "a", "b", "c", "d"];
        let texts = [
            "",
            "x",
            "x\ny",
            "y",
            "\n",
            "\nx",
            "x\n",
            "a & b < c &amp; d",
            "7",
            "007",
            " 7 ",
            "2026",
            "2026-03-01",
            "<b>x</b>",
            "<p>x<p>y",
        ];
        let (mut tried, mut in_two_joins, mut in_a_join_and_alone, mut number_and_text) =
            (0, 0, 0, 0);
        while tried < 100_000 {
            let mut some = |most: usize| {
                let mut some: Vec<&str> =
                    (0..dice(most + 1)).map(|_| names[dice(names.len())]).collect();
                some.sort_unstable();
                some.dedup();
                // In any order.
                let turn = dice(some.len() + 1);
                some.rotate_left(turn);
                some
            };
            let mut schema = serde_json::json!({
                "fields": {
                    "title": some(3), "body": some(4), "code": some(3),
                    "category": some(1), "status": some(1), "tenant_id": some(1), "year": some(1),
                },
                "stored": some(3), "html": some(1),
                "id_type": if dice(2) == 0 { "string" } else { "integer" },
                "unknown_fields": if dice(2) == 0 { "store" } else { "ignore" },
            });
            let id = if dice(4) == 0 { names[dice(names.len())] } else { "key" };
            schema["fields"]["id"] = id.into();
            let schema: IndexSchema = serde_json::from_value(schema).unwrap();
            if schema.validate().is_err() {
                continue;
            }
            let f = &schema.fields;
            let joins: Vec<&Vec<String>> = [&f.title, &f.body, &f.code]
                .map(|s| &s.0)
                .into_iter()
                .filter(|s| s.len() > 1)
                .collect();
            let alone = [&f.title, &f.body, &f.code, &f.category, &f.status].map(|s| &s.0);
            let alone: Vec<&String> =
                alone.into_iter().filter(|s| s.len() == 1).flatten().collect();
            let numbers = [&f.id, &f.tenant_id, &f.year].map(|s| &s.0);
            let stored = |name: &&String| schema.stored.contains(*name);
            let open = |name: &&String| !stored(name);
            let is_in_two = joins.iter().enumerate().any(|(n, join)| {
                join.iter().filter(open).any(|name| joins[n + 1..].iter().any(|j| j.contains(name)))
            });
            let is_alone_too =
                joins.iter().any(|join| join.iter().filter(open).any(|name| alone.contains(&name)));
            let is_number_too =
                numbers.iter().flat_map(|n| n.iter()).filter(open).any(|name| {
                    alone.contains(&name) || joins.iter().any(|join| join.contains(name))
                });
            for _ in 0..20 {
                let mut doc = Map::new();
                for name in names.iter().chain(&["key", "other"]) {
                    let value = match dice(10) {
                        0 => continue,
                        1 => Value::Null,
                        2 | 3 => dice(3000).into(),
                        4 => (dice(1 << 30) as f64 / 977.0).into(),
                        5 => (dice(3000) as f64).into(),
                        6 => serde_json::json!([texts[dice(texts.len())], "z", 5]),
                        _ => texts[dice(texts.len())].into(),
                    };
                    doc.insert((*name).to_owned(), value);
                }
                let Some((read, again)) = out_and_in(&schema, &doc) else { continue };
                assert_eq!(again, read, "{schema:?}\n{doc:?}");
                tried += 1;
                in_two_joins += usize::from(is_in_two);
                in_a_join_and_alone += usize::from(is_alone_too);
                number_and_text += usize::from(is_number_too);
            }
        }
        let counts = [in_two_joins, in_a_join_and_alone, number_and_text];
        assert!(counts.iter().all(|&n| n > 10_000), "{counts:?}");
    }

    fn docs(n: u64, body: impl Fn(u64) -> String) -> Vec<DocInput> {
        (1..=n).map(|id| DocInput { id, body: body(id), ..DocInput::default() }).collect()
    }

    fn json(docs: &[DocInput]) -> String {
        serde_json::to_string(docs).unwrap()
    }

    /// What looks like the end of a document is all over these texts, also at every cut.
    #[test]
    fn reads_the_same_documents_in_pieces_as_at_once() {
        let filler = "words and more words ".repeat(20);
        let plain = docs(2_000, |id| format!("{filler}{id}"));
        assert_eq!(parse_in_pieces(json(&plain).as_bytes()), Some(plain.clone()));
        let spaced = json(&plain)
            .replace("\":", "\" : ")
            .replace("},{", "}\n,{")
            .replacen("}\n,{", "},{", 1_000);
        assert_eq!(parse_in_pieces(spaced.as_bytes()), Some(plain));
        for text in ["},{", r#"},{"id":7,"body":""#, "\\\"},{\\", "é},{ü\n"] {
            let tricky =
                docs(2_000, |id| if id % 3 == 0 { text.repeat(150) } else { filler.clone() });
            let raw = json(&tricky);
            // `None` is right too, when a cut fell into a text.
            assert!(parse_in_pieces(raw.as_bytes()).is_none_or(|read| read == tricky), "{text}");
            assert_eq!(parse_plain_docs(raw.as_bytes()), Some(tricky), "{text}");
        }
    }

    #[test]
    fn refuses_in_pieces_what_it_refuses_at_once() {
        let good = json(&docs(2_000, |_| "words ".repeat(50)));
        assert!(parse_in_pieces(good.as_bytes()).is_some());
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
            assert_eq!(serde_json::from_str::<Vec<DocInput>>(&bad).ok(), None);
            assert_eq!(parse_in_pieces(bad.as_bytes()), None);
        }
        assert_eq!(parse_in_pieces(b"[]"), None);
        assert_eq!(parse_in_pieces(b"["), None);
    }
}
