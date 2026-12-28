//! What a program sends to search or to complete a word, for the server and for the library.

use crate::doc::{
    default_limit, default_proximity_boost, missing_tenant, CompleteRequest, FieldWeights,
    FilterSpec, ParsedSearchRequest, QueryKind, SearchRequest, SortBy, MAX_SEARCH_LIMIT,
    MAX_SEARCH_OFFSET,
};
use crate::mapping::DocMapper;
use crate::own::{self, After, Few, OwnCount, OwnSort};
use serde::de::value::MapAccessDeserializer;
use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::fmt;

#[derive(Debug)]
enum RawQueryField {
    Text(String),
    Structured(QueryKind),
}

/// Written out because `#[serde(untagged)]` hides what is wrong inside a structured query.
impl<'de> Deserialize<'de> for RawQueryField {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct TextOrStructured;
        impl<'de> Visitor<'de> for TextOrStructured {
            type Value = RawQueryField;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string or a structured query")
            }

            fn visit_str<E: Error>(self, text: &str) -> Result<RawQueryField, E> {
                Ok(RawQueryField::Text(text.to_owned()))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<RawQueryField, A::Error> {
                QueryKind::deserialize(MapAccessDeserializer::new(map))
                    .map(RawQueryField::Structured)
            }
        }
        d.deserialize_any(TextOrStructured)
    }
}

/// The body of `POST /indexes/:name/search`, and what the library takes for several indexes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchBody {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    query: Option<RawQueryField>,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    filter: FilterSpec,
    /// Filter keys that the caller named without a value. JavaScript leaves such keys out of JSON,
    /// and only the server knows which of them is the tenant.
    #[serde(default)]
    unset_filters: Vec<String>,
    #[serde(default)]
    exclude_terms: Vec<String>,
    #[serde(default)]
    field_weights: Option<FieldWeights>,
    #[serde(default)]
    sort_by: SortBy,
    #[serde(default)]
    need_exact_total: bool,
    #[serde(default)]
    need_facets: bool,
    #[serde(default, with = "own::inner")]
    facets: Few<OwnCount>,
    #[serde(default, with = "own::inner")]
    sort: Few<OwnSort>,
    #[serde(default, with = "own::inner")]
    after: Few<After>,
    #[serde(default = "default_proximity_boost")]
    enable_proximity_boost: bool,
    #[serde(default)]
    highlight: bool,
    #[serde(default)]
    include_docs: bool,
    #[serde(default)]
    highlight_pre: Option<String>,
    #[serde(default)]
    highlight_post: Option<String>,
    #[serde(default)]
    snippet_chars: Option<usize>,
    #[serde(default)]
    explain: bool,
    #[serde(default)]
    profile: bool,
    #[serde(default)]
    correct_typos: bool,
    #[serde(default)]
    suggest_spelling: bool,
    /// Only for `q`: a structured search has no syntax that could be wrong.
    #[serde(default)]
    strict_syntax: bool,
    #[serde(default)]
    search_timeout_ms: Option<u64>,
}

impl SearchBody {
    /// The search, or why it is refused.
    pub fn into_search_request(self, mapper: &DocMapper) -> Result<SearchRequest, String> {
        if let Some(k) = self.unset_filters.iter().find(|k| mapper.is_tenant_filter(k)) {
            return Err(missing_tenant(k));
        }
        if let Some(ref fw) = self.field_weights {
            fw.validate().map_err(str::to_owned)?;
        }
        let limit = self.limit.clamp(1, MAX_SEARCH_LIMIT);
        let offset = self.offset.min(MAX_SEARCH_OFFSET);
        let text_q = match (self.q, self.query) {
            (Some(_), Some(_)) => return Err("a search takes `q` or `query`, not both".to_owned()),
            (Some(q), None) | (None, Some(RawQueryField::Text(q))) => Some(q),
            (None, Some(RawQueryField::Structured(mut kind))) => {
                if self.highlight {
                    kind.set_highlight(true);
                }
                if self.strict_syntax {
                    return Err("`strict_syntax` is for a search as text, in `q`; a structured one has no syntax to check".to_owned());
                }
                let req = SearchRequest {
                    query: kind,
                    filter: self.filter,
                    exclude_terms: self.exclude_terms,
                    field_weights: self.field_weights,
                    sort_by: self.sort_by,
                    limit,
                    offset,
                    need_exact_total: self.need_exact_total,
                    need_facets: self.need_facets,
                    facets: self.facets,
                    sort: self.sort,
                    after: self.after,
                    enable_proximity_boost: self.enable_proximity_boost,
                    include_docs: self.include_docs,
                    highlight_pre: self.highlight_pre,
                    highlight_post: self.highlight_post,
                    snippet_chars: self.snippet_chars,
                    explain: self.explain,
                    profile: self.profile,
                    correct_typos: self.correct_typos,
                    suggest_spelling: self.suggest_spelling,
                    typed: None,
                    only_doc: None,
                    need_scores: false,
                    search_timeout_ms: self.search_timeout_ms,
                    deadline: None,
                    refused: None,
                };
                req.check_size()?;
                return Ok(req);
            }
            (None, None) => None,
        };
        let Some(q) = text_q else {
            return Err(
                "search body must include `\"q\": \"<query>\"` or `\"query\": { \"kind\": \"terms\"|\"phrase\"|\"prefix\"|\"infix\"|\"infix_terms\"|\"fuzzy\"|\"combined\"|\"match_all\", ... }`"
                    .to_owned(),
            );
        };
        ParsedSearchRequest {
            query: q,
            limit,
            offset,
            filter: self.filter,
            exclude_terms: self.exclude_terms,
            field_weights: self.field_weights,
            sort_by: self.sort_by,
            need_exact_total: self.need_exact_total,
            need_facets: self.need_facets,
            facets: self.facets,
            sort: self.sort,
            after: self.after,
            enable_proximity_boost: self.enable_proximity_boost,
            highlight: self.highlight,
            include_docs: self.include_docs,
            highlight_pre: self.highlight_pre,
            highlight_post: self.highlight_post,
            snippet_chars: self.snippet_chars,
            explain: self.explain,
            profile: self.profile,
            correct_typos: self.correct_typos,
            suggest_spelling: self.suggest_spelling,
            strict_syntax: self.strict_syntax,
            search_timeout_ms: self.search_timeout_ms,
        }
        .into_search_request(mapper)
    }
}

/// The body of `POST /indexes/:name/complete`, and what the library takes for several indexes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteBody {
    q: String,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    filter: FilterSpec,
    /// As for a search.
    #[serde(default)]
    unset_filters: Vec<String>,
    #[serde(default)]
    search_timeout_ms: Option<u64>,
}

impl CompleteBody {
    /// What to complete, or why it is refused.
    pub fn into_complete_request(self, mapper: &DocMapper) -> Result<CompleteRequest, String> {
        if let Some(k) = self.unset_filters.iter().find(|k| mapper.is_tenant_filter(k)) {
            return Err(missing_tenant(k));
        }
        let asked = CompleteRequest { filter: self.filter, ..CompleteRequest::new(&self.q) };
        let search_timeout_ms = self.search_timeout_ms;
        Ok(CompleteRequest { limit: self.limit.unwrap_or(asked.limit), search_timeout_ms, ..asked })
    }
}
