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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldMask {
    #[default]
    All,
    TitleAndCode,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterSpec {
    #[serde(default)]
    pub tenant_id: Option<u32>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub year_min: Option<u32>,
    #[serde(default)]
    pub year_max: Option<u32>,
}

impl FilterSpec {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.tenant_id.is_none()
            && self.status.is_none()
            && self.category.is_none()
            && self.year_min.is_none()
            && self.year_max.is_none()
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
        highlight_body: bool,
    },
    Infix {
        needle: String,
        #[serde(default)]
        field_mask: FieldMask,
    },
    Fuzzy {
        term: String,
        #[serde(default = "default_max_dist")]
        max_dist: u8,
    },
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
            limit: default_limit(),
            offset: 0,
            need_exact_total: false,
            need_facets: false,
            enable_proximity_boost: default_proximity_boost(),
            include_docs: false,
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
    #[serde(alias = "q")]
    pub query: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub filter: FilterSpec,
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
}

impl Default for ParsedSearchRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            limit: default_limit(),
            offset: 0,
            filter: FilterSpec::default(),
            need_exact_total: false,
            need_facets: false,
            enable_proximity_boost: default_proximity_boost(),
            highlight_body: false,
            include_docs: false,
        }
    }
}

impl ParsedSearchRequest {
    pub fn into_search_request(self) -> SearchRequest {
        let mut req =
            crate::parser::parse_query(&self.query, self.limit.clamp(1, MAX_SEARCH_LIMIT));
        req.offset = self.offset.min(MAX_SEARCH_OFFSET);
        req.filter = self.filter;
        req.need_exact_total = self.need_exact_total;
        req.need_facets = self.need_facets;
        req.enable_proximity_boost = self.enable_proximity_boost;
        req.include_docs = self.include_docs;
        if self.highlight_body {
            match &mut req.query {
                QueryKind::Terms { highlight_body, .. }
                | QueryKind::Phrase { highlight_body, .. } => {
                    *highlight_body = true;
                }
                QueryKind::Infix { .. } | QueryKind::Fuzzy { .. } => {}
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
pub struct SearchHit {
    pub id: u64,
    pub score: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<DocInput>,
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
