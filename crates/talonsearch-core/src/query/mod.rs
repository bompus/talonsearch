mod cursor;
mod expand;
mod filter;
mod phrase;
pub(crate) mod profile;
mod scorers;

pub use filter::build_filter_bitmap;

use self::cursor::{just_below, Cutoff, InternalHit, ScoredDoc, ScoredMeta, SharedBest};
use self::expand::{resolve_fuzzy_tids, resolve_infix_tids, resolve_prefix_tids};
use self::filter::{
    build_excluded_bitmap, compute_facets, merge_into_opt_facets, resolve_filter_cached,
    seg_doc_year,
};
use self::phrase::search_l1_phrase_scored;
use self::profile::Recorder;
use self::scorers::{
    search_l1_groups_and, search_l1_match_all, search_l1_metas_scored, search_l1_synonym_and,
    search_l1_terms_general,
};
use crate::analyzer::{
    highlight_infix_snippet_opts, highlight_phrase_exact_opts, highlight_prefix_snippet_opts,
    highlight_snippet_at_pos_opts, highlight_snippet_opts, lowercase, Analyzer, SnippetOpts,
};
use crate::codec::{bm25f_score_from_qtf, idf, pack_bm25f_tf};
use crate::dict::{TermMeta, TermStringCache};
use crate::doc::{
    DocInput, FacetCounts, FieldMask, FieldWeights, FilterSpec, QueryKind, ScoreExplain, SearchHit,
    SearchRequest, SearchResponse, SortBy, TermExplain, MAX_SEARCH_LIMIT,
};
use crate::memtable::{bm25f_weighted_score, L0Memtable};
use crate::schema::IndexSchema;
use crate::segment::{pack_status_key, CachedFilter, MmapSegment, SegmentTombstones};
use bitpacking::{BitPacker, BitPacker4x};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::sync::Arc;

/// Maintains a running tie-safe lower bound (1 ULP below the `k`-th highest score) incrementally
/// in O(log k) per hit instead of re-selecting over all accumulated hits on every segment.
struct RunningThreshold {
    k: usize,
    heap: std::collections::BinaryHeap<std::cmp::Reverse<u32>>,
}

impl RunningThreshold {
    fn new(k: usize) -> Self {
        Self { k, heap: std::collections::BinaryHeap::with_capacity(k.saturating_add(1)) }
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

/// Minimum number of L1 segments before fanning out segment scoring across Rayon threads.
const PARALLEL_SEG_THRESHOLD: usize = 4;

/// Runs a per-segment scorer either serially (for 1–3 segments, avoiding thread-pool overhead)
/// or in parallel across Rayon threads (for 4+ segments, e.g. multi-million-doc wave indexes),
/// which raise each other's [`Cutoff`] as they go.
#[expect(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "unified serial/parallel multi-segment fan-out helper"
)]
fn run_segments_scored<F>(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    filter: &FilterSpec,
    exclude_stems: &[String],
    fetch_limit: usize,
    can_share_threshold: bool,
    need_facets: bool,
    need_sort_year: bool,
    prefer_parallel: bool,
    all_hits: &mut Vec<InternalHit>,
    total_hits: &mut u64,
    merged_facets: &mut Option<FacetCounts>,
    recorder: Option<&Recorder>,
    score_one: F,
) where
    F: Fn(
            usize,
            &MmapSegment,
            &SegmentTombstones,
            Option<&RoaringBitmap>,
            Option<(u32, u32)>,
            Cutoff<'_>,
            Option<&mut Option<RoaringBitmap>>,
        ) -> (Vec<ScoredDoc>, u64)
        + Sync,
{
    let search_one = |seg_idx: usize,
                      seg: &MmapSegment,
                      ts: &SegmentTombstones,
                      start: Cutoff<'_>|
     -> (Vec<InternalHit>, u64, Option<FacetCounts>) {
        if seg.meta.doc_count == 0 {
            return (Vec::new(), 0, None);
        }
        let resolved = resolve_filter_cached(seg, filter);
        if matches!(resolved, Some(CachedFilter::Empty)) {
            return (Vec::new(), 0, None);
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
            let excl = build_excluded_bitmap(seg, exclude_stems, filter_bm, filter_range);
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
            need_facets.then_some(&mut facet_bm),
        );
        let seg_hits: Vec<InternalHit> = scored
            .into_iter()
            .map(|sd| InternalHit {
                ext_id: seg.external_id(sd.doc_id),
                score: sd.score,
                seg_idx,
                internal_doc: sd.doc_id,
                body_pos: sd.body_pos,
                sort_year: if need_sort_year { seg_doc_year(seg, sd.doc_id) } else { 0 },
            })
            .collect();
        let seg_facets = facet_bm.map(|bm| compute_facets(seg, &bm, filter));
        (seg_hits, seg_total, seg_facets)
    };

    let parallel = prefer_parallel && segments.len() >= PARALLEL_SEG_THRESHOLD;
    if let Some(r) = recorder {
        r.segments_start(parallel);
    }
    let segment_recorder = recorder.map(Recorder::segments);
    let run_one = |seg_idx: usize, seg: &MmapSegment, ts: &SegmentTombstones, start: Cutoff<'_>| {
        let search = || search_one(seg_idx, seg, ts, start);
        match segment_recorder {
            None => search(),
            Some(r) => r.time(seg_idx, seg.meta.doc_count, || {
                let found = search();
                let matched = found.1;
                (found, matched)
            }),
        }
    };

    if parallel {
        let best = SharedBest::new(fetch_limit);
        let per_seg: Vec<(Vec<InternalHit>, u64, Option<FacetCounts>)> = segments
            .par_iter()
            .zip(tombstones.par_iter())
            .enumerate()
            .map(|(seg_idx, (seg, ts))| {
                let live = can_share_threshold.then_some(&best);
                let start = Cutoff { at_start: 0.0, live };
                let (seg_hits, seg_total, seg_facets) = run_one(seg_idx, seg, ts, start);
                if can_share_threshold && fetch_limit > 0 && seg_hits.len() >= fetch_limit {
                    best.raise(seg_hits[fetch_limit - 1].score);
                }
                (seg_hits, seg_total, seg_facets)
            })
            .collect();
        for (mut seg_hits, seg_total, seg_facets) in per_seg {
            *total_hits += seg_total;
            all_hits.append(&mut seg_hits);
            if let Some(fc) = seg_facets {
                merge_into_opt_facets(merged_facets, fc);
            }
        }
        if let Some(r) = recorder {
            r.segments_end();
        }
        return;
    }

    let mut running_thr = RunningThreshold::new(if can_share_threshold { fetch_limit } else { 0 });
    for (seg_idx, (seg, ts)) in segments.iter().zip(tombstones).enumerate() {
        // Just under the last kept score: a doc that equals it can still rank first in its place.
        let at_start = if can_share_threshold { running_thr.lower_bound() } else { 0.0 };
        let (mut seg_hits, seg_total, seg_facets) =
            run_one(seg_idx, seg, ts, Cutoff { at_start, live: None });
        *total_hits += seg_total;
        if can_share_threshold {
            running_thr.push_hits(&seg_hits);
        }
        all_hits.append(&mut seg_hits);
        if let Some(fc) = seg_facets {
            merge_into_opt_facets(merged_facets, fc);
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
            let found = seg.dict.lookup_term(st);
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

pub fn execute_search_multi(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    schema: &IndexSchema,
    req: &SearchRequest,
    keys: bool,
) -> SearchResponse {
    execute_search_multi_inner(segments, tombstones, l0, schema, req, keys, false)
}

/// Like `execute_search_multi`, without clamping `limit`/`offset` to `MAX_SEARCH_LIMIT`/
/// `MAX_SEARCH_OFFSET` (for embedded SQLite cursor scans / aggregations).
pub fn execute_search_multi_unclamped(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    schema: &IndexSchema,
    req: &SearchRequest,
    keys: bool,
) -> SearchResponse {
    execute_search_multi_inner(segments, tombstones, l0, schema, req, keys, true)
}

fn execute_search_multi_inner(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    schema: &IndexSchema,
    req: &SearchRequest,
    keys: bool,
    unclamped: bool,
) -> SearchResponse {
    let recorder = req.profile.then(Recorder::new);
    if segments.is_empty() {
        let profile = recorder.map(|r| Box::new(r.finish(l0.len())));
        return SearchResponse { hits: Vec::new(), total_hits: 0, facets: None, profile };
    }
    let limit = if unclamped { req.limit.max(1) } else { req.effective_limit() };
    let offset = if unclamped { req.offset } else { req.effective_offset() };
    let fetch_limit = limit.saturating_add(offset);
    let l0_empty = l0.is_empty();
    let single_clean = segments.len() == 1 && l0_empty;
    let need_sort_year = matches!(req.sort_by, SortBy::YearDesc | SortBy::YearAsc);
    let custom_sort = req.sort_by != SortBy::Relevance;

    // Zero-allocation fast path for the hottest query shape: 1 segment, empty L0, 1 term, no
    // synonyms/highlights/docs/string IDs/offset/exclusions/field_weights/custom-sort/explain/profile (Q1/Q2/Q6/Q7).
    if single_clean
        && !req.include_docs
        && !keys
        && offset == 0
        && schema.synonyms.is_empty()
        && req.exclude_terms.is_empty()
        && req.field_weights.is_none()
        && !custom_sort
        && !req.explain
        && recorder.is_none()
    {
        if let QueryKind::Terms { terms, require_all, field_mask, highlight_body: false } =
            &req.query
        {
            if terms.len() == 1 && matches!(field_mask, FieldMask::All | FieldMask::TitleAndCode) {
                return execute_single_term_fast(
                    &segments[0],
                    &tombstones[0],
                    schema,
                    req,
                    terms[0].as_str(),
                    *require_all,
                    *field_mask,
                    limit,
                );
            }
        }
    }

    let total_corpus_docs = segments
        .iter()
        .zip(tombstones)
        .map(|(s, ts)| s.meta.doc_count.saturating_sub(ts.len() as u32))
        .sum::<u32>()
        .saturating_add(l0.len() as u32)
        .max(1);

    let bp = BitPacker4x::new();
    let analyzer = Analyzer::new(schema.stemmer);
    let exclude_stems: Vec<String> = if req.exclude_terms.is_empty() {
        Vec::new()
    } else {
        req.exclude_terms.iter().map(|t| analyzer.stem_owned(t)).collect()
    };
    let room = fetch_limit.min(MAX_SEARCH_LIMIT) * segments.len().min(4);
    let mut all_hits: Vec<InternalHit> = Vec::with_capacity(room);
    let mut total_hits = 0u64;
    let mut merged_facets: Option<FacetCounts> = None;

    let (highlight_stems, highlight_mode, want_highlight) = match &req.query {
        QueryKind::Terms { terms, require_all, field_mask, highlight_body } => {
            let mut groups: Vec<Vec<String>> = Vec::with_capacity(terms.len());
            let mut flat_stems: Vec<String> = Vec::with_capacity(terms.len());
            let mut has_syn = false;
            for t in terms {
                let lower = lowercase(t);
                if schema.synonyms.is_empty() {
                    let st = analyzer.stem_lower(&lower).into_owned();
                    if !flat_stems.contains(&st) {
                        flat_stems.push(st.clone());
                    }
                    groups.push(vec![st]);
                } else {
                    let expanded = schema.expand_synonyms(&lower);
                    if expanded.len() > 1 {
                        has_syn = true;
                    }
                    let mut g = Vec::with_capacity(expanded.len());
                    for e in expanded {
                        let st = analyzer.stem_lower(&e).into_owned();
                        if !g.contains(&st) {
                            g.push(st.clone());
                        }
                        if !flat_stems.contains(&st) {
                            flat_stems.push(st);
                        }
                    }
                    groups.push(g);
                }
            }
            let (global_idfs, cached_seg_metas, total_df) = if single_clean {
                (Vec::new(), Vec::new(), 0u64)
            } else {
                lookup_terms_across_segments(segments, l0, total_corpus_docs, &flat_stems)
            };

            let use_general = req.field_weights.is_some()
                || custom_sort
                || matches!(field_mask, FieldMask::Title | FieldMask::Code | FieldMask::Body);
            let single_unfiltered_all = flat_stems.len() == 1
                && *field_mask == FieldMask::All
                && req.filter.is_empty()
                && exclude_stems.is_empty()
                && !req.need_facets
                && !custom_sort
                && !use_general;
            let can_share_thr = (!req.need_exact_total || single_unfiltered_all)
                && !req.need_facets
                && !custom_sort;
            let non_trivial_work =
                total_df >= 4_096 || req.need_facets || !req.filter.is_empty() || use_general;
            // For unfiltered single-term queries (`Q1`/`Q2`), segment 0 saturates `seed_kth_score`
            // on the first pass so remaining segments skip in O(1) (~10 ns each) serially without
            // paying Rayon wakeup latency.
            let prefer_parallel = !single_unfiltered_all
                && non_trivial_work
                && (segments.len() >= 8
                    || (segments.len() >= PARALLEL_SEG_THRESHOLD
                        && (req.need_facets
                            || (req.need_exact_total
                                && (flat_stems.len() >= 2 || !req.filter.is_empty()))
                            || (*require_all && flat_stems.len() >= 2)
                            || !req.filter.is_empty()
                            || use_general)));
            run_segments_scored(
                segments,
                tombstones,
                &req.filter,
                &exclude_stems,
                fetch_limit,
                can_share_thr,
                req.need_facets,
                need_sort_year,
                prefer_parallel,
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
                recorder.as_ref(),
                |seg_idx, seg, ts, filter_bm, filter_range, start, facet_bm_out| {
                    if *require_all && has_syn && groups.len() >= 2 {
                        let local_idfs: Vec<f32>;
                        let idfs = if single_clean {
                            local_idfs = flat_stems
                                .iter()
                                .map(|st| {
                                    let df = seg.dict.lookup_term(st).map_or(1, |(_, m)| m.df);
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
                            &groups,
                            &flat_stems,
                            idfs,
                            *field_mask,
                            req.field_weights,
                            req.sort_by,
                            filter_bm,
                            filter_range,
                            ts,
                            fetch_limit,
                            facet_bm_out,
                        )
                    } else {
                        let mut metas = Vec::with_capacity(flat_stems.len());
                        for (idx, st) in flat_stems.iter().enumerate() {
                            let found = if single_clean {
                                seg.dict.lookup_term(st)
                            } else {
                                cached_seg_metas[seg_idx][idx]
                            };
                            if let Some((tid, m)) = found {
                                let sm = if single_clean {
                                    ScoredMeta::local(tid, m, seg.meta.doc_count)
                                } else {
                                    ScoredMeta::with_global_idf(tid, m, global_idfs[idx])
                                };
                                metas.push(sm);
                            } else if *require_all && !has_syn {
                                metas.clear();
                                break;
                            }
                        }
                        // The bonus is for docs with every word, so a segment without one of them
                        // has none.
                        let bonus = req.enable_proximity_boost
                            && !has_syn
                            && metas.len() == flat_stems.len();
                        if metas.is_empty() {
                            (Vec::new(), 0)
                        } else if use_general {
                            search_l1_terms_general(
                                seg,
                                bp,
                                &metas,
                                *require_all && !has_syn,
                                *field_mask,
                                req.field_weights,
                                req.sort_by,
                                filter_bm,
                                filter_range,
                                ts,
                                fetch_limit,
                                start,
                                req.need_exact_total,
                                bonus,
                                facet_bm_out,
                            )
                        } else {
                            search_l1_metas_scored(
                                seg,
                                bp,
                                &metas,
                                *require_all && !has_syn,
                                *field_mask,
                                filter_bm,
                                filter_range,
                                ts,
                                fetch_limit,
                                start,
                                req.need_exact_total,
                                bonus,
                                facet_bm_out,
                            )
                        }
                    }
                },
            );

            if !l0_empty && !flat_stems.is_empty() {
                let mut l0_fc = req.need_facets.then(FacetCounts::default);
                let l0_lim = if custom_sort { usize::MAX } else { fetch_limit };
                let (l0_hits, l0_total) = if *require_all && has_syn && groups.len() >= 2 {
                    l0.search_synonym_and(
                        &groups,
                        &flat_stems,
                        Some(&global_idfs),
                        *field_mask,
                        &req.filter,
                        &exclude_stems,
                        req.field_weights,
                        total_corpus_docs,
                        l0_lim,
                        l0_fc.as_mut(),
                    )
                } else {
                    l0.search_terms(
                        &flat_stems,
                        Some(&global_idfs),
                        *require_all && !has_syn,
                        *field_mask,
                        &req.filter,
                        &exclude_stems,
                        req.field_weights,
                        req.enable_proximity_boost && !has_syn,
                        total_corpus_docs,
                        l0_lim,
                        l0_fc.as_mut(),
                    )
                };
                total_hits += l0_total;
                all_hits.extend(l0_hits.into_iter().map(InternalHit::in_memory));
                if let Some(fc) = l0_fc {
                    merge_into_opt_facets(&mut merged_facets, fc);
                }
            }
            (flat_stems, HighlightMode::Terms, *highlight_body)
        }

        QueryKind::Phrase { terms, slop, field_mask, highlight_body } => {
            let stems: Vec<String> = terms.iter().map(|t| analyzer.stem_owned(t)).collect();
            let (global_idfs, cached_seg_metas) = if single_clean || stems.is_empty() {
                (None, Vec::new())
            } else {
                let (idfs, per_seg, _) =
                    lookup_terms_across_segments(segments, l0, total_corpus_docs, &stems);
                (Some(idfs), per_seg)
            };

            if !stems.is_empty() {
                // A high cutoff can end the search after the titles, without a place in the body for
                // the snippet. Only an exact phrase can be found again there.
                let can_share_thr = !req.need_exact_total
                    && !req.need_facets
                    && !custom_sort
                    && req.field_weights.is_none()
                    && (*slop == 0 || !*highlight_body);
                run_segments_scored(
                    segments,
                    tombstones,
                    &req.filter,
                    &exclude_stems,
                    fetch_limit,
                    can_share_thr,
                    req.need_facets,
                    need_sort_year,
                    true,
                    &mut all_hits,
                    &mut total_hits,
                    &mut merged_facets,
                    recorder.as_ref(),
                    |seg_idx, seg, ts, filter_bm, filter_range, start, facet_bm_out| {
                        let cm = (!single_clean).then(|| cached_seg_metas[seg_idx].as_slice());
                        search_l1_phrase_scored(
                            seg,
                            bp,
                            &stems,
                            cm,
                            *slop,
                            *field_mask,
                            req.field_weights,
                            req.sort_by,
                            global_idfs.as_deref(),
                            filter_bm,
                            filter_range,
                            ts,
                            fetch_limit,
                            start,
                            req.need_exact_total,
                            facet_bm_out,
                        )
                    },
                );

                if !l0_empty {
                    let mut l0_fc = req.need_facets.then(FacetCounts::default);
                    let l0_lim = if custom_sort { usize::MAX } else { fetch_limit };
                    let (l0_hits, l0_total) = l0.search_phrase(
                        &stems,
                        *slop,
                        *field_mask,
                        req.field_weights,
                        global_idfs.as_deref(),
                        &req.filter,
                        &exclude_stems,
                        total_corpus_docs,
                        l0_lim,
                        l0_fc.as_mut(),
                    );
                    total_hits += l0_total;
                    all_hits.extend(l0_hits.into_iter().map(InternalHit::in_memory));
                    if let Some(fc) = l0_fc {
                        merge_into_opt_facets(&mut merged_facets, fc);
                    }
                }
            }
            (stems, HighlightMode::Phrase, *highlight_body)
        }

        QueryKind::Prefix { prefix, field_mask, highlight_body } => {
            let lower = lowercase(prefix);
            execute_expanded_multi(
                segments,
                tombstones,
                l0,
                bp,
                *field_mask,
                &req.filter,
                &exclude_stems,
                req.field_weights,
                req.sort_by,
                fetch_limit,
                total_corpus_docs,
                req.need_exact_total,
                req.need_facets,
                |seg| resolve_prefix_tids(seg, &lower, *field_mask),
                |l0_ref, out| l0_ref.collect_prefix_stems(&lower, *field_mask, out),
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
                recorder.as_ref(),
            );
            (vec![lower], HighlightMode::Prefix, *highlight_body)
        }

        QueryKind::Infix { needle, field_mask, highlight_body } => {
            let lower = lowercase(needle);
            execute_expanded_multi(
                segments,
                tombstones,
                l0,
                bp,
                *field_mask,
                &req.filter,
                &exclude_stems,
                req.field_weights,
                req.sort_by,
                fetch_limit,
                total_corpus_docs,
                req.need_exact_total,
                req.need_facets,
                |seg| resolve_infix_tids(seg, &lower, *field_mask),
                |l0_ref, out| l0_ref.collect_infix_stems(&lower, *field_mask, out),
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
                recorder.as_ref(),
            );
            (vec![lower], HighlightMode::Infix, *highlight_body)
        }

        QueryKind::InfixTerms { needles, require_all, field_mask, highlight_body } => {
            // Asking for the same substring twice asks for nothing more.
            let mut seen = FxHashSet::default();
            let lowered: Vec<String> =
                needles.iter().map(|n| lowercase(n)).filter(|n| seen.insert(n.clone())).collect();
            if !lowered.is_empty() && (!*require_all || lowered.iter().all(|n| n.len() >= 2)) {
                if !*require_all || lowered.len() == 1 {
                    execute_expanded_multi(
                        segments,
                        tombstones,
                        l0,
                        bp,
                        *field_mask,
                        &req.filter,
                        &exclude_stems,
                        req.field_weights,
                        req.sort_by,
                        fetch_limit,
                        total_corpus_docs,
                        req.need_exact_total,
                        req.need_facets,
                        |seg| {
                            let mut tids = Vec::new();
                            for n in &lowered {
                                tids.extend(resolve_infix_tids(seg, n, *field_mask));
                            }
                            tids.sort_unstable();
                            tids.dedup();
                            tids
                        },
                        |l0_ref, out| {
                            for n in &lowered {
                                l0_ref.collect_infix_stems(n, *field_mask, out);
                            }
                        },
                        &mut all_hits,
                        &mut total_hits,
                        &mut merged_facets,
                        recorder.as_ref(),
                    );
                } else {
                    execute_infix_and_multi(
                        segments,
                        tombstones,
                        l0,
                        bp,
                        &lowered,
                        *field_mask,
                        &req.filter,
                        &exclude_stems,
                        req.field_weights,
                        req.sort_by,
                        fetch_limit,
                        total_corpus_docs,
                        req.need_facets,
                        &mut all_hits,
                        &mut total_hits,
                        &mut merged_facets,
                        recorder.as_ref(),
                    );
                }
            }
            (lowered, HighlightMode::Infix, *highlight_body)
        }

        QueryKind::Fuzzy { term, max_dist, field_mask } => {
            let lower = lowercase(term);
            execute_expanded_multi(
                segments,
                tombstones,
                l0,
                bp,
                *field_mask,
                &req.filter,
                &exclude_stems,
                req.field_weights,
                req.sort_by,
                fetch_limit,
                total_corpus_docs,
                req.need_exact_total,
                req.need_facets,
                |seg| resolve_fuzzy_tids(seg, analyzer, &lower, *max_dist, *field_mask),
                |l0_ref, out| {
                    out.insert(analyzer.stem_lower(&lower).into_owned());
                    l0_ref.collect_fuzzy_stems(&lower, *max_dist, *field_mask, out);
                },
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
                recorder.as_ref(),
            );
            (Vec::new(), HighlightMode::Terms, false)
        }

        QueryKind::MatchAll => {
            run_segments_scored(
                segments,
                tombstones,
                &req.filter,
                &exclude_stems,
                fetch_limit,
                false,
                req.need_facets,
                need_sort_year,
                segments.len() >= PARALLEL_SEG_THRESHOLD,
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
                recorder.as_ref(),
                |_seg_idx, seg, ts, filter_bm, filter_range, _thr, facet_bm_out| {
                    search_l1_match_all(
                        seg,
                        req.sort_by,
                        filter_bm,
                        filter_range,
                        ts,
                        fetch_limit,
                        facet_bm_out,
                    )
                },
            );
            if !l0_empty {
                let mut l0_fc = req.need_facets.then(FacetCounts::default);
                let (l0_hits, l0_total) = l0.search_match_all(
                    &req.filter,
                    &exclude_stems,
                    req.sort_by,
                    fetch_limit,
                    l0_fc.as_mut(),
                );
                total_hits += l0_total;
                all_hits.extend(l0_hits.into_iter().map(InternalHit::in_memory));
                if let Some(fc) = l0_fc {
                    merge_into_opt_facets(&mut merged_facets, fc);
                }
            }
            (Vec::new(), HighlightMode::Terms, false)
        }
    };

    if let Some(r) = &recorder {
        r.matching_end();
    }

    let effective_sort =
        if matches!(req.query, QueryKind::MatchAll) && req.sort_by == SortBy::Relevance {
            SortBy::IdAsc
        } else {
            req.sort_by
        };
    if !single_clean || custom_sort {
        match effective_sort {
            SortBy::Relevance => {
                // Sort descending by score; if equal-score hits span multiple segments/L0, break
                // ties by the exact canonical clustering key `(tenant_id, status_key, year_rev, id)`
                // so multi-segment / L0 / pagination order matches single-segment internal order 100%.
                all_hits.sort_by(|a, b| {
                    b.score
                        .total_cmp(&a.score)
                        .then_with(|| a.seg_idx.cmp(&b.seg_idx))
                        .then_with(|| a.internal_doc.cmp(&b.internal_doc))
                        .then_with(|| a.ext_id.cmp(&b.ext_id))
                });
                // Everything that ties with the last result of the page can take its place.
                let mut check_len = all_hits.len().min(fetch_limit);
                while (1..all_hits.len()).contains(&check_len)
                    && all_hits[check_len].score.to_bits()
                        == all_hits[check_len - 1].score.to_bits()
                {
                    check_len += 1;
                }
                // Docs of one segment are stored in canonical order. Live docs are not.
                let unordered =
                    |w: &[InternalHit]| w[0].seg_idx != w[1].seg_idx || w[0].seg_idx == usize::MAX;
                let has_cross_seg_tie = all_hits[..check_len]
                    .windows(2)
                    .any(|w| w[0].score.to_bits() == w[1].score.to_bits() && unordered(w));
                if has_cross_seg_tie {
                    let cluster_key = |h: &InternalHit| -> (u32, u64, u32, u64) {
                        let doc_opt = if h.seg_idx == usize::MAX {
                            l0.doc_at(h.internal_doc)
                        } else {
                            segments[h.seg_idx].get_doc_by_internal_id(h.internal_doc)
                        };
                        match doc_opt {
                            Some(d) => {
                                (d.tenant_id, pack_status_key(&d.status), u32::MAX - d.year, d.id)
                            }
                            None => (u32::MAX, u64::MAX, u32::MAX, h.ext_id),
                        }
                    };
                    let mut i = 0usize;
                    while i < all_hits.len() && i < fetch_limit {
                        let bits = all_hits[i].score.to_bits();
                        let mut j = i + 1;
                        while j < all_hits.len() && all_hits[j].score.to_bits() == bits {
                            j += 1;
                        }
                        if all_hits[i..j].windows(2).any(unordered) {
                            // Each L1 segment's contiguous run is already sorted by canonical
                            // cluster key (internal_doc order). K-way merge only the `need`
                            // winners inside `fetch_limit`, decoding at most `runs + need - 1`
                            // docs instead of all `j - i` tied candidates.
                            let need = (fetch_limit - i).min(j - i);
                            let mut runs: Vec<Vec<InternalHit>> = Vec::new();
                            let mut pos = i;
                            while pos < j {
                                let sidx = all_hits[pos].seg_idx;
                                let start = pos;
                                while pos < j && all_hits[pos].seg_idx == sidx {
                                    pos += 1;
                                }
                                let mut run: Vec<InternalHit> = all_hits[start..pos]
                                    .iter()
                                    .map(|h| InternalHit { ..*h })
                                    .collect();
                                if sidx == usize::MAX && run.len() > 1 {
                                    let mut keyed: Vec<((u32, u64, u32, u64), usize)> = run
                                        .iter()
                                        .enumerate()
                                        .map(|(ri, h)| (cluster_key(h), ri))
                                        .collect();
                                    keyed.sort_unstable_by_key(|&(k, _)| k);
                                    let mut slots: Vec<Option<InternalHit>> =
                                        run.into_iter().map(Some).collect();
                                    run = keyed
                                        .into_iter()
                                        .map(|(_, ri)| slots[ri].take().unwrap())
                                        .collect();
                                }
                                runs.push(run);
                            }
                            let mut heads = Vec::with_capacity(runs.len());
                            for (ri, run) in runs.iter().enumerate() {
                                heads.push((cluster_key(&run[0]), ri, 0usize));
                            }
                            let mut written = 0usize;
                            while written < need && !heads.is_empty() {
                                let best_hi =
                                    (0..heads.len()).min_by_key(|&hi| heads[hi].0).unwrap();
                                let (_, ri, off) = heads[best_hi];
                                all_hits[i + written] = InternalHit { ..runs[ri][off] };
                                written += 1;
                                let next_off = off + 1;
                                if next_off < runs[ri].len() && written < need {
                                    heads[best_hi] =
                                        (cluster_key(&runs[ri][next_off]), ri, next_off);
                                } else {
                                    heads.swap_remove(best_hi);
                                }
                            }
                        }
                        i = j;
                    }
                }
            }
            SortBy::YearDesc => {
                all_hits.sort_by(|a, b| {
                    b.sort_year.cmp(&a.sort_year).then_with(|| a.ext_id.cmp(&b.ext_id))
                });
            }
            SortBy::YearAsc => {
                all_hits.sort_by(|a, b| {
                    a.sort_year.cmp(&b.sort_year).then_with(|| a.ext_id.cmp(&b.ext_id))
                });
            }
            SortBy::IdAsc => {
                all_hits.sort_by_key(|a| a.ext_id);
            }
            SortBy::IdDesc => {
                all_hits.sort_by_key(|a| std::cmp::Reverse(a.ext_id));
            }
        }
    }
    if !l0_empty && all_hits.len() > 1 {
        let mut seen = FxHashSet::default();
        all_hits.retain(|h| seen.insert(h.ext_id));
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
    let mut hits: Vec<SearchHit> = page
        .iter()
        .map(|h| SearchHit {
            id: h.ext_id,
            key: None,
            score: h.score,
            snippet: None,
            doc: None,
            explanation: None,
        })
        .collect();

    let snip_opts = SnippetOpts {
        pre: req.highlight_pre.as_deref().unwrap_or("<mark>"),
        post: req.highlight_post.as_deref().unwrap_or("</mark>"),
        max_chars: req.snippet_chars.unwrap_or(180),
    };

    // Deferred post-merge highlighting, doc hydration & explanation: touches ONLY the final
    // `<= limit` hits using cache-sorted serial decode to maximize per-thread Zstd block reuse.
    if (want_highlight || req.include_docs || req.explain || keys) && !page.is_empty() {
        let explain_idfs: Vec<(String, f32)> = if req.explain && !highlight_stems.is_empty() {
            let (idfs, _, _) =
                lookup_terms_across_segments(segments, l0, total_corpus_docs, &highlight_stems);
            highlight_stems.iter().cloned().zip(idfs).collect()
        } else {
            Vec::new()
        };
        let [l0_avg_t, l0_avg_c, l0_avg_b] = l0.avgdl();
        let hydrate_one =
            |h: &InternalHit| -> (Option<String>, Option<DocInput>, Option<ScoreExplain>) {
                let mut snippet = None;
                let mut doc_out = None;
                let mut explain_out = None;
                let include_doc = req.include_docs && req.only_doc.is_none_or(|id| id == h.ext_id);
                if h.seg_idx == usize::MAX {
                    let needed = want_highlight || include_doc || req.explain;
                    if let Some(doc) = needed.then(|| l0.doc_at(h.internal_doc)).flatten() {
                        if want_highlight && !highlight_stems.is_empty() {
                            snippet = Some(render_snippet_fields(
                                &doc.title,
                                &doc.code,
                                &doc.body,
                                h.body_pos,
                                &highlight_stems,
                                highlight_mode,
                                schema.stemmer,
                                snip_opts,
                            ));
                        }
                        if req.explain {
                            explain_out = Some(build_hit_explanation(
                                &doc,
                                h.score,
                                &explain_idfs,
                                schema,
                                req.field_weights,
                                (l0_avg_t, l0_avg_c, l0_avg_b),
                                analyzer,
                            ));
                        }
                        if include_doc {
                            doc_out = Some(doc);
                        }
                    }
                } else {
                    let seg = &segments[h.seg_idx];
                    if include_doc || req.explain {
                        if let Some(doc) = seg.get_doc_by_internal_id(h.internal_doc) {
                            if want_highlight && !highlight_stems.is_empty() {
                                snippet = Some(render_snippet_fields(
                                    &doc.title,
                                    &doc.code,
                                    &doc.body,
                                    h.body_pos,
                                    &highlight_stems,
                                    highlight_mode,
                                    schema.stemmer,
                                    snip_opts,
                                ));
                            }
                            if req.explain {
                                explain_out = Some(build_hit_explanation(
                                    &doc,
                                    h.score,
                                    &explain_idfs,
                                    schema,
                                    req.field_weights,
                                    (
                                        seg.meta.avgdl_title,
                                        seg.meta.avgdl_code,
                                        seg.meta.avgdl_body,
                                    ),
                                    analyzer,
                                ));
                            }
                            if include_doc {
                                doc_out = Some(doc);
                            }
                        }
                    } else if want_highlight && !highlight_stems.is_empty() {
                        snippet = seg.fetch_stored_snippet_with(
                            h.internal_doc,
                            |body| {
                                render_snippet_body_opt(
                                    body,
                                    h.body_pos,
                                    &highlight_stems,
                                    highlight_mode,
                                    schema.stemmer,
                                    snip_opts,
                                )
                            },
                            |title, code, body| {
                                render_snippet_fallback(
                                    title,
                                    code,
                                    body,
                                    &highlight_stems,
                                    highlight_mode,
                                    schema.stemmer,
                                    snip_opts,
                                )
                            },
                        );
                    }
                }
                (snippet, doc_out, explain_out)
            };

        let mut order: Vec<usize> = match req.only_doc {
            Some(id) if !want_highlight && !req.explain && !keys => {
                page.iter().position(|h| h.ext_id == id).into_iter().collect()
            }
            _ => (0..page.len()).collect(),
        };
        order.sort_unstable_by_key(|&i| (page[i].seg_idx, page[i].internal_doc));
        for i in order {
            let (sn, doc_out, exp) = hydrate_one(&page[i]);
            if keys {
                let InternalHit { seg_idx, internal_doc, .. } = page[i];
                hits[i].key = match &doc_out {
                    Some(d) => Some(d.key.clone()),
                    None if seg_idx == usize::MAX => l0.key_at(internal_doc),
                    None => segments[seg_idx].key_by_internal_id(internal_doc),
                };
            }
            hits[i].snippet = sn;
            hits[i].doc = doc_out;
            hits[i].explanation = exp;
        }
        if keys {
            hits.retain(|h| h.key.is_some());
        }
    }

    let facets = if req.need_facets { Some(merged_facets.unwrap_or_default()) } else { None };
    let profile = recorder.map(|r| Box::new(r.finish(l0.len())));
    SearchResponse { hits, total_hits, facets, profile }
}

fn build_hit_explanation(
    doc: &DocInput,
    total_score: f32,
    term_idfs: &[(String, f32)],
    schema: &IndexSchema,
    field_weights: Option<FieldWeights>,
    (avgdl_title, avgdl_code, avgdl_body): (f32, f32, f32),
    analyzer: Analyzer,
) -> ScoreExplain {
    let mut counts: Vec<(u32, u32, u32)> = vec![(0, 0, 0); term_idfs.len()];
    let mut field_lens = [0u16; 3];
    let mut matched_t = false;
    let mut matched_c = false;
    let mut matched_b = false;
    for (field_idx, text) in [&doc.title, &doc.code, &doc.body].into_iter().enumerate() {
        analyzer.tokenize_for_each(text, |_surf, stem, _pos| {
            field_lens[field_idx] = field_lens[field_idx].saturating_add(1);
            for (ti, (qst, _)) in term_idfs.iter().enumerate() {
                if stem == qst {
                    match field_idx {
                        0 => {
                            counts[ti].0 += 1;
                            matched_t = true;
                        }
                        1 => {
                            counts[ti].1 += 1;
                            matched_c = true;
                        }
                        _ => {
                            counts[ti].2 += 1;
                            matched_b = true;
                        }
                    }
                }
            }
        });
    }
    let mut terms = Vec::with_capacity(term_idfs.len());
    let mut base_score = 0.0f32;
    for ((term, term_idf), (tf_t, tf_c, tf_b)) in term_idfs.iter().zip(counts) {
        let sc = if let Some(custom_fw) = field_weights {
            bm25f_weighted_score(*term_idf, tf_t, tf_c, tf_b, custom_fw.sanitized())
        } else if tf_t > 0 || tf_c > 0 || tf_b > 0 {
            let qtf = pack_bm25f_tf(
                schema,
                tf_t,
                tf_c,
                tf_b,
                f32::from(field_lens[0]),
                f32::from(field_lens[1]),
                f32::from(field_lens[2]),
                avgdl_title,
                avgdl_code,
                avgdl_body,
            );
            bm25f_score_from_qtf(*term_idf, qtf)
        } else {
            0.0
        };
        base_score += sc;
        terms.push(TermExplain {
            term: term.clone(),
            idf: *term_idf,
            tf_title: tf_t,
            tf_code: tf_c,
            tf_body: tf_b,
            score: sc,
        });
    }
    let mut matched_fields = Vec::with_capacity(3);
    if matched_t {
        matched_fields.push("title".to_owned());
    }
    if matched_c {
        matched_fields.push("code".to_owned());
    }
    if matched_b {
        matched_fields.push("body".to_owned());
    }
    let boost = (total_score - base_score).max(0.0);
    ScoreExplain {
        total_score,
        base_score,
        proximity_or_phrase_boost: boost,
        matched_fields,
        terms,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HighlightMode {
    Terms,
    Phrase,
    Prefix,
    Infix,
}

#[inline]
fn render_snippet_body_opt(
    body: &str,
    body_pos: Option<u32>,
    stems: &[String],
    mode: HighlightMode,
    stemmer: crate::schema::StemmerMode,
    opts: SnippetOpts<'_>,
) -> Option<String> {
    match mode {
        HighlightMode::Phrase => {
            // Phrase queries carry exact `body_pos` whenever decoded from full positions. When `None`
            // (e.g. Pass-1 title-only index hit or title/code-only match), verify exact phrase in
            // `body` via first-byte-filtered scan before falling back to `title`/`code`.
            body_pos
                .and_then(|pos| highlight_snippet_at_pos_opts(body, pos, stems.len(), opts))
                .or_else(|| highlight_phrase_exact_opts(body, stems, stemmer, opts))
        }
        HighlightMode::Prefix => {
            stems.first().and_then(|pfx| highlight_prefix_snippet_opts(body, pfx, opts))
        }
        HighlightMode::Infix => highlight_infix_snippet_opts(body, stems, opts),
        HighlightMode::Terms => highlight_snippet_opts(body, stems, false, stemmer, opts),
    }
}

#[inline]
fn render_snippet_fallback(
    title: &str,
    code: &str,
    body: &str,
    stems: &[String],
    mode: HighlightMode,
    stemmer: crate::schema::StemmerMode,
    opts: SnippetOpts<'_>,
) -> String {
    match mode {
        HighlightMode::Prefix => {
            if let Some(pfx) = stems.first() {
                if let Some(s) = highlight_prefix_snippet_opts(title, pfx, opts) {
                    return s;
                }
                if let Some(s) = highlight_prefix_snippet_opts(code, pfx, opts) {
                    return s;
                }
            }
        }
        HighlightMode::Infix => {
            if let Some(s) = highlight_infix_snippet_opts(title, stems, opts) {
                return s;
            }
            if let Some(s) = highlight_infix_snippet_opts(code, stems, opts) {
                return s;
            }
        }
        HighlightMode::Phrase | HighlightMode::Terms => {
            let is_phrase = mode == HighlightMode::Phrase;
            if let Some(s) = highlight_snippet_opts(title, stems, is_phrase, stemmer, opts) {
                return s;
            }
            if let Some(s) = highlight_snippet_opts(code, stems, is_phrase, stemmer, opts) {
                return s;
            }
            if is_phrase {
                if let Some(s) = highlight_snippet_opts(body, stems, true, stemmer, opts) {
                    return s;
                }
            }
        }
    }
    let src = if body.is_empty() { title } else { body };
    src.chars().take(opts.max_chars.clamp(24, 4096)).collect()
}

#[inline]
#[expect(clippy::too_many_arguments, reason = "snippet helper takes doc fields and options")]
fn render_snippet_fields(
    title: &str,
    code: &str,
    body: &str,
    body_pos: Option<u32>,
    stems: &[String],
    mode: HighlightMode,
    stemmer: crate::schema::StemmerMode,
    opts: SnippetOpts<'_>,
) -> String {
    render_snippet_body_opt(body, body_pos, stems, mode, stemmer, opts)
        .unwrap_or_else(|| render_snippet_fallback(title, code, body, stems, mode, stemmer, opts))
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
) -> SearchResponse {
    let bp = BitPacker4x::new();
    let analyzer = Analyzer::new(schema.stemmer);
    let resolved = resolve_filter_cached(seg, &req.filter);
    if matches!(resolved, Some(CachedFilter::Empty)) || seg.meta.doc_count == 0 {
        return SearchResponse {
            hits: Vec::new(),
            total_hits: 0,
            facets: req.need_facets.then(FacetCounts::default),
            profile: None,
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
        analyzer.with_stem_lower(&lower, |stem| seg.dict.lookup_term(stem))
    {
        let sm = ScoredMeta::local(tid, meta, seg.meta.doc_count);
        let (scored, total) = search_l1_metas_scored(
            seg,
            bp,
            &[sm],
            require_all,
            field_mask,
            filter_bm,
            filter_range,
            active_ts,
            limit,
            Cutoff::NONE,
            req.need_exact_total,
            false,
            req.need_facets.then_some(&mut matched_bitmap_for_facets),
        );
        let hits = scored
            .into_iter()
            .map(|sd| SearchHit {
                id: seg.external_id(sd.doc_id),
                key: None,
                score: sd.score,
                snippet: None,
                doc: None,
                explanation: None,
            })
            .collect();
        (hits, total)
    } else {
        (Vec::new(), 0)
    };

    let facets = if req.need_facets {
        Some(
            matched_bitmap_for_facets
                .map_or_else(FacetCounts::default, |bm| compute_facets(seg, &bm, &req.filter)),
        )
    } else {
        None
    };
    SearchResponse { hits, total_hits, facets, profile: None }
}

#[expect(clippy::too_many_arguments, reason = "shared multi-segment Prefix/Infix/Fuzzy helper")]
fn execute_expanded_multi<FSeg, FL0>(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    bp: BitPacker4x,
    field_mask: FieldMask,
    filter: &FilterSpec,
    exclude_stems: &[String],
    field_weights: Option<FieldWeights>,
    sort_by: SortBy,
    fetch_limit: usize,
    total_corpus_docs: u32,
    need_exact_total: bool,
    need_facets: bool,
    resolve_seg_tids: FSeg,
    collect_l0_stems: FL0,
    all_hits: &mut Vec<InternalHit>,
    total_hits: &mut u64,
    merged_facets: &mut Option<FacetCounts>,
    recorder: Option<&Recorder>,
) where
    FSeg: Fn(&MmapSegment) -> Vec<u32> + Sync,
    FL0: Fn(&L0Memtable, &mut FxHashSet<String>),
{
    let custom_sort = sort_by != SortBy::Relevance;
    let need_sort_year = matches!(sort_by, SortBy::YearDesc | SortBy::YearAsc);
    let use_general = field_weights.is_some()
        || custom_sort
        || matches!(field_mask, FieldMask::Title | FieldMask::Code | FieldMask::Body);
    let can_share_thr = !need_exact_total && !need_facets && !custom_sort;
    let single_clean = segments.len() == 1 && l0.is_empty();

    // Multi-segment / non-empty-L0 global IDF parity for Prefix/Infix/Fuzzy: resolve expanded tids
    // across every segment once, sum exact global DF across all segments + L0, then score using
    // identical global IDFs before and after flushes or compaction.
    let mut l0_stems_vec: Vec<String> = Vec::new();
    let mut l0_global_idfs: Vec<f32> = Vec::new();
    let pre_resolved: Option<Vec<Vec<ScoredMeta>>> = if single_clean {
        None
    } else {
        let per_seg_tids: Vec<Vec<u32>> = if segments.len() >= PARALLEL_SEG_THRESHOLD {
            segments.par_iter().map(|seg| resolve_seg_tids(seg)).collect()
        } else {
            segments.iter().map(|seg| resolve_seg_tids(seg)).collect()
        };
        let mut l0_stems_set = FxHashSet::default();
        if !l0.is_empty() {
            collect_l0_stems(l0, &mut l0_stems_set);
        }
        let mut global_df: FxHashMap<String, u32> = FxHashMap::default();
        for (seg, tids) in segments.iter().zip(&per_seg_tids) {
            let mut ts_cache = TermStringCache::default();
            for &tid in tids {
                let stem = seg.dict.get_term_cached(tid, &mut ts_cache);
                let df = seg.dict.term_meta(tid).df;
                if let Some(slot) = global_df.get_mut(stem) {
                    *slot = slot.saturating_add(df);
                } else {
                    global_df.insert(stem.to_owned(), df);
                }
            }
        }
        if !l0.is_empty() {
            for (stem, slot) in &mut global_df {
                *slot = slot.saturating_add(l0.term_df(stem));
            }
            // In the order of a segment's dictionary, so that sums round the same way.
            let mut l0_stems: Vec<String> = l0_stems_set.into_iter().collect();
            l0_stems.sort_unstable();
            for st in l0_stems {
                if !global_df.contains_key(&st) {
                    let mut gdf = l0.term_df(&st);
                    for seg in segments {
                        if let Some((_, m)) = seg.dict.lookup_term(&st) {
                            gdf = gdf.saturating_add(m.df);
                        }
                    }
                    global_df.insert(st.clone(), gdf);
                }
                l0_stems_vec.push(st);
            }
        }
        let n = total_corpus_docs.max(1);
        let seg_metas: Vec<Vec<ScoredMeta>> = segments
            .iter()
            .zip(&per_seg_tids)
            .map(|(seg, tids)| {
                let mut ts_cache = TermStringCache::default();
                tids.iter()
                    .map(|&tid| {
                        let m = seg.dict.term_meta(tid);
                        let stem = seg.dict.get_term_cached(tid, &mut ts_cache);
                        let gdf = global_df.get(stem).copied().unwrap_or(m.df).min(n).max(1);
                        ScoredMeta::with_global_idf(tid, m, idf(n, gdf))
                    })
                    .collect()
            })
            .collect();
        l0_global_idfs = l0_stems_vec
            .iter()
            .map(|st| {
                let gdf = global_df.get(st).copied().unwrap_or(1).min(n).max(1);
                idf(n, gdf)
            })
            .collect();
        Some(seg_metas)
    };

    run_segments_scored(
        segments,
        tombstones,
        filter,
        exclude_stems,
        fetch_limit,
        can_share_thr,
        need_facets,
        need_sort_year,
        true,
        all_hits,
        total_hits,
        merged_facets,
        recorder,
        |seg_idx, seg, ts, filter_bm, filter_range, start, facet_bm_out| {
            let local_metas: Vec<ScoredMeta>;
            let metas: &[ScoredMeta] = if let Some(ref pre) = pre_resolved {
                &pre[seg_idx]
            } else {
                let tids = resolve_seg_tids(seg);
                if tids.is_empty() {
                    return (Vec::new(), 0);
                }
                local_metas = tids
                    .iter()
                    .map(|&tid| {
                        let m = seg.dict.term_meta(tid);
                        let gidf = idf(total_corpus_docs.max(1), m.df.max(1));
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
                    fetch_limit,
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
                    fetch_limit,
                    start,
                    need_exact_total,
                    false,
                    facet_bm_out,
                )
            }
        },
    );

    if !l0.is_empty() && !l0_stems_vec.is_empty() {
        let mut l0_fc = need_facets.then(FacetCounts::default);
        let l0_lim = if custom_sort { usize::MAX } else { fetch_limit };
        let (l0_hits, l0_total) = l0.search_terms(
            &l0_stems_vec,
            Some(&l0_global_idfs),
            false,
            field_mask,
            filter,
            exclude_stems,
            field_weights,
            false,
            total_corpus_docs,
            l0_lim,
            l0_fc.as_mut(),
        );
        *total_hits += l0_total;
        all_hits.extend(l0_hits.into_iter().map(InternalHit::in_memory));
        if let Some(fc) = l0_fc {
            merge_into_opt_facets(merged_facets, fc);
        }
    }
}

/// Multi-segment + L0 strict AND across multiple infix needles (`*a* *b*` / `*a* AND *b*`),
/// maintaining exact global IDF parity across segments and L0.
#[expect(clippy::too_many_arguments, reason = "multi-segment infix-AND execution helper")]
fn execute_infix_and_multi(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    bp: BitPacker4x,
    needles: &[String],
    field_mask: FieldMask,
    filter: &FilterSpec,
    exclude_stems: &[String],
    field_weights: Option<FieldWeights>,
    sort_by: SortBy,
    fetch_limit: usize,
    total_corpus_docs: u32,
    need_facets: bool,
    all_hits: &mut Vec<InternalHit>,
    total_hits: &mut u64,
    merged_facets: &mut Option<FacetCounts>,
    recorder: Option<&Recorder>,
) {
    let custom_sort = sort_by != SortBy::Relevance;
    let need_sort_year = matches!(sort_by, SortBy::YearDesc | SortBy::YearAsc);
    let single_clean = segments.len() == 1 && l0.is_empty();
    let n = total_corpus_docs.max(1);

    let mut l0_groups: Vec<Vec<String>> = Vec::new();
    let mut l0_flat_stems: Vec<String> = Vec::new();
    let mut l0_global_idfs: Vec<f32> = Vec::new();
    let pre_resolved: Option<Vec<Vec<Vec<ScoredMeta>>>> = if single_clean {
        None
    } else {
        let resolve_seg_groups = |seg: &MmapSegment| -> Vec<Vec<u32>> {
            let mut groups = Vec::with_capacity(needles.len());
            for needle in needles {
                let tids = resolve_infix_tids(seg, needle, field_mask);
                if tids.is_empty() {
                    return Vec::new();
                }
                groups.push(tids);
            }
            groups
        };
        let per_seg_groups: Vec<Vec<Vec<u32>>> = if segments.len() >= PARALLEL_SEG_THRESHOLD {
            segments.par_iter().map(|seg| resolve_seg_groups(seg)).collect()
        } else {
            segments.iter().map(|seg| resolve_seg_groups(seg)).collect()
        };

        let mut l0_stems_seen: FxHashSet<String> = FxHashSet::default();
        if !l0.is_empty() {
            let mut l0_possible = true;
            for needle in needles {
                let mut gset = FxHashSet::default();
                l0.collect_infix_stems(needle, field_mask, &mut gset);
                if gset.is_empty() {
                    l0_possible = false;
                    break;
                }
                let mut gvec: Vec<String> = gset.into_iter().collect();
                gvec.sort_unstable();
                for st in &gvec {
                    l0_stems_seen.insert(st.clone());
                }
                l0_groups.push(gvec);
            }
            if !l0_possible {
                l0_groups.clear();
                l0_stems_seen.clear();
            }
        }

        // Sum exact global DF directly from the already-resolved TIDs in every matching segment,
        // falling back to `lookup_term` ONLY on segments where `seg_grps` was empty (because one
        // needle missed in that segment while another needle may still have matching terms there).
        let mut global_df: FxHashMap<String, u32> = FxHashMap::default();
        let mut empty_seg_indices: Vec<usize> = Vec::new();
        for (si, (seg, seg_grps)) in segments.iter().zip(&per_seg_groups).enumerate() {
            if seg_grps.is_empty() {
                empty_seg_indices.push(si);
                continue;
            }
            let mut seg_unique_tids: FxHashSet<u32> = FxHashSet::default();
            for g in seg_grps {
                seg_unique_tids.extend(g.iter().copied());
            }
            let mut sorted_tids: Vec<u32> = seg_unique_tids.into_iter().collect();
            sorted_tids.sort_unstable();
            let mut ts_cache = TermStringCache::default();
            for tid in sorted_tids {
                let mdf = seg.dict.term_meta(tid).df;
                let stem = seg.dict.get_term_cached(tid, &mut ts_cache);
                if let Some(slot) = global_df.get_mut(stem) {
                    *slot = slot.saturating_add(mdf);
                } else {
                    global_df.insert(stem.to_owned(), mdf);
                }
            }
        }
        for st in l0_stems_seen {
            global_df.entry(st.clone()).or_insert(0);
            l0_flat_stems.push(st);
        }
        if !l0.is_empty() || !empty_seg_indices.is_empty() {
            for (stem, slot) in &mut global_df {
                if !l0.is_empty() {
                    *slot = slot.saturating_add(l0.term_df(stem));
                }
                for &si in &empty_seg_indices {
                    if let Some((_, m)) = segments[si].dict.lookup_term(stem) {
                        *slot = slot.saturating_add(m.df);
                    }
                }
            }
        }
        if !l0_flat_stems.is_empty() {
            l0_global_idfs = l0_flat_stems
                .iter()
                .map(|st| {
                    let gdf = global_df.get(st).copied().unwrap_or(1).min(n).max(1);
                    idf(n, gdf)
                })
                .collect();
        }

        let seg_metas: Vec<Vec<Vec<ScoredMeta>>> = segments
            .iter()
            .zip(&per_seg_groups)
            .map(|(seg, seg_grps)| {
                let mut ts_cache = TermStringCache::default();
                seg_grps
                    .iter()
                    .map(|tids| {
                        tids.iter()
                            .map(|&tid| {
                                let m = seg.dict.term_meta(tid);
                                let stem = seg.dict.get_term_cached(tid, &mut ts_cache);
                                let gdf =
                                    global_df.get(stem).copied().unwrap_or(m.df).min(n).max(1);
                                ScoredMeta::with_global_idf(tid, m, idf(n, gdf))
                            })
                            .collect()
                    })
                    .collect()
            })
            .collect();
        Some(seg_metas)
    };

    run_segments_scored(
        segments,
        tombstones,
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
        |seg_idx, seg, ts, filter_bm, filter_range, _thr, facet_bm_out| {
            let local_groups: Vec<Vec<ScoredMeta>>;
            let groups: &[Vec<ScoredMeta>] = if let Some(ref pre) = pre_resolved {
                &pre[seg_idx]
            } else {
                let mut built = Vec::with_capacity(needles.len());
                for needle in needles {
                    let tids = resolve_infix_tids(seg, needle, field_mask);
                    if tids.is_empty() {
                        return (Vec::new(), 0);
                    }
                    built.push(
                        tids.into_iter()
                            .map(|tid| {
                                let m = seg.dict.term_meta(tid);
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
                fetch_limit,
                facet_bm_out,
            )
        },
    );

    if !l0.is_empty() && !l0_groups.is_empty() {
        let mut l0_fc = need_facets.then(FacetCounts::default);
        let l0_lim = if custom_sort { usize::MAX } else { fetch_limit };
        let (l0_hits, l0_total) = l0.search_synonym_and(
            &l0_groups,
            &l0_flat_stems,
            Some(&l0_global_idfs),
            field_mask,
            filter,
            exclude_stems,
            field_weights,
            total_corpus_docs,
            l0_lim,
            l0_fc.as_mut(),
        );
        *total_hits += l0_total;
        all_hits.extend(l0_hits.into_iter().map(InternalHit::in_memory));
        if let Some(fc) = l0_fc {
            merge_into_opt_facets(merged_facets, fc);
        }
    }
}
