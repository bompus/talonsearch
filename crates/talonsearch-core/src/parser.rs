use crate::analyzer::lowercase;
use crate::doc::{FieldMask, QueryKind, SearchRequest, MAX_SEARCH_LIMIT};
use rustc_hash::FxHashSet;

fn parse_field_spec(spec: &str) -> FieldMask {
    let mut has_title = false;
    let mut has_code = false;
    let mut has_body = false;
    for part in spec.split([',', ' ']).filter(|s| !s.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "title" => has_title = true,
            "code" => has_code = true,
            "body" => has_body = true,
            _ => {}
        }
    }
    match (has_title, has_code, has_body) {
        (true, false, false) => FieldMask::Title,
        (false, true, false) => FieldMask::Code,
        (false, false, true) => FieldMask::Body,
        (true, true, false) => FieldMask::TitleAndCode,
        _ => FieldMask::All,
    }
}

/// Parse a user/Sphinx-like query string into a structured `SearchRequest`.
///
/// Supported syntax:
/// - `@title ...`, `@code ...`, `@body ...`, `@(title,code) ...` field scope prefix
/// - `""` or `*` match-all (filter/sort/facet only)
/// - `"exact phrase"` and `"slop phrase"~3` quoted phrase queries
/// - `prefix*` prefix wildcard query
/// - `*infix*` substring wildcard query (`*a*|*b*` / `*a* OR *b*` multi-infix OR; `*a* *b*` / `*a* AND *b*` multi-infix AND)
/// - `term~1` / `term~2` / `~term` fuzzy edit-distance query
/// - `-term` / `NOT term` boolean exclusion
/// - `term1 OR term2` / `term1 | term2` boolean OR
/// - `term1 AND term2` boolean AND (default for multi-term unquoted queries: OR with proximity boost)
pub fn parse_query(input: &str, limit: usize) -> SearchRequest {
    parse_noting_words(input, limit, |_| {})
}

/// `parse_query` that also gives `on_word` each word of a plain search, as a piece of `input`.
pub(crate) fn parse_noting_words<'q>(
    input: &'q str,
    limit: usize,
    mut on_word: impl FnMut(&'q str),
) -> SearchRequest {
    let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
    let mut rest = input.trim();
    let mut field_mask = FieldMask::All;
    let make_req = |query: QueryKind, exclude_terms: Vec<String>, enable_proximity_boost: bool| {
        SearchRequest {
            query,
            exclude_terms,
            limit,
            enable_proximity_boost,
            ..SearchRequest::default()
        }
    };

    if rest.is_empty() || rest == "*" {
        return make_req(QueryKind::MatchAll, Vec::new(), false);
    }

    if let Some(after_at) = rest.strip_prefix("@(") {
        if let Some(close) = after_at.find(')') {
            field_mask = parse_field_spec(&after_at[..close]);
            rest = after_at[close + 1..].trim();
        }
    } else if let Some(after_at) = rest.strip_prefix('@') {
        let split_at = after_at.find(char::is_whitespace).unwrap_or(after_at.len());
        let fname = &after_at[..split_at];
        if matches!(
            fname.to_ascii_lowercase().as_str(),
            "title" | "code" | "body" | "title_and_code"
        ) {
            field_mask = if fname.eq_ignore_ascii_case("title_and_code") {
                FieldMask::TitleAndCode
            } else {
                parse_field_spec(fname)
            };
            rest = after_at[split_at..].trim();
        }
    }

    if rest.is_empty() || rest == "*" {
        return make_req(QueryKind::MatchAll, Vec::new(), false);
    }

    // Quoted phrase with optional `~slop` suffix and optional trailing `-term` / `NOT term`.
    if let Some(after_open) = rest.strip_prefix('"') {
        if let Some(close_idx) = after_open.find('"') {
            let inner = &after_open[..close_idx];
            let mut tail = after_open[close_idx + 1..].trim();
            let mut slop = 0u32;
            if let Some(after_tilde) = tail.strip_prefix('~') {
                let end_num =
                    after_tilde.find(|c: char| !c.is_ascii_digit()).unwrap_or(after_tilde.len());
                if end_num > 0 {
                    slop = after_tilde[..end_num].parse::<u32>().unwrap_or(0).min(32);
                    tail = after_tilde[end_num..].trim();
                }
            }
            let mut exclude_terms = Vec::new();
            let mut tail_ok = true;
            let mut expect_not = false;
            for tok in tail.split_whitespace() {
                if tok == "NOT" {
                    expect_not = true;
                } else if expect_not {
                    expect_not = false;
                    let clean: String = tok.chars().filter(|c| c.is_alphanumeric()).collect();
                    let clean = lowercase(&clean);
                    if !clean.is_empty() {
                        exclude_terms.push(clean);
                    }
                } else if let Some(ex) = tok.strip_prefix('-') {
                    let clean: String = ex.chars().filter(|c| c.is_alphanumeric()).collect();
                    let clean = lowercase(&clean);
                    if !clean.is_empty() {
                        exclude_terms.push(clean);
                    }
                } else {
                    tail_ok = false;
                    break;
                }
            }
            if tail_ok {
                let terms: Vec<String> = inner
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|s| !s.is_empty())
                    .map(lowercase)
                    .collect();
                return make_req(
                    QueryKind::Phrase { terms, slop, field_mask, highlight_body: false },
                    exclude_terms,
                    false,
                );
            }
        }
    }

    if let Some((infix_kind, exclude_terms)) = try_parse_infix_query(rest, field_mask) {
        return make_req(infix_kind, exclude_terms, false);
    }

    if !rest.contains(' ')
        && !rest.starts_with('*')
        && !rest.starts_with('-')
        && rest.ends_with('*')
        && rest.len() >= 2
    {
        let pfx = lowercase(&rest[..rest.len() - 1]);
        if !pfx.is_empty() && pfx.chars().all(char::is_alphanumeric) {
            return make_req(
                QueryKind::Prefix { prefix: pfx, field_mask, highlight_body: false },
                Vec::new(),
                false,
            );
        }
    }

    if !rest.contains(' ') {
        if let Some(word) = rest.strip_prefix('~') {
            if !word.is_empty() && !word.contains('~') {
                return make_req(
                    QueryKind::Fuzzy { term: lowercase(word), max_dist: 1, field_mask },
                    Vec::new(),
                    false,
                );
            }
        }
        if let Some((word, dist_str)) = rest.split_once('~') {
            if !word.is_empty() {
                let max_dist = dist_str.parse::<u8>().unwrap_or(1).clamp(1, 2);
                return make_req(
                    QueryKind::Fuzzy { term: lowercase(word), max_dist, field_mask },
                    Vec::new(),
                    false,
                );
            }
        }
    }

    let mut require_all = false;
    let mut explicit_or = false;
    let mut expect_not = false;
    let mut terms = Vec::new();
    let mut exclude_terms = Vec::new();
    for raw_tok in rest.split_whitespace() {
        if raw_tok == "OR" || raw_tok == "|" {
            explicit_or = true;
            expect_not = false;
            continue;
        }
        if raw_tok == "AND" {
            require_all = true;
            expect_not = false;
            continue;
        }
        if raw_tok == "NOT" {
            expect_not = true;
            continue;
        }
        if expect_not {
            expect_not = false;
            for part in raw_tok.split(|c: char| !c.is_alphanumeric()) {
                if !part.is_empty() {
                    exclude_terms.push(lowercase(part));
                }
            }
            continue;
        }
        if let Some(ex) = raw_tok.strip_prefix('-') {
            if !ex.is_empty() {
                for part in ex.split(|c: char| !c.is_alphanumeric()) {
                    if !part.is_empty() {
                        exclude_terms.push(lowercase(part));
                    }
                }
                continue;
            }
        }
        for sub in raw_tok.split('|') {
            for part in sub.split(|c: char| !c.is_alphanumeric()) {
                if !part.is_empty() {
                    on_word(part);
                    terms.push(lowercase(part));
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

    if terms.is_empty() && !exclude_terms.is_empty() {
        return make_req(QueryKind::MatchAll, exclude_terms, false);
    }

    make_req(
        QueryKind::Terms { terms, require_all, field_mask, highlight_body: false },
        exclude_terms,
        true,
    )
}

/// Parses single-infix (`*needle*`) and multi-term infix (`*a*|*b*` OR, `*a* *b*` / `*a* AND *b*`
/// AND) queries with optional `-term` / `NOT term` exclusions. Returns `None` if any positive
/// token is not a valid `*needle*` wildcard (`len >= 2`, no internal `*`).
fn try_parse_infix_query(rest: &str, field_mask: FieldMask) -> Option<(QueryKind, Vec<String>)> {
    if !rest.contains('*') {
        return None;
    }
    let mut needles: Vec<String> = Vec::new();
    let mut seen = FxHashSet::default();
    let mut exclude_terms: Vec<String> = Vec::new();
    let mut saw_or = false;
    let mut expect_not = false;

    for raw_tok in rest.split_whitespace() {
        if raw_tok == "OR" || raw_tok == "|" {
            saw_or = true;
            expect_not = false;
            continue;
        }
        if raw_tok == "AND" {
            expect_not = false;
            continue;
        }
        if raw_tok == "NOT" {
            expect_not = true;
            continue;
        }
        if expect_not {
            expect_not = false;
            for part in raw_tok.split(|c: char| !c.is_alphanumeric()) {
                if !part.is_empty() {
                    exclude_terms.push(lowercase(part));
                }
            }
            continue;
        }
        if let Some(ex) = raw_tok.strip_prefix('-') {
            if !ex.is_empty() {
                for part in ex.split(|c: char| !c.is_alphanumeric()) {
                    if !part.is_empty() {
                        exclude_terms.push(lowercase(part));
                    }
                }
                continue;
            }
        }
        if raw_tok.contains('|') {
            saw_or = true;
        }
        let mut matched_any = false;
        for sub in raw_tok.split('|').filter(|s| !s.is_empty()) {
            let inner = sub.strip_prefix('*').and_then(|s| s.strip_suffix('*'))?;
            if inner.len() < 2 || inner.contains('*') {
                return None;
            }
            let low = lowercase(inner);
            if seen.insert(low.clone()) {
                needles.push(low);
            }
            matched_any = true;
        }
        if !matched_any {
            return None;
        }
    }

    if needles.is_empty() {
        return None;
    }
    if needles.len() == 1 {
        return Some((
            QueryKind::Infix { needle: needles.pop().unwrap(), field_mask, highlight_body: false },
            exclude_terms,
        ));
    }
    Some((
        QueryKind::InfixTerms { needles, require_all: !saw_or, field_mask, highlight_body: false },
        exclude_terms,
    ))
}
