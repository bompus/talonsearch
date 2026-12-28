use crate::analyzer::lowercase;
use crate::clock::{Clock, Deadline};
use crate::combined;
use crate::mapping::{try_parse_extra, DocMapper};
use crate::own::{After, Few, FieldCounts, OwnCount, OwnFilter, OwnSort};
use crate::parser::request_of;
use crate::text_query;
use rustc_hash::FxHashSet;
use serde::de::value::MapAccessDeserializer;
use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;

pub const MAX_SEARCH_LIMIT: usize = 1000;
pub const MAX_SEARCH_OFFSET: usize = 10_000;
pub const MAX_COMPLETIONS: usize = 20;
/// Words or substrings in one search, excluded words included.
pub const MAX_QUERY_WORDS: usize = 1024;
/// Bytes in the text of a search: enough for `MAX_QUERY_WORDS` words of 255 bytes with spaces between.
pub const MAX_QUERY_BYTES: usize = 256 * MAX_QUERY_WORDS;
/// Words in one phrase. Each is checked in every document that has all of them.
pub const MAX_PHRASE_WORDS: usize = 256;
/// Substrings that one search can require together. The documents of each are read in full.
pub const MAX_REQUIRED_SUBSTRINGS: usize = 64;
/// Bytes in `highlight_pre` or `highlight_post`, which are written around every highlighted word.
pub const MAX_HIGHLIGHT_TAG_BYTES: usize = 1024;

pub fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// The error for a filter that names the tenant without saying which. Reading it as "no filter"
/// would search every tenant when a caller's variable is empty.
pub fn missing_tenant(key: &str) -> String {
    format!("filter `{key}` has no value; leave the key out to cover every tenant")
}

fn given_tenant<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    let v = Option::deserialize(d)?;
    v.map(Some).ok_or_else(|| D::Error::custom(missing_tenant("tenant_id")))
}

fn given_tenants<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u32>>, D::Error> {
    let v = Option::deserialize(d)?;
    v.map(Some).ok_or_else(|| D::Error::custom(missing_tenant("tenant_ids")))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocInput {
    pub id: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub tenant_id: u32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub category: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub status: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub year: u32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub code: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub body: String,
    /// Caller's string ID on `id_type: "string"` indexes (`id` holds its hash); empty otherwise.
    #[serde(skip)]
    pub key: String,
    /// JSON object of the index's stored extra fields; empty when there are none.
    #[serde(skip)]
    pub extra: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldMask {
    #[default]
    All,
    TitleAndCode,
    Title,
    Code,
    Body,
}

impl FieldMask {
    /// Whether only words of titles and codes can match. The word lists keep the two together.
    pub(crate) fn is_title_or_code(self) -> bool {
        matches!(self, Self::TitleAndCode | Self::Title | Self::Code)
    }

    /// Whether a word at `position`, stored as `(position << 2) | field`, is in these fields.
    #[inline]
    pub(crate) fn has(self, position: u32) -> bool {
        let field = position & 3;
        match self {
            Self::All => true,
            Self::TitleAndCode => field != 2,
            Self::Title => field == 0,
            Self::Code => field == 1,
            Self::Body => field == 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortBy {
    #[default]
    Relevance,
    YearDesc,
    YearAsc,
    IdAsc,
    IdDesc,
}

/// Optional query-time per-field BM25F weights overriding index-time defaults (Sphinx/ES-style).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldWeights {
    #[serde(default = "default_fw_title")]
    pub title: f32,
    #[serde(default = "default_fw_code")]
    pub code: f32,
    #[serde(default = "default_fw_body")]
    pub body: f32,
}

const fn default_fw_title() -> f32 {
    3.0
}
const fn default_fw_code() -> f32 {
    2.5
}
const fn default_fw_body() -> f32 {
    1.0
}

impl Default for FieldWeights {
    fn default() -> Self {
        Self { title: 3.0, code: 2.5, body: 1.0 }
    }
}

impl FieldWeights {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.title.is_finite() || self.title < 0.0 {
            return Err("field_weights.title must be a finite non-negative number");
        }
        if !self.code.is_finite() || self.code < 0.0 {
            return Err("field_weights.code must be a finite non-negative number");
        }
        if !self.body.is_finite() || self.body < 0.0 {
            return Err("field_weights.body must be a finite non-negative number");
        }
        Ok(())
    }

    #[inline]
    #[must_use]
    pub fn sanitized(self) -> Self {
        let clean = |v: f32| if v.is_finite() && v > 0.0 { v } else { 0.0 };
        Self { title: clean(self.title), code: clean(self.code), body: clean(self.body) }
    }

    /// Whether the field of a word at `position`, stored as `(position << 2) | field`, counts.
    #[inline]
    pub(crate) fn has(self, position: u32) -> bool {
        match position & 3 {
            0 => self.title > 0.0,
            1 => self.code > 0.0,
            _ => self.body > 0.0,
        }
    }
}

/// In JSON, every field but the tenant can be `null`, which means the same as leaving it out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields, remote = "Self")]
pub struct FilterSpec {
    #[serde(default, deserialize_with = "given_tenant", skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<u32>,
    #[serde(default, deserialize_with = "given_tenants", skip_serializing_if = "Option::is_none")]
    pub tenant_ids: Option<Vec<u32>>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub statuses: Option<Vec<String>>,
    #[serde(default)]
    pub exclude_statuses: Option<Vec<String>>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub categories: Option<Vec<String>>,
    #[serde(default)]
    pub exclude_categories: Option<Vec<String>>,
    #[serde(default)]
    pub year_min: Option<u32>,
    #[serde(default)]
    pub year_max: Option<u32>,
    /// Conditions on the caller's own fields. [`DocMapper::read_filter`] makes them.
    #[serde(default, skip_serializing_if = "Few::is_empty", with = "crate::own::inner")]
    pub own: Few<OwnFilter>,
}

impl Serialize for FilterSpec {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, s)
    }
}

/// Serde also takes an array for a struct. Then `[]` would mean no filter, and `[7]` a tenant.
impl<'de> Deserialize<'de> for FilterSpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = FilterSpec;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object of filters")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<FilterSpec, A::Error> {
                FilterSpec::deserialize(MapAccessDeserializer::new(map))
            }
        }
        d.deserialize_map(Object)
    }
}

impl FilterSpec {
    /// The customer, when the filter allows only one.
    pub(crate) fn one_customer(&self) -> Option<u32> {
        self.tenant_id.or_else(|| {
            let (first, others) = self.tenant_ids.as_deref()?.split_first()?;
            others.iter().all(|t| t == first).then_some(*first)
        })
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.has_only_own() && self.own.is_empty()
    }

    /// Whether it has no conditions but those on own fields.
    pub(crate) const fn has_only_own(&self) -> bool {
        self.tenant_id.is_none()
            && self.tenant_ids.is_none()
            && self.status.is_none()
            && self.statuses.is_none()
            && self.exclude_statuses.is_none()
            && self.category.is_none()
            && self.categories.is_none()
            && self.exclude_categories.is_none()
            && self.year_min.is_none()
            && self.year_max.is_none()
    }

    /// Steps of a search to look for the values of a document in the lists of this filter.
    pub(crate) fn steps(&self) -> u32 {
        let texts =
            [&self.statuses, &self.exclude_statuses, &self.categories, &self.exclude_categories];
        let texts = texts.into_iter().flatten().map(Vec::len).sum::<usize>();
        let values = texts + self.tenant_ids.as_ref().map_or(0, Vec::len);
        1 + (values / 256) as u32 + self.own.iter().map(OwnFilter::steps).sum::<u32>()
    }

    /// Evaluates every predicate in this `FilterSpec` against a single document. One with extra fields that
    /// cannot be read passes no condition on own fields, also not an exclusion.
    pub fn matches_doc(&self, doc: &DocInput) -> bool {
        self.matches_built_in(doc)
            && (self.own.is_empty()
                || try_parse_extra(&doc.extra)
                    .is_some_and(|extra| self.own.iter().all(|own| own.passes(&extra))))
    }

    /// The same without the conditions on own fields.
    #[inline]
    pub(crate) fn matches_built_in(&self, doc: &DocInput) -> bool {
        if let Some(t) = self.tenant_id {
            if doc.tenant_id != t {
                return false;
            }
        }
        if let Some(ref ts) = self.tenant_ids {
            if !ts.contains(&doc.tenant_id) {
                return false;
            }
        }
        if let Some(ref s) = self.status {
            if doc.status != *s {
                return false;
            }
        }
        if let Some(ref ss) = self.statuses {
            if !ss.iter().any(|x| x == &doc.status) {
                return false;
            }
        }
        if let Some(ref ex) = self.exclude_statuses {
            if ex.iter().any(|x| x == &doc.status) {
                return false;
            }
        }
        if let Some(ref c) = self.category {
            if doc.category != *c {
                return false;
            }
        }
        if let Some(ref cs) = self.categories {
            if !cs.iter().any(|x| x == &doc.category) {
                return false;
            }
        }
        if let Some(ref ex) = self.exclude_categories {
            if ex.iter().any(|x| x == &doc.category) {
                return false;
            }
        }
        if let Some(ym) = self.year_min {
            if doc.year < ym {
                return false;
            }
        }
        if let Some(yx) = self.year_max {
            if doc.year > yx {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum QueryKind {
    Terms {
        terms: Vec<String>,
        #[serde(default)]
        require_all: bool,
        #[serde(default)]
        field_mask: FieldMask,
        #[serde(default)]
        highlight: bool,
    },
    Phrase {
        terms: Vec<String>,
        #[serde(default)]
        slop: u32,
        /// The first word may be the end of a longer one, as in `"*foo bar"`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        open_start: bool,
        /// The last word may be the start of a longer one, as in `"foo bar*"`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        open_end: bool,
        #[serde(default)]
        field_mask: FieldMask,
        #[serde(default)]
        highlight: bool,
    },
    Prefix {
        prefix: String,
        #[serde(default)]
        field_mask: FieldMask,
        #[serde(default)]
        highlight: bool,
    },
    Infix {
        needle: String,
        #[serde(default)]
        field_mask: FieldMask,
        #[serde(default)]
        highlight: bool,
    },
    InfixTerms {
        needles: Vec<String>,
        #[serde(default)]
        require_all: bool,
        #[serde(default)]
        field_mask: FieldMask,
        #[serde(default)]
        highlight: bool,
    },
    Fuzzy {
        term: String,
        #[serde(default = "default_max_dist")]
        max_dist: u8,
        #[serde(default)]
        field_mask: FieldMask,
        #[serde(default)]
        highlight: bool,
    },
    /// Searches of any kind together, also of this one. The strings of a part are read as in a
    /// search of its own.
    Combined {
        /// Each must match.
        #[serde(default)]
        all: Vec<Self>,
        /// If there are any, one or more must match.
        #[serde(default)]
        any: Vec<Self>,
        /// None may match.
        #[serde(default)]
        none: Vec<Self>,
        /// These raise a document that matches, and change nothing else.
        #[serde(default)]
        prefer: Vec<Self>,
        #[serde(default)]
        highlight: bool,
    },
    MatchAll,
}

impl QueryKind {
    /// The fields it looks in. The parts of a combined search each say their own.
    pub const fn field_mask(&self) -> FieldMask {
        match self {
            Self::Terms { field_mask, .. }
            | Self::Phrase { field_mask, .. }
            | Self::Prefix { field_mask, .. }
            | Self::Infix { field_mask, .. }
            | Self::InfixTerms { field_mask, .. }
            | Self::Fuzzy { field_mask, .. } => *field_mask,
            Self::Combined { .. } | Self::MatchAll => FieldMask::All,
        }
    }

    /// Whether it asks for a snippet of the body.
    pub const fn highlights(&self) -> bool {
        match self {
            Self::Terms { highlight, .. }
            | Self::Phrase { highlight, .. }
            | Self::Prefix { highlight, .. }
            | Self::Infix { highlight, .. }
            | Self::InfixTerms { highlight, .. }
            | Self::Fuzzy { highlight, .. }
            | Self::Combined { highlight, .. } => *highlight,
            Self::MatchAll => false,
        }
    }

    /// How many words and patterns it has.
    pub fn word_count(&self) -> usize {
        match self {
            Self::Terms { terms, .. } | Self::Phrase { terms, .. } => terms.len(),
            Self::InfixTerms { needles, .. } => needles.len(),
            Self::Prefix { .. } | Self::Infix { .. } | Self::Fuzzy { .. } => 1,
            Self::MatchAll => 0,
            Self::Combined { all, any, none, prefer, .. } => {
                let parts = all.iter().chain(any).chain(none).chain(prefer);
                parts.map(Self::word_count).sum()
            }
        }
    }

    /// Asks for a snippet of the body.
    pub fn set_highlight(&mut self, on: bool) {
        match self {
            Self::Terms { highlight, .. }
            | Self::Phrase { highlight, .. }
            | Self::Prefix { highlight, .. }
            | Self::Infix { highlight, .. }
            | Self::InfixTerms { highlight, .. }
            | Self::Fuzzy { highlight, .. }
            | Self::Combined { highlight, .. } => *highlight = on,
            Self::MatchAll => {}
        }
    }
}

const fn default_max_dist() -> u8 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    pub query: QueryKind,
    #[serde(default)]
    pub filter: FilterSpec,
    #[serde(default)]
    pub exclude_terms: Vec<String>,
    #[serde(default)]
    pub field_weights: Option<FieldWeights>,
    #[serde(default)]
    pub sort_by: SortBy,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub need_exact_total: bool,
    #[serde(default)]
    pub need_facets: bool,
    /// Own fields whose values are counted. [`DocMapper::rewrite_search`] makes them.
    #[serde(default, skip_serializing_if = "Few::is_empty", with = "crate::own::inner")]
    pub facets: Few<OwnCount>,
    /// The order of the hits by own fields, instead of `sort_by`. [`DocMapper::rewrite_search`] makes it.
    #[serde(default, skip_serializing_if = "Few::is_empty", with = "crate::own::inner")]
    pub sort: Few<OwnSort>,
    /// Begins after a hit with these values in `sort`, which has to end with the ID.
    #[serde(default, skip_serializing_if = "Few::is_empty", with = "crate::own::inner")]
    pub after: Few<After>,
    #[serde(default = "default_proximity_boost")]
    pub enable_proximity_boost: bool,
    #[serde(default)]
    pub include_docs: bool,
    #[serde(default)]
    pub highlight_pre: Option<String>,
    #[serde(default)]
    pub highlight_post: Option<String>,
    /// The most characters of text in a snippet, from 24 to 4,096: 180 when left out.
    #[serde(default)]
    pub snippet_chars: Option<usize>,
    #[serde(default)]
    pub explain: bool,
    /// Adds a [`SearchProfile`] to the response.
    #[serde(default)]
    pub profile: bool,
    /// Takes words of six letters or more that no document has for near ones. See [`Correction`].
    #[serde(default)]
    pub correct_typos: bool,
    /// Leaves such words as they are, and says how to spell the search. See
    /// [`SearchResponse::did_you_mean`]. Not together with `correct_typos`.
    #[serde(default)]
    pub suggest_spelling: bool,
    /// The search as the caller typed it, for `suggest_spelling`. Without it, the text is made from
    /// `query`.
    #[serde(skip)]
    pub typed: Option<String>,
    /// With `include_docs`, reads only this hit's document. For programs that embed the engine.
    #[serde(skip)]
    pub only_doc: Option<u64>,
    /// Gives hits in another order than relevance their scores too, which are 1 otherwise. For programs that
    /// read page by page, with [`first_hits`](crate::TalonEngine::first_hits).
    #[serde(skip)]
    pub need_scores: bool,
    /// The most ms that the search can take. Then it is stopped with an error (see
    /// [`crate::is_search_timeout`]). 0 for no limit, and 2,000 when left out.
    #[serde(default)]
    pub search_timeout_ms: Option<u64>,
    /// When the whole request has to be answered that this search is a part of.
    #[serde(skip)]
    pub deadline: Option<Deadline>,
    /// Why the text that it was read from is too large to be a search. It finds nothing, and
    /// `check_size` gives this error.
    #[serde(skip)]
    pub refused: Option<String>,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: QueryKind::Terms {
                terms: Vec::new(),
                require_all: false,
                field_mask: FieldMask::All,
                highlight: false,
            },
            filter: FilterSpec::default(),
            exclude_terms: Vec::new(),
            field_weights: None,
            sort_by: SortBy::Relevance,
            limit: default_limit(),
            offset: 0,
            need_exact_total: false,
            need_facets: false,
            facets: Few::NONE,
            sort: Few::NONE,
            after: Few::NONE,
            enable_proximity_boost: default_proximity_boost(),
            include_docs: false,
            highlight_pre: None,
            highlight_post: None,
            snippet_chars: None,
            explain: false,
            profile: false,
            correct_typos: false,
            suggest_spelling: false,
            typed: None,
            only_doc: None,
            need_scores: false,
            search_timeout_ms: None,
            deadline: None,
            refused: None,
        }
    }
}

impl SearchRequest {
    #[inline]
    pub fn effective_limit(&self) -> usize {
        self.limit.clamp(1, MAX_SEARCH_LIMIT)
    }

    #[inline]
    pub fn effective_offset(&self) -> usize {
        self.offset.min(MAX_SEARCH_OFFSET)
    }

    pub(crate) fn clock(&self) -> Clock {
        Clock::new(self.search_timeout_ms, self.deadline.as_ref())
    }

    /// Refuses a search that asks for so much at once that it could keep a core busy for minutes,
    /// and one whose options contradict each other.
    /// Call it on a request that comes from outside the program, before `search`.
    pub fn check_size(&self) -> Result<(), String> {
        if let Some(why) = &self.refused {
            return Err(why.clone());
        }
        if self.correct_typos && self.suggest_spelling {
            return Err("invalid search: it has both `correct_typos` and `suggest_spelling`; choose one, to search for the corrected words or only to suggest them".to_owned());
        }
        // Asking for the same substring twice asks for nothing more.
        let different = |needles: &[String]| {
            needles.iter().map(|n| lowercase(n)).collect::<FxHashSet<_>>().len()
        };
        let (words, most, what) = match &self.query {
            QueryKind::Terms { terms, .. } => (terms.len(), MAX_QUERY_WORDS, "words"),
            QueryKind::Phrase { terms, .. } => {
                (terms.len(), MAX_PHRASE_WORDS, "words in one phrase")
            }
            QueryKind::InfixTerms { needles, require_all: true, .. } => {
                (different(needles), MAX_REQUIRED_SUBSTRINGS, "substrings that must all match")
            }
            QueryKind::InfixTerms { needles, .. } => {
                (different(needles), MAX_QUERY_WORDS, "substrings")
            }
            QueryKind::Combined { .. } => {
                (combined::words_in(&self.query)?, MAX_QUERY_WORDS, "words")
            }
            QueryKind::MatchAll => (0, MAX_QUERY_WORDS, "words"),
            _ => (1, MAX_QUERY_WORDS, "words"),
        };
        if words > most {
            return Err(format!("invalid search: it has {words} {what}; the most is {most}"));
        }
        for tag in [&self.highlight_pre, &self.highlight_post].into_iter().flatten() {
            if tag.len() > MAX_HIGHLIGHT_TAG_BYTES {
                return Err(format!(
                    "invalid search: a highlight tag has {} bytes; the most is {MAX_HIGHLIGHT_TAG_BYTES}",
                    tag.len()
                ));
            }
        }
        let all = words + self.exclude_terms.len();
        if all > MAX_QUERY_WORDS {
            return Err(format!(
                "invalid search: it has {all} words with the excluded ones; the most is {MAX_QUERY_WORDS}"
            ));
        }
        Ok(())
    }
}

/// Asks for the last word of `q` to be completed. See [`crate::EngineCore::complete`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteRequest {
    /// What has been typed so far.
    pub q: String,
    #[serde(default)]
    pub filter: FilterSpec,
    #[serde(default = "default_completions")]
    pub limit: usize,
    /// As for a search.
    #[serde(default)]
    pub search_timeout_ms: Option<u64>,
    #[serde(skip)]
    pub deadline: Option<Deadline>,
}

const fn default_completions() -> usize {
    5
}

impl CompleteRequest {
    pub fn new(q: &str) -> Self {
        Self {
            q: q.to_owned(),
            filter: FilterSpec::default(),
            limit: default_completions(),
            search_timeout_ms: None,
            deadline: None,
        }
    }

    pub(crate) fn clock(&self) -> Clock {
        Clock::new(self.search_timeout_ms, self.deadline.as_ref())
    }
}

/// Whole searches, the best first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Completions {
    pub completions: Vec<String>,
}

/// String-query request shared across FFI and HTTP endpoints (`query` or `q`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParsedSearchRequest {
    #[serde(alias = "q", default)]
    pub query: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub filter: FilterSpec,
    #[serde(default)]
    pub exclude_terms: Vec<String>,
    #[serde(default)]
    pub field_weights: Option<FieldWeights>,
    #[serde(default)]
    pub sort_by: SortBy,
    #[serde(default)]
    pub need_exact_total: bool,
    #[serde(default)]
    pub need_facets: bool,
    /// Own fields whose values are counted. [`DocMapper::rewrite_search`] makes them.
    #[serde(default, skip_serializing_if = "Few::is_empty", with = "crate::own::inner")]
    pub facets: Few<OwnCount>,
    /// The order of the hits by own fields, instead of `sort_by`. [`DocMapper::rewrite_search`] makes it.
    #[serde(default, skip_serializing_if = "Few::is_empty", with = "crate::own::inner")]
    pub sort: Few<OwnSort>,
    /// Begins after a hit with these values in `sort`, which has to end with the ID.
    #[serde(default, skip_serializing_if = "Few::is_empty", with = "crate::own::inner")]
    pub after: Few<After>,
    #[serde(default = "default_proximity_boost")]
    pub enable_proximity_boost: bool,
    #[serde(default)]
    pub highlight: bool,
    #[serde(default)]
    pub include_docs: bool,
    #[serde(default)]
    pub highlight_pre: Option<String>,
    #[serde(default)]
    pub highlight_post: Option<String>,
    /// The most characters of text in a snippet, from 24 to 4,096: 180 when left out.
    #[serde(default)]
    pub snippet_chars: Option<usize>,
    #[serde(default)]
    pub explain: bool,
    /// Adds a [`SearchProfile`] to the response.
    #[serde(default)]
    pub profile: bool,
    /// Takes words of six letters or more that no document has for near ones. See [`Correction`].
    #[serde(default)]
    pub correct_typos: bool,
    /// Leaves such words as they are, and says how to spell the search. See
    /// [`SearchResponse::did_you_mean`]. Not together with `correct_typos`.
    #[serde(default)]
    pub suggest_spelling: bool,
    /// Refuses a `query` with a sign that has no effect, such as `@titel mug` or an open quote.
    #[serde(default)]
    pub strict_syntax: bool,
    /// As in [`SearchRequest`].
    #[serde(default)]
    pub search_timeout_ms: Option<u64>,
}

impl Default for ParsedSearchRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            limit: default_limit(),
            offset: 0,
            filter: FilterSpec::default(),
            exclude_terms: Vec::new(),
            field_weights: None,
            sort_by: SortBy::Relevance,
            need_exact_total: false,
            need_facets: false,
            facets: Few::NONE,
            sort: Few::NONE,
            after: Few::NONE,
            enable_proximity_boost: default_proximity_boost(),
            highlight: false,
            include_docs: false,
            highlight_pre: None,
            highlight_post: None,
            snippet_chars: None,
            explain: false,
            profile: false,
            correct_typos: false,
            suggest_spelling: false,
            strict_syntax: false,
            search_timeout_ms: None,
        }
    }
}

impl ParsedSearchRequest {
    /// Reads `query`, which can have the caller's names of fields, as `mapper` says. An error says
    /// why the search is refused.
    pub fn into_search_request(self, mapper: &DocMapper) -> Result<SearchRequest, String> {
        let read = text_query::read(&self.query, mapper);
        if let Some(note) = read.note.as_ref().filter(|_| self.strict_syntax) {
            return Err(note.error(&self.query));
        }
        let mut req = request_of(read, self.limit);
        req.offset = self.offset.min(MAX_SEARCH_OFFSET);
        req.filter = self.filter;
        if !self.exclude_terms.is_empty() {
            let mut seen: FxHashSet<String> = req.exclude_terms.iter().cloned().collect();
            for t in self.exclude_terms {
                let low = lowercase(t.trim());
                if !low.is_empty() && seen.insert(low.clone()) {
                    req.exclude_terms.push(low);
                }
            }
        }
        req.field_weights = self.field_weights;
        req.sort_by = self.sort_by;
        req.need_exact_total = self.need_exact_total;
        req.need_facets = self.need_facets;
        req.facets = self.facets;
        req.sort = self.sort;
        req.after = self.after;
        req.enable_proximity_boost = self.enable_proximity_boost;
        req.include_docs = self.include_docs;
        req.highlight_pre = self.highlight_pre;
        req.highlight_post = self.highlight_post;
        req.snippet_chars = self.snippet_chars;
        req.explain = self.explain;
        req.profile = self.profile;
        req.correct_typos = self.correct_typos;
        req.suggest_spelling = self.suggest_spelling;
        req.search_timeout_ms = self.search_timeout_ms;
        req.typed = self.suggest_spelling.then_some(self.query);
        if self.highlight {
            req.query.set_highlight(true);
        }
        req.check_size()?;
        Ok(req)
    }
}

pub(crate) const fn default_limit() -> usize {
    20
}
pub(crate) const fn default_proximity_boost() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TermExplain {
    pub term: String,
    pub idf: f32,
    pub tf_title: u32,
    pub tf_code: u32,
    pub tf_body: u32,
    pub score: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreExplain {
    pub total_score: f32,
    pub base_score: f32,
    pub proximity_or_phrase_boost: f32,
    pub matched_fields: Vec<String>,
    pub terms: Vec<TermExplain>,
    /// For a combined search: what each part added. Together they are `total_score`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<PartExplain>,
}

/// One part of a combined search, as it is typed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartExplain {
    pub part: String,
    /// Whether the document has it. It adds nothing to the score when the group around it does not match.
    pub matched: bool,
    pub score: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    /// The name of its index, when several were searched. IDs can be the same in two of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    pub id: u64,
    /// Caller's string ID on `id_type: "string"` indexes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub score: f32,
    /// The part of the body with the best matches, marked. See [`ParsedSearchRequest::highlight`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    /// The whole title, with its matches marked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlighted_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<DocInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<ScoreExplain>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FacetCounts {
    pub tenants: Vec<(u32, u64)>,
    pub statuses: Vec<(String, u64)>,
    pub categories: Vec<(String, u64)>,
    pub years: Vec<(u32, u64)>,
}

/// Freeing millions of texts takes longer than a search may go on after its time, so another thread does it.
impl Drop for FacetCounts {
    fn drop(&mut self) {
        const MANY: usize = 1 << 20;
        for texts in [&mut self.statuses, &mut self.categories] {
            if texts.len() >= MANY {
                let texts = std::mem::take(texts);
                // Without a new thread, this one does it.
                let _ = std::thread::Builder::new().spawn(move || drop(texts));
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub total_hits: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub facets: Option<FacetCounts>,
    /// The counts that the request asked for in `facets`, by field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<BTreeMap<String, FieldCounts>>,
    /// What `after` takes for the page after this one: the values that `sort` took of the last hit, and in a
    /// search of several indexes the number of its index. Numbers beyond 2^53 are texts, as JavaScript would
    /// round them. There is none after a page that is not full, or when `sort` does not end with the ID.
    /// The page after a full one can be empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<Vec<Value>>,
    /// Present when the request set `profile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<Box<SearchProfile>>,
    /// With `correct_typos`: the words that no document has, and what each was taken for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corrected: Vec<Correction>,
    /// With `suggest_spelling`: the whole search with its misspelled words replaced, to be searched
    /// for with the same filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub did_you_mean: Option<String>,
    /// With `explain`, when the search found nothing: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_hits: Option<Box<NoHits>>,
}

/// Why a search found nothing. All counts are of documents that its filter allows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoHits {
    /// The likely reason, in a sentence.
    pub reason: String,
    /// How many documents the filter allows.
    pub documents: u64,
    /// The first 16 words or patterns of the search, and how many documents have each.
    pub words: Vec<WordCount>,
    /// How many documents the search finds without its excluded words, when it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub without_excluded: Option<u64>,
    /// The caller's names of the fields that were searched.
    pub fields: Vec<String>,
    /// Fields that are only stored, so no search looks in them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_searched: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WordCount {
    pub word: String,
    pub documents: u64,
}

/// A word of the search that was taken for another one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Correction {
    pub word: String,
    pub taken_for: String,
}

/// Where one search spent its time. The four stages add up to `total_ms`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchProfile {
    pub total_ms: f64,
    /// Looking up and correcting the words, and finding those that a prefix, substring or typo stands for. With
    /// one segment and nothing in memory, the segment's own time includes this. Over several indexes,
    /// also counting the words in all of them.
    pub prepare_ms: f64,
    pub segments_ms: f64,
    /// Searching the documents that are still in memory. 0 over several indexes, where `segments_ms`
    /// includes it.
    pub memory_ms: f64,
    /// Ordering the matches and fetching documents and snippets for the page.
    pub finish_ms: f64,
    /// The segments were shared out between threads, so their times can add up to more than
    /// `segments_ms`.
    pub parallel: bool,
    /// Documents in memory.
    pub memory_docs: usize,
    pub segments: Vec<SegmentProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentProfile {
    /// Documents in the segment, deleted ones included.
    pub docs: u32,
    pub ms: f64,
    /// Matches counted. Without `need_exact_total` a search may stop before it has seen them all.
    pub matched: u64,
    /// Blocks of up to 128 documents that were read from the words' lists.
    pub doc_blocks: u64,
    /// Blocks of word positions that were read, for phrases, closeness and single fields.
    pub position_blocks: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_at_the_limits_pass_and_one_more_is_refused() {
        let list = |n: usize| (0..n).map(|i| format!("w{i}")).collect::<Vec<_>>();
        let words = |n, sep: &str| list(n).join(sep);
        let wrapped =
            |n, sep: &str| list(n).iter().map(|w| format!("*{w}*")).collect::<Vec<_>>().join(sep);
        let check = |query: String, exclude: usize| {
            let r = ParsedSearchRequest {
                query,
                exclude_terms: list(exclude),
                ..ParsedSearchRequest::default()
            };
            r.into_search_request(&DocMapper::new(&crate::IndexSchema::default()))
        };
        for (query, exclude, ok) in [
            (words(1024, " "), 0, true),
            (words(1025, " "), 0, false),
            (words(1000, " "), 24, true),
            (words(1000, " "), 25, false),
            (format!("\"{}\"", words(256, " ")), 0, true),
            (format!("\"{}\"", words(257, " ")), 0, false),
            (wrapped(64, " "), 0, true),
            (wrapped(65, " "), 0, false),
            (wrapped(1024, "|"), 0, true),
            (wrapped(1025, "|"), 0, false),
            ("*".to_owned(), 1024, true),
            ("*".to_owned(), 1025, false),
        ] {
            let start: String = query.chars().take(12).collect();
            assert_eq!(check(query, exclude).is_ok(), ok, "{start} with {exclude} excluded");
        }
        // Signs alone take memory too: 4 million `|` would take hundreds of MB.
        let last = format!("mug{}", " ".repeat(256 * 1024 - 3));
        assert!(check(last.clone(), 0).is_ok());
        for (text, why) in [
            (last + " ", "invalid search: its text has 262145 bytes; the most is 262144"),
            (
                "|".repeat(4_000_000),
                "invalid search: its text has 4000000 bytes; the most is 262144",
            ),
            ("| mug ".repeat(5000), "invalid search: its text has more than 8192 words and signs"),
            (
                "a* ) ) )".repeat(5000),
                "invalid search: its text has more than 8192 words and signs",
            ),
        ] {
            for strict_syntax in [false, true] {
                let query = text.clone();
                let typed =
                    ParsedSearchRequest { query, strict_syntax, ..ParsedSearchRequest::default() };
                let mapper = DocMapper::new(&crate::IndexSchema::default());
                assert_eq!(typed.into_search_request(&mapper).unwrap_err(), why);
            }
            assert_eq!(crate::parser::parse_query(&text, 5).check_size().unwrap_err(), why);
        }
        // Asking for the same thing again is not asking for more.
        assert!(check(["*ab* *cd*"; 100].join(" "), 0).is_ok());
        for (copies, require_all, exclude) in [(600, true, 0), (32, true, 961), (250, false, 600)] {
            let repeated = SearchRequest {
                query: QueryKind::InfixTerms {
                    needles: ["Health", "health"]
                        .repeat(copies)
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                    require_all,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                exclude_terms: list(exclude),
                ..Default::default()
            };
            assert_eq!(repeated.check_size(), Ok(()), "{copies} copies, {exclude} excluded");
        }
        let tag = |n| SearchRequest { highlight_pre: Some("x".repeat(n)), ..Default::default() };
        assert!(tag(1024).check_size().is_ok());
        assert!(tag(1025).check_size().is_err());
    }

    /// Conditions on own fields are made from the names of a caller, who cannot write their inner form.
    #[test]
    fn the_inner_form_of_own_filters_is_refused_from_outside() {
        let read = |json: &str| serde_json::from_str::<FilterSpec>(json).map_err(|e| e.to_string());
        let schema = r#"{"filters": {"price": "number"}}"#;
        let mapper = DocMapper::new(&serde_json::from_str(schema).unwrap());
        let filter = mapper.read_filter(serde_json::json!({ "price": 1 })).unwrap();
        for json in [
            r#"{"own":[]}"#.to_owned(),
            r#"{"own":{}}"#.to_owned(),
            r#"{"own":{"made_by":1,"conditions":[]}}"#.to_owned(),
            format!(r#"{{"own":{}}}"#, serde_json::to_string(&*filter.own).unwrap()),
        ] {
            let error = read(&json).unwrap_err();
            assert!(error.contains("unknown field `own`"), "{json}: {error}");
        }
        // Within a program it goes from one step to the next.
        assert_eq!(read(&serde_json::to_string(&filter).unwrap()), Ok(filter));
        assert_eq!(read("{}"), Ok(FilterSpec::default()));
    }

    #[test]
    fn doc_input_rejects_unknown_fields() {
        let err = serde_json::from_str::<DocInput>(r#"{"id":1,"title":"Hello","author":"Alice"}"#)
            .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "unexpected error: {err}");
    }
}
