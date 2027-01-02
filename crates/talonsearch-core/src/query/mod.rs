mod combined;
#[cfg(test)]
mod combined_tests;
mod complete;
mod correct;
mod counts;
mod cursor;
mod cut_phrase;
mod expand;
mod filter;
mod group;
mod ids;
mod many;
mod marks;
mod near;
#[cfg(test)]
mod near_tests;
mod no_hits;
mod pages;
mod parts;
mod phrase;
mod plan;
pub(crate) mod profile;
mod scorers;
mod sorted;
#[cfg(test)]
mod stop_tests;
mod suggest;
pub(crate) mod typed;

pub(crate) use complete::complete;
pub(crate) use filter::add_live_ids;
pub use ids::{pack_json, push_number, MatchingIds};
pub(crate) use pages::PrivateError;
pub use pages::{HitPages, IndexState};
pub(crate) use scorers::{ScoreWindow, PLACES_STEPS, WINDOW, WINDOW_LAST, WINDOW_STEPS};

use self::counts::{count, rank_and_match, Matched};
use self::cursor::{
    just_below, Cutoff, InternalHit, PostingCursor, ScoredDoc, ScoredMeta, SharedBest,
};
use self::expand::{expand_everywhere, expand_weighed, Expanded, Lookup, Pattern, Searched};
use self::filter::{
    build_excluded_bitmap, compute_facets, merge_facets, resolve_filter_cached,
    resolve_filter_with_flags, FilterFlags,
};
use self::many::Weights;
use self::marks::{with_stem, Marks};
use self::phrase::search_l1_phrase_scored;
use self::profile::{Instant, Recorder};
use self::scorers::{
    search_l1_groups_and, search_l1_match_all, search_l1_metas_scored, search_l1_synonym_and,
    search_l1_terms_general,
};
use self::sorted::{Only, SortedHit};
use self::typed::TypedWords;
use crate::analyzer::{for_each_token_span, is_cjk_compound, lowercase, Analyzer};
use crate::checked::whole;
use crate::clock::{
    group_cap_error, Clock, GroupBudget, Stopped, Ticks, LONG, MOST_GROUP_CANDIDATES, MOST_SCORES,
};
use crate::codec::{
    bm25f_score_from_qtf, from_whole_score, idf, pack_bm25f_tf, typed_gain, whole_score, TYPED,
};
use crate::combined::{needs_cjk_fuzzy_plan, prepare_request};
use crate::dict::TermMeta;
use crate::doc::{
    DocInput, FacetCounts, FieldMask, FieldWeights, FilterSpec, GroupBy, QueryKind, ScoreExplain,
    SearchHit, SearchRequest, SearchResponse, SimilarWords, SortBy, TermExplain, MAX_SEARCH_LIMIT,
};
use crate::keyed::{KeyedMap, KeyedSet, KeyedState};
use crate::memtable::{bm25f_weighted_score, CanonicalKey, L0Counts, L0Exclude, L0Hit, L0Memtable};
use crate::own::{After, FieldCounts};
use crate::packing::{BitPacker, BitPacker4x};
use crate::schema::IndexSchema;
use crate::segment::{CachedFilter, MmapSegment, SegmentTombstones};
use crate::snippet::SnippetOpts;
use crate::synonyms::{each_once, Places};
use crate::{invalid_input, HUGE_BATCH_DOCS};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::FxHashSet;
use serde_json::Value;
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::io;
use std::sync::Arc;

/// Maintains a running tie-safe lower bound (1 ULP below the `k`-th highest score) incrementally
/// in O(log k) per hit instead of re-selecting over all accumulated hits on every segment.
struct RunningThreshold {
    k: usize,
    heap: BinaryHeap<Reverse<u32>>,
}

impl RunningThreshold {
    fn new(k: usize) -> Self {
        let cap = if k == 0 { 0 } else { k.min(4_096).saturating_add(1) };
        Self { k, heap: std::collections::BinaryHeap::with_capacity(cap) }
    }

    #[inline]
    fn push_hits(&mut self, hits: &[InternalHit]) {
        if self.k == 0 {
            return;
        }
        for h in hits {
            let bits = h.score.to_bits();
            if self.heap.len() < self.k {
                self.heap.push(std::cmp::Reverse(bits));
            } else if let Some(&std::cmp::Reverse(min_b)) = self.heap.peek() {
                if h.score > f32::from_bits(min_b) {
                    self.heap.pop();
                    self.heap.push(std::cmp::Reverse(bits));
                }
            }
        }
    }

    #[inline]
    fn lower_bound(&self) -> f32 {
        if self.k == 0 || self.heap.len() < self.k {
            return 0.0;
        }
        let kth = f32::from_bits(self.heap.peek().unwrap().0);
        if kth > 0.0 {
            just_below(kth)
        } else {
            0.0
        }
    }
}

/// With fewer segments than this, one thread reads them all.
const PARALLEL_SEG_THRESHOLD: usize = 4;

/// A search wakes threads only when the segments beside the largest one have this many documents. One thread
/// reads the largest anyway, and waking the others takes as long as reading some thousands of documents. Tests
/// have few documents, and use the threads for them too.
const SPARE_DOCS: u64 = if cfg!(test) { 1 } else { 4096 };
/// The same for documents that have one of the words, which are read faster.
const SPARE_MATCHES: u64 = if cfg!(test) { 1 } else { 16_384 };

fn has_work_for_threads<'a>(
    segments: impl IntoIterator<Item = &'a Arc<MmapSegment>, IntoIter: ExactSizeIterator>,
) -> bool {
    let segments = segments.into_iter();
    segments.len() >= PARALLEL_SEG_THRESHOLD
        && beside_largest(segments.map(|seg| seg.meta.doc_count.into())) >= SPARE_DOCS
}

/// The sum of all but the largest number.
fn beside_largest(numbers: impl Iterator<Item = u64>) -> u64 {
    let (sum, most) = numbers.fold((0, 0), |(sum, most), n| (sum + n, n.max(most)));
    sum - most
}

#[cfg(test)]
thread_local! {
    static FORCE_THREADS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Beyond this many segments even short dictionary lookups and one
/// posting list per segment add up to more than a worker wakeup.
const SERIAL_LIST_LIMIT: usize = 12;

/// A worker wakeup takes about 0.02 ms. Use the first segment to estimate
/// how much time the others would take on the calling thread.
fn worth_waking(start: Instant, remaining: usize) -> bool {
    #[cfg(test)]
    if let Some(force) = FORCE_THREADS.get() {
        return force;
    }
    start.elapsed().as_nanos() * remaining as u128 >= 20_000
}

// Share the segment loop and its parallel workers across the different scorers.
type ScoreOne<'a> = dyn Fn(
        usize,
        &MmapSegment,
        &SegmentTombstones,
        Option<&RoaringBitmap>,
        Option<(u32, u32)>,
        Cutoff<'_>,
        usize,
        Option<&mut Option<RoaringBitmap>>,
    ) -> (Vec<ScoredDoc>, u64)
    + Sync
    + 'a;

/// One segment's share of a scored run: its position, hits, total and facet findings.
type SegRun = (usize, Vec<InternalHit>, u64, Option<Box<FoundIn>>);

/// Runs a per-segment scorer either serially (for 1–3 segments, avoiding thread-pool overhead)
/// or in parallel across Rayon threads (for 4+ segments, e.g. multi-million-doc wave indexes),
/// which raise each other's [`Cutoff`] as they go.
#[expect(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "unified serial/parallel multi-segment fan-out helper"
)]
fn run_segments_scored(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    clock: &Clock,
    filter: &FilterSpec,
    exclude_stems: &[String],
    fetch_limit: usize,
    can_share_threshold: bool,
    need_facets: bool,
    need_sort_year: bool,
    prefer_parallel: bool,
    all_hits: &mut Vec<InternalHit>,
    total_hits: &mut u64,
    merged_facets: &mut Gathered<'_>,
    recorder: Option<&Recorder>,
    score_one: &ScoreOne<'_>,
) {
    let allows_all = filter.is_empty();
    let filter_flags = if allows_all { FilterFlags::PLAIN } else { FilterFlags::of(filter) };
    let (built_in, matched) = (merged_facets.built_in.is_some(), merged_facets.matched.is_some());
    let only = merged_facets.only;
    let search_one = |seg_idx: usize,
                      seg: &MmapSegment,
                      ts: &SegmentTombstones,
                      start: Cutoff<'_>,
                      seg_limit: usize,
                      hits: &mut Vec<InternalHit>|
     -> (u64, Option<Box<FoundIn>>) {
        if seg.meta.doc_count == 0 {
            return (0, None);
        }
        // Zonemap: no document of this segment can pass the year filter, so it gives no hits,
        // no total and no facets. Planning (and with it the corpus statistics) already ran over
        // every segment, exactly as without the skip.
        if seg.meta.years_disjoint(filter.year_min, filter.year_max) {
            return (0, None);
        }
        let resolved = match only.map(|only| &only.segments[seg_idx]) {
            None if allows_all => None,
            None => resolve_filter_with_flags(seg, filter, filter_flags, start.ticks),
            Some(only) if only.is_empty() => Some(CachedFilter::Empty),
            Some(only) => Some(CachedFilter::Bitmap(Arc::new(only.clone()))),
        };
        if matches!(resolved, Some(CachedFilter::Empty)) {
            return (0, None);
        }
        let filter_bm = match &resolved {
            Some(CachedFilter::Bitmap(bm)) => Some(bm.as_ref()),
            _ => None,
        };
        let filter_range = match &resolved {
            Some(CachedFilter::Range(lo, hi)) => Some((*lo, *hi)),
            _ => None,
        };
        let docs = match &resolved {
            Some(CachedFilter::Bitmap(bm)) => bm.len(),
            Some(CachedFilter::Range(lo, hi)) => u64::from(hi - lo) + 1,
            _ => u64::MAX,
        };
        let start = start.for_docs(docs);
        let excl_filter_ts = match &resolved {
            Some(CachedFilter::Exclude(bm)) => Some(ts.with_union_arc(bm)),
            _ => None,
        };
        let base_ts = excl_filter_ts.as_ref().unwrap_or(ts);
        let merged_ts_owned = if exclude_stems.is_empty() {
            None
        } else {
            let excl =
                build_excluded_bitmap(seg, exclude_stems, filter_bm, filter_range, start.ticks);
            (!excl.is_empty()).then(|| base_ts.with_union_bitmap(&excl))
        };
        let active_ts = merged_ts_owned.as_ref().unwrap_or(base_ts);
        let mut facet_bm: Option<RoaringBitmap> = None;
        let (scored, seg_total) = score_one(
            seg_idx,
            seg,
            active_ts,
            filter_bm,
            filter_range,
            start,
            seg_limit,
            need_facets.then_some(&mut facet_bm),
        );
        let before = hits.len();
        if scored.len() > LONG {
            extend_hits_long(hits, seg, seg_idx, scored, start.ticks);
        } else {
            hits.extend(scored.into_iter().map(|sd| InternalHit {
                ext_id: seg.external_id(sd.doc_id),
                score: sd.score,
                seg_idx,
                internal_doc: sd.doc_id,
                body_pos: sd.body_pos,
                sort_year: 0,
            }));
        }
        if need_sort_year {
            let seg_hits = &mut hits[before..];
            let years = seg.years(seg_hits.iter().map(|hit| hit.internal_doc), start.ticks);
            seg_hits.iter_mut().zip(years).for_each(|(hit, year)| hit.sort_year = year);
        }
        let seg_facets = facet_bm.map(|docs| {
            // Goes through what was found once.
            start.ticks.tick_list(seg.meta.doc_count);
            Box::new(FoundIn {
                built_in: built_in.then(|| compute_facets(seg, &docs, filter, start.ticks)),
                docs: matched.then_some(docs),
            })
        });
        (seg_total, seg_facets)
    };

    let group_budget = merged_facets.group_budget;
    let bounded_readers = merged_facets.bounded_readers;
    let parallel = !cfg!(target_family = "wasm")
        && group_budget.is_none()
        && !bounded_readers
        && prefer_parallel
        && has_work_for_threads(segments);
    #[cfg(test)]
    let parallel = if group_budget.is_some() || bounded_readers {
        false
    } else {
        FORCE_THREADS.get().unwrap_or(parallel)
    };
    if let Some(r) = recorder {
        r.segments_start(parallel);
    }
    let segment_recorder = recorder.map(Recorder::segments);
    let run_one = |seg_idx: usize,
                   seg: &MmapSegment,
                   ts: &SegmentTombstones,
                   start: Cutoff<'_>,
                   seg_limit: usize,
                   hits: &mut Vec<InternalHit>| {
        let mut search = || search_one(seg_idx, seg, ts, start, seg_limit, hits);
        match segment_recorder {
            None => search(),
            Some(r) => r.time(seg_idx, seg.meta.doc_count, || {
                let found = search();
                let matched = found.0;
                (found, matched)
            }),
        }
    };

    // Zonemap: the segments to run over. Planning above already counted every segment, so the
    // corpus statistics are the same with or without this skip; only the running is spared, and
    // with it the thread work a skipped segment would still have caused. `None` (the common
    // case, no year filter or none disjoint) keeps every segment without allocating.
    let kept: Option<Vec<usize>> = segments
        .iter()
        .any(|seg| seg.meta.years_disjoint(filter.year_min, filter.year_max))
        .then(|| {
            segments
                .iter()
                .enumerate()
                .filter(|(_, seg)| !seg.meta.years_disjoint(filter.year_min, filter.year_max))
                .map(|(i, _)| i)
                .collect()
        });

    #[cfg(not(target_family = "wasm"))]
    if parallel {
        let best = SharedBest::new(fetch_limit);
        let work = |seg_idx: usize, seg: &MmapSegment, ts: &SegmentTombstones| {
            let live = can_share_threshold.then_some(&best);
            let ticks = Ticks::new(clock);
            let start = Cutoff::new(0.0, live, &ticks);
            let mut seg_hits = Vec::new();
            let (seg_total, seg_facets) =
                clock.thread(|| run_one(seg_idx, seg, ts, start, fetch_limit, &mut seg_hits));
            if can_share_threshold && fetch_limit > 0 && seg_hits.len() >= fetch_limit {
                best.raise(seg_hits[fetch_limit - 1].score);
            }
            (seg_idx, seg_hits, seg_total, seg_facets)
        };
        let per_seg: Vec<SegRun> = match &kept {
            Some(kept) => kept
                .par_iter()
                .map(|&seg_idx| work(seg_idx, &segments[seg_idx], &tombstones[seg_idx]))
                .collect(),
            None => segments
                .par_iter()
                .zip(tombstones.par_iter())
                .enumerate()
                .map(|(seg_idx, (seg, ts))| work(seg_idx, seg, ts))
                .collect(),
        };
        for (seg_idx, mut seg_hits, seg_total, seg_facets) in per_seg {
            *total_hits += seg_total;
            all_hits.append(&mut seg_hits);
            if let Some(found) = seg_facets {
                merged_facets.add_segment(seg_idx, *found, clock);
            }
        }
        if let Some(r) = recorder {
            r.segments_end();
        }
        return;
    }

    if let Some(budget) = merged_facets.group_budget {
        run_segments_budgeted(
            segments,
            tombstones,
            kept.as_deref(),
            clock,
            fetch_limit,
            budget,
            all_hits,
            total_hits,
            merged_facets,
            recorder,
            &run_one,
        );
        return;
    }

    let ticks = Ticks::new(clock);
    let mut running_thr = RunningThreshold::new(if can_share_threshold { fetch_limit } else { 0 });
    let runs = kept.as_ref().map_or(segments.len(), Vec::len);
    let (mut kept_pos, mut pos) = (0usize, 0usize);
    for seg_idx in 0..segments.len() {
        if let Some(k) = &kept {
            if k.get(kept_pos) != Some(&seg_idx) {
                continue;
            }
            kept_pos += 1;
        }
        pos += 1;
        // Just under the last kept score: a doc that equals it can still rank first in its place.
        let at_start = if can_share_threshold { running_thr.lower_bound() } else { 0.0 };
        let before = all_hits.len();
        let (seg_total, seg_facets) = run_one(
            seg_idx,
            &segments[seg_idx],
            &tombstones[seg_idx],
            Cutoff::with_bounded(at_start, bounded_readers, &ticks),
            fetch_limit,
            all_hits,
        );
        *total_hits += seg_total;
        // After the last segment, nobody asks for it.
        if can_share_threshold && pos < runs {
            running_thr.push_hits(&all_hits[before..]);
        }
        if let Some(found) = seg_facets {
            merged_facets.add_segment(seg_idx, *found, clock);
        }
    }
    if let Some(r) = recorder {
        r.segments_end();
    }
}

#[cold]
#[inline(never)]
#[expect(clippy::too_many_arguments, reason = "grouped serial budgeted segment loop")]
fn run_segments_budgeted<'a>(
    segments: &'a [Arc<MmapSegment>],
    tombstones: &'a [SegmentTombstones],
    kept: Option<&'a [usize]>,
    clock: &Clock,
    fetch_limit: usize,
    budget: &GroupBudget,
    all_hits: &mut Vec<InternalHit>,
    total_hits: &mut u64,
    merged_facets: &mut Gathered<'_>,
    recorder: Option<&Recorder>,
    run_one: &impl Fn(
        usize,
        &MmapSegment,
        &SegmentTombstones,
        Cutoff<'_>,
        usize,
        &mut Vec<InternalHit>,
    ) -> (u64, Option<Box<FoundIn>>),
) {
    let ticks = Ticks::new(clock);
    let mut kept_pos = 0usize;
    for seg_idx in 0..segments.len() {
        if let Some(k) = kept {
            if k.get(kept_pos) != Some(&seg_idx) {
                continue;
            }
            kept_pos += 1;
        }
        if budget.exceeded() {
            break;
        }
        let seg_limit = fetch_limit.min(budget.remaining_cap());
        let before = all_hits.len();
        let (seg_total, seg_facets) = run_one(
            seg_idx,
            &segments[seg_idx],
            &tombstones[seg_idx],
            Cutoff::capped(&ticks, budget.remaining()),
            seg_limit,
            all_hits,
        );
        *total_hits += seg_total;
        if budget.add(seg_total) {
            all_hits.truncate(before);
            break;
        }
        if let Some(found) = seg_facets {
            merged_facets.add_segment(seg_idx, *found, clock);
        }
    }
    if let Some(r) = recorder {
        r.segments_end();
    }
}

/// Computes global IDF AND caches per-segment `(tid, TermMeta)` in one pass across all segments
/// so multi-segment queries never run `dict.lookup_term` twice per segment.
#[expect(
    clippy::type_complexity,
    reason = "returns global IDFs, per-segment cached metas, and total df"
)]
fn lookup_terms_across_segments(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    total_corpus_docs: u32,
    stems: &[String],
) -> (Vec<f32>, Vec<Vec<Option<(u32, TermMeta)>>>, u64) {
    let n = total_corpus_docs.max(1);
    let num_segs = segments.len();
    let mut idfs = Vec::with_capacity(stems.len());
    let mut per_seg: Vec<Vec<Option<(u32, TermMeta)>>> =
        (0..num_segs).map(|_| Vec::with_capacity(stems.len())).collect();
    let mut total_df = 0u64;
    for st in stems {
        let mut gdf = l0.term_df(st);
        for (si, seg) in segments.iter().enumerate() {
            let found = seg.dict().lookup_term(st);
            if let Some((_, m)) = found {
                gdf = gdf.saturating_add(m.df);
            }
            per_seg[si].push(found);
        }
        total_df += u64::from(gdf);
        idfs.push(idf(n, gdf.min(n).max(1)));
    }
    (idfs, per_seg, total_df)
}

/// Where the documents of a customer are in a segment. They follow each other.
struct CustomerRange<'a> {
    seg: &'a MmapSegment,
    first: u32,
    end: u32,
}

impl<'a> CustomerRange<'a> {
    /// The range and how many documents the customer has there.
    fn of(seg: &'a MmapSegment, customer: u32) -> Option<(Self, u32)> {
        let docs = seg.roaring().tenants.get(&customer)?;
        Some((Self { seg, first: docs.min()?, end: docs.max()? + 1 }, docs.len() as u32))
    }

    /// How many of the customer's documents have the word.
    fn df(&self, tid: u32, meta: TermMeta) -> u32 {
        if meta.is_pulsed() {
            return u32::from((self.first..self.end).contains(&meta.pulsed_doc()));
        }
        let bp = BitPacker4x::new();
        let sm = ScoredMeta::with_global_idf(tid, meta, 1.0);
        let mut list = PostingCursor::new(&self.seg.postings, sm);
        let before = list.docs_before(bp, self.first, meta.df);
        list.docs_before(bp, self.end, meta.df) - before
    }
}

/// Rarity of each word among the documents of one customer.
fn customer_idfs(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    clock: &Clock,
    customer: u32,
    stems: &[String],
    found: impl Fn(usize, usize) -> Option<(u32, TermMeta)> + Sync,
) -> Vec<f32> {
    customer_idfs_inner(segments, l0, clock, customer, stems, found).0
}

/// Rarity and presence of each word among the documents of one customer.
fn customer_idfs_and_present(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    clock: &Clock,
    customer: u32,
    stems: &[String],
    found: impl Fn(usize, usize) -> Option<(u32, TermMeta)> + Sync,
) -> (Vec<f32>, Vec<bool>) {
    let (idfs, present, _) = customer_idfs_inner(segments, l0, clock, customer, stems, found);
    (idfs, present)
}

/// Rarity of each word for one customer, and how many postings lie outside the busiest segment.
fn customer_idfs_and_matches(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    clock: &Clock,
    customer: u32,
    stems: &[String],
    found: impl Fn(usize, usize) -> Option<(u32, TermMeta)> + Sync,
) -> (Vec<f32>, u64) {
    let (idfs, _, matches) = customer_idfs_inner(segments, l0, clock, customer, stems, found);
    (idfs, matches)
}

fn customer_idfs_inner(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    clock: &Clock,
    customer: u32,
    stems: &[String],
    found: impl Fn(usize, usize) -> Option<(u32, TermMeta)> + Sync,
) -> (Vec<f32>, Vec<bool>, u64) {
    let (mut all, mut dfs) = l0.customer_counts(customer, stems, clock);
    {
        let count = |(si, seg): (usize, &Arc<MmapSegment>)| {
            let (range, docs) = CustomerRange::of(seg, customer)?;
            let ticks = Ticks::new(clock);
            let df = |i| {
                ticks.tick(1);
                found(si, i).map_or(0, |(tid, meta)| range.df(tid, meta))
            };
            Some((docs, (0..stems.len()).map(df).collect::<Vec<_>>()))
        };
        #[cfg(target_family = "wasm")]
        let counts: Vec<_> = segments.iter().enumerate().map(count).collect();
        #[cfg(not(target_family = "wasm"))]
        let counts: Vec<_> = if segments.len() * stems.len() >= 32 {
            segments
                .par_iter()
                .enumerate()
                .with_min_len(4)
                .map(|x| clock.thread(|| count(x)))
                .collect()
        } else {
            segments.iter().enumerate().map(count).collect()
        };
        let mut matches = 0;
        let mut largest = 0;
        for (docs, here) in counts.into_iter().flatten() {
            let n = here.iter().map(|&n| u64::from(n)).sum::<u64>();
            matches += n;
            largest = largest.max(n);
            all += docs;
            dfs.iter_mut().zip(here).for_each(|(df, n)| *df += n);
        }
        let idfs = dfs.iter().map(|&df| idf(all, df.max(1))).collect();
        let present = dfs.iter().map(|&df| df > 0).collect();
        (idfs, present, matches - largest)
    }
}

/// What one index has at one moment.
#[derive(Clone, Copy)]
pub(crate) struct Part<'a> {
    /// Told with each hit when several indexes are searched.
    pub(crate) name: Option<&'a str>,
    pub(crate) segments: &'a [Arc<MmapSegment>],
    pub(crate) tombstones: &'a [SegmentTombstones],
    pub(crate) l0: &'a L0Memtable,
    /// The documents in memory that a search leaves out, in place of those with its excluded words.
    pub(crate) l0_excluded: Option<&'a FxHashSet<u32>>,
    /// The only documents that a search looks at. They have to pass its filter.
    pub(crate) only: Option<&'a Only>,
    /// Key used to hash string IDs in this index (for re-hashing `text_id` filters in `SeveralIndexes`).
    pub(crate) id_key: Option<crate::id_key::IdKey>,
    /// Says when the search has to be done.
    pub(crate) clock: &'a Clock,
    /// The words near those of the search, which it also takes.
    similar: Option<&'a near::Near>,
    /// The same words in full.
    similar_words: &'a [SimilarWords],
    /// Avoid decoding cold `roaring.bin` files during tie-breaking canonical-key lookups.
    avoid_cold_roaring: bool,
    /// Keep wide-list posting readers bounded (`GROUPED_READER_BATCH`, serial segments) without
    /// charging facet-only sibling passes against the grouped candidate allowance.
    bounded_readers: bool,
}

impl<'a> Part<'a> {
    pub(crate) const fn new(
        name: Option<&'a str>,
        segments: &'a [Arc<MmapSegment>],
        tombstones: &'a [SegmentTombstones],
        l0: &'a L0Memtable,
        clock: &'a Clock,
    ) -> Self {
        Self {
            name,
            segments,
            tombstones,
            l0,
            l0_excluded: None,
            only: None,
            id_key: None,
            clock,
            similar: None,
            similar_words: &[],
            avoid_cold_roaring: false,
            bounded_readers: false,
        }
    }

    pub(crate) const fn for_grouped(self) -> Self {
        Self { avoid_cold_roaring: true, bounded_readers: true, ..self }
    }

    pub(crate) const fn with_id_key(self, id_key: Option<crate::id_key::IdKey>) -> Self {
        Self { id_key, ..self }
    }

    pub(crate) fn filter_for<'f>(&self, filter: &'f FilterSpec) -> Cow<'f, FilterSpec> {
        match self.id_key {
            Some(key) => filter.with_id_key(key),
            None => Cow::Borrowed(filter),
        }
    }

    pub(crate) fn request_for<'r>(&self, req: &'r SearchRequest) -> Cow<'r, SearchRequest> {
        let Some(key) = self.id_key.filter(|_| req.filter.has_id_keys()) else {
            return Cow::Borrowed(req);
        };
        let filter = req.filter.with_id_key(key).into_owned();
        Cow::Owned(SearchRequest { filter, ..req.clone() })
    }

    fn with_near(self, found: &'a near::Found) -> Self {
        let similar = (!found.near.is_empty()).then_some(&found.near);
        Self { similar, similar_words: &found.similar, ..self }
    }

    fn live_docs(&self) -> u32 {
        let live = |(s, ts): (&Arc<MmapSegment>, &SegmentTombstones)| {
            s.meta.doc_count.saturating_sub(ts.len() as u32)
        };
        let saved = self.segments.iter().zip(self.tombstones).map(live).sum::<u32>();
        saved.saturating_add(self.l0.len() as u32)
    }

    /// An error when the search needs the bitmaps or own fields of a segment and they cannot be read, or
    /// when `after` is from a hit of another kind of search.
    fn check_filter(&self, req: &SearchRequest) -> io::Result<()> {
        let by_year = matches!(req.sort_by, SortBy::YearDesc | SortBy::YearAsc);
        if req.filter.is_empty() && !req.need_facets && !by_year && req.after.is_empty() {
            return Ok(());
        }
        let has_index = matches!(req.after.last(), Some(After::Index(_)));
        if !req.after.is_empty() && has_index != self.name.is_some() {
            return Err(invalid_input(if has_index {
                "`after` ends with the number of an index, which only a search of several indexes takes"
            } else {
                "`after` has no number of an index at its end, which a search of several indexes needs, as two can have the same ID; send the whole `next` of the page before"
            }));
        }
        self.segments.iter().try_for_each(|s| {
            if req.need_facets || by_year {
                s.check_roaring()?;
            }
            s.check_filter(&req.filter)
        })
    }

    /// Where each of the hits in memory goes among those with equal scores.
    fn keys_in_memory(&self, hits: &[InternalHit]) -> Vec<CanonicalKey> {
        let l0 = self.l0.read();
        let key = |h: &InternalHit| {
            l0.canonical_key(h.internal_doc).unwrap_or((u32::MAX, [u64::MAX; 2], h.ext_id))
        };
        hits.iter().map(key).collect()
    }

    /// Where a hit goes among those with equal scores. The documents of its segment from there up to the
    /// number that comes with it differ only in their ID.
    fn canonical_key(&self, h: &InternalHit, ticks: &Ticks<'_>) -> (CanonicalKey, u32) {
        if h.seg_idx == usize::MAX {
            (self.keys_in_memory(std::slice::from_ref(h))[0], 0)
        } else {
            self.segments[h.seg_idx].canonical_key_with(
                h.internal_doc,
                !self.avoid_cold_roaring,
                self.avoid_cold_roaring.then_some(ticks),
            )
        }
    }
}

/// Searches one index, or several as if they were one.
fn search_parts(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    req: &SearchRequest,
    keys: bool,
    unclamped: bool,
) -> io::Result<SearchResponse> {
    #[cfg(target_family = "wasm")]
    {
        execute_search_multi_inner(parts[0], schema, req, keys, unclamped)
    }
    #[cfg(not(target_family = "wasm"))]
    match parts {
        [part] => execute_search_multi_inner(*part, schema, req, keys, unclamped),
        _ => many::search(parts, schema, req, keys, unclamped),
    }
}

pub fn execute_search_multi(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    schema: &IndexSchema,
    req: &SearchRequest,
    keys: bool,
) -> io::Result<SearchResponse> {
    execute_in_time(segments, tombstones, l0, schema, req, keys, false, &req.clock())
}

/// As [`execute_search_multi`] or [`execute_search_multi_unclamped`], in the time of `clock` and not in one of
/// its own.
#[expect(clippy::too_many_arguments, reason = "those of the two searches, and two more")]
pub(crate) fn execute_in_time(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    schema: &IndexSchema,
    req: &SearchRequest,
    keys: bool,
    unclamped: bool,
    clock: &Clock,
) -> io::Result<SearchResponse> {
    let part = [Part::new(None, segments, tombstones, l0, clock)];
    whole(|| execute_spelled(&part, schema, req, keys, unclamped))
}

/// Rewrites any positive `QueryKind::Prefix { prefer_exact: true }` whose prefix matches zero
/// exact/synonym stems or dictionary words in `parts` back into a plain `QueryKind::Terms` node so
/// `allow_typos` and `suggest_spelling` can correct trailing typos while valid live prefixes stay
/// untouched.
pub(super) fn demote_dead_prefer_exact_prefixes(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    req: &SearchRequest,
) -> Option<SearchRequest> {
    fn has_prefer_exact(query: &QueryKind) -> bool {
        match query {
            QueryKind::Prefix { prefix, prefer_exact: true, .. } => !is_cjk_compound(prefix),
            QueryKind::Combined { all, any, prefer, .. } => {
                all.iter().chain(any).chain(prefer).any(has_prefer_exact)
            }
            _ => false,
        }
    }
    fn collapse_pair(list: &mut Vec<QueryKind>, expect_all: bool) {
        let fits = |terms: &[String], req_all: bool| {
            req_all == expect_all || (terms.len() == 1 && !is_cjk_compound(&terms[0]))
        };
        if list.len() == 2 {
            let can_merge = matches!(
                (&list[0], &list[1]),
                (
                    QueryKind::Terms { terms: t0, require_all: r0, field_mask: f0, .. },
                    QueryKind::Terms { terms: t1, require_all: r1, field_mask: f1, .. }
                ) if f0 == f1 && t1.len() == 1 && fits(t0, *r0) && fits(t1, *r1)
            );
            if can_merge {
                if let Some(QueryKind::Terms { mut terms, .. }) = list.pop() {
                    if let Some(QueryKind::Terms { terms: dst, require_all, .. }) = list.first_mut()
                    {
                        dst.append(&mut terms);
                        *require_all = expect_all;
                    }
                }
            }
        }
    }
    fn rewrite(
        query: &mut QueryKind,
        parts: &[Part<'_>],
        schema: &IndexSchema,
        filter: &FilterSpec,
    ) -> bool {
        match query {
            QueryKind::Prefix { prefix, field_mask, highlight, prefer_exact: true } => {
                // Keep CJK/mixed-script compound prefixes intact so spelling alternatives apply
                // inside the positional compound plan without losing order, adjacency, or field
                // co-location.
                if is_cjk_compound(prefix) {
                    return false;
                }
                if expand::has_prefix_match(parts, schema, prefix, *field_mask, filter) {
                    false
                } else {
                    *query = QueryKind::Terms {
                        terms: vec![std::mem::take(prefix)],
                        require_all: false,
                        field_mask: *field_mask,
                        highlight: *highlight,
                    };
                    true
                }
            }
            QueryKind::Combined { all, any, none, prefer, highlight } => {
                let mut changed = false;
                for child in all.iter_mut().chain(any.iter_mut()).chain(prefer.iter_mut()) {
                    changed |= rewrite(child, parts, schema, filter);
                }
                if changed && none.is_empty() && prefer.is_empty() {
                    if any.is_empty() {
                        collapse_pair(all, true);
                        if all.len() == 1 {
                            let mut only = all.remove(0);
                            only.set_highlight(*highlight);
                            *query = only;
                        }
                    } else if all.is_empty() {
                        collapse_pair(any, false);
                        if any.len() == 1 {
                            let mut only = any.remove(0);
                            only.set_highlight(*highlight);
                            *query = only;
                        }
                    }
                }
                changed
            }
            _ => false,
        }
    }
    if !has_prefer_exact(&req.query) {
        return None;
    }
    let mut cloned = req.clone();
    rewrite(&mut cloned.query, parts, schema, &req.filter).then_some(cloned)
}

/// Runs a search, which also finds near words or suggests a better spelling when it asks for that.
pub(crate) fn execute_spelled(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    req: &SearchRequest,
    keys: bool,
    unclamped: bool,
) -> io::Result<SearchResponse> {
    schema.check_customer_filter(&req.filter)?;
    typed::check(schema, req)?;
    if let Some(group_by) = req.group_by.as_deref() {
        group::check_schema(schema, group_by, !req.after.is_empty())?;
    }
    // No text says what a combined search in JSON does.
    let has_text = req.typed.is_some() || !matches!(req.query, QueryKind::Combined { .. });
    let demoted = (req.allow_typos || req.suggest_spelling)
        .then(|| demote_dead_prefer_exact_prefixes(parts, schema, req))
        .flatten();
    let req_ref = demoted.as_ref().unwrap_or(req);
    let prepared = prepare_request(req_ref, schema, typed::is_on(schema, req_ref))?;
    let (req, exec_schema) = match prepared.as_deref() {
        Some(p) => (&p.req, p.schema_without_synonyms.as_ref().unwrap_or(schema)),
        None => (req_ref, schema),
    };
    let search = |req: &SearchRequest| search_parts(parts, exec_schema, req, keys, unclamped);
    let explained = |req: &SearchRequest, found: SearchResponse| {
        if let Some(part) = parts.first() {
            part.clock.takes_strict(|| found.built_in_facet_bytes());
        }
        let nothing = req.explain && found.total_hits == 0;
        // Without the text IDs, which are in the stored documents.
        let count = |r| Ok(search_parts(parts, exec_schema, &r, false, false)?.total_hits);
        let why = nothing.then(|| no_hits::explain(exec_schema, req, count)).transpose()?;
        Ok(SearchResponse { no_hits: why.map(Box::new), ..found })
    };
    if !req.allow_typos && !req.suggest_spelling {
        return explained(req, search(req)?);
    }
    let started = Instant::now();
    let suggests = req.suggest_spelling && has_text;
    let did_you_mean = if suggests { suggest::did_you_mean(parts, schema, req)? } else { None };
    let near =
        if req.allow_typos { near::find(parts, schema, req)? } else { near::Found::default() };
    let spelling = started.elapsed().as_secs_f64() * 1e3;
    let also = near.apart.as_ref().unwrap_or(req);
    let found = if near.near.is_empty() {
        search(also)?
    } else {
        let parts: Vec<_> = parts.iter().map(|part| part.with_near(&near)).collect();
        search_parts(&parts, exec_schema, also, keys, unclamped)?
    };
    let mut found = explained(req, found)?;
    if let Some(profile) = &mut found.profile {
        profile.prepare_ms += spelling;
        profile.total_ms += spelling;
    }
    Ok(SearchResponse { similar_words: near.similar, did_you_mean, ..found })
}

/// Like `execute_search_multi`, without clamping `limit`/`offset` to `MAX_SEARCH_LIMIT`/
/// `MAX_SEARCH_OFFSET`.
pub fn execute_search_multi_unclamped(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    schema: &IndexSchema,
    req: &SearchRequest,
    keys: bool,
) -> io::Result<SearchResponse> {
    execute_in_time(segments, tombstones, l0, schema, req, keys, true, &req.clock())
}

/// Ranks matching documents for scored `search_ids` without allocating `SearchHit`s or running
/// snippet/document hydration. Returns compact `(hits, total_hits, similar_words)`.
fn rank_scored_ids(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    schema: &IndexSchema,
    req: &SearchRequest,
    limit: Option<usize>,
    clock: &Clock,
) -> io::Result<(Vec<InternalHit>, u64, Vec<SimilarWords>)> {
    let part = Part::new(None, segments, tombstones, l0, clock);
    whole(|| {
        schema.check_customer_filter(&req.filter)?;
        typed::check(schema, req)?;
        part.check_filter(req)?;
        let parts = [part];
        let demoted = req
            .allow_typos
            .then(|| demote_dead_prefer_exact_prefixes(&parts, schema, req))
            .flatten();
        let req_ref = demoted.as_ref().unwrap_or(req);
        let prepared = prepare_request(req_ref, schema, typed::is_on(schema, req_ref))?;
        let (req, exec_schema) = match prepared.as_deref() {
            Some(p) => (&p.req, p.schema_without_synonyms.as_ref().unwrap_or(schema)),
            None => (req_ref, schema),
        };
        let near =
            if req.allow_typos { near::find(&parts, schema, req)? } else { near::Found::default() };
        let also = near.apart.as_ref().unwrap_or(req);
        let part = if near.near.is_empty() { part } else { part.with_near(&near) };
        if segments.is_empty() && l0.is_empty() {
            return Ok((Vec::new(), 0, near.similar));
        }
        let search =
            |req: &SearchRequest, most| rank(part, exec_schema, req, None, (0, most), None, None);
        // Counts first, as ranking keeps the documents of each segment until the end. Those that get a
        // bonus for words that are near each other are kept also when none is asked for.
        let too_many = || {
            let count = SearchRequest { enable_proximity_boost: false, ..also.clone() };
            search(&count, 0).total_hits > MOST_SCORES as u64
        };
        if limit.is_none() && documents(segments, l0) > MOST_SCORES && too_many() {
            return Err(Stopped::Scores(MOST_SCORES).into());
        }
        let ranked = search(also, limit.unwrap_or(MOST_SCORES));
        Ok((ranked.hits, ranked.total_hits, near.similar))
    })
}

fn execute_search_multi_inner(
    part: Part<'_>,
    schema: &IndexSchema,
    req: &SearchRequest,
    keys: bool,
    unclamped: bool,
) -> io::Result<SearchResponse> {
    part.check_filter(req)?;
    let Part { segments, tombstones, l0, .. } = part;
    let recorder = req.profile.then(Recorder::new);
    if segments.is_empty() && l0.is_empty() {
        let profile = recorder.map(|r| Box::new(r.finish(l0.len())));
        return Ok(SearchResponse { profile, ..SearchResponse::default() });
    }
    let limit = if unclamped { req.limit.max(1) } else { req.effective_limit() };
    let offset = if unclamped { req.offset } else { req.effective_offset() };
    let single_clean = segments.len() == 1 && l0.is_empty();
    let custom_sort = req.sort_by != SortBy::Relevance;
    let wants_own = !(req.facets.is_empty() && req.sort.is_empty());

    // Zero-allocation fast path for the hottest query shape: 1 segment, empty L0, 1 term, no
    // synonyms/highlights/docs/string IDs/offset/exclusions/field_weights/custom-sort/explain/profile (Q1/Q2/Q6/Q7).
    if single_clean
        && part.name.is_none()
        && !req.include_docs
        && !wants_own
        && req.group_by.is_none()
        && !keys
        && offset == 0
        && schema.synonyms.is_empty()
        && req.exclude_terms.is_empty()
        && req.field_weights.is_none()
        && !custom_sort
        && !req.explain
        && recorder.is_none()
        && part.similar.is_none()
    {
        if let QueryKind::Terms { terms, require_all, field_mask, highlight: false } = &req.query {
            if terms.len() == 1 && matches!(field_mask, FieldMask::All | FieldMask::TitleAndCode) {
                return Ok(execute_single_term_fast(
                    &segments[0],
                    &tombstones[0],
                    schema,
                    req,
                    terms[0].as_str(),
                    *require_all,
                    *field_mask,
                    limit.min(documents(segments, l0)),
                    part.clock,
                ));
            }
        }
    }

    if let Some(group_by) = req.group_by.as_deref() {
        return execute_grouped_single(
            part, schema, req, group_by, keys, offset, limit, wants_own, recorder,
        );
    }

    let (ranked, own) = if wants_own {
        let (ranked, own) = rank_with_own(part, schema, req, offset, limit, recorder.as_ref())?;
        (ranked, Some(own))
    } else {
        (rank(part, schema, req, None, (offset, limit), None, recorder.as_ref()), None)
    };
    let hits = read_hits(part, schema, req, keys, &ranked.hits, &ranked.words)?;
    let profile = recorder.map(|r| Box::new(r.finish(l0.len())));
    let Ranked { total_hits, facets, .. } = ranked;
    let mut response =
        SearchResponse { hits, total_hits, facets, profile, ..SearchResponse::default() };
    if let Some(own) = own {
        (response.counts, response.next) = own;
    }
    Ok(response)
}

#[expect(clippy::too_many_arguments, reason = "grouped search path for a single index")]
#[cold]
#[inline(never)]
fn execute_grouped_single(
    part: Part<'_>,
    schema: &IndexSchema,
    req: &SearchRequest,
    group_by: &GroupBy,
    keys: bool,
    offset: usize,
    limit: usize,
    wants_own: bool,
    recorder: Option<Recorder>,
) -> io::Result<SearchResponse> {
    let part = part.for_grouped();
    let budget = GroupBudget::new(MOST_GROUP_CANDIDATES);
    let grouped_cap = MOST_GROUP_CANDIDATES + 1;
    let (ranked, counts, mut collapsed) = if wants_own {
        let (mut ranked, to_count) = rank_and_match(
            req,
            |req| {
                let page = if req.sort.is_empty() { (0, grouped_cap) } else { (0, 0) };
                rank_budgeted(part, schema, req, None, page, None, recorder.as_ref(), Some(&budget))
            },
            |req| rank(part, schema, req, None, (0, 0), None, None),
            part.clock,
        );
        if ranked.group_overflow || budget.exceeded() {
            return Err(group_cap_error(MOST_GROUP_CANDIDATES));
        }
        let matched = [*ranked.matched.take().unwrap_or_default()];
        let counts = count(&[part], to_count.as_ref().map_or(&matched, std::slice::from_ref), req);
        let collapsed = if req.sort.is_empty() {
            if ranked.total_hits > MOST_GROUP_CANDIDATES as u64 {
                return Err(group_cap_error(MOST_GROUP_CANDIDATES));
            }
            let ordered = std::mem::take(&mut ranked.hits).into_iter().map(|hit| (0, hit));
            group::collapse(&[part], ordered, group_by, offset, limit)?
        } else {
            let scored = sorted::scored(req);
            let by_relevance = |only: &[Only], count: usize| {
                rank_only_budgeted(part, schema, &scored, only, count)
            };
            let mut collapsed = sorted::collapse_in_order(
                &[part],
                &matched,
                req,
                group_by,
                offset,
                limit,
                &by_relevance,
            )?;
            if req.explain && plan::has_score(&req.query) {
                let mut refs: Vec<(usize, &mut InternalHit)> = Vec::new();
                for g in &mut collapsed.hits {
                    refs.push((g.index, &mut g.lead));
                    for (ei, ehit) in &mut g.extras {
                        refs.push((*ei, ehit));
                    }
                }
                sorted::read_scores(&[part], &mut refs, &by_relevance);
            }
            collapsed
        };
        (ranked, counts, collapsed)
    } else {
        let mut ranked = rank_budgeted(
            part,
            schema,
            req,
            None,
            (0, grouped_cap),
            None,
            recorder.as_ref(),
            Some(&budget),
        );
        if ranked.group_overflow
            || budget.exceeded()
            || ranked.total_hits > MOST_GROUP_CANDIDATES as u64
        {
            return Err(group_cap_error(MOST_GROUP_CANDIDATES));
        }
        let ordered = std::mem::take(&mut ranked.hits).into_iter().map(|hit| (0, hit));
        let collapsed = group::collapse(&[part], ordered, group_by, offset, limit)?;
        (ranked, None, collapsed)
    };
    let (hits, groups) =
        group::hydrate_grouped(1, std::mem::take(&mut collapsed.hits), |_, here| {
            read_hits(part, schema, req, keys, here, &ranked.words)
        })?;
    let profile = recorder.map(|r| Box::new(r.finish(part.l0.len())));
    Ok(SearchResponse {
        hits,
        total_hits: collapsed.total_groups,
        facets: ranked.facets,
        counts,
        next: None,
        profile,
        groups: Some(Box::new(groups)),
        ..SearchResponse::default()
    })
}

/// What a search says of own fields: the counts, and how the next page begins.
type OwnAnswer = (Option<BTreeMap<String, FieldCounts>>, Option<Vec<Value>>);

/// `rank` for a search that counts own fields or orders by them. Apart from it, so that others carry
/// nothing of this.
#[inline(never)]
fn rank_with_own(
    part: Part<'_>,
    schema: &IndexSchema,
    req: &SearchRequest,
    offset: usize,
    limit: usize,
    recorder: Option<&Recorder>,
) -> io::Result<(Ranked, OwnAnswer)> {
    // A profile says what each segment had, so that search looks at each.
    let all = if recorder.is_none() { pages::all_by_id(part, req, limit) } else { None };
    if let Some(hits) = all {
        let mut sorted: Vec<_> = hits.iter().copied().map(SortedHit::by_id).collect();
        let next = next_page(&[part], schema, &mut sorted, req, limit)?;
        let live = part.live_docs();
        let words = SearchedWords { total_corpus_docs: live.max(1), ..SearchedWords::none() };
        let ranked = Ranked {
            hits,
            total_hits: live.into(),
            facets: None,
            matched: None,
            words,
            group_overflow: false,
        };
        return Ok((ranked, (None, next)));
    }
    let (mut ranked, to_count) = rank_and_match(
        req,
        |req| {
            // To be sorted, documents are only found: to pick one by its ID can take a look at all of them.
            let page = if req.sort.is_empty() { (offset, limit) } else { (0, 0) };
            rank(part, schema, req, None, page, offset.checked_add(limit), recorder)
        },
        |req| rank(part, schema, req, None, (0, 0), None, None),
        part.clock,
    );
    let matched = [*ranked.matched.take().unwrap_or_default()];
    let counts = count(&[part], to_count.as_ref().map_or(&matched, std::slice::from_ref), req);
    let mut sorted = Vec::new();
    if !req.sort.is_empty() {
        sorted = sort_one(part, schema, req, &matched, offset, limit);
        ranked.hits = sorted.iter().map(|sorted| sorted.hit).collect();
    }
    let next = next_page(&[part], schema, &mut sorted, req, limit)?;
    Ok((ranked, (counts, next)))
}

/// The hits of one index in the order of own fields, of the documents that a search found.
fn sort_one(
    part: Part<'_>,
    schema: &IndexSchema,
    req: &SearchRequest,
    matched: &[Matched],
    offset: usize,
    limit: usize,
) -> Vec<SortedHit> {
    let scored = sorted::scored(req);
    let by_relevance = |only: &[Only], count: usize| rank_only(part, schema, &scored, only, count);
    sorted::page(&[part], matched, req, offset, limit, &by_relevance)
}

/// The search by relevance `scored` in a few documents of one index.
fn rank_only(
    part: Part<'_>,
    schema: &IndexSchema,
    scored: &SearchRequest,
    only: &[Only],
    count: usize,
) -> Vec<(usize, InternalHit)> {
    let part = Part { only: Some(&only[0]), ..part };
    let ranked = rank(part, schema, scored, None, (0, count), None, None);
    ranked.hits.into_iter().map(|hit| (0, hit)).collect()
}

/// Like [`rank_only`], carrying a fresh `GroupBudget` sized to the known `only` subset so grouped
/// tie-breaking and explanation rescoring keep bounded wide-list readers and never allocate
/// whole-segment score arrays.
fn rank_only_budgeted(
    part: Part<'_>,
    schema: &IndexSchema,
    scored: &SearchRequest,
    only: &[Only],
    count: usize,
) -> Vec<(usize, InternalHit)> {
    let tie_budget = GroupBudget::new(only[0].len());
    let part = Part { only: Some(&only[0]), ..part };
    let ranked =
        rank_budgeted(part, schema, scored, None, (0, count), None, None, Some(&tie_budget));
    ranked.hits.into_iter().map(|hit| (0, hit)).collect()
}

/// What `after` takes for the page after `sorted`. A document in memory whose text ID is gone cannot say it.
fn next_page(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    sorted: &mut [SortedHit],
    req: &SearchRequest,
    limit: usize,
) -> io::Result<Option<Vec<Value>>> {
    let ends_with_id = req.sort.last().is_some_and(|sort| sort.by == crate::own::SortBy::Id);
    if !ends_with_id || sorted.len() < limit {
        return Ok(None);
    }
    for last in sorted.iter_mut().rev() {
        let part = &parts[last.index];
        let InternalHit { ext_id, seg_idx, internal_doc, .. } = last.hit;
        let id = if !schema.fields.has_text_ids() {
            Value::from(ext_id)
        } else if let Some(seg) = part.segments.get(seg_idx) {
            seg.key_by_internal_id(internal_doc)?.into()
        } else if let Some(key) = part.l0.key_at(internal_doc) {
            key.into()
        } else {
            continue;
        };
        sorted::read_values(last, part, req);
        return Ok(Some(last.answer(&req.sort, &id, part.name.is_some())));
    }
    Ok(None)
}

/// What a search found in one segment, as far as it was wanted.
struct FoundIn {
    built_in: Option<FacetCounts>,
    docs: Option<RoaringBitmap>,
}

/// What a search gathers of all documents that it finds, as far as it is `Some`.
struct Gathered<'a> {
    /// See [`Part::only`].
    only: Option<&'a Only>,
    built_in: Option<FacetCounts>,
    matched: Option<Box<Matched>>,
    /// Shared candidate budget for `group_by` searches (`None` on non-grouped searches).
    group_budget: Option<&'a GroupBudget>,
    /// Keep wide-list readers bounded (`GROUPED_READER_BATCH`, serial segments) independent of
    /// candidate-cap accounting (e.g. grouped disjunctive facet sibling passes).
    bounded_readers: bool,
}

impl Gathered<'_> {
    #[inline(never)]
    fn add_segment(&mut self, at: usize, found: FoundIn, clock: &Clock) {
        if let (Some(sum), Some(counts)) = (&mut self.built_in, found.built_in) {
            merge_facets(sum, counts, &Ticks::new(clock));
        }
        if let (Some(matched), Some(docs)) = (&mut self.matched, found.docs) {
            matched.segments.push((at, docs));
        }
    }

    /// The same, to be filled by a search in memory.
    fn for_memory(&self) -> Option<L0Counts> {
        self.is_wanted().then(|| L0Counts {
            built_in: self.built_in.is_some().then(FacetCounts::default),
            slots: self.matched.is_some().then(Vec::new),
        })
    }

    fn add_memory(&mut self, found: L0Counts, clock: &Clock) {
        if let (Some(sum), Some(counts)) = (&mut self.built_in, found.built_in) {
            merge_facets(sum, counts, &Ticks::new(clock));
        }
        if let (Some(matched), Some(slots)) = (&mut self.matched, found.slots) {
            matched.slots = slots;
        }
    }
}

/// What a search found, before anything is read from the documents.
struct Ranked {
    /// The hits asked for, in order.
    hits: Vec<InternalHit>,
    total_hits: u64,
    facets: Option<FacetCounts>,
    /// The documents, for a search that counts own fields or orders by them.
    matched: Option<Box<Matched>>,
    words: SearchedWords,
    /// Set when a `group_by` search exceeded its candidate budget without unwinding.
    group_overflow: bool,
}

impl Ranked {
    #[cold]
    #[inline(never)]
    fn overflow() -> Self {
        Self {
            hits: Vec::new(),
            total_hits: 0,
            facets: None,
            matched: None,
            words: SearchedWords::none(),
            group_overflow: true,
        }
    }
}

/// What `read_hits` needs to know about the words of a search.
struct SearchedWords {
    highlight_stems: Vec<String>,
    highlight_mode: HighlightMode,
    want_highlight: bool,
    /// The words that a prefix, a part or a typo stands for.
    pattern_stems: Vec<Searched>,
    /// See `many::parts_of_stems`.
    parts_of_stems: Vec<usize>,
    /// The weights of `highlight_stems`, when they do not follow from this index alone.
    idfs: Option<Vec<f32>>,
    combined: Option<Box<parts::Combined>>,
    total_corpus_docs: u32,
}

impl SearchedWords {
    const fn none() -> Self {
        Self {
            highlight_stems: Vec::new(),
            highlight_mode: HighlightMode::Terms,
            want_highlight: false,
            pattern_stems: Vec::new(),
            parts_of_stems: Vec::new(),
            idfs: None,
            combined: None,
            total_corpus_docs: 0,
        }
    }
}

/// How many documents there are, deleted ones in segments included.
fn documents(segments: &[Arc<MmapSegment>], l0: &L0Memtable) -> usize {
    segments.iter().map(|s| s.meta.doc_count as usize).sum::<usize>() + l0.len()
}

/// Finds the hits of `req` from `offset` on, `limit` at most. It weighs the words by `weights`, or
/// else by how many documents of this index have them. For a separate sort, only
/// the caller knows how many matches it needs. Without a bound, collect them all.
fn rank(
    part: Part<'_>,
    schema: &IndexSchema,
    req: &SearchRequest,
    weights: Option<&Weights>,
    page: (usize, usize),
    sorted_end: Option<usize>,
    recorder: Option<&Recorder>,
) -> Ranked {
    rank_budgeted(part, schema, req, weights, page, sorted_end, recorder, None)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal search ranking entry with optional group budget"
)]
fn rank_budgeted(
    part: Part<'_>,
    schema: &IndexSchema,
    req: &SearchRequest,
    weights: Option<&Weights>,
    (offset, limit): (usize, usize),
    sorted_end: Option<usize>,
    recorder: Option<&Recorder>,
    group_budget: Option<&GroupBudget>,
) -> Ranked {
    let Part { segments, tombstones, l0, l0_excluded, clock, .. } = part;
    if group_budget.is_some_and(GroupBudget::exceeded) {
        return Ranked::overflow();
    }
    // Scorers make room for this many hits, and a caller can ask for any number. More than all documents,
    // because writes go on: a batch can come in, and a replaced document is in two places for a moment.
    let most = documents(segments, l0) + 2 * HUGE_BATCH_DOCS;
    let fetch_limit = limit.saturating_add(offset).min(most);
    let fetch_limit = group_budget.map_or(fetch_limit, |b| fetch_limit.min(b.remaining_cap()));
    let l0_empty = l0.is_empty();
    let single_clean = segments.len() == 1 && l0_empty && weights.is_none();
    let need_sort_year = matches!(req.sort_by, SortBy::YearDesc | SortBy::YearAsc);
    let custom_sort = req.sort_by != SortBy::Relevance;
    let need_exact = req.need_exact_total || req.group_by.is_some() || group_budget.is_some();

    let total_corpus_docs = part.live_docs().max(1);

    let bp = BitPacker4x::new();
    let analyzer = Analyzer::new(schema.language);
    let exclude_stems: Vec<String> = if req.exclude_terms.is_empty() {
        Vec::new()
    } else {
        req.exclude_terms.iter().map(|t| analyzer.stem_owned(t)).collect()
    };
    let l0_exclude = match part.only {
        None => l0_excluded.map_or(L0Exclude::Stems(&exclude_stems), L0Exclude::Slots),
        Some(only) => only.in_memory(),
    };
    let room = fetch_limit.min(MAX_SEARCH_LIMIT) * segments.len().min(4);
    let mut all_hits: Vec<InternalHit> = Vec::with_capacity(room);
    let mut total_hits = 0u64;
    let mut l0_had_hits = false;
    let mut merged_facets =
        Gathered::new(req, part.only, group_budget, part.bounded_readers || group_budget.is_some());
    let need_facets = merged_facets.is_wanted();

    let mut pattern_stems: Vec<Searched> = Vec::new();
    let mut combined_parts = None;
    let mut term_idfs: Option<Vec<f32>> = None;
    let (highlight_stems, highlight_mode, want_highlight) = match &req.query {
        QueryKind::Terms { terms, require_all, field_mask, highlight } => {
            let mut groups = Vec::new();
            let mut has_syn = false;
            let mut flat_stems = if schema.synonyms.is_empty() && part.similar.is_none() {
                let mut flat = Vec::with_capacity(terms.len());
                // Without alternatives there is only the list of distinct stems.
                for term in terms {
                    crate::analyzer::with_lower(term, |word| {
                        analyzer.with_stem_lower(word, |stem| {
                            if !flat.iter().any(|known| known == stem) {
                                flat.push(stem.to_owned());
                            }
                        });
                    });
                }
                flat
            } else {
                groups.reserve(terms.len());
                for term in terms {
                    let lower = lowercase(term);
                    has_syn |= schema.synonyms.has(&lower);
                    groups.push(schema.synonyms.stems(&lower, analyzer));
                }
                each_once(groups.iter().flatten().cloned())
            };
            let typed_words = TypedWords::new(schema, req, part.similar_words);
            // Each near stem with that of the typed word, of the first near one, and its factor.
            let mut nears: Vec<(usize, usize, usize, f32)> = Vec::new();
            if let Some(near) = part.similar {
                let place = |stems: &[String], stem: &String| stems.iter().position(|s| s == stem);
                for (group, term) in groups.iter_mut().zip(terms) {
                    let Some(list) = near.get(&lowercase(term)) else { continue };
                    let typed = place(&flat_stems, &group[0]).unwrap_or(0);
                    let mut first = None;
                    for (stem, factor) in list {
                        has_syn = true;
                        if !group.contains(stem) {
                            group.push(stem.clone());
                        }
                        if place(&flat_stems, stem).is_none() {
                            let at = flat_stems.len();
                            flat_stems.push(stem.clone());
                            nears.push((at, typed, *first.get_or_insert(at), *factor));
                        }
                    }
                }
            }
            // Where the words of each group are in `flat_stems`, when one of each group is needed.
            let groups: Option<Vec<Vec<usize>>> = (*require_all && has_syn && groups.len() >= 2)
                .then(|| {
                    let places = Places::of(&flat_stems);
                    let of = |g: &Vec<String>| g.iter().filter_map(|st| places.find(st)).collect();
                    groups.iter().map(of).collect()
                });
            let single_clean =
                single_clean && req.filter.one_customer().is_none() && nears.is_empty();
            let (mut global_idfs, cached_seg_metas, total_df) = if single_clean {
                (Vec::new(), Vec::new(), 0u64)
            } else {
                lookup_terms_across_segments(segments, l0, total_corpus_docs, &flat_stems)
            };
            let mut customer_matches = None;
            if let Some(weights) = weights {
                global_idfs = weights.of(&flat_stems);
            } else if let Some(customer) = req.filter.one_customer() {
                let (idfs, matches) = customer_idfs_and_matches(
                    segments,
                    l0,
                    clock,
                    customer,
                    &flat_stems,
                    |s, i| cached_seg_metas[s][i],
                );
                global_idfs = idfs;
                customer_matches = Some(matches);
            }

            // A near word counts no more than the typed one, or than the nearest.
            let own = if nears.is_empty() { Vec::new() } else { global_idfs.clone() };
            for &(at, typed, first, factor) in &nears {
                global_idfs[at] = own[at].min(own[first]).min(own[typed]) * factor;
            }

            let use_general = req.field_weights.is_some()
                || custom_sort
                || matches!(
                    field_mask,
                    FieldMask::Title | FieldMask::Heading | FieldMask::Code | FieldMask::Body
                );
            // A few negative words can follow the candidates of the positive word in order.
            let check_word = matches!(exclude_stems.len(), 1..=8)
                && !has_syn
                && flat_stems.len() == 1
                && *field_mask == FieldMask::All
                && req.filter.is_empty()
                && !need_facets
                && !use_general
                && !need_exact
                && part.only.is_none();
            let single_unfiltered_all = flat_stems.len() == 1
                && *field_mask == FieldMask::All
                && req.filter.is_empty()
                && exclude_stems.is_empty()
                && !need_facets
                && !custom_sort
                && !use_general;
            let can_share_thr = (!need_exact || single_unfiltered_all)
                && req.group_by.is_none()
                && !need_facets
                && !custom_sort;
            {
                let has_many_matches = || {
                    if let Some(matches) = customer_matches.filter(|_| need_exact) {
                        return matches >= SPARE_MATCHES;
                    }
                    // At most this many documents of each segment can be found.
                    let matches = segments.iter().zip(&cached_seg_metas).map(|(seg, metas)| {
                        let df: u64 =
                            metas.iter().flatten().map(|(_, meta)| u64::from(meta.df)).sum();
                        let Some(customer) = req.filter.one_customer() else { return df };
                        df.min(seg.roaring().tenants.get(&customer).map_or(0, RoaringBitmap::len))
                    });
                    beside_largest(matches) >= SPARE_MATCHES
                };
                // For unfiltered single-term queries (`Q1`/`Q2`), segment 0 saturates `seed_kth_score`
                // on the first pass so remaining segments skip in O(1) (~10 ns each) serially without
                // paying Rayon wakeup latency.
                // Not when most matches must be read to leave out deleted or excluded documents.
                let left_out: u64 = tombstones.iter().map(SegmentTombstones::len).sum();
                let must_read = need_exact && left_out * 8 >= total_df && left_out > 0;
                let prefer_parallel =
                    (!single_unfiltered_all || must_read || req.group_by.is_some())
                        && (segments.len() >= 8
                            || need_facets
                            || must_read
                            || (need_exact && flat_stems.len() >= 2)
                            || (*require_all && flat_stems.len() >= 2)
                            || !req.filter.is_empty()
                            || use_general)
                        && has_work_for_threads(segments)
                        && has_many_matches();
                run_segments_scored(
                    segments,
                    tombstones,
                    clock,
                    &req.filter,
                    if check_word { &[] } else { &exclude_stems },
                    fetch_limit,
                    can_share_thr,
                    need_facets,
                    need_sort_year,
                    prefer_parallel,
                    &mut all_hits,
                    &mut total_hits,
                    &mut merged_facets,
                    recorder,
                    &|seg_idx,
                      seg,
                      ts,
                      filter_bm,
                      filter_range,
                      start,
                      seg_limit,
                      mut facet_bm_out| {
                        let typed = |stem: &str| typed_words.as_ref().map(|t| t.numbers(seg, stem));
                        if let Some(groups) = &groups {
                            let local_idfs: Vec<f32>;
                            let idfs = if single_clean {
                                local_idfs = flat_stems
                                    .iter()
                                    .map(|st| {
                                        let df =
                                            seg.dict().lookup_term(st).map_or(1, |(_, m)| m.df);
                                        idf(seg.meta.doc_count.max(1), df)
                                    })
                                    .collect();
                                &local_idfs
                            } else {
                                &global_idfs
                            };
                            search_l1_synonym_and(
                                seg,
                                bp,
                                groups,
                                &flat_stems,
                                idfs,
                                typed,
                                *field_mask,
                                req.field_weights,
                                req.sort_by,
                                filter_bm,
                                filter_range,
                                ts,
                                seg_limit,
                                start.max_matches(),
                                start.bounded_readers(),
                                start.ticks,
                                facet_bm_out,
                            )
                        } else {
                            let lookup = |idx: usize, stem: &String| {
                                let meta = if single_clean {
                                    seg.dict().lookup_term(stem).map(|(tid, meta)| {
                                        ScoredMeta::local(tid, meta, seg.meta.doc_count)
                                    })
                                } else {
                                    cached_seg_metas[seg_idx][idx].map(|(tid, meta)| {
                                        ScoredMeta::with_global_idf(tid, meta, global_idfs[idx])
                                    })
                                }?;
                                Some(typed(stem).map_or(meta, |numbers| meta.with_typed(numbers)))
                            };
                            let one;
                            let mut many;
                            let metas = if let [stem] = flat_stems.as_slice() {
                                one = lookup(0, stem);
                                one.as_slice()
                            } else {
                                many = Vec::with_capacity(flat_stems.len());
                                for (idx, stem) in flat_stems.iter().enumerate() {
                                    if let Some(meta) = lookup(idx, stem) {
                                        many.push(meta);
                                    } else if *require_all && !has_syn {
                                        many.clear();
                                        break;
                                    }
                                }
                                many.as_slice()
                            };
                            // The bonus is for docs with every word, so a segment without one of them
                            // has none.
                            let bonus = req.enable_proximity_boost
                                && !has_syn
                                && metas.len() == flat_stems.len();
                            if !req.sort.is_empty()
                                && req.after.is_empty()
                                && !req.need_facets
                                && req.facets.is_empty()
                                && (req.filter.is_empty()
                                    || (filter_range.is_some()
                                        && req.filter.tenant_id.is_some()
                                        && req.filter.has_only_customer_and_own()
                                        && req.filter.own.is_empty()))
                                && exclude_stems.is_empty()
                                && part.only.is_none()
                                && weights.is_none()
                                && req.field_weights.is_none()
                                && !has_syn
                                && *field_mask == FieldMask::All
                                && flat_stems.len() == 1
                                && metas.len() == 1
                            {
                                if let Some(slot) = facet_bm_out.as_deref_mut() {
                                    if let Some((docs, total)) = sorted::leading_word(
                                        req,
                                        sorted_end,
                                        seg,
                                        metas[0],
                                        filter_range,
                                        ts,
                                        start.ticks,
                                    ) {
                                        *slot = Some(docs);
                                        return (Vec::new(), total);
                                    }
                                }
                            }
                            if metas.is_empty() {
                                (Vec::new(), 0)
                            } else if check_word {
                                let lookup = |stem: &String| {
                                    seg.dict().lookup_term(stem).map(|(tid, meta)| ScoredMeta {
                                        tid,
                                        meta,
                                        term_idf: 0.0,
                                        max_score: 0.0,
                                        typed: crate::forms::Numbers::NONE,
                                    })
                                };
                                let single;
                                let many;
                                let excluded = if exclude_stems.len() == 1 {
                                    single = lookup(&exclude_stems[0]);
                                    single.as_slice()
                                } else {
                                    many =
                                        exclude_stems.iter().filter_map(lookup).collect::<Vec<_>>();
                                    many.as_slice()
                                };
                                let combined;
                                let mut dead = ts;
                                let largest =
                                    excluded.iter().map(|word| word.meta.df).max().unwrap_or(0);
                                if largest == seg.meta.doc_count {
                                    return (Vec::new(), 0);
                                }
                                let mut skip = excluded;
                                // If every word is rare, their union could be small enough to give
                                // an exact total by subtracting the overlap.
                                if !excluded.is_empty()
                                    && (metas[0].meta.is_pulsed()
                                        || u64::from(largest) * 8 < u64::from(metas[0].meta.df))
                                {
                                    let extra = build_excluded_bitmap(
                                        seg,
                                        &exclude_stems,
                                        None,
                                        None,
                                        start.ticks,
                                    );
                                    combined = ts.with_union_bitmap(&extra);
                                    dead = &combined;
                                    skip = &[];
                                }
                                scorers::search_single_term(
                                    seg,
                                    &seg.postings,
                                    bp,
                                    metas[0],
                                    *field_mask,
                                    None,
                                    None,
                                    dead,
                                    seg_limit,
                                    start.for_lists(metas),
                                    false,
                                    &mut None,
                                    skip,
                                )
                            } else if use_general {
                                search_l1_terms_general(
                                    seg,
                                    bp,
                                    metas,
                                    *require_all && !has_syn,
                                    *field_mask,
                                    req.field_weights,
                                    req.sort_by,
                                    filter_bm,
                                    filter_range,
                                    ts,
                                    seg_limit,
                                    start,
                                    need_exact,
                                    bonus,
                                    facet_bm_out,
                                )
                            } else {
                                search_l1_metas_scored(
                                    seg,
                                    bp,
                                    metas,
                                    *require_all && !has_syn,
                                    *field_mask,
                                    filter_bm,
                                    filter_range,
                                    ts,
                                    seg_limit,
                                    start,
                                    need_exact,
                                    bonus,
                                    facet_bm_out,
                                )
                            }
                        }
                    },
                );
            }

            if !l0_empty && !flat_stems.is_empty() && !merged_facets.group_exceeded() {
                let l0_limit = merged_facets.cap_limit(fetch_limit);
                let l0_max = merged_facets.max_matches();
                let mut l0_fc = merged_facets.for_memory();
                let (l0_hits, l0_total) = if let Some(groups) = &groups {
                    l0.search_synonym_and(
                        clock,
                        groups,
                        &flat_stems,
                        Some(&global_idfs),
                        *field_mask,
                        &req.filter,
                        l0_exclude,
                        req.field_weights,
                        total_corpus_docs,
                        req.sort_by,
                        l0_limit,
                        l0_max,
                        l0_fc.as_mut(),
                        typed_words.as_ref(),
                    )
                } else {
                    l0.search_terms(
                        clock,
                        &flat_stems,
                        Some(&global_idfs),
                        *require_all && !has_syn,
                        *field_mask,
                        &req.filter,
                        l0_exclude,
                        req.field_weights,
                        req.enable_proximity_boost && !has_syn,
                        total_corpus_docs,
                        req.sort_by,
                        l0_limit,
                        l0_max,
                        l0_fc.as_mut(),
                        typed_words.as_ref(),
                    )
                };
                total_hits += l0_total;
                if merged_facets.record_candidates(l0_total) {
                    all_hits.clear();
                } else {
                    l0_had_hits |= !l0_hits.is_empty();
                    all_hits.extend(
                        l0_hits.into_iter().map(|h| in_memory_like_segments(h, custom_sort)),
                    );
                    if let Some(fc) = l0_fc {
                        merged_facets.add_memory(fc, clock);
                    }
                }
            }
            if req.explain && !global_idfs.is_empty() {
                term_idfs = Some(global_idfs);
            }
            (flat_stems, HighlightMode::Terms, *highlight)
        }

        QueryKind::Fuzzy { term, max_dist, field_mask, highlight }
            if !needs_cjk_fuzzy_plan(term, *max_dist) =>
        {
            let lower = lowercase(term);
            execute_expanded_multi(
                segments,
                tombstones,
                clock,
                l0,
                weights,
                bp,
                *field_mask,
                &req.filter,
                &exclude_stems,
                l0_exclude,
                req.field_weights,
                req.sort_by,
                fetch_limit,
                total_corpus_docs,
                need_exact,
                need_facets,
                Pattern::Typo { word: &lower, max_dist: *max_dist, analyzer },
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
                recorder,
                (req.explain || *highlight).then_some(&mut pattern_stems),
            );
            let stems = pattern_stems.iter().map(|s| s.stem.clone()).collect();
            (stems, HighlightMode::Typo(*field_mask), *highlight)
        }

        QueryKind::Combined { highlight, .. }
        | QueryKind::Phrase { open_start: true, highlight, .. }
        | QueryKind::Phrase { open_end: true, highlight, .. }
        | QueryKind::Prefix { prefer_exact: true, highlight, .. }
        | QueryKind::Fuzzy { highlight, .. } => {
            let highlight = *highlight;
            let planner = plan::Planner {
                segments,
                l0,
                clock,
                schema,
                analyzer,
                documents: total_corpus_docs,
                customer: req.filter.one_customer(),
                weights: req.field_weights,
                near: req.enable_proximity_boost,
                counted: weights,
                keep: req.explain || highlight,
                similar: part.similar,
            };
            let mut shown = Vec::new();
            let plan = planner.plan(&req.query, &mut shown);
            let sort_by = effective_sort(req);
            let by_score = sort_by == SortBy::Relevance;
            let count_all = need_exact || need_facets || !by_score;
            run_segments_scored(
                segments,
                tombstones,
                clock,
                &req.filter,
                &exclude_stems,
                fetch_limit,
                !count_all,
                need_facets,
                need_sort_year,
                true,
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
                recorder,
                &|seg_idx, seg, ts, filter_bm, filter_range, start, seg_limit, facet_bm_out| {
                    combined::search_segment(
                        seg,
                        seg_idx,
                        &plan,
                        sort_by,
                        filter_bm,
                        filter_range,
                        ts,
                        seg_limit,
                        start,
                        count_all,
                        facet_bm_out,
                    )
                },
            );
            if !l0_empty && !merged_facets.group_exceeded() {
                let l0_limit = merged_facets.cap_limit(fetch_limit);
                let l0_max = merged_facets.max_matches();
                let mut l0_fc = merged_facets.for_memory();
                let (l0_hits, l0_total) = combined::search_memory(
                    l0,
                    clock,
                    &plan,
                    &req.filter,
                    l0_exclude,
                    sort_by,
                    l0_limit,
                    l0_max,
                    l0_fc.as_mut(),
                );
                total_hits += l0_total;
                if merged_facets.record_candidates(l0_total) {
                    all_hits.clear();
                } else {
                    l0_had_hits |= !l0_hits.is_empty();
                    all_hits
                        .extend(l0_hits.into_iter().map(|h| in_memory_like_segments(h, !by_score)));
                    if let Some(fc) = l0_fc {
                        merged_facets.add_memory(fc, clock);
                    }
                }
            }
            if planner.keep {
                combined_parts = Some(Box::new(parts::Combined { plan, shown }));
            }
            (Vec::new(), HighlightMode::Terms, highlight)
        }

        QueryKind::Phrase { terms, slop, cjk_cont, field_mask, highlight, .. } => {
            let stems: Vec<String> = terms.iter().map(|t| analyzer.stem_owned(t)).collect();
            let single_clean = single_clean && req.filter.one_customer().is_none();
            let (global_idfs, cached_seg_metas) = if single_clean || stems.is_empty() {
                (None, Vec::new())
            } else {
                let (mut idfs, per_seg, _) =
                    lookup_terms_across_segments(segments, l0, total_corpus_docs, &stems);
                if let Some(weights) = weights {
                    idfs = weights.of(&stems);
                } else if let Some(customer) = req.filter.one_customer() {
                    idfs =
                        customer_idfs(segments, l0, clock, customer, &stems, |s, i| per_seg[s][i]);
                }
                (Some(idfs), per_seg)
            };

            if !stems.is_empty() {
                let can_share_thr =
                    !need_exact && !need_facets && !custom_sort && req.field_weights.is_none();
                run_segments_scored(
                    segments,
                    tombstones,
                    clock,
                    &req.filter,
                    &exclude_stems,
                    fetch_limit,
                    can_share_thr,
                    need_facets,
                    need_sort_year,
                    true,
                    &mut all_hits,
                    &mut total_hits,
                    &mut merged_facets,
                    recorder,
                    &|seg_idx, seg, ts, filter_bm, filter_range, start, seg_limit, facet_bm_out| {
                        let cm = (!single_clean).then(|| cached_seg_metas[seg_idx].as_slice());
                        search_l1_phrase_scored(
                            seg,
                            bp,
                            &stems,
                            cm,
                            *slop,
                            cjk_cont,
                            *field_mask,
                            req.field_weights,
                            req.sort_by,
                            global_idfs.as_deref(),
                            filter_bm,
                            filter_range,
                            ts,
                            seg_limit,
                            start,
                            need_exact,
                            facet_bm_out,
                        )
                    },
                );

                if !l0_empty && !merged_facets.group_exceeded() {
                    let l0_limit = merged_facets.cap_limit(fetch_limit);
                    let l0_max = merged_facets.max_matches();
                    let mut l0_fc = merged_facets.for_memory();
                    let (l0_hits, l0_total) = l0.search_phrase(
                        clock,
                        &stems,
                        *slop,
                        cjk_cont,
                        *field_mask,
                        req.field_weights,
                        global_idfs.as_deref(),
                        &req.filter,
                        l0_exclude,
                        total_corpus_docs,
                        req.sort_by,
                        l0_limit,
                        l0_max,
                        l0_fc.as_mut(),
                    );
                    total_hits += l0_total;
                    if merged_facets.record_candidates(l0_total) {
                        all_hits.clear();
                    } else {
                        l0_had_hits |= !l0_hits.is_empty();
                        all_hits.extend(l0_hits.into_iter().map(InternalHit::in_memory));
                        if let Some(fc) = l0_fc {
                            merged_facets.add_memory(fc, clock);
                        }
                    }
                }
            }
            (stems, HighlightMode::Phrase, *highlight)
        }

        QueryKind::Prefix { prefix, field_mask, highlight, .. } => {
            let lower = lowercase(prefix);
            execute_expanded_multi(
                segments,
                tombstones,
                clock,
                l0,
                weights,
                bp,
                *field_mask,
                &req.filter,
                &exclude_stems,
                l0_exclude,
                req.field_weights,
                req.sort_by,
                fetch_limit,
                total_corpus_docs,
                need_exact,
                need_facets,
                Pattern::Prefix(&lower),
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
                recorder,
                (req.explain || *highlight).then_some(&mut pattern_stems),
            );
            (vec![lower], HighlightMode::Prefix, *highlight)
        }

        QueryKind::Infix { needle, field_mask, highlight } => {
            let lower = lowercase(needle);
            execute_expanded_multi(
                segments,
                tombstones,
                clock,
                l0,
                weights,
                bp,
                *field_mask,
                &req.filter,
                &exclude_stems,
                l0_exclude,
                req.field_weights,
                req.sort_by,
                fetch_limit,
                total_corpus_docs,
                need_exact,
                need_facets,
                Pattern::Parts(std::slice::from_ref(&lower)),
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
                recorder,
                (req.explain || *highlight).then_some(&mut pattern_stems),
            );
            (vec![lower], HighlightMode::Infix, *highlight)
        }

        QueryKind::InfixTerms { needles, require_all, field_mask, highlight } => {
            // Asking for the same substring twice asks for nothing more.
            let mut seen = KeyedSet::default();
            let lowered: Vec<String> =
                needles.iter().map(|n| lowercase(n)).filter(|n| seen.insert(n.clone())).collect();
            if !lowered.is_empty() && (!*require_all || lowered.iter().all(|n| !n.is_empty())) {
                if !*require_all || lowered.len() == 1 {
                    execute_expanded_multi(
                        segments,
                        tombstones,
                        clock,
                        l0,
                        weights,
                        bp,
                        *field_mask,
                        &req.filter,
                        &exclude_stems,
                        l0_exclude,
                        req.field_weights,
                        req.sort_by,
                        fetch_limit,
                        total_corpus_docs,
                        need_exact,
                        need_facets,
                        Pattern::InfixTerms { parts: &lowered, analyzer },
                        &mut all_hits,
                        &mut total_hits,
                        &mut merged_facets,
                        recorder,
                        (req.explain || *highlight).then_some(&mut pattern_stems),
                    );
                } else {
                    execute_infix_and_multi(
                        segments,
                        tombstones,
                        clock,
                        l0,
                        weights,
                        bp,
                        &lowered,
                        analyzer,
                        *field_mask,
                        &req.filter,
                        &exclude_stems,
                        l0_exclude,
                        req.field_weights,
                        req.sort_by,
                        fetch_limit,
                        total_corpus_docs,
                        need_facets,
                        &mut all_hits,
                        &mut total_hits,
                        &mut merged_facets,
                        recorder,
                        (req.explain || *highlight).then_some(&mut pattern_stems),
                    );
                }
            }
            (lowered, HighlightMode::Infix, *highlight)
        }

        QueryKind::MatchAll => {
            run_segments_scored(
                segments,
                tombstones,
                clock,
                &req.filter,
                &exclude_stems,
                fetch_limit,
                false,
                need_facets,
                need_sort_year,
                has_work_for_threads(segments),
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
                recorder,
                &|_seg_idx, seg, ts, filter_bm, filter_range, start, seg_limit, facet_bm_out| {
                    search_l1_match_all(
                        seg,
                        req.sort_by,
                        filter_bm,
                        filter_range,
                        ts,
                        seg_limit,
                        start.max_matches(),
                        facet_bm_out,
                        start.ticks,
                    )
                },
            );
            if !l0_empty && !merged_facets.group_exceeded() {
                let l0_limit = merged_facets.cap_limit(fetch_limit);
                let l0_max = merged_facets.max_matches();
                let mut l0_fc = merged_facets.for_memory();
                let (l0_hits, l0_total) = l0.search_match_all(
                    clock,
                    &req.filter,
                    l0_exclude,
                    req.sort_by,
                    l0_limit,
                    l0_max,
                    l0_fc.as_mut(),
                );
                total_hits += l0_total;
                if merged_facets.record_candidates(l0_total) {
                    all_hits.clear();
                } else {
                    l0_had_hits |= !l0_hits.is_empty();
                    all_hits.extend(l0_hits.into_iter().map(InternalHit::in_memory));
                    if let Some(fc) = l0_fc {
                        merged_facets.add_memory(fc, clock);
                    }
                }
            }
            (Vec::new(), HighlightMode::Terms, false)
        }
    };

    if let Some(r) = recorder {
        r.matching_end();
    }

    if merged_facets.group_exceeded() {
        return Ranked::overflow();
    }

    if !single_clean || custom_sort {
        let sort_by = effective_sort(req);
        if all_hits.len() > LONG {
            sort_all_hits_long(&mut all_hits, sort_by, clock);
        } else {
            match sort_by {
                SortBy::Relevance => {
                    // Sort descending by score; if equal-score hits span multiple segments/L0, break
                    // ties by the exact canonical clustering key, `CanonicalKey`,
                    // so multi-segment / L0 / pagination order matches single-segment internal order 100%.
                    crate::sort::stable_by(&mut all_hits, |a, b| {
                        b.score
                            .total_cmp(&a.score)
                            .then_with(|| a.seg_idx.cmp(&b.seg_idx))
                            .then_with(|| a.internal_doc.cmp(&b.internal_doc))
                            .then_with(|| a.ext_id.cmp(&b.ext_id))
                    });
                }
                // One call, as the code of a sort is compiled again for each.
                by => {
                    let key = |h: &InternalHit| match by {
                        SortBy::YearDesc => (u32::MAX - h.sort_year, h.ext_id),
                        SortBy::YearAsc => (h.sort_year, h.ext_id),
                        SortBy::IdDesc => (0, u64::MAX - h.ext_id),
                        _ => (0, h.ext_id),
                    };
                    crate::sort::stable_by(&mut all_hits, |a, b| key(a).cmp(&key(b)));
                }
            }
        }
        if sort_by == SortBy::Relevance {
            // Docs of one segment are stored in canonical order. Live docs are not.
            let unordered =
                |w: &[InternalHit]| w[0].seg_idx != w[1].seg_idx || w[0].seg_idx == usize::MAX;
            let mut from = 0;
            while from < all_hits.len().min(fetch_limit) {
                let bits = all_hits[from].score.to_bits();
                let rest = &mut all_hits[from..];
                let count = rest.iter().take_while(|h| h.score.to_bits() == bits).count();
                let equal = &mut rest[..count];
                // Everything that ties with the last result of the page can take its place.
                if equal.windows(2).any(unordered) {
                    order_equal(part, equal, fetch_limit - from);
                }
                from += count;
            }
        }
    }
    if !l0_empty
        && all_hits.len() > 1
        && (l0_had_hits
            || matches!(
                &req.query,
                QueryKind::Prefix { prefer_exact: false, .. }
                    | QueryKind::Infix { .. }
                    | QueryKind::InfixTerms { .. }
                    | QueryKind::Fuzzy { .. }
            ))
    {
        if fetch_limit <= 32 && all_hits.len() <= LONG && total_hits >= all_hits.len() as u64 {
            let mut kept = 0usize;
            for i in 0..all_hits.len() {
                if kept == fetch_limit {
                    break;
                }
                let id = all_hits[i].ext_id;
                if all_hits[..kept].iter().all(|h| h.ext_id != id) {
                    if kept != i {
                        all_hits[kept] = all_hits[i];
                    }
                    kept += 1;
                }
            }
            all_hits.truncate(kept);
        } else if all_hits.len() > LONG {
            dedup_hits_long(&mut all_hits, clock);
        } else {
            let mut seen =
                KeyedSet::with_capacity_and_hasher(all_hits.len(), KeyedState::default());
            all_hits.retain(|h| seen.insert(h.ext_id));
        }
        if total_hits < all_hits.len() as u64 {
            total_hits = all_hits.len() as u64;
        }
    }

    let page: Vec<InternalHit> = if offset == 0 {
        all_hits.truncate(limit);
        all_hits
    } else {
        all_hits.into_iter().skip(offset).take(limit).collect()
    };
    let Gathered { built_in: facets, matched, .. } = merged_facets;
    // For several indexes, `many` finds them once for all.
    let parts_of_stems = if weights.is_some() || page.is_empty() {
        Vec::new()
    } else {
        many::parts_of_stems(&[part], schema, req, &highlight_stems, &pattern_stems)
    };
    let words = SearchedWords {
        idfs: term_idfs.or_else(|| weights.filter(|_| req.explain).map(|w| w.of(&highlight_stems))),
        highlight_stems,
        highlight_mode,
        want_highlight,
        pattern_stems,
        parts_of_stems,
        combined: combined_parts,
        total_corpus_docs,
    };
    Ranked { hits: page, total_hits, facets, matched, words, group_overflow: false }
}

/// Puts the first `need` of hits with equal scores in canonical order. The hits of a segment follow each
/// other and are in that order already, so this looks up few keys more than it puts in place.
fn order_equal(part: Part<'_>, hits: &mut [InternalHit], need: usize) {
    /// What is left of the hits of one segment, or of those in memory.
    struct Run<'a> {
        rest: &'a [InternalHit],
        key: CanonicalKey,
        /// Documents of the segment before this one differ from `key` only in their ID.
        alike_to: u32,
    }
    // Those in memory come last, and in no order. No more of them than `need` are looked at.
    let live = hits.partition_point(|h| h.seg_idx != usize::MAX);
    let ticks = Ticks::new(part.clock);
    ticks.tick_list((hits.len() - live) as u32);
    let mut from = hits[..live].to_vec();
    let mut keys_in_memory = Vec::new();
    if live < hits.len() {
        let numbered = part.keys_in_memory(&hits[live..]).into_iter().enumerate();
        let mut keys: BinaryHeap<_> = numbered.map(|(i, key)| Reverse((key, i))).collect();
        for Reverse((key, i)) in std::iter::from_fn(|| keys.pop()).take(need) {
            from.push(hits[live + i]);
            keys_in_memory.push(key);
        }
    }
    // Of the first of those that are left in a run.
    let key = |rest: &[InternalHit]| {
        ticks.tick(1);
        if rest[0].seg_idx == usize::MAX {
            (keys_in_memory[keys_in_memory.len() - rest.len()], 0)
        } else {
            part.canonical_key(&rest[0], &ticks)
        }
    };
    let mut runs: Vec<Run<'_>> = from
        .chunk_by(|a, b| a.seg_idx == b.seg_idx)
        .map(|rest| {
            let (key, alike_to) = key(rest);
            Run { rest, key, alike_to }
        })
        .collect();
    for hit in hits.iter_mut().take(need) {
        let Some(first) = (0..runs.len()).min_by_key(|&i| runs[i].key) else { break };
        let run = &mut runs[first];
        *hit = run.rest[0];
        run.rest = &run.rest[1..];
        match run.rest.first() {
            Some(next) if next.internal_doc < run.alike_to => {
                run.key.2 = next.ext_id;
            }
            Some(_) => (run.key, run.alike_to) = key(run.rest),
            None => {
                runs.swap_remove(first);
            }
        }
    }
}

#[cold]
#[inline(never)]
fn extend_hits_long(
    hits: &mut Vec<InternalHit>,
    seg: &MmapSegment,
    seg_idx: usize,
    scored: Vec<ScoredDoc>,
    ticks: &Ticks<'_>,
) {
    hits.reserve(scored.len());
    for (i, sd) in scored.into_iter().enumerate() {
        ticks.turn(i);
        hits.push(InternalHit {
            ext_id: seg.external_id(sd.doc_id),
            score: sd.score,
            seg_idx,
            internal_doc: sd.doc_id,
            body_pos: sd.body_pos,
            sort_year: 0,
        });
    }
}

#[cold]
#[inline(never)]
fn sort_all_hits_long(all_hits: &mut [InternalHit], sort_by: SortBy, clock: &Clock) {
    let ticks = Ticks::new(clock);
    match sort_by {
        SortBy::Relevance => {
            crate::sort::stable_by(all_hits, |a, b| {
                ticks.tick(1);
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| a.seg_idx.cmp(&b.seg_idx))
                    .then_with(|| a.internal_doc.cmp(&b.internal_doc))
                    .then_with(|| a.ext_id.cmp(&b.ext_id))
            });
        }
        by => {
            let key = |h: &InternalHit| match by {
                SortBy::YearDesc => (u32::MAX - h.sort_year, h.ext_id),
                SortBy::YearAsc => (h.sort_year, h.ext_id),
                SortBy::IdDesc => (0, u64::MAX - h.ext_id),
                _ => (0, h.ext_id),
            };
            crate::sort::stable_by(all_hits, |a, b| {
                ticks.tick(1);
                key(a).cmp(&key(b))
            });
        }
    }
}

#[cold]
#[inline(never)]
fn dedup_hits_long(all_hits: &mut Vec<InternalHit>, clock: &Clock) {
    let ticks = Ticks::new(clock);
    let mut seen = KeyedSet::with_capacity_and_hasher(all_hits.len(), KeyedState::default());
    let mut idx = 0usize;
    all_hits.retain(|h| {
        ticks.turn(idx);
        idx += 1;
        seen.insert(h.ext_id)
    });
}

/// The order of the hits. Where no part of a search gives a score, it is that of the IDs.
fn effective_sort(req: &SearchRequest) -> SortBy {
    if req.sort_by == SortBy::Relevance && !plan::has_score(&req.query) {
        SortBy::IdAsc
    } else {
        req.sort_by
    }
}

/// What is read of the document of a hit: the marks, the document, and why it was found.
type ReadDoc = (Marked, Option<DocInput>, Option<ScoreExplain>);

/// Reads what `req` wants to know about each hit of a page. When a document cannot be read, there is no
/// answer: one without the hit, or with less of it, would look whole.
fn read_hits(
    part: Part<'_>,
    schema: &IndexSchema,
    req: &SearchRequest,
    keys: bool,
    page: &[InternalHit],
    words: &SearchedWords,
) -> io::Result<Vec<SearchHit>> {
    let Part { segments, l0, clock, .. } = part;
    let SearchedWords { highlight_stems, pattern_stems, combined, .. } = words;
    let SearchedWords { highlight_mode, want_highlight, total_corpus_docs, .. } = *words;
    let mut hits: Vec<SearchHit> = page
        .iter()
        .map(|h| SearchHit {
            index: part.name.map(str::to_owned),
            id: h.ext_id,
            key: None,
            score: h.score,
            snippet: None,
            highlighted_title: None,
            doc: None,
            explanation: None,
        })
        .collect();

    let (pre, post) = (req.highlight_pre.as_deref(), req.highlight_post.as_deref());
    let snippet = SnippetOpts::new(pre, post, req.snippet_chars, req.highlight_escape_html);
    let ticks = &Ticks::new(clock);
    let marks = Marks::new(
        highlight_stems,
        pattern_stems,
        &words.parts_of_stems,
        highlight_mode,
        req,
        schema.language,
        snippet,
        ticks,
    );

    // Deferred post-merge highlighting, doc hydration & explanation: touches ONLY the final
    // `<= limit` hits using cache-sorted serial decode to maximize per-thread Zstd block reuse.
    if (want_highlight || req.include_docs || req.explain || keys) && !page.is_empty() {
        let is_pattern = !matches!(highlight_mode, HighlightMode::Terms | HighlightMode::Phrase);
        let words_of_terms: Vec<Searched>;
        let explained: &[Searched] = if !req.explain {
            &[]
        } else if is_pattern {
            pattern_stems
        } else if let Some(combined) = combined.as_ref() {
            words_of_terms = combined.words();
            &words_of_terms
        } else if !highlight_stems.is_empty() {
            let (mut idfs, found, _) =
                lookup_terms_across_segments(segments, l0, total_corpus_docs, highlight_stems);
            if let Some(known) = &words.idfs {
                idfs.clone_from(known);
            } else if let Some(customer) = req.filter.one_customer() {
                idfs = customer_idfs(segments, l0, clock, customer, highlight_stems, |s, i| {
                    found[s][i]
                });
            }
            let stems = highlight_stems.iter().cloned().zip(idfs);
            words_of_terms = stems.map(|(stem, idf)| Searched { stem, idf, patterns: 0 }).collect();
            &words_of_terms
        } else {
            &[]
        };
        let explained_at: KeyedMap<&str, usize> =
            explained.iter().enumerate().map(|(i, s)| (s.stem.as_str(), i)).collect();
        let marker = combined.as_ref().filter(|_| want_highlight);
        let marker =
            marker.map(|c| parts::Marker::new(&c.shown, req, schema.language, snippet, ticks));
        let want_marks = marker.is_some() || (want_highlight && !highlight_stems.is_empty());
        let marked =
            |title: &str, code: &str, body: &str, heading: &str, at: Option<u32>| match &marker {
                Some(marker) => marker.of(title, code, body, heading),
                None => marks.of(title, code, body, heading, at),
            };
        let of_parts = combined
            .as_ref()
            .filter(|_| req.explain)
            .map_or_else(Vec::new, |c| c.explain_scores(segments, l0, clock, page));
        let typed =
            if req.explain { TypedWords::new(schema, req, part.similar_words) } else { None };
        // A text can be long, so each document is a look of its own.
        let hydrate_one = |i: usize| -> io::Result<ReadDoc> {
            ticks.look();
            let h = &page[i];
            let include_doc = req.include_docs && req.only_doc.is_none_or(|id| id == h.ext_id);
            let seg = segments.get(h.seg_idx);
            // The marks alone need only part of a document on disk.
            if let (Some(seg), true, false) = (seg, want_marks, include_doc || req.explain) {
                let marked = seg.with_stored_texts(h.internal_doc, |title, code, body, heading| {
                    marked(title, code, body, heading, h.body_pos)
                });
                return Ok((marked?, None, None));
            }
            if !(want_marks || include_doc || req.explain) {
                return Ok((Marked::default(), None, None));
            }
            let (doc, averages) = match seg {
                Some(seg) => {
                    let m = &seg.meta;
                    let averages = [m.avgdl_title, m.avgdl_code, m.avgdl_body, m.avgdl_heading];
                    (Some(seg.get_doc_by_internal_id(h.internal_doc)?), averages)
                }
                None => (l0.doc_at(h.internal_doc), l0.avgdl_at(h.internal_doc)),
            };
            let Some(doc) = doc else {
                return Ok((Marked::default(), None, None));
            };
            let marked = if want_marks {
                marked(&doc.title, &doc.code, &doc.body, &doc.heading, h.body_pos)
            } else {
                Marked::default()
            };
            let explanation = req.explain.then(|| {
                // In another order than by score, a hit does not have its score.
                let is_scored = effective_sort(req) == SortBy::Relevance
                    || combined.is_none()
                    || !plan::has_score(&req.query);
                let total_score = if is_scored {
                    h.score
                } else {
                    from_whole_score(of_parts[i].iter().map(|&(_, score)| whole_score(score)).sum())
                };
                build_hit_explanation(
                    &doc,
                    total_score,
                    explained,
                    &explained_at,
                    req.query.field_mask(),
                    combined.as_ref().map(|c| (&**c, &of_parts[i][..])),
                    schema,
                    req.field_weights,
                    averages,
                    typed.as_ref(),
                    Analyzer::new(schema.language),
                    ticks,
                )
            });
            Ok((marked, include_doc.then_some(doc), explanation))
        };

        let mut order: Vec<usize> = match req.only_doc {
            Some(id) if !want_highlight && !req.explain && !keys => {
                page.iter().position(|h| h.ext_id == id).into_iter().collect()
            }
            _ => (0..page.len()).collect(),
        };
        InternalHit::by_segment(&mut order, page);
        for i in order {
            clock.check_room();
            let (marked, doc_out, exp) = hydrate_one(i)?;
            if keys {
                let InternalHit { seg_idx, internal_doc, .. } = page[i];
                hits[i].key = match &doc_out {
                    Some(d) => Some(d.key.clone()),
                    None if seg_idx == usize::MAX => l0.key_at(internal_doc),
                    None => Some(segments[seg_idx].key_by_internal_id(internal_doc)?),
                };
            }
            (hits[i].snippet, hits[i].highlighted_title) = marked;
            hits[i].doc = doc_out;
            hits[i].explanation = exp;
            if let (Some(e), Some(c), Some(scores)) =
                (&mut hits[i].explanation, combined.as_ref(), of_parts.get(i))
            {
                e.parts = c.part_explains(scores);
            }
            clock.takes(|| hits[i].text_bytes());
        }
        if keys {
            hits.retain(|h| h.key.is_some());
        }
    }
    Ok(hits)
}

#[expect(clippy::too_many_arguments, reason = "the document, the words and how they are weighed")]
fn build_hit_explanation(
    doc: &DocInput,
    total_score: f32,
    searched: &[Searched],
    searched_at: &KeyedMap<&str, usize>,
    field_mask: FieldMask,
    combined: Option<(&parts::Combined, &[(bool, f32)])>,
    schema: &IndexSchema,
    field_weights: Option<FieldWeights>,
    [avgdl_title, avgdl_code, avgdl_body, avgdl_heading]: [f32; 4],
    typed: Option<&TypedWords>,
    analyzer: Analyzer,
    ticks: &Ticks<'_>,
) -> ScoreExplain {
    let mut counts = vec![[0u32; 4]; searched.len()];
    let mut field_lens = [0u16; 4];
    let longest = searched.iter().map(|s| s.stem.len()).max().unwrap_or(0);
    for (field, text) in [&doc.title, &doc.code, &doc.body, &doc.heading].into_iter().enumerate() {
        let mut count = |at: Option<usize>| {
            field_lens[field] = field_lens[field].saturating_add(1);
            if let Some(at) = at {
                counts[at][field] += 1;
            }
        };
        if text.len() <= LONG {
            analyzer.tokenize_for_each(text, |_, stem, _| count(searched_at.get(stem).copied()));
            continue;
        }
        for_each_token_span(text, ticks, |_, start, end| {
            count(with_stem(analyzer, &text[start..end], longest, |stem| {
                searched_at.get(stem).copied()
            }));
            true
        });
    }
    let as_typed =
        typed.map_or(0, |typed| typed.found([&doc.title, &doc.code, &doc.body, &doc.heading]));
    let explain_in = |s: &Searched, wanted: [bool; 4]| {
        let [tf_title, tf_code, tf_body, tf_heading] = counts[searched_at[s.stem.as_str()]];
        let tfs = [tf_title, tf_code, tf_body, tf_heading];
        // A word counts with all its places, once one of them is in a field that is searched.
        let score = if !(0..4).any(|f| tfs[f] > 0 && wanted[f]) {
            0.0
        } else if let Some(custom_fw) = field_weights {
            bm25f_weighted_score(
                s.idf,
                tf_title,
                tf_code,
                tf_body,
                tf_heading,
                custom_fw.sanitized(),
            )
        } else {
            let qtf = pack_bm25f_tf(
                schema,
                tf_title,
                tf_code,
                tf_body,
                tf_heading,
                f32::from(field_lens[0]),
                f32::from(field_lens[1]),
                f32::from(field_lens[2]),
                f32::from(field_lens[3]),
                avgdl_title,
                avgdl_code,
                avgdl_body,
                avgdl_heading,
            );
            bm25f_score_from_qtf(s.idf, qtf)
        };
        let is_typed = || Some(as_typed >> typed?.place(&s.stem)? & 1 != 0);
        let score = if score > 0.0 && is_typed() == Some(true) {
            score + typed_gain(s.idf, TYPED)
        } else {
            score
        };
        TermExplain {
            term: s.stem.clone(),
            idf: s.idf,
            tf_title,
            tf_heading,
            tf_code,
            tf_body,
            score,
        }
    };
    if let Some((combined, parts)) = combined {
        let has = |s: &Searched| counts[searched_at[s.stem.as_str()]] != [0; 4];
        let explain = |s: &Searched, fields| {
            Some(s).filter(|s| has(s)).map(|s| explain_in(s, fields)).filter(|t| t.score > 0.0)
        };
        let (terms, base_score, found) = combined.contributions(parts, explain);
        let names = ["title", "code", "text", "heading"].into_iter().zip(found);
        return ScoreExplain {
            total_score,
            base_score,
            proximity_or_phrase_boost: (total_score - base_score).max(0.0),
            matched_fields: names.filter(|n| n.1).map(|n| n.0.to_owned()).collect(),
            terms,
            parts: Vec::new(),
        };
    }
    let wanted = [0, 1, 2, 3].map(|f| field_mask.has(f));
    let explain_one = |s: &Searched| explain_in(s, wanted);
    let patterns = searched.iter().fold(0, |all, s| all | s.patterns);
    // A pattern can stand for thousands of words, of which the document has a few.
    let found = || searched.iter().zip(&counts).filter(|(_, c)| **c != [0; 4]).map(|(s, _)| s);
    let terms: Vec<TermExplain> = if patterns == 0 {
        searched.iter().map(explain_one).collect()
    } else if patterns.count_ones() > 1 {
        // Where every pattern is required, the best word for each counts.
        (0..64)
            .filter_map(|p| {
                let of = found().filter(|s| s.patterns >> p & 1 == 1).map(explain_one);
                of.max_by(|a, b| a.score.total_cmp(&b.score))
            })
            .collect()
    } else {
        found().map(explain_one).filter(|t| t.score > 0.0).collect()
    };
    let base_score: f32 = terms.iter().map(|t| t.score).sum();
    let matched_fields = ["title", "code", "text", "heading"]
        .into_iter()
        .zip(0..)
        .filter(|&(_, f)| {
            let has = |t: &TermExplain| [t.tf_title, t.tf_code, t.tf_body, t.tf_heading][f] > 0;
            wanted[f] && terms.iter().any(has)
        })
        .map(|(name, _)| name.to_owned())
        .collect();
    let boost = (total_score - base_score).max(0.0);
    ScoreExplain {
        total_score,
        base_score,
        proximity_or_phrase_boost: boost,
        matched_fields,
        terms,
        parts: Vec::new(),
    }
}

/// The snippet and the title with marks.
type Marked = (Option<String>, Option<String>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum HighlightMode {
    Terms,
    Phrase,
    Prefix,
    Infix,
    /// The stems of all words within the typo, in the order of a dictionary, and where to look.
    Typo(FieldMask),
}

/// Zero-allocation fast path for single-term queries on a clean single segment (Q1/Q2/Q6/Q7).
#[expect(clippy::too_many_arguments, reason = "zero-allocation single-term fast path")]
fn execute_single_term_fast(
    seg: &MmapSegment,
    tombstones: &SegmentTombstones,
    schema: &IndexSchema,
    req: &SearchRequest,
    raw_term: &str,
    require_all: bool,
    field_mask: FieldMask,
    limit: usize,
    clock: &Clock,
) -> SearchResponse {
    let bp = BitPacker4x::new();
    let analyzer = Analyzer::new(schema.language);
    let ticks = Ticks::new(clock);
    let resolved = resolve_filter_cached(seg, &req.filter, &ticks);
    if matches!(resolved, Some(CachedFilter::Empty)) || seg.meta.doc_count == 0 {
        return SearchResponse {
            hits: Vec::new(),
            total_hits: 0,
            facets: req.need_facets.then(FacetCounts::default),
            ..SearchResponse::default()
        };
    }
    let filter_bm = match &resolved {
        Some(CachedFilter::Bitmap(bm)) => Some(bm.as_ref()),
        _ => None,
    };
    let filter_range = match &resolved {
        Some(CachedFilter::Range(lo, hi)) => Some((*lo, *hi)),
        _ => None,
    };
    let excl_filter_ts = match &resolved {
        Some(CachedFilter::Exclude(bm)) => Some(tombstones.with_union_arc(bm)),
        _ => None,
    };
    let active_ts = excl_filter_ts.as_ref().unwrap_or(tombstones);
    let mut matched_bitmap_for_facets: Option<RoaringBitmap> = None;

    let lower = if raw_term.bytes().all(|b| !b.is_ascii_uppercase() && b < 0x80) {
        Cow::Borrowed(raw_term)
    } else {
        Cow::Owned(lowercase(raw_term))
    };
    let (hits, total_hits) = if let Some((tid, meta)) =
        analyzer.with_stem_lower(&lower, |stem| seg.dict().lookup_term(stem))
    {
        let sm = match req.filter.one_customer() {
            // Only this segment is searched here, so only it is counted.
            Some(customer) => {
                let (df, docs) = CustomerRange::of(seg, customer)
                    .map_or((0, 0), |(range, docs)| (range.df(tid, meta), docs));
                ScoredMeta::with_global_idf(tid, meta, idf(docs, df.max(1)))
            }
            None => ScoredMeta::local(tid, meta, seg.meta.doc_count),
        };
        let sm = if typed::is_on(schema, req) {
            sm.with_typed(typed::numbers(seg, &[&*lower]))
        } else {
            sm
        };
        let _ = require_all;
        let mut facet_out = req.need_facets.then_some(&mut matched_bitmap_for_facets);
        let (scored, total) = scorers::search_single_term_uncapped(
            seg,
            &seg.postings,
            bp,
            sm,
            field_mask,
            filter_bm,
            filter_range,
            active_ts,
            limit,
            Cutoff::new(0.0, None, &ticks),
            req.need_exact_total,
            &mut facet_out,
            &[],
        );
        let hits = scored
            .into_iter()
            .map(|sd| SearchHit {
                index: None,
                id: seg.external_id(sd.doc_id),
                key: None,
                score: sd.score,
                snippet: None,
                highlighted_title: None,
                doc: None,
                explanation: None,
            })
            .collect();
        (hits, total)
    } else {
        (Vec::new(), 0)
    };

    let facets =
        if req.need_facets {
            Some(matched_bitmap_for_facets.map_or_else(FacetCounts::default, |bm| {
                compute_facets(seg, &bm, &req.filter, &ticks)
            }))
        } else {
            None
        };
    SearchResponse { hits, total_hits, facets, ..SearchResponse::default() }
}

/// Segments score every hit 1 when the order is by year or ID.
fn in_memory_like_segments(hit: L0Hit, custom_sort: bool) -> InternalHit {
    let hit = InternalHit::in_memory(hit);
    if custom_sort {
        InternalHit { score: 1.0, ..hit }
    } else {
        hit
    }
}

#[expect(clippy::too_many_arguments, reason = "shared multi-segment Prefix/Infix/Fuzzy helper")]
fn execute_expanded_multi(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    clock: &Clock,
    l0: &L0Memtable,
    weights: Option<&Weights>,
    bp: BitPacker4x,
    field_mask: FieldMask,
    filter: &FilterSpec,
    exclude_stems: &[String],
    l0_exclude: L0Exclude<'_>,
    field_weights: Option<FieldWeights>,
    sort_by: SortBy,
    fetch_limit: usize,
    total_corpus_docs: u32,
    need_exact_total: bool,
    need_facets: bool,
    pattern: Pattern<'_>,
    all_hits: &mut Vec<InternalHit>,
    total_hits: &mut u64,
    merged_facets: &mut Gathered<'_>,
    recorder: Option<&Recorder>,
    stems_out: Option<&mut Vec<Searched>>,
) {
    let custom_sort = sort_by != SortBy::Relevance;
    let need_sort_year = matches!(sort_by, SortBy::YearDesc | SortBy::YearAsc);
    let use_general = field_weights.is_some()
        || custom_sort
        || matches!(
            field_mask,
            FieldMask::Title | FieldMask::Heading | FieldMask::Code | FieldMask::Body
        );
    let can_share_thr = !need_exact_total && !need_facets && !custom_sort;
    let single_clean = segments.len() == 1 && l0.is_empty() && weights.is_none();

    let look = Lookup::new(clock);
    let n = total_corpus_docs.max(1);
    let keep = stems_out.is_some();
    let mut expanded =
        (!single_clean || keep || filter.one_customer().is_some()).then(|| match weights {
            Some(weights) => expand_weighed(
                segments,
                l0,
                look.clock,
                weights,
                &weights.stems.of_pattern,
                true,
                field_mask,
            ),
            None => expand_everywhere(
                segments,
                l0,
                &look,
                &[pattern],
                true,
                field_mask,
                n,
                filter.one_customer(),
                keep,
            ),
        });
    if let (Some(out), Some(e)) = (stems_out, &mut expanded) {
        *out = std::mem::take(&mut e.stems);
    }

    // The dictionary has already told us which lists will be read. A single
    // unfiltered list can skip blocks as soon as the first page is full.
    let prefer_parallel = segments.len() >= PARALLEL_SEG_THRESHOLD
        && (segments.len() > SERIAL_LIST_LIMIT
            || expanded.as_ref().is_some_and(|e| {
                let lists = || {
                    e.segments.iter().map(|groups| groups.first().map_or(&[][..], Vec::as_slice))
                };
                if can_share_thr
                    && !use_general
                    && field_mask == FieldMask::All
                    && filter.is_empty()
                    && exclude_stems.is_empty()
                    && tombstones.iter().all(SegmentTombstones::is_empty)
                    && lists().all(|list| list.len() <= 1)
                {
                    return false;
                }
                !need_exact_total
                    || beside_largest(
                        lists().map(|list| list.iter().map(|sm| u64::from(sm.meta.df)).sum()),
                    ) >= SPARE_MATCHES
            }));
    run_segments_scored(
        segments,
        tombstones,
        clock,
        filter,
        exclude_stems,
        fetch_limit,
        can_share_thr,
        need_facets,
        need_sort_year,
        prefer_parallel,
        all_hits,
        total_hits,
        merged_facets,
        recorder,
        &|seg_idx, seg, ts, filter_bm, filter_range, start, seg_limit, facet_bm_out| {
            let local_metas: Vec<ScoredMeta>;
            let metas: &[ScoredMeta] = if let Some(e) = &expanded {
                e.segments[seg_idx].first().map_or(&[], Vec::as_slice)
            } else {
                let tids = pattern.tids_in(seg, field_mask, &look);
                if tids.is_empty() {
                    return (Vec::new(), 0);
                }
                local_metas = tids
                    .iter()
                    .map(|&tid| {
                        let m = seg.dict().term_meta(tid);
                        let gidf = idf(n, m.df.max(1));
                        ScoredMeta::with_global_idf(tid, m, gidf)
                    })
                    .collect();
                &local_metas
            };
            if metas.is_empty() {
                return (Vec::new(), 0);
            }
            if use_general {
                search_l1_terms_general(
                    seg,
                    bp,
                    metas,
                    false,
                    field_mask,
                    field_weights,
                    sort_by,
                    filter_bm,
                    filter_range,
                    ts,
                    seg_limit,
                    start,
                    need_exact_total,
                    false,
                    facet_bm_out,
                )
            } else {
                search_l1_metas_scored(
                    seg,
                    bp,
                    metas,
                    false,
                    field_mask,
                    filter_bm,
                    filter_range,
                    ts,
                    seg_limit,
                    start,
                    need_exact_total,
                    false,
                    facet_bm_out,
                )
            }
        },
    );

    if let Some(Expanded { memory_stems, memory_idfs, .. }) =
        expanded.filter(|e| !e.memory_stems.is_empty() && !merged_facets.group_exceeded())
    {
        let l0_limit = merged_facets.cap_limit(fetch_limit);
        let l0_max = merged_facets.max_matches();
        let mut l0_fc = merged_facets.for_memory();
        let (l0_hits, l0_total) = l0.search_terms(
            clock,
            &memory_stems,
            Some(&memory_idfs),
            false,
            field_mask,
            filter,
            l0_exclude,
            field_weights,
            false,
            total_corpus_docs,
            sort_by,
            l0_limit,
            l0_max,
            l0_fc.as_mut(),
            None,
        );
        *total_hits += l0_total;
        if merged_facets.record_candidates(l0_total) {
            all_hits.clear();
        } else {
            all_hits.extend(l0_hits.into_iter().map(|h| in_memory_like_segments(h, custom_sort)));
            if let Some(fc) = l0_fc {
                merged_facets.add_memory(fc, clock);
            }
        }
    }
}

/// Multi-segment + L0 strict AND across multiple infix needles (`*a* *b*` / `*a* AND *b*`),
/// maintaining exact global IDF parity across segments and L0.
#[expect(clippy::too_many_arguments, reason = "multi-segment infix-AND execution helper")]
fn execute_infix_and_multi(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    clock: &Clock,
    l0: &L0Memtable,
    weights: Option<&Weights>,
    bp: BitPacker4x,
    needles: &[String],
    analyzer: Analyzer,
    field_mask: FieldMask,
    filter: &FilterSpec,
    exclude_stems: &[String],
    l0_exclude: L0Exclude<'_>,
    field_weights: Option<FieldWeights>,
    sort_by: SortBy,
    fetch_limit: usize,
    total_corpus_docs: u32,
    need_facets: bool,
    all_hits: &mut Vec<InternalHit>,
    total_hits: &mut u64,
    merged_facets: &mut Gathered<'_>,
    recorder: Option<&Recorder>,
    stems_out: Option<&mut Vec<Searched>>,
) {
    let custom_sort = sort_by != SortBy::Relevance;
    let need_sort_year = matches!(sort_by, SortBy::YearDesc | SortBy::YearAsc);
    let single_clean = segments.len() == 1 && l0.is_empty() && weights.is_none();
    let look = Lookup::new(clock);
    let n = total_corpus_docs.max(1);

    let patterns: Vec<Pattern<'_>> = needles
        .iter()
        .map(|part| Pattern::InfixTerms { parts: std::slice::from_ref(part), analyzer })
        .collect();
    let keep = stems_out.is_some();
    let mut expanded =
        (!single_clean || keep || filter.one_customer().is_some()).then(|| match weights {
            Some(weights) => expand_weighed(
                segments,
                l0,
                look.clock,
                weights,
                &weights.stems.of_pattern,
                true,
                field_mask,
            ),
            None => expand_everywhere(
                segments,
                l0,
                &look,
                &patterns,
                true,
                field_mask,
                n,
                filter.one_customer(),
                keep,
            ),
        });
    if let (Some(out), Some(e)) = (stems_out, &mut expanded) {
        *out = std::mem::take(&mut e.stems);
    }

    run_segments_scored(
        segments,
        tombstones,
        clock,
        filter,
        exclude_stems,
        fetch_limit,
        false,
        need_facets,
        need_sort_year,
        true,
        all_hits,
        total_hits,
        merged_facets,
        recorder,
        &|seg_idx, seg, ts, filter_bm, filter_range, start, seg_limit, facet_bm_out| {
            let local_groups: Vec<Vec<ScoredMeta>>;
            let groups: &[Vec<ScoredMeta>] = if let Some(e) = &expanded {
                &e.segments[seg_idx]
            } else {
                let mut built = Vec::with_capacity(patterns.len());
                for pattern in &patterns {
                    let tids = pattern.tids_in(seg, field_mask, &look);
                    if tids.is_empty() {
                        return (Vec::new(), 0);
                    }
                    built.push(
                        tids.into_iter()
                            .map(|tid| {
                                let m = seg.dict().term_meta(tid);
                                ScoredMeta::with_global_idf(tid, m, idf(n, m.df.max(1)))
                            })
                            .collect(),
                    );
                }
                local_groups = built;
                &local_groups
            };
            if groups.is_empty() {
                return (Vec::new(), 0);
            }
            search_l1_groups_and(
                seg,
                bp,
                groups,
                field_mask,
                field_weights,
                sort_by,
                filter_bm,
                filter_range,
                ts,
                seg_limit,
                start.max_matches(),
                start.bounded_readers(),
                start.ticks,
                facet_bm_out,
            )
        },
    );

    if let Some(Expanded { in_memory, memory_stems, memory_idfs, .. }) =
        expanded.filter(|e| !e.memory_stems.is_empty() && !merged_facets.group_exceeded())
    {
        let l0_limit = merged_facets.cap_limit(fetch_limit);
        let l0_max = merged_facets.max_matches();
        let mut l0_fc = merged_facets.for_memory();
        let (l0_hits, l0_total) = l0.search_synonym_and(
            clock,
            &in_memory,
            &memory_stems,
            Some(&memory_idfs),
            field_mask,
            filter,
            l0_exclude,
            field_weights,
            total_corpus_docs,
            sort_by,
            l0_limit,
            l0_max,
            l0_fc.as_mut(),
            None,
        );
        *total_hits += l0_total;
        if merged_facets.record_candidates(l0_total) {
            all_hits.clear();
        } else {
            all_hits.extend(l0_hits.into_iter().map(|h| in_memory_like_segments(h, custom_sort)));
            if let Some(fc) = l0_fc {
                merged_facets.add_memory(fc, clock);
            }
        }
    }
}

#[cfg(test)]
mod threshold_tests {
    use super::*;

    fn hit(ext_id: u64, score: f32) -> InternalHit {
        InternalHit {
            ext_id,
            score,
            seg_idx: 0,
            internal_doc: ext_id as u32,
            body_pos: None,
            sort_year: 0,
        }
    }

    #[test]
    fn running_threshold_bounds_initial_capacity_and_tracks_kth_score() {
        let empty = RunningThreshold::new(0);
        assert_eq!(empty.heap.capacity(), 0);
        assert_eq!(empty.lower_bound(), 0.0);

        let huge = RunningThreshold::new(10_000_000);
        assert!(
            huge.heap.capacity() <= 4_097,
            "unexpected initial heap capacity: {}",
            huge.heap.capacity()
        );
        assert_eq!(huge.lower_bound(), 0.0);

        let mut rt = RunningThreshold::new(2);
        rt.push_hits(&[hit(1, 3.0)]);
        assert_eq!(rt.lower_bound(), 0.0);
        rt.push_hits(&[hit(2, 5.0), hit(3, 1.0)]);
        assert_eq!(rt.lower_bound(), just_below(3.0));
        rt.push_hits(&[hit(4, 7.0), hit(5, 4.0)]);
        assert_eq!(rt.lower_bound(), just_below(5.0));
    }
}
