//! Lets the rare words of a search also find words near them, which count less. Also joins two words that
//! documents have as one, and takes one apart that they have as two.

use super::correct::{as_documents_write_it, can_be_typo, near_words, Correction, MAX_WORD_BYTES};
use super::{complete, expand, no_hits, search_parts, Part};
use crate::analyzer::{is_cjk_compound, is_cjk_start, lowercase, words_with_cont, Analyzer};
use crate::clock::Ticks;
use crate::doc::{FieldMask, FilterSpec, QueryKind, SearchRequest, SimilarWords};
use crate::keyed::KeyedMap;
use crate::schema::IndexSchema;
use crate::segment::MmapSegment;
use roaring::RoaringBitmap;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

/// A word gets near words when fewer documents have it, or fewer than one in `SHARE` of all.
const RARE: u64 = 30;
const SHARE: u64 = 3000;
/// The letters that a word needs for near words, and for those that are two edits away.
const ONE_EDIT: usize = 4;
const TWO_EDITS: usize = 7;
/// A near word is in at least this many times as many documents as the word itself.
const MORE: u64 = 3;
/// For so many words of a search near ones are looked for, and each takes so many.
const MOST_WORDS: usize = 10;
const MOST_NEAR: usize = 5;
/// What one edit leaves of the score, and each place further down the list.
const EDIT: f32 = 0.7;
const PLACE: f32 = 0.8;
/// Two swapped letters and a double one written single, or the reverse, are likelier than other edits.
const LIKELY: f32 = 0.8;
/// The most that the edits of a word alone may cost for each of its letters. No other word helps there.
const ALONE: f32 = 0.2;
/// A word alone of at most `SHORT` letters needs near words in this many documents, or in one of
/// `SHORT_SHARE` where that is less.
const SHORT: usize = 5;
const SHORT_DOCS: u64 = 10;
const SHORT_SHARE: u64 = 200;
/// Leaves so little that all documents with a word alone come before those with near ones.
const BELOW: f32 = 0.01;
/// A word is taken apart when this many documents have both halves side by side.
const BESIDE: u64 = 10;

/// For each word of a search, in lowercase, the stems near it with what is left of their score.
pub(super) type Near = KeyedMap<String, Vec<(String, f32)>>;

/// What a search also looks for.
#[derive(Default)]
pub(super) struct Found {
    pub(super) near: Near,
    /// The same words for the answer.
    pub(super) similar: Vec<SimilarWords>,
    /// The search with words that were run together taken apart.
    pub(super) apart: Option<SearchRequest>,
}

struct Candidate {
    stem: String,
    word: String,
    cost: f32,
    /// Lower is better. For one that was not counted with the filter, the best it can be.
    rank: f32,
}

/// What it costs to get from `typed` to `near`.
fn cost(typed: &[u8], near: &[u8]) -> f32 {
    let single = |w: &[u8], i: usize| {
        let is_double = (i > 0 && w[i - 1] == w[i]) || w.get(i + 1) == Some(&w[i]);
        if is_double {
            LIKELY
        } else {
            1.0
        }
    };
    let (n, m) = (typed.len(), near.len());
    let mut d = vec![vec![0.0f32; m + 1]; n + 1];
    for i in 1..=n {
        d[i][0] = d[i - 1][0] + single(typed, i - 1);
    }
    for j in 1..=m {
        d[0][j] = d[0][j - 1] + single(near, j - 1);
    }
    for i in 1..=n {
        for j in 1..=m {
            let change = if typed[i - 1] == near[j - 1] { 0.0 } else { 1.0 };
            let mut best = (d[i - 1][j - 1] + change)
                .min(d[i - 1][j] + single(typed, i - 1))
                .min(d[i][j - 1] + single(near, j - 1));
            if i > 1 && j > 1 && typed[i - 1] == near[j - 2] && typed[i - 2] == near[j - 1] {
                best = best.min(d[i - 2][j - 2] + LIKELY);
            }
            d[i][j] = best;
        }
    }
    d[n][m]
}

/// How many documents have a stem, deleted ones and those that a filter leaves out included.
fn documents(parts: &[Part<'_>], stem: &str) -> u64 {
    let of = |part: &Part<'_>| {
        let saved = part.segments.iter().filter_map(|s| s.dict().lookup_term(stem));
        saved.map(|(_, m)| u64::from(m.df)).sum::<u64>() + u64::from(part.l0.term_df(stem))
    };
    parts.iter().map(of).sum()
}

/// Whether some document has `word` in just this form. `apparal` has the stem of `apparent`, but can be in none.
fn is_written(parts: &[Part<'_>], word: &str) -> bool {
    parts.iter().any(|p| {
        p.segments.iter().any(|s| s.infix().lookup(word.as_bytes()).is_some())
            || p.l0.has_word(word)
    })
}

/// Whether some document has `word` with accents, or `None` when none has it in this form.
fn accents_of(parts: &[Part<'_>], word: &str) -> Option<bool> {
    let of_part = |p: &Part<'_>| {
        let of_segment =
            |s: &Arc<MmapSegment>| Some(s.infix().lookup(word.as_bytes())?.has_accents());
        let in_segments = p.segments.iter().filter_map(of_segment);
        in_segments.chain(p.l0.accents_of(word)).reduce(|a, b| a | b)
    };
    parts.iter().filter_map(of_part).reduce(|a, b| a | b)
}

/// Walks positive CJK/mixed-script `Prefix { prefer_exact: true }` nodes whose non-CJK tail has
/// zero exact/synonym/prefix matches, invoking `each` with the compound's tokens (head context
/// tokens plus dead tail), its field mask, and surrounding `none` exclusions so spelling
/// correction and `did_you_mean` can resolve dead tails without demoting the positional prefix.
pub(super) fn dead_compound_prefix_tokens<'a>(
    query: &'a QueryKind,
    parts: &[Part<'_>],
    schema: &IndexSchema,
    filter: &FilterSpec,
    beside: &mut Vec<&'a QueryKind>,
    each: &mut impl FnMut(&[String], FieldMask, &[&'a QueryKind]),
) {
    match query {
        QueryKind::Prefix { prefix, field_mask, prefer_exact: true, .. }
            if is_cjk_compound(prefix) =>
        {
            let low = lowercase(prefix);
            if schema.synonyms.has_compound_in_group(&low) {
                return;
            }
            let toks: Vec<String> = words_with_cont(&low).map(|(t, _)| t.to_owned()).collect();
            let Some(last) = toks.last() else {
                return;
            };
            if last.chars().next().is_some_and(is_cjk_start) {
                return;
            }
            if expand::has_prefix_match(parts, schema, last, *field_mask, filter) {
                return;
            }
            each(&toks, *field_mask, beside);
        }
        QueryKind::Combined { all, any, none, prefer, .. } => {
            let before = beside.len();
            beside.extend(none);
            for child in all.iter().chain(any).chain(prefer) {
                dead_compound_prefix_tokens(child, parts, schema, filter, beside, each);
            }
            beside.truncate(before);
        }
        _ => {}
    }
}

/// The words of a search that can find near ones: not those left out, in quotes or cut.
fn plain_words<'a>(query: &'a QueryKind) -> Vec<&'a String> {
    let mut lists = Vec::new();
    no_hits::parts_of(query, &mut lists);
    let words = |list: &'a QueryKind| match list {
        QueryKind::Terms { terms, .. } => &terms[..],
        _ => &[],
    };
    lists.into_iter().flat_map(words).collect()
}

/// The plain all-fields word list of `query`, including the sole-`all` `Combined` wrapper that
/// `combined::simplified` keeps when `explain: true`.
fn plain_terms(query: &QueryKind) -> Option<&[String]> {
    match query {
        QueryKind::Terms { terms, field_mask: FieldMask::All, .. } => Some(terms),
        QueryKind::Combined { all, any, none, prefer, .. }
            if any.is_empty() && none.is_empty() && prefer.is_empty() && all.len() == 1 =>
        {
            match &all[0] {
                QueryKind::Terms { terms, field_mask: FieldMask::All, .. } => Some(terms),
                _ => None,
            }
        }
        _ => None,
    }
}

fn plain_terms_mut(query: &mut QueryKind) -> Option<&mut Vec<String>> {
    match query {
        QueryKind::Terms { terms, field_mask: FieldMask::All, .. } => Some(terms),
        QueryKind::Combined { all, any, none, prefer, .. }
            if any.is_empty() && none.is_empty() && prefer.is_empty() && all.len() == 1 =>
        {
            match &mut all[0] {
                QueryKind::Terms { terms, field_mask: FieldMask::All, .. } => Some(terms),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Counts documents that a filter allows.
struct Counts<'a> {
    parts: &'a [Part<'a>],
    filter: &'a FilterSpec,
    /// For each segment of each index, the documents that it allows.
    allowed: OnceCell<Vec<Vec<RoaringBitmap>>>,
}

impl Counts<'_> {
    fn has_tombstones(&self) -> bool {
        self.parts.iter().any(|p| p.tombstones.iter().any(|t| !t.is_empty()))
    }

    /// In about how many live documents in segments a stem is.
    fn in_segments(&self, stem: &str) -> u64 {
        {
            if self.filter.is_empty() {
                let segments = self.parts.iter().flat_map(|part| {
                    part.segments
                        .iter()
                        .zip(part.tombstones)
                        .map(move |(seg, gone)| (seg, gone, part.clock))
                });
                return segments
                    .filter_map(|(seg, gone, clock)| {
                        let (_, word) = seg.dict().lookup_term(stem)?;
                        let ticks = Ticks::new(clock);
                        Some(complete::count_live(seg, gone, word, &ticks).ceil() as u64)
                    })
                    .sum();
            }
            let allowed = self.allowed.get_or_init(|| {
                let of = |part: &Part<'_>| {
                    let ticks = Ticks::new(part.clock);
                    let part_filter = part.filter_for(self.filter);
                    let segments = part.segments.iter().zip(part.tombstones);
                    segments
                        .map(|(s, gone)| complete::allowed(s, &part_filter, gone, &ticks))
                        .collect()
                };
                self.parts.iter().map(of).collect()
            });
            let segments = self
                .parts
                .iter()
                .flat_map(|part| part.segments.iter().map(move |s| (s, part.clock)));
            let found =
                segments.zip(allowed.iter().flatten()).filter_map(|((seg, clock), allowed)| {
                    let (_, word) = seg.dict().lookup_term(stem)?;
                    let ticks = Ticks::new(clock);
                    Some(complete::count_any(seg, allowed, word, &ticks).ceil() as u64)
                });
            found.sum()
        }
    }

    /// In how many documents in memory each of the stems is, which are in order.
    fn in_memory(&self, stems: &[String]) -> KeyedMap<String, u64> {
        let mut counts = KeyedMap::default();
        if stems.is_empty() {
            return counts;
        }
        for part in self.parts {
            let part_filter = part.filter_for(self.filter);
            for (stem, n, _) in complete::in_memory(0, part, &part_filter, &[], stems) {
                *counts.entry(stem).or_default() += n as u64;
            }
        }
        counts
    }

    /// In about how many live documents `stem` appears across memory and segments, respecting `filter`.
    fn live(&self, stem: &str) -> u64 {
        let mem = if self.filter.is_empty() {
            self.parts.iter().map(|p| u64::from(p.l0.term_df(stem))).sum()
        } else {
            self.in_memory(&[stem.to_owned()]).get(stem).copied().unwrap_or_default()
        };
        mem + self.in_segments(stem)
    }
}

/// The two words of one that was run together, where documents have them side by side.
fn apart(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    req: &SearchRequest,
    excluded: &[String],
    word: &str,
) -> io::Result<Option<[String; 2]>> {
    let analyzer = Analyzer::new(schema.language);
    let having = |w: &str| {
        let stem = analyzer.stem_owned(w);
        if excluded.contains(&stem) {
            0
        } else {
            documents(parts, &stem)
        }
    };
    let of = |at: usize| (having(&word[..at]).min(having(&word[at..])), at);
    let mut splits: Vec<(u64, usize)> =
        (3..=word.len().saturating_sub(3)).map(of).filter(|&(docs, _)| docs >= BESIDE).collect();
    crate::sort::unstable_by(&mut splits, |a, b| b.cmp(a));
    for (_, at) in splits {
        let two = [word[..at].to_owned(), word[at..].to_owned()];
        let phrase = SearchRequest {
            query: QueryKind::Phrase {
                terms: two.to_vec(),
                slop: 0,
                cjk_cont: Vec::new(),
                open_start: false,
                open_end: false,
                field_mask: FieldMask::All,
                highlight: false,
            },
            filter: req.filter.clone(),
            exclude_terms: req.exclude_terms.clone(),
            need_exact_total: true,
            limit: 1,
            ..SearchRequest::default()
        };
        let found = search_parts(parts, schema, &phrase, false, false)?;
        if found.total_hits >= BESIDE {
            return Ok(Some(two));
        }
    }
    Ok(None)
}

/// The best words near `word`, which `typed` documents have. `fewest` documents have each.
fn nearest(
    parts: &[Part<'_>],
    analyzer: Analyzer,
    counts: &Counts<'_>,
    word: &str,
    taken: &[String],
    (fewest, most): (u64, f32),
) -> Vec<Candidate> {
    let min_docs = fewest.max(1);
    let mut found: BTreeMap<String, (String, f32, u64)> = BTreeMap::new();
    for w in near_words(parts, word, if word.len() >= TWO_EDITS { 2 } else { 1 }) {
        let stem = analyzer.stem_owned(&w);
        if taken.contains(&stem) {
            continue;
        }
        let cost = cost(word.as_bytes(), w.as_bytes());
        if cost > most {
            continue;
        }
        if let Some(entry) = found.get_mut(&stem) {
            if cost < entry.1 {
                entry.0 = w;
                entry.1 = cost;
            }
            continue;
        }
        let docs = documents(parts, &stem);
        if docs < min_docs {
            continue;
        }
        found.insert(stem, (w, cost, docs));
    }
    let is_filtered = !counts.filter.is_empty();
    let check_live = is_filtered || counts.has_tombstones();
    let stems: Vec<String> = found.keys().filter(|_| is_filtered).cloned().collect();
    let in_memory = counts.in_memory(&stems);
    // Of those that cost the same, the most common first.
    let rank = |cost: f32, docs: u64| cost - 0.001 * (docs.max(1) as f32).log10();
    let candidate = |(stem, (word, cost, docs)): (String, (String, f32, u64))| {
        let rank = rank(cost, docs);
        Candidate { stem, word, cost, rank }
    };
    let mut left: Vec<Candidate> = found.into_iter().map(candidate).collect();
    crate::sort::stable_by(&mut left, |a, b| a.rank.total_cmp(&b.rank));
    let mut best: Vec<Candidate> = Vec::new();
    for mut c in left {
        if best.get(MOST_NEAR - 1).is_some_and(|last| last.rank <= c.rank) {
            break;
        }
        if check_live {
            let mem = if is_filtered {
                in_memory.get(&c.stem).copied().unwrap_or_default()
            } else {
                parts.iter().map(|p| u64::from(p.l0.term_df(&c.stem))).sum()
            };
            let docs = counts.in_segments(&c.stem) + mem;
            if docs == 0 {
                continue;
            }
            c.rank = rank(c.cost, docs);
        }
        best.insert(best.partition_point(|b| b.rank <= c.rank), c);
    }
    best.truncate(MOST_NEAR);
    best
}

/// What `req` also looks for.
pub(super) fn find(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    req: &SearchRequest,
) -> io::Result<Found> {
    let analyzer = Analyzer::new(schema.language);
    let all = parts.iter().map(|p| super::documents(p.segments, p.l0)).sum::<usize>() as u64;
    let rare = RARE.max(all / SHARE);
    let mut typed: Vec<Cow<'_, str>> =
        plain_words(&req.query).into_iter().map(|w| Cow::Borrowed(w.as_str())).collect();
    dead_compound_prefix_tokens(
        &req.query,
        parts,
        schema,
        &req.filter,
        &mut Vec::new(),
        &mut |toks, _, _| {
            typed.extend(toks.iter().cloned().map(Cow::Owned));
        },
    );
    let words: Vec<String> = typed.iter().map(|w| lowercase(w)).collect();
    let excluded: Vec<String> = req.exclude_terms.iter().map(|w| analyzer.stem_owned(w)).collect();
    let word_stems: Vec<String> = words.iter().map(|w| analyzer.stem_owned(w)).collect();
    let mut word_docs: Vec<Option<u64>> = vec![None; words.len()];
    let mut having_at =
        |i: usize| -> u64 { *word_docs[i].get_or_insert_with(|| documents(parts, &word_stems[i])) };
    let mut taken = word_stems.clone();
    taken.extend(excluded.iter().cloned());
    let is_plain = plain_terms(&req.query).is_some();
    let counts = Counts { parts, filter: &req.filter, allowed: OnceCell::new() };
    let mut out = Found::default();
    let mut split: Vec<(&String, [String; 2])> = Vec::new();
    let mut joined: Vec<String> = Vec::new();
    for (i, (typed, two)) in typed.windows(2).zip(words.windows(2)).enumerate().filter(|_| is_plain)
    {
        let one = two.concat();
        if joined.len() == MOST_WORDS {
            break;
        }
        if typed.iter().any(|w| w.len() > MAX_WORD_BYTES)
            || joined.contains(&one)
            || (having_at(i) >= rare && having_at(i + 1) >= rare)
        {
            continue;
        }
        let stem = analyzer.stem_owned(&one);
        if taken.contains(&stem) || counts.live(&stem) == 0 {
            continue;
        }
        if let Some(similar) = shown(parts, schema, req, &one, one.clone())? {
            for w in two {
                out.near.entry(w.clone()).or_default().push((stem.clone(), EDIT));
            }
            joined.push(one.clone());
            let word = typed.iter().map(|w| w.to_lowercase()).collect::<Vec<_>>().join(" ");
            out.similar.push(SimilarWords { word, similar: vec![similar] });
        }
    }
    let is_alone = words.len() == 1;
    let mut looked_for: Vec<&String> = Vec::new();
    for (i, (typed, word)) in typed.iter().zip(&words).enumerate() {
        if typed.len() > MAX_WORD_BYTES
            || !can_be_typo(word, ONE_EDIT)
            || looked_for.contains(&word)
        {
            continue;
        }
        let stem_docs = having_at(i);
        let more_docs = if stem_docs >= rare && !is_written(parts, word) { 0 } else { stem_docs };
        // Its owner knows a word with synonyms.
        if more_docs >= rare || schema.synonyms.has(word) {
            continue;
        }
        if looked_for.len() == MOST_WORDS {
            break;
        }
        looked_for.push(word);
        if stem_docs == 0 && is_plain {
            if let Some(two) = apart(parts, schema, req, &excluded, word)? {
                let similar = vec![two.join(" ")];
                out.similar.push(SimilarWords { word: typed.to_lowercase(), similar });
                split.push((word, two));
                continue;
            }
        }
        let is_short = is_alone && word.len() <= SHORT;
        let fewest = if is_short { SHORT_DOCS.min(all / SHORT_SHARE) } else { 0 };
        let most = if is_alone { ALONE * word.len() as f32 } else { f32::MAX };
        let limits = (fewest.max(more_docs * MORE), most);
        let best = nearest(parts, analyzer, &counts, word, &taken, limits);
        if best.is_empty() {
            continue;
        }
        let first = if is_alone && stem_docs > 0 { BELOW } else { 1.0 };
        let near = out.near.entry(word.clone()).or_default();
        let mut similar = Vec::new();
        for (i, c) in best.into_iter().enumerate() {
            near.push((c.stem, first * EDIT.powf(c.cost) * PLACE.powi(i as i32)));
            similar.extend(shown(parts, schema, req, word, c.word)?);
        }
        if !similar.is_empty() {
            out.similar.push(SimilarWords { word: typed.to_lowercase(), similar });
        }
    }
    if !split.is_empty() {
        let mut req = req.clone();
        if let Some(terms) = plain_terms_mut(&mut req.query) {
            let split = |t: &String| match split.iter().find(|(w, _)| **w == lowercase(t)) {
                Some((_, two)) => two.to_vec(),
                None => vec![t.clone()],
            };
            *terms = terms.iter().flat_map(split).collect();
        }
        out.apart = Some(req);
    }
    Ok(out)
}

/// A near word as the documents that the filter allows write it. The index knows one form of it, which
/// only others may have, and not its accents, but whether it is written with some. Without a filter every
/// search may show that form, so without accents no document is read for it. A document can be long.
/// With a filter one always is: what the index knows, others may have written.
fn shown(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    req: &SearchRequest,
    word: &str,
    near: String,
) -> io::Result<Option<String>> {
    if req.filter.is_empty() && accents_of(parts, &near) == Some(false) {
        return Ok(Some(near));
    }
    let query = QueryKind::Terms {
        terms: vec![near.clone()],
        require_all: true,
        field_mask: FieldMask::All,
        highlight: false,
    };
    let c = Correction { word: word.to_owned(), taken_for: near };
    let seen = as_documents_write_it(parts, schema, req, query, &c, true)?;
    Ok(seen.or_else(|| req.filter.is_empty().then_some(c.taken_for)))
}
