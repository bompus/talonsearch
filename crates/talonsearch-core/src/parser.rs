use crate::analyzer::{as_typed, lowercase, words};
use crate::doc::{FieldMask, QueryKind, SearchRequest, MAX_SEARCH_LIMIT};
use crate::fold::in_word;
use crate::text_query::{self, BuiltIn, Read, Tree};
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
    if let Some((query, exclude_terms)) = as_written(input, &mut on_word) {
        let enable_proximity_boost = matches!(query, QueryKind::Terms { .. });
        return SearchRequest {
            query,
            exclude_terms,
            limit,
            enable_proximity_boost,
            ..SearchRequest::default()
        };
    }
    parse_tolerantly(input, limit, on_word)
}

/// Reads a text with signs that `text_query` understands and a search does not take yet.
fn parse_tolerantly<'q>(
    input: &'q str,
    limit: usize,
    mut on_word: impl FnMut(&'q str),
) -> SearchRequest {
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
                    exclude(tok, &mut exclude_terms);
                } else if let Some(ex) = tok.strip_prefix('-') {
                    exclude(ex, &mut exclude_terms);
                } else {
                    tail_ok = false;
                    break;
                }
            }
            if tail_ok {
                let terms: Vec<String> = words(inner).map(as_typed).collect();
                return make_req(
                    QueryKind::Phrase { terms, slop, field_mask, highlight: false },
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
        let pfx = as_typed(&rest[..rest.len() - 1]);
        if !pfx.is_empty() && pfx.chars().all(in_word) {
            return make_req(
                QueryKind::Prefix { prefix: pfx, field_mask, highlight: false },
                Vec::new(),
                false,
            );
        }
    }

    if !rest.contains(' ') {
        if let Some(word) = rest.strip_prefix('~') {
            if !word.is_empty() && !word.contains('~') {
                return make_req(
                    QueryKind::Fuzzy {
                        term: as_typed(word),
                        max_dist: 1,
                        field_mask,
                        highlight: false,
                    },
                    Vec::new(),
                    false,
                );
            }
        }
        if let Some((word, dist_str)) = rest.split_once('~') {
            if !word.is_empty() {
                let max_dist = dist_str.parse::<u8>().unwrap_or(1).clamp(1, 2);
                return make_req(
                    QueryKind::Fuzzy {
                        term: as_typed(word),
                        max_dist,
                        field_mask,
                        highlight: false,
                    },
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
            exclude(raw_tok, &mut exclude_terms);
            continue;
        }
        if let Some(ex) = raw_tok.strip_prefix('-') {
            if !ex.is_empty() {
                exclude(ex, &mut exclude_terms);
                continue;
            }
        }
        for sub in raw_tok.split('|') {
            for part in words(sub) {
                on_word(part);
                terms.push(as_typed(part));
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
        QueryKind::Terms { terms, require_all, field_mask, highlight: false },
        exclude_terms,
        true,
    )
}

/// The search that a simple text without a wrong sign stands for.
fn as_written<'q>(
    text: &'q str,
    on_word: &mut impl FnMut(&'q str),
) -> Option<(QueryKind, Vec<String>)> {
    let read = text_query::read(text, &BuiltIn);
    let Read { tree: Tree::One(query), exclude_terms, note: None, words, simple: true, pieces } =
        read
    else {
        return None;
    };
    // `* *` finds nothing yet.
    if query == QueryKind::MatchAll && exclude_terms.is_empty() && pieces > 1 {
        return None;
    }
    if matches!(query, QueryKind::Terms { .. }) {
        words.into_iter().for_each(on_word);
    }
    Some((query, exclude_terms))
}

/// Adds the words of `token`, which punctuation can separate, to the excluded ones.
fn exclude(token: &str, exclude_terms: &mut Vec<String>) {
    exclude_terms.extend(words(token).map(as_typed));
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
            exclude(raw_tok, &mut exclude_terms);
            continue;
        }
        if let Some(ex) = raw_tok.strip_prefix('-') {
            if !ex.is_empty() {
                exclude(ex, &mut exclude_terms);
                continue;
            }
        }
        if raw_tok.contains('|') {
            saw_or = true;
        }
        let mut matched_any = false;
        for sub in raw_tok.split('|').filter(|s| !s.is_empty()) {
            let inner = sub.strip_prefix('*').and_then(|s| s.strip_suffix('*'))?;
            let low = lowercase(inner);
            if low.len() < 2 || low.contains('*') {
                return None;
            }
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
            QueryKind::Infix { needle: needles.pop().unwrap(), field_mask, highlight: false },
            exclude_terms,
        ));
    }
    Some((
        QueryKind::InfixTerms { needles, require_all: !saw_or, field_mask, highlight: false },
        exclude_terms,
    ))
}

#[cfg(test)]
mod tests {
    use super::{as_written, parse_query, parse_tolerantly};
    use crate::text_query::{read, BuiltIn};
    use crate::{DocMapper, IndexSchema};

    /// The next number of a fixed row of them.
    fn next(state: &mut u64) -> usize {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 8) as usize
    }

    /// `text_query` reads what `strict_syntax` lets through as it was always read, and nothing else
    /// is taken from it yet.
    #[test]
    fn simple_texts_are_read_as_before() {
        const PIECES: [&str; 30] = [
            "a",
            "b-c",
            "B",
            "-",
            "NOT",
            "AND",
            "OR",
            "|",
            "(",
            ")",
            "\"",
            "*",
            "*hi*",
            "~",
            "~1",
            "*jk",
            "@title",
            "@(title,code)",
            "@Body",
            "@nope",
            "title:x",
            "!",
            ":)",
            "f(x)",
            "\"d e\"",
            "\"",
            "é",
            "@",
            ",",
            "not",
        ];
        let mapper = DocMapper::new(&IndexSchema::default());
        let mut passed = 0usize;
        let mut check = |text: &str| {
            let (mut words, mut new_words) = (Vec::new(), Vec::new());
            let old = parse_tolerantly(text, 5, |w| words.push(w));
            let is_right = crate::syntax::check(text, &old, &mapper).is_ok();
            let new = as_written(text, &mut |w| new_words.push(w));
            let why = read(text, &BuiltIn).note.map(|n| (n.piece, n.why));
            assert_eq!(new.is_some(), is_right, "{text:?}: {why:?}");
            if let Some(new) = new {
                assert_eq!(new, (old.query, old.exclude_terms), "{text:?}");
                assert_eq!(new_words, words, "{text:?}");
                passed += 1;
            }
        };
        for a in PIECES {
            for b in PIECES {
                for c in PIECES {
                    for gaps in 0..4 {
                        let gap = |i: usize| if gaps >> i & 1 == 0 { " " } else { "" };
                        check(&format!("{a}{}{b}{}{c}", gap(0), gap(1)));
                    }
                }
            }
        }
        let mut state = 7;
        for _ in 0..if cfg!(debug_assertions) { 300_000 } else { 5_000_000 } {
            let mut text = String::new();
            for _ in 0..3 + next(&mut state) % 7 {
                text.push_str(PIECES[next(&mut state) % PIECES.len()]);
                text.push_str(if next(&mut state) % 3 == 0 { "" } else { " " });
            }
            check(&text);
        }
        assert!(passed > 10_000, "{passed}");
    }

    #[test]
    fn excluded_words_are_split_at_punctuation_after_any_search() {
        for start in ["mug", "\"red mug\"", "\"red mug\"~2", "*mu* *ed*"] {
            let req = parse_query(&format!("{start} -E-mail NOT a_b"), 5);
            assert_eq!(req.exclude_terms, ["e", "mail", "a", "b"], "{start}");
        }
    }
}
