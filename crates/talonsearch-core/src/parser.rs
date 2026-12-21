use crate::doc::{FieldMask, FilterSpec, QueryKind, SearchRequest, MAX_SEARCH_LIMIT};

/// Parse a user/Sphinx-like query string into a structured `SearchRequest`.
///
/// Supported syntax:
/// - `@(title,code) ...` field scope prefix
/// - `"exact phrase"` quoted phrase query
/// - `*infix*` substring wildcard query
/// - `term~1` / `term~2` fuzzy edit-distance query
/// - `term1 OR term2` / `term1 | term2` boolean OR
/// - `term1 AND term2` boolean AND (default for multi-term unquoted queries: OR with proximity boost)
pub fn parse_query(input: &str, limit: usize) -> SearchRequest {
    let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
    let mut rest = input.trim();
    let mut field_mask = FieldMask::All;

    if let Some(after_at) = rest.strip_prefix("@(") {
        if let Some(close) = after_at.find(')') {
            let fields = after_at[..close].to_ascii_lowercase();
            if (fields.contains("title") || fields.contains("code")) && !fields.contains("body") {
                field_mask = FieldMask::TitleAndCode;
            }
            rest = after_at[close + 1..].trim();
        }
    }

    if rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2 {
        let inner = &rest[1..rest.len() - 1];
        if !inner.contains('"') {
            let terms: Vec<String> = inner
                .split(|c: char| !c.is_alphanumeric())
                .filter(|s| !s.is_empty())
                .map(str::to_lowercase)
                .collect();
            return SearchRequest {
                query: QueryKind::Phrase { terms, highlight_body: false },
                filter: FilterSpec::default(),
                limit,
                offset: 0,
                need_exact_total: false,
                need_facets: false,
                enable_proximity_boost: false,
                include_docs: false,
            };
        }
    }

    if rest.starts_with('*') && rest.ends_with('*') && rest.len() >= 4 && !rest.contains(' ') {
        let needle = rest[1..rest.len() - 1].to_lowercase();
        return SearchRequest {
            query: QueryKind::Infix { needle, field_mask },
            filter: FilterSpec::default(),
            limit,
            offset: 0,
            need_exact_total: true,
            need_facets: false,
            enable_proximity_boost: false,
            include_docs: false,
        };
    }

    if !rest.contains(' ') {
        if let Some(word) = rest.strip_prefix('~') {
            if !word.is_empty() && !word.contains('~') {
                return SearchRequest {
                    query: QueryKind::Fuzzy { term: word.to_lowercase(), max_dist: 1 },
                    filter: FilterSpec::default(),
                    limit,
                    offset: 0,
                    need_exact_total: false,
                    need_facets: false,
                    enable_proximity_boost: false,
                    include_docs: false,
                };
            }
        }
        if let Some((word, dist_str)) = rest.split_once('~') {
            if !word.is_empty() {
                let max_dist = dist_str.parse::<u8>().unwrap_or(1).clamp(1, 2);
                return SearchRequest {
                    query: QueryKind::Fuzzy { term: word.to_lowercase(), max_dist },
                    filter: FilterSpec::default(),
                    limit,
                    offset: 0,
                    need_exact_total: false,
                    need_facets: false,
                    enable_proximity_boost: false,
                    include_docs: false,
                };
            }
        }
    }

    let mut require_all = false;
    let mut explicit_or = false;
    let mut terms = Vec::new();
    for raw_tok in rest.split_whitespace() {
        if raw_tok == "OR" || raw_tok == "|" {
            explicit_or = true;
            continue;
        }
        if raw_tok == "AND" {
            require_all = true;
            continue;
        }
        for sub in raw_tok.split('|') {
            for part in sub.split(|c: char| !c.is_alphanumeric()) {
                if !part.is_empty() {
                    terms.push(part.to_lowercase());
                }
            }
        }
        if raw_tok.contains('|') {
            explicit_or = true;
        }
    }
    if explicit_or {
        require_all = false;
    }

    SearchRequest {
        query: QueryKind::Terms { terms, require_all, field_mask, highlight_body: false },
        filter: FilterSpec::default(),
        limit,
        offset: 0,
        need_exact_total: false,
        need_facets: false,
        enable_proximity_boost: true,
        include_docs: false,
    }
}
