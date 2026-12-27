use crate::doc::{QueryKind, SearchRequest, MAX_SEARCH_LIMIT};
use crate::mapping::DocMapper;
use crate::text_query::{read, BuiltIn, Read};

/// Reads the text of a search into a structured one.
///
/// - `paid leave`: any of the words, close ones higher
/// - `"paid leave"`, `"paid leave"~3`: a phrase, also with up to 3 words in between
/// - `over*`, `*ueen*`, `handbok~1`: the start of a word, a part of it, a typo
/// - `a AND b`, `a OR b`, `a | b`, `-a`, `NOT a`, `(a OR b) AND c`: `NOT` first, then `AND`, then `OR`
/// - `"paid leave" nurse`: beside other words a phrase and a part of a word are required, and the
///   others raise a document
/// - `@title mug @body red`, `@(title,code) mug`: a field, until the next one
/// - an empty text or `*`: everything
///
/// Signs that make no sense are left out, and the words are searched. A text of more than
/// `MAX_QUERY_BYTES` finds nothing, and `SearchRequest::check_size` refuses it.
pub fn parse_query(input: &str, limit: usize) -> SearchRequest {
    request_of(read(input, &BuiltIn), limit)
}

/// `parse_query` for an index whose fields can have the caller's names.
pub fn parse_query_for(input: &str, limit: usize, mapper: &DocMapper) -> SearchRequest {
    request_of(read(input, mapper), limit)
}

pub(crate) fn request_of(read: Read<'_>, limit: usize) -> SearchRequest {
    let Read { tree: query, exclude_terms, refused, .. } = read;
    SearchRequest {
        enable_proximity_boost: matches!(
            query,
            QueryKind::Terms { .. } | QueryKind::Combined { .. }
        ),
        query,
        exclude_terms,
        limit: limit.clamp(1, MAX_SEARCH_LIMIT),
        refused,
        ..SearchRequest::default()
    }
}
