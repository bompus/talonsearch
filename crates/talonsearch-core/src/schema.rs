use crate::analyzer::lowercase;
use crate::mapping::FILTER_KEYS;
use crate::own::{DiskOrder, OwnFields};
use serde::{Deserialize, Serialize};

/// Per-index stemming configuration (18 Snowball languages + `none`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StemmerMode {
    #[default]
    English,
    None,
    Arabic,
    Danish,
    Dutch,
    Finnish,
    French,
    German,
    Greek,
    Hungarian,
    Italian,
    Norwegian,
    Portuguese,
    Romanian,
    Russian,
    Spanish,
    Swedish,
    Tamil,
    Turkish,
}

/// Type of the `id` field accepted from callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdType {
    /// Unsigned 64-bit integers.
    #[default]
    Integer,
    /// Any non-empty string up to 512 bytes, such as a UUID or slug.
    String,
}

/// What to do with a document field that is neither mapped nor listed in `stored`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownFields {
    /// Reject the document and name the field.
    #[default]
    Error,
    /// Drop the field.
    Ignore,
    /// Keep the field and return it with the document.
    Store,
}

/// One or more source field names feeding an engine field. JSON accepts `"name"` or `["a", "b"]`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Sources(pub Vec<String>);

impl Sources {
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<&str> for Sources {
    fn from(s: &str) -> Self {
        Self(vec![s.to_owned()])
    }
}

impl Serialize for Sources {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => s.serialize_str(one),
            many => many.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for Sources {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged, expecting = "a field name or an array of field names")]
        enum Raw {
            One(String),
            Many(Vec<String>),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::One(s) => Self(vec![s]),
            Raw::Many(v) => Self(v),
        })
    }
}

/// Maps your field names onto the engine's fields: `{"title": "name", "body": ["summary", "notes"]}`.
/// An engine field left out keeps reading its own name.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct FieldMap {
    #[serde(skip_serializing_if = "Sources::is_empty")]
    pub id: Sources,
    #[serde(skip_serializing_if = "Sources::is_empty")]
    pub title: Sources,
    #[serde(skip_serializing_if = "Sources::is_empty")]
    pub code: Sources,
    #[serde(skip_serializing_if = "Sources::is_empty")]
    pub body: Sources,
    #[serde(skip_serializing_if = "Sources::is_empty")]
    pub tenant_id: Sources,
    #[serde(skip_serializing_if = "Sources::is_empty")]
    pub category: Sources,
    #[serde(skip_serializing_if = "Sources::is_empty")]
    pub status: Sources,
    #[serde(skip_serializing_if = "Sources::is_empty")]
    pub year: Sources,
}

impl FieldMap {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// Per-index schema controlling tokenization, stemming, field weights, and synonyms.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexSchema {
    #[serde(default)]
    pub stemmer: StemmerMode,
    #[serde(default = "default_w_title")]
    pub weight_title: f32,
    #[serde(default = "default_w_code")]
    pub weight_code: f32,
    #[serde(default = "default_w_body")]
    pub weight_body: f32,
    /// Number of documents compressed together per docstore Zstd block (`4`, `8`, or `16`; default `8`).
    /// Smaller blocks cut snippet/`getDoc` decode latency (`8` is 2.3x faster than `16` at +~2% disk).
    #[serde(default = "default_docstore_block_size")]
    pub docstore_block_size: u16,
    /// Optional bidirectional synonym groups expanded at query time (e.g. `[["writeup", "warning", "disciplinary"]]`).
    #[serde(default)]
    pub synonyms: Vec<Vec<String>>,
    /// Your field names mapped onto the engine's fields.
    #[serde(default, skip_serializing_if = "FieldMap::is_empty")]
    pub fields: FieldMap,
    /// Extra fields kept with each document and returned with it, but not searched or filtered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stored: Vec<String>,
    /// Your fields that hold HTML. The index has the text that a reader sees: no tags, and the sign
    /// for each name such as `&amp;`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub html: Vec<String>,
    /// Fields of your own that a search can filter by, with their kinds.
    #[serde(default, skip_serializing_if = "OwnFields::is_empty")]
    pub filters: OwnFields,
    /// Up to two names of `filters`. Documents of one customer are then stored next to each other when
    /// they have the same value there. It is worth it for fields with few different values that most
    /// searches filter by, such as a status and then a year. It costs about 8 bytes for each document
    /// of an index whose IDs are consecutive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disk_order: Vec<String>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub id_type: IdType,
    #[serde(default, skip_serializing_if = "is_default")]
    pub unknown_fields: UnknownFields,
}

const fn default_w_title() -> f32 {
    3.0
}
const fn default_w_code() -> f32 {
    2.5
}
const fn default_w_body() -> f32 {
    1.0
}
const fn default_docstore_block_size() -> u16 {
    8
}

impl Default for IndexSchema {
    fn default() -> Self {
        Self {
            stemmer: StemmerMode::English,
            weight_title: 3.0,
            weight_code: 2.5,
            weight_body: 1.0,
            docstore_block_size: 8,
            synonyms: Vec::new(),
            fields: FieldMap::default(),
            stored: Vec::new(),
            html: Vec::new(),
            filters: OwnFields::default(),
            disk_order: Vec::new(),
            id_type: IdType::Integer,
            unknown_fields: UnknownFields::Error,
        }
    }
}

impl IndexSchema {
    /// `true` when documents use the engine's own field names and integer IDs, and go in as they are.
    pub fn is_plain(&self) -> bool {
        self.fields.is_empty()
            && self.stored.is_empty()
            && self.html.is_empty()
            && self.filters.is_empty()
            && self.id_type == IdType::Integer
            && self.unknown_fields == UnknownFields::Error
    }

    /// `true` when `other` reads documents the same way (same mapping, IDs, stored, HTML and own fields).
    pub fn same_document_shape(&self, other: &Self) -> bool {
        self.fields == other.fields
            && self.stored == other.stored
            && self.html == other.html
            && self.filters == other.filters
            && self.disk_order == other.disk_order
            && self.id_type == other.id_type
            && self.unknown_fields == other.unknown_fields
    }

    /// The first setting that differs in `other`, of those that a search or its answer depends on.
    pub fn differs_in(&self, other: &Self) -> Option<&'static str> {
        // Without `..`, so that a new setting is decided on here.
        let Self {
            stemmer,
            weight_title,
            weight_code,
            weight_body,
            docstore_block_size: _,
            html,
            synonyms,
            fields,
            stored,
            filters,
            disk_order,
            id_type,
            unknown_fields,
        } = self;
        let same = [
            ("stemmer", *stemmer == other.stemmer),
            ("weight_title", weight_title.to_bits() == other.weight_title.to_bits()),
            ("weight_code", weight_code.to_bits() == other.weight_code.to_bits()),
            ("weight_body", weight_body.to_bits() == other.weight_body.to_bits()),
            ("synonyms", *synonyms == other.synonyms),
            ("html", *html == other.html),
            ("fields", *fields == other.fields),
            ("stored", *stored == other.stored),
            ("filters", *filters == other.filters),
            // Equal scores come in this order.
            ("disk_order", *disk_order == other.disk_order),
            ("id_type", *id_type == other.id_type),
            ("unknown_fields", *unknown_fields == other.unknown_fields),
        ];
        same.into_iter().find_map(|(name, same)| (!same).then_some(name))
    }

    /// Rejects field maps the engine cannot apply.
    pub fn validate(&self) -> Result<(), String> {
        let f = &self.fields;
        for (slot, src) in [
            ("id", &f.id),
            ("tenant_id", &f.tenant_id),
            ("category", &f.category),
            ("status", &f.status),
            ("year", &f.year),
        ] {
            if src.0.len() > 1 {
                return Err(format!(
                    "`fields.{slot}` takes one source field; only title, code and body can join several"
                ));
            }
        }
        // A filter name must mean one thing, or a tenant filter could land on another field.
        let filters = [
            ("tenant_id", &f.tenant_id),
            ("category", &f.category),
            ("status", &f.status),
            ("year", &f.year),
        ];
        for (slot, src) in filters {
            let Some(name) = src.0.first() else { continue };
            let taken = FILTER_KEYS.contains(&name.as_str())
                || filters.iter().any(|(other, other_src)| {
                    // For the tenant also when that filter is not used: an empty one must be noticed.
                    *other != slot
                        && other == name
                        && (slot == "tenant_id" || other_src.0.first().is_some_and(|s| s != name))
                });
            if taken {
                return Err(format!(
                    "`fields.{slot}` reads `{name}`, which already names another filter; rename that field in your data"
                ));
            }
        }
        let all =
            [&f.id, &f.title, &f.code, &f.body, &f.tenant_id, &f.category, &f.status, &f.year];
        if all.iter().flat_map(|s| &s.0).chain(&self.stored).any(String::is_empty) {
            return Err("field names in `fields` and `stored` cannot be empty".to_owned());
        }
        let searched_fields = [("title", &f.title), ("code", &f.code), ("body", &f.body)];
        let searched: Vec<&str> = searched_fields
            .iter()
            .flat_map(|(own, src)| match src.0.as_slice() {
                [] => vec![*own],
                named => named.iter().map(String::as_str).collect(),
            })
            .collect();
        if let Some(bad) = self.html.iter().find(|h| !searched.contains(&h.as_str())) {
            return Err(format!(
                "`html` names `{bad}`, which is not a searched field; those of this index are {}",
                searched.join(", ")
            ));
        }
        self.filters.validate(|name| {
            let is_id = name == "id" || f.id.0.first().is_some_and(|id| id == name);
            let known = |(slot, src): &(&str, &Sources)| {
                *slot == name || src.0.first().is_some_and(|src| src == name)
            };
            if is_id {
                return Some(format!("`{name}` is the ID of the documents"));
            }
            // The value is compared as it was sent, but a caller knows what a reader sees of it.
            if self.html.iter().any(|html| html == name) {
                return Some("a field in `html` cannot be one to filter by; add its plain text to your documents under another name".to_owned());
            }
            // Documents show the joined text under this name, which no filter would find.
            let joined = searched_fields.iter().find(|(slot, _)| *slot == name);
            let kept = |src: &String| self.stored.contains(src) || self.filters.find(src).is_some();
            if joined.is_some_and(|(_, src)| src.0.len() > 1 && !src.0.iter().all(kept)) {
                return Some(format!(
                    "documents show the fields that `fields.{name}` joins under this name; add them all to `stored`, or rename this one in your data"
                ));
            }
            let is_known = FILTER_KEYS.contains(&name) || filters.iter().any(known);
            is_known.then(|| format!("searches can filter by `{name}` already; leave it out here"))
        })?;
        self.filters.validate_order(&self.disk_order)
    }

    /// The place in `filters` of each field that is the only source of the title, the code or the body. No
    /// field in `filters` is that of another built-in one.
    pub(crate) fn texts_in_filters(&self) -> [Option<usize>; 3] {
        let f = &self.fields;
        [("title", &f.title), ("code", &f.code), ("body", &f.body)].map(|(own, sources)| {
            let name = match sources.0.as_slice() {
                [] => own,
                [one] => one,
                _ => return None,
            };
            self.filters.find(name).map(|(at, _)| at)
        })
    }

    /// Where the fields of `disk_order` are in `filters`.
    pub(crate) fn disk_places(&self) -> DiskOrder {
        let mut names = self.disk_order.iter();
        std::array::from_fn(|_| names.next().and_then(|name| Some(self.filters.find(name)?.0)))
    }

    /// Returns the normalized docstore Zstd block size (`4`, `8`, or `16`; defaults to `8`).
    #[inline]
    pub const fn normalized_docstore_block_size(&self) -> usize {
        match self.docstore_block_size {
            4 => 4,
            16 => 16,
            _ => 8,
        }
    }

    /// Expand a query token with configured single-word synonyms (lowercased).
    pub fn expand_synonyms(&self, token_lower: &str) -> Vec<String> {
        let mut out = vec![token_lower.to_owned()];
        for group in &self.synonyms {
            let group: Vec<String> = group.iter().map(|s| lowercase(s)).collect();
            if group.iter().any(|s| s == token_lower) {
                for low in group {
                    if !out.contains(&low) {
                        out.push(low);
                    }
                }
            }
        }
        out
    }
}
