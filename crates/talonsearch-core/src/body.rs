//! What a program sends to search or to complete a word, for the server and for the library.

use crate::doc::{
    default_escape_html, default_limit, default_proximity_boost, CompleteRequest, DefaultOperator,
    ParsedSearchRequest, QueryKind, SearchRequest, MAX_SEARCH_LIMIT, MAX_SEARCH_OFFSET,
};
use crate::json::{Asked, AskedFilter};
use crate::mapping::DocMapper;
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
    filter: AskedFilter,
    /// Fields that the caller filters by without a value. JavaScript leaves such keys out of JSON, and only
    /// the index knows which of them is the customer.
    #[serde(default)]
    unset_filters: Vec<String>,
    #[serde(default)]
    exclude_terms: Vec<String>,
    #[serde(default)]
    weights: Option<Box<Asked>>,
    #[serde(default)]
    need_exact_total: bool,
    #[serde(default)]
    facets: Option<Box<Asked>>,
    #[serde(default)]
    sort: Option<Box<Asked>>,
    #[serde(default)]
    after: Option<Box<Asked>>,
    #[serde(default)]
    group_by: Option<Box<Asked>>,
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
    #[serde(default = "default_escape_html")]
    pub highlight_escape_html: bool,
    #[serde(default)]
    snippet_chars: Option<usize>,
    #[serde(default)]
    explain: bool,
    #[serde(default)]
    profile: bool,
    #[serde(default)]
    allow_typos: bool,
    #[serde(default)]
    typed_words_first: Option<bool>,
    #[serde(default)]
    suggest_spelling: bool,
    /// Only for `q`: a structured search has no syntax that could be wrong.
    #[serde(default)]
    strict_syntax: bool,
    /// Only for `q`: how adjacent words combine when no `AND`/`OR` is written (`"or"` or `"and"`).
    #[serde(default)]
    default_operator: DefaultOperator,
    /// Only for `q`: turns a trailing plain word (at least 2 letters, no trailing space) into a
    /// prefix search that ranks exact/stemmed matches ahead of prefix-only matches.
    #[serde(default)]
    prefix_last_term: bool,
    #[serde(default)]
    include_private: bool,
    #[serde(default)]
    search_timeout_ms: Option<u64>,
}

impl SearchBody {
    /// The search, or why it is refused.
    pub fn into_search_request(self, mapper: &DocMapper) -> Result<SearchRequest, String> {
        mapper.refuse_unset_filters(&self.unset_filters)?;
        let limit = self.limit.clamp(1, MAX_SEARCH_LIMIT);
        let offset = self.offset.min(MAX_SEARCH_OFFSET);
        let filter = mapper.read_filter(self.filter)?;
        let facets = match self.facets {
            Some(facets) => match facets.0 {
                Some(facets) => mapper.read_facets(&facets)?,
                None => Vec::new(),
            },
            None => Vec::new(),
        };
        let (sort, after) = match (self.sort, self.after) {
            (None, None) => (Vec::new(), Vec::new()),
            (sort, after) => {
                let none = Asked(None);
                mapper.read_order(
                    sort.as_deref().unwrap_or(&none),
                    after.as_deref().unwrap_or(&none),
                    offset,
                )?
            }
        };
        let group_by = match self.group_by {
            Some(asked) => parse_group_by(mapper, &asked, !after.is_empty())?,
            None => None,
        };
        let field_weights = match self.weights {
            Some(weights) => weights.0.map(|given| mapper.read_weights(&given)).transpose()?,
            None => None,
        };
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
                if self.default_operator != DefaultOperator::Or {
                    return Err("`default_operator` is for a search as text, in `q`; a structured one sets `require_all` itself".to_owned());
                }
                if self.prefix_last_term {
                    return Err("`prefix_last_term` is for a search as text, in `q`; a structured one writes `prefix` itself".to_owned());
                }
                let req = SearchRequest {
                    query: kind,
                    filter,
                    exclude_terms: self.exclude_terms,
                    field_weights,
                    limit,
                    offset,
                    need_exact_total: self.need_exact_total,
                    facets: facets.into(),
                    sort: sort.into(),
                    after: after.into(),
                    group_by,
                    enable_proximity_boost: self.enable_proximity_boost,
                    include_docs: self.include_docs,
                    highlight_pre: self.highlight_pre,
                    highlight_post: self.highlight_post,
                    highlight_escape_html: self.highlight_escape_html,
                    snippet_chars: self.snippet_chars,
                    explain: self.explain,
                    profile: self.profile,
                    allow_typos: self.allow_typos,
                    typed_words_first: self.typed_words_first,
                    suggest_spelling: self.suggest_spelling,
                    include_private: self.include_private,
                    search_timeout_ms: self.search_timeout_ms,
                    ..SearchRequest::default()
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
            filter,
            exclude_terms: self.exclude_terms,
            field_weights,
            need_exact_total: self.need_exact_total,
            facets: facets.into(),
            sort: sort.into(),
            after: after.into(),
            group_by,
            enable_proximity_boost: self.enable_proximity_boost,
            highlight: self.highlight,
            include_docs: self.include_docs,
            highlight_pre: self.highlight_pre,
            highlight_post: self.highlight_post,
            highlight_escape_html: self.highlight_escape_html,
            snippet_chars: self.snippet_chars,
            explain: self.explain,
            profile: self.profile,
            allow_typos: self.allow_typos,
            typed_words_first: self.typed_words_first,
            suggest_spelling: self.suggest_spelling,
            strict_syntax: self.strict_syntax,
            default_operator: self.default_operator,
            prefix_last_term: self.prefix_last_term,
            include_private: self.include_private,
            search_timeout_ms: self.search_timeout_ms,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(mapper)
    }
}

#[cold]
#[inline(never)]
fn parse_group_by(
    mapper: &DocMapper,
    asked: &Asked,
    has_after: bool,
) -> Result<Option<Box<crate::doc::GroupBy>>, String> {
    let Some(given) = &asked.0 else { return Ok(None) };
    let group_by = mapper.read_group_by(given)?;
    if has_after {
        return Err(
            "`group_by` cannot be combined with `after`; use `offset` to paginate grouped results"
                .to_owned(),
        );
    }
    Ok(Some(Box::new(group_by)))
}

/// The body of `POST /indexes/:name/complete`, and what the library takes for several indexes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteBody {
    q: String,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    filter: AskedFilter,
    /// As for a search.
    #[serde(default)]
    unset_filters: Vec<String>,
    #[serde(default)]
    include_private: bool,
    #[serde(default)]
    search_timeout_ms: Option<u64>,
}

impl CompleteBody {
    /// What to complete, or why it is refused.
    pub fn into_complete_request(self, mapper: &DocMapper) -> Result<CompleteRequest, String> {
        mapper.refuse_unset_filters(&self.unset_filters)?;
        let filter = mapper.read_filter(self.filter)?;
        let asked = CompleteRequest { filter, ..CompleteRequest::new(&self.q) };
        let search_timeout_ms = self.search_timeout_ms;
        Ok(CompleteRequest {
            limit: self.limit.unwrap_or(asked.limit),
            include_private: self.include_private,
            search_timeout_ms,
            ..asked
        })
    }
}
