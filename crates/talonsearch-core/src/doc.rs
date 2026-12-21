use serde::{Deserialize, Deserializer, Serialize};

pub const MAX_SEARCH_LIMIT: usize = 1000;
pub const MAX_SEARCH_OFFSET: usize = 10_000;

pub fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldMask {
    #[default]
    All,
    TitleAndCode,
    Title,
    Code,
    Body,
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
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterSpec {
    #[serde(default)]
    pub tenant_id: Option<u32>,
    #[serde(default)]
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
}

impl FilterSpec {
    #[inline]
    pub fn is_empty(&self) -> bool {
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

    /// Evaluates every predicate in this `FilterSpec` against a single document.
    pub fn matches_doc(&self, doc: &DocInput) -> bool {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum QueryKind {
    Terms {
        terms: Vec<String>,
        #[serde(default)]
        require_all: bool,
        #[serde(default)]
        field_mask: FieldMask,
        #[serde(default)]
        highlight_body: bool,
    },
    Phrase {
        terms: Vec<String>,
        #[serde(default)]
        slop: u32,
        #[serde(default)]
        highlight_body: bool,
    },
    Prefix {
        prefix: String,
        #[serde(default)]
        field_mask: FieldMask,
        #[serde(default)]
        highlight_body: bool,
    },
    Infix {
        needle: String,
        #[serde(default)]
        field_mask: FieldMask,
        #[serde(default)]
        highlight_body: bool,
    },
    InfixTerms {
        needles: Vec<String>,
        #[serde(default)]
        require_all: bool,
        #[serde(default)]
        field_mask: FieldMask,
        #[serde(default)]
        highlight_body: bool,
    },
    Fuzzy {
        term: String,
        #[serde(default = "default_max_dist")]
        max_dist: u8,
    },
    MatchAll,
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
    #[serde(default = "default_proximity_boost")]
    pub enable_proximity_boost: bool,
    #[serde(default)]
    pub include_docs: bool,
    #[serde(default)]
    pub highlight_pre: Option<String>,
    #[serde(default)]
    pub highlight_post: Option<String>,
    #[serde(default)]
    pub snippet_chars: Option<usize>,
    #[serde(default)]
    pub explain: bool,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: QueryKind::Terms {
                terms: Vec::new(),
                require_all: false,
                field_mask: FieldMask::All,
                highlight_body: false,
            },
            filter: FilterSpec::default(),
            exclude_terms: Vec::new(),
            field_weights: None,
            sort_by: SortBy::Relevance,
            limit: default_limit(),
            offset: 0,
            need_exact_total: false,
            need_facets: false,
            enable_proximity_boost: default_proximity_boost(),
            include_docs: false,
            highlight_pre: None,
            highlight_post: None,
            snippet_chars: None,
            explain: false,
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
    #[serde(default = "default_proximity_boost")]
    pub enable_proximity_boost: bool,
    #[serde(default)]
    pub highlight_body: bool,
    #[serde(default)]
    pub include_docs: bool,
    #[serde(default)]
    pub highlight_pre: Option<String>,
    #[serde(default)]
    pub highlight_post: Option<String>,
    #[serde(default)]
    pub snippet_chars: Option<usize>,
    #[serde(default)]
    pub explain: bool,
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
            enable_proximity_boost: default_proximity_boost(),
            highlight_body: false,
            include_docs: false,
            highlight_pre: None,
            highlight_post: None,
            snippet_chars: None,
            explain: false,
        }
    }
}

impl ParsedSearchRequest {
    pub fn into_search_request(self) -> SearchRequest {
        let mut req =
            crate::parser::parse_query(&self.query, self.limit.clamp(1, MAX_SEARCH_LIMIT));
        req.offset = self.offset.min(MAX_SEARCH_OFFSET);
        req.filter = self.filter;
        for t in self.exclude_terms {
            let low = t.trim().to_lowercase();
            if !low.is_empty() && !req.exclude_terms.contains(&low) {
                req.exclude_terms.push(low);
            }
        }
        req.field_weights = self.field_weights;
        req.sort_by = self.sort_by;
        req.need_exact_total = self.need_exact_total;
        req.need_facets = self.need_facets;
        req.enable_proximity_boost = self.enable_proximity_boost;
        req.include_docs = self.include_docs;
        req.highlight_pre = self.highlight_pre;
        req.highlight_post = self.highlight_post;
        req.snippet_chars = self.snippet_chars;
        req.explain = self.explain;
        if self.highlight_body {
            match &mut req.query {
                QueryKind::Terms { highlight_body, .. }
                | QueryKind::Phrase { highlight_body, .. }
                | QueryKind::Prefix { highlight_body, .. }
                | QueryKind::Infix { highlight_body, .. }
                | QueryKind::InfixTerms { highlight_body, .. } => {
                    *highlight_body = true;
                }
                QueryKind::Fuzzy { .. } | QueryKind::MatchAll => {}
            }
        }
        req
    }
}

const fn default_limit() -> usize {
    20
}
const fn default_proximity_boost() -> bool {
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub id: u64,
    /// Caller's string ID on `id_type: "string"` indexes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub score: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub total_hits: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub facets: Option<FacetCounts>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doc_input_rejects_unknown_fields() {
        let err = serde_json::from_str::<DocInput>(r#"{"id":1,"title":"Hello","author":"Alice"}"#)
            .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "unexpected error: {err}");
    }
}
