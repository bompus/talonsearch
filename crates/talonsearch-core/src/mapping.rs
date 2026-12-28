//! Translates between a caller's documents and the engine's fixed fields.
//!
//! [`DocMapper`] is built from an [`IndexSchema`] and applied wherever JSON or SQL rows enter or
//! leave the engine, so every transport accepts the same field names, IDs and stored extras.

use crate::analyzer::damerau_levenshtein_bounded;
use crate::doc::{
    deserialize_null_default, missing_tenant, DocInput, FieldWeights, FilterSpec, SearchHit,
    SearchResponse,
};
use crate::fields::{FieldList, Group, Role};
use crate::html;
use crate::json::{read_json, read_json_object};
use crate::own::{self, OwnCount, OwnFilter, OwnSort};
use crate::schema::IndexSchema;
use crate::text_query::FieldNames;
use rayon::prelude::*;
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};
use std::sync::{Arc, OnceLock};

pub const MAX_KEY_BYTES: usize = 512;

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
}

/// Reads and writes documents, filters and searches in the caller's field names.
#[derive(Debug, Clone)]
pub struct DocMapper {
    plain: bool,
    fields: FieldList,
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
    serde_json::from_str(extra).ok()
}

impl DocMapper {
    pub fn new(schema: &IndexSchema) -> Self {
        let (plain, fields) = (schema.is_plain(), schema.fields.clone());
        Self { plain, fields, js_numbers: false, for_javascript: OnceLock::new() }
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

    /// Whether documents may have a field `name`.
    pub fn has_field(&self, name: &str) -> bool {
        self.fields.role(name).is_some()
    }

    /// What the values of a `filter`, `number` or `date` are.
    pub fn kind_of(&self, name: &str) -> Option<own::FieldKind> {
        self.fields.kind_of(name)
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

    pub fn has_string_ids(&self) -> bool {
        self.fields.has_text_ids()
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
        let mut fields = self.fields.group(group);
        let (first, more) = (fields.next(), fields.next());
        first.filter(|_| more.is_none()).map(|(name, _)| name)
    }

    /// Fields to read from a table: `(name, required)`. Those of an index without settings are read when
    /// the table has them.
    pub fn source_columns(&self) -> Vec<(String, bool)> {
        let is_required = |name: &str| !self.plain || name == "id";
        self.fields.names().map(|name| (name.to_owned(), is_required(name))).collect()
    }

    /// A misspelled field would be kept and never found, so it is refused.
    fn check_known(&self, doc: &Map<String, Value>) -> Result<(), String> {
        let Some(bad) = doc.keys().find(|name| !self.has_field(name)) else { return Ok(()) };
        Err(match closest(bad, self.fields.names()) {
            Some(near) => format!("unknown field `{bad}`; did you mean `{near}`?"),
            None => format!(
                "unknown field `{bad}`; `fields` of the index has {}. Add it there: \"keep\" returns it, \"text\" searches it, \"filter\", \"number\" and \"date\" filter by it",
                self.known_fields().join(", ")
            ),
        })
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

    /// Checks the values to filter by that a document has.
    fn check_own(&self, doc: &Map<String, Value>) -> Result<(), String> {
        self.fields.own.iter().try_for_each(|(name, kind)| {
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
        let mut doc = DocInput { id, key: key.clone(), ..DocInput::default() };
        if let Some((name, v)) = self.fields.customer().and_then(|name| src.get_key_value(name)) {
            doc.tenant_id = u32_of(name, v)?;
        }
        for group in Group::ALL {
            let mut parts = Vec::new();
            for (name, role) in self.fields.group(group) {
                if role.is_id {
                    // As it comes back, which can be 7 for a 7.0.
                    parts.push(if key.is_empty() { id.to_string() } else { key.clone() });
                } else if let Some(v) = src.get(name) {
                    parts.push(text_of(name, v, role.is_html)?);
                }
            }
            parts.retain(|part| !part.is_empty());
            *Self::text_mut(&mut doc, group) = parts.join("\n");
        }
        // What `Written` would not give back as it was sent.
        let is_lost = |(name, v): &(&String, &Value)| match self.fields.role(name) {
            _ if *name == id_name => false,
            // Without a customer it is 0 too.
            Some(role) if role.is_customer => doc.tenant_id == 0 || **v != doc.tenant_id,
            // Where filters look.
            Some(role) if role.kind.is_some() => true,
            Some(role) => {
                let is_whole = role.group.is_some_and(|g| self.alone(g) == Some(name));
                let is_text = v.as_str().is_some_and(|text| self.plain || !text.is_empty());
                !(is_whole && is_text && !role.is_html || self.plain && v.is_null())
            }
            None => false,
        };
        let lost: Map<String, Value> =
            src.iter().filter(is_lost).map(|(k, v)| (k.clone(), v.clone())).collect();
        if !lost.is_empty() {
            doc.extra = serde_json::to_string(&lost).unwrap_or_default();
        }
        Ok(doc)
    }

    const fn text_mut(doc: &mut DocInput, group: Group) -> &mut String {
        match group {
            Group::Title => &mut doc.title,
            Group::Code => &mut doc.code,
            Group::Text => &mut doc.body,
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
        try_parse_extra(&doc.extra)
            .ok_or("its stored fields cannot be read, so an update would lose them; send the whole document")?;
        let Ok(Value::Object(mut whole)) = serde_json::to_value(Written(self, doc)) else {
            return Err("the document cannot be read".to_owned());
        };
        whole.extend(row.into_iter().map(|(name, v)| (name.clone(), v.clone())));
        *doc = self.read_doc(&whole)?;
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
        let docs = self.plain.then(|| parse_in_pieces(array))??;
        docs.iter().all(|doc| self.is_exact(doc.id)).then_some(docs)
    }

    /// Parses a JSON object, JSON array or NDJSON payload of documents.
    pub fn parse_docs(&self, raw: &[u8]) -> Result<Vec<DocInput>, String> {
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

    /// The value of a field as it was sent. `extra` is that of the document.
    fn sent<'a>(
        &self,
        doc: &'a DocInput,
        extra: &'a Map<String, Value>,
        name: &str,
        role: &Role,
    ) -> Option<Sent<'a>> {
        if role.is_id {
            return Some(if role.has_text_ids {
                Sent::Text(&doc.key)
            } else {
                Sent::Number(doc.id)
            });
        }
        if let Some(sent) = extra.get(name) {
            return Some(Sent::Other(sent));
        }
        if role.is_customer {
            return (doc.tenant_id > 0).then_some(Sent::Number(doc.tenant_id.into()));
        }
        let group = role.group?;
        let text = match group {
            Group::Title => &doc.title,
            Group::Code => &doc.code,
            Group::Text => &doc.body,
        };
        // Of several fields, or of HTML, the text is not what was sent.
        let is_whole = !text.is_empty() && !role.is_html && self.alone(group) == Some(name);
        is_whole.then_some(Sent::Text(text))
    }

    /// Calls `each` with every value of a document as it was sent, in the order of the list.
    pub(crate) fn each_sent(&self, doc: &DocInput, mut each: impl FnMut(&str, Sent<'_>)) {
        let extra = parse_extra(&doc.extra);
        for (name, role) in self.fields.iter() {
            if let Some(sent) = self.sent(doc, &extra, name, role) {
                each(name, sent);
            }
        }
    }

    /// The value of the field `name` as it was sent, or null.
    pub fn value_of(&self, doc: &DocInput, name: &str) -> Value {
        let extra = parse_extra(&doc.extra);
        let role = self.fields.role(name);
        match role.and_then(|role| self.sent(doc, &extra, name, role)) {
            Some(Sent::Number(number)) => number.into(),
            Some(Sent::Text(text)) => text.into(),
            Some(Sent::Other(value)) => value.clone(),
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
    /// value or an array.
    pub fn read_filter(&self, v: Value) -> Result<FilterSpec, String> {
        let Value::Object(src) = v else {
            return Err(format!(
                "`filter` must be an object, not {}; leave it out for all documents",
                kind_of(&v)
            ));
        };
        let mut filter = FilterSpec::default();
        for (name, v) in src {
            if let Some(found) = own::read_filter(&self.fields.own, &name, &v, self.js_numbers) {
                filter.own.extend(found?);
            } else if self.fields.customer() == Some(&name) {
                let one = |v: &Value| {
                    // Read as "no filter", it would find the documents of every customer.
                    let is_missing =
                        v.is_null() || v.as_str().is_some_and(|text| text.trim().is_empty());
                    if is_missing {
                        Err(missing_tenant(&name))
                    } else {
                        u32_of(&name, v)
                    }
                };
                match &v {
                    Value::Array(list) => {
                        filter.tenant_ids = Some(list.iter().map(one).collect::<Result<_, _>>()?);
                    }
                    Value::Object(_) => {
                        return Err(format!("filter `{name}` takes a value or an array"))
                    }
                    v => filter.tenant_id = Some(one(v)?),
                }
            } else {
                return Err(self.not_filterable(&name));
            }
        }
        Ok(filter)
    }

    /// Refuses filters that have no value once they are JSON, and are sent by their names alone, when one
    /// names the customer or no field to filter by. Nothing may be found only because it went missing.
    pub fn refuse_unset_filters(&self, names: &[String]) -> Result<(), String> {
        names.iter().try_for_each(|name| {
            self.check_filterable(name)?;
            if self.fields.customer() == Some(name) {
                return Err(missing_tenant(name));
            }
            Ok(())
        })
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
        self.kind_of(name).is_some() || self.fields.customer() == Some(name)
    }

    /// The names of the fields that a filter is about.
    pub fn names_in_filter(&self, filter: &FilterSpec) -> Vec<String> {
        let by_customer = filter.tenant_id.is_some() || filter.tenant_ids.is_some();
        let customer = self.fields.customer().filter(|_| by_customer);
        let own = filter.own.iter().map(OwnFilter::name);
        let mut names: Vec<String> = customer.into_iter().chain(own).map(str::to_owned).collect();
        // A range with something left out is two conditions on one field.
        names.dedup();
        names
    }

    fn not_filterable(&self, name: &str) -> String {
        let own = self.fields.own.iter().map(|(name, _)| name);
        let names: Vec<&str> = self.fields.customer().into_iter().chain(own).collect();
        if self.has_field(name) {
            return format!(
                "cannot filter by `{name}`; add `filter`, `number` or `date` to it in `fields`"
            );
        }
        let hint = match closest(name, names.iter().copied()) {
            Some(near) => format!("; did you mean `{near}`?"),
            None if names.is_empty() => "; `fields` of the index has none to filter by. Add it there as a \"filter\", \"number\", \"date\" or \"customer\"".to_owned(),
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

    /// Reads `sort` and `after`.
    fn rewrite_sort(&self, req: &mut Map<String, Value>) -> Result<(), String> {
        let mut sorts = Vec::new();
        if let Some(given) = req.remove("sort").filter(|given| !given.is_null()) {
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

    /// Rewrites a JSON search request in place: `filter`, `facets`, `sort`, `after` and `weights`.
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
        if let Some(weights) = o.remove("weights").filter(|weights| !weights.is_null()) {
            let weights = own::inner::to_value(&[self.read_weights(&weights)?])?;
            o.insert("weights".to_owned(), weights);
        }
        Ok(())
    }

    /// Reads how much words count in each field: `{ "name": 5, "summary": 0 }`. The others count as the
    /// settings say.
    pub fn read_weights(&self, given: &Value) -> Result<FieldWeights, String> {
        let Value::Object(given) = given else {
            return Err(format!("`weights` must be an object of fields, not {}", kind_of(given)));
        };
        let mut weights = self.fields.weights;
        let mut seen: [Option<(&str, f64)>; 3] = [None; 3];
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
    fn find(&self, name: &str) -> Option<[bool; 3]> {
        let mut groups = Group::ALL.into_iter();
        let by_name = groups.clone().find(|group| self.alone(*group) == Some(name));
        let found = by_name.or_else(|| groups.find(|group| group.word() == name))?;
        Some(Group::ALL.map(|group| group == found))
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
    let read: Vec<Vec<PlainDoc>> = pieces.into_par_iter().map(parse_list).collect::<Option<_>>()?;
    let mut docs = Vec::with_capacity(read.iter().map(Vec::len).sum());
    docs.extend(read.into_iter().flatten().map(DocInput::from));
    Some(docs)
}

/// Documents with commas between them, and nothing else.
fn parse_list(mut raw: &[u8]) -> Option<Vec<PlainDoc>> {
    let mut docs = Vec::new();
    loop {
        let mut values = serde_json::Deserializer::from_slice(raw).into_iter::<PlainDoc>();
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

/// A document of an index without settings.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlainDoc {
    id: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    body: String,
}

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
        if let Some(docs) = parse_in_pieces(trimmed) {
            return Some(docs);
        }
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
struct Written<'a>(&'a DocMapper, &'a DocInput);

impl Serialize for Written<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let Self(mapper, doc) = self;
        let extra = parse_extra(&doc.extra);
        let mut out = s.serialize_map(None)?;
        for (name, role) in mapper.fields.iter() {
            if let Some(sent) = mapper.sent(doc, &extra, name, role) {
                out.serialize_entry(name, &sent)?;
            }
        }
        out.end()
    }
}

/// A value of a document, without a copy of long texts.
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Sent<'a> {
    Number(u64),
    Text(&'a str),
    Other(&'a Value),
}

impl Serialize for Mapped<&DocInput> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Written(&self.mapper, self.inner).serialize(s)
    }
}

impl Serialize for Mapped<DocInput> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Written(&self.mapper, &self.inner).serialize(s)
    }
}

impl Serialize for Mapped<Vec<Option<DocInput>>> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.inner.iter().map(|d| d.as_ref().map(|d| Written(&self.mapper, d))))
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
                    m.serialize_entry("doc", &Written(mapper, doc))?;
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
        let mut m = s.serialize_map(None)?;
        m.serialize_entry("hits", &MappedHits(&self.mapper, &self.inner.hits))?;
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
                let mapped = Mapped { mapper: Arc::clone(&mapper), inner: &read };
                let out = serde_json::to_value(mapped).unwrap();
                assert_eq!(out, Value::Object(doc), "{list:?}");
                assert_eq!(mapper.docs_from_value(out).unwrap(), [read], "{list:?}");
            }
        }
    }

    fn docs(n: u64, body: impl Fn(u64) -> String) -> Vec<DocInput> {
        (1..=n).map(|id| DocInput { id, body: body(id), ..DocInput::default() }).collect()
    }

    fn json(docs: &[DocInput]) -> String {
        let mapper = DocMapper::new(&IndexSchema::default());
        let docs: Vec<_> = docs.iter().map(|doc| Written(&mapper, doc)).collect();
        serde_json::to_string(&docs).unwrap()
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
            assert_eq!(serde_json::from_str::<Vec<PlainDoc>>(&bad).ok().map(drop), None);
            assert_eq!(parse_in_pieces(bad.as_bytes()), None);
        }
        assert_eq!(parse_in_pieces(b"[]"), None);
        assert_eq!(parse_in_pieces(b"["), None);
    }
}
