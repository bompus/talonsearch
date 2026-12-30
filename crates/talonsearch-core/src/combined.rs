//! The shape of a combined search: its limits, and what is no more than a simpler search.

use crate::analyzer::lowercase;
use crate::doc::{FieldMask, QueryKind, SearchRequest, MAX_PHRASE_WORDS};
use std::mem::{replace, take};

/// Phrases, patterns and lists of words in one combined search. Each reads lists of its own.
pub const MAX_PARTS: usize = 32;
/// How deep one `combined` can stand inside another, the outermost counted.
pub const MAX_DEPTH: usize = 8;

/// What must match, what can, and what must not. `prefer` only raises a document.
#[derive(Default)]
pub(crate) struct Lists {
    pub(crate) all: Vec<QueryKind>,
    pub(crate) any: Vec<QueryKind>,
    pub(crate) none: Vec<QueryKind>,
    pub(crate) prefer: Vec<QueryKind>,
}

impl Lists {
    pub(crate) fn into_query(self, highlight: bool) -> QueryKind {
        let Self { all, any, none, prefer } = self;
        QueryKind::Combined { all, any, none, prefer, highlight }
    }
}

#[derive(Default)]
struct Size {
    parts: usize,
    words: usize,
    phrase_words: usize,
}

/// How many parts a cut end of a phrase counts as. Few letters stand for so many words that each search
/// can have only a few such ends.
fn cut_end(letters: &str) -> usize {
    match lowercase(letters).chars().count() {
        0 | 1 => 8,
        2 | 3 => 4,
        _ => 1,
    }
}

fn add_up(query: &QueryKind, depth: usize, size: &mut Size) -> Result<(), String> {
    if depth > 0 && query.highlights() {
        return Err(
            "invalid search: `highlight` belongs in the outermost `combined`, for all parts"
                .to_owned(),
        );
    }
    let QueryKind::Combined { all, any, none, prefer, .. } = query else {
        // It is a pattern, as the text `"a*"` is `a*`.
        if matches!(query, QueryKind::Phrase { terms, open_end: true, .. } if terms.len() == 1) {
            size.words += 1;
            size.parts += 1;
            return Ok(());
        }
        let words = query.word_count();
        size.words += words;
        // Each substring reads lists of its own, and so does each cut end of a phrase.
        size.parts += match query {
            QueryKind::InfixTerms { .. } => words.max(1),
            QueryKind::Phrase { terms, open_start, open_end, .. } => {
                let start = terms.first().filter(|_| *open_start).map_or(0, |t| cut_end(t));
                start + terms.last().filter(|_| *open_end).map_or(0, |t| cut_end(t))
            }
            .max(1),
            _ => 1,
        };
        if let QueryKind::Phrase { .. } = query {
            size.phrase_words += words;
        }
        return Ok(());
    };
    if depth == MAX_DEPTH {
        return Err(format!(
            "invalid search: its groups are inside each other more than {MAX_DEPTH} deep"
        ));
    }
    if [all, any, none, prefer].iter().all(|l| l.is_empty()) {
        return Err(
            "invalid search: a `combined` needs something in `all`, `any`, `none` or `prefer`"
                .to_owned(),
        );
    }
    let mut parts = all.iter().chain(any).chain(none).chain(prefer);
    parts.try_for_each(|p| add_up(p, depth + 1, size))
}

/// How many words a combined search has, unless it is larger than one can be.
pub(crate) fn words_in(query: &QueryKind) -> Result<usize, String> {
    let mut size = Size::default();
    add_up(query, 0, &mut size)?;
    let Size { parts, words, phrase_words } = size;
    if parts > MAX_PARTS {
        return Err(format!("invalid search: it has {parts} parts; the most is {MAX_PARTS}. A phrase, a pattern or a list of words is one part, and an end of a phrase cut with `*` to three letters or fewer is several"));
    }
    if phrase_words > MAX_PHRASE_WORDS {
        return Err(format!(
            "invalid search: it has {phrase_words} words in phrases; the most is {MAX_PHRASE_WORDS}"
        ));
    }
    Ok(words)
}

/// How many `combined` are inside each other.
pub(crate) fn depth(query: &QueryKind) -> usize {
    match query {
        QueryKind::Combined { all, any, none, prefer, .. } => {
            let parts = all.iter().chain(any).chain(none).chain(prefer);
            1 + parts.map(depth).max().unwrap_or(0)
        }
        _ => 0,
    }
}

/// Puts what a list inside `list` has in its place, where that means the same.
fn splice(list: &mut Vec<QueryKind>, in_all: bool) {
    if !list.iter().any(|q| matches!(q, QueryKind::Combined { .. })) {
        return;
    }
    for mut query in take(list) {
        match &mut query {
            QueryKind::Combined { all, any, none, prefer, .. }
                if none.is_empty() && prefer.is_empty() =>
            {
                let (same, other) = if in_all { (all, any) } else { (any, all) };
                if other.is_empty() {
                    list.append(same);
                } else {
                    list.push(query);
                }
            }
            _ => list.push(query),
        }
    }
}

/// Stands for a whole search with groups that are too deep: `check_size` refuses it, and without that
/// it finds nothing.
pub(crate) fn too_deep() -> QueryKind {
    let nothing = QueryKind::Terms {
        terms: Vec::new(),
        require_all: false,
        field_mask: FieldMask::All,
        highlight: false,
    };
    (0..=MAX_DEPTH)
        .fold(nothing, |inner, _| Lists { all: vec![inner], ..Lists::default() }.into_query(false))
}

/// The search with these lists, or its only part.
pub(crate) fn combine(mut lists: Lists) -> QueryKind {
    splice(&mut lists.all, true);
    splice(&mut lists.any, false);
    let Lists { all, any, none, prefer } = &mut lists;
    if none.is_empty() && prefer.is_empty() && all.len() + any.len() == 1 {
        return all.pop().or_else(|| any.pop()).unwrap_or(QueryKind::MatchAll);
    }
    // One group too many is enough to refuse the search, and more could end the stack.
    if all.iter().chain(&*any).chain(&*none).chain(&*prefer).any(|q| depth(q) >= MAX_DEPTH) {
        return too_deep();
    }
    lists.into_query(false)
}

/// A phrase of one word that is cut at its end is a search for the start of a word, and one that is cut
/// at both ends for a part of it.
pub(crate) fn simpler_phrase(query: QueryKind) -> QueryKind {
    match query {
        QueryKind::Phrase {
            mut terms, open_start, open_end: true, field_mask, highlight, ..
        } if terms.len() == 1 => {
            let word = terms.remove(0);
            if open_start {
                QueryKind::Infix { needle: word, field_mask, highlight }
            } else {
                QueryKind::Prefix { prefix: word, field_mask, highlight, prefer_exact: false }
            }
        }
        _ => query,
    }
}

fn simplify(query: QueryKind) -> QueryKind {
    let query = simpler_phrase(query);
    let QueryKind::Combined { all, any, none, prefer, .. } = query else {
        return query;
    };
    let each = |list: Vec<QueryKind>| list.into_iter().map(simplify).collect();
    combine(Lists { all: each(all), any: each(any), none: each(none), prefer: each(prefer) })
}

/// `req` as a search of another kind where it finds the same with the same scores, and otherwise
/// without needless groups. `None` when it is of another kind already.
pub(crate) fn simplified_with(req: &SearchRequest, typed_on: bool) -> Option<SearchRequest> {
    let QueryKind::Combined { highlight, .. } = &req.query else {
        let is_cut = matches!(&req.query, QueryKind::Phrase { terms, open_end: true, .. } if terms.len() == 1);
        if is_cut {
            return Some(SearchRequest { query: simpler_phrase(req.query.clone()), ..req.clone() });
        }
        if let QueryKind::Prefix { highlight, prefer_exact: true, .. } = &req.query {
            let mut inner = req.query.clone();
            inner.set_highlight(false);
            let query = Lists { all: vec![inner], ..Lists::default() }.into_query(*highlight);
            return Some(SearchRequest { query, ..req.clone() });
        }
        return None;
    };
    let mut req = SearchRequest { query: simplify(req.query.clone()), ..req.clone() };
    if let QueryKind::Combined { all, any, none, prefer, .. } = &mut req.query {
        none.retain_mut(|q| match q {
            QueryKind::Terms { terms, require_all, field_mask: FieldMask::All, .. }
                if !*require_all || terms.len() == 1 =>
            {
                req.exclude_terms.append(terms);
                false
            }
            _ => true,
        });
        if none.is_empty() {
            let (all, any, prefer) = (take(all), take(any), take(prefer));
            req.query = if all.is_empty() && any.is_empty() && prefer.is_empty() {
                QueryKind::MatchAll
            } else {
                combine(Lists { all, any, prefer, none: Vec::new() })
            };
        }
    }
    let changes = match &req.query {
        QueryKind::Combined { .. } | QueryKind::MatchAll => false,
        // An explanation has the parts of a combined search, and combined searches do not rank by typed form.
        QueryKind::Terms { .. } => req.explain || typed_on,
        QueryKind::Phrase { .. } => req.explain,
        // Alone, all words that a pattern stands for count, and in a combined search the best.
        _ => true,
    };
    if changes {
        let all = vec![replace(&mut req.query, QueryKind::MatchAll)];
        req.query = Lists { all, ..Lists::default() }.into_query(false);
    }
    req.query.set_highlight(*highlight);
    Some(req)
}

#[cfg(test)]
pub(crate) fn simplified(req: &SearchRequest) -> Option<SearchRequest> {
    simplified_with(req, false)
}

/// Calls `each` with the plain words of every list, whether they are left out, and what `none` of the
/// lists around them, the outermost first, leaves out beside them.
pub(crate) fn plain_words<'a>(
    query: &'a QueryKind,
    excluded: bool,
    beside: &mut Vec<&'a QueryKind>,
    each: &mut impl FnMut(&'a [String], FieldMask, bool, &[&'a QueryKind]),
) {
    match query {
        QueryKind::Terms { terms, field_mask, .. } => each(terms, *field_mask, excluded, beside),
        QueryKind::Combined { all, any, none, prefer, .. } => {
            let before = beside.len();
            beside.extend(none);
            for part in all.iter().chain(any).chain(prefer) {
                plain_words(part, excluded, beside, each);
            }
            beside.truncate(before);
            for part in none {
                plain_words(part, true, beside, each);
            }
        }
        _ => {}
    }
}

/// `text` as it is written to look for it in some fields.
pub(crate) fn in_fields(fields: FieldMask, text: &str) -> String {
    let fields = match fields {
        FieldMask::All => "",
        FieldMask::TitleAndCode => "@(title,code) ",
        FieldMask::Title => "@title ",
        FieldMask::Code => "@code ",
        FieldMask::Body => "@body ",
    };
    format!("{fields}{text}")
}

/// How a part of a search is typed.
pub(crate) fn text_of(part: &QueryKind) -> String {
    let join = |words: &[String], all| words.join(if all { " AND " } else { " " });
    let text = match part {
        QueryKind::Terms { terms, require_all, .. } => join(terms, *require_all),
        QueryKind::Phrase { terms, slop, open_start, open_end, .. } => {
            let [start, end] = [open_start, open_end].map(|open| if *open { "*" } else { "" });
            let slop = if *slop == 0 { String::new() } else { format!("~{slop}") };
            format!("\"{start}{}{end}\"{slop}", terms.join(" "))
        }
        QueryKind::Prefix { prefix, .. } => format!("{prefix}*"),
        QueryKind::Infix { needle, .. } => format!("*{needle}*"),
        QueryKind::InfixTerms { needles, require_all, .. } => {
            let parts: Vec<String> = needles.iter().map(|n| format!("*{n}*")).collect();
            parts.join(if *require_all { " AND " } else { " | " })
        }
        QueryKind::Fuzzy { term, max_dist, .. } => format!("{term}~{max_dist}"),
        QueryKind::MatchAll | QueryKind::Combined { .. } => "*".to_owned(),
    };
    in_fields(part.field_mask(), &text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn read(query: Value) -> SearchRequest {
        let query = serde_json::from_value(query).unwrap();
        SearchRequest { query, ..SearchRequest::default() }
    }

    fn words(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("w{i}")).collect()
    }

    #[test]
    fn a_search_over_a_limit_is_refused_and_one_at_it_passes() {
        let start = |n: usize| json!({ "kind": "prefix", "prefix": format!("a{n}") });
        let starts = |n: usize| (0..n).map(start).collect::<Vec<_>>();
        let phrase = |n: usize| json!({ "kind": "phrase", "terms": words(n) });
        let list = |n: usize| json!({ "kind": "terms", "terms": words(n) });
        let nest = |n: usize| {
            (0..n)
                .fold(start(0), |inner, i| json!({ "kind": "combined", "any": [inner, start(i)] }))
        };
        let parts = |n: usize| json!({ "kind": "infix_terms", "needles": words(n) });
        let any = |parts: Vec<Value>| json!({ "kind": "combined", "any": parts });
        let cut = |start: &str, end: &str| json!({ "kind": "phrase", "terms": [start, end], "open_start": true, "open_end": true });
        let one = |word: &str, start: bool, end: bool| json!({ "kind": "phrase", "terms": [word], "open_start": start, "open_end": end });
        for (query, why) in [
            (any((0..16).map(|i| cut("mily", &format!("lea{i}"))).collect()), ""),
            (any((0..17).map(|i| cut("mily", &format!("lea{i}"))).collect()), "34 parts"),
            (any((0..4).map(|i| cut("ing", &format!("t{i}"))).collect()), ""),
            (any((0..5).map(|i| cut("ing", &format!("t{i}"))).collect()), "40 parts"),
            (any(vec![cut("s", "a"), cut("e", "t")]), ""),
            (any(vec![cut("s", "a"), cut("e", "t"), start(1)]), "33 parts"),
            (cut("s", "a"), ""),
            (any((0..32).map(|i| one(&format!("{i}"), i % 2 == 0, true)).collect()), ""),
            (any((0..33).map(|i| one(&format!("{i}"), i % 2 == 0, true)).collect()), "33 parts"),
            (any((0..4).map(|_| one("s", true, false)).collect()), ""),
            (any((0..5).map(|_| one("s", true, false)).collect()), "40 parts"),
            (any(starts(32)), ""),
            (any(starts(33)), "33 parts; the most is 32"),
            (json!({ "kind": "combined", "all": starts(16), "none": starts(17) }), "33 parts"),
            (any(vec![parts(31), start(1)]), ""),
            (any(vec![parts(32), start(1)]), "33 parts"),
            (any(vec![phrase(128), phrase(128)]), ""),
            (any(vec![phrase(128), phrase(129)]), "257 words in phrases; the most is 256"),
            (any(vec![list(1023), start(1)]), ""),
            (any(vec![list(1024), start(1)]), "1025 words; the most is 1024"),
            (nest(8), ""),
            (nest(9), "more than 8 deep"),
            (nest(60), "more than 8 deep"),
            (json!({ "kind": "combined" }), "needs something in"),
            (json!({ "kind": "combined", "all": [{ "kind": "combined" }] }), "needs something in"),
            (
                any(vec![json!({ "kind": "prefix", "prefix": "a", "highlight": true })]),
                "outermost `combined`",
            ),
        ] {
            let error = read(query.clone()).check_size().err().unwrap_or_default();
            assert!(error.contains(why) && error.is_empty() == why.is_empty(), "{error}: {query}");
        }
        let wrong = json!({ "kind": "combined", "al": [] });
        let error = serde_json::from_value::<QueryKind>(wrong).unwrap_err().to_string();
        assert!(error.contains("unknown field `al`"), "{error}");
    }

    #[test]
    fn a_tree_that_is_no_more_than_another_search_becomes_one() {
        let word = |w: &str| json!({ "kind": "terms", "terms": [w], "require_all": false, "field_mask": "all", "highlight": false });
        let start =
            json!({ "kind": "prefix", "prefix": "a", "field_mask": "all", "highlight": false });
        let terms = |w: &[&str], require_all: bool| json!({ "kind": "terms", "terms": w, "require_all": require_all, "field_mask": "all", "highlight": false });
        let phrase = json!({ "kind": "phrase", "terms": ["a", "b"], "slop": 0, "field_mask": "all", "highlight": false });
        let combined = |lists: Value| {
            let mut all = json!({ "kind": "combined", "all": [], "any": [], "none": [], "prefer": [], "highlight": false });
            all.as_object_mut().unwrap().extend(lists.as_object().unwrap().clone());
            all
        };
        let of = |lists: Value| {
            let mut lists = lists;
            lists["kind"] = json!("combined");
            lists
        };
        for (query, simpler, excluded) in [
            (of(json!({ "all": [phrase] })), phrase.clone(), vec![]),
            (of(json!({ "any": [of(json!({ "all": [phrase] }))] })), phrase.clone(), vec![]),
            (
                of(json!({ "any": [word("a"), word("b"), word("a")] })),
                combined(json!({ "any": [word("a"), word("b"), word("a")] })),
                vec![],
            ),
            (
                of(json!({ "all": [word("a"), of(json!({ "all": [word("b"), word("a")] }))] })),
                combined(json!({ "all": [word("a"), word("b"), word("a")] })),
                vec![],
            ),
            (
                of(json!({ "any": [start], "none": [word("c")] })),
                combined(json!({ "all": [start] })),
                vec!["c"],
            ),
            (
                of(json!({ "all": [terms(&["a", "b"], true)], "none": [word("c")] })),
                terms(&["a", "b"], true),
                vec!["c"],
            ),
            (
                of(json!({ "none": [word("a"), word("b")] })),
                json!({ "kind": "match_all" }),
                vec!["a", "b"],
            ),
            (
                of(json!({ "none": [phrase, word("b")] })),
                combined(json!({ "none": [phrase] })),
                vec!["b"],
            ),
            (
                of(json!({ "all": [phrase, phrase], "prefer": [word("a"), word("b")] })),
                combined(json!({ "all": [phrase, phrase], "prefer": [word("a"), word("b")] })),
                vec![],
            ),
        ] {
            let read = read(query.clone());
            read.check_size().unwrap();
            let found = simplified(&read).unwrap();
            assert_eq!(serde_json::to_value(&found.query).unwrap(), simpler, "{query}");
            assert_eq!(found.exclude_terms, excluded, "{query}");
            let explained = simplified(&SearchRequest { explain: true, ..read }).unwrap();
            let is_combined = matches!(explained.query, QueryKind::Combined { .. });
            assert_eq!(is_combined, simpler["kind"] != "match_all", "{query}");
        }
        assert!(simplified(&read(phrase)).is_none());
    }
}
