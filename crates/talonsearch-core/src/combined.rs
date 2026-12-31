//! The shape of a combined search: its limits, and what is no more than a simpler search.

use crate::analyzer::{
    as_typed, cjk_cluster_len, cjk_expanded_len, is_cjk, is_cjk_compound, is_cjk_start, lowercase,
    words, words_grouped_cjk, words_with_cont,
};
use crate::doc::{FieldMask, QueryKind, SearchRequest, MAX_PHRASE_WORDS};
use crate::fold::is_mark;
use crate::keyed::KeyedSet;
use crate::schema::IndexSchema;
use std::io;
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

#[derive(Clone, Copy, Default)]
pub(crate) struct Size {
    pub(crate) parts: usize,
    pub(crate) words: usize,
    pub(crate) phrase_words: usize,
}

/// If `word` is a mixed-script compound ending in a non-CJK tail of at least 2 folded characters
/// (such as `"東京tower"` or `"東京tow"`), returns `Some((head, tail))`.
pub(crate) fn split_mixed_prefix_tail(word: &str) -> Option<(&str, &str)> {
    if !is_cjk_compound(word) {
        return None;
    }
    let tail = words_grouped_cjk(word).last()?;
    if tail.as_ptr().addr() + tail.len() != word.as_ptr().addr() + word.len() {
        return None;
    }
    if tail.chars().next().is_some_and(is_cjk_start) {
        return None;
    }
    lowercase(tail).chars().nth(1).is_some().then(|| (&word[..word.len() - tail.len()], tail))
}

/// Part cost of a CJK compound that expands into `cjk_compound_phrase_open`, including cut-end
/// weight when the opening or closing token is not a 2-cluster CJK bigram.
fn cjk_open_phrase_parts(text: &str, want_open_start: bool, want_open_end: bool) -> usize {
    let mut first: Option<&str> = None;
    let mut last: Option<&str> = None;
    for (w, _) in words_with_cont(text) {
        if first.is_none() {
            first = Some(w);
        }
        last = Some(w);
    }
    let start = first.filter(|t| want_open_start && !is_cjk_bigram(t)).map_or(0, cut_end);
    let end = last.filter(|t| want_open_end && !is_cjk_bigram(t)).map_or(0, cut_end);
    (start + end).max(1)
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

fn add_up(query: &QueryKind, depth: usize, in_none: bool, size: &mut Size) -> Result<(), String> {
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
        if matches!(query, QueryKind::Phrase { terms, open_end: true, .. } if terms.len() == 1 && !is_cjk_compound(&terms[0]))
        {
            size.words += 1;
            size.parts += 1;
            return Ok(());
        }
        match query {
            QueryKind::MatchAll => {
                if depth > 0 {
                    size.parts += 1;
                }
                return Ok(());
            }
            QueryKind::Terms { terms, .. } => {
                let words: usize = terms.iter().map(|t| cjk_expanded_len(t)).sum();
                size.words += words;
                if in_none {
                    let mut compounds = 0usize;
                    for t in terms {
                        if is_cjk_compound(t) {
                            compounds += 1;
                            size.phrase_words += cjk_expanded_len(t);
                        }
                    }
                    let plain = terms.len() - compounds;
                    size.parts += (compounds + usize::from(plain > 0)).max(1);
                } else {
                    size.parts += 1;
                }
                return Ok(());
            }
            QueryKind::Phrase { terms, open_start, open_end, .. } => {
                let words: usize = terms.iter().map(|t| cjk_expanded_len(t)).sum();
                size.words += words;
                size.phrase_words += words;
                let start = terms.first().filter(|_| *open_start).map_or(0, |t| cut_end(t));
                let end = terms.last().filter(|_| *open_end).map_or(0, |t| cut_end(t));
                size.parts += (start + end).max(1);
                return Ok(());
            }
            QueryKind::Prefix { prefix, prefer_exact, .. } => {
                if is_cjk_compound(prefix) {
                    let words = cjk_expanded_len(prefix);
                    size.words += words;
                    if *prefer_exact && split_mixed_prefix_tail(prefix).is_some() {
                        size.parts += 2;
                    } else {
                        size.phrase_words += words;
                        size.parts += cjk_open_phrase_parts(prefix, false, true);
                    }
                } else {
                    size.words += 1;
                    size.parts += 1;
                }
                return Ok(());
            }
            QueryKind::Infix { needle, .. } => {
                if is_cjk_compound(needle) {
                    let words = cjk_expanded_len(needle);
                    size.words += words;
                    size.phrase_words += words;
                    size.parts += cjk_open_phrase_parts(needle, true, true);
                } else {
                    size.words += 1;
                    size.parts += 1;
                }
                return Ok(());
            }
            QueryKind::InfixTerms { needles, .. } => {
                let mut seen: KeyedSet<String> = KeyedSet::default();
                let mut words = 0usize;
                let mut parts = 0usize;
                for n in needles {
                    if !seen.insert(lowercase(n)) {
                        continue;
                    }
                    if is_cjk_compound(n) {
                        let len = cjk_expanded_len(n);
                        words += len;
                        size.phrase_words += len;
                        parts += cjk_open_phrase_parts(n, true, true);
                    } else {
                        words += 1;
                        parts += 1;
                    }
                }
                size.words += words;
                size.parts += parts.max(1);
                return Ok(());
            }
            QueryKind::Fuzzy { term, .. } => {
                if is_cjk_compound(term) {
                    let words = cjk_expanded_len(term);
                    size.words += words;
                    size.phrase_words += words;
                } else {
                    size.words += 1;
                }
                size.parts += 1;
                return Ok(());
            }
            QueryKind::Combined { .. } => unreachable!(),
        }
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
    for p in all.iter().chain(any).chain(prefer) {
        add_up(p, depth + 1, in_none, size)?;
    }
    for p in none {
        add_up(p, depth + 1, true, size)?;
    }
    Ok(())
}

/// Computes the aggregate parts, words, and phrase words of `query`, checking structural validity
/// (depth, empty groups, highlight placement, `cjk_cont` length).
pub(crate) fn size_of(query: &QueryKind) -> Result<Size, String> {
    let mut size = Size::default();
    add_up(query, 0, false, &mut size)?;
    Ok(size)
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

/// Normalized request ready for planning/execution. When `schema_without_synonyms` is `Some`,
/// direct 1-hop synonyms have already been expanded into `req.query`, so downstream planning
/// must use it (with empty synonyms) to prevent transitive second-hop leaks.
pub(crate) struct PreparedRequest {
    pub(crate) req: SearchRequest,
    pub(crate) schema_without_synonyms: Option<IndexSchema>,
}

/// Normalizes multi-bigram CJK compounds (in structured `Terms`, `Phrase`, `Prefix`, `Infix`,
/// `InfixTerms`, `Fuzzy`, and `exclude_terms`) and bidirectional CJK compound synonyms, runs
/// [`simplified_with`], and enforces `SearchRequest::check_size` on expanded CJK queries.
///
/// Fast-paths pure ASCII `Terms` queries when the index has no CJK compound synonyms with zero
/// allocations and no out-of-line call.
#[inline]
pub(crate) fn prepare_request(
    req: &SearchRequest,
    schema: &IndexSchema,
    typed_on: bool,
) -> io::Result<Option<Box<PreparedRequest>>> {
    if !schema.synonyms.has_cjk_compounds() && req.exclude_terms.is_empty() {
        if let QueryKind::Terms { terms, .. } = &req.query {
            if terms.iter().all(|t| t.is_ascii()) {
                return Ok(None);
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
) -> io::Result<Option<Box<PreparedRequest>>> {
    if needs_cjk_or_synonym_normalization(req, schema) {
        if let Some((normalized, skip_synonyms)) = normalize_cjk_and_synonyms(req, schema)? {
            let out = simplified_with(&normalized, typed_on).unwrap_or(normalized);
            let schema_without_synonyms = (!skip_synonyms.is_empty()).then(|| IndexSchema {
                synonyms: schema.synonyms.without_words(skip_synonyms),
                ..schema.clone()
            });
            return Ok(Some(Box::new(PreparedRequest { req: out, schema_without_synonyms })));
        }
    }
    if query_has_cjk_cont_phrase(&req.query) {
        req.check_size().map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;
    }
    Ok(simplified_with(req, typed_on)
        .map(|req| Box::new(PreparedRequest { req, schema_without_synonyms: None })))
}

fn query_has_cjk_cont_phrase(query: &QueryKind) -> bool {
    match query {
        QueryKind::Phrase { cjk_cont, .. } => !cjk_cont.is_empty(),
        QueryKind::Combined { all, any, none, prefer, .. } => {
            all.iter().chain(any).chain(none).chain(prefer).any(query_has_cjk_cont_phrase)
        }
        _ => false,
    }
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
        QueryKind::Prefix { prefix, prefer_exact, .. } => {
            !prefix.is_ascii() || (*prefer_exact && has_cjk_syn)
        }
        QueryKind::Infix { needle, .. } => !needle.is_ascii(),
        QueryKind::InfixTerms { needles, .. } => needles.iter().any(|n| !n.is_ascii()),
        QueryKind::Fuzzy { term, .. } => !term.is_ascii(),
        QueryKind::Combined { all, any, none, prefer, .. } => {
            all.iter().chain(any).chain(prefer).any(|q| query_needs_normalization(q, has_cjk_syn))
                || none.iter().any(|q| query_needs_normalization(q, false))
        }
        QueryKind::MatchAll => false,
    }
}

/// Whether `token` is a complete 2-cluster CJK bigram (which already matches inside longer CJK
/// runs without needing a prefix/suffix wildcard cut).
pub(crate) fn is_cjk_bigram(token: &str) -> bool {
    let Some(first) = token.chars().next() else { return false };
    if !is_cjk_start(first) {
        return false;
    }
    let c1 = cjk_cluster_len(token);
    c1 < token.len() && token[c1..].chars().next().is_some_and(is_cjk_start)
}

/// Whether a `Fuzzy` query on `term` with `max_dist` needs the CJK compound/boundary planner:
/// any multi-token CJK/mixed compound, or a single 2-cluster CJK bigram with `max_dist > 0`
/// (so 1-byte internal insertions like `東京~1` -> `東x京` are found alongside single-token edits).
#[inline]
pub(crate) fn needs_cjk_fuzzy_plan(term: &str, max_dist: u8) -> bool {
    if term.is_ascii() || !term.chars().any(is_cjk) {
        return false;
    }
    is_cjk_compound(term) || (max_dist > 0 && words(term).next().is_some_and(is_cjk_bigram))
}

pub(crate) fn cjk_compound_phrase_open(
    text: &str,
    field_mask: FieldMask,
    want_open_start: bool,
    want_open_end: bool,
) -> QueryKind {
    let mut terms = Vec::new();
    let mut conts = Vec::new();
    for (w, cont) in words_with_cont(text) {
        terms.push(as_typed(w));
        conts.push(cont);
    }
    let open_start = want_open_start && terms.first().is_some_and(|t| !is_cjk_bigram(t));
    let open_end = want_open_end && terms.last().is_some_and(|t| !is_cjk_bigram(t));
    let cjk_cont = if conts.iter().any(|&c| c) { conts } else { Vec::new() };
    QueryKind::Phrase {
        terms,
        slop: 0,
        cjk_cont,
        open_start,
        open_end,
        field_mask,
        highlight: false,
    }
}

fn cjk_compound_phrase(text: &str, field_mask: FieldMask) -> QueryKind {
    cjk_compound_phrase_open(text, field_mask, false, false)
}

fn charge_synonym_phrase(budget: &mut Size, syn: &str) -> io::Result<()> {
    budget.parts += 1;
    budget.phrase_words += cjk_expanded_len(syn);
    if budget.parts > MAX_PARTS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "invalid search: it has {} parts after compound synonym expansion; the most is {MAX_PARTS}",
                budget.parts
            ),
        ));
    }
    if budget.phrase_words > MAX_PHRASE_WORDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "invalid search: it has {} words in phrases after compound synonym expansion; the most is {MAX_PHRASE_WORDS}",
                budget.phrase_words
            ),
        ));
    }
    Ok(())
}

fn collect_colliding_typed_terms(
    query: &QueryKind,
    schema: &IndexSchema,
    skip_synonyms: &KeyedSet<String>,
    force_expand: &mut KeyedSet<String>,
) {
    if skip_synonyms.is_empty() {
        return;
    }
    let mut check_word = |word: &str| {
        let low = lowercase(word);
        if skip_synonyms.contains(&low)
            && !force_expand.contains(&low)
            && !schema.synonyms.has_compound_in_group(&low)
            && schema.synonyms.has(&low)
        {
            force_expand.insert(low);
        }
    };
    match query {
        QueryKind::Terms { terms, .. } => {
            for term in terms {
                check_word(term);
                if is_cjk_compound(term) {
                    for w in words(term) {
                        check_word(w);
                    }
                }
            }
        }
        QueryKind::Prefix { prefix, prefer_exact: true, .. } => {
            check_word(prefix);
            if is_cjk_compound(prefix) {
                if let Some((head, tail)) = split_mixed_prefix_tail(prefix) {
                    for w in words(head) {
                        check_word(w);
                    }
                    check_word(tail);
                }
            }
        }
        QueryKind::Combined { all, any, prefer, .. } => {
            for child in all.iter().chain(any).chain(prefer) {
                collect_colliding_typed_terms(child, schema, skip_synonyms, force_expand);
            }
        }
        _ => {}
    }
}

/// Splits a CJK/mixed compound into indexed tokens, expanding direct 1-hop synonyms on any
/// individual token that belongs to a compound synonym group or collided with `skip_synonyms`.
#[expect(clippy::too_many_arguments, reason = "query normalization carries shared synonym state")]
fn expand_compound_bigrams(
    text: &str,
    require_all: bool,
    field_mask: FieldMask,
    schema: &IndexSchema,
    check_syns: bool,
    force_expand: &KeyedSet<String>,
    skip_synonyms: &mut KeyedSet<String>,
    syn_budget: &mut Size,
) -> io::Result<(Vec<String>, Vec<QueryKind>)> {
    let mut plain = Vec::new();
    let mut expanded = Vec::new();
    for w in words(text) {
        let bg = as_typed(w);
        let bg_low = lowercase(&bg);
        let bg_has_syn = check_syns
            && (schema.synonyms.has_compound_in_group(&bg_low)
                || (force_expand.contains(&bg_low) && schema.synonyms.has(&bg_low)));
        if !bg_has_syn {
            plain.push(bg);
            continue;
        }
        skip_synonyms.insert(bg_low.clone());
        let mut bg_single = Vec::new();
        let mut seen_single: KeyedSet<String> = KeyedSet::default();
        seen_single.insert(bg_low.clone());
        let mut bg_phrases = Vec::new();
        for syn in schema.synonyms.words(&bg_low).into_iter().skip(1) {
            if is_cjk_compound(&syn) {
                charge_synonym_phrase(syn_budget, &syn)?;
                bg_phrases.push(cjk_compound_phrase(&syn, field_mask));
            } else if !syn.is_empty() && seen_single.insert(syn.clone()) {
                skip_synonyms.insert(syn.clone());
                bg_single.push(syn);
            }
        }
        if require_all {
            let mut alts = Vec::with_capacity(bg_single.len() + 1);
            alts.push(bg);
            alts.extend(bg_single);
            if bg_phrases.is_empty() {
                expanded.push(QueryKind::Terms {
                    terms: alts,
                    require_all: false,
                    field_mask,
                    highlight: false,
                });
            } else {
                let mut any = Vec::with_capacity(bg_phrases.len() + 1);
                any.push(QueryKind::Terms {
                    terms: alts,
                    require_all: false,
                    field_mask,
                    highlight: false,
                });
                any.extend(bg_phrases);
                expanded.push(combine(Lists { any, ..Lists::default() }));
            }
        } else {
            plain.push(bg);
            plain.extend(bg_single);
            expanded.extend(bg_phrases);
        }
    }
    Ok((plain, expanded))
}

fn normalize_query(
    query: &QueryKind,
    schema: &IndexSchema,
    scored: bool,
    force_expand: &KeyedSet<String>,
    skip_synonyms: &mut KeyedSet<String>,
    syn_budget: &mut Size,
) -> io::Result<Option<QueryKind>> {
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
                return Ok(None);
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
            Ok(Some(QueryKind::Phrase {
                terms: new_terms,
                slop: *slop,
                cjk_cont: new_cjk_cont,
                open_start: *open_start,
                open_end: *open_end,
                field_mask: *field_mask,
                highlight: *highlight,
            }))
        }
        QueryKind::Terms { terms, require_all, field_mask, highlight } => {
            let check_syns = scored && schema.synonyms.has_cjk_compounds();
            let mut plain = Vec::new();
            let mut expanded = Vec::new();
            let mut changed = false;
            for term in terms {
                let compound = is_cjk_compound(term);
                if !scored {
                    // Exclusions (`none`) match contiguous CJK compounds without synonym expansion.
                    if compound {
                        changed = true;
                        expanded.push(cjk_compound_phrase(term, *field_mask));
                    } else {
                        plain.push(term.clone());
                    }
                    continue;
                }
                let low = lowercase(term);
                // Expand synonyms here when this word's group contains a CJK compound OR when it
                // was explicitly typed alongside another expanded term that put it in
                // `skip_synonyms`; ordinary untouched ASCII groups stay on the O(1) path.
                let has_syn = check_syns
                    && (schema.synonyms.has_compound_in_group(&low)
                        || (force_expand.contains(&low) && schema.synonyms.has(&low)));
                if !compound && !has_syn {
                    plain.push(term.clone());
                    continue;
                }
                changed = true;
                if compound && !has_syn {
                    // Plain unquoted/structured CJK `Terms` split into bigrams governed by
                    // `require_all` (`OR` matches any bigram; `AND` requires all bigrams), while
                    // preserving direct 1-hop synonyms on individual bigrams that collide with
                    // `skip_synonyms` or belong to a compound synonym group.
                    let (bg_plain, bg_expanded) = expand_compound_bigrams(
                        term,
                        *require_all,
                        *field_mask,
                        schema,
                        check_syns,
                        force_expand,
                        skip_synonyms,
                        syn_budget,
                    )?;
                    plain.extend(bg_plain);
                    expanded.extend(bg_expanded);
                    continue;
                }
                // Resolve direct 1-hop synonyms once in O(N) using a set; suppress downstream
                // re-expansion only for the single-token words emitted here.
                let mut syn_single = Vec::new();
                let mut seen_single: KeyedSet<String> = KeyedSet::default();
                let mut syn_phrases = Vec::new();
                if !compound {
                    seen_single.insert(low.clone());
                }
                for syn in schema.synonyms.words(&low).into_iter().skip(1) {
                    if is_cjk_compound(&syn) {
                        charge_synonym_phrase(syn_budget, &syn)?;
                        syn_phrases.push(cjk_compound_phrase(&syn, *field_mask));
                    } else if !syn.is_empty() && seen_single.insert(syn.clone()) {
                        skip_synonyms.insert(syn.clone());
                        syn_single.push(syn);
                    }
                }
                if compound {
                    let (bg_plain, bg_expanded) = expand_compound_bigrams(
                        term,
                        *require_all,
                        *field_mask,
                        schema,
                        check_syns,
                        force_expand,
                        skip_synonyms,
                        syn_budget,
                    )?;
                    if *require_all {
                        let mut any = Vec::with_capacity(syn_phrases.len() + 2);
                        let base_part = if bg_expanded.is_empty() {
                            QueryKind::Terms {
                                terms: bg_plain,
                                require_all: true,
                                field_mask: *field_mask,
                                highlight: false,
                            }
                        } else {
                            let mut all = Vec::with_capacity(bg_expanded.len() + 1);
                            if !bg_plain.is_empty() {
                                all.push(QueryKind::Terms {
                                    terms: bg_plain,
                                    require_all: true,
                                    field_mask: *field_mask,
                                    highlight: false,
                                });
                            }
                            all.extend(bg_expanded);
                            combine(Lists { all, ..Lists::default() })
                        };
                        any.push(base_part);
                        if !syn_single.is_empty() {
                            any.push(QueryKind::Terms {
                                terms: syn_single,
                                require_all: false,
                                field_mask: *field_mask,
                                highlight: false,
                            });
                        }
                        any.extend(syn_phrases);
                        expanded.push(combine(Lists { any, ..Lists::default() }));
                    } else {
                        plain.extend(bg_plain);
                        plain.extend(syn_single);
                        expanded.extend(bg_expanded);
                        expanded.extend(syn_phrases);
                    }
                } else {
                    skip_synonyms.insert(low);
                    let mut single_alts = Vec::with_capacity(syn_single.len() + 1);
                    single_alts.push(term.clone());
                    single_alts.extend(syn_single);
                    if syn_phrases.is_empty() {
                        if *require_all {
                            expanded.push(QueryKind::Terms {
                                terms: single_alts,
                                require_all: false,
                                field_mask: *field_mask,
                                highlight: false,
                            });
                        } else {
                            plain.extend(single_alts);
                        }
                    } else {
                        let mut any = Vec::with_capacity(syn_phrases.len() + 1);
                        any.push(QueryKind::Terms {
                            terms: single_alts,
                            require_all: false,
                            field_mask: *field_mask,
                            highlight: false,
                        });
                        any.extend(syn_phrases);
                        expanded.push(combine(Lists { any, ..Lists::default() }));
                    }
                }
            }
            if !changed {
                return Ok(None);
            }
            if expanded.is_empty() {
                return Ok(Some(QueryKind::Terms {
                    terms: plain,
                    require_all: *require_all,
                    field_mask: *field_mask,
                    highlight: *highlight,
                }));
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
            Ok(Some(out))
        }
        QueryKind::Prefix { prefix, field_mask, highlight, prefer_exact } => {
            let compound = is_cjk_compound(prefix);
            let low = lowercase(prefix);
            let has_syn = *prefer_exact
                && scored
                && schema.synonyms.has_cjk_compounds()
                && (schema.synonyms.has_compound_in_group(&low)
                    || (force_expand.contains(&low) && schema.synonyms.has(&low)));
            if !compound && !has_syn {
                return Ok(None);
            }
            let check_syns = scored && schema.synonyms.has_cjk_compounds();
            let base = if compound {
                if *prefer_exact {
                    if let Some((head, tail)) = split_mixed_prefix_tail(prefix) {
                        let (head_plain, head_expanded) = expand_compound_bigrams(
                            head,
                            true,
                            *field_mask,
                            schema,
                            check_syns,
                            force_expand,
                            skip_synonyms,
                            syn_budget,
                        )?;
                        let mut all = Vec::with_capacity(head_expanded.len() + 2);
                        if !head_plain.is_empty() {
                            all.push(QueryKind::Terms {
                                terms: head_plain,
                                require_all: true,
                                field_mask: *field_mask,
                                highlight: false,
                            });
                        }
                        all.extend(head_expanded);
                        let tail_prefix = QueryKind::Prefix {
                            prefix: as_typed(tail),
                            field_mask: *field_mask,
                            highlight: false,
                            prefer_exact: true,
                        };
                        let tail_low = lowercase(tail);
                        let tail_has_syn = check_syns
                            && (schema.synonyms.has_compound_in_group(&tail_low)
                                || (force_expand.contains(&tail_low)
                                    && schema.synonyms.has(&tail_low)));
                        if tail_has_syn {
                            let mut tail_any = vec![tail_prefix];
                            let mut tail_single = Vec::new();
                            let mut seen_tail: KeyedSet<String> = KeyedSet::default();
                            seen_tail.insert(tail_low.clone());
                            skip_synonyms.insert(tail_low.clone());
                            for syn in schema.synonyms.words(&tail_low).into_iter().skip(1) {
                                if is_cjk_compound(&syn) {
                                    charge_synonym_phrase(syn_budget, &syn)?;
                                    tail_any.push(cjk_compound_phrase(&syn, *field_mask));
                                } else if !syn.is_empty() && seen_tail.insert(syn.clone()) {
                                    skip_synonyms.insert(syn.clone());
                                    tail_single.push(syn);
                                }
                            }
                            if !tail_single.is_empty() {
                                tail_any.push(QueryKind::Terms {
                                    terms: tail_single,
                                    require_all: false,
                                    field_mask: *field_mask,
                                    highlight: false,
                                });
                            }
                            all.push(combine(Lists { any: tail_any, ..Lists::default() }));
                        } else {
                            all.push(tail_prefix);
                        }
                        combine(Lists { all, ..Lists::default() })
                    } else {
                        cjk_compound_phrase_open(prefix, *field_mask, false, true)
                    }
                } else {
                    cjk_compound_phrase_open(prefix, *field_mask, false, true)
                }
            } else {
                QueryKind::Prefix {
                    prefix: prefix.clone(),
                    field_mask: *field_mask,
                    highlight: false,
                    prefer_exact: *prefer_exact,
                }
            };
            if !has_syn {
                let mut out = base;
                out.set_highlight(*highlight);
                return Ok(Some(out));
            }
            let mut any = vec![base];
            let mut syn_single = Vec::new();
            let mut seen_single: KeyedSet<String> = KeyedSet::default();
            if !compound {
                seen_single.insert(low.clone());
                skip_synonyms.insert(low.clone());
            }
            for syn in schema.synonyms.words(&low).into_iter().skip(1) {
                if is_cjk_compound(&syn) {
                    charge_synonym_phrase(syn_budget, &syn)?;
                    any.push(cjk_compound_phrase(&syn, *field_mask));
                } else if !syn.is_empty() && seen_single.insert(syn.clone()) {
                    skip_synonyms.insert(syn.clone());
                    syn_single.push(syn);
                }
            }
            if !syn_single.is_empty() {
                any.push(QueryKind::Terms {
                    terms: syn_single,
                    require_all: false,
                    field_mask: *field_mask,
                    highlight: false,
                });
            }
            let mut out = combine(Lists { any, ..Lists::default() });
            out.set_highlight(*highlight);
            Ok(Some(out))
        }
        QueryKind::Infix { needle, field_mask, highlight } => {
            if !is_cjk_compound(needle) {
                return Ok(None);
            }
            let mut out = cjk_compound_phrase_open(needle, *field_mask, true, true);
            out.set_highlight(*highlight);
            Ok(Some(out))
        }
        QueryKind::InfixTerms { needles, require_all, field_mask, highlight } => {
            if !needles.iter().any(|n| is_cjk_compound(n)) {
                return Ok(None);
            }
            let mut seen: KeyedSet<String> = KeyedSet::default();
            let mut plain = Vec::new();
            let mut phrases = Vec::new();
            for needle in needles {
                if !seen.insert(lowercase(needle)) {
                    continue;
                }
                if is_cjk_compound(needle) {
                    phrases.push(cjk_compound_phrase_open(needle, *field_mask, true, true));
                } else {
                    plain.push(needle.clone());
                }
            }
            let mut parts = Vec::with_capacity(phrases.len() + 1);
            if !plain.is_empty() {
                parts.push(QueryKind::InfixTerms {
                    needles: plain,
                    require_all: *require_all,
                    field_mask: *field_mask,
                    highlight: false,
                });
            }
            parts.extend(phrases);
            let mut out = if *require_all {
                combine(Lists { all: parts, ..Lists::default() })
            } else {
                combine(Lists { any: parts, ..Lists::default() })
            };
            out.set_highlight(*highlight);
            Ok(Some(out))
        }
        QueryKind::Fuzzy { term, max_dist, field_mask, highlight } => {
            // `max_dist > 0` on a CJK compound is planned directly by `Planner::fuzzy_cjk_compound`
            // so edit distance (0, 1, or 2 UTF-8 bytes) is honored across L0 and segments.
            if *max_dist > 0 || !is_cjk_compound(term) {
                return Ok(None);
            }
            let mut out = cjk_compound_phrase(term, *field_mask);
            out.set_highlight(*highlight);
            Ok(Some(out))
        }
        QueryKind::Combined { all, any, none, prefer, highlight } => {
            let mut norm_list =
                |list: &[QueryKind], scored: bool| -> io::Result<(Vec<QueryKind>, bool)> {
                    let mut changed = false;
                    let mut out = Vec::with_capacity(list.len());
                    for q in list {
                        match normalize_query(
                            q,
                            schema,
                            scored,
                            force_expand,
                            skip_synonyms,
                            syn_budget,
                        )? {
                            Some(n) => {
                                changed = true;
                                out.push(n);
                            }
                            None => out.push(q.clone()),
                        }
                    }
                    Ok((out, changed))
                };
            let (all, c1) = norm_list(all, scored)?;
            let (any, c2) = norm_list(any, scored)?;
            let (none, c3) = norm_list(none, false)?;
            let (prefer, c4) = norm_list(prefer, scored)?;
            if !(c1 || c2 || c3 || c4) {
                return Ok(None);
            }
            let mut out = combine(Lists { all, any, none, prefer });
            out.set_highlight(*highlight);
            Ok(Some(out))
        }
        QueryKind::MatchAll => Ok(None),
    }
}

#[cold]
#[inline(never)]
fn normalize_cjk_and_synonyms(
    req: &SearchRequest,
    schema: &IndexSchema,
) -> io::Result<Option<(SearchRequest, KeyedSet<String>)>> {
    // Enforce user query & expanded CJK size budgets up front before allocating expanded trees
    // (and without penalizing large configured single-token synonym groups).
    if has_user_cjk_compound(req) || query_has_cjk_cont_phrase(&req.query) {
        req.check_size().map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;
    }
    let mut base_budget = size_of(&req.query).unwrap_or_default();
    for term in &req.exclude_terms {
        if is_cjk_compound(term) {
            base_budget.parts += 1;
            base_budget.phrase_words += cjk_expanded_len(term);
        }
    }
    let mut skip_synonyms: KeyedSet<String> = KeyedSet::default();
    let mut force_expand: KeyedSet<String> = KeyedSet::default();
    let query_opt = loop {
        skip_synonyms.clear();
        let mut syn_budget = base_budget;
        let q = normalize_query(
            &req.query,
            schema,
            true,
            &force_expand,
            &mut skip_synonyms,
            &mut syn_budget,
        )?;
        let before = force_expand.len();
        collect_colliding_typed_terms(&req.query, schema, &skip_synonyms, &mut force_expand);
        if force_expand.len() == before {
            break q;
        }
    };
    let has_compound_exclude = req.exclude_terms.iter().any(|t| is_cjk_compound(t));
    if query_opt.is_none() && !has_compound_exclude {
        return Ok(None);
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
    Ok(Some((out, skip_synonyms)))
}

fn has_user_cjk_compound(req: &SearchRequest) -> bool {
    req.exclude_terms.iter().any(|t| is_cjk_compound(t)) || query_has_cjk_compound(&req.query)
}

fn query_has_cjk_compound(query: &QueryKind) -> bool {
    match query {
        QueryKind::Terms { terms, .. } | QueryKind::Phrase { terms, .. } => {
            terms.iter().any(|t| is_cjk_compound(t))
        }
        QueryKind::Prefix { prefix, .. } => is_cjk_compound(prefix),
        QueryKind::Infix { needle, .. } => is_cjk_compound(needle),
        QueryKind::InfixTerms { needles, .. } => needles.iter().any(|n| is_cjk_compound(n)),
        QueryKind::Fuzzy { term, .. } => is_cjk_compound(term),
        QueryKind::Combined { all, any, none, prefer, .. } => {
            all.iter().chain(any).chain(none).chain(prefer).any(query_has_cjk_compound)
        }
        QueryKind::MatchAll => false,
    }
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
