//! One search over several indexes with the same settings, as if their segments and their documents
//! in memory were those of one.
//!
//! Each index searches for itself. How much a word counts depends on how many documents have it, so
//! that is counted in all of them first:
//!
//! 1. For a prefix, a part of a word or a typo, each index says which stems it stands for there.
//! 2. Each index counts its documents, and those with each stem.
//! 3. Each index finds its best documents with the sums of these counts.
//! 4. The best of them all make the page, and each index reads its own documents on it.
//!
//! What goes from one step to the next in 1 to 3 names no segment or document, so an index could
//! also be on another server.

use super::counts::rank_and_match;
use super::expand::{stems_of, Lookup, Pattern, Searched};
use super::filter::merge_into_opt_facets;
use super::near::Near;
use super::plan;
use super::profile::{Instant, Recorder};
use super::{
    effective_sort, rank, rank_budgeted, read_hits, CustomerRange, HighlightMode, InternalHit,
    Part, Ranked, SearchedWords,
};
use crate::analyzer::{lowercase, Analyzer};
use crate::clock::{group_cap_error, Clock, GroupBudget, Ticks, MOST_GROUP_CANDIDATES};
use crate::codec::idf;
use crate::combined::needs_cjk_fuzzy_plan;
use crate::doc::{
    FacetCounts, QueryKind, SearchHit, SearchProfile, SearchRequest, SearchResponse, SortBy,
};
use crate::keyed::{KeyedMap, KeyedSet};
use crate::memtable::CanonicalKey;
use crate::schema::IndexSchema;
use crate::segment::MmapSegment;
use crate::snippet::STRETCH;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cell::OnceCell;
use std::cmp::Ordering;
use std::io;
use std::sync::{Arc, OnceLock};

/// Below this many documents with a word of the search, waking other threads takes longer.
const PARALLEL_DOCS: u64 = 4096;

/// Precomputed distance-partitioned slot stem lists for one fuzzy CJK compound across all indexes.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FuzzyCompoundSlots {
    pub(super) term: String,
    pub(super) max_dist: u8,
    pub(super) field_mask: crate::doc::FieldMask,
    pub(super) parts: Vec<Vec<Vec<String>>>,
}

/// The stems that a search looks for, in order.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Stems {
    pub(super) all: Vec<String>,
    /// For each prefix, part or typo of the search, where its stems are in `all`, in order.
    pub(super) of_pattern: Vec<Vec<usize>>,
    /// Global fuzzy CJK compound plans resolved across all participating indexes.
    #[serde(default)]
    pub(super) fuzzy_compounds: Vec<FuzzyCompoundSlots>,
}

/// What one index counts, or the sums of several.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Counts {
    /// Of the customer, when the search is for one.
    documents: u64,
    /// How many documents have each of the stems.
    with: Vec<u64>,
}

/// How much each stem counts in every index of a search.
pub(super) struct Weights {
    pub(super) stems: Stems,
    pub(super) idfs: Vec<f32>,
    present: Vec<bool>,
    /// The same words for the snippets and explanations of every index.
    shown: OnceLock<Vec<Arc<Vec<Searched>>>>,
}

/// Different stems, in order, in one text: a pattern can stand for thousands.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StemList {
    text: String,
    /// Where each stem ends in `text`.
    ends: Vec<usize>,
}

impl StemList {
    pub(super) fn of(mut stems: Vec<&str>, clock: &Clock) -> Self {
        order(&mut stems, clock);
        let ticks = Ticks::new(clock);
        let mut list = Self::default();
        for stem in stems {
            ticks.tick(1);
            list.push(stem);
        }
        list
    }

    /// Adds a stem that comes after all others.
    pub(super) fn push(&mut self, stem: &str) {
        self.text.push_str(stem);
        self.ends.push(self.text.len());
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &str> {
        let mut start = 0;
        self.ends.iter().map(move |&end| &self.text[std::mem::replace(&mut start, end)..end])
    }
}

/// Puts stems in order, each once. Quickest for several lists that are in order already.
fn order(stems: &mut Vec<&str>, clock: &Clock) {
    stems.par_sort_by(clock.counted(|a: &&str, b: &&str| a.cmp(b)));
    stems.dedup();
}

impl Stems {
    /// Joins what each index says that each pattern stands for.
    fn join(found: &[Vec<StemList>], patterns: usize, clock: &Clock) -> Self {
        let ticks = Ticks::new(clock);
        let of = |pattern: usize| {
            ticks.look();
            let mut stems: Vec<&str> =
                found.iter().flat_map(|index| index[pattern].iter()).collect();
            order(&mut stems, clock);
            stems
        };
        let of_pattern: Vec<Vec<&str>> = (0..patterns).map(of).collect();
        let mut all = of_pattern.concat();
        order(&mut all, clock);
        ticks.look();
        // Both are in order, so each stem is found after the one before.
        let places = |stems: &Vec<&str>| {
            let mut rest = all.iter().enumerate();
            let place = |stem| {
                ticks.tick(1);
                Some(rest.find(|(_, s)| *s == stem)?.0)
            };
            stems.iter().filter_map(place).collect()
        };
        let of_pattern = of_pattern.iter().map(places).collect();
        let owned = |stem: &str| {
            ticks.tick(1);
            stem.to_owned()
        };
        Self { all: all.into_iter().map(owned).collect(), of_pattern, fuzzy_compounds: Vec::new() }
    }
}

impl Counts {
    fn add(mut self, other: Self) -> Self {
        self.documents += other.documents;
        self.with.iter_mut().zip(other.with).for_each(|(sum, n)| *sum += n);
        self
    }
}

impl Weights {
    /// The words of a combined search over several indexes, which all count the same.
    pub(super) fn alike(parts: &[Part<'_>], schema: &IndexSchema, query: &QueryKind) -> Self {
        let stems = stems_of_tree(parts, schema, query);
        let len = stems.all.len();
        Self { idfs: vec![1.0; len], present: vec![true; len], stems, shown: OnceLock::new() }
    }

    fn new(stems: Stems, counts: &Counts) -> Self {
        let small = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
        let documents = small(counts.documents).max(1);
        let weight = |&with: &u64| idf(documents, small(with).clamp(1, documents));
        let idfs = counts.with.iter().map(weight).collect();
        let present = counts.with.iter().map(|&with| with > 0).collect();
        Self { stems, idfs, present, shown: OnceLock::new() }
    }

    /// The words that a pattern stands for.
    pub(super) fn words_of(&self, pattern: usize) -> Arc<Vec<Searched>> {
        let one = |&n: &usize| Searched {
            stem: self.stems.all[n].clone(),
            idf: self.idfs[n],
            patterns: 1,
        };
        let all = |places: &Vec<usize>| Arc::new(places.iter().map(one).collect());
        let shown = self.shown.get_or_init(|| self.stems.of_pattern.iter().map(all).collect());
        Arc::clone(&shown[pattern])
    }

    pub(super) fn of(&self, stems: &[String]) -> Vec<f32> {
        let of = |stem| self.stems.all.binary_search(stem).map_or(0.0, |i| self.idfs[i]);
        stems.iter().map(of).collect()
    }

    pub(super) fn has(&self, stem: &str) -> bool {
        self.stems.all.binary_search_by(|s| s.as_str().cmp(stem)).is_ok_and(|i| self.present[i])
    }

    /// The stems that the patterns stand for, for an explanation or for highlighting.
    fn into_searched(self) -> Vec<Searched> {
        let mut patterns = vec![0u64; self.stems.all.len()];
        for (pattern, places) in self.stems.of_pattern.iter().take(64).enumerate() {
            for &i in places {
                patterns[i] |= 1 << pattern;
            }
        }
        let stems = self.stems.all.into_iter().zip(self.idfs).zip(patterns);
        stems.map(|((stem, idf), patterns)| Searched { stem, idf, patterns }).collect()
    }
}

/// Each step would pass this between servers. In tests it goes through JSON, as it could there.
#[cfg(not(test))]
fn sent<T>(what: T) -> T {
    what
}

#[cfg(test)]
fn sent<T: Serialize + serde::de::DeserializeOwned>(what: T) -> T {
    serde_json::from_str(&serde_json::to_string(&what).unwrap()).unwrap()
}

/// Runs a step in each index.
fn in_each<T: Send>(
    parts: &[Part<'_>],
    parallel: bool,
    run: impl Fn(Part<'_>) -> T + Sync,
) -> Vec<T> {
    if parallel {
        parts.par_iter().map(|&part| part.clock.thread(|| run(part))).collect()
    } else {
        parts.iter().map(|&part| run(part)).collect()
    }
}

/// The stems of the words near those of a search.
fn stems_near(similar: Option<&Near>) -> impl Iterator<Item = &String> {
    similar.into_iter().flat_map(KeyedMap::values).flatten().map(|(stem, _)| stem)
}

/// The stems of a search for words. They follow from the search alone.
fn stems_of_words(
    schema: &IndexSchema,
    query: &QueryKind,
    similar: Option<&Near>,
) -> Option<Stems> {
    let analyzer = Analyzer::new(schema.language);
    let mut all: Vec<String> = match query {
        QueryKind::Terms { terms, .. } => {
            terms.iter().flat_map(|t| schema.synonyms.stems(&lowercase(t), analyzer)).collect()
        }
        QueryKind::Phrase { terms, open_start: false, open_end: false, .. } => {
            terms.iter().map(|t| analyzer.stem_owned(t)).collect()
        }
        QueryKind::MatchAll => Vec::new(),
        QueryKind::Prefix { .. }
        | QueryKind::Infix { .. }
        | QueryKind::InfixTerms { .. }
        | QueryKind::Fuzzy { .. }
        | QueryKind::Phrase { .. }
        | QueryKind::Combined { .. } => return None,
    };
    all.extend(stems_near(similar).cloned());
    all.sort_unstable();
    all.dedup();
    Some(Stems { all, of_pattern: Vec::new(), fuzzy_compounds: Vec::new() })
}

/// Whether `Planner` looks up the words of a search. It has whole words and patterns together.
fn is_planned(query: &QueryKind) -> bool {
    match query {
        QueryKind::Combined { .. }
        | QueryKind::Phrase { .. }
        | QueryKind::Prefix { prefer_exact: true, .. } => true,
        QueryKind::Fuzzy { term, max_dist, .. } => needs_cjk_fuzzy_plan(term, *max_dist),
        _ => false,
    }
}

/// The stems of its whole words, and those that each of its patterns stands for in any index.
fn stems_of_tree(parts: &[Part<'_>], schema: &IndexSchema, query: &QueryKind) -> Stems {
    let patterns = plan::different_patterns(query);
    let Some(look) = parts.first().map(|p| Lookup::new(p.clock)) else { return Stems::default() };
    let mut found = in_each(parts, true, |p| {
        let of = |(asked, fields): &(plan::Asked, _)| {
            let pattern = asked.pattern(Analyzer::new(schema.language));
            stems_of(p.segments, p.l0, &look, &[pattern], *fields)
        };
        sent(patterns.iter().flat_map(of).collect::<Vec<StemList>>())
    });
    // The whole words are one more list, which belongs to no pattern.
    let mut words = Vec::new();
    plan::stems_of_words(query, schema, &mut words);
    let fuzzy_compounds = plan::collect_fuzzy_compounds(parts, schema, query);
    for fc in &fuzzy_compounds {
        for part_slots in &fc.parts {
            for slot in part_slots {
                words.extend(slot.iter().cloned());
            }
        }
    }
    words.extend(stems_near(parts.first().and_then(|part| part.similar)).cloned());
    for lists in &mut found {
        lists.push(StemList::default());
    }
    if let Some(list) = found.first_mut().and_then(|lists| lists.last_mut()) {
        *list = StemList::of(words.iter().map(String::as_str).collect(), look.clock);
    }
    let mut stems = Stems::join(&found, patterns.len() + 1, look.clock);
    stems.of_pattern.pop();
    stems.fuzzy_compounds = fuzzy_compounds;
    stems
}

/// The stems that the prefix, the parts or the typo of a search stand for in any index.
fn stems_of_patterns(parts: &[Part<'_>], schema: &IndexSchema, query: &QueryKind) -> Stems {
    if is_planned(query) {
        return stems_of_tree(parts, schema, query);
    }
    let (words, together) = match query {
        QueryKind::Prefix { prefix: word, .. }
        | QueryKind::Infix { needle: word, .. }
        | QueryKind::Fuzzy { term: word, .. } => (vec![lowercase(word)], false),
        QueryKind::InfixTerms { needles, require_all, .. } => {
            let mut seen = KeyedSet::default();
            let words = needles.iter().map(|n| lowercase(n)).filter(|n| seen.insert(n.clone()));
            (words.collect(), *require_all)
        }
        _ => (Vec::new(), false),
    };
    let analyzer = Analyzer::new(schema.language);
    let patterns: Vec<Pattern<'_>> = match query {
        QueryKind::Prefix { .. } => vec![Pattern::Prefix(&words[0])],
        QueryKind::Infix { .. } => vec![Pattern::Parts(&words)],
        QueryKind::Fuzzy { max_dist, .. } => {
            vec![Pattern::Typo { word: &words[0], max_dist: *max_dist, analyzer }]
        }
        QueryKind::InfixTerms { .. } if together => words
            .iter()
            .map(|w| Pattern::InfixTerms { parts: std::slice::from_ref(w), analyzer })
            .collect(),
        QueryKind::InfixTerms { .. } => vec![Pattern::InfixTerms { parts: &words, analyzer }],
        _ => Vec::new(),
    };
    let fields = query.field_mask();
    let Some(look) = parts.first().map(|p| Lookup::new(p.clock)) else { return Stems::default() };
    let found =
        in_each(parts, true, |p| sent(stems_of(p.segments, p.l0, &look, &patterns, fields)));
    Stems::join(&found, patterns.len(), look.clock)
}

/// For a search for any one of several parts of words, the first of them that each stem of `searched`
/// is of, or nothing for other searches. The search itself takes the parts as one pattern.
pub(super) fn parts_of_stems(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    req: &SearchRequest,
    needles: &[String],
    searched: &[Searched],
) -> Vec<usize> {
    let QueryKind::InfixTerms { require_all: false, highlight: true, field_mask, .. } = req.query
    else {
        return Vec::new();
    };
    if needles.len() < 2 || searched.is_empty() {
        return Vec::new();
    }
    let analyzer = Analyzer::new(schema.language);
    // Where each stem is in the dictionary of each segment, in order. No huge word is marked by its stem.
    let known = searched.iter().enumerate().filter(|(_, s)| s.stem.len() <= STRETCH);
    let Some(ticks) = parts.first().map(|part| Ticks::new(part.clock)) else { return Vec::new() };
    let places = |seg: &Arc<MmapSegment>| -> Vec<(u32, usize)> {
        let find = |(at, s): (usize, &Searched)| {
            ticks.tick(1);
            Some((seg.dict().lookup_term(&s.stem)?.0, at))
        };
        known.clone().filter_map(find).collect()
    };
    let places: Vec<Vec<_>> = parts.iter().flat_map(|p| p.segments).map(places).collect();
    let mut of = vec![usize::MAX; searched.len()];
    // One after another, because each can stand for very many stems.
    for (number, needle) in needles.iter().enumerate() {
        let mut places = places.iter();
        let mut add = |at: usize| of[at] = of[at].min(number);
        for part in parts {
            let pattern = Pattern::InfixTerms { parts: std::slice::from_ref(needle), analyzer };
            let (tids, in_memory) =
                pattern.matches(part.segments, part.l0, field_mask, &Lookup::new(part.clock));
            for (tids, places) in tids.into_iter().zip(&mut places) {
                for tid in tids {
                    ticks.tick(1);
                    if let Ok(i) = places.binary_search_by_key(&tid, |place| place.0) {
                        add(places[i].1);
                    }
                }
            }
            for stem in &in_memory {
                if let Ok(at) = searched.binary_search_by(|s| s.stem.as_str().cmp(stem)) {
                    add(at);
                }
            }
        }
    }
    of
}

fn count(part: Part<'_>, customer: Option<u32>, stems: &[String]) -> Counts {
    let Part { segments, l0, clock, .. } = part;
    let ticks = Ticks::new(clock);
    let Some(customer) = customer else {
        let with = |stem: &String| {
            ticks.tick(1);
            let saved = segments.iter().filter_map(|s| s.dict().lookup_term(stem));
            saved.map(|(_, meta)| u64::from(meta.df)).sum::<u64>() + u64::from(l0.term_df(stem))
        };
        let documents = u64::from(part.live_docs());
        return Counts { documents, with: stems.iter().map(with).collect() };
    };
    let (docs, with) = l0.customer_counts(customer, stems, clock);
    let mut counts =
        Counts { documents: u64::from(docs), with: with.into_iter().map(u64::from).collect() };
    for seg in segments {
        let Some((range, docs)) = CustomerRange::of(seg, customer) else { continue };
        counts.documents += u64::from(docs);
        for (n, stem) in counts.with.iter_mut().zip(stems) {
            ticks.tick(1);
            let found = seg.dict().lookup_term(stem);
            *n += found.map_or(0, |(tid, meta)| u64::from(range.df(tid, meta)));
        }
    }
    counts
}

/// Where the merge is in the hits of one index.
struct Head<'a> {
    index: usize,
    rest: &'a [InternalHit],
    /// Read only when two scores are equal.
    key: OnceCell<CanonicalKey>,
}

/// Streams up to `limit` merged hits from `ranked` across indexes in `sort` order, checking
/// `clock` on every step so broad multi-index merges honor search timeouts.
fn merge_best(
    parts: &[Part<'_>],
    ranked: &[(Ranked, Option<SearchProfile>)],
    sort: SortBy,
    limit: usize,
    mut on_hit: impl FnMut(usize, InternalHit) -> io::Result<()>,
) -> io::Result<()> {
    let Some(clock) = parts.first().map(|p| p.clock) else { return Ok(()) };
    let ticks = Ticks::new(clock);
    let key = |head: &Head<'_>| {
        *head.key.get_or_init(|| parts[head.index].canonical_key(&head.rest[0], &ticks).0)
    };
    let order = |x: &Head<'_>, y: &Head<'_>| -> Ordering {
        let (a, b) = (&x.rest[0], &y.rest[0]);
        let first = match sort {
            SortBy::Relevance => b.score.total_cmp(&a.score).then_with(|| key(x).cmp(&key(y))),
            SortBy::YearDesc => (b.sort_year.cmp(&a.sort_year)).then(a.ext_id.cmp(&b.ext_id)),
            SortBy::YearAsc => (a.sort_year, a.ext_id).cmp(&(b.sort_year, b.ext_id)),
            SortBy::IdAsc => a.ext_id.cmp(&b.ext_id),
            SortBy::IdDesc => b.ext_id.cmp(&a.ext_id),
        };
        first.then(x.index.cmp(&y.index))
    };
    let mut heads: Vec<Head<'_>> = ranked
        .iter()
        .enumerate()
        .filter(|(_, (r, _))| !r.hits.is_empty())
        .map(|(index, (r, _))| Head { index, rest: &r.hits, key: OnceCell::new() })
        .collect();
    for _ in 0..limit {
        let Some(at) = (0..heads.len()).min_by(|&a, &b| order(&heads[a], &heads[b])) else {
            break;
        };
        ticks.tick((heads.len() as u32).max(1));
        let head = &mut heads[at];
        let hit = (head.index, head.rest[0]);
        head.rest = &head.rest[1..];
        head.key = OnceCell::new();
        if head.rest.is_empty() {
            heads.swap_remove(at);
        }
        on_hit(hit.0, hit.1)?;
    }
    Ok(())
}

/// Which hits of which index make the page, the best first. The hits of each index are in order. Equal
/// ones come in the order of the indexes.
fn best(
    parts: &[Part<'_>],
    ranked: &[(Ranked, Option<SearchProfile>)],
    sort: SortBy,
    offset: usize,
    limit: usize,
) -> Vec<(usize, InternalHit)> {
    let mut page = Vec::new();
    let mut seen = 0usize;
    let _ = merge_best(parts, ranked, sort, offset.saturating_add(limit), |index, hit| {
        if seen >= offset {
            page.push((index, hit));
        }
        seen += 1;
        Ok(())
    });
    page
}

/// Searches several indexes.
pub(super) fn search(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    req: &SearchRequest,
    keys: bool,
    unclamped: bool,
) -> io::Result<SearchResponse> {
    parts.iter().try_for_each(|p| p.check_filter(req))?;
    let started = Instant::now();
    let ms = || started.elapsed().as_secs_f64() * 1e3;
    let limit = if unclamped { req.limit.max(1) } else { req.effective_limit() };
    let offset = if unclamped { req.offset } else { req.effective_offset() };

    let words = stems_of_words(schema, &req.query, parts.first().and_then(|part| part.similar));
    let is_pattern = words.is_none();
    let stems = sent(words.unwrap_or_else(|| stems_of_patterns(parts, schema, &req.query)));
    let customer = req.filter.one_customer();
    let many = is_pattern || (customer.is_some() && parts.len() * stems.all.len() >= 32);
    let count = |part: &Part<'_>| sent(count(*part, customer, &stems.all));
    // Added up as they come, because each is as long as the list of stems.
    let counts = if many {
        parts.par_iter().map(|part| part.clock.thread(|| count(part))).reduce_with(Counts::add)
    } else {
        parts.iter().map(count).reduce(Counts::add)
    };
    let counts = counts.unwrap_or_else(|| Counts { documents: 0, with: vec![0; stems.all.len()] });
    let matching: u64 = counts.with.iter().sum();
    let weights = Weights::new(stems, &counts);
    let counted = ms();

    let parallel = is_pattern
        || matching >= PARALLEL_DOCS
        || req.need_facets
        || !req.facets.is_empty()
        || !req.filter.is_empty()
        || matches!(req.query, QueryKind::MatchAll);
    let is_grouped = req.group_by.is_some();
    let grouped_parts: Vec<Part<'_>>;
    let parts = if is_grouped {
        grouped_parts = parts.iter().map(|p| p.for_grouped()).collect();
        grouped_parts.as_slice()
    } else {
        parts
    };
    let budget = is_grouped.then(|| GroupBudget::new(MOST_GROUP_CANDIDATES));
    let fetch_limit = limit.saturating_add(offset);
    // Run grouped multi-index ranking sequentially against one shared `GroupBudget` so total
    // candidates materialized across all indexes cannot exceed `MOST_GROUP_CANDIDATES + 1`.
    let ran_parallel = !is_grouped && parallel;
    let found = in_each(parts, ran_parallel, |p| {
        let req_p = p.request_for(req);
        let recorder = req_p.profile.then(Recorder::new);
        let (mut ranked, to_count) = rank_and_match(
            &req_p,
            |req| {
                let limit = if req.sort.is_empty() {
                    budget.as_ref().map_or(fetch_limit, GroupBudget::remaining_cap)
                } else {
                    0
                };
                rank_budgeted(
                    p,
                    schema,
                    req,
                    Some(&weights),
                    (0, limit),
                    None,
                    recorder.as_ref(),
                    budget.as_ref(),
                )
            },
            |req| rank(p, schema, req, Some(&weights), (0, 0), None, None),
            p.clock,
        );
        let matched = *ranked.matched.take().unwrap_or_default();
        ((ranked, recorder.map(|r| r.finish(p.l0.len()))), (matched, to_count))
    });
    if let Some(budget) = &budget {
        if budget.exceeded() || found.iter().any(|((r, _), _)| r.group_overflow) {
            return Err(group_cap_error(budget.most()));
        }
    }
    let (mut ranked, matched): (Vec<_>, Vec<_>) = found.into_iter().unzip();
    let (matched, to_count): (Vec<_>, Vec<_>) = matched.into_iter().unzip();
    let mut sorted = Vec::new();
    let mut collapsed = None;
    let page = if let Some(group_by) = req.group_by.as_deref() {
        let c = if req.sort.is_empty() {
            let mut collapser = super::group::Collapser::new(parts, group_by, offset, limit);
            merge_best(parts, &ranked, effective_sort(req), usize::MAX, |index, hit| {
                collapser.push(index, hit)
            })?;
            collapser.finish()
        } else {
            let scored = super::sorted::scored(req);
            let by_relevance = |only: &[super::sorted::Only], count: usize| {
                let only = parts.iter().zip(only);
                let parts: Vec<_> =
                    only.map(|(&part, only)| Part { only: Some(only), ..part }).collect();
                let ranked = in_each(&parts, false, |part| {
                    let scored_p = part.request_for(&scored);
                    let cap = part.only.map_or(count, super::sorted::Only::len);
                    let tie_budget = GroupBudget::new(cap);
                    (
                        rank_budgeted(
                            part,
                            schema,
                            &scored_p,
                            Some(&weights),
                            (0, count),
                            None,
                            None,
                            Some(&tie_budget),
                        ),
                        None,
                    )
                });
                best(&parts, &ranked, SortBy::Relevance, 0, count)
            };
            let mut c = super::sorted::collapse_in_order(
                parts,
                &matched,
                req,
                group_by,
                offset,
                limit,
                &by_relevance,
            )?;
            if req.explain && plan::has_score(&req.query) {
                let mut refs: Vec<(usize, &mut InternalHit)> = Vec::new();
                for g in &mut c.hits {
                    refs.push((g.index, &mut g.lead));
                    for (ei, ehit) in &mut g.extras {
                        refs.push((*ei, ehit));
                    }
                }
                super::sorted::read_scores(parts, &mut refs, &by_relevance);
            }
            c
        };
        collapsed = Some(c);
        Vec::new()
    } else if req.sort.is_empty() {
        best(parts, &ranked, effective_sort(req), offset, limit)
    } else {
        let scored = super::sorted::scored(req);
        sorted = super::sorted::page(parts, &matched, req, offset, limit, &|only, count| {
            let only = parts.iter().zip(only);
            let parts: Vec<_> =
                only.map(|(&part, only)| Part { only: Some(only), ..part }).collect();
            let ranked = in_each(&parts, parallel, |part| {
                let scored_p = part.request_for(&scored);
                (rank(part, schema, &scored_p, Some(&weights), (0, count), None, None), None)
            });
            best(&parts, &ranked, SortBy::Relevance, 0, count)
        });
        sorted.iter().map(|sorted| (sorted.index, sorted.hit)).collect()
    };
    let searched = ms();
    // Each index has its own lists of the words.
    let mut combined: Vec<_> =
        ranked.iter_mut().map(|(ranked, _)| ranked.words.combined.take()).collect();
    // The rest is the same for all indexes, so it is kept once.
    let mut words = SearchedWords::none();
    if let Some((first, _)) = ranked.first_mut() {
        std::mem::swap(&mut words, &mut first.words);
    }
    let is_typo = matches!(words.highlight_mode, HighlightMode::Typo(_));
    if is_pattern && !is_planned(&req.query) && (req.explain || words.want_highlight) {
        words.pattern_stems = weights.into_searched();
        if is_typo {
            words.highlight_stems = words.pattern_stems.iter().map(|s| s.stem.clone()).collect();
        }
        words.parts_of_stems =
            parts_of_stems(parts, schema, req, &words.highlight_stems, &words.pattern_stems);
    }

    let (mut total_hits, mut facets) = (0, None::<FacetCounts>);
    let to_count: Option<Vec<_>> = to_count.into_iter().collect();
    let counts = super::counts::count(parts, to_count.as_ref().unwrap_or(&matched), req);
    let mut profiles = Vec::new();
    let mut groups = None;
    let hits = if let Some(collapsed) = collapsed {
        for (index, (ranked, profile)) in ranked.into_iter().enumerate() {
            if let Some(fc) = ranked.facets {
                merge_into_opt_facets(&mut facets, fc, parts[index].clock);
            }
            profiles.extend(profile);
        }
        total_hits = collapsed.total_groups;
        let (lead_hits, hit_groups) =
            super::group::hydrate_grouped(parts.len(), collapsed.hits, |index, here| {
                words.combined = combined[index].take();
                read_hits(parts[index], schema, req, keys, here, &words)
            })?;
        groups = Some(Box::new(hit_groups));
        lead_hits
    } else {
        let mut own = Vec::new();
        for (index, (ranked, profile)) in ranked.into_iter().enumerate() {
            let here: Vec<InternalHit> =
                page.iter().filter(|(i, _)| *i == index).map(|(_, hit)| *hit).collect();
            words.combined = combined[index].take();
            let read = read_hits(parts[index], schema, req, keys, &here, &words)?;
            own.push(read.into_iter().peekable());
            total_hits += ranked.total_hits;
            if let Some(counts) = ranked.facets {
                merge_into_opt_facets(&mut facets, counts, parts[index].clock);
            }
            profiles.extend(profile);
        }
        // `read_hits` leaves out a hit in memory whose text ID is gone.
        let mut hits: Vec<SearchHit> = Vec::with_capacity(page.len());
        for (index, hit) in &page {
            let Some(read) = own[*index].next_if(|h| h.id == hit.ext_id) else { continue };
            hits.push(read);
        }
        hits
    };
    let next =
        if is_grouped { None } else { super::next_page(parts, schema, &mut sorted, req, limit)? };
    let total = ms();
    let profile = req.profile.then(|| {
        Box::new(SearchProfile {
            total_ms: total,
            prepare_ms: counted,
            segments_ms: searched - counted,
            memory_ms: 0.0,
            finish_ms: total - searched,
            parallel: ran_parallel || profiles.iter().any(|p| p.parallel),
            memory_docs: profiles.iter().map(|p| p.memory_docs).sum(),
            segments: profiles.into_iter().flat_map(|p| p.segments).collect(),
        })
    });
    let response =
        SearchResponse { hits, total_hits, facets, counts, groups, ..SearchResponse::default() };
    Ok(SearchResponse { next, profile, ..response })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checked::whole;
    use crate::clock::{is_search_timeout, Clock, Deadline};
    use crate::memtable::L0Memtable;

    #[test]
    fn best_merge_checks_clock_and_stops_on_deadline() {
        let (deadline, _) = Deadline::at_look(1);
        let clock = Clock::new(None, Some(&deadline));
        let l0 = L0Memtable::empty([1.0, 1.0, 1.0, 1.0]);
        let parts: Vec<Part<'_>> =
            (0..16).map(|_| Part::new(None, &[], &[], &l0, &clock)).collect();
        let ranked: Vec<(Ranked, Option<SearchProfile>)> = (0..16)
            .map(|i| {
                let hits: Vec<InternalHit> = (0..256)
                    .map(|j| InternalHit {
                        ext_id: (i * 1000 + j) as u64,
                        score: (1000 - j) as f32,
                        seg_idx: 0,
                        internal_doc: j as u32,
                        body_pos: None,
                        sort_year: 0,
                    })
                    .collect();
                (
                    Ranked {
                        hits,
                        total_hits: 256,
                        facets: None,
                        matched: None,
                        words: SearchedWords::none(),
                        group_overflow: false,
                    },
                    None,
                )
            })
            .collect();
        let err = whole(|| {
            let _ = best(&parts, &ranked, SortBy::IdAsc, 0, usize::MAX);
            Ok(())
        })
        .unwrap_err();
        assert!(is_search_timeout(&err), "{err}");
    }

    #[test]
    fn grouped_multi_index_profile_reports_parallel_false_when_ranking_is_sequential() {
        let base = std::env::temp_dir().join(format!(
            "talon_many_prof_par_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "id": "id", "title": "title", "page_url": "filter" }
        }))
        .unwrap();
        let eng_a = crate::TalonEngine::create_empty(&base.join("a"), schema.clone()).unwrap();
        let eng_b = crate::TalonEngine::create_empty(&base.join("b"), schema).unwrap();
        for (eng, id) in [(&eng_a, 1u64), (&eng_b, 2u64)] {
            let raw = serde_json::to_vec(&serde_json::json!([
                { "id": id, "title": "hello", "page_url": "/p" }
            ]))
            .unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
        }
        let both = crate::SeveralIndexes::new(vec![("a", &eng_a), ("b", &eng_b)]).unwrap();
        let parse = |body: serde_json::Value| {
            serde_json::from_value::<crate::SearchBody>(body)
                .unwrap()
                .into_search_request(eng_a.mapper())
                .unwrap()
        };

        let ungrouped = both
            .search(&parse(serde_json::json!({
                "query": { "kind": "match_all" },
                "profile": true
            })))
            .unwrap();
        assert!(ungrouped.profile.as_deref().unwrap().parallel);

        let grouped = both
            .search(&parse(serde_json::json!({
                "query": { "kind": "match_all" },
                "group_by": "page_url",
                "profile": true
            })))
            .unwrap();
        assert_eq!(grouped.total_hits, 1);
        assert!(!grouped.profile.as_deref().unwrap().parallel);

        let _ = std::fs::remove_dir_all(&base);
    }
}
