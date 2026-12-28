//! How a caller asks for the IDs of all matching documents, over HTTP and through the C library.

use crate::doc::{missing_tenant, FieldWeights, FilterSpec, ParsedSearchRequest, QueryKind};
use crate::json::read_json;
use crate::mapping::DocMapper;
use crate::SearchRequest;
use serde::Deserialize;

/// Only what decides which documents match, and `limit`. Everything else that a search takes is refused,
/// because it would have no effect.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdsRequest {
    /// The search as text.
    #[serde(default)]
    pub q: Option<String>,
    /// A structured search in place of `q`.
    #[serde(default)]
    pub query: Option<QueryKind>,
    #[serde(default)]
    pub filter: FilterSpec,
    /// Filter keys that the caller named without a value.
    #[serde(default)]
    pub unset_filters: Vec<String>,
    #[serde(default)]
    pub exclude_terms: Vec<String>,
    #[serde(default)]
    pub field_weights: Option<FieldWeights>,
    #[serde(default)]
    pub correct_typos: bool,
    #[serde(default)]
    pub strict_syntax: bool,
    /// The most IDs to return. All without it.
    #[serde(default)]
    pub limit: Option<u64>,
    #[serde(default)]
    pub search_timeout_ms: Option<u64>,
}

impl IdsRequest {
    /// Reads JSON whose filters and weights can have the caller's own names of fields.
    pub fn from_json(raw: &[u8], mapper: &DocMapper) -> Result<Self, String> {
        let mut request = read_json(raw).map_err(|e| e.to_string())?;
        mapper.rewrite_search(&mut request)?;
        serde_json::from_value(request).map_err(|e| e.to_string())
    }

    /// The search and the most IDs to return, for [`crate::EngineCore::search_ids`]. An error says why it is
    /// refused.
    pub fn into_search(self, mapper: &DocMapper) -> Result<(SearchRequest, Option<u64>), String> {
        if let Some(k) = self.unset_filters.iter().find(|k| mapper.is_tenant_filter(k)) {
            return Err(missing_tenant(k));
        }
        if let Some(weights) = &self.field_weights {
            weights.validate().map_err(str::to_owned)?;
        }
        let parsed = ParsedSearchRequest {
            strict_syntax: self.strict_syntax,
            filter: self.filter,
            exclude_terms: self.exclude_terms,
            field_weights: self.field_weights,
            correct_typos: self.correct_typos,
            search_timeout_ms: self.search_timeout_ms,
            ..ParsedSearchRequest::default()
        };
        let request = match (self.q, self.query) {
            (Some(query), None) => {
                ParsedSearchRequest { query, ..parsed }.into_search_request(mapper)?
            }
            (None, Some(_)) if parsed.strict_syntax => {
                return Err("`strict_syntax` is for a search as text, in `q`; a structured one has no syntax to check".to_owned());
            }
            (None, Some(query)) => {
                if query.highlights() {
                    return Err("`highlight` has no effect here, as the answer has only IDs; leave it out".to_owned());
                }
                let request = SearchRequest {
                    query,
                    filter: parsed.filter,
                    exclude_terms: parsed.exclude_terms,
                    field_weights: parsed.field_weights,
                    correct_typos: parsed.correct_typos,
                    search_timeout_ms: parsed.search_timeout_ms,
                    ..SearchRequest::default()
                };
                request.check_size()?;
                request
            }
            _ => return Err("the request needs either `q`, a search as text, or `query`, a structured one such as {\"kind\":\"terms\",...}".to_owned()),
        };
        Ok((request, self.limit))
    }
}
