mod cursor;
mod expand;
mod filter;
mod phrase;
mod scorers;

pub use filter::build_filter_bitmap;

use self::cursor::{InternalHit, ScoredDoc, ScoredMeta};
use self::expand::{resolve_fuzzy_tids, resolve_infix_tids, resolve_prefix_tids};
use self::filter::{
    build_excluded_bitmap, compute_facets, merge_into_opt_facets, resolve_filter_cached,
    seg_doc_year,
};
use self::phrase::search_l1_phrase_scored;
use self::scorers::{
    search_l1_match_all, search_l1_metas_scored, search_l1_synonym_and, search_l1_terms_general,
};
use crate::analyzer::{
    highlight_phrase_exact_opts, highlight_snippet_at_pos_opts, highlight_snippet_opts, Analyzer,
    SnippetOpts,
};
use crate::codec::idf;
use crate::dict::TermMeta;
use crate::doc::{
    DocInput, FacetCounts, FieldMask, FieldWeights, FilterSpec, QueryKind, ScoreExplain, SearchHit,
    SearchRequest, SearchResponse, SortBy, TermExplain,
};
use crate::memtable::{bm25f_weighted_score, L0Memtable};
use crate::schema::IndexSchema;
use crate::segment::{CachedFilter, MmapSegment, SegmentTombstones};
use bitpacking::{BitPacker, BitPacker4x};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::FxHashSet;
use std::borrow::Cow;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
use std::sync::Arc;

/// Computes a tie-safe lower bound (1 ULP below the `k`-th highest score) across hits collected
/// from earlier segments, or `0.0` until at least `k` hits exist. Exact score ties stay strictly
/// above this bound so cross-segment `ext_id ASC` tie-breaking remains identical.
#[inline]
fn cross_segment_threshold(all_hits: &[InternalHit], k: usize) -> f32 {
    if k == 0 || all_hits.len() < k {
        return 0.0;
    }
    let mut scores: Vec<f32> = all_hits.iter().map(|h| h.score).collect();
    let idx = k - 1;
    scores.select_nth_unstable_by(idx, |a, b| b.total_cmp(a));
    let kth = scores[idx];
    if kth > 0.0 {
        f32::from_bits(kth.to_bits().saturating_sub(1))
    } else {
        0.0
    }
}

/// Minimum number of L1 segments before fanning out segment scoring across Rayon threads.
const PARALLEL_SEG_THRESHOLD: usize = 4;

/// Runs a per-segment scorer either serially (for 1–3 segments, avoiding thread-pool overhead)
/// or in parallel across Rayon threads (for 4+ segments, e.g. multi-million-doc wave indexes)
/// with lock-free tie-safe cross-segment `AtomicU32` threshold propagation.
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
    score_one: F,
) where
    F: Fn(
            usize,
            &MmapSegment,
            &SegmentTombstones,
            Option<&RoaringBitmap>,
            Option<(u32, u32)>,
            f32,
            Option<&mut Option<RoaringBitmap>>,
        ) -> (Vec<ScoredDoc>, u64)
        + Sync,
{
    let run_one = |seg_idx: usize,
                   seg: &MmapSegment,
                   ts: &SegmentTombstones,
                   seg_threshold: f32|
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
        let merged_ts_owned = if exclude_stems.is_empty() {
            None
        } else {
            let excl = build_excluded_bitmap(seg, exclude_stems, filter_bm, filter_range);
            (!excl.is_empty()).then(|| ts.with_union_bitmap(&excl))
        };
        let active_ts = merged_ts_owned.as_ref().unwrap_or(ts);
        let mut facet_bm: Option<RoaringBitmap> = None;
        let (scored, seg_total) = score_one(
            seg_idx,
            seg,
            active_ts,
            filter_bm,
            filter_range,
            seg_threshold,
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

    // Seed exact `(kth_score, kth_max_ext)` from segment 0 when running serially (e.g. single-term
    // unfiltered queries where seg 0 takes ~5 us and lets all remaining segments skip in O(1)).
    // When `prefer_parallel` is true (e.g. multi-term OR / phrase / filtered across 26 waves),
    // launch ALL segments in parallel immediately so seg 0 never sits on the critical path.
    let mut seed_kth_score = 0.0f32;
    let mut seed_kth_max_ext = u64::MAX;
    let start_idx =
        if !prefer_parallel && can_share_threshold && segments.len() >= 2 && fetch_limit > 0 {
            let (mut h0, t0, f0) = run_one(0, &segments[0], &tombstones[0], 0.0);
            *total_hits += t0;
            if h0.len() >= fetch_limit {
                seed_kth_score = h0[fetch_limit - 1].score;
                seed_kth_max_ext =
                    h0.iter().take(fetch_limit).map(|h| h.ext_id).max().unwrap_or(u64::MAX);
            }
            all_hits.append(&mut h0);
            if let Some(fc) = f0 {
                merge_into_opt_facets(merged_facets, fc);
            }
            1usize
        } else {
            0usize
        };

    if prefer_parallel && segments.len() - start_idx >= PARALLEL_SEG_THRESHOLD {
        let seed_safe_bits =
            if seed_kth_score > 0.0 { seed_kth_score.to_bits().saturating_sub(1) } else { 0 };
        let shared_thr = AtomicU32::new(seed_safe_bits);
        let per_seg: Vec<(Vec<InternalHit>, u64, Option<FacetCounts>)> = segments[start_idx..]
            .par_iter()
            .zip(tombstones[start_idx..].par_iter())
            .enumerate()
            .map(|(rel_idx, (seg, ts))| {
                let seg_idx = start_idx + rel_idx;
                let seg_threshold = if can_share_threshold {
                    let dyn_thr = f32::from_bits(shared_thr.load(AtomicOrdering::Relaxed));
                    if seed_kth_score > 0.0 && seg.min_ext_id > seed_kth_max_ext {
                        seed_kth_score.max(dyn_thr)
                    } else {
                        dyn_thr
                    }
                } else {
                    0.0
                };
                let (seg_hits, seg_total, seg_facets) = run_one(seg_idx, seg, ts, seg_threshold);
                if can_share_threshold && fetch_limit > 0 && seg_hits.len() >= fetch_limit {
                    let kth = seg_hits[fetch_limit - 1].score;
                    if kth > 0.0 {
                        let safe_bits = kth.to_bits().saturating_sub(1);
                        shared_thr.fetch_max(safe_bits, AtomicOrdering::Relaxed);
                    }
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
        return;
    }

    for seg_idx in start_idx..segments.len() {
        let seg = &segments[seg_idx];
        let ts = &tombstones[seg_idx];
        let seg_threshold = if seg_idx > 0 && can_share_threshold {
            let dyn_thr = cross_segment_threshold(all_hits, fetch_limit);
            if seed_kth_score > 0.0 && seg.min_ext_id > seed_kth_max_ext {
                seed_kth_score.max(dyn_thr)
            } else {
                dyn_thr
            }
        } else {
            0.0
        };
        let (mut seg_hits, seg_total, seg_facets) = run_one(seg_idx, seg, ts, seg_threshold);
        *total_hits += seg_total;
        all_hits.append(&mut seg_hits);
        if let Some(fc) = seg_facets {
            merge_into_opt_facets(merged_facets, fc);
        }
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

/// Computes global IDF for a stem across all segments and L0 so multi-segment scores stay
/// identical before and after flushes or compaction.
fn global_idf_for_stem(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    total_corpus_docs: u32,
    stem: &str,
) -> f32 {
    let mut gdf = l0.term_df(stem);
    for seg in segments {
        if let Some((_, m)) = seg.dict.lookup_term(stem) {
            gdf = gdf.saturating_add(m.df);
        }
    }
    let n = total_corpus_docs.max(1);
    idf(n, gdf.min(n).max(1))
}

pub fn execute_search_multi(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    schema: &IndexSchema,
    req: &SearchRequest,
) -> SearchResponse {
    if segments.is_empty() {
        return SearchResponse { hits: Vec::new(), total_hits: 0, facets: None };
    }
    let limit = req.effective_limit();
    let offset = req.effective_offset();
    let fetch_limit = limit.saturating_add(offset);
    let l0_empty = l0.is_empty();
    let single_clean = segments.len() == 1 && l0_empty;
    let need_sort_year = matches!(req.sort_by, SortBy::YearDesc | SortBy::YearAsc);
    let custom_sort = req.sort_by != SortBy::Relevance;

    // Zero-allocation fast path for the hottest query shape: 1 segment, empty L0, 1 term, no
    // synonyms/highlights/docs/offset/exclusions/field_weights/custom-sort/explain (Q1/Q2/Q6/Q7).
    if single_clean
        && !req.include_docs
        && offset == 0
        && schema.synonyms.is_empty()
        && req.exclude_terms.is_empty()
        && req.field_weights.is_none()
        && !custom_sort
        && !req.explain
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
    let mut all_hits: Vec<InternalHit> = Vec::with_capacity(fetch_limit * segments.len().min(4));
    let mut total_hits = 0u64;
    let mut merged_facets: Option<FacetCounts> = None;

    let (highlight_stems, highlight_is_phrase, want_highlight) = match &req.query {
        QueryKind::Terms { terms, require_all, field_mask, highlight_body } => {
            let mut groups: Vec<Vec<String>> = Vec::with_capacity(terms.len());
            let mut flat_stems: Vec<String> = Vec::with_capacity(terms.len());
            let mut has_syn = false;
            for t in terms {
                let lower = t.to_lowercase();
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
                |seg_idx, seg, ts, filter_bm, filter_range, seg_threshold, facet_bm_out| {
                    if *require_all && has_syn && groups.len() >= 2 && !use_general {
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
                                req.enable_proximity_boost && !has_syn,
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
                                seg_threshold,
                                req.need_exact_total,
                                req.enable_proximity_boost && !has_syn,
                                facet_bm_out,
                            )
                        }
                    }
                },
            );

            if !l0_empty && !flat_stems.is_empty() {
                let mut l0_fc = req.need_facets.then(FacetCounts::default);
                let l0_lim = if custom_sort { usize::MAX } else { fetch_limit };
                let (l0_hits, l0_total) = l0.search_terms(
                    &flat_stems,
                    Some(&global_idfs),
                    *require_all && !has_syn,
                    *field_mask,
                    &req.filter,
                    &exclude_stems,
                    req.field_weights,
                    total_corpus_docs,
                    l0_lim,
                    l0_fc.as_mut(),
                );
                total_hits += l0_total;
                for (ext_id, score, yr) in l0_hits {
                    all_hits.push(InternalHit {
                        ext_id,
                        score,
                        seg_idx: usize::MAX,
                        internal_doc: 0,
                        body_pos: None,
                        sort_year: yr,
                    });
                }
                if let Some(fc) = l0_fc {
                    merge_into_opt_facets(&mut merged_facets, fc);
                }
            }
            (flat_stems, false, *highlight_body)
        }

        QueryKind::Phrase { terms, slop, highlight_body } => {
            let stems: Vec<String> = terms.iter().map(|t| analyzer.stem_owned(t)).collect();
            let global_idfs: Option<Vec<f32>> = if single_clean {
                None
            } else {
                Some(
                    stems
                        .iter()
                        .map(|st| global_idf_for_stem(segments, l0, total_corpus_docs, st))
                        .collect(),
                )
            };

            if !stems.is_empty() {
                let can_share_thr = !req.need_exact_total && !req.need_facets && !custom_sort;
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
                    |_seg_idx, seg, ts, filter_bm, filter_range, seg_threshold, facet_bm_out| {
                        search_l1_phrase_scored(
                            seg,
                            bp,
                            &stems,
                            *slop,
                            req.sort_by,
                            global_idfs.as_deref(),
                            filter_bm,
                            filter_range,
                            ts,
                            fetch_limit,
                            seg_threshold,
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
                        global_idfs.as_deref(),
                        &req.filter,
                        &exclude_stems,
                        total_corpus_docs,
                        l0_lim,
                        l0_fc.as_mut(),
                    );
                    total_hits += l0_total;
                    for (ext_id, score, body_pos, yr) in l0_hits {
                        all_hits.push(InternalHit {
                            ext_id,
                            score,
                            seg_idx: usize::MAX,
                            internal_doc: 0,
                            body_pos,
                            sort_year: yr,
                        });
                    }
                    if let Some(fc) = l0_fc {
                        merge_into_opt_facets(&mut merged_facets, fc);
                    }
                }
            }
            (stems, true, *highlight_body)
        }

        QueryKind::Prefix { prefix, field_mask } => {
            let lower = prefix.to_lowercase();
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
            );
            (Vec::new(), false, false)
        }

        QueryKind::Infix { needle, field_mask } => {
            let lower = needle.to_lowercase();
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
            );
            (Vec::new(), false, false)
        }

        QueryKind::Fuzzy { term, max_dist } => {
            let lower = term.to_lowercase();
            execute_expanded_multi(
                segments,
                tombstones,
                l0,
                bp,
                FieldMask::All,
                &req.filter,
                &exclude_stems,
                req.field_weights,
                req.sort_by,
                fetch_limit,
                total_corpus_docs,
                req.need_exact_total,
                req.need_facets,
                |seg| resolve_fuzzy_tids(seg, analyzer, &lower, *max_dist),
                |l0_ref, out| {
                    out.insert(analyzer.stem_lower(&lower).into_owned());
                    l0_ref.collect_fuzzy_stems(&lower, *max_dist, out);
                },
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
            );
            (Vec::new(), false, false)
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
                for (ext_id, score, yr) in l0_hits {
                    all_hits.push(InternalHit {
                        ext_id,
                        score,
                        seg_idx: usize::MAX,
                        internal_doc: 0,
                        body_pos: None,
                        sort_year: yr,
                    });
                }
                if let Some(fc) = l0_fc {
                    merge_into_opt_facets(&mut merged_facets, fc);
                }
            }
            (Vec::new(), false, false)
        }
    };

    if !single_clean || custom_sort {
        match req.sort_by {
            SortBy::Relevance => {
                all_hits.sort_by(|a, b| {
                    b.score.total_cmp(&a.score).then_with(|| a.ext_id.cmp(&b.ext_id))
                });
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
    // `<= limit` hits. Uses parallel Rayon hydration when multi-segment hits scatter across
    // distinct Zstd blocks (4-6x faster 10M Q9), and cache-sorted serial decode on 1 segment.
    if (want_highlight || req.include_docs || req.explain) && !page.is_empty() {
        let explain_idfs: Vec<(String, f32)> = if req.explain && !highlight_stems.is_empty() {
            highlight_stems
                .iter()
                .map(|st| (st.clone(), global_idf_for_stem(segments, l0, total_corpus_docs, st)))
                .collect()
        } else {
            Vec::new()
        };
        let hydrate_one =
            |h: &InternalHit| -> (Option<String>, Option<DocInput>, Option<ScoreExplain>) {
                let mut snippet = None;
                let mut doc_out = None;
                let mut explain_out = None;
                if h.seg_idx == usize::MAX {
                    if let Some(doc) = l0.get_doc(h.ext_id) {
                        if want_highlight && !highlight_stems.is_empty() {
                            snippet = Some(render_snippet_fields(
                                &doc.title,
                                &doc.code,
                                &doc.body,
                                h.body_pos,
                                &highlight_stems,
                                highlight_is_phrase,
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
                                analyzer,
                            ));
                        }
                        if req.include_docs {
                            doc_out = Some(doc);
                        }
                    }
                } else {
                    let seg = &segments[h.seg_idx];
                    if req.include_docs || req.explain {
                        if let Some(doc) = seg.get_doc_by_internal_id(h.internal_doc) {
                            if want_highlight && !highlight_stems.is_empty() {
                                snippet = Some(render_snippet_fields(
                                    &doc.title,
                                    &doc.code,
                                    &doc.body,
                                    h.body_pos,
                                    &highlight_stems,
                                    highlight_is_phrase,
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
                                    analyzer,
                                ));
                            }
                            if req.include_docs {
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
                                    highlight_is_phrase,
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
                                    highlight_is_phrase,
                                    schema.stemmer,
                                    snip_opts,
                                )
                            },
                        );
                    }
                }
                (snippet, doc_out, explain_out)
            };

        let mut order: Vec<usize> = (0..page.len()).collect();
        order.sort_unstable_by_key(|&i| (page[i].seg_idx, page[i].internal_doc));
        for i in order {
            let (sn, doc_out, exp) = hydrate_one(&page[i]);
            hits[i].snippet = sn;
            hits[i].doc = doc_out;
            hits[i].explanation = exp;
        }
    }

    let facets = if req.need_facets { Some(merged_facets.unwrap_or_default()) } else { None };
    SearchResponse { hits, total_hits, facets }
}

fn build_hit_explanation(
    doc: &DocInput,
    total_score: f32,
    term_idfs: &[(String, f32)],
    schema: &IndexSchema,
    field_weights: Option<FieldWeights>,
    analyzer: Analyzer,
) -> ScoreExplain {
    let fw = field_weights.unwrap_or(FieldWeights {
        title: schema.weight_title,
        code: schema.weight_code,
        body: schema.weight_body,
    });
    let mut counts: Vec<(u32, u32, u32)> = vec![(0, 0, 0); term_idfs.len()];
    let mut matched_t = false;
    let mut matched_c = false;
    let mut matched_b = false;
    for (field_idx, text) in [&doc.title, &doc.code, &doc.body].into_iter().enumerate() {
        analyzer.tokenize_for_each(text, |_surf, stem, _pos| {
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
        let sc = bm25f_weighted_score(*term_idf, tf_t, tf_c, tf_b, fw);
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

#[inline]
fn render_snippet_body_opt(
    body: &str,
    body_pos: Option<u32>,
    stems: &[String],
    is_phrase: bool,
    stemmer: crate::schema::StemmerMode,
    opts: SnippetOpts<'_>,
) -> Option<String> {
    if is_phrase {
        // Phrase queries carry exact `body_pos` whenever decoded from full positions. When `None`
        // (e.g. Pass-1 title-only index hit or title/code-only match), verify exact phrase in
        // `body` via first-byte-filtered scan before falling back to `title`/`code`.
        return body_pos
            .and_then(|pos| highlight_snippet_at_pos_opts(body, pos, stems.len(), opts))
            .or_else(|| highlight_phrase_exact_opts(body, stems, stemmer, opts));
    }
    highlight_snippet_opts(body, stems, false, stemmer, opts)
}

#[inline]
fn render_snippet_fallback(
    title: &str,
    code: &str,
    body: &str,
    stems: &[String],
    is_phrase: bool,
    stemmer: crate::schema::StemmerMode,
    opts: SnippetOpts<'_>,
) -> String {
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
    is_phrase: bool,
    stemmer: crate::schema::StemmerMode,
    opts: SnippetOpts<'_>,
) -> String {
    render_snippet_body_opt(body, body_pos, stems, is_phrase, stemmer, opts).unwrap_or_else(|| {
        render_snippet_fallback(title, code, body, stems, is_phrase, stemmer, opts)
    })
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
    let mut matched_bitmap_for_facets: Option<RoaringBitmap> = None;

    let lower = if raw_term.bytes().all(|b| !b.is_ascii_uppercase() && b < 0x80) {
        Cow::Borrowed(raw_term)
    } else {
        Cow::Owned(raw_term.to_lowercase())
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
            tombstones,
            limit,
            0.0,
            req.need_exact_total,
            false,
            req.need_facets.then_some(&mut matched_bitmap_for_facets),
        );
        let hits = scored
            .into_iter()
            .map(|sd| SearchHit {
                id: seg.external_id(sd.doc_id),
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
    SearchResponse { hits, total_hits, facets }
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
        |_seg_idx, seg, ts, filter_bm, filter_range, seg_threshold, facet_bm_out| {
            let tids = resolve_seg_tids(seg);
            if tids.is_empty() {
                return (Vec::new(), 0);
            }
            let metas: Vec<ScoredMeta> = tids
                .iter()
                .map(|&tid| {
                    let m = seg.dict.term_metas[tid as usize];
                    let gidf = idf(total_corpus_docs.max(1), m.df.max(1));
                    ScoredMeta::with_global_idf(tid, m, gidf)
                })
                .collect();
            if use_general {
                search_l1_terms_general(
                    seg,
                    bp,
                    &metas,
                    false,
                    field_mask,
                    field_weights,
                    sort_by,
                    filter_bm,
                    filter_range,
                    ts,
                    fetch_limit,
                    false,
                    facet_bm_out,
                )
            } else {
                search_l1_metas_scored(
                    seg,
                    bp,
                    &metas,
                    false,
                    field_mask,
                    filter_bm,
                    filter_range,
                    ts,
                    fetch_limit,
                    seg_threshold,
                    need_exact_total,
                    false,
                    facet_bm_out,
                )
            }
        },
    );

    if !l0.is_empty() {
        let mut l0_stems = FxHashSet::default();
        collect_l0_stems(l0, &mut l0_stems);
        if !l0_stems.is_empty() {
            let stems_vec: Vec<String> = l0_stems.into_iter().collect();
            let mut l0_fc = need_facets.then(FacetCounts::default);
            let l0_lim = if custom_sort { usize::MAX } else { fetch_limit };
            let (l0_hits, l0_total) = l0.search_terms(
                &stems_vec,
                None,
                false,
                field_mask,
                filter,
                exclude_stems,
                field_weights,
                total_corpus_docs,
                l0_lim,
                l0_fc.as_mut(),
            );
            *total_hits += l0_total;
            for (ext_id, score, yr) in l0_hits {
                all_hits.push(InternalHit {
                    ext_id,
                    score,
                    seg_idx: usize::MAX,
                    internal_doc: 0,
                    body_pos: None,
                    sort_year: yr,
                });
            }
            if let Some(fc) = l0_fc {
                merge_into_opt_facets(merged_facets, fc);
            }
        }
    }
}
