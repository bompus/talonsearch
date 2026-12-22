use super::cursor::{
    drain_heap_sorted, just_below, max_noncompetitive_q6_with, push_top_k, push_top_k_flags,
    threshold_max_noncompetitive_q6, update_kth_cutoff, PosScratchPool, PostingCursor, ScoredDoc,
    ScoredMeta, POS_SCRATCH,
};
use super::filter::{
    doc_passes_filter, filter_doc_bounds, select_sorted_docs, top_k_by_ext_id, DocCollector,
};
use crate::codec::{
    bm25f_score_from_qtf, decode_block_docs, decode_block_tfs, idf, skip_entries_count,
    skip_table_bytes, BlockHeader, DecodedPosBlock, BLOCK_LEN, SKIP_ENTRY_BYTES, SKIP_STRIDE,
    STRIDE_HAS_TITLE_CODE, STRIDE_MAX_QTF_MASK,
};
use crate::doc::{FieldMask, FieldWeights, SortBy};
use crate::memtable::{best_weighted_proximity_masked, bm25f_weighted_score, count_field_tfs};
use crate::segment::{MmapSegment, SegmentTombstones};
use bitpacking::BitPacker4x;
use roaring::RoaringBitmap;
use rustc_hash::FxHashMap;
use std::collections::BinaryHeap;

pub(super) fn search_l1_match_all(
    seg: &MmapSegment,
    sort_by: SortBy,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let effective_sort = if sort_by == SortBy::Relevance { SortBy::IdAsc } else { sort_by };
    // Zero-bitmap fast path when facets are not requested and filter is absent or contiguous:
    // avoids allocating a full `0..doc_count` RoaringBitmap (166 MB -> <1 KB at 10M) for both
    // IdAsc/IdDesc AND YearDesc/YearAsc, with O(limit) early exit when docids are monotonic or
    // an ext-ID permutation is already resident.
    if facet_bm_out.is_none() && filter_bm.is_none() {
        let (lo, hi_excl) = match filter_range {
            Some((lo, hi)) => (lo, hi.saturating_add(1).min(seg.meta.doc_count)),
            None => (0, seg.meta.doc_count),
        };
        let has_ts = !tombstones.is_empty();
        let dead_in_range = if !has_ts {
            0u64
        } else if lo == 0 && hi_excl == seg.meta.doc_count {
            tombstones.len()
        } else {
            let mut dead = 0u64;
            tombstones.for_each_sorted(|td| {
                if td >= hi_excl {
                    return false;
                }
                if td >= lo {
                    dead += 1;
                }
                true
            });
            dead
        };
        let total = u64::from(hi_excl.saturating_sub(lo)).saturating_sub(dead_in_range);
        if total == 0 || limit == 0 {
            return (Vec::new(), total);
        }
        match effective_sort {
            SortBy::IdAsc | SortBy::IdDesc => {
                let asc = effective_sort == SortBy::IdAsc;
                let mut out = Vec::with_capacity(limit.min(total as usize));
                if seg.docids_monotonic() {
                    if asc {
                        for d in lo..hi_excl {
                            if !has_ts || !tombstones.contains(d) {
                                out.push(ScoredDoc::unscored(d));
                                if out.len() >= limit {
                                    break;
                                }
                            }
                        }
                    } else {
                        for d in (lo..hi_excl).rev() {
                            if !has_ts || !tombstones.contains(d) {
                                out.push(ScoredDoc::unscored(d));
                                if out.len() >= limit {
                                    break;
                                }
                            }
                        }
                    }
                    return (out, total);
                }
                let n = seg.meta.doc_count as usize;
                let wide_range = (hi_excl - lo) as usize >= (n >> 2).max(1);
                if wide_range && seg.has_mmap_ext_id_perm() {
                    if asc {
                        for rank in 0..n {
                            let d = seg.mmap_ext_id_perm_at(rank);
                            if d >= lo && d < hi_excl && (!has_ts || !tombstones.contains(d)) {
                                out.push(ScoredDoc::unscored(d));
                                if out.len() >= limit {
                                    break;
                                }
                            }
                        }
                    } else {
                        for rank in (0..n).rev() {
                            let d = seg.mmap_ext_id_perm_at(rank);
                            if d >= lo && d < hi_excl && (!has_ts || !tombstones.contains(d)) {
                                out.push(ScoredDoc::unscored(d));
                                if out.len() >= limit {
                                    break;
                                }
                            }
                        }
                    }
                    return (out, total);
                }
                if wide_range {
                    if let Some(perm) = seg.ext_id_perm_if_loaded() {
                        if asc {
                            for &d in perm {
                                if d >= lo && d < hi_excl && (!has_ts || !tombstones.contains(d)) {
                                    out.push(ScoredDoc::unscored(d));
                                    if out.len() >= limit {
                                        break;
                                    }
                                }
                            }
                        } else {
                            for &d in perm.iter().rev() {
                                if d >= lo && d < hi_excl && (!has_ts || !tombstones.contains(d)) {
                                    out.push(ScoredDoc::unscored(d));
                                    if out.len() >= limit {
                                        break;
                                    }
                                }
                            }
                        }
                        return (out, total);
                    }
                }
                let pairs = top_k_by_ext_id(
                    seg,
                    (lo..hi_excl).filter(|&d| !has_ts || !tombstones.contains(d)),
                    limit,
                    asc,
                );
                for (_, d) in pairs {
                    out.push(ScoredDoc::unscored(d));
                }
                return (out, total);
            }
            SortBy::YearDesc | SortBy::YearAsc => {
                let rm = seg.roaring();
                let mut years: Vec<u32> = rm.years.keys().copied().collect();
                if effective_sort == SortBy::YearDesc {
                    years.sort_unstable_by(|a, b| b.cmp(a));
                } else {
                    years.sort_unstable();
                }
                let mut out = Vec::with_capacity(limit.min(total as usize));
                let mono = seg.docids_monotonic();
                for y in years {
                    if out.len() >= limit {
                        break;
                    }
                    let Some(ybm) = rm.years.get(&y) else {
                        continue;
                    };
                    let rem = limit - out.len();
                    let range_iter =
                        ybm.range(lo..hi_excl).filter(|&d| !has_ts || !tombstones.contains(d));
                    if mono {
                        for d in range_iter.take(rem) {
                            out.push(ScoredDoc::unscored(d));
                        }
                    } else {
                        for (_, d) in top_k_by_ext_id(seg, range_iter, rem, true) {
                            out.push(ScoredDoc::unscored(d));
                        }
                    }
                }
                return (out, total);
            }
            SortBy::Relevance => {}
        }
    }

    let mut matched = if let Some(bm) = filter_bm {
        bm.clone()
    } else if let Some((lo, hi)) = filter_range {
        RoaringBitmap::from_sorted_iter(lo..=hi).unwrap_or_default()
    } else {
        RoaringBitmap::from_sorted_iter(0..seg.meta.doc_count).unwrap_or_default()
    };
    if !tombstones.is_empty() {
        let base_bm = tombstones.to_roaring();
        matched -= base_bm.as_ref();
    }
    let total = matched.len();
    let out = select_sorted_docs(seg, &matched, None, effective_sort, limit);
    if let Some(slot) = facet_bm_out {
        *slot = Some(matched);
    }
    (out, total)
}

/// General exact scorer supporting single-field masks (`Title`/`Code`/`Body`), query-time
/// `FieldWeights`, and custom `SortBy` with rare-first AND pushdown, block-level title/code skips,
/// and weighted upper-bound pruning before position decodes.
#[expect(
    clippy::too_many_arguments,
    reason = "general exact scorer for field_weights, single-field masks and custom sort"
)]
pub(super) fn search_l1_terms_general(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    require_all: bool,
    field_mask: FieldMask,
    field_weights: Option<FieldWeights>,
    sort_by: SortBy,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    need_exact_total: bool,
    enable_proximity: bool,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    if metas.is_empty() {
        return (Vec::new(), 0);
    }
    // One word in the title is one posting list of its own, with the same block skipping as a
    // plain search.
    if let ([sm], FieldMask::Title, None, SortBy::Relevance, None) =
        (metas, field_mask, field_weights, sort_by, &facet_bm_out)
    {
        let Some(tm) = seg.resolve_title_meta(sm.tid, sm.meta) else {
            return (Vec::new(), 0);
        };
        return search_single_term(
            seg,
            &seg.title_postings_mmap,
            bp,
            ScoredMeta::with_global_idf(sm.tid, tm, sm.term_idf),
            FieldMask::All,
            filter_bm,
            filter_range,
            tombstones,
            limit,
            initial_threshold,
            need_exact_total,
            &mut None,
        );
    }
    let field_weights = field_weights.map(FieldWeights::sanitized);
    let has_tombstones = !tombstones.is_empty();
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let use_title_index = field_mask == FieldMask::Title && field_weights.is_none();
    let body_weight_zero = field_weights.is_some_and(|fw| fw.body <= 0.0);
    let need_tc_block = matches!(field_mask, FieldMask::TitleAndCode | FieldMask::Code)
        || (body_weight_zero && field_mask != FieldMask::Body);

    let eval_term_doc = |cursor: &mut PostingCursor<'_>,
                         positions_ref: &[u8],
                         pos_cache: &mut DecodedPosBlock,
                         pos_vec: &mut Vec<u32>|
     -> Option<f32> {
        let qtf = cursor.current_packed_tf(bp);
        let quick_ok = match field_mask {
            FieldMask::All | FieldMask::Body => true,
            FieldMask::TitleAndCode | FieldMask::Code => (qtf & 1) != 0,
            FieldMask::Title => (qtf & 2) != 0,
        };
        if !quick_ok {
            return None;
        }
        // Body-only fast path when no custom `field_weights` are active.
        if (qtf & 1) == 0 {
            if body_weight_zero {
                return None;
            }
            if field_weights.is_none() {
                return Some(bm25f_score_from_qtf(cursor.term_idf, qtf));
            }
        }
        let need_pos =
            field_weights.is_some() || matches!(field_mask, FieldMask::Code | FieldMask::Body);
        if need_pos {
            // Zero-PFOR exact field TF resolution:
            // - `(qtf & 1) == 0` => body-only: `(0, 0, cnt)` without decoding PFOR deltas.
            // - `cnt == 1` => single occurrence: `(qtf & 2) != 0` => `(1, 0, 0)`, else `(0, 1, 0)`.
            // Only docs with `(qtf & 1) != 0 && cnt >= 2` decode PFOR positions.
            let cnt = cursor.current_pos_count(positions_ref, pos_cache);
            let (tf_t, tf_c, tf_b) = if (qtf & 1) == 0 {
                (0, 0, cnt)
            } else if cnt <= 1 {
                if (qtf & 2) != 0 {
                    (cnt, 0, 0)
                } else {
                    (0, cnt, 0)
                }
            } else {
                cursor.current_positions(bp, positions_ref, pos_cache, pos_vec);
                count_field_tfs(pos_vec)
            };
            let mask_ok = match field_mask {
                FieldMask::All => true,
                FieldMask::TitleAndCode => tf_t > 0 || tf_c > 0,
                FieldMask::Title => tf_t > 0,
                FieldMask::Code => tf_c > 0,
                FieldMask::Body => tf_b > 0,
            };
            if !mask_ok {
                None
            } else if let Some(fw) = field_weights {
                let s = bm25f_weighted_score(cursor.term_idf, tf_t, tf_c, tf_b, fw);
                (s > 0.0).then_some(s)
            } else {
                Some(bm25f_score_from_qtf(cursor.term_idf, qtf))
            }
        } else {
            Some(bm25f_score_from_qtf(cursor.term_idf, qtf))
        }
    };

    let need_cnt = metas.len();
    let expected = metas.iter().map(|m| u64::from(m.meta.df)).sum();
    // Sorting by ID or year needs neither scores nor fields, only which docs match.
    if sort_by != SortBy::Relevance
        && field_mask == FieldMask::All
        && field_weights.is_none()
        && !(require_all && metas.len() >= 2)
    {
        let mut matched = DocCollector::new(seg, expected);
        for &sm in metas {
            matched.insert_term(
                seg,
                bp,
                sm,
                filter_bm,
                filter_range,
                has_tombstones.then_some(tombstones),
            );
        }
        let matched = matched.into_bitmap();
        let out = select_sorted_docs(seg, &matched, None, sort_by, limit);
        let total = matched.len();
        if let Some(slot) = facet_bm_out {
            *slot = Some(matched);
        }
        return (out, total);
    }
    let need_bm = sort_by != SortBy::Relevance || facet_bm_out.is_some();
    let mut matched_bm = DocCollector::new(seg, if need_bm { expected } else { 0 });
    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let can_prune = sort_by == SortBy::Relevance && !need_exact_total && facet_bm_out.is_none();
    let mut threshold =
        if can_prune && !(enable_proximity && need_cnt >= 2) { initial_threshold } else { 0.0f32 };
    let mut total = 0u64;
    let collect_limit = if sort_by == SortBy::Relevance && enable_proximity && need_cnt >= 2 {
        limit.max(64)
    } else {
        limit
    };
    let exact_fw_ub = |term_idf: f32, mft: Option<[u8; 3]>, fw: FieldWeights| -> f32 {
        let Some([mt, mc, mb]) = mft else {
            return term_idf * 2.200_1;
        };
        if (mt == 255 && fw.title > 0.0)
            || (mc == 255 && fw.code > 0.0)
            || (mb == 255 && fw.body > 0.0)
        {
            return term_idf * 2.200_1;
        }
        bm25f_weighted_score(term_idf, u32::from(mt), u32::from(mc), u32::from(mb), fw)
    };
    let max_term_ub = |sm: ScoredMeta| -> f32 {
        if let Some(fw) = field_weights {
            exact_fw_ub(sm.term_idf, seg.dict.max_field_tfs(sm.tid), fw)
        } else {
            sm.max_score
        }
    };

    // Exact Title-First Pass 1 for 2-term `AND`/`OR` with custom `field_weights` + proximity:
    // uses exact per-term `max_field_tfs` bounds to early-exit as soon as `limit` top-scoring
    // both-title hits beat every remaining candidate and every single-term / non-title / low-prox doc.
    if need_cnt == 2
        && field_mask == FieldMask::All
        && sort_by == SortBy::Relevance
        && enable_proximity
        && can_prune
        && limit > 0
    {
        if let Some(fw) = field_weights {
            let (m0, m1) = if metas[0].meta.df <= metas[1].meta.df {
                (metas[0], metas[1])
            } else {
                (metas[1], metas[0])
            };
            if let (Some(tm0), Some(tm1)) =
                (seg.resolve_title_meta(m0.tid, m0.meta), seg.resolve_title_meta(m1.tid, m1.meta))
            {
                let mft0 = seg.dict.max_field_tfs(m0.tid);
                let mft1 = seg.dict.max_field_tfs(m1.tid);
                let idf_sum = m0.term_idf + m1.term_idf;
                let prox_unit = 0.85 * idf_sum;
                let max_base_sum =
                    exact_fw_ub(m0.term_idf, mft0, fw) + exact_fw_ub(m1.term_idf, mft1, fw);
                let both_code_possible =
                    mft0.is_none_or(|m| m[1] > 0) && mft1.is_none_or(|m| m[1] > 0);
                let min_title_wf = if both_code_possible { 2.0 } else { 1.0 };
                let non_title_max = max_base_sum + prox_unit * min_title_wf;
                let max_both_title_score = max_base_sum + prox_unit * 3.0;
                let (t_first, t_second, f_first, f_second) = if tm0.df <= tm1.df {
                    (
                        ScoredMeta::with_global_idf(m0.tid, tm0, m0.term_idf),
                        ScoredMeta::with_global_idf(m1.tid, tm1, m1.term_idf),
                        m0,
                        m1,
                    )
                } else {
                    (
                        ScoredMeta::with_global_idf(m1.tid, tm1, m1.term_idf),
                        ScoredMeta::with_global_idf(m0.tid, tm0, m0.term_idf),
                        m1,
                        m0,
                    )
                };
                let mut tc0 = PostingCursor::new(&seg.title_postings_mmap, t_first);
                let mut tc1 = PostingCursor::new(&seg.title_postings_mmap, t_second);
                let mut fc0 = PostingCursor::new(&seg.postings_mmap, f_first);
                let mut fc1 = PostingCursor::new(&seg.postings_mmap, f_second);
                if let Some((lo, _)) = bounds {
                    tc0.advance_to(bp, lo);
                    tc1.advance_to(bp, lo);
                    fc0.advance_to(bp, lo);
                    fc1.advance_to(bp, lo);
                }
                let mut tp0 = DecodedPosBlock::default();
                let mut tp1 = DecodedPosBlock::default();
                let mut fp0 = DecodedPosBlock::default();
                let mut fp1 = DecodedPosBlock::default();
                let mut s0 = Vec::with_capacity(8);
                let mut s1 = Vec::with_capacity(8);
                let mut p_heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
                let mut p_thr = initial_threshold;
                let mut p_eval = 0u64;

                while !tc0.exhausted {
                    let target = tc0.current_doc();
                    if target > hi_bound {
                        break;
                    }
                    let d1 = tc1.advance_to(bp, target);
                    if tc1.exhausted || d1 > hi_bound {
                        break;
                    }
                    if d1 != target {
                        tc0.advance_to(bp, d1);
                        continue;
                    }
                    if doc_passes_filter(
                        target,
                        filter_bm,
                        filter_range,
                        has_tombstones,
                        tombstones,
                    ) {
                        tc0.current_positions(bp, &seg.title_positions_mmap, &mut tp0, &mut s0);
                        tc1.current_positions(bp, &seg.title_positions_mmap, &mut tp1, &mut s1);
                        if let Some(wf) =
                            best_weighted_proximity_masked(&[s0.as_slice(), s1.as_slice()], 0b001)
                        {
                            if wf >= min_title_wf {
                                let p_boost = prox_unit * wf;
                                let has_cut = p_heap.len() == limit || initial_threshold > 0.0;
                                if (!has_cut || max_base_sum + p_boost > p_thr)
                                    && fc0.advance_to(bp, target) == target
                                    && fc1.advance_to(bp, target) == target
                                {
                                    if let (Some(sc0), Some(sc1)) = (
                                        eval_term_doc(
                                            &mut fc0,
                                            &seg.positions_mmap,
                                            &mut fp0,
                                            &mut s0,
                                        ),
                                        eval_term_doc(
                                            &mut fc1,
                                            &seg.positions_mmap,
                                            &mut fp1,
                                            &mut s1,
                                        ),
                                    ) {
                                        p_eval += 1;
                                        push_top_k(
                                            &mut p_heap,
                                            &mut p_thr,
                                            limit,
                                            target,
                                            sc0 + sc1 + p_boost,
                                            None,
                                            true,
                                        );
                                        if p_heap.len() == limit && max_both_title_score <= p_thr {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    tc0.next_doc(bp);
                }
                if (p_heap.len() == limit || initial_threshold > 0.0) && p_thr > non_title_max {
                    return (drain_heap_sorted(p_heap), p_eval);
                }
            }
        }
    }

    // Rare-first AND conjunction pushdown: intersects cursors with `advance_to` and decodes
    // positions ONLY for docs that survive all terms + filter + tombstones + upper-bound pruning.
    if require_all && need_cnt >= 2 {
        let mut resolved_metas: Vec<(&[u8], &[u8], ScoredMeta)> = Vec::with_capacity(need_cnt);
        for &sm in metas {
            if use_title_index {
                let Some(tm) = seg.resolve_title_meta(sm.tid, sm.meta) else {
                    return (Vec::new(), 0);
                };
                resolved_metas.push((
                    &seg.title_postings_mmap[..],
                    &seg.title_positions_mmap[..],
                    ScoredMeta::with_global_idf(sm.tid, tm, sm.term_idf),
                ));
            } else {
                resolved_metas.push((&seg.postings_mmap[..], &seg.positions_mmap[..], sm));
            }
        }
        resolved_metas.sort_unstable_by_key(|(_, _, sm)| sm.meta.df);
        let mut rem_ub: Vec<f32> = vec![0.0; need_cnt];
        let mut acc_ub = 0.0f32;
        for i in (0..need_cnt).rev() {
            rem_ub[i] = acc_ub;
            acc_ub += max_term_ub(resolved_metas[i].2);
        }
        if can_prune && threshold > 0.0 && acc_ub <= threshold {
            return (Vec::new(), 0);
        }
        let mut cursors: Vec<PostingCursor<'_>> = resolved_metas
            .iter()
            .map(|&(p_ref, _, sm)| {
                let mut c = PostingCursor::new(p_ref, sm);
                if let Some((lo, _)) = bounds {
                    c.advance_to(bp, lo);
                }
                c
            })
            .collect();
        let mut pos_caches: Vec<DecodedPosBlock> =
            (0..need_cnt).map(|_| DecodedPosBlock::default()).collect();
        let mut pos_vec: Vec<u32> = Vec::with_capacity(16);

        'and_loop: while !cursors[0].exhausted {
            let mut target = cursors[0].current_doc();
            if target > hi_bound {
                break;
            }
            if need_tc_block && !cursors[0].hdr.has_title_code() {
                let skip_to = cursors[0].hdr.last_doc.saturating_add(1);
                cursors[0].advance_to(bp, skip_to);
                continue;
            }
            let mut aligned = true;
            for c in &mut cursors[1..] {
                let d = c.advance_to(bp, target);
                if c.exhausted || d > hi_bound {
                    break 'and_loop;
                }
                if d != target {
                    target = d;
                    aligned = false;
                    break;
                }
            }
            if !aligned {
                cursors[0].advance_to(bp, target);
                continue;
            }
            if doc_passes_filter(target, filter_bm, filter_range, has_tombstones, tombstones) {
                let prune_active = can_prune
                    && threshold > 0.0
                    && (heap.len() == collect_limit
                        || (!enable_proximity && initial_threshold > 0.0));
                let mut total_sc = 0.0f32;
                let mut all_ok = true;
                for (i, c) in cursors.iter_mut().enumerate() {
                    if let Some(sc) =
                        eval_term_doc(c, resolved_metas[i].1, &mut pos_caches[i], &mut pos_vec)
                    {
                        total_sc += sc;
                        if prune_active && total_sc + rem_ub[i] <= threshold {
                            all_ok = false;
                            break;
                        }
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok {
                    total += 1;
                    if need_bm {
                        matched_bm.insert(target);
                    }
                    if sort_by == SortBy::Relevance {
                        push_top_k(
                            &mut heap,
                            &mut threshold,
                            collect_limit,
                            target,
                            total_sc,
                            None,
                            true,
                        );
                    }
                }
            }
            cursors[0].next_doc(bp);
        }
    } else {
        let mut acc: FxHashMap<u32, (f32, usize)> = FxHashMap::default();
        let mut pos_cache = DecodedPosBlock::default();
        let mut pos_vec: Vec<u32> = Vec::with_capacity(16);
        let single_term = need_cnt == 1;

        for &sm in metas {
            let (postings_ref, positions_ref, active_sm) = if use_title_index {
                let Some(tm) = seg.resolve_title_meta(sm.tid, sm.meta) else {
                    continue;
                };
                (
                    &seg.title_postings_mmap[..],
                    &seg.title_positions_mmap[..],
                    ScoredMeta::with_global_idf(sm.tid, tm, sm.term_idf),
                )
            } else {
                (&seg.postings_mmap[..], &seg.positions_mmap[..], sm)
            };

            let mut cursor = PostingCursor::new(postings_ref, active_sm);
            if let Some((lo, _)) = bounds {
                cursor.advance_to(bp, lo);
            }
            while !cursor.exhausted {
                let d = cursor.current_doc();
                if d > hi_bound {
                    break;
                }
                if need_tc_block && !cursor.hdr.has_title_code() {
                    let skip_to = cursor.hdr.last_doc.saturating_add(1);
                    cursor.advance_to(bp, skip_to);
                    continue;
                }
                // Later docs with an equal score rank lower, so only a higher one matters.
                let full = can_prune
                    && single_term
                    && field_weights.is_none()
                    && heap.len() == collect_limit;
                if full {
                    if active_sm.max_score <= threshold {
                        break;
                    }
                    if cursor.hdr.block_max_score(active_sm.term_idf) <= threshold {
                        let skip_to = cursor.hdr.last_doc.saturating_add(1);
                        cursor.advance_to(bp, skip_to);
                        continue;
                    }
                    if bm25f_score_from_qtf(active_sm.term_idf, cursor.current_packed_tf(bp))
                        <= threshold
                    {
                        cursor.next_doc(bp);
                        continue;
                    }
                }
                if let Some(fbm) = filter_bm {
                    if fbm.range_cardinality(cursor.hdr.first_doc..=cursor.hdr.last_doc) == 0 {
                        let skip_to = cursor.hdr.last_doc.saturating_add(1);
                        cursor.advance_to(bp, skip_to);
                        continue;
                    }
                }
                if doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones) {
                    if let Some(sc) =
                        eval_term_doc(&mut cursor, positions_ref, &mut pos_cache, &mut pos_vec)
                    {
                        if single_term {
                            total += 1;
                            if need_bm {
                                matched_bm.insert(d);
                            }
                            if sort_by == SortBy::Relevance {
                                push_top_k(
                                    &mut heap,
                                    &mut threshold,
                                    collect_limit,
                                    d,
                                    sc,
                                    None,
                                    true,
                                );
                            }
                        } else if sort_by != SortBy::Relevance {
                            if matched_bm.insert(d) {
                                total += 1;
                            }
                        } else {
                            acc.entry(d)
                                .and_modify(|e| {
                                    e.0 += sc;
                                    e.1 += 1;
                                })
                                .or_insert((sc, 1));
                        }
                    }
                }
                cursor.next_doc(bp);
            }
        }

        if !single_term && sort_by == SortBy::Relevance {
            for (d, (sc, cnt)) in acc {
                total += 1;
                if need_bm {
                    matched_bm.insert(d);
                }
                push_top_k(&mut heap, &mut threshold, collect_limit, d, sc, None, cnt == need_cnt);
            }
        }
    }

    let matched_bm = matched_bm.into_bitmap();
    let out = if sort_by == SortBy::Relevance {
        let mut docs = drain_heap_sorted(heap);
        if enable_proximity && need_cnt >= 2 && !docs.is_empty() {
            let idf_sum: f32 = metas.iter().map(|m| m.term_idf).sum();
            let prox_unit = 0.85 * idf_sum;
            let mut cursors: Vec<PostingCursor<'_>> =
                metas.iter().map(|&m| PostingCursor::new(&seg.postings_mmap, m)).collect();
            let mut pcaches: Vec<DecodedPosBlock> =
                (0..metas.len()).map(|_| DecodedPosBlock::default()).collect();
            let mut pvecs: Vec<Vec<u32>> =
                (0..metas.len()).map(|_| Vec::with_capacity(8)).collect();
            docs.sort_unstable_by_key(|sd| sd.doc_id);
            for sd in &mut docs {
                if !sd.all_terms_matched {
                    continue;
                }
                let mut all_ok = true;
                for (i, c) in cursors.iter_mut().enumerate() {
                    if c.advance_to(bp, sd.doc_id) != sd.doc_id {
                        all_ok = false;
                        break;
                    }
                    c.current_positions(bp, &seg.positions_mmap, &mut pcaches[i], &mut pvecs[i]);
                }
                if all_ok {
                    let slices: Vec<&[u32]> = pvecs.iter().map(Vec::as_slice).collect();
                    if let Some(wf) = best_weighted_proximity_masked(&slices, 0b111) {
                        sd.score += prox_unit * wf;
                    }
                }
            }
            docs.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.doc_id.cmp(&b.doc_id)));
            docs.truncate(limit);
        }
        docs
    } else {
        select_sorted_docs(seg, &matched_bm, None, sort_by, limit)
    };

    if let Some(slot) = facet_bm_out {
        *slot = Some(matched_bm);
    }
    (out, total)
}

/// Strict AND across pre-resolved `ScoredMeta` OR-groups (used by both synonym-AND and multi-term
/// infix-AND): every group must match at least one of its terms, taking `max(score)` within each
/// group and summing across groups. Processes the smallest-DF group first and progressively prunes
/// subsequent groups to already-surviving candidate docs + their `[min_doc, max_doc]` range.
#[expect(clippy::too_many_arguments, reason = "group-AND scorer supporting all filters and sorts")]
pub(super) fn search_l1_groups_and(
    seg: &MmapSegment,
    bp: BitPacker4x,
    groups: &[Vec<ScoredMeta>],
    field_mask: FieldMask,
    field_weights: Option<FieldWeights>,
    sort_by: SortBy,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    if groups.is_empty() || groups.iter().any(Vec::is_empty) {
        return (Vec::new(), 0);
    }
    let fw_sanitized = field_weights.map(FieldWeights::sanitized);
    let body_weight_zero = fw_sanitized.is_some_and(|fw| fw.body <= 0.0);
    let need_pos =
        fw_sanitized.is_some() || matches!(field_mask, FieldMask::Code | FieldMask::Body);
    let has_tombstones = !tombstones.is_empty();
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let mut pos_cache = DecodedPosBlock::default();
    let mut pos_vec: Vec<u32> = Vec::with_capacity(16);

    // Order groups by total estimated DF ascending so the rarest group seeds `acc`.
    let mut order: Vec<usize> = (0..groups.len()).collect();
    order.sort_unstable_by_key(|&gi| groups[gi].iter().map(|m| u64::from(m.meta.df)).sum::<u64>());

    let mut acc: FxHashMap<u32, f32> = FxHashMap::default();
    let mut acc_docs: Vec<u32> = Vec::new();
    let mut min_acc = u32::MAX;
    let mut max_acc = 0u32;

    for (step, &gi) in order.iter().enumerate() {
        let lo_bound = if step == 0 {
            bounds.map(|(lo, _)| lo)
        } else {
            Some(bounds.map_or(min_acc, |(lo, _)| lo.max(min_acc)))
        };
        let hi_bound = if step == 0 {
            bounds.map_or(u32::MAX, |(_, hi)| hi)
        } else {
            bounds.map_or(max_acc, |(_, hi)| hi.min(max_acc))
        };
        let mut gmap: FxHashMap<u32, f32> = if step == 0 {
            FxHashMap::default()
        } else {
            FxHashMap::with_capacity_and_hasher(acc.len().min(256), rustc_hash::FxBuildHasher)
        };

        for &sm in &groups[gi] {
            let gidf = sm.term_idf;
            let mut cursor = PostingCursor::new(&seg.postings_mmap, sm);
            let mut score_current = |cursor: &mut PostingCursor<'_>, d: u32| {
                let qtf = cursor.current_packed_tf(bp);
                let quick_ok = match field_mask {
                    FieldMask::All | FieldMask::Body => true,
                    FieldMask::TitleAndCode | FieldMask::Code => (qtf & 1) != 0,
                    FieldMask::Title => (qtf & 2) != 0,
                };
                if quick_ok && !((qtf & 1) == 0 && body_weight_zero) {
                    let sc_opt = if need_pos {
                        cursor.current_positions(
                            bp,
                            &seg.positions_mmap,
                            &mut pos_cache,
                            &mut pos_vec,
                        );
                        let (tf_t, tf_c, tf_b) = count_field_tfs(&pos_vec);
                        let mask_ok = match field_mask {
                            FieldMask::All => true,
                            FieldMask::TitleAndCode => tf_t > 0 || tf_c > 0,
                            FieldMask::Title => tf_t > 0,
                            FieldMask::Code => tf_c > 0,
                            FieldMask::Body => tf_b > 0,
                        };
                        if !mask_ok {
                            None
                        } else if let Some(fw) = fw_sanitized {
                            let s = bm25f_weighted_score(gidf, tf_t, tf_c, tf_b, fw);
                            (s > 0.0).then_some(s)
                        } else {
                            Some(bm25f_score_from_qtf(gidf, qtf))
                        }
                    } else {
                        Some(bm25f_score_from_qtf(gidf, qtf))
                    };
                    if let Some(sc) = sc_opt {
                        gmap.entry(d).and_modify(|e| *e = e.max(sc)).or_insert(sc);
                    }
                }
            };

            // Sparse-seed fast path: when surviving candidates are much sparser than this term's
            // posting list, seek directly to each sorted candidate doc via skip tables instead of
            // linearly scanning the entire posting list.
            if step > 0 && acc_docs.len().saturating_mul(8) < sm.meta.df as usize {
                for &target in &acc_docs {
                    if target > hi_bound {
                        break;
                    }
                    let landed = cursor.advance_to(bp, target);
                    if landed == u32::MAX {
                        break;
                    }
                    if landed == target {
                        score_current(&mut cursor, target);
                    }
                }
            } else {
                if let Some(lo) = lo_bound {
                    cursor.advance_to(bp, lo);
                }
                while !cursor.exhausted {
                    let d = cursor.current_doc();
                    if d > hi_bound {
                        break;
                    }
                    let candidate_ok = if step == 0 {
                        doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones)
                    } else {
                        acc.contains_key(&d)
                    };
                    if candidate_ok {
                        score_current(&mut cursor, d);
                    }
                    cursor.next_doc(bp);
                }
            }
        }

        if gmap.is_empty() {
            return (Vec::new(), 0);
        }
        if step == 0 {
            acc_docs.clear();
            acc_docs.reserve(gmap.len());
            for &d in gmap.keys() {
                acc_docs.push(d);
            }
            acc_docs.sort_unstable();
            min_acc = acc_docs[0];
            max_acc = *acc_docs.last().unwrap();
            acc = gmap;
        } else {
            acc_docs.clear();
            acc.retain(|&d, total_sc| {
                if let Some(&gsc) = gmap.get(&d) {
                    *total_sc += gsc;
                    acc_docs.push(d);
                    true
                } else {
                    false
                }
            });
            if acc.is_empty() {
                return (Vec::new(), 0);
            }
            acc_docs.sort_unstable();
            min_acc = acc_docs[0];
            max_acc = *acc_docs.last().unwrap();
        }
    }

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let total_hits = acc.len() as u64;
    let need_bm = sort_by != SortBy::Relevance || facet_bm_out.is_some();
    let mut facet_acc = need_bm.then(RoaringBitmap::new);

    for (&d, &total_sc) in &acc {
        if let Some(ref mut fbm) = facet_acc {
            fbm.insert(d);
        }
        if sort_by == SortBy::Relevance {
            push_top_k(&mut heap, &mut threshold, limit, d, total_sc, None, true);
        }
    }
    let out = if sort_by == SortBy::Relevance {
        drain_heap_sorted(heap)
    } else {
        select_sorted_docs(seg, facet_acc.as_ref().unwrap(), None, sort_by, limit)
    };
    if let (Some(slot), Some(bm)) = (facet_bm_out, facet_acc) {
        *slot = Some(bm);
    }
    (out, total_hits)
}

/// Strict AND across synonym groups: every group must match at least one of its stems.
/// Supports all `FieldMask` variants, query-time `FieldWeights`, and custom `SortBy`.
#[expect(clippy::too_many_arguments, reason = "synonym-group AND scorer")]
pub(super) fn search_l1_synonym_and(
    seg: &MmapSegment,
    bp: BitPacker4x,
    groups: &[Vec<String>],
    flat_stems: &[String],
    global_idfs: &[f32],
    field_mask: FieldMask,
    field_weights: Option<FieldWeights>,
    sort_by: SortBy,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let mut resolved_groups: Vec<Vec<ScoredMeta>> = Vec::with_capacity(groups.len());
    for g in groups {
        let mut gms = Vec::with_capacity(g.len());
        for st in g {
            let Some((tid, meta)) = seg.dict.lookup_term(st) else {
                continue;
            };
            let gidf = flat_stems
                .iter()
                .position(|s| s == st)
                .map_or_else(|| idf(seg.meta.doc_count.max(1), meta.df), |i| global_idfs[i]);
            gms.push(ScoredMeta::with_global_idf(tid, meta, gidf));
        }
        if gms.is_empty() {
            return (Vec::new(), 0);
        }
        resolved_groups.push(gms);
    }
    search_l1_groups_and(
        seg,
        bp,
        &resolved_groups,
        field_mask,
        field_weights,
        sort_by,
        filter_bm,
        filter_range,
        tombstones,
        limit,
        facet_bm_out,
    )
}

#[expect(clippy::too_many_arguments, reason = "internal query execution helper")]
pub(super) fn search_l1_metas_scored(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    require_all: bool,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    need_exact_total: bool,
    enable_proximity_boost: bool,
    mut facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    if metas.is_empty() {
        return (Vec::new(), 0);
    }

    let inline_2_prox = enable_proximity_boost
        && metas.len() == 2
        && !need_exact_total
        && field_mask != FieldMask::TitleAndCode
        && facet_bm_out.is_none();
    let collect_limit = if enable_proximity_boost && metas.len() >= 2 && !inline_2_prox {
        limit.max(64)
    } else {
        limit
    };
    // Proximity boost can add up to `0.85 * idf_sum * 3.0` to any all-terms hit, so subtract
    // that upper bound before seeding base BMW/AND pruning (except inline 2-term OR/AND, which
    // computes exact proximity scores inline against the full `initial_threshold`).
    let base_threshold = if enable_proximity_boost
        && metas.len() >= 2
        && !inline_2_prox
        && initial_threshold > 0.0
    {
        let idf_sum: f32 = metas.iter().map(|sm| sm.term_idf).sum();
        (initial_threshold - 0.85 * idf_sum * 3.0).max(0.0)
    } else {
        initial_threshold
    };

    let (mut scored_docs, total) = if metas.len() == 1 {
        search_single_term(
            seg,
            &seg.postings_mmap,
            bp,
            metas[0],
            field_mask,
            filter_bm,
            filter_range,
            tombstones,
            collect_limit,
            base_threshold,
            need_exact_total,
            &mut facet_bm_out,
        )
    } else if !require_all {
        // Broad OR expansions (`> 64` terms, e.g. `*ab*` or `a*`) use the binary-heap DAAT
        // merger (`O(N log K)`) instead of BMW's linear cursor array (`O(N * K)`).
        if need_exact_total
            || field_mask == FieldMask::TitleAndCode
            || facet_bm_out.is_some()
            || metas.len() > 64
        {
            search_or_exact(
                seg,
                bp,
                metas,
                field_mask,
                filter_bm,
                filter_range,
                tombstones,
                collect_limit,
                &mut facet_bm_out,
            )
        } else if metas.len() == 2 {
            // Specialized zero-allocation 2-term BMW fast path with exact inline proximity
            // scoring (single cursor pass, heap size `limit`, exact early exit on Q3).
            search_or_bmw_2(
                seg,
                bp,
                metas[0],
                metas[1],
                filter_bm,
                filter_range,
                tombstones,
                collect_limit,
                base_threshold,
                inline_2_prox,
            )
        } else {
            search_or_bmw(
                seg,
                bp,
                metas,
                filter_bm,
                filter_range,
                tombstones,
                collect_limit,
                base_threshold,
            )
        }
    } else if metas.len() == 2
        && !need_exact_total
        && field_mask != FieldMask::TitleAndCode
        && facet_bm_out.is_none()
    {
        search_and_2(
            seg,
            bp,
            metas[0],
            metas[1],
            filter_bm,
            filter_range,
            tombstones,
            collect_limit,
            base_threshold,
            inline_2_prox,
        )
    } else {
        search_and(
            seg,
            bp,
            metas,
            field_mask,
            filter_bm,
            filter_range,
            tombstones,
            collect_limit,
            base_threshold,
            need_exact_total,
            &mut facet_bm_out,
        )
    };

    // Exact title-weighted proximity boost with two-pass title-first priority, precomputed
    // `field_flags` pruning (zero TF re-decodes), and thread-local reusable position buffers.
    if enable_proximity_boost
        && !inline_2_prox
        && metas.len() >= 2
        && metas.len() <= 16
        && !scored_docs.is_empty()
    {
        let mut kth_cutoff = if scored_docs.len() >= limit {
            scored_docs[limit - 1].score.max(initial_threshold)
        } else {
            initial_threshold
        };
        let idf_sum: f32 = metas.iter().map(|sm| sm.term_idf).sum();
        let field_max_w = |flags: u8| -> f32 {
            if (flags & 2) != 0 {
                3.0
            } else if (flags & 1) != 0 {
                2.0
            } else {
                1.0
            }
        };
        let mut title_docs: Vec<(u32, usize)> = Vec::new();
        let mut other_docs: Vec<(u32, usize)> = Vec::new();
        for (i, sd) in scored_docs.iter().enumerate() {
            if !sd.all_terms_matched {
                continue;
            }
            let max_w = field_max_w(sd.field_flags);
            if sd.score + 0.85 * idf_sum * max_w < kth_cutoff {
                continue;
            }
            if (sd.field_flags & 2) != 0 {
                title_docs.push((sd.doc_id, i));
            } else {
                other_docs.push((sd.doc_id, i));
            }
        }
        if !title_docs.is_empty() || !other_docs.is_empty() {
            let mut top_scores: BinaryHeap<std::cmp::Reverse<u32>> =
                BinaryHeap::with_capacity(limit + 1);
            for sd in scored_docs.iter().take(limit) {
                top_scores.push(std::cmp::Reverse(sd.score.to_bits()));
            }
            title_docs.sort_unstable_by_key(|&(doc_id, _)| doc_id);
            other_docs.sort_unstable_by_key(|&(doc_id, _)| doc_id);

            if metas.len() == 2 {
                let (m0, m1) = if metas[0].meta.df <= metas[1].meta.df {
                    (metas[0], metas[1])
                } else {
                    (metas[1], metas[0])
                };
                POS_SCRATCH.with(|cell| {
                    let mut pool = cell.borrow_mut();
                    let PosScratchPool { caches, vecs } = &mut *pool;
                    let (caches_l, caches_r) = caches.split_at_mut(1);
                    let (vecs_l, vecs_r) = vecs.split_at_mut(1);
                    let (p0, p1) = (&mut caches_l[0], &mut caches_r[0]);
                    let (s0, s1) = (&mut vecs_l[0], &mut vecs_r[0]);
                    // Pass 1: score title-match candidates first so `kth_cutoff` rises immediately.
                    // Pass 2: skip all body/code candidates when none can beat the raised cutoff.
                    for docs in [&title_docs, &other_docs] {
                        let any_live = docs.iter().any(|&(_, sd_idx)| {
                            let sd = scored_docs[sd_idx];
                            sd.score + 0.85 * idf_sum * field_max_w(sd.field_flags) >= kth_cutoff
                        });
                        if !any_live {
                            continue;
                        }
                        let mut c0 = PostingCursor::new(&seg.postings_mmap, m0);
                        let mut c1 = PostingCursor::new(&seg.postings_mmap, m1);
                        for &(doc_id, sd_idx) in docs {
                            let sd = scored_docs[sd_idx];
                            let base_sc = sd.score;
                            let max_w = field_max_w(sd.field_flags);
                            if kth_cutoff > 0.0 && base_sc + 0.85 * idf_sum * max_w < kth_cutoff {
                                continue;
                            }
                            if c0.advance_to(bp, doc_id) != doc_id
                                || c1.advance_to(bp, doc_id) != doc_id
                            {
                                continue;
                            }
                            let both_title = (sd.field_flags & 2) != 0;
                            let both_tc = (sd.field_flags & 1) != 0;
                            let allowed_fields =
                                u8::from(both_title) | (u8::from(both_tc) << 1) | 0b100;
                            c0.current_positions(bp, &seg.positions_mmap, p0, s0);
                            c1.current_positions(bp, &seg.positions_mmap, p1, s1);
                            if let Some(wf) = best_weighted_proximity_masked(
                                &[s0.as_slice(), s1.as_slice()],
                                allowed_fields,
                            ) {
                                let new_sc = base_sc + 0.85 * idf_sum * wf;
                                scored_docs[sd_idx].score = new_sc;
                                update_kth_cutoff(
                                    &mut top_scores,
                                    &mut kth_cutoff,
                                    limit,
                                    new_sc,
                                    base_sc,
                                );
                            }
                        }
                    }
                });
            } else {
                let mut df_order = [0usize; 16];
                for (i, slot) in df_order.iter_mut().enumerate().take(metas.len()) {
                    *slot = i;
                }
                df_order[..metas.len()].sort_unstable_by_key(|&i| metas[i].meta.df);
                let mut pos_caches: Vec<DecodedPosBlock> =
                    (0..metas.len()).map(|_| DecodedPosBlock::default()).collect();
                let mut pos_scratch: Vec<Vec<u32>> =
                    (0..metas.len()).map(|_| Vec::with_capacity(8)).collect();

                for docs in [&title_docs, &other_docs] {
                    let any_live = docs.iter().any(|&(_, sd_idx)| {
                        let sd = scored_docs[sd_idx];
                        sd.score + 0.85 * idf_sum * field_max_w(sd.field_flags) >= kth_cutoff
                    });
                    if !any_live {
                        continue;
                    }
                    let mut cursors: Vec<PostingCursor<'_>> = metas
                        .iter()
                        .map(|&sm| PostingCursor::new(&seg.postings_mmap, sm))
                        .collect();
                    for &(doc_id, sd_idx) in docs {
                        let sd = scored_docs[sd_idx];
                        let base_sc = sd.score;
                        let max_w = field_max_w(sd.field_flags);
                        if kth_cutoff > 0.0 && base_sc + 0.85 * idf_sum * max_w < kth_cutoff {
                            continue;
                        }
                        let mut all_have = true;
                        for &i in &df_order[..metas.len()] {
                            if cursors[i].advance_to(bp, doc_id) != doc_id {
                                all_have = false;
                                break;
                            }
                        }
                        if !all_have {
                            continue;
                        }
                        let all_title = (sd.field_flags & 2) != 0;
                        let all_tc = (sd.field_flags & 1) != 0;
                        let allowed_fields = u8::from(all_title) | (u8::from(all_tc) << 1) | 0b100;
                        for &i in &df_order[..metas.len()] {
                            cursors[i].current_positions(
                                bp,
                                &seg.positions_mmap,
                                &mut pos_caches[i],
                                &mut pos_scratch[i],
                            );
                        }
                        let mut slices = [&[][..]; 16];
                        for (i, v) in pos_scratch.iter().enumerate() {
                            slices[i] = v.as_slice();
                        }
                        if let Some(wf) =
                            best_weighted_proximity_masked(&slices[..metas.len()], allowed_fields)
                        {
                            let new_sc = base_sc + 0.85 * idf_sum * wf;
                            scored_docs[sd_idx].score = new_sc;
                            update_kth_cutoff(
                                &mut top_scores,
                                &mut kth_cutoff,
                                limit,
                                new_sc,
                                base_sc,
                            );
                        }
                    }
                }
            }
            scored_docs
                .sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.doc_id.cmp(&b.doc_id)));
        }
        scored_docs.truncate(limit);
    }

    (scored_docs, total)
}

#[expect(clippy::too_many_arguments, reason = "internal single-term scorer")]
pub(super) fn search_single_term(
    seg: &MmapSegment,
    postings: &[u8],
    bp: BitPacker4x,
    sm: ScoredMeta,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let meta = sm.meta;
    let term_idf = sm.term_idf;
    let has_filter = filter_bm.is_some() || filter_range.is_some();

    if meta.is_pulsed() {
        let d = meta.pulsed_doc();
        let qtf = meta.pulsed_tf();
        if (field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0)
            || !doc_passes_filter(d, filter_bm, filter_range, !tombstones.is_empty(), tombstones)
        {
            return (Vec::new(), 0);
        }
        let sc = bm25f_score_from_qtf(term_idf, qtf);
        if facet_bm_out.is_none()
            && !need_exact_total
            && initial_threshold > 0.0
            && sc <= initial_threshold
        {
            return (Vec::new(), 1);
        }
        if let Some(slot) = facet_bm_out.as_deref_mut() {
            let mut bm = RoaringBitmap::new();
            bm.insert(d);
            *slot = Some(bm);
        }
        return (
            vec![ScoredDoc {
                doc_id: d,
                score: sc,
                body_pos: None,
                all_terms_matched: true,
                field_flags: (qtf & 3) as u8,
            }],
            1,
        );
    }

    let bcnt = meta.block_count();
    let full_slice = &postings[meta.postings_offset as usize
        ..meta.postings_offset as usize + meta.postings_len() as usize];
    let sbytes = skip_table_bytes(bcnt);
    let split = full_slice.len().saturating_sub(sbytes);
    let slice = &full_slice[..split];
    let num_skips = skip_entries_count(bcnt);
    let skip_table = &full_slice[split..split + num_skips * SKIP_ENTRY_BYTES];
    let stride_max_qtfs = &full_slice[split + num_skips * SKIP_ENTRY_BYTES..];

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = initial_threshold;
    let mut threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
    let seeded = initial_threshold > 0.0;
    let mut docs_buf = [0u32; BLOCK_LEN];
    let mut tfs_buf = [0u32; BLOCK_LEN];
    let mut facet_acc = facet_bm_out.is_some().then(|| DocCollector::new(seg, u64::from(meta.df)));
    let has_tombstones = !tombstones.is_empty();

    let fast_tomb_total = if field_mask == FieldMask::All
        && !has_filter
        && facet_acc.is_none()
        && has_tombstones
        && tombstones.len() * 8 < u64::from(meta.df)
    {
        let mut tc = PostingCursor::new(postings, sm);
        let mut dead = 0u64;
        tombstones.for_each_sorted(|td| {
            if tc.advance_to(bp, td) == td {
                dead += 1;
                true
            } else {
                !tc.exhausted
            }
        });
        Some(u64::from(meta.df).saturating_sub(dead))
    } else {
        None
    };

    // An unfiltered count comes from the dictionary. Any other exact count has to visit every match.
    let count_known = field_mask == FieldMask::All
        && !has_filter
        && (!has_tombstones || fast_tomb_total.is_some());
    let can_skip_by_score = facet_acc.is_none() && (!need_exact_total || count_known);
    let mut matched_count = if let Some(exact) = fast_tomb_total {
        exact
    } else if field_mask == FieldMask::All && !has_filter && !has_tombstones {
        u64::from(meta.df)
    } else {
        0u64
    };
    if can_skip_by_score && seeded && sm.max_score <= threshold {
        return (Vec::new(), matched_count);
    }
    let count_each = fast_tomb_total.is_none()
        && (field_mask == FieldMask::TitleAndCode || has_filter || has_tombstones);

    // Contiguous-range ACL fast path: jumps directly to `lo` via skip table and scans ONLY `[lo, hi]`.
    if let Some((lo, hi)) = filter_range {
        let mut cursor = PostingCursor::new(postings, sm);
        if cursor.advance_to(bp, lo) <= hi {
            loop {
                let hdr = cursor.hdr;
                if hdr.first_doc > hi {
                    break;
                }
                if field_mask == FieldMask::TitleAndCode && !hdr.has_title_code() {
                    if hdr.last_doc >= hi || !cursor.advance_block() {
                        break;
                    }
                    continue;
                }
                let fully_inside = hdr.first_doc >= lo && hdr.last_doc <= hi;
                let non_competitive =
                    (seeded || heap.len() == limit) && hdr.block_max_score(term_idf) <= threshold;
                if fully_inside
                    && non_competitive
                    && field_mask == FieldMask::All
                    && !has_tombstones
                    && facet_acc.is_none()
                {
                    if count_each {
                        matched_count += hdr.count() as u64;
                    }
                    if hdr.last_doc >= hi || !cursor.advance_block() {
                        break;
                    }
                    continue;
                }
                let cnt = hdr.count();
                let payload = &cursor.postings_slice[cursor.block_offset + hdr.header_bytes()..];
                decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                let need_score = !(non_competitive && field_mask == FieldMask::All);
                if need_score {
                    decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
                }
                let start_i =
                    if fully_inside { 0 } else { docs_buf[..cnt].partition_point(|&d| d < lo) };
                for i in start_i..cnt {
                    let d = docs_buf[i];
                    if !fully_inside && d > hi {
                        break;
                    }
                    if need_score && field_mask == FieldMask::TitleAndCode && (tfs_buf[i] & 1) == 0
                    {
                        continue;
                    }
                    if has_tombstones && tombstones.contains(d) {
                        continue;
                    }
                    if count_each {
                        matched_count += 1;
                    }
                    if let Some(ref mut acc) = facet_acc {
                        acc.insert(d);
                    }
                    if need_score {
                        push_top_k(
                            &mut heap,
                            &mut threshold,
                            limit,
                            d,
                            bm25f_score_from_qtf(term_idf, tfs_buf[i]),
                            None,
                            true,
                        );
                    }
                }
                if can_skip_by_score && (seeded || heap.len() == limit) && sm.max_score <= threshold
                {
                    break;
                }
                if hdr.last_doc >= hi || !cursor.advance_block() {
                    break;
                }
            }
        }
        if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
            *slot = Some(bm.into_bitmap());
        }
        return (drain_heap_sorted(heap), matched_count);
    }

    if let Some(fbm) = filter_bm {
        if fbm.len() * 2 < u64::from(meta.df) {
            let mut cursor = PostingCursor::new(postings, sm);
            for fd in fbm {
                if cursor.advance_to(bp, fd) == fd {
                    if has_tombstones && tombstones.contains(fd) {
                        continue;
                    }
                    if field_mask == FieldMask::All
                        && (seeded || heap.len() == limit)
                        && cursor.hdr.block_max_score(term_idf) <= threshold
                    {
                        matched_count += 1;
                        if let Some(ref mut acc) = facet_acc {
                            acc.insert(fd);
                        }
                        continue;
                    }
                    let qtf = cursor.current_packed_tf(bp);
                    if field_mask == FieldMask::All || (qtf & 1) != 0 {
                        matched_count += 1;
                        if let Some(ref mut acc) = facet_acc {
                            acc.insert(fd);
                        }
                        push_top_k(
                            &mut heap,
                            &mut threshold,
                            limit,
                            fd,
                            bm25f_score_from_qtf(term_idf, qtf),
                            None,
                            true,
                        );
                    }
                } else if cursor.exhausted {
                    break;
                }
            }
            if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
                *slot = Some(bm.into_bitmap());
            }
            return (drain_heap_sorted(heap), matched_count);
        }
    }

    let mut off = 0usize;
    let mut prev_last = 0u32;
    let mut blk_i = 0u32;
    let unfiltered_fast = filter_bm.is_none()
        && field_mask == FieldMask::All
        && !has_tombstones
        && !count_each
        && facet_acc.is_none();
    while blk_i < bcnt {
        let has_cutoff = seeded || heap.len() == limit;
        // Exact early exit: once `limit` hits reach `sm.max_score`, no later ascending doc can win.
        if can_skip_by_score && has_cutoff && sm.max_score <= threshold {
            break;
        }
        // Stride-level Block-Max & Title/Code skipping: jump 32 blocks at a time in 1 byte compare
        // whenever no block in the stride can match or beat `threshold_q6`.
        if num_skips > 0
            && blk_i.is_multiple_of(SKIP_STRIDE)
            && ((can_skip_by_score && has_cutoff) || field_mask == FieldMask::TitleAndCode)
        {
            let cur_stride = (blk_i / SKIP_STRIDE) as usize;
            let mut next_stride = cur_stride;
            while next_stride < stride_max_qtfs.len() {
                let sm = stride_max_qtfs[next_stride];
                let skip_tc =
                    field_mask == FieldMask::TitleAndCode && (sm & STRIDE_HAS_TITLE_CODE) == 0;
                let skip_sc =
                    can_skip_by_score && has_cutoff && (sm & STRIDE_MAX_QTF_MASK) <= threshold_q6;
                if skip_tc || skip_sc {
                    next_stride += 1;
                } else {
                    break;
                }
            }
            if next_stride >= stride_max_qtfs.len() {
                break;
            }
            if next_stride > cur_stride {
                let s_off = (next_stride - 1) * SKIP_ENTRY_BYTES;
                prev_last = u32::from_le_bytes(skip_table[s_off..s_off + 4].try_into().unwrap());
                off = u32::from_le_bytes(skip_table[s_off + 8..s_off + 12].try_into().unwrap())
                    as usize;
                blk_i = (next_stride as u32) * SKIP_STRIDE;
            }
        }
        let hdr = BlockHeader::read_from(&slice[off..], prev_last, blk_i == 0);
        prev_last = hdr.last_doc;
        let payload = &slice[off + hdr.header_bytes()..];
        off += hdr.total_bytes(payload);
        blk_i += 1;

        if field_mask == FieldMask::TitleAndCode && !hdr.has_title_code() {
            continue;
        }
        let non_competitive = has_cutoff && hdr.max_qtf <= threshold_q6;
        if can_skip_by_score && non_competitive {
            continue;
        }
        if unfiltered_fast {
            let cnt = hdr.count();
            decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
            let mut docs_ready = false;
            let is_consec = hdr.is_consecutive();
            let mut prev_thr = threshold;
            let mut cutoff = has_cutoff;
            for (i, &qtf) in tfs_buf.iter().enumerate().take(cnt) {
                if cutoff && (qtf >> 2) <= u32::from(threshold_q6) {
                    continue;
                }
                let d = if is_consec {
                    hdr.first_doc + i as u32
                } else {
                    if !docs_ready {
                        decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                        docs_ready = true;
                    }
                    docs_buf[i]
                };
                push_top_k(
                    &mut heap,
                    &mut threshold,
                    limit,
                    d,
                    bm25f_score_from_qtf(term_idf, qtf),
                    None,
                    true,
                );
                if !cutoff && heap.len() == limit {
                    cutoff = true;
                    prev_thr = threshold;
                    threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                } else if threshold.to_bits() != prev_thr.to_bits() {
                    prev_thr = threshold;
                    threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                }
            }
            continue;
        }
        if let Some(fbm) = filter_bm {
            let rc = fbm.range_cardinality(hdr.first_doc..=hdr.last_doc);
            if rc == 0 {
                continue;
            }
            if non_competitive
                && hdr.is_consecutive()
                && field_mask == FieldMask::All
                && !has_tombstones
                && facet_acc.is_none()
            {
                matched_count += rc;
                continue;
            }

            let cnt = hdr.count();
            let need_score = !(non_competitive && field_mask == FieldMask::All);
            if rc < (cnt as u64) * 4 {
                decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                if need_score {
                    decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
                }
                let mut p = 0usize;
                for fd in fbm.range(hdr.first_doc..=hdr.last_doc) {
                    while p < cnt && docs_buf[p] < fd {
                        p += 1;
                    }
                    if p >= cnt {
                        break;
                    }
                    if docs_buf[p] == fd {
                        let slot = p;
                        p += 1;
                        if need_score
                            && field_mask == FieldMask::TitleAndCode
                            && (tfs_buf[slot] & 1) == 0
                        {
                            continue;
                        }
                        if has_tombstones && tombstones.contains(fd) {
                            continue;
                        }
                        if count_each {
                            matched_count += 1;
                        }
                        if let Some(ref mut acc) = facet_acc {
                            acc.insert(fd);
                        }
                        if need_score {
                            let prev_thr = threshold;
                            push_top_k(
                                &mut heap,
                                &mut threshold,
                                limit,
                                fd,
                                bm25f_score_from_qtf(term_idf, tfs_buf[slot]),
                                None,
                                true,
                            );
                            if threshold.to_bits() != prev_thr.to_bits() {
                                threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                            }
                        }
                    }
                }
            } else if need_score
                && !need_exact_total
                && facet_acc.is_none()
                && field_mask == FieldMask::All
            {
                // Broad filter + top-K only: check `qtf > threshold_q6` BEFORE decoding docs or
                // probing `fbm.contains(d)`, avoiding O(N) `fbm.range` scans on sparse blocks.
                decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
                let mut docs_ready = false;
                let is_consec = hdr.is_consecutive();
                let mut cutoff = has_cutoff;
                for (i, &qtf) in tfs_buf.iter().enumerate().take(cnt) {
                    if cutoff && (qtf >> 2) <= u32::from(threshold_q6) {
                        continue;
                    }
                    let d = if is_consec {
                        hdr.first_doc + i as u32
                    } else {
                        if !docs_ready {
                            decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                            docs_ready = true;
                        }
                        docs_buf[i]
                    };
                    if !fbm.contains(d) || (has_tombstones && tombstones.contains(d)) {
                        continue;
                    }
                    matched_count += 1;
                    let prev_thr = threshold;
                    push_top_k(
                        &mut heap,
                        &mut threshold,
                        limit,
                        d,
                        bm25f_score_from_qtf(term_idf, qtf),
                        None,
                        true,
                    );
                    if !cutoff && heap.len() == limit {
                        cutoff = true;
                        threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                    } else if threshold.to_bits() != prev_thr.to_bits() {
                        threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                    }
                }
            } else {
                decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                if need_score {
                    decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
                }
                for i in 0..cnt {
                    let d = docs_buf[i];
                    if need_score && field_mask == FieldMask::TitleAndCode && (tfs_buf[i] & 1) == 0
                    {
                        continue;
                    }
                    if !fbm.contains(d) || (has_tombstones && tombstones.contains(d)) {
                        continue;
                    }
                    if count_each {
                        matched_count += 1;
                    }
                    if let Some(ref mut acc) = facet_acc {
                        acc.insert(d);
                    }
                    if need_score {
                        let prev_thr = threshold;
                        push_top_k(
                            &mut heap,
                            &mut threshold,
                            limit,
                            d,
                            bm25f_score_from_qtf(term_idf, tfs_buf[i]),
                            None,
                            true,
                        );
                        if threshold.to_bits() != prev_thr.to_bits() {
                            threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                        }
                    }
                }
            }
            continue;
        }

        let cnt = hdr.count();
        if has_tombstones
            && field_mask == FieldMask::All
            && !need_exact_total
            && facet_acc.is_none()
        {
            // Fast tombstone / exclusion-only path for top-K: filter by `qtf > threshold_q6`
            // BEFORE decoding docs or probing `tombstones.contains(d)`.
            decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
            let mut docs_ready = false;
            let is_consec = hdr.is_consecutive();
            let mut cutoff = has_cutoff;
            for (i, &qtf) in tfs_buf.iter().enumerate().take(cnt) {
                if cutoff && (qtf >> 2) <= u32::from(threshold_q6) {
                    continue;
                }
                let d = if is_consec {
                    hdr.first_doc + i as u32
                } else {
                    if !docs_ready {
                        decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                        docs_ready = true;
                    }
                    docs_buf[i]
                };
                if tombstones.contains(d) {
                    continue;
                }
                if count_each {
                    matched_count += 1;
                }
                let prev_thr = threshold;
                push_top_k(
                    &mut heap,
                    &mut threshold,
                    limit,
                    d,
                    bm25f_score_from_qtf(term_idf, qtf),
                    None,
                    true,
                );
                if !cutoff && heap.len() == limit {
                    cutoff = true;
                    threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                } else if threshold.to_bits() != prev_thr.to_bits() {
                    threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                }
            }
            continue;
        }
        decode_block_docs(bp, &hdr, payload, &mut docs_buf);
        let need_score = !(non_competitive && field_mask == FieldMask::All);
        if need_score {
            decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
        }
        for i in 0..cnt {
            let d = docs_buf[i];
            if need_score && field_mask == FieldMask::TitleAndCode && (tfs_buf[i] & 1) == 0 {
                continue;
            }
            if has_tombstones && tombstones.contains(d) {
                continue;
            }
            if count_each {
                matched_count += 1;
            }
            if let Some(ref mut fbm) = facet_acc {
                fbm.insert(d);
            }
            if need_score {
                let prev_thr = threshold;
                push_top_k(
                    &mut heap,
                    &mut threshold,
                    limit,
                    d,
                    bm25f_score_from_qtf(term_idf, tfs_buf[i]),
                    None,
                    true,
                );
                if threshold.to_bits() != prev_thr.to_bits() {
                    threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                }
            }
        }
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm.into_bitmap());
    }

    (drain_heap_sorted(heap), matched_count)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TitlePass1Outcome {
    /// `threshold > non_title_max`: top-K is mathematically exact, skip Pass 2 completely.
    ExactDone,
    /// Pass 1 scored every `both_title` doc exactly; run Pass 2 skipping `both_title` docs.
    RunPass2SkipTitle,
    /// At least one `both_title` doc had `wf_title < 2.0` (code/body proximity could win);
    /// heap was reset so Pass 2 evaluates all docs accurately.
    RunPass2Full,
}

/// Exact title-first Pass 1 for 2-term inline-proximity OR/AND: reads the compact title-only
/// posting/position streams (`title_postings.bin` / `title_positions.bin`) directly so Pass 1
/// never scans body-only postings.
#[expect(clippy::too_many_arguments, reason = "shared title-first pass for 2-term OR and AND")]
pub(super) fn run_title_pair_pass1(
    seg: &MmapSegment,
    bp: BitPacker4x,
    m0: ScoredMeta,
    m1: ScoredMeta,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    prox_unit: f32,
    max_prox_3: f32,
    p0: &mut DecodedPosBlock,
    p1: &mut DecodedPosBlock,
    s0: &mut Vec<u32>,
    s1: &mut Vec<u32>,
    heap: &mut BinaryHeap<ScoredDoc>,
    threshold: &mut f32,
    eval_count: &mut u64,
) -> TitlePass1Outcome {
    let seeded = initial_threshold > 0.0;
    let (Some(tm0), Some(tm1)) =
        (seg.resolve_title_meta(m0.tid, m0.meta), seg.resolve_title_meta(m1.tid, m1.meta))
    else {
        return TitlePass1Outcome::RunPass2SkipTitle;
    };
    let sm0 = ScoredMeta::with_global_idf(m0.tid, tm0, m0.term_idf);
    let sm1 = ScoredMeta::with_global_idf(m1.tid, tm1, m1.term_idf);
    let (rare, common) = if sm0.meta.df <= sm1.meta.df { (sm0, sm1) } else { (sm1, sm0) };
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let mut c0 = PostingCursor::new(&seg.title_postings_mmap, rare);
    let mut c1 = PostingCursor::new(&seg.title_postings_mmap, common);
    if let Some((lo, _)) = bounds {
        c0.advance_to(bp, lo);
        c1.advance_to(bp, lo);
    }
    let has_tombstones = !tombstones.is_empty();
    let max_pair = c0.term_max_score + c1.term_max_score + max_prox_3;
    // Bound any non-title or sub-2.0-title match using FULL segment max scores.
    let non_title_max = m0.max_score + m1.max_score + prox_unit * 2.0;
    let mut min_q0 = if seeded {
        max_noncompetitive_q6_with(c0.term_idf, *threshold, |s| s + c1.term_max_score + max_prox_3)
    } else {
        0
    };
    let mut min_q1 = if seeded {
        max_noncompetitive_q6_with(c1.term_idf, *threshold, |s| c0.term_max_score + s + max_prox_3)
    } else {
        0
    };
    let mut had_ambiguous_title = false;

    loop {
        let has_cutoff = seeded || heap.len() == limit;
        if has_cutoff && max_pair <= *threshold {
            break;
        }
        let target = c0.advance_to_next_title_doc(bp, min_q0);
        if target == u32::MAX || target > hi_bound {
            break;
        }
        if let Some(fbm) = filter_bm {
            if !fbm.contains(target) {
                match fbm.range(target..=hi_bound).next() {
                    Some(next_f) => {
                        c0.advance_to(bp, next_f);
                        continue;
                    }
                    None => break,
                }
            }
        }
        if has_cutoff {
            let (bm1, end1) = c1.shallow_seek_block_max(target);
            if end1 == u32::MAX {
                break;
            }
            let bm0 = c0.hdr.block_max_score(c0.term_idf);
            if bm0 + bm1 + max_prox_3 <= *threshold {
                let jump = c0.hdr.last_doc.min(end1).saturating_add(1);
                c0.advance_to(bp, jump);
                continue;
            }
        }
        let mut d1 = c1.advance_to(bp, target);
        if d1 == u32::MAX || d1 > hi_bound {
            break;
        }
        if c1.hdr.max_qtf <= min_q1 {
            if !c1.advance_to_title_block(min_q1) {
                break;
            }
            d1 = c1.current_doc();
            if d1 == u32::MAX || d1 > hi_bound {
                break;
            }
        }
        if d1 > target {
            c0.advance_to(bp, d1);
            continue;
        }
        let q1 = c1.current_packed_tf(bp);
        if (q1 >> 2) > u32::from(min_q1)
            && doc_passes_filter(target, filter_bm, filter_range, has_tombstones, tombstones)
        {
            let q0 = c0.current_packed_tf(bp);
            let base_sc =
                bm25f_score_from_qtf(c0.term_idf, q0) + bm25f_score_from_qtf(c1.term_idf, q1);
            *eval_count += 1;
            if !has_cutoff || base_sc + max_prox_3 > *threshold {
                c0.current_positions(bp, &seg.title_positions_mmap, p0, s0);
                c1.current_positions(bp, &seg.title_positions_mmap, p1, s1);
                match best_weighted_proximity_masked(&[s0.as_slice(), s1.as_slice()], 0b001) {
                    Some(wf) if wf >= 2.0 => {
                        let sc = base_sc + prox_unit * wf;
                        let prev_thr = *threshold;
                        let prev_full = heap.len() == limit;
                        push_top_k_flags(
                            heap,
                            threshold,
                            limit,
                            target,
                            sc,
                            None,
                            true,
                            ((q0 & q1) & 3) as u8,
                        );
                        if (!prev_full && heap.len() == limit)
                            || threshold.to_bits() != prev_thr.to_bits()
                        {
                            min_q0 = max_noncompetitive_q6_with(c0.term_idf, *threshold, |s| {
                                s + c1.term_max_score + max_prox_3
                            });
                            min_q1 = max_noncompetitive_q6_with(c1.term_idf, *threshold, |s| {
                                c0.term_max_score + s + max_prox_3
                            });
                        }
                    }
                    _ => {
                        had_ambiguous_title = true;
                    }
                }
            }
        }
        c0.next_doc(bp);
    }

    if (seeded || heap.len() == limit) && *threshold > non_title_max {
        TitlePass1Outcome::ExactDone
    } else if !had_ambiguous_title {
        TitlePass1Outcome::RunPass2SkipTitle
    } else {
        heap.clear();
        *threshold = initial_threshold;
        *eval_count = 0;
        TitlePass1Outcome::RunPass2Full
    }
}

/// Zero-allocation stack-cursor Block-Max WAND for 2-term OR (`family | leave`) with ACL range
/// pushdown and optional exact inline title-weighted proximity scoring (eliminates the 64-doc
/// candidate over-collection and second cursor pass).
#[expect(clippy::too_many_arguments, reason = "hot 2-term BMW specialization")]
pub(super) fn search_or_bmw_2(
    seg: &MmapSegment,
    bp: BitPacker4x,
    m0: ScoredMeta,
    m1: ScoredMeta,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    inline_proximity: bool,
) -> (Vec<ScoredDoc>, u64) {
    let seeded = initial_threshold > 0.0;
    let idf_sum = m0.term_idf + m1.term_idf;
    let prox_unit = if inline_proximity { 0.85 * idf_sum } else { 0.0 };
    let max_prox_3 = prox_unit * 3.0;
    if seeded && m0.max_score + m1.max_score + max_prox_3 <= initial_threshold {
        return (Vec::new(), 0);
    }
    let has_tombstones = !tombstones.is_empty();
    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = initial_threshold;
    let mut eval_count = 0u64;

    POS_SCRATCH.with(|cell| {
        let mut pool = cell.borrow_mut();
        let PosScratchPool { caches, vecs } = &mut *pool;
        let (caches_l, caches_r) = caches.split_at_mut(1);
        let (vecs_l, vecs_r) = vecs.split_at_mut(1);
        let (p0, p1) = (&mut caches_l[0], &mut caches_r[0]);
        let (s0, s1) = (&mut vecs_l[0], &mut vecs_r[0]);

        let mut skip_both_title = false;
        if inline_proximity {
            match run_title_pair_pass1(
                seg,
                bp,
                m0,
                m1,
                filter_bm,
                filter_range,
                tombstones,
                limit,
                initial_threshold,
                prox_unit,
                max_prox_3,
                p0,
                p1,
                s0,
                s1,
                &mut heap,
                &mut threshold,
                &mut eval_count,
            ) {
                TitlePass1Outcome::ExactDone => return,
                TitlePass1Outcome::RunPass2SkipTitle => skip_both_title = true,
                TitlePass1Outcome::RunPass2Full => {}
            }
        }

        let mut c0 = PostingCursor::new(&seg.postings_mmap, m0);
        let mut c1 = PostingCursor::new(&seg.postings_mmap, m1);
        let hi_bound = if let Some((lo, hi)) = filter_doc_bounds(filter_bm, filter_range) {
            c0.advance_to(bp, lo);
            c1.advance_to(bp, lo);
            hi
        } else {
            u32::MAX
        };
        let pass2_max_prox = if !inline_proximity {
            0.0
        } else if skip_both_title {
            prox_unit * 2.0
        } else {
            max_prox_3
        };
        let block_prox_bound = |ha: &BlockHeader, hb: &BlockHeader| -> f32 {
            if !inline_proximity {
                0.0
            } else if !skip_both_title && ha.has_title() && hb.has_title() {
                max_prox_3
            } else if ha.has_title_code() && hb.has_title_code() {
                prox_unit * 2.0
            } else {
                prox_unit
            }
        };

        loop {
            let d0 = c0.current_doc();
            let d1 = c1.current_doc();
            let min_d = d0.min(d1);
            if min_d == u32::MAX || min_d > hi_bound {
                break;
            }
            let (a, b, pa, pb, sa, sb) = if d0 <= d1 {
                (&mut c0, &mut c1, &mut *p0, &mut *p1, &mut *s0, &mut *s1)
            } else {
                (&mut c1, &mut c0, &mut *p1, &mut *p0, &mut *s1, &mut *s0)
            };
            let da = a.current_doc();
            let db = b.current_doc();
            let has_cutoff = seeded || heap.len() == limit;

            if da == db {
                let max_pair = a.term_max_score + b.term_max_score + pass2_max_prox;
                if has_cutoff && max_pair <= threshold {
                    break;
                }
                let (bm_a, end_a) = (a.hdr.block_max_score(a.term_idf), a.hdr.last_doc);
                let (bm_b, end_b) = (b.hdr.block_max_score(b.term_idf), b.hdr.last_doc);
                let b_prox = block_prox_bound(&a.hdr, &b.hdr);
                if has_cutoff && bm_a + bm_b + b_prox <= threshold {
                    let target = end_a.min(end_b).saturating_add(1).max(da.saturating_add(1));
                    a.advance_to(bp, target);
                    b.advance_to(bp, target);
                    continue;
                }
                if doc_passes_filter(da, filter_bm, filter_range, has_tombstones, tombstones) {
                    let q0 = a.current_packed_tf(bp);
                    let q1 = b.current_packed_tf(bp);
                    let fflags = ((q0 & q1) & 3) as u8;
                    // `both_title` docs were already scored in exact Pass 1 when `skip_both_title`.
                    if !(skip_both_title && (fflags & 2) != 0) {
                        let base_sc = bm25f_score_from_qtf(a.term_idf, q0)
                            + bm25f_score_from_qtf(b.term_idf, q1);
                        eval_count += 1;
                        if inline_proximity {
                            let both_title = !skip_both_title && (fflags & 2) != 0;
                            let both_tc = (fflags & 1) != 0;
                            let doc_max_prox = if both_title {
                                max_prox_3
                            } else if both_tc {
                                prox_unit * 2.0
                            } else {
                                prox_unit
                            };
                            if !has_cutoff || base_sc + doc_max_prox > threshold {
                                let allowed_fields =
                                    u8::from(both_title) | (u8::from(both_tc) << 1) | 0b100;
                                a.current_positions(bp, &seg.positions_mmap, pa, sa);
                                b.current_positions(bp, &seg.positions_mmap, pb, sb);
                                let sc = if let Some(wf) = best_weighted_proximity_masked(
                                    &[sa.as_slice(), sb.as_slice()],
                                    allowed_fields,
                                ) {
                                    base_sc + prox_unit * wf
                                } else {
                                    base_sc
                                };
                                push_top_k_flags(
                                    &mut heap,
                                    &mut threshold,
                                    limit,
                                    da,
                                    sc,
                                    None,
                                    true,
                                    fflags,
                                );
                            }
                        } else {
                            push_top_k_flags(
                                &mut heap,
                                &mut threshold,
                                limit,
                                da,
                                base_sc,
                                None,
                                true,
                                fflags,
                            );
                        }
                    }
                }
                a.next_doc(bp);
                b.next_doc(bp);
            } else if !has_cutoff || a.term_max_score > threshold {
                let (bm_a, end_a) = (a.hdr.block_max_score(a.term_idf), a.hdr.last_doc);
                if has_cutoff && bm_a <= threshold {
                    let target = end_a.saturating_add(1).min(db).max(da.saturating_add(1));
                    a.advance_to(bp, target);
                    continue;
                }
                if doc_passes_filter(da, filter_bm, filter_range, has_tombstones, tombstones) {
                    let sc = a.current_score(bp);
                    eval_count += 1;
                    push_top_k(&mut heap, &mut threshold, limit, da, sc, None, false);
                }
                a.next_doc(bp);
            } else {
                if db == u32::MAX
                    || db > hi_bound
                    || a.term_max_score + b.term_max_score + pass2_max_prox <= threshold
                {
                    break;
                }
                let (bm_a, end_a) = a.shallow_seek_block_max(db);
                let (bm_b, end_b) = (b.hdr.block_max_score(b.term_idf), b.hdr.last_doc);
                let b_prox = block_prox_bound(&a.shallow_hdr, &b.hdr);
                if bm_a + bm_b + b_prox <= threshold {
                    let target = end_a.min(end_b).saturating_add(1).max(db.saturating_add(1));
                    a.advance_to(bp, target);
                    b.advance_to(bp, target);
                    continue;
                }
                a.advance_to(bp, db);
            }
        }
    });

    (drain_heap_sorted(heap), eval_count)
}

#[expect(clippy::too_many_arguments, reason = "internal BMW multi-term scorer")]
pub(super) fn search_or_bmw(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
) -> (Vec<ScoredDoc>, u64) {
    let seeded = initial_threshold > 0.0;
    if seeded && metas.iter().map(|sm| sm.max_score).sum::<f32>() <= initial_threshold {
        return (Vec::new(), 0);
    }
    let total_terms = metas.len();
    let has_tombstones = !tombstones.is_empty();
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let mut cursors: Vec<PostingCursor<'_>> = metas
        .iter()
        .map(|&sm| {
            let mut c = PostingCursor::new(&seg.postings_mmap, sm);
            if let Some((lo, _)) = bounds {
                c.advance_to(bp, lo);
            }
            c
        })
        .filter(|c| !c.exhausted && c.current_doc() <= hi_bound)
        .collect();
    if cursors.is_empty() {
        return (Vec::new(), 0);
    }
    // Store compact `(cur_doc, cursor_idx)` pairs (8 bytes each) so insertion-sort stays inside
    // L1 cache instead of striding across 1.2 KB `PostingCursor` structs on broad prefix/infix ORs.
    let mut order: Vec<(u32, u32)> =
        cursors.iter().enumerate().map(|(i, c)| (c.current_doc(), i as u32)).collect();
    order.sort_unstable_by_key(|&(d, _)| d);

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = initial_threshold;
    let mut eval_count = 0u64;
    let mut matched: Vec<(u32, f32)> = Vec::with_capacity(total_terms);
    // Track how many prefix slots in `order` were modified on the previous iteration so we
    // re-insert only those slots into the already-sorted tail instead of scanning all K slots.
    let mut dirty_prefix = 0usize;

    loop {
        if dirty_prefix > 0 {
            let cap = dirty_prefix.min(order.len());
            for idx in (0..cap).rev() {
                let key = order[idx];
                let mut j = idx;
                while j + 1 < order.len() && order[j + 1].0 < key.0 {
                    order[j] = order[j + 1];
                    j += 1;
                }
                order[j] = key;
            }
        }
        while order.last().is_some_and(|&(d, _)| d == u32::MAX || d > hi_bound) {
            order.pop();
        }
        if order.is_empty() {
            break;
        }

        let has_cutoff = seeded || heap.len() == limit;
        // Bounds and scores add the same terms in different orders, so they round differently.
        let cutoff = just_below(threshold);
        let mut upper = 0.0f32;
        let mut pivot_pos = None;
        for (pos, &(_, ci)) in order.iter().enumerate() {
            upper += cursors[ci as usize].term_max_score;
            if upper > cutoff || !has_cutoff {
                pivot_pos = Some(pos);
                break;
            }
        }
        let Some(p) = pivot_pos else {
            break;
        };

        let pivot_doc = order[p].0;
        if pivot_doc == u32::MAX || pivot_doc > hi_bound {
            break;
        }

        let mut p_end = p;
        while p_end + 1 < order.len() && order[p_end + 1].0 == pivot_doc {
            p_end += 1;
        }

        let mut block_max_sum = 0.0f32;
        let mut min_block_end = u32::MAX;
        for &(cd, ci_u32) in &order[..=p_end] {
            let ci = ci_u32 as usize;
            let (bmax, bend) = if cd == pivot_doc {
                (cursors[ci].hdr.block_max_score(cursors[ci].term_idf), cursors[ci].hdr.last_doc)
            } else {
                cursors[ci].shallow_seek_block_max(pivot_doc)
            };
            block_max_sum += bmax;
            if bend < min_block_end {
                min_block_end = bend;
            }
        }

        if has_cutoff && block_max_sum <= cutoff {
            let next_target = if p_end + 1 < order.len() {
                (min_block_end.saturating_add(1)).min(order[p_end + 1].0)
            } else {
                min_block_end.saturating_add(1)
            };
            let target = next_target.max(pivot_doc.saturating_add(1));
            for slot in &mut order[..=p_end] {
                let ci = slot.1 as usize;
                slot.0 = cursors[ci].advance_to(bp, target);
            }
            dirty_prefix = p_end + 1;
            continue;
        }

        if order[0].0 == pivot_doc {
            let passes =
                doc_passes_filter(pivot_doc, filter_bm, filter_range, has_tombstones, tombstones);
            matched.clear();
            let mut fflags = 3u32;
            for slot in &mut order[..=p_end] {
                if slot.0 == pivot_doc {
                    let c = &mut cursors[slot.1 as usize];
                    if passes {
                        let qtf = c.current_packed_tf(bp);
                        matched.push((slot.1, bm25f_score_from_qtf(c.term_idf, qtf)));
                        fflags &= qtf & 3;
                    }
                    c.next_doc(bp);
                    slot.0 = c.current_doc();
                }
            }
            dirty_prefix = p_end + 1;
            if passes {
                // `order` depends on what was skipped before. Adding in term order gives a doc the
                // same score every time.
                matched.sort_unstable_by_key(|&(term, _)| term);
                let score: f32 = matched.iter().map(|&(_, part)| part).sum();
                let matched_terms = matched.len();
                eval_count += 1;
                push_top_k_flags(
                    &mut heap,
                    &mut threshold,
                    limit,
                    pivot_doc,
                    score,
                    None,
                    matched_terms == total_terms,
                    if matched_terms == total_terms { fflags as u8 } else { 0 },
                );
            }
        } else {
            let ci = order[0].1 as usize;
            order[0].0 = cursors[ci].advance_to(bp, pivot_doc);
            dirty_prefix = 1;
        }
    }

    (drain_heap_sorted(heap), eval_count)
}

/// Below this many postings in all, an OR reads its lists whole instead of merging cursors.
const SMALL_OR_POSTINGS: u64 = 4096;

/// Scores the union of a few short posting lists, one list after the other. A bit per doc finds the
/// docs that are in several lists; there are few when the words are variants of one another. Calls
/// `hit(doc, score, matched_all_terms, field_flags)` once per match, in no particular order, and
/// returns how many there were. Returns `None`, with nothing scored, when too many docs repeat.
fn score_small_or(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    field_mask: FieldMask,
    expected: u64,
    keep: impl Fn(u32) -> bool,
    mut hit: impl FnMut(u32, f32, bool, u8),
) -> Option<u64> {
    let mut postings: Vec<(u32, u32)> = Vec::with_capacity(expected as usize);
    let mut lists: Vec<(std::ops::Range<usize>, f32)> = Vec::with_capacity(metas.len());
    for &sm in metas {
        let start = postings.len();
        PostingCursor::new(&seg.postings_mmap, sm).drain_into(
            bp,
            field_mask == FieldMask::TitleAndCode,
            &mut postings,
        );
        lists.push((start..postings.len(), sm.term_idf));
    }
    let mut seen = vec![0u64; seg.meta.doc_count as usize / 64 + 1];
    let mut repeated: Vec<u32> = Vec::new();
    for &(d, _) in &postings {
        let word = &mut seen[d as usize / 64];
        let bit = 1u64 << (d % 64);
        if *word & bit != 0 {
            repeated.push(d);
        }
        *word |= bit;
    }
    if repeated.len() * 8 > postings.len() {
        return None;
    }
    repeated.sort_unstable();
    repeated.dedup();
    let mut total = 0u64;
    let single = metas.len() == 1;
    for (range, idf) in &lists {
        for &(d, qtf) in &postings[range.clone()] {
            if (!repeated.is_empty() && repeated.binary_search(&d).is_ok()) || !keep(d) {
                continue;
            }
            total += 1;
            let flags = if single { (qtf & 3) as u8 } else { 0 };
            hit(d, bm25f_score_from_qtf(*idf, qtf), single, flags);
        }
    }
    for d in repeated.into_iter().filter(|&d| keep(d)) {
        let (mut score, mut matched, mut flags) = (0.0f32, 0usize, 3u32);
        for (range, idf) in &lists {
            let list = &postings[range.clone()];
            if let Ok(i) = list.binary_search_by_key(&d, |&(doc, _)| doc) {
                score += bm25f_score_from_qtf(*idf, list[i].1);
                flags &= list[i].1;
                matched += 1;
            }
        }
        total += 1;
        let all = matched == metas.len();
        hit(d, score, all, if all { flags as u8 } else { 0 });
    }
    Some(total)
}

/// Streaming doc-at-a-time OR merge for exact totals, facets, and `@(title,code)` queries
/// (eliminates the `FxHashMap` O(N) allocation cliff on large OR queries).
#[expect(clippy::too_many_arguments, reason = "internal streaming OR exact scorer")]
pub(super) fn search_or_exact(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let total_terms = metas.len();
    let has_tombstones = !tombstones.is_empty();
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let expected: u64 = metas.iter().map(|m| u64::from(m.meta.df)).sum();
    if total_terms <= 8 && expected <= SMALL_OR_POSTINGS && facet_bm_out.is_none() {
        let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
        let mut threshold = 0.0f32;
        let hit = |d, score, all, flags| {
            if heap.len() < limit || score >= threshold {
                push_top_k_flags(&mut heap, &mut threshold, limit, d, score, None, all, flags);
            }
        };
        let total = if bounds.is_none() && !has_tombstones {
            score_small_or(seg, bp, metas, field_mask, expected, |_| true, hit)
        } else {
            let keep =
                |d| doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones);
            score_small_or(seg, bp, metas, field_mask, expected, keep, hit)
        };
        if let Some(total) = total {
            return (drain_heap_sorted(heap), total);
        }
    }
    let mut cursors: Vec<PostingCursor<'_>> = metas
        .iter()
        .map(|&sm| {
            let mut c = PostingCursor::new(&seg.postings_mmap, sm);
            if let Some((lo, _)) = bounds {
                c.advance_to(bp, lo);
            }
            c
        })
        .filter(|c| !c.exhausted && c.current_doc() <= hi_bound)
        .collect();
    if cursors.is_empty() {
        return (Vec::new(), 0);
    }

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let mut total_hits = 0u64;
    let mut facet_acc = facet_bm_out.is_some().then(|| DocCollector::new(seg, expected));

    if cursors.len() > 8 {
        // O(M log K) k-way heap merge prevents O(M * K) slowdown on broad infix/fuzzy expansions.
        let mut cursor_heap: BinaryHeap<std::cmp::Reverse<(u32, usize)>> =
            BinaryHeap::with_capacity(cursors.len());
        for (idx, c) in cursors.iter().enumerate() {
            cursor_heap.push(std::cmp::Reverse((c.current_doc(), idx)));
        }
        while let Some(std::cmp::Reverse((min_doc, first_idx))) = cursor_heap.pop() {
            if min_doc == u32::MAX || min_doc > hi_bound {
                break;
            }
            let passes =
                doc_passes_filter(min_doc, filter_bm, filter_range, has_tombstones, tombstones);
            let mut score = 0.0f32;
            let mut matched_terms = 0usize;
            let mut fflags = 3u32;

            let mut process =
                |idx: usize,
                 cursors: &mut [PostingCursor<'_>],
                 cursor_heap: &mut BinaryHeap<std::cmp::Reverse<(u32, usize)>>| {
                    let c = &mut cursors[idx];
                    if passes {
                        let qtf = c.current_packed_tf(bp);
                        if field_mask == FieldMask::All || (qtf & 1) != 0 {
                            score += bm25f_score_from_qtf(c.term_idf, qtf);
                            fflags &= qtf & 3;
                            matched_terms += 1;
                        }
                    }
                    let next_d = c.next_doc(bp);
                    if next_d != u32::MAX && next_d <= hi_bound {
                        cursor_heap.push(std::cmp::Reverse((next_d, idx)));
                    }
                };
            process(first_idx, &mut cursors, &mut cursor_heap);
            while let Some(&std::cmp::Reverse((d, _))) = cursor_heap.peek() {
                if d != min_doc {
                    break;
                }
                let std::cmp::Reverse((_, idx)) = cursor_heap.pop().unwrap();
                process(idx, &mut cursors, &mut cursor_heap);
            }

            if passes && matched_terms > 0 {
                total_hits += 1;
                if let Some(ref mut acc) = facet_acc {
                    acc.insert(min_doc);
                }
                push_top_k_flags(
                    &mut heap,
                    &mut threshold,
                    limit,
                    min_doc,
                    score,
                    None,
                    matched_terms == total_terms,
                    if matched_terms == total_terms { fflags as u8 } else { 0 },
                );
            }
        }
    } else {
        loop {
            let mut min_doc = u32::MAX;
            for c in &cursors {
                let d = c.current_doc();
                if d < min_doc {
                    min_doc = d;
                }
            }
            if min_doc == u32::MAX || min_doc > hi_bound {
                break;
            }

            let passes =
                doc_passes_filter(min_doc, filter_bm, filter_range, has_tombstones, tombstones);
            let mut score = 0.0f32;
            let mut matched_terms = 0usize;
            let mut fflags = 3u32;
            for c in &mut cursors {
                if c.current_doc() == min_doc {
                    if passes {
                        let qtf = c.current_packed_tf(bp);
                        if field_mask == FieldMask::All || (qtf & 1) != 0 {
                            score += bm25f_score_from_qtf(c.term_idf, qtf);
                            fflags &= qtf & 3;
                            matched_terms += 1;
                        }
                    }
                    c.next_doc(bp);
                }
            }
            if passes && matched_terms > 0 {
                total_hits += 1;
                if let Some(ref mut acc) = facet_acc {
                    acc.insert(min_doc);
                }
                push_top_k_flags(
                    &mut heap,
                    &mut threshold,
                    limit,
                    min_doc,
                    score,
                    None,
                    matched_terms == total_terms,
                    if matched_terms == total_terms { fflags as u8 } else { 0 },
                );
            }
        }
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm.into_bitmap());
    }
    (drain_heap_sorted(heap), total_hits)
}

/// Zero-allocation stack-cursor 2-term AND scorer with ACL range pushdown and exact inline
/// title-weighted proximity scoring (eliminates 64-doc over-collection and second cursor pass).
#[expect(clippy::too_many_arguments, reason = "hot 2-term AND specialization")]
pub(super) fn search_and_2(
    seg: &MmapSegment,
    bp: BitPacker4x,
    m0: ScoredMeta,
    m1: ScoredMeta,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    inline_proximity: bool,
) -> (Vec<ScoredDoc>, u64) {
    let seeded = initial_threshold > 0.0;
    let idf_sum = m0.term_idf + m1.term_idf;
    let prox_unit = if inline_proximity { 0.85 * idf_sum } else { 0.0 };
    let max_prox_3 = prox_unit * 3.0;
    if seeded && m0.max_score + m1.max_score + max_prox_3 <= initial_threshold {
        return (Vec::new(), 0);
    }
    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = initial_threshold;
    let mut total_hits = 0u64;
    let has_tombstones = !tombstones.is_empty();

    POS_SCRATCH.with(|cell| {
        let mut pool = cell.borrow_mut();
        let PosScratchPool { caches, vecs } = &mut *pool;
        let (caches_l, caches_r) = caches.split_at_mut(1);
        let (vecs_l, vecs_r) = vecs.split_at_mut(1);
        let (p0, p1) = (&mut caches_l[0], &mut caches_r[0]);
        let (s0, s1) = (&mut vecs_l[0], &mut vecs_r[0]);

        let mut skip_both_title = false;
        if inline_proximity {
            match run_title_pair_pass1(
                seg,
                bp,
                m0,
                m1,
                filter_bm,
                filter_range,
                tombstones,
                limit,
                initial_threshold,
                prox_unit,
                max_prox_3,
                p0,
                p1,
                s0,
                s1,
                &mut heap,
                &mut threshold,
                &mut total_hits,
            ) {
                TitlePass1Outcome::ExactDone => return,
                TitlePass1Outcome::RunPass2SkipTitle => skip_both_title = true,
                TitlePass1Outcome::RunPass2Full => {}
            }
        }

        let (rare, common) = if m0.meta.df <= m1.meta.df { (m0, m1) } else { (m1, m0) };
        let bounds = filter_doc_bounds(filter_bm, filter_range);
        let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
        let mut c0 = PostingCursor::new(&seg.postings_mmap, rare);
        let mut c1 = PostingCursor::new(&seg.postings_mmap, common);
        if let Some((lo, _)) = bounds {
            c0.advance_to(bp, lo);
            c1.advance_to(bp, lo);
        }
        if c0.exhausted
            || c1.exhausted
            || c0.current_doc() > hi_bound
            || c1.current_doc() > hi_bound
        {
            return;
        }
        let pass2_max_prox = if !inline_proximity {
            0.0
        } else if skip_both_title {
            prox_unit * 2.0
        } else {
            max_prox_3
        };
        let block_prox_bound = |ha: &BlockHeader, hb: &BlockHeader| -> f32 {
            if !inline_proximity {
                0.0
            } else if !skip_both_title && ha.has_title() && hb.has_title() {
                max_prox_3
            } else if ha.has_title_code() && hb.has_title_code() {
                prox_unit * 2.0
            } else {
                prox_unit
            }
        };

        loop {
            let target = c0.current_doc();
            if target == u32::MAX || target > hi_bound {
                break;
            }
            if let Some(fbm) = filter_bm {
                if !fbm.contains(target) {
                    match fbm.range(target..=hi_bound).next() {
                        Some(next_f) => {
                            c0.advance_to(bp, next_f);
                            continue;
                        }
                        None => break,
                    }
                }
            }
            let has_cutoff = seeded || heap.len() == limit;
            if has_cutoff {
                if c0.term_max_score + c1.term_max_score + pass2_max_prox <= threshold {
                    break;
                }
                let (bm1, end1) = c1.shallow_seek_block_max(target);
                if end1 == u32::MAX {
                    break;
                }
                let bm0 = c0.hdr.block_max_score(c0.term_idf);
                let b_prox = block_prox_bound(&c0.hdr, &c1.shallow_hdr);
                if bm0 + bm1 + b_prox <= threshold {
                    let jump = c0.hdr.last_doc.min(end1).saturating_add(1);
                    c0.advance_to(bp, jump);
                    continue;
                }
            }
            let d1 = c1.advance_to(bp, target);
            if d1 == u32::MAX || d1 > hi_bound {
                break;
            }
            if d1 > target {
                c0.advance_to(bp, d1);
                continue;
            }
            if doc_passes_filter(target, filter_bm, filter_range, has_tombstones, tombstones) {
                let q0 = c0.current_packed_tf(bp);
                let q1 = c1.current_packed_tf(bp);
                let fflags = ((q0 & q1) & 3) as u8;
                if !(skip_both_title && (fflags & 2) != 0) {
                    let base_sc = bm25f_score_from_qtf(c0.term_idf, q0)
                        + bm25f_score_from_qtf(c1.term_idf, q1);
                    total_hits += 1;
                    if inline_proximity {
                        let both_title = !skip_both_title && (fflags & 2) != 0;
                        let both_tc = (fflags & 1) != 0;
                        let doc_max_prox = if both_title {
                            max_prox_3
                        } else if both_tc {
                            prox_unit * 2.0
                        } else {
                            prox_unit
                        };
                        if !has_cutoff || base_sc + doc_max_prox > threshold {
                            let allowed_fields =
                                u8::from(both_title) | (u8::from(both_tc) << 1) | 0b100;
                            c0.current_positions(bp, &seg.positions_mmap, p0, s0);
                            c1.current_positions(bp, &seg.positions_mmap, p1, s1);
                            let sc = if let Some(wf) = best_weighted_proximity_masked(
                                &[s0.as_slice(), s1.as_slice()],
                                allowed_fields,
                            ) {
                                base_sc + prox_unit * wf
                            } else {
                                base_sc
                            };
                            push_top_k_flags(
                                &mut heap,
                                &mut threshold,
                                limit,
                                target,
                                sc,
                                None,
                                true,
                                fflags,
                            );
                        }
                    } else {
                        push_top_k_flags(
                            &mut heap,
                            &mut threshold,
                            limit,
                            target,
                            base_sc,
                            None,
                            true,
                            fflags,
                        );
                    }
                }
            }
            c0.next_doc(bp);
        }
    });

    (drain_heap_sorted(heap), total_hits)
}

#[expect(clippy::too_many_arguments, reason = "internal AND scorer with ACL range pushdown")]
pub(super) fn search_and(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let can_bm_skip = !need_exact_total && facet_bm_out.is_none();
    let seeded = can_bm_skip && initial_threshold > 0.0;
    if seeded && metas.iter().map(|sm| sm.max_score).sum::<f32>() <= initial_threshold {
        return (Vec::new(), 0);
    }
    let mut sorted_metas = metas.to_vec();
    sorted_metas.sort_unstable_by_key(|sm| sm.meta.df);
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let mut cursors: Vec<PostingCursor<'_>> = sorted_metas
        .iter()
        .map(|&sm| {
            let mut c = PostingCursor::new(&seg.postings_mmap, sm);
            if let Some((lo, _)) = bounds {
                c.advance_to(bp, lo);
            }
            c
        })
        .collect();
    if cursors.iter().any(|c| c.exhausted || c.current_doc() > hi_bound) {
        return (Vec::new(), 0);
    }

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = if seeded { initial_threshold } else { 0.0f32 };
    let mut total_hits = 0u64;
    let has_tombstones = !tombstones.is_empty();
    let mut facet_acc = facet_bm_out.is_some().then(RoaringBitmap::new);

    'and_loop: loop {
        let mut target = cursors[0].current_doc();
        if target == u32::MAX || target > hi_bound {
            break;
        }
        // Push non-clustered Roaring filter directly into conjunction skipping (avoids scanning
        // unmatched docs on selective category/year/status filters).
        if let Some(fbm) = filter_bm {
            if !fbm.contains(target) {
                match fbm.range(target..=hi_bound).next() {
                    Some(next_f) => {
                        cursors[0].advance_to(bp, next_f);
                        continue;
                    }
                    None => break,
                }
            }
        }
        // Pre-alignment block-max check: skip non-competitive block ranges before decoding docs/TFs.
        if can_bm_skip && (seeded || heap.len() == limit) {
            let mut max_sum = cursors[0].hdr.block_max_score(cursors[0].term_idf);
            let mut min_end = cursors[0].hdr.last_doc;
            for c in &mut cursors[1..] {
                let (bmax, bend) = c.shallow_seek_block_max(target);
                if bend == u32::MAX {
                    break 'and_loop;
                }
                max_sum += bmax;
                if bend < min_end {
                    min_end = bend;
                }
            }
            if max_sum <= threshold {
                cursors[0].advance_to(bp, min_end.saturating_add(1));
                continue;
            }
        }
        let mut matched = true;
        for c in &mut cursors[1..] {
            let d = c.advance_to(bp, target);
            if d == u32::MAX || d > hi_bound {
                break 'and_loop;
            }
            if d > target {
                target = d;
                matched = false;
                break;
            }
        }
        if !matched {
            cursors[0].advance_to(bp, target);
            continue;
        }

        if doc_passes_filter(target, filter_bm, filter_range, has_tombstones, tombstones) {
            let mut field_ok = true;
            let mut score = 0.0f32;
            let mut fflags = 3u32;
            for c in &mut cursors {
                let qtf = c.current_packed_tf(bp);
                if field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0 {
                    field_ok = false;
                    break;
                }
                fflags &= qtf & 3;
                score += bm25f_score_from_qtf(c.term_idf, qtf);
            }
            if field_ok {
                total_hits += 1;
                if let Some(ref mut fbm) = facet_acc {
                    fbm.insert(target);
                }
                push_top_k_flags(
                    &mut heap,
                    &mut threshold,
                    limit,
                    target,
                    score,
                    None,
                    true,
                    fflags as u8,
                );
            }
        }

        cursors[0].next_doc(bp);
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm);
    }
    (drain_heap_sorted(heap), total_hits)
}
