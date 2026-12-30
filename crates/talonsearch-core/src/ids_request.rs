//! How a caller asks for the IDs of all matching documents, over HTTP and through the C library.

use crate::doc::{DefaultOperator, ParsedSearchRequest, QueryKind};
use crate::json::{Asked, AskedFilter};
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
    pub filter: AskedFilter,
    /// Filter keys that the caller named without a value.
    #[serde(default)]
    pub unset_filters: Vec<String>,
    #[serde(default)]
    pub exclude_terms: Vec<String>,
    #[serde(default)]
    pub weights: Asked,
    #[serde(default)]
    pub allow_typos: bool,
    #[serde(default)]
    pub strict_syntax: bool,
    #[serde(default)]
    pub default_operator: DefaultOperator,
    #[serde(default)]
    pub prefix_last_term: bool,
    #[serde(default)]
    pub include_private: bool,
    /// When `true`, return matching IDs ranked by descending relevance score together with a
    /// parallel `scores` array (in JSON).
    #[serde(default)]
    pub include_scores: bool,
    /// Whether exact typed words rank ahead of other forms (only allowed with `include_scores: true`).
    #[serde(default)]
    pub typed_words_first: Option<bool>,
    /// The most IDs to return. All without it.
    #[serde(default)]
    pub limit: Option<u64>,
    #[serde(default)]
    pub search_timeout_ms: Option<u64>,
}

impl IdsRequest {
    /// The search and the most IDs to return, for [`crate::EngineCore::search_ids`]. An error says why it is
    /// refused (including `include_scores: true`, which requires [`Self::into_search_with_scores`]).
    pub fn into_search(self, mapper: &DocMapper) -> Result<(SearchRequest, Option<u64>), String> {
        if self.include_scores {
            return Err(
                "`include_scores: true` requires `into_search_with_scores` / `search_ids_scored`"
                    .to_owned(),
            );
        }
        let (req, limit, _) = self.into_search_with_scores(mapper)?;
        Ok((req, limit))
    }

    /// Like [`Self::into_search`], also returning whether the caller asked for ranked `scores`.
    pub fn into_search_with_scores(
        self,
        mapper: &DocMapper,
    ) -> Result<(SearchRequest, Option<u64>, bool), String> {
        if self.typed_words_first.is_some() && !self.include_scores {
            return Err(
                "`typed_words_first` only affects ranking; set `include_scores: true` or leave it out"
                    .to_owned(),
            );
        }
        mapper.refuse_unset_filters(&self.unset_filters)?;
        let field_weights = self.weights.0.map(|given| mapper.read_weights(&given)).transpose()?;
        let parsed = ParsedSearchRequest {
            strict_syntax: self.strict_syntax,
            default_operator: self.default_operator,
            prefix_last_term: self.prefix_last_term,
            include_private: self.include_private,
            typed_words_first: self.typed_words_first,
            filter: mapper.read_filter(self.filter)?,
            exclude_terms: self.exclude_terms,
            field_weights,
            allow_typos: self.allow_typos,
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
            (None, Some(_)) if parsed.default_operator != DefaultOperator::Or => {
                return Err("`default_operator` is for a search as text, in `q`; a structured one sets `require_all` itself".to_owned());
            }
            (None, Some(_)) if parsed.prefix_last_term => {
                return Err("`prefix_last_term` is for a search as text, in `q`; a structured one writes `prefix` itself".to_owned());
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
                    allow_typos: parsed.allow_typos,
                    typed_words_first: parsed.typed_words_first,
                    include_private: parsed.include_private,
                    search_timeout_ms: parsed.search_timeout_ms,
                    ..SearchRequest::default()
                };
                request.check_size()?;
                request
            }
            _ => return Err("the request needs either `q`, a search as text, or `query`, a structured one such as {\"kind\":\"terms\",...}".to_owned()),
        };
        Ok((request, self.limit, self.include_scores))
    }
}
