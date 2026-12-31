//! The shape of a combined search: its limits, and what is no more than a simpler search.

use crate::analyzer::{
    as_typed, cjk_cluster_len, is_cjk_compound, is_cjk_start, lowercase, words_with_cont,
};
use crate::doc::{FieldMask, QueryKind, SearchRequest, MAX_PHRASE_WORDS};
use crate::fold::is_mark;
use crate::schema::IndexSchema;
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
        if let QueryKind::Phrase { terms, cjk_cont, .. } = query {
            if !cjk_cont.is_empty() && cjk_cont.len() != terms.len() {
                return Err(format!(
                    "invalid search: `cjk_cont` has {} flags for {} phrase words",
                    cjk_cont.len(),
                    terms.len()
                ));
            }
        }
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
        return is_cut
            .then(|| SearchRequest { query: simpler_phrase(req.query.clone()), ..req.clone() });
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

/// Normalizes multi-bigram CJK compounds (in structured `Terms`, `Phrase`, and `exclude_terms`)
/// and bidirectional CJK compound synonyms, then runs [`simplified_with`].
///
/// Fast-paths pure ASCII `Terms` queries when the index has no CJK compound synonyms with zero
/// allocations and no out-of-line call.
#[inline]
pub(crate) fn prepare_request(
    req: &SearchRequest,
    schema: &IndexSchema,
    typed_on: bool,
) -> Option<SearchRequest> {
    if !schema.synonyms.has_cjk_compounds() && req.exclude_terms.is_empty() {
        if let QueryKind::Terms { terms, .. } = &req.query {
            if terms.iter().all(|t| t.is_ascii()) {
                return None;
            }
        }
    }
    prepare_request_other(req, schema, typed_on)
}

#[inline(never)]
fn prepare_request_other(
    req: &SearchRequest,
    schema: &IndexSchema,
    typed_on: bool,
) -> Option<SearchRequest> {
    if needs_cjk_or_synonym_normalization(req, schema) {
        if let Some(normalized) = normalize_cjk_and_synonyms(req, schema) {
            return Some(simplified_with(&normalized, typed_on).unwrap_or(normalized));
        }
    }
    simplified_with(req, typed_on)
}

#[inline]
fn needs_cjk_or_synonym_normalization(req: &SearchRequest, schema: &IndexSchema) -> bool {
    let has_cjk_syn = schema.synonyms.has_cjk_compounds();
    if req.exclude_terms.iter().any(|t| !t.is_ascii()) {
        return true;
    }
    query_needs_normalization(&req.query, has_cjk_syn)
}

fn query_needs_normalization(query: &QueryKind, has_cjk_syn: bool) -> bool {
    match query {
        QueryKind::Terms { terms, .. } => has_cjk_syn || terms.iter().any(|t| !t.is_ascii()),
        QueryKind::Phrase { terms, .. } => terms.iter().any(|t| !t.is_ascii()),
        QueryKind::Prefix { prefer_exact: true, .. } => has_cjk_syn,
        QueryKind::Combined { all, any, none, prefer, .. } => {
            all.iter().chain(any).chain(prefer).any(|q| query_needs_normalization(q, has_cjk_syn))
                || none.iter().any(|q| query_needs_normalization(q, false))
        }
        _ => false,
    }
}

fn cjk_compound_phrase(text: &str, field_mask: FieldMask) -> QueryKind {
    let mut terms = Vec::new();
    let mut conts = Vec::new();
    for (w, cont) in words_with_cont(text) {
        terms.push(as_typed(w));
        conts.push(cont);
    }
    let cjk_cont = if conts.iter().any(|&c| c) { conts } else { Vec::new() };
    QueryKind::Phrase {
        terms,
        slop: 0,
        cjk_cont,
        open_start: false,
        open_end: false,
        field_mask,
        highlight: false,
    }
}

fn normalize_query(query: &QueryKind, schema: &IndexSchema, scored: bool) -> Option<QueryKind> {
    match query {
        QueryKind::Phrase {
            terms,
            slop,
            cjk_cont,
            open_start,
            open_end,
            field_mask,
            highlight,
        } => {
            let is_cut_mark = |c: char| is_mark(c) || matches!(c, '\u{FF9E}' | '\u{FF9F}');
            let cut_start_needs_expand = |term: &str| -> bool {
                let marks_len = term
                    .char_indices()
                    .find_map(|(i, c)| (!is_cut_mark(c)).then_some(i))
                    .unwrap_or(term.len());
                let after = &term[marks_len..];
                if after.chars().next().is_some_and(is_cjk_start) {
                    let c1 = cjk_cluster_len(after);
                    after[c1..].chars().next().is_some_and(is_cjk_start)
                } else {
                    false
                }
            };
            let any_expand = terms.iter().enumerate().any(|(i, t)| {
                if i == 0 && *open_start && t.starts_with(is_cut_mark) {
                    cut_start_needs_expand(t)
                } else {
                    is_cjk_compound(t)
                }
            });
            if !any_expand {
                return None;
            }
            let mut new_terms = Vec::with_capacity(terms.len() + 2);
            let mut new_conts = Vec::with_capacity(terms.len() + 2);
            for (i, term) in terms.iter().enumerate() {
                let base_cont = cjk_cont.get(i).copied().unwrap_or(false);
                if i == 0 && *open_start && term.starts_with(is_cut_mark) {
                    if cut_start_needs_expand(term) {
                        let marks_len = term
                            .char_indices()
                            .find_map(|(idx, c)| (!is_cut_mark(c)).then_some(idx))
                            .unwrap_or(term.len());
                        let after = &term[marks_len..];
                        let c1 = cjk_cluster_len(after);
                        new_terms.push(as_typed(&term[..marks_len + c1]));
                        new_conts.push(base_cont);
                        for (j, (w, c)) in words_with_cont(after).enumerate() {
                            new_terms.push(as_typed(w));
                            new_conts.push(c || j == 0);
                        }
                    } else {
                        new_terms.push(term.clone());
                        new_conts.push(base_cont);
                    }
                } else if is_cjk_compound(term) {
                    for (j, (w, c)) in words_with_cont(term).enumerate() {
                        new_terms.push(as_typed(w));
                        new_conts.push(if j == 0 { base_cont } else { c });
                    }
                } else {
                    new_terms.push(term.clone());
                    new_conts.push(base_cont);
                }
            }
            let new_cjk_cont = if new_conts.iter().any(|&c| c) { new_conts } else { Vec::new() };
            Some(QueryKind::Phrase {
                terms: new_terms,
                slop: *slop,
                cjk_cont: new_cjk_cont,
                open_start: *open_start,
                open_end: *open_end,
                field_mask: *field_mask,
                highlight: *highlight,
            })
        }
        QueryKind::Terms { terms, require_all, field_mask, highlight } => {
            let mut plain = Vec::new();
            let mut expanded = Vec::new();
            for term in terms {
                let compound = is_cjk_compound(term);
                let low = lowercase(term);
                let syn_expand = scored
                    && ((compound && schema.synonyms.has(&low))
                        || schema.synonyms.has_cjk_compound_synonym(&low));
                if !compound && !syn_expand {
                    plain.push(term.clone());
                    continue;
                }
                let mut single_alts = Vec::new();
                let mut phrase_alts = Vec::new();
                let mut push_alt = |alt: String| {
                    if is_cjk_compound(&alt) {
                        phrase_alts.push(cjk_compound_phrase(&alt, *field_mask));
                    } else if !alt.is_empty() && !single_alts.contains(&alt) {
                        single_alts.push(alt);
                    }
                };
                push_alt(term.clone());
                if scored && schema.synonyms.has(&low) {
                    for syn in schema.synonyms.words(&low).into_iter().skip(1) {
                        push_alt(syn);
                    }
                }
                if single_alts.is_empty() && phrase_alts.len() == 1 {
                    expanded.push(phrase_alts.pop().unwrap());
                } else {
                    let mut any = Vec::with_capacity(phrase_alts.len() + 1);
                    if !single_alts.is_empty() {
                        any.push(QueryKind::Terms {
                            terms: single_alts,
                            require_all: false,
                            field_mask: *field_mask,
                            highlight: false,
                        });
                    }
                    any.extend(phrase_alts);
                    expanded.push(combine(Lists { any, ..Lists::default() }));
                }
            }
            if expanded.is_empty() {
                return None;
            }
            let mut out = if *require_all {
                let mut all = Vec::with_capacity(expanded.len() + 1);
                if !plain.is_empty() {
                    all.push(QueryKind::Terms {
                        terms: plain,
                        require_all: true,
                        field_mask: *field_mask,
                        highlight: false,
                    });
                }
                all.extend(expanded);
                combine(Lists { all, ..Lists::default() })
            } else {
                let mut any = Vec::with_capacity(expanded.len() + 1);
                if !plain.is_empty() {
                    any.push(QueryKind::Terms {
                        terms: plain,
                        require_all: false,
                        field_mask: *field_mask,
                        highlight: false,
                    });
                }
                any.extend(expanded);
                combine(Lists { any, ..Lists::default() })
            };
            out.set_highlight(*highlight);
            Some(out)
        }
        QueryKind::Prefix { prefix, field_mask, highlight, prefer_exact: true } if scored => {
            let low = lowercase(prefix);
            if !schema.synonyms.has_cjk_compound_synonym(&low) {
                return None;
            }
            let mut any = vec![QueryKind::Prefix {
                prefix: prefix.clone(),
                field_mask: *field_mask,
                highlight: false,
                prefer_exact: true,
            }];
            for syn in schema.synonyms.words(&low).into_iter().skip(1) {
                if is_cjk_compound(&syn) {
                    any.push(cjk_compound_phrase(&syn, *field_mask));
                }
            }
            let mut out = combine(Lists { any, ..Lists::default() });
            out.set_highlight(*highlight);
            Some(out)
        }
        QueryKind::Combined { all, any, none, prefer, highlight } => {
            let norm_list = |list: &[QueryKind], scored: bool| -> (Vec<QueryKind>, bool) {
                let mut changed = false;
                let out = list
                    .iter()
                    .map(|q| match normalize_query(q, schema, scored) {
                        Some(n) => {
                            changed = true;
                            n
                        }
                        None => q.clone(),
                    })
                    .collect();
                (out, changed)
            };
            let (all, c1) = norm_list(all, scored);
            let (any, c2) = norm_list(any, scored);
            let (none, c3) = norm_list(none, false);
            let (prefer, c4) = norm_list(prefer, scored);
            if !(c1 || c2 || c3 || c4) {
                return None;
            }
            let mut out = combine(Lists { all, any, none, prefer });
            out.set_highlight(*highlight);
            Some(out)
        }
        _ => None,
    }
}

#[cold]
#[inline(never)]
fn normalize_cjk_and_synonyms(req: &SearchRequest, schema: &IndexSchema) -> Option<SearchRequest> {
    let query_opt = normalize_query(&req.query, schema, true);
    let has_compound_exclude = req.exclude_terms.iter().any(|t| is_cjk_compound(t));
    if query_opt.is_none() && !has_compound_exclude {
        return None;
    }
    let mut out = req.clone();
    if let Some(q) = query_opt {
        out.query = q;
    }
    if has_compound_exclude {
        let mut kept_excludes = Vec::with_capacity(out.exclude_terms.len());
        let mut extra_none = Vec::new();
        for term in take(&mut out.exclude_terms) {
            if is_cjk_compound(&term) {
                extra_none.push(cjk_compound_phrase(&term, FieldMask::All));
            } else {
                kept_excludes.push(term);
            }
        }
        out.exclude_terms = kept_excludes;
        if !extra_none.is_empty() {
            match &mut out.query {
                QueryKind::Combined { none, .. } => none.extend(extra_none),
                QueryKind::MatchAll => {
                    out.query = QueryKind::Combined {
                        all: Vec::new(),
                        any: Vec::new(),
                        none: extra_none,
                        prefer: Vec::new(),
                        highlight: false,
                    };
                }
                _ => {
                    let hl = out.query.highlights();
                    out.query.set_highlight(false);
                    let inner = replace(&mut out.query, QueryKind::MatchAll);
                    out.query = QueryKind::Combined {
                        all: vec![inner],
                        any: Vec::new(),
                        none: extra_none,
                        prefer: Vec::new(),
                        highlight: hl,
                    };
                }
            }
        }
    }
    Some(out)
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
        FieldMask::Heading => "@heading ",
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
