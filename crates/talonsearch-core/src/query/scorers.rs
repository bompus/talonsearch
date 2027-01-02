use super::cursor::{
    just_below, max_noncompetitive_q6_with, push_top_k, sum_bound, threshold_max_noncompetitive_q6,
    Cutoff, PosScratchPool, PostingCursor, ScoredDoc, ScoredMeta, TopK, POS_SCRATCH,
};
use super::filter::{
    doc_passes_filter, doc_range, docs_with_any, docs_with_any_capped, filter_doc_bounds,
    select_sorted_docs, sorted_years, top_k_by_ext_id, DocCollector,
};
use super::profile::count_doc_block;
use crate::checked::Checked;
use crate::clock::{in_pieces, Ticks, PIECE};
use crate::codec::{
    bm25f_score_from_qtf, decode_block_docs, decode_block_tfs, from_whole_score,
    skip_entries_count, skip_table_bytes, typed_gain, whole_score, BlockHeader, DecodedPosBlock,
    BLOCK_LEN, SKIP_ENTRY_BYTES, SKIP_STRIDE, STRIDE_HAS_TITLE_CODE, STRIDE_MAX_QTF_MASK, TYPED,
    TYPED_LIFT,
};
use crate::doc::{FieldMask, FieldWeights, SortBy};
use crate::forms::{Numbers, Typed};
use crate::memtable::{best_weighted_proximity_masked, bm25f_weighted_score, count_field_tfs};
use crate::packing::{BitPacker, BitPacker4x};
use crate::segment::{MmapSegment, SegmentTombstones};
use roaring::RoaringBitmap;
use std::ops::{ControlFlow, Range};

/// Maximum number of posting readers held open simultaneously in bounded grouped wide-list paths.
pub(super) const GROUPED_READER_BATCH: usize = if cfg!(test) { 16 } else { 64 };

#[cfg(test)]
thread_local! {
    static PROX_FOUND_HIGH_WATER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SINGLE_SCAN_DOCS_VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SEGMENT_SCORES_HIGH_WATER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static OPEN_READERS_HIGH_WATER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_prox_high_water() {
    PROX_FOUND_HIGH_WATER.set(0);
}

#[cfg(test)]
pub(crate) fn prox_high_water() -> usize {
    PROX_FOUND_HIGH_WATER.get()
}

#[cfg(test)]
pub(crate) fn reset_single_scan_visited() {
    SINGLE_SCAN_DOCS_VISITED.set(0);
}

#[cfg(test)]
pub(crate) fn single_scan_visited() -> usize {
    SINGLE_SCAN_DOCS_VISITED.get()
}

#[cfg(test)]
pub(crate) fn reset_segment_scores_high_water() {
    SEGMENT_SCORES_HIGH_WATER.set(0);
}

#[cfg(test)]
pub(crate) fn segment_scores_high_water() -> usize {
    SEGMENT_SCORES_HIGH_WATER.get()
}

#[cfg(test)]
pub(crate) fn reset_open_readers_high_water() {
    OPEN_READERS_HIGH_WATER.set(0);
}

#[cfg(test)]
pub(crate) fn open_readers_high_water() -> usize {
    OPEN_READERS_HIGH_WATER.get()
}

#[cfg(test)]
#[inline]
pub(super) fn note_open_readers(count: usize) {
    OPEN_READERS_HIGH_WATER.set(OPEN_READERS_HIGH_WATER.get().max(count));
}

fn remove_deleted(docs: &mut RoaringBitmap, tombstones: &SegmentTombstones) {
    if tombstones.is_empty() {
        return;
    }
    // Each document that is taken out of a run splits it, which moves the runs behind it. With so many of them,
    // one bit for each document is faster.
    if tombstones.len() * 4_096 > docs.len() {
        docs.remove_run_compression();
    }
    *docs -= tombstones.to_roaring().as_ref();
}

#[expect(clippy::too_many_arguments, reason = "internal scorer with ACL pushdown and facets")]
pub(super) fn search_l1_match_all(
    seg: &MmapSegment,
    sort_by: SortBy,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    max_matches: u64,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
    ticks: &Ticks<'_>,
) -> (Vec<ScoredDoc>, u64) {
    if max_matches != u64::MAX {
        return search_l1_match_all_capped(
            seg,
            sort_by,
            filter_bm,
            filter_range,
            tombstones,
            limit,
            max_matches,
            facet_bm_out,
            ticks,
        );
    }
    let sort_by = if sort_by == SortBy::Relevance { SortBy::IdAsc } else { sort_by };
    let Some(bm) = filter_bm else {
        let end = seg.meta.doc_count;
        let docs = filter_range.map_or(0..end, |(lo, hi)| lo..hi.saturating_add(1).min(end));
        if let Some(slot) = facet_bm_out {
            let mut matched = doc_range(docs.clone());
            remove_deleted(&mut matched, tombstones);
            *slot = Some(matched);
        }
        return match_range(seg, sort_by, docs, tombstones, limit, ticks);
    };
    let mut matched = bm.clone();
    remove_deleted(&mut matched, tombstones);
    let total = matched.len();
    let out = select_sorted_docs(seg, &matched, None, sort_by, limit, ticks);
    if let Some(slot) = facet_bm_out {
        *slot = Some(matched);
    }
    (out, total)
}

#[cold]
#[inline(never)]
#[expect(clippy::too_many_arguments, reason = "bounded grouped match-all scorer")]
fn search_l1_match_all_capped(
    seg: &MmapSegment,
    sort_by: SortBy,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    max_matches: u64,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
    ticks: &Ticks<'_>,
) -> (Vec<ScoredDoc>, u64) {
    let sort_by = if sort_by == SortBy::Relevance { SortBy::IdAsc } else { sort_by };
    let Some(bm) = filter_bm else {
        let end = seg.meta.doc_count;
        let docs = filter_range.map_or(0..end, |(lo, hi)| lo..hi.saturating_add(1).min(end));
        let live = live_in_range(seg, docs.clone(), tombstones);
        if live > max_matches {
            return (Vec::new(), live);
        }
        if let Some(slot) = facet_bm_out {
            *slot = Some(if live == 0 {
                RoaringBitmap::new()
            } else {
                live_range_bitmap(docs.clone(), tombstones, ticks)
            });
        }
        return match_range(seg, sort_by, docs, tombstones, limit, ticks);
    };
    if tombstones.is_empty() {
        let total = bm.len();
        if total > max_matches {
            return (Vec::new(), total);
        }
        let out = select_sorted_docs(seg, bm, None, sort_by, limit, ticks);
        if let Some(slot) = facet_bm_out {
            #[cfg(test)]
            super::filter::note_collector_len(total as usize);
            *slot = Some(bm.clone());
        }
        return (out, total);
    }
    let min_live = bm.len().saturating_sub(tombstones.len());
    if min_live > max_matches {
        return (Vec::new(), min_live);
    }
    let mut matched = RoaringBitmap::new();
    let mut total = 0u64;
    for (steps, d) in bm.iter().enumerate() {
        ticks.turn(steps);
        if !tombstones.contains(d) {
            total += 1;
            if total > max_matches {
                #[cfg(test)]
                super::filter::note_collector_len(matched.len() as usize);
                return (Vec::new(), total);
            }
            matched.insert(d);
        }
    }
    #[cfg(test)]
    super::filter::note_collector_len(matched.len() as usize);
    let out = select_sorted_docs(seg, &matched, None, sort_by, limit, ticks);
    if let Some(slot) = facet_bm_out {
        *slot = Some(matched);
    }
    (out, total)
}

/// Builds a bitmap of surviving live doc IDs in `docs` directly from the gaps between sorted
/// tombstones, without materializing the full range bitmap first.
fn live_range_bitmap(
    Range { start: lo, end: hi_excl }: Range<u32>,
    tombstones: &SegmentTombstones,
    ticks: &Ticks<'_>,
) -> RoaringBitmap {
    let mut matched = RoaringBitmap::new();
    if lo >= hi_excl {
        return matched;
    }
    if tombstones.is_empty() {
        matched.insert_range(lo..hi_excl);
        #[cfg(test)]
        super::filter::note_collector_len(matched.len() as usize);
        return matched;
    }
    let mut cursor = lo;
    let mut steps = 0usize;
    tombstones.for_each_sorted(|td| {
        steps += 1;
        ticks.turn(steps);
        if td >= hi_excl {
            return false;
        }
        if td >= cursor {
            if td > cursor {
                matched.insert_range(cursor..td);
            }
            cursor = td.saturating_add(1);
        }
        true
    });
    if cursor < hi_excl {
        matched.insert_range(cursor..hi_excl);
    }
    #[cfg(test)]
    super::filter::note_collector_len(matched.len() as usize);
    matched
}

fn live_in_range(
    seg: &MmapSegment,
    Range { start: lo, end: hi_excl }: Range<u32>,
    tombstones: &SegmentTombstones,
) -> u64 {
    let dead_in_range = if tombstones.is_empty() {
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
    u64::from(hi_excl.saturating_sub(lo)).saturating_sub(dead_in_range)
}

/// The first `limit` live docs of a range in an order other than by score, and how many there are.
/// Needs no bitmap of the range, and ends early when IDs rise with docs or the range is wide.
fn match_range(
    seg: &MmapSegment,
    sort_by: SortBy,
    Range { start: lo, end: hi_excl }: Range<u32>,
    tombstones: &SegmentTombstones,
    limit: usize,
    ticks: &Ticks<'_>,
) -> (Vec<ScoredDoc>, u64) {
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
    match sort_by {
        SortBy::IdAsc | SortBy::IdDesc => {
            let asc = sort_by == SortBy::IdAsc;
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
            if wide_range {
                if asc {
                    for rank in 0..n {
                        ticks.turn(rank);
                        let d = seg.doc_at_id_rank(rank);
                        if d >= lo && d < hi_excl && (!has_ts || !tombstones.contains(d)) {
                            out.push(ScoredDoc::unscored(d));
                            if out.len() >= limit {
                                break;
                            }
                        }
                    }
                } else {
                    for rank in (0..n).rev() {
                        ticks.turn(rank);
                        let d = seg.doc_at_id_rank(rank);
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
            let pairs = top_k_by_ext_id(
                seg,
                (lo..hi_excl).step_by(PIECE as usize).map(|from| {
                    let docs = from..hi_excl.min(from.saturating_add(PIECE));
                    docs.filter(|&d| !has_ts || !tombstones.contains(d))
                }),
                limit,
                asc,
                ticks,
            );
            for (_, d) in pairs {
                out.push(ScoredDoc::unscored(d));
            }
            (out, total)
        }
        SortBy::YearDesc | SortBy::YearAsc => {
            let rm = seg.roaring();
            let years = sorted_years(rm, sort_by, ticks);
            let mut out = Vec::with_capacity(limit.min(total as usize));
            let mono = seg.docids_monotonic();
            for y in years {
                ticks.tick(1);
                if out.len() >= limit {
                    break;
                }
                let Some(ybm) = rm.years.get(&y) else {
                    continue;
                };
                let rem = limit - out.len();
                let is_live = |d: &u32| !has_ts || !tombstones.contains(*d);
                if mono {
                    for d in ybm.range(lo..hi_excl).filter(is_live).take(rem) {
                        out.push(ScoredDoc::unscored(d));
                    }
                } else {
                    let wanted = |d: &u32| (lo..hi_excl).contains(d) && is_live(d);
                    let docs = in_pieces(ybm).map(|docs| docs.filter(wanted));
                    for (_, d) in top_k_by_ext_id(seg, docs, rem, true, ticks) {
                        out.push(ScoredDoc::unscored(d));
                    }
                }
            }
            (out, total)
        }
        SortBy::Relevance => unreachable!(),
    }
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
    start: Cutoff<'_>,
    need_exact_total: bool,
    enable_proximity: bool,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let initial_threshold = start.now();
    if metas.is_empty() {
        return (Vec::new(), 0);
    }
    // One word in the title is one posting list of its own, with the same block skipping as a
    // plain search.
    if let ([sm], FieldMask::Title, None, SortBy::Relevance, None) =
        (metas, field_mask, field_weights, sort_by, &facet_bm_out)
    {
        let Some(in_titles) = sm.in_titles(seg) else {
            return (Vec::new(), 0);
        };
        return search_single_term(
            seg,
            &seg.title_postings,
            bp,
            in_titles,
            FieldMask::All,
            filter_bm,
            filter_range,
            tombstones,
            limit,
            start,
            need_exact_total,
            &mut None,
            &[],
        );
    }
    let field_weights = field_weights.map(FieldWeights::sanitized);
    let has_tombstones = !tombstones.is_empty();
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let use_title_index = field_mask == FieldMask::Title && field_weights.is_none();
    let body_weight_zero = field_weights.is_some_and(|fw| fw.body <= 0.0);
    let need_tc_block = matches!(field_mask, FieldMask::TitleAndCode | FieldMask::Code);
    let need_heading_block = field_mask == FieldMask::Heading;
    let need_non_body_block = body_weight_zero && field_mask != FieldMask::Body;
    let skip_block = |hdr: &BlockHeader| -> bool {
        (need_tc_block && !hdr.has_title_code())
            || (need_heading_block && !hdr.has_heading())
            || (need_non_body_block && !hdr.has_non_body())
    };

    let eval_term_doc = |cursor: &mut PostingCursor<'_>,
                         positions_ref: &Checked,
                         pos_cache: &mut DecodedPosBlock,
                         pos_vec: &mut Vec<u32>|
     -> Option<f32> {
        let qtf = cursor.current_packed_tf(bp);
        let quick_ok = match field_mask {
            FieldMask::All | FieldMask::Body => true,
            FieldMask::TitleAndCode | FieldMask::Code => (qtf & 1) != 0,
            FieldMask::Title => (qtf & 2) != 0,
            FieldMask::Heading => (qtf & 4) != 0,
        };
        if !quick_ok {
            return None;
        }
        // Body-only fast path when no custom `field_weights` are active.
        if (qtf & 5) == 0 {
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
            // - `(qtf & 5) == 0` => body-only: `(0, 0, cnt, 0)` without decoding PFOR deltas.
            // - `cnt == 1` => single occurrence: bit flags uniquely identify title/heading/code.
            // Only docs with `(qtf & 5) != 0 && cnt >= 2` decode PFOR positions.
            let cnt = cursor.current_pos_count(positions_ref, pos_cache);
            let (tf_t, tf_c, tf_b, tf_h) = if (qtf & 5) == 0 {
                (0, 0, cnt, 0)
            } else if cnt <= 1 {
                if (qtf & 2) != 0 {
                    (cnt, 0, 0, 0)
                } else if (qtf & 4) != 0 {
                    (0, 0, 0, cnt)
                } else {
                    (0, cnt, 0, 0)
                }
            } else {
                cursor.current_positions(bp, positions_ref, pos_cache, pos_vec, start.ticks);
                count_field_tfs(pos_vec)
            };
            let mask_ok = match field_mask {
                FieldMask::All => true,
                FieldMask::TitleAndCode => tf_t > 0 || tf_c > 0,
                FieldMask::Title => tf_t > 0,
                FieldMask::Code => tf_c > 0,
                FieldMask::Body => tf_b > 0,
                FieldMask::Heading => tf_h > 0,
            };
            if !mask_ok {
                None
            } else if let Some(fw) = field_weights {
                let s = bm25f_weighted_score(cursor.term_idf, tf_t, tf_c, tf_b, tf_h, fw);
                (s > 0.0).then_some(s + typed_gain(cursor.term_idf, qtf))
            } else {
                Some(bm25f_score_from_qtf(cursor.term_idf, qtf))
            }
        } else {
            Some(bm25f_score_from_qtf(cursor.term_idf, qtf))
        }
    };

    let need_cnt = metas.len();
    let expected: u64 = metas.iter().map(|m| u64::from(m.meta.df)).sum();
    // Sorting by ID or year needs neither scores nor fields, only which docs match.
    if sort_by != SortBy::Relevance
        && field_mask == FieldMask::All
        && field_weights.is_none()
        && !(require_all && metas.len() >= 2)
    {
        if start.max_matches() != u64::MAX || start.bounded_readers() {
            let matched = match docs_with_any_capped(
                seg,
                &seg.postings,
                bp,
                metas,
                filter_bm,
                filter_range,
                tombstones,
                start.max_matches(),
                start.ticks,
            ) {
                Ok(m) => m,
                Err(total) => return (Vec::new(), total),
            };
            let out = select_sorted_docs(seg, &matched, None, sort_by, limit, start.ticks);
            let total = matched.len();
            if let Some(slot) = facet_bm_out {
                *slot = Some(matched);
            }
            return (out, total);
        }
        let matched =
            docs_with_any(seg, bp, metas, filter_bm, filter_range, tombstones, start.ticks);
        let out = select_sorted_docs(seg, &matched, None, sort_by, limit, start.ticks);
        let total = matched.len();
        if let Some(slot) = facet_bm_out {
            *slot = Some(matched);
        }
        return (out, total);
    }
    let need_bm = sort_by != SortBy::Relevance || facet_bm_out.is_some();
    let mut matched_bm =
        DocCollector::new(seg, if need_bm { expected.min(start.max_matches()) } else { 0 });
    let mut heap = TopK::new(limit);
    let can_prune = sort_by == SortBy::Relevance && !need_exact_total && facet_bm_out.is_none();
    // Docs with every word wait here for their bonus instead of competing by plain score.
    let mut boosted = sort_by == SortBy::Relevance
        && enable_proximity
        && (2..=MAX_BOOSTED_TERMS).contains(&need_cnt);
    let mut found: Vec<(u32, f32, u32)> = Vec::new();
    // Set when the title alone settles the results, and only the count or facets are missing.
    let mut settled: Option<Vec<ScoredDoc>> = None;
    let mut threshold = if can_prune && !boosted { initial_threshold } else { 0.0f32 };
    let mut total = 0u64;
    let exact_fw_ub = |sm: ScoredMeta, [mt, mc, mb, mh]: [u8; 4], fw: FieldWeights| -> f32 {
        let term_idf = sm.term_idf;
        let gain = typed_gain(term_idf, u32::from(sm.lift()) << 3);
        if (mt == 255 && fw.title > 0.0)
            || (mc == 255 && fw.code > 0.0)
            || (mb == 255 && fw.body > 0.0)
            || (mh == 255 && fw.heading > 0.0)
        {
            return term_idf * 2.200_1 + gain;
        }
        bm25f_weighted_score(
            term_idf,
            u32::from(mt),
            u32::from(mc),
            u32::from(mb),
            u32::from(mh),
            fw,
        ) + gain
    };
    let max_term_ub = |sm: ScoredMeta| -> f32 {
        if let Some(fw) = field_weights {
            exact_fw_ub(sm, seg.dict().max_field_tfs(sm.tid), fw)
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
        && limit > 0
        && start.max_matches() == u64::MAX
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
                let mft0 = seg.dict().max_field_tfs(m0.tid);
                let mft1 = seg.dict().max_field_tfs(m1.tid);
                let idf_sum = m0.term_idf + m1.term_idf;
                let prox_unit = 0.85 * idf_sum;
                let max_base_sum = exact_fw_ub(m0, mft0, fw) + exact_fw_ub(m1, mft1, fw);
                let both_heading_possible = mft0[3] > 0 && mft1[3] > 0;
                let both_code_possible = mft0[1] > 0 && mft1[1] > 0;
                let min_title_wf = if both_heading_possible {
                    2.5
                } else if both_code_possible {
                    2.0
                } else {
                    1.0
                };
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
                let mut tc0 = PostingCursor::new(&seg.title_postings, t_first);
                let mut tc1 = PostingCursor::new(&seg.title_postings, t_second);
                let mut fc0 = PostingCursor::new(&seg.postings, f_first);
                let mut fc1 = PostingCursor::new(&seg.postings, f_second);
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
                let mut p_heap = TopK::new(limit);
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
                        tc0.current_positions(
                            bp,
                            &seg.title_positions,
                            &mut tp0,
                            &mut s0,
                            start.ticks,
                        );
                        tc1.current_positions(
                            bp,
                            &seg.title_positions,
                            &mut tp1,
                            &mut s1,
                            start.ticks,
                        );
                        if let Some(wf) = best_weighted_proximity_masked(
                            &[s0.as_slice(), s1.as_slice()],
                            0b001,
                            start.ticks,
                        ) {
                            if wf >= min_title_wf {
                                let p_boost = prox_unit * wf;
                                let has_cut = p_heap.len() == limit || initial_threshold > 0.0;
                                if (!has_cut || max_base_sum + p_boost > p_thr)
                                    && fc0.advance_to(bp, target) == target
                                    && fc1.advance_to(bp, target) == target
                                {
                                    if let (Some(sc0), Some(sc1)) = (
                                        eval_term_doc(&mut fc0, &seg.positions, &mut fp0, &mut s0),
                                        eval_term_doc(&mut fc1, &seg.positions, &mut fp1, &mut s1),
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
                    let docs = p_heap.into_sorted(start.ticks);
                    if can_prune {
                        return (docs, p_eval);
                    }
                    settled = Some(docs);
                    boosted = false;
                }
            }
        }
    }

    // Rare-first AND conjunction pushdown: intersects cursors with `advance_to` and decodes
    // positions ONLY for docs that survive all terms + filter + tombstones + upper-bound pruning.
    if require_all && need_cnt >= 2 {
        let mut resolved_metas: Vec<(&Checked, &Checked, ScoredMeta, usize)> =
            Vec::with_capacity(need_cnt);
        for (i, &sm) in metas.iter().enumerate() {
            if use_title_index {
                let Some(sm) = sm.in_titles(seg) else {
                    return (Vec::new(), 0);
                };
                resolved_metas.push((&seg.title_postings, &seg.title_positions, sm, i));
            } else {
                resolved_metas.push((&seg.postings, &seg.positions, sm, i));
            }
        }
        crate::sort::stable_by(&mut resolved_metas, |a, b| a.2.meta.df.cmp(&b.2.meta.df));
        let mut parts = vec![0.0f32; need_cnt];
        let mut rem_ub = vec![0.0f64; need_cnt];
        let mut acc_ub = 0.0f64;
        for i in (0..need_cnt).rev() {
            rem_ub[i] = acc_ub;
            acc_ub += f64::from(max_term_ub(resolved_metas[i].2));
        }
        if can_prune && threshold > 0.0 && sum_bound(acc_ub, need_cnt) <= threshold {
            return (Vec::new(), 0);
        }
        let mut cursors: Vec<PostingCursor<'_>> = resolved_metas
            .iter()
            .map(|&(p_ref, _, sm, _)| {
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
            if skip_block(&cursors[0].hdr) {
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
            start.ticks.tick(1);
            if doc_passes_filter(target, filter_bm, filter_range, has_tombstones, tombstones) {
                let prune_active = can_prune
                    && threshold > 0.0
                    && !boosted
                    && (heap.len() == limit || initial_threshold > 0.0);
                let mut total_sc = 0.0f64;
                let mut flags = 7u32;
                let mut all_ok = true;
                for (i, c) in cursors.iter_mut().enumerate() {
                    if let Some(sc) =
                        eval_term_doc(c, resolved_metas[i].1, &mut pos_caches[i], &mut pos_vec)
                    {
                        total_sc += f64::from(sc);
                        parts[resolved_metas[i].3] = sc;
                        flags &= c.current_packed_tf(bp);
                        if prune_active && sum_bound(total_sc + rem_ub[i], need_cnt) <= threshold {
                            all_ok = false;
                            break;
                        }
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok {
                    // In query order, since the last bits of a sum depend on its order.
                    let total_sc = parts.iter().sum::<f32>();
                    total += 1;
                    if total > start.max_matches() {
                        return (Vec::new(), total);
                    }
                    if need_bm {
                        matched_bm.insert(target);
                    }
                    if boosted {
                        found.push((target, total_sc, flags));
                        #[cfg(test)]
                        PROX_FOUND_HIGH_WATER.set(PROX_FOUND_HIGH_WATER.get().max(found.len()));
                    } else if sort_by == SortBy::Relevance {
                        push_top_k(&mut heap, &mut threshold, limit, target, total_sc, None, true);
                    }
                }
            }
            cursors[0].next_doc(bp);
        }
    } else {
        let relevance = sort_by == SortBy::Relevance;
        let open = |&sm: &ScoredMeta| {
            let (postings_ref, positions_ref, active_sm) = if use_title_index {
                (&seg.title_postings, &seg.title_positions, sm.in_titles(seg)?)
            } else {
                (&seg.postings, &seg.positions, sm)
            };
            let mut cursor = PostingCursor::new(postings_ref, active_sm);
            if let Some((lo, _)) = bounds {
                cursor.advance_to(bp, lo);
            }
            let upper = if can_prune && need_cnt == 1 { max_term_ub(active_sm) } else { f32::MAX };
            Some((cursor, positions_ref, DecodedPosBlock::default(), upper))
        };
        let mut pos_vec: Vec<u32> = Vec::with_capacity(16);

        let mut turns = 0usize;
        // Calls `$hit(doc, score, packed_tf)` for each match of one list up to doc `$last`,
        // breaking immediately when `$hit` returns `ControlFlow::Break(())`.
        macro_rules! scan {
            ($list:expr, $last:expr, $full:expr, $hit:expr) => {
                let (cursor, positions_ref, pos_cache, upper) = $list;
                while !cursor.exhausted {
                    let d = cursor.current_doc();
                    if d > $last {
                        break;
                    }
                    turns += 1;
                    start.ticks.turn(turns);
                    if skip_block(&cursor.hdr) {
                        let skip_to = cursor.hdr.last_doc.saturating_add(1);
                        cursor.advance_to(bp, skip_to);
                        continue;
                    }
                    // Later docs with an equal score rank lower, so only a higher one matters.
                    if $full {
                        if *upper <= threshold {
                            break;
                        }
                        if field_weights.is_none() {
                            if cursor.block_max() <= threshold {
                                let skip_to = cursor.hdr.last_doc.saturating_add(1);
                                cursor.advance_to(bp, skip_to);
                                continue;
                            }
                            if bm25f_score_from_qtf(cursor.term_idf, cursor.current_packed_tf(bp))
                                <= threshold
                            {
                                cursor.next_doc(bp);
                                continue;
                            }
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
                        // Weights need the places of the word in each document.
                        if field_weights.is_some() {
                            start.ticks.tick(PLACES_STEPS);
                        }
                        if let Some(sc) =
                            eval_term_doc(cursor, positions_ref, pos_cache, &mut pos_vec)
                        {
                            let flow: ControlFlow<()> = ($hit)(d, sc, cursor.current_packed_tf(bp));
                            if flow.is_break() {
                                break;
                            }
                        }
                    }
                    cursor.next_doc(bp);
                }
            };
        }

        let mut wide = SegmentScores::if_smaller_capped(
            seg,
            need_cnt,
            0,
            start.max_matches(),
            start.bounded_readers(),
        );
        let stream_wide = wide.is_none()
            && (start.max_matches() != u64::MAX || start.bounded_readers())
            && need_cnt > GROUPED_READER_BATCH;
        let mut lists: Vec<_> = if wide.is_some() || stream_wide {
            Vec::new()
        } else {
            let v: Vec<_> = metas.iter().filter_map(open).collect();
            #[cfg(test)]
            note_open_readers(v.len());
            v
        };
        if let Some(scores) = &mut wide {
            for mut list in metas.iter().filter_map(open) {
                #[cfg(test)]
                note_open_readers(1);
                start.ticks.tick_list(list.0.documents());
                scan!(&mut list, hi_bound, false, |d, sc, _| {
                    *scores.slot(d) += sc;
                    ControlFlow::Continue(())
                });
            }
            scores.drain(start.ticks, |d, sc| {
                total += 1;
                if total > start.max_matches() {
                    return;
                }
                if need_bm {
                    matched_bm.insert(d);
                }
                if relevance {
                    push_top_k(&mut heap, &mut threshold, limit, d, sc, None, false);
                }
            });
            if total > start.max_matches() {
                return (Vec::new(), total);
            }
        } else if stream_wide {
            // Keep only compact per-list next-doc positions and reopen one posting reader at a
            // time per window so grouped wide queries never hold > `GROUPED_READER_BATCH` readers.
            let lo = bounds.map_or(0, |(lo, _)| lo);
            let mut next_doc: Vec<u32> = metas
                .iter()
                .map(|sm| {
                    let active_sm = if use_title_index {
                        let Some(in_titles) = sm.in_titles(seg) else {
                            return u32::MAX;
                        };
                        in_titles
                    } else {
                        *sm
                    };
                    if active_sm.meta.is_pulsed() {
                        let d = active_sm.meta.pulsed_doc();
                        if d >= lo && d <= hi_bound {
                            d
                        } else {
                            u32::MAX
                        }
                    } else {
                        lo
                    }
                })
                .collect();
            let mut window = ScoreWindow::default();
            while let Some(base) = ScoreWindow::next_base(next_doc.iter().copied(), hi_bound) {
                start.ticks.tick(WINDOW_STEPS);
                let last = hi_bound.min(base + WINDOW_LAST);
                for (&sm, next) in metas.iter().zip(&mut next_doc) {
                    if *next > last {
                        continue;
                    }
                    start.ticks.tick(1);
                    let (postings_ref, positions_ref, active_sm) = if use_title_index {
                        let Some(in_titles) = sm.in_titles(seg) else {
                            *next = u32::MAX;
                            continue;
                        };
                        (&seg.title_postings, &seg.title_positions, in_titles)
                    } else {
                        (&seg.postings, &seg.positions, sm)
                    };
                    #[cfg(test)]
                    note_open_readers(1);
                    let mut cursor = PostingCursor::new(postings_ref, active_sm);
                    cursor.advance_to(bp, *next);
                    let mut list = (cursor, positions_ref, DecodedPosBlock::default(), f32::MAX);
                    scan!(&mut list, last, false, |d: u32, sc, qtf| {
                        window.add((d - base) as usize, sc, qtf);
                        ControlFlow::Continue(())
                    });
                    *next = if list.0.exhausted || list.0.current_doc() > hi_bound {
                        u32::MAX
                    } else {
                        list.0.current_doc()
                    };
                }
                if window
                    .try_drain(|slot, sc, matched, flags| {
                        total += 1;
                        if total > start.max_matches() {
                            return ControlFlow::Break(());
                        }
                        let d = base + slot;
                        if need_bm {
                            matched_bm.insert(d);
                        }
                        let all = matched as usize == need_cnt;
                        if boosted && all {
                            found.push((d, sc, u32::from(flags)));
                            #[cfg(test)]
                            PROX_FOUND_HIGH_WATER.set(PROX_FOUND_HIGH_WATER.get().max(found.len()));
                        } else if relevance {
                            push_top_k(&mut heap, &mut threshold, limit, d, sc, None, all);
                        }
                        ControlFlow::Continue(())
                    })
                    .is_break()
                {
                    return (Vec::new(), total);
                }
            }
        } else if let [list] = &mut lists[..] {
            let all = need_cnt == 1;
            scan!(list, hi_bound, can_prune && all && heap.len() == limit, |d, sc, _| {
                #[cfg(test)]
                SINGLE_SCAN_DOCS_VISITED.set(SINGLE_SCAN_DOCS_VISITED.get() + 1);
                total += 1;
                if total > start.max_matches() {
                    return ControlFlow::Break(());
                }
                if need_bm {
                    matched_bm.insert(d);
                }
                if relevance {
                    push_top_k(&mut heap, &mut threshold, limit, d, sc, None, all);
                }
                ControlFlow::Continue(())
            });
            if total > start.max_matches() {
                return (Vec::new(), total);
            }
        } else {
            let mut window = ScoreWindow::default();
            while let Some(base) =
                ScoreWindow::next_base(lists.iter().map(|l| l.0.current_doc()), hi_bound)
            {
                start.ticks.tick(WINDOW_STEPS);
                let last = hi_bound.min(base + WINDOW_LAST);
                for list in &mut lists {
                    scan!(list, last, false, |d: u32, sc, qtf| {
                        window.add((d - base) as usize, sc, qtf);
                        ControlFlow::Continue(())
                    });
                }
                if window
                    .try_drain(|slot, sc, matched, flags| {
                        total += 1;
                        if total > start.max_matches() {
                            return ControlFlow::Break(());
                        }
                        let d = base + slot;
                        if need_bm {
                            matched_bm.insert(d);
                        }
                        let all = matched as usize == need_cnt;
                        if boosted && all {
                            found.push((d, sc, u32::from(flags)));
                            #[cfg(test)]
                            PROX_FOUND_HIGH_WATER.set(PROX_FOUND_HIGH_WATER.get().max(found.len()));
                        } else if relevance {
                            push_top_k(&mut heap, &mut threshold, limit, d, sc, None, all);
                        }
                        ControlFlow::Continue(())
                    })
                    .is_break()
                {
                    return (Vec::new(), total);
                }
            }
        }
    }

    let matched_bm = matched_bm.into_bitmap();
    let out = if sort_by == SortBy::Relevance {
        let mut docs = settled.unwrap_or_else(|| heap.into_sorted(start.ticks));
        if !found.is_empty() {
            let mut rarest_first = metas.to_vec();
            crate::sort::unstable_by(&mut rarest_first, |a, b| a.meta.df.cmp(&b.meta.df));
            let unit = 0.85 * metas.iter().map(|m| m.term_idf).sum::<f32>();
            let bonus = Bonus { seg, bp, metas: &rarest_first, unit };
            let cutoff = if can_prune { start } else { start.open() };
            docs.extend(bonus.best(found, limit, cutoff));
            ScoredDoc::by_score(&mut docs, start.ticks);
            docs.truncate(limit);
        }
        docs
    } else {
        select_sorted_docs(seg, &matched_bm, None, sort_by, limit, start.ticks)
    };

    if let Some(slot) = facet_bm_out {
        *slot = Some(matched_bm);
    }
    (out, total)
}

/// The score of a cursor's current doc for one word of a group, or `None` when the word is not in
/// the wanted field.
#[expect(clippy::inline_always, reason = "a call here made required substrings 20% slower")]
#[inline(always)]
fn group_word_score(
    seg: &MmapSegment,
    bp: BitPacker4x,
    cursor: &mut PostingCursor<'_>,
    (pos_cache, pos_vec): (&mut DecodedPosBlock, &mut Vec<u32>),
    field_mask: FieldMask,
    fw: Option<FieldWeights>,
    ticks: &Ticks<'_>,
) -> Option<f32> {
    let qtf = cursor.current_packed_tf(bp);
    let quick_ok = match field_mask {
        FieldMask::All | FieldMask::Body => true,
        FieldMask::TitleAndCode | FieldMask::Code => (qtf & 1) != 0,
        FieldMask::Title => (qtf & 2) != 0,
        FieldMask::Heading => (qtf & 4) != 0,
    };
    if !quick_ok || ((qtf & 5) == 0 && fw.is_some_and(|fw| fw.body <= 0.0)) {
        return None;
    }
    if fw.is_none() && !matches!(field_mask, FieldMask::Code | FieldMask::Body) {
        return Some(bm25f_score_from_qtf(cursor.term_idf, qtf));
    }
    cursor.current_positions(bp, &seg.positions, pos_cache, pos_vec, ticks);
    let (tf_t, tf_c, tf_b, tf_h) = count_field_tfs(pos_vec);
    let mask_ok = match field_mask {
        FieldMask::All => true,
        FieldMask::TitleAndCode => tf_t > 0 || tf_c > 0,
        FieldMask::Title => tf_t > 0,
        FieldMask::Code => tf_c > 0,
        FieldMask::Body => tf_b > 0,
        FieldMask::Heading => tf_h > 0,
    };
    if !mask_ok {
        return None;
    }
    let Some(fw) = fw else {
        return Some(bm25f_score_from_qtf(cursor.term_idf, qtf));
    };
    let s = bm25f_weighted_score(cursor.term_idf, tf_t, tf_c, tf_b, tf_h, fw);
    (s > 0.0).then_some(s + typed_gain(cursor.term_idf, qtf))
}

/// Strict AND across pre-resolved `ScoredMeta` OR-groups (used by both synonym-AND and multi-term
/// infix-AND): every group must match at least one of its terms, taking `max(score)` within each
/// group and summing across groups. Works a [`ScoreWindow`] at a time, rarest group first, so the other
/// groups only look at docs that are still possible.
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
    max_matches: u64,
    bounded_readers: bool,
    ticks: &Ticks<'_>,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    if groups.is_empty() || groups.iter().any(Vec::is_empty) {
        return (Vec::new(), 0);
    }
    // Words in titles have lists of their own, which are much shorter.
    let mut in_titles: Vec<Vec<ScoredMeta>> = Vec::new();
    let (groups, postings) = if field_mask == FieldMask::Title && field_weights.is_none() {
        for group in groups {
            let titles = group.iter().filter_map(|sm| sm.in_titles(seg));
            in_titles.push(titles.collect());
        }
        if in_titles.iter().any(Vec::is_empty) {
            return (Vec::new(), 0);
        }
        (in_titles.as_slice(), &seg.title_postings)
    } else {
        (groups, &seg.postings)
    };
    let fw_sanitized = field_weights.map(FieldWeights::sanitized);
    let has_tombstones = !tombstones.is_empty();
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let mut pos_vec: Vec<u32> = Vec::with_capacity(16);

    // The rarest group goes first, so the others only look at docs that are still possible.
    let mut order: Vec<usize> = (0..groups.len()).collect();
    let group_df = |g: usize| groups[g].iter().map(|m| u64::from(m.meta.df)).sum::<u64>();
    crate::sort::stable_by(&mut order, |&a, &b| group_df(a).cmp(&group_df(b)));
    let expected: u64 = groups[order[0]].iter().map(|m| u64::from(m.meta.df)).sum();
    let open = |&sm| (PostingCursor::new(postings, sm), DecodedPosBlock::default());

    let mut heap = TopK::new(limit);
    let mut threshold = 0.0f32;
    let mut total_hits = 0u64;
    let need_bm = sort_by != SortBy::Relevance || facet_bm_out.is_some();
    let mut facet_acc = need_bm.then(|| DocCollector::new(seg, expected.min(max_matches)));
    let mut hit = |d: u32, sum: u128| -> bool {
        total_hits += 1;
        if total_hits > max_matches {
            return false;
        }
        if let Some(ref mut fbm) = facet_acc {
            fbm.insert(d);
        }
        if sort_by == SortBy::Relevance {
            let score = from_whole_score(sum);
            push_top_k(&mut heap, &mut threshold, limit, d, score, None, true);
        }
        true
    };
    let mut from = bounds.map_or(0, |(lo, _)| lo);

    // Whole numbers add up to the same sum in any order, and which group is rarest differs by
    // segment.
    let list_count = groups.iter().map(Vec::len).sum();
    let wide = SegmentScores::if_smaller_capped(
        seg,
        list_count,
        size_of::<u128>(),
        max_matches,
        bounded_readers,
    );
    let stream_wide = wide.is_none()
        && (max_matches != u64::MAX || bounded_readers)
        && list_count > GROUPED_READER_BATCH;
    let mut lists: Vec<Vec<(PostingCursor<'_>, DecodedPosBlock)>> = Vec::new();
    if let Some(mut group) = wide {
        let mut sums = vec![0u128; seg.meta.doc_count as usize];
        let mut kept: Vec<u64> = Vec::new();
        for (step, &g) in order.iter().enumerate() {
            for (mut c, mut pos_cache) in groups[g].iter().map(open) {
                #[cfg(test)]
                note_open_readers(1);
                ticks.tick_list(c.documents());
                let mut d = c.advance_to(bp, from);
                let mut stop = Ticks::stretch(c.documents(), d, hi_bound);
                while !c.exhausted {
                    if d > stop {
                        if d > hi_bound {
                            break;
                        }
                        ticks.look();
                        stop = Ticks::stretch(c.documents(), d, hi_bound);
                    }
                    let candidate = if step == 0 {
                        doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones)
                    } else {
                        kept[d as usize / 64] & (1 << (d % 64)) != 0
                    };
                    if candidate {
                        if let Some(sc) = group_word_score(
                            seg,
                            bp,
                            &mut c,
                            (&mut pos_cache, &mut pos_vec),
                            field_mask,
                            fw_sanitized,
                            ticks,
                        ) {
                            let best = group.slot(d);
                            *best = best.max(sc);
                        }
                    }
                    d = c.next_doc(bp);
                }
            }
            kept.clone_from(&group.seen);
            group.drain(ticks, |d, score| {
                let sum = &mut sums[d as usize];
                *sum = whole_score(score) + if step == 0 { 0 } else { *sum };
            });
        }
        for (i, &word) in kept.iter().enumerate() {
            ticks.turn(i);
            let mut bits = word;
            while bits != 0 {
                let d = i as u32 * 64 + bits.trailing_zeros();
                bits &= bits - 1;
                if !hit(d, sums[d as usize]) {
                    return (Vec::new(), total_hits);
                }
            }
        }
    } else if stream_wide {
        // Grouped wide group-AND: track only 4 bytes (`next_doc`) per list and reopen one reader at
        // a time per window so simultaneously open readers stay bounded by 1.
        let mut next_docs: Vec<Vec<u32>> = order
            .iter()
            .map(|&g| {
                groups[g]
                    .iter()
                    .map(|sm| {
                        if sm.meta.is_pulsed() {
                            let d = sm.meta.pulsed_doc();
                            if d >= from && d <= hi_bound {
                                d
                            } else {
                                u32::MAX
                            }
                        } else {
                            from
                        }
                    })
                    .collect()
            })
            .collect();
        let mut window = ScoreWindow::default();
        let mut sums = vec![0u128; WINDOW];
        let mut kept = SlotSet::default();
        'stream_windows: loop {
            for nexts in &next_docs {
                let next = nexts.iter().copied().min().unwrap_or(u32::MAX);
                if next == u32::MAX || next > hi_bound {
                    break 'stream_windows;
                }
                from = from.max(next);
            }
            let base = from & !WINDOW_LAST;
            let last = hi_bound.min(base + WINDOW_LAST);
            for (step, &g) in order.iter().enumerate() {
                ticks.tick(WINDOW_STEPS);
                if step > 0 && kept.is_empty() {
                    break;
                }
                for (&sm, next) in groups[g].iter().zip(&mut next_docs[step]) {
                    if *next > last {
                        continue;
                    }
                    ticks.tick(1);
                    #[cfg(test)]
                    note_open_readers(1);
                    let mut c = PostingCursor::new(postings, sm);
                    let mut pos_cache = DecodedPosBlock::default();
                    let mut d = c.advance_to(bp, (*next).max(from));
                    while !c.exhausted && d <= last {
                        let slot = (d - base) as usize;
                        let candidate = if step == 0 {
                            doc_passes_filter(
                                d,
                                filter_bm,
                                filter_range,
                                has_tombstones,
                                tombstones,
                            )
                        } else {
                            kept.has(slot)
                        };
                        if candidate {
                            if let Some(sc) = group_word_score(
                                seg,
                                bp,
                                &mut c,
                                (&mut pos_cache, &mut pos_vec),
                                field_mask,
                                fw_sanitized,
                                ticks,
                            ) {
                                window.raise(slot, sc);
                            }
                            d = c.next_doc(bp);
                        } else if step == 0 {
                            d = c.next_doc(bp);
                        } else {
                            match kept.first_from(slot + 1) {
                                Some(next_slot) => d = c.advance_to(bp, base + next_slot as u32),
                                None => break,
                            }
                        }
                    }
                    *next = if c.exhausted || d > hi_bound {
                        u32::MAX
                    } else {
                        d.max(last.saturating_add(1))
                    };
                }
                kept = window.seen;
                window.drain(|slot, score, _, _| {
                    let sum = &mut sums[slot as usize];
                    *sum = whole_score(score) + if step == 0 { 0 } else { *sum };
                });
            }
            let mut slot = kept.first_from(0);
            while let Some(at) = slot {
                slot = kept.first_from(at + 1);
                if !hit(base + at as u32, sums[at]) {
                    return (Vec::new(), total_hits);
                }
            }
            if last == hi_bound {
                break;
            }
            from = last + 1;
        }
    } else {
        lists = order.iter().map(|&g| groups[g].iter().map(open).collect()).collect();
        #[cfg(test)]
        note_open_readers(list_count);
    }
    let mut window = ScoreWindow::default();
    let mut sums = vec![0u128; WINDOW];
    let mut kept = SlotSet::default();
    'windows: while !lists.is_empty() {
        // No doc before the furthest group's next one can match every group.
        for g in &mut lists {
            let next = g.iter_mut().map(|(c, _)| c.advance_to(bp, from)).min().unwrap_or(u32::MAX);
            if next == u32::MAX || next > hi_bound {
                break 'windows;
            }
            from = from.max(next);
        }
        let base = from & !WINDOW_LAST;
        let last = hi_bound.min(base + WINDOW_LAST);
        for (step, g) in lists.iter_mut().enumerate() {
            ticks.tick(WINDOW_STEPS);
            for (c, pos_cache) in g.iter_mut() {
                let mut d = c.advance_to(bp, from);
                while !c.exhausted && d <= last {
                    let slot = (d - base) as usize;
                    let candidate = if step == 0 {
                        doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones)
                    } else {
                        kept.has(slot)
                    };
                    if candidate {
                        if let Some(sc) = group_word_score(
                            seg,
                            bp,
                            c,
                            (pos_cache, &mut pos_vec),
                            field_mask,
                            fw_sanitized,
                            ticks,
                        ) {
                            window.raise(slot, sc);
                        }
                        d = c.next_doc(bp);
                    } else if step == 0 {
                        d = c.next_doc(bp);
                    } else {
                        match kept.first_from(slot + 1) {
                            Some(next) => d = c.advance_to(bp, base + next as u32),
                            None => break,
                        }
                    }
                }
            }
            // Each group only looked at the docs that the ones before it kept.
            kept = window.seen;
            window.drain(|slot, score, _, _| {
                let sum = &mut sums[slot as usize];
                *sum = whole_score(score) + if step == 0 { 0 } else { *sum };
            });
        }
        let mut slot = kept.first_from(0);
        while let Some(at) = slot {
            slot = kept.first_from(at + 1);
            if !hit(base + at as u32, sums[at]) {
                return (Vec::new(), total_hits);
            }
        }
        if last == hi_bound {
            break;
        }
        from = last + 1;
    }
    let facet_acc = facet_acc.map(DocCollector::into_bitmap);
    let out = if sort_by == SortBy::Relevance {
        heap.into_sorted(ticks)
    } else {
        select_sorted_docs(seg, facet_acc.as_ref().unwrap(), None, sort_by, limit, ticks)
    };
    if let (Some(slot), Some(bm)) = (facet_bm_out, facet_acc) {
        *slot = Some(bm);
    }
    (out, total_hits)
}

/// Strict AND across synonym groups: every group must match at least one of its stems.
/// `groups` has the place of each in `flat_stems`. Supports all `FieldMask` variants, query-time `FieldWeights`, and custom `SortBy`.
#[expect(clippy::too_many_arguments, reason = "synonym-group AND scorer")]
pub(super) fn search_l1_synonym_and(
    seg: &MmapSegment,
    bp: BitPacker4x,
    groups: &[Vec<usize>],
    flat_stems: &[String],
    global_idfs: &[f32],
    typed: impl Fn(&str) -> Option<Numbers>,
    field_mask: FieldMask,
    field_weights: Option<FieldWeights>,
    sort_by: SortBy,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    max_matches: u64,
    bounded_readers: bool,
    ticks: &Ticks<'_>,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let mut resolved_groups: Vec<Vec<ScoredMeta>> = Vec::with_capacity(groups.len());
    for g in groups {
        let mut gms = Vec::with_capacity(g.len());
        for &i in g {
            let Some((tid, meta)) = seg.dict().lookup_term(&flat_stems[i]) else {
                continue;
            };
            let sm = ScoredMeta::with_global_idf(tid, meta, global_idfs[i]);
            gms.push(typed(&flat_stems[i]).map_or(sm, |typed| sm.with_typed(typed)));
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
        max_matches,
        bounded_readers,
        ticks,
        facet_bm_out,
    )
}

/// Queries with more words than this get no bonus for words close together.
pub(super) const MAX_BOOSTED_TERMS: usize = 16;
/// What that bonus is at most in the body, as a share of how much the words count together.
pub(super) const PROXIMITY_SHARE: f32 = 0.85;

/// The best docs that hold every word, scored with the bonus for words close together, and how many
/// docs were looked at.
#[expect(clippy::too_many_arguments, reason = "internal query execution helper")]
fn search_and_boosted(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    start: Cutoff<'_>,
) -> (Vec<ScoredDoc>, u64) {
    let n = metas.len();
    let has_tombstones = !tombstones.is_empty();
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let mut order: Vec<usize> = (0..n).collect();
    ScoredMeta::rarest_first(&mut order, metas);
    let rarest_first: Vec<ScoredMeta> = order.iter().map(|&i| metas[i]).collect();
    let unit = 0.85 * metas.iter().map(|sm| sm.term_idf).sum::<f32>();
    // Every doc with all the words: its plain score, which fields hold them all, and the most the
    // bonus could make of it.
    let mut cursors: Vec<PostingCursor<'_>> =
        rarest_first.iter().map(|&sm| PostingCursor::new(&seg.postings, sm)).collect();
    let mut found: Vec<(u32, f32, u32)> = Vec::new();
    let mut seen = 0u64;
    let mut target = bounds.map_or(0, |(lo, _)| lo);
    'docs: loop {
        let mut i = 0;
        while i < n {
            let d = cursors[i].advance_to(bp, target);
            if cursors[i].exhausted || d > hi_bound {
                break 'docs;
            }
            i = if d == target { i + 1 } else { usize::from(i == 0) };
            target = d;
        }
        let doc = target;
        target = doc.saturating_add(1);
        if !doc_passes_filter(doc, filter_bm, filter_range, has_tombstones, tombstones) {
            continue;
        }
        // Added up in the order of the query, because which word is rarest differs by segment and
        // the last bits of a sum depend on its order.
        let (mut parts, mut flags) = ([0.0f32; MAX_BOOSTED_TERMS], 7u32);
        for (c, &i) in cursors.iter_mut().zip(&order) {
            let qtf = c.current_packed_tf(bp);
            parts[i] = bm25f_score_from_qtf(c.term_idf, qtf);
            flags &= qtf;
        }
        let score = parts[..n].iter().sum::<f32>();
        // Bit 0: every word is in title or code. Bit 1: title. Bit 2: heading.
        if field_mask == FieldMask::TitleAndCode && flags & 1 == 0 {
            continue;
        }
        seen += 1;
        if seen > start.max_matches() {
            return (Vec::new(), seen);
        }
        let threshold = start.now();
        if threshold <= 0.0 || Bonus::most(unit, score, flags) > threshold {
            found.push((doc, score, flags));
            #[cfg(test)]
            PROX_FOUND_HIGH_WATER.set(PROX_FOUND_HIGH_WATER.get().max(found.len()));
        }
    }

    let bonus = Bonus { seg, bp, metas: &rarest_first, unit };
    (bonus.best(found, limit, start), seen)
}

/// Highest proximity field weight possible given shared packed-TF flags
/// (`bit 0 = title/code, bit 1 = title, bit 2 = heading`).
const MAX_PROX_LUT: [f32; 8] = [1.0, 2.0, 3.0, 3.0, 2.5, 2.5, 3.0, 3.0];

#[inline]
pub(super) const fn max_prox_weight(flags: u8) -> f32 {
    MAX_PROX_LUT[(flags & 7) as usize]
}

/// Maps shared packed-TF flags (`bit 0 = title/code, bit 1 = title, bit 2 = heading`) to the
/// 4-bit field mask expected by `best_weighted_proximity_masked`.
#[inline]
const fn allowed_prox_fields(flags: u8) -> u8 {
    0b0100 | ((flags & 1) << 1) | ((flags & 2) >> 1) | ((flags & 4) << 1)
}

/// The bonus for words close together: up to `unit` times 3 in the title, 2.5 in heading, 2 in code, 1 in body.
struct Bonus<'a> {
    seg: &'a MmapSegment,
    bp: BitPacker4x,
    metas: &'a [ScoredMeta],
    unit: f32,
}

impl Bonus<'_> {
    /// The highest score a doc can reach.
    #[inline]
    fn most(unit: f32, score: f32, flags: u32) -> f32 {
        score + unit * max_prox_weight(flags as u8)
    }

    /// The best `limit` docs once the bonus is added. `found` holds `(doc, plain score, flags)` for
    /// docs that have every word.
    fn best(
        &self,
        mut found: Vec<(u32, f32, u32)>,
        limit: usize,
        start: Cutoff<'_>,
    ) -> Vec<ScoredDoc> {
        let &Self { seg, bp, metas, unit } = self;
        let most = |score, flags| Self::most(unit, score, flags);
        let n = metas.len();
        // Reading word positions is the slow part. Start with the most promising docs, so that the
        // cutoff they set rules out many of the others.
        let first = (limit * 2).max(64).min(found.len());
        if first < found.len() {
            start.ticks.select(&mut found, first, |a, b| {
                most(b.1, b.2).total_cmp(&most(a.1, a.2)).then_with(|| a.0.cmp(&b.0))
            });
        }
        let (first, rest) = found.split_at_mut(first);
        let mut caches: Vec<DecodedPosBlock> = (0..n).map(|_| DecodedPosBlock::default()).collect();
        let mut positions: Vec<Vec<u32>> = (0..n).map(|_| Vec::with_capacity(8)).collect();
        let mut heap = TopK::new(limit);
        let mut threshold = start.now();
        for docs in [first, rest] {
            start.ticks.sort(docs, |a, b| a.0.cmp(&b.0));
            let mut cursors: Vec<PostingCursor<'_>> =
                metas.iter().map(|&sm| PostingCursor::new(&seg.postings, sm)).collect();
            caches.fill_with(DecodedPosBlock::default);
            for (turn, &(doc, score, flags)) in docs.iter().enumerate() {
                start.ticks.turn(turn);
                threshold = threshold.max(start.score());
                if most(score, flags) < threshold {
                    continue;
                }
                let mut slices = [&[][..]; MAX_BOOSTED_TERMS];
                for ((c, cache), list) in cursors.iter_mut().zip(&mut caches).zip(&mut positions) {
                    c.advance_to(bp, doc);
                    c.current_positions(bp, &seg.positions, cache, list, start.ticks);
                }
                for (slot, list) in slices.iter_mut().zip(&positions) {
                    *slot = list;
                }
                let fields = allowed_prox_fields(flags as u8);
                let bonus = best_weighted_proximity_masked(&slices[..n], fields, start.ticks)
                    .unwrap_or(0.0);
                let score = score + unit * bonus;
                push_top_k(&mut heap, &mut threshold, limit, doc, score, None, true);
                start.offer(score);
            }
        }
        heap.into_sorted(start.ticks)
    }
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
    start: Cutoff<'_>,
    need_exact_total: bool,
    enable_proximity_boost: bool,
    mut facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    if metas.is_empty() {
        return (Vec::new(), 0);
    }

    let start = start.for_lists(metas);
    let boosted_terms = enable_proximity_boost && (2..=MAX_BOOSTED_TERMS).contains(&metas.len());
    let count_all = need_exact_total || facet_bm_out.is_some();
    // Two words have scorers that add the bonus as they go. They skip docs, so an exact count comes
    // from a second look, without the bonus. Grouped searches (`max_matches != u64::MAX`) route
    // through `search_and_boosted` + `search_or_exact`/`search_and` so every pass stops at the cap.
    let inline_2_prox = boosted_terms
        && metas.len() == 2
        && field_mask != FieldMask::TitleAndCode
        && start.max_matches() == u64::MAX;
    if inline_2_prox && count_all {
        let run = |limit, exact, bonus, facets| {
            search_l1_metas_scored(
                seg,
                bp,
                metas,
                require_all,
                field_mask,
                filter_bm,
                filter_range,
                tombstones,
                limit,
                if exact { start.open() } else { start },
                exact,
                bonus,
                facets,
            )
        };
        let (docs, _) = run(limit, false, true, None);
        // Few matches are counted faster as they are scored.
        let few = metas.iter().map(|m| u64::from(m.meta.df)).sum::<u64>() <= SMALL_OR_POSTINGS;
        if require_all || (few && facet_bm_out.is_none()) {
            return (docs, run(1, true, false, facet_bm_out).1);
        }
        let matched =
            docs_with_any(seg, bp, metas, filter_bm, filter_range, tombstones, start.ticks);
        let total = matched.len();
        if let Some(slot) = facet_bm_out {
            *slot = Some(matched);
        }
        return (docs, total);
    }
    // Only docs with every word get the bonus, so those are scored with it first. The rest then
    // compete by their plain score, against a cutoff that is already high.
    let boosted = (boosted_terms && !inline_2_prox).then(|| {
        search_and_boosted(
            seg,
            bp,
            metas,
            field_mask,
            filter_bm,
            filter_range,
            tombstones,
            limit,
            start,
        )
    });
    if let Some((_, seen)) = &boosted {
        if *seen > start.max_matches() {
            return (Vec::new(), *seen);
        }
    }
    if require_all && facet_bm_out.is_none() {
        if let Some(found) = boosted {
            return found;
        }
    }
    let base_start = match &boosted {
        Some((docs, _)) if limit > 0 && docs.len() == limit => {
            Cutoff { at_start: start.at_start.max(just_below(docs[limit - 1].score)), ..start }
        }
        _ => start,
    };

    let (base, total) = if metas.len() == 1 {
        search_single_term(
            seg,
            &seg.postings,
            bp,
            metas[0],
            field_mask,
            filter_bm,
            filter_range,
            tombstones,
            limit,
            base_start,
            need_exact_total,
            &mut facet_bm_out,
            &[],
        )
    } else if !require_all {
        // Skipping looks at a bound of every list in each window, so short lists, and those of very many
        // words, are read whole.
        let postings = metas.iter().map(|m| u64::from(m.meta.df)).sum::<u64>();
        if need_exact_total
            || field_mask == FieldMask::TitleAndCode
            || facet_bm_out.is_some()
            || metas.len() > MAX_SKIPPING_TERMS
            || (base_start.bounded_readers() && metas.len() > GROUPED_READER_BATCH)
            || (metas.len() > 2 && postings <= SMALL_OR_POSTINGS)
        {
            search_or_exact(
                seg,
                bp,
                metas,
                field_mask,
                filter_bm,
                filter_range,
                tombstones,
                limit,
                base_start.max_matches(),
                base_start.bounded_readers(),
                start.ticks,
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
                limit,
                base_start,
                inline_2_prox,
            )
        } else {
            search_or_best(seg, bp, metas, filter_bm, filter_range, tombstones, limit, base_start)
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
            limit,
            base_start,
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
            limit,
            base_start,
            need_exact_total,
            &mut facet_bm_out,
        )
    };

    let Some((mut docs, seen)) = boosted else {
        return (base, total);
    };
    // The plain look may have skipped the docs that were already scored with their bonus.
    let total = total.max(seen);
    if !require_all {
        docs.extend(base.into_iter().filter(|sd| !sd.all_terms_matched));
        ScoredDoc::by_score(&mut docs, base_start.ticks);
        docs.truncate(limit);
    }
    (docs, total)
}

/// Subtract deleted matches from a known count. Seek a few deletions directly,
/// but intersect whole sets when a scan of the word is cheaper than the seeks.
pub(super) fn live_word_count(
    seg: &MmapSegment,
    postings: &Checked,
    sm: ScoredMeta,
    allowed: Option<&RoaringBitmap>,
    tombstones: &SegmentTombstones,
    count: u64,
    ticks: &Ticks<'_>,
) -> u64 {
    if count == 0 || tombstones.is_empty() {
        return count;
    }
    let compute = || {
        let bp = BitPacker4x::new();
        let dead = if tombstones.len() * 16 < u64::from(sm.meta.df) {
            let mut cursor = PostingCursor::new(postings, sm);
            let mut found = 0;
            tombstones.for_each_sorted(|doc| {
                ticks.tick(1);
                if allowed.is_none_or(|set| set.contains(doc)) && cursor.advance_to(bp, doc) == doc
                {
                    found += 1;
                }
                !cursor.exhausted
            });
            found
        } else {
            let mut docs = DocCollector::new(seg, u64::from(sm.meta.df));
            let bounds =
                allowed.and_then(|set| Some((set.min()?, set.max()?))).unwrap_or((0, u32::MAX));
            docs.insert_term(postings, bp, sm, None, bounds, ticks);
            let mut dead = docs.into_bitmap();
            if let Some(set) = allowed {
                dead &= set;
            }
            dead.intersection_len(&tombstones.to_roaring())
        };
        count - dead
    };
    // Title postings share term IDs with the full text but have different counts.
    if allowed.is_none()
        && std::ptr::eq(postings, &raw const seg.postings)
        && tombstones.len() >= 16
    {
        tombstones.word_count(sm.tid, compute)
    } else {
        compute()
    }
}

/// Count a word in a few runs of allowed documents by its positions in the posting list.
/// Scattered sets are cheaper to intersect as we score them.
fn count_in_runs(
    postings: &Checked,
    bp: BitPacker4x,
    sm: ScoredMeta,
    allowed: &RoaringBitmap,
) -> Option<u64> {
    let mut runs = allowed.iter();
    let mut list = PostingCursor::new(postings, sm);
    let mut count = 0;
    let df = sm.meta.df;
    for _ in 0..16 {
        let Some(run) = runs.next_range() else { return Some(count) };
        let before = list.docs_before(bp, *run.start(), df);
        let end = list.docs_before(bp, run.end().saturating_add(1), df);
        count += u64::from(end - before);
        if end == df {
            return Some(count);
        }
    }
    runs.next().is_none().then_some(count)
}

/// Use just one postings cursor for the runs and the deletions between them.
/// A clean segment can use the simpler boundary count above.
#[inline(never)]
fn live_in_runs(
    postings: &Checked,
    bp: BitPacker4x,
    sm: ScoredMeta,
    allowed: &RoaringBitmap,
    tombstones: &SegmentTombstones,
    ticks: &Ticks<'_>,
    long_runs: bool,
) -> Option<u64> {
    let mut runs = allowed.iter();
    let (mut left, shortest) = if long_runs { (32, allowed.len().div_ceil(32)) } else { (16, 1) };
    let mut scattered = false;
    let mut next_run = || {
        let run = runs.next_range()?;
        if left == 0 || u64::from(*run.end() - *run.start()) + 1 < shortest {
            scattered = true;
            return None;
        }
        left -= 1;
        Some(run)
    };
    let mut run = next_run()?;
    let mut lo = *run.start();
    let mut list = PostingCursor::new(postings, sm);
    let mut count = 0u64;
    // Count the live intervals between deletions. The cursor only moves
    // forwards, even when one deletion is beyond several whole runs.
    let mut until = |doc: u32| {
        ticks.tick(1);
        while doc >= lo && lo < u32::MAX {
            let hi = doc.min(run.end().saturating_add(1));
            let before = list.docs_before(bp, lo, sm.meta.df);
            let after = list.docs_before(bp, hi, sm.meta.df);
            count += u64::from(after - before);
            if after == sm.meta.df {
                lo = u32::MAX;
                return false;
            }
            if doc <= *run.end() {
                lo = doc.saturating_add(1);
                break;
            }
            let Some(next) = next_run() else {
                lo = u32::MAX;
                return false;
            };
            run = next;
            lo = *run.start();
        }
        true
    };
    tombstones.for_each_sorted(&mut until);
    until(u32::MAX);
    (!scattered).then_some(count)
}

#[inline]
#[expect(clippy::too_many_arguments, reason = "internal single-term scorer")]
pub(super) fn search_single_term(
    seg: &MmapSegment,
    postings: &Checked,
    bp: BitPacker4x,
    sm: ScoredMeta,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    start: Cutoff<'_>,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
    excluded: &[ScoredMeta],
) -> (Vec<ScoredDoc>, u64) {
    if start.max_matches() == u64::MAX {
        search_single_term_inner::<false>(
            seg,
            postings,
            bp,
            sm,
            field_mask,
            filter_bm,
            filter_range,
            tombstones,
            limit,
            start,
            need_exact_total,
            facet_bm_out,
            excluded,
        )
    } else {
        search_single_term_capped(
            seg,
            postings,
            bp,
            sm,
            field_mask,
            filter_bm,
            filter_range,
            tombstones,
            limit,
            start,
            need_exact_total,
            facet_bm_out,
            excluded,
        )
    }
}

#[inline(never)]
#[expect(clippy::too_many_arguments, reason = "outlined facet-bitmap single-term path")]
fn search_single_term_with_facets<const CAPPED: bool>(
    seg: &MmapSegment,
    postings: &Checked,
    bp: BitPacker4x,
    sm: ScoredMeta,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    start: Cutoff<'_>,
    slot: &mut Option<RoaringBitmap>,
) -> (Vec<ScoredDoc>, u64) {
    if CAPPED {
        let matched = match docs_with_any_capped(
            seg,
            postings,
            bp,
            &[sm],
            filter_bm,
            filter_range,
            tombstones,
            start.max_matches(),
            start.ticks,
        ) {
            Ok(m) => m,
            Err(total) => return (Vec::new(), total),
        };
        let total = matched.len();
        let docs = if limit == 0 || total == 0 {
            Vec::new()
        } else {
            search_single_term_inner::<true>(
                seg,
                postings,
                bp,
                sm,
                field_mask,
                filter_bm,
                filter_range,
                tombstones,
                limit,
                start,
                false,
                &mut None,
                &[],
            )
            .0
        };
        *slot = Some(matched);
        return (docs, total);
    }
    let docs = if limit == 0 {
        Vec::new()
    } else {
        search_single_term_inner::<false>(
            seg,
            postings,
            bp,
            sm,
            field_mask,
            filter_bm,
            filter_range,
            tombstones,
            limit,
            start,
            false,
            &mut None,
            &[],
        )
        .0
    };
    let matched = docs_with_any(seg, bp, &[sm], filter_bm, filter_range, tombstones, start.ticks);
    let total = matched.len();
    *slot = Some(matched);
    (docs, total)
}

#[cold]
#[inline(never)]
#[expect(clippy::too_many_arguments, reason = "grouped capped single-term scorer")]
fn search_single_term_capped(
    seg: &MmapSegment,
    postings: &Checked,
    bp: BitPacker4x,
    sm: ScoredMeta,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    start: Cutoff<'_>,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
    excluded: &[ScoredMeta],
) -> (Vec<ScoredDoc>, u64) {
    search_single_term_inner::<true>(
        seg,
        postings,
        bp,
        sm,
        field_mask,
        filter_bm,
        filter_range,
        tombstones,
        limit,
        start,
        need_exact_total,
        facet_bm_out,
        excluded,
    )
}

#[expect(clippy::too_many_arguments, reason = "internal single-term scorer")]
pub(super) fn search_single_term_uncapped(
    seg: &MmapSegment,
    postings: &Checked,
    bp: BitPacker4x,
    sm: ScoredMeta,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    start: Cutoff<'_>,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
    excluded: &[ScoredMeta],
) -> (Vec<ScoredDoc>, u64) {
    search_single_term_inner::<false>(
        seg,
        postings,
        bp,
        sm,
        field_mask,
        filter_bm,
        filter_range,
        tombstones,
        limit,
        start,
        need_exact_total,
        facet_bm_out,
        excluded,
    )
}

#[expect(clippy::too_many_arguments, reason = "internal single-term scorer")]
fn search_single_term_inner<const CAPPED: bool>(
    seg: &MmapSegment,
    postings: &Checked,
    bp: BitPacker4x,
    sm: ScoredMeta,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    start: Cutoff<'_>,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
    excluded: &[ScoredMeta],
) -> (Vec<ScoredDoc>, u64) {
    let initial_threshold = start.now();
    let meta = sm.meta;
    let term_idf = sm.term_idf;
    let has_filter = filter_bm.is_some() || filter_range.is_some();

    if meta.is_pulsed() {
        let d = meta.pulsed_doc();
        let qtf = meta.pulsed_tf() | Typed::new(postings, meta, sm.typed).of(0, 0);
        if (field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0)
            || !doc_passes_filter(d, filter_bm, filter_range, !tombstones.is_empty(), tombstones)
        {
            return (Vec::new(), 0);
        }
        if CAPPED && 1 > start.max_matches() {
            return (Vec::new(), 1);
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
            vec![ScoredDoc { doc_id: d, score: sc, body_pos: None, all_terms_matched: true }],
            1,
        );
    }

    if field_mask == FieldMask::All {
        if let Some(slot) = facet_bm_out.as_deref_mut() {
            return search_single_term_with_facets::<CAPPED>(
                seg,
                postings,
                bp,
                sm,
                field_mask,
                filter_bm,
                filter_range,
                tombstones,
                limit,
                start,
                slot,
            );
        }
    }

    let bcnt = meta.block_count();
    let full_slice = postings.slice(meta.postings_offset as usize, meta.postings_len() as usize);
    let sbytes = skip_table_bytes(bcnt);
    let split = full_slice.len().saturating_sub(sbytes);
    let slice = &full_slice[..split];
    let num_skips = skip_entries_count(bcnt);
    let skip_table = &full_slice[split..split + num_skips * SKIP_ENTRY_BYTES];
    let stride_max_qtfs = &full_slice[split + num_skips * SKIP_ENTRY_BYTES..];

    let mut heap = TopK::new(limit);
    let mut threshold = initial_threshold;
    let lift = sm.lift();
    let mut threshold_q6 = threshold_max_noncompetitive_q6(term_idf, lift, threshold);
    let mut typed = Typed::new(postings, meta, sm.typed);
    // Apart, as a search without such words should do nothing for them for each document.
    let keep_best =
        if lift == 0 { keep_best_of_block::<0> } else { keep_best_of_block::<TYPED_LIFT> };
    let seeded = initial_threshold > 0.0;
    let mut docs_buf = [0u32; BLOCK_LEN];
    let mut tfs_buf = [0u32; BLOCK_LEN];
    let mut facet_acc = facet_bm_out.is_some().then(|| {
        DocCollector::new(
            seg,
            if CAPPED { u64::from(meta.df).min(start.max_matches()) } else { u64::from(meta.df) },
        )
    });
    let mut single = match excluded {
        [word] => Some(PostingCursor::new(postings, *word)),
        _ => None,
    };
    let mut many = if excluded.len() > 1 {
        excluded.iter().map(|&word| PostingCursor::new(postings, word)).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut refused = 0u32;
    let budget = (meta.df / 64).clamp(128, 4096);
    let dead = (!tombstones.is_empty()).then_some(tombstones);
    let has_tombstones = !excluded.is_empty() || !tombstones.is_empty();

    let fast_tomb_total = if field_mask == FieldMask::All
        && !has_filter
        && facet_acc.is_none()
        && has_tombstones
        && excluded.is_empty()
        && (!CAPPED || tombstones.len() * 16 < u64::from(meta.df))
        && (tombstones.len() * 8 < u64::from(meta.df)
            || (need_exact_total
                && meta.df >= 1024
                && u64::from(meta.df) * 64 >= u64::from(seg.meta.doc_count)))
    {
        Some(live_word_count(seg, postings, sm, None, tombstones, u64::from(meta.df), start.ticks))
    } else {
        None
    };

    // The sparse filter walk also returns an exact count when the caller only asks for hits.
    let filter_total = filter_bm.and_then(|bm| {
        if !excluded.is_empty() || field_mask != FieldMask::All || meta.df < 1024 || bm.len() < 1024
        {
            return None;
        }
        let sparse = bm.len() * 2 < u64::from(meta.df);
        if !need_exact_total && (!sparse || (seeded && sm.max_score <= threshold)) {
            return None;
        }
        let count = if tombstones.is_empty() {
            count_in_runs(postings, bp, sm, bm)
        } else {
            let few_deleted = tombstones.len() * 64 < u64::from(meta.df);
            if few_deleted
                || (sparse
                    && limit <= 32
                    && facet_acc.is_none()
                    && tombstones.len() * 8 <= bm.len())
            {
                live_in_runs(postings, bp, sm, bm, tombstones, start.ticks, !few_deleted)
            } else {
                None
            }
        };
        if count.is_some() {
            return count;
        }
        // For scattered documents, intersect whole words of bits instead of testing each posting.
        if CAPPED || sparse || u64::from(meta.df) * 64 < u64::from(seg.meta.doc_count) {
            return None;
        }
        let mut docs = DocCollector::new(seg, u64::from(meta.df));
        let bounds = (bm.min()?, bm.max()?);
        docs.insert_term(postings, bp, sm, None, bounds, start.ticks);
        let mut found = docs.into_bitmap();
        if has_tombstones {
            found -= tombstones.to_roaring().as_ref();
        }
        Some(found.intersection_len(bm))
    });
    // A contiguous filter need not test every hit against the deletions
    // just to count it. Read the document IDs in the range without scores.
    let range_total = filter_range.and_then(|(lo, hi)| {
        if CAPPED
            || !need_exact_total
            || !has_tombstones
            || field_mask != FieldMask::All
            || !excluded.is_empty()
            || facet_acc.is_some()
            || hi - lo < 8192
            || u64::from(meta.df) * 64 < u64::from(seg.meta.doc_count)
        {
            return None;
        }
        let mut docs = DocCollector::new(seg, u64::from(meta.df));
        docs.insert_term(postings, bp, sm, None, (lo, hi), start.ticks);
        let found = docs.into_bitmap();
        Some(found.len() - found.intersection_len(&tombstones.to_roaring()))
    });
    let count_known = filter_total.is_some()
        || range_total.is_some()
        || (field_mask == FieldMask::All
            && !has_filter
            && (!has_tombstones || fast_tomb_total.is_some()));
    let can_skip_by_score = facet_acc.is_none() && (!need_exact_total || count_known);
    let mut matched_count = if let Some(exact) = fast_tomb_total.or(range_total) {
        exact
    } else if field_mask == FieldMask::All && !has_filter && !has_tombstones {
        u64::from(meta.df)
    } else {
        0u64
    };
    if CAPPED {
        let known = filter_total.unwrap_or(matched_count);
        if known > start.max_matches() {
            return (Vec::new(), known);
        }
    }
    if can_skip_by_score && seeded && sm.max_score <= threshold {
        return (Vec::new(), filter_total.unwrap_or(matched_count));
    }
    let count_each = fast_tomb_total.is_none()
        && range_total.is_none()
        && (field_mask == FieldMask::TitleAndCode || has_filter || has_tombstones);

    // Contiguous-range ACL fast path: jumps directly to `lo` via skip table and scans ONLY `[lo, hi]`.
    if let Some((lo, hi)) = filter_range {
        let mut cursor = PostingCursor::new(postings, sm);
        if cursor.advance_to(bp, lo) <= hi {
            for block in 0.. {
                start.ticks.turn(block);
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
                    (seeded || heap.len() == limit) && cursor.block_max() <= threshold;
                if fully_inside
                    && non_competitive
                    && field_mask == FieldMask::All
                    && (!has_tombstones || range_total.is_some())
                    && facet_acc.is_none()
                {
                    if count_each {
                        matched_count += hdr.count() as u64;
                        if CAPPED && matched_count > start.max_matches() {
                            return (Vec::new(), matched_count);
                        }
                    }
                    if hdr.last_doc >= hi || !cursor.advance_block() {
                        break;
                    }
                    continue;
                }
                let cnt = hdr.count();
                let payload = &cursor.postings_slice[cursor.block_offset + hdr.header_bytes()..];
                count_doc_block();
                if field_mask == FieldMask::All && !has_tombstones && facet_acc.is_none() {
                    // Every doc of the range counts, and only those that can win need a look.
                    let mut range = 0..cnt;
                    if !fully_inside {
                        decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                        let before = |end| docs_buf[..cnt].partition_point(|&d| u64::from(d) < end);
                        range = before(u64::from(lo))..before(u64::from(hi) + 1);
                    }
                    matched_count += range.len() as u64;
                    if CAPPED && matched_count > start.max_matches() {
                        return (Vec::new(), matched_count);
                    }
                    if !non_competitive {
                        decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
                        keep_best(
                            bp,
                            &hdr,
                            payload,
                            &tfs_buf,
                            range,
                            &mut docs_buf,
                            !fully_inside,
                            (term_idf, cursor.block(), &mut typed),
                            limit,
                            seeded,
                            &mut heap,
                            &mut threshold,
                            &mut threshold_q6,
                        );
                    }
                    if can_skip_by_score
                        && (seeded || heap.len() == limit)
                        && sm.max_score <= threshold
                    {
                        break;
                    }
                    if hdr.last_doc >= hi || !cursor.advance_block() {
                        break;
                    }
                    continue;
                }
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
                        if CAPPED && matched_count > start.max_matches() {
                            return (Vec::new(), matched_count);
                        }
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
                            bm25f_score_from_qtf(
                                term_idf,
                                tfs_buf[i] | typed.of(cursor.block(), i),
                            ),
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
        return (heap.into_sorted(start.ticks), matched_count);
    }

    if let Some(fbm) = filter_bm {
        if filter_total.is_none() && fbm.len() * 2 < u64::from(meta.df) {
            let mut cursor = PostingCursor::new(postings, sm);
            for (turn, fd) in fbm.iter().enumerate() {
                start.ticks.turn(turn);
                if cursor.advance_to(bp, fd) == fd {
                    if has_tombstones && tombstones.contains(fd) {
                        continue;
                    }
                    if field_mask == FieldMask::All
                        && (seeded || heap.len() == limit)
                        && cursor.block_max() <= threshold
                    {
                        matched_count += 1;
                        if CAPPED && matched_count > start.max_matches() {
                            return (Vec::new(), matched_count);
                        }
                        if let Some(ref mut acc) = facet_acc {
                            acc.insert(fd);
                        }
                        continue;
                    }
                    let qtf = cursor.current_packed_tf(bp);
                    if field_mask == FieldMask::All || (qtf & 1) != 0 {
                        matched_count += 1;
                        if CAPPED && matched_count > start.max_matches() {
                            return (Vec::new(), matched_count);
                        }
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
            return (heap.into_sorted(start.ticks), matched_count);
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
        start.ticks.turn(blk_i as usize);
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
        let non_competitive = has_cutoff && hdr.max_qtf() <= threshold_q6;
        if can_skip_by_score && non_competitive {
            continue;
        }
        if unfiltered_fast {
            // Only documents with the word as typed could still win, and none has it.
            if has_cutoff
                && lift != 0
                && hdr.max_qtf() <= threshold_max_noncompetitive_q6(term_idf, 0, threshold)
                && typed.is_none_in(blk_i - 1)
            {
                continue;
            }
            count_doc_block();
            decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
            keep_best(
                bp,
                &hdr,
                payload,
                &tfs_buf,
                0..hdr.count(),
                &mut docs_buf,
                false,
                (term_idf, blk_i - 1, &mut typed),
                limit,
                seeded,
                &mut heap,
                &mut threshold,
                &mut threshold_q6,
            );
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
                if CAPPED && matched_count > start.max_matches() {
                    return (Vec::new(), matched_count);
                }
                continue;
            }

            let cnt = hdr.count();
            let need_score = !(non_competitive && field_mask == FieldMask::All);
            if rc < (cnt as u64) * 4 {
                count_doc_block();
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
                            if CAPPED && matched_count > start.max_matches() {
                                return (Vec::new(), matched_count);
                            }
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
                                bm25f_score_from_qtf(
                                    term_idf,
                                    tfs_buf[slot] | typed.of(blk_i - 1, slot),
                                ),
                                None,
                                true,
                            );
                            if threshold.to_bits() != prev_thr.to_bits() {
                                threshold_q6 =
                                    threshold_max_noncompetitive_q6(term_idf, lift, threshold);
                            }
                        }
                    }
                }
            } else if need_score
                && !need_exact_total
                && facet_acc.is_none()
                && field_mask == FieldMask::All
            {
                // Broad filter + top-K only: check `qtf >= min_qtf` BEFORE decoding docs or
                // probing `fbm.contains(d)`, avoiding O(N) `fbm.range` scans on sparse blocks.
                count_doc_block();
                decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
                let mut docs_ready = false;
                let is_consec = hdr.is_consecutive();
                let mut cutoff = has_cutoff;
                let mut min_qtf = if cutoff { (u32::from(threshold_q6) + 1) << 3 } else { 0 };
                for (i, &qtf) in tfs_buf[..cnt].iter().enumerate() {
                    if qtf < min_qtf {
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
                        bm25f_score_from_qtf(term_idf, qtf | typed.of(blk_i - 1, i)),
                        None,
                        true,
                    );
                    if !cutoff && heap.len() == limit {
                        cutoff = true;
                        threshold_q6 = threshold_max_noncompetitive_q6(term_idf, lift, threshold);
                        min_qtf = (u32::from(threshold_q6) + 1) << 3;
                    } else if threshold.to_bits() != prev_thr.to_bits() {
                        threshold_q6 = threshold_max_noncompetitive_q6(term_idf, lift, threshold);
                        if cutoff {
                            min_qtf = (u32::from(threshold_q6) + 1) << 3;
                        }
                    }
                }
            } else {
                count_doc_block();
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
                        if CAPPED && matched_count > start.max_matches() {
                            return (Vec::new(), matched_count);
                        }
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
                            bm25f_score_from_qtf(term_idf, tfs_buf[i] | typed.of(blk_i - 1, i)),
                            None,
                            true,
                        );
                        if threshold.to_bits() != prev_thr.to_bits() {
                            threshold_q6 =
                                threshold_max_noncompetitive_q6(term_idf, lift, threshold);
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
            if !excluded.is_empty() {
                start.ticks.look();
                // Try the cheapest lists that could cover every match on their own,
                // then the largest remaining ones.
                if refused >= budget {
                    let mut docs =
                        docs_with_any(seg, bp, &[sm], None, None, tombstones, start.ticks);
                    let mut words = excluded.to_vec();
                    let rank = |word: &ScoredMeta| {
                        if word.meta.df >= meta.df {
                            (false, word.meta.df)
                        } else {
                            (true, u32::MAX - word.meta.df)
                        }
                    };
                    crate::sort::unstable_by(&mut words, |a, b| rank(a).cmp(&rank(b)));
                    for word in words {
                        docs -= docs_with_any(
                            seg,
                            bp,
                            &[word],
                            None,
                            None,
                            &SegmentTombstones::empty(),
                            start.ticks,
                        );
                        if docs.is_empty() {
                            return (Vec::new(), 0);
                        }
                    }
                    // Earlier blocks have already contributed to the heap and the lower bound.
                    let mut cursor = PostingCursor::new(postings, sm);
                    for (i, d) in docs.range(hdr.first_doc..).enumerate() {
                        start.ticks.turn(i);
                        cursor.advance_to(bp, d);
                        let qtf = cursor.current_packed_tf(bp);
                        if (seeded || heap.len() == limit) && (qtf >> 3) <= u32::from(threshold_q6)
                        {
                            continue;
                        }
                        matched_count += 1;
                        push_top_k(
                            &mut heap,
                            &mut threshold,
                            limit,
                            d,
                            bm25f_score_from_qtf(term_idf, qtf),
                            None,
                            true,
                        );
                        threshold_q6 = threshold_max_noncompetitive_q6(term_idf, lift, threshold);
                    }
                    break;
                }
            }
            // Fast tombstone / exclusion-only path for top-K: filter by `qtf >= min_qtf`
            // BEFORE decoding docs or probing `tombstones.contains(d)`.
            count_doc_block();
            decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
            let mut docs_ready = false;
            let is_consec = hdr.is_consecutive();
            let mut cutoff = has_cutoff;
            let mut min_qtf = if cutoff { (u32::from(threshold_q6) + 1) << 3 } else { 0 };
            for (i, &qtf) in tfs_buf[..cnt].iter().enumerate() {
                if qtf < min_qtf {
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
                if dead.is_some_and(|set| set.contains(d)) {
                    continue;
                }
                if let Some(word) = &mut single {
                    if word.advance_to(bp, d) == d {
                        refused += 1;
                        continue;
                    }
                } else if many.iter_mut().any(|word| word.advance_to(bp, d) == d) {
                    refused += 1;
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
                    bm25f_score_from_qtf(term_idf, qtf | typed.of(blk_i - 1, i)),
                    None,
                    true,
                );
                if !cutoff && heap.len() == limit {
                    cutoff = true;
                    threshold_q6 = threshold_max_noncompetitive_q6(term_idf, lift, threshold);
                    min_qtf = (u32::from(threshold_q6) + 1) << 3;
                } else if threshold.to_bits() != prev_thr.to_bits() {
                    threshold_q6 = threshold_max_noncompetitive_q6(term_idf, lift, threshold);
                    if cutoff {
                        min_qtf = (u32::from(threshold_q6) + 1) << 3;
                    }
                }
            }
            continue;
        }
        count_doc_block();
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
                if CAPPED && matched_count > start.max_matches() {
                    return (Vec::new(), matched_count);
                }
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
                    bm25f_score_from_qtf(term_idf, tfs_buf[i] | typed.of(blk_i - 1, i)),
                    None,
                    true,
                );
                if threshold.to_bits() != prev_thr.to_bits() {
                    threshold_q6 = threshold_max_noncompetitive_q6(term_idf, lift, threshold);
                }
            }
        }
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm.into_bitmap());
    }

    (heap.into_sorted(start.ticks), filter_total.unwrap_or(matched_count))
}

/// Keeps those docs in `range` of a block that are among the best. All that have too few of the word are
/// left out by their frequency, so that most blocks need no docs. `has_docs` says that `docs` has them.
#[expect(clippy::too_many_arguments, reason = "a block and the best docs so far")]
fn keep_best_of_block<const LIFT: u8>(
    bp: BitPacker4x,
    hdr: &BlockHeader,
    payload: &[u8],
    tfs: &[u32; BLOCK_LEN],
    range: Range<usize>,
    docs: &mut [u32; BLOCK_LEN],
    mut has_docs: bool,
    (term_idf, block, typed): (f32, u32, &mut Typed<'_>),
    limit: usize,
    seeded: bool,
    best: &mut TopK,
    threshold: &mut f32,
    threshold_q6: &mut u8,
) {
    let least = |q6: u8| (u32::from(q6) + 1) << 3;
    // The same for documents that do not have the word as typed.
    let mut plain_q6 = 0;
    if LIFT != 0 {
        plain_q6 = threshold_max_noncompetitive_q6(term_idf, 0, *threshold);
    }
    for from in range.clone().step_by(16) {
        let to = range.end.min(from + 16);
        // Without a branch for each, as few blocks have more than one or two that can win.
        let too_few = |tfs: &[u32]| {
            let least = least(*threshold_q6) as i32;
            tfs.iter().fold(0, |any, &tf| any | u32::from(tf as i32 >= least)) == 0
        };
        if (seeded || best.len() == limit) && too_few(&tfs[from..to]) {
            continue;
        }
        for i in from..to {
            if seeded || best.len() == limit {
                if tfs[i] < least(*threshold_q6) {
                    continue;
                }
                if LIFT != 0 && tfs[i] < least(plain_q6) && typed.of(block, i) == 0 {
                    continue;
                }
            }
            if !has_docs {
                decode_block_docs(bp, hdr, payload, docs);
                has_docs = true;
            }
            let typed = if LIFT == 0 { 0 } else { typed.of(block, i) };
            let score = bm25f_score_from_qtf(term_idf, tfs[i] | typed);
            let before = *threshold;
            push_top_k(best, threshold, limit, docs[i], score, None, true);
            if threshold.to_bits() != before.to_bits() {
                *threshold_q6 = threshold_max_noncompetitive_q6(term_idf, LIFT, *threshold);
                if LIFT != 0 {
                    plain_q6 = threshold_max_noncompetitive_q6(term_idf, 0, *threshold);
                }
            }
        }
    }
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
    start: Cutoff<'_>,
    prox_unit: f32,
    max_prox_3: f32,
    p0: &mut DecodedPosBlock,
    p1: &mut DecodedPosBlock,
    s0: &mut Vec<u32>,
    s1: &mut Vec<u32>,
    heap: &mut TopK,
    threshold: &mut f32,
    eval_count: &mut u64,
) -> TitlePass1Outcome {
    let (Some(sm0), Some(sm1)) = (m0.in_titles(seg), m1.in_titles(seg)) else {
        return TitlePass1Outcome::RunPass2SkipTitle;
    };
    let (rare, common) = if sm0.meta.df <= sm1.meta.df { (sm0, sm1) } else { (sm1, sm0) };
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let mut c0 = PostingCursor::new(&seg.title_postings, rare);
    let mut c1 = PostingCursor::new(&seg.title_postings, common);
    if let Some((lo, _)) = bounds {
        c0.advance_to(bp, lo);
        c1.advance_to(bp, lo);
    }
    let has_tombstones = !tombstones.is_empty();
    let max_pair = c0.term_max_score + c1.term_max_score + max_prox_3;
    let non_title_wf = if seg.meta.avgdl_heading > 0.0
        && seg.dict().max_field_tfs(m0.tid)[3] > 0
        && seg.dict().max_field_tfs(m1.tid)[3] > 0
    {
        2.5
    } else {
        2.0
    };
    // Bound any non-title or sub-non-title-wf title match using FULL segment max scores.
    let non_title_max = m0.max_score + m1.max_score + prox_unit * non_title_wf;
    // The word counts that cannot beat `applied`.
    let (mut min_q0, mut min_q1, mut applied) = (0, 0, 0.0f32);
    let mut had_ambiguous_title = false;
    // The blocks of both words can win up to this doc, as long as `applied` stays.
    let mut open_to = None;

    loop {
        *threshold = threshold.max(start.now());
        let has_cutoff = *threshold > 0.0;
        if threshold.to_bits() != applied.to_bits() {
            applied = *threshold;
            open_to = None;
            min_q0 = max_noncompetitive_q6_with(c0.term_idf, c0.lift, applied, |s| {
                s + c1.term_max_score + max_prox_3
            });
            min_q1 = max_noncompetitive_q6_with(c1.term_idf, c1.lift, applied, |s| {
                c0.term_max_score + s + max_prox_3
            });
        }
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
        if has_cutoff && open_to.is_none_or(|to| target > to) {
            let (bm1, end1) = c1.shallow_seek_block_max(target);
            if end1 == u32::MAX {
                break;
            }
            let bm0 = c0.block_max();
            if bm0 + bm1 + max_prox_3 <= *threshold {
                let jump = c0.hdr.last_doc.min(end1).saturating_add(1);
                c0.advance_to(bp, jump);
                continue;
            }
            open_to = Some(c0.hdr.last_doc.min(end1));
        }
        let mut d1 = c1.advance_to(bp, target);
        if d1 == u32::MAX || d1 > hi_bound {
            break;
        }
        if c1.hdr.max_qtf() <= min_q1 {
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
        if ((q1 % TYPED) >> 3) > u32::from(min_q1)
            && doc_passes_filter(target, filter_bm, filter_range, has_tombstones, tombstones)
        {
            let q0 = c0.current_packed_tf(bp);
            let base_sc =
                bm25f_score_from_qtf(c0.term_idf, q0) + bm25f_score_from_qtf(c1.term_idf, q1);
            *eval_count += 1;
            if !has_cutoff || base_sc + max_prox_3 > *threshold {
                c0.current_positions(bp, &seg.title_positions, p0, s0, start.ticks);
                c1.current_positions(bp, &seg.title_positions, p1, s1, start.ticks);
                match best_weighted_proximity_masked(
                    &[s0.as_slice(), s1.as_slice()],
                    0b001,
                    start.ticks,
                ) {
                    Some(wf) if wf >= non_title_wf => {
                        let sc = base_sc + prox_unit * wf;
                        push_top_k(heap, threshold, limit, target, sc, None, true);
                        start.offer(sc);
                    }
                    _ => {
                        had_ambiguous_title = true;
                    }
                }
            }
        }
        c0.next_doc(bp);
    }

    if *threshold > non_title_max {
        TitlePass1Outcome::ExactDone
    } else if !had_ambiguous_title {
        TitlePass1Outcome::RunPass2SkipTitle
    } else {
        heap.clear();
        *threshold = start.now();
        *eval_count = 0;
        TitlePass1Outcome::RunPass2Full
    }
}

/// Zero-allocation stack-cursor Block-Max WAND for 2-term OR (`family | leave`) with ACL range
/// pushdown and optional exact inline title-weighted proximity scoring.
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
    start: Cutoff<'_>,
    inline_proximity: bool,
) -> (Vec<ScoredDoc>, u64) {
    let mut threshold = start.now();
    let idf_sum = m0.term_idf + m1.term_idf;
    let prox_unit = if inline_proximity { 0.85 * idf_sum } else { 0.0 };
    let max_prox_3 = prox_unit * 3.0;
    if threshold > 0.0 && m0.max_score + m1.max_score + max_prox_3 <= threshold {
        return (Vec::new(), 0);
    }
    let has_tombstones = !tombstones.is_empty();
    let mut heap = TopK::new(limit);
    let mut eval_count = 0u64;

    POS_SCRATCH.with(|cell| {
        let mut pool = cell.borrow_mut();
        let PosScratchPool { caches, vecs } = &mut *pool;
        let (caches_l, caches_r) = caches.split_at_mut(1);
        let (vecs_l, vecs_r) = vecs.split_at_mut(1);
        let (p0, p1) = (&mut caches_l[0], &mut caches_r[0]);
        let (s0, s1) = (&mut vecs_l[0], &mut vecs_r[0]);

        let mut skip_both_title = false;
        // The title pass may have offered these already.
        let mut offer_both_title = true;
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
                start,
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
                TitlePass1Outcome::RunPass2Full => offer_both_title = false,
            }
        }

        let mut c0 = PostingCursor::new(&seg.postings, m0);
        let mut c1 = PostingCursor::new(&seg.postings, m1);
        let hi_bound = if let Some((lo, hi)) = filter_doc_bounds(filter_bm, filter_range) {
            c0.advance_to(bp, lo);
            c1.advance_to(bp, lo);
            hi
        } else {
            u32::MAX
        };
        // A doc from the title pass can hold the place of an equal one that comes before it.
        let cut = |t: f32| if skip_both_title { just_below(t) } else { t };
        let has_heading_seg = seg.meta.avgdl_heading > 0.0;
        let non_title_wf = if has_heading_seg
            && seg.dict().max_field_tfs(m0.tid)[3] > 0
            && seg.dict().max_field_tfs(m1.tid)[3] > 0
        {
            2.5
        } else {
            2.0
        };
        let prox_2 = prox_unit * 2.0;
        let prox_25 = prox_unit * 2.5;
        let pass2_max_prox = if !inline_proximity {
            0.0
        } else if skip_both_title {
            prox_unit * non_title_wf
        } else {
            max_prox_3
        };
        let block_prox_bound = |ha: &BlockHeader, hb: &BlockHeader| -> f32 {
            if !inline_proximity {
                0.0
            } else if !skip_both_title && ha.has_title() && hb.has_title() {
                max_prox_3
            } else if has_heading_seg && ha.has_heading() && hb.has_heading() {
                prox_25
            } else if ha.has_title_code() && hb.has_title_code() {
                prox_2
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
            threshold = threshold.max(start.now());
            let has_cutoff = threshold > 0.0;

            if da == db {
                let max_pair = a.term_max_score + b.term_max_score + pass2_max_prox;
                if has_cutoff && max_pair <= cut(threshold) {
                    break;
                }
                let (bm_a, end_a) = (a.block_max(), a.hdr.last_doc);
                let (bm_b, end_b) = (b.block_max(), b.hdr.last_doc);
                let b_prox = block_prox_bound(&a.hdr, &b.hdr);
                if has_cutoff && bm_a + bm_b + b_prox <= cut(threshold) {
                    let target = end_a.min(end_b).saturating_add(1).max(da.saturating_add(1));
                    a.advance_to(bp, target);
                    b.advance_to(bp, target);
                    continue;
                }
                if doc_passes_filter(da, filter_bm, filter_range, has_tombstones, tombstones) {
                    let q0 = a.current_packed_tf(bp);
                    let q1 = b.current_packed_tf(bp);
                    let fflags = ((q0 & q1) & 7) as u8;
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
                            } else if has_heading_seg && (fflags & 4) != 0 {
                                prox_25
                            } else if both_tc {
                                prox_2
                            } else {
                                prox_unit
                            };
                            if !has_cutoff || base_sc + doc_max_prox > cut(threshold) {
                                let allowed_fields = u8::from(both_title)
                                    | (u8::from(both_tc) << 1)
                                    | 0b0100
                                    | if has_heading_seg { (fflags & 4) << 1 } else { 0 };
                                a.current_positions(bp, &seg.positions, pa, sa, start.ticks);
                                b.current_positions(bp, &seg.positions, pb, sb, start.ticks);
                                let sc = if let Some(wf) = best_weighted_proximity_masked(
                                    &[sa.as_slice(), sb.as_slice()],
                                    allowed_fields,
                                    start.ticks,
                                ) {
                                    base_sc + prox_unit * wf
                                } else {
                                    base_sc
                                };
                                push_top_k(&mut heap, &mut threshold, limit, da, sc, None, true);
                                if offer_both_title || !both_title {
                                    start.offer(sc);
                                }
                            }
                        } else {
                            push_top_k(&mut heap, &mut threshold, limit, da, base_sc, None, true);
                            start.offer(base_sc);
                        }
                    }
                }
                a.next_doc(bp);
                b.next_doc(bp);
            } else if !has_cutoff || a.term_max_score > cut(threshold) {
                let (bm_a, end_a) = (a.block_max(), a.hdr.last_doc);
                if has_cutoff && bm_a <= cut(threshold) {
                    let target = end_a.saturating_add(1).min(db).max(da.saturating_add(1));
                    a.advance_to(bp, target);
                    continue;
                }
                if doc_passes_filter(da, filter_bm, filter_range, has_tombstones, tombstones) {
                    let sc = a.current_score(bp);
                    eval_count += 1;
                    push_top_k(&mut heap, &mut threshold, limit, da, sc, None, false);
                    start.offer(sc);
                }
                a.next_doc(bp);
            } else {
                if db == u32::MAX
                    || db > hi_bound
                    || a.term_max_score + b.term_max_score + pass2_max_prox <= cut(threshold)
                {
                    break;
                }
                let (bm_a, end_a) = a.shallow_seek_block_max(db);
                let (bm_b, end_b) = (b.block_max(), b.hdr.last_doc);
                let b_prox = block_prox_bound(a.shallow_block(db), &b.hdr);
                if bm_a + bm_b + b_prox <= cut(threshold) {
                    let target = end_a.min(end_b).saturating_add(1).max(db.saturating_add(1));
                    a.advance_to(bp, target);
                    b.advance_to(bp, target);
                    continue;
                }
                a.advance_to(bp, db);
            }
        }
    });

    (heap.into_sorted(start.ticks), eval_count)
}

/// The best docs of an OR, a window of docs at a time. In each window, the words with the lowest
/// bounds that cannot reach the cutoff together are only looked up for docs that another word found
/// and that could still get in with them. Counts the docs that were scored.
#[expect(clippy::too_many_arguments, reason = "internal multi-term scorer")]
pub(super) fn search_or_best(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    start: Cutoff<'_>,
) -> (Vec<ScoredDoc>, u64) {
    let mut threshold = start.now();
    let has_tombstones = !tombstones.is_empty();
    let (mut from, hi_bound) =
        filter_doc_bounds(filter_bm, filter_range).unwrap_or((0, u32::MAX - 1));
    let n = metas.len();
    let open = || metas.iter().map(|&sm| PostingCursor::new(&seg.postings, sm)).collect();
    // One reader of each word goes through whole windows, the other from one promising doc to the next.
    let (mut scans, mut looks): (Vec<PostingCursor<'_>>, Vec<PostingCursor<'_>>) = (open(), open());
    let mut heap = TopK::new(limit);
    let mut window = ScoreWindow::default();
    let mut scored = 0u64;
    let mut bounds: Vec<(f32, usize)> = Vec::with_capacity(n);
    let is_enough = |most: f64, threshold: f32| threshold <= 0.0 || sum_bound(most, n) > threshold;
    // Scores a doc that has `most` at most. `left` are the words that were not read, lowest bound first.
    let mut look_up = |doc: u32, mut most: f64, mut left: &[(f32, usize)], threshold: &mut f32| {
        if !doc_passes_filter(doc, filter_bm, filter_range, has_tombstones, tombstones) {
            return;
        }
        while let Some((&(bound, i), others)) = left.split_last() {
            left = others;
            most -= f64::from(bound);
            if looks[i].advance_to(bp, doc) == doc {
                most += f64::from(looks[i].current_score(bp));
            }
            if !is_enough(most, *threshold) {
                return;
            }
        }
        // In the order of the words, since the last bits of a sum depend on its order.
        let (mut score, mut matched) = (0.0f32, 0);
        for look in &mut looks {
            if look.advance_to(bp, doc) == doc {
                score += look.current_score(bp);
                matched += 1;
            }
        }
        scored += 1;
        push_top_k(&mut heap, threshold, limit, doc, score, None, matched == n);
        // A doc with every word may have been offered before, with its bonus.
        if matched < n {
            start.offer(score);
        }
    };
    while from <= hi_bound {
        // Not for each document, which would take part of the time that this scorer saves.
        start.ticks.tick(16 * n as u32);
        // The next window that has any of the words.
        let next = |list: &mut PostingCursor<'_>| {
            let (_, end) = list.shallow_seek_block_max(from);
            if end == u32::MAX {
                end
            } else {
                list.shallow_block(from).first_doc.max(from)
            }
        };
        let first = scans.iter_mut().map(next).min().unwrap_or(u32::MAX);
        if first > hi_bound {
            break;
        }
        let base = first & !WINDOW_LAST;
        let last = hi_bound.min(base + WINDOW_LAST);
        bounds.clear();
        for (i, list) in scans.iter_mut().enumerate() {
            let (mut most, mut at) = (0.0f32, first);
            while at <= last {
                let (block_most, end) = list.shallow_seek_block_max(at);
                if end == u32::MAX || list.shallow_block(at).first_doc > last {
                    break;
                }
                most = most.max(block_most);
                at = end + 1;
            }
            if most > 0.0 {
                bounds.push((most, i));
            }
        }
        crate::sort::unstable_by(&mut bounds, |a, b| a.0.total_cmp(&b.0));
        threshold = threshold.max(start.now());
        let (mut rest, mut skipped) = (0.0f64, 0);
        for &(most, _) in &bounds {
            let with = rest + f64::from(most);
            if is_enough(with, threshold) {
                break;
            }
            (rest, skipped) = (with, skipped + 1);
        }
        from = last + 1;
        let (left, read) = bounds.split_at(skipped);
        if let &[(_, i)] = read {
            let list = &mut scans[i];
            let mut doc = list.advance_to(bp, first);
            while doc <= last {
                let block = f64::from(list.block_max());
                if !is_enough(block + rest, threshold) {
                    // The next window may need the rest of a block that goes on there.
                    if list.hdr.last_doc >= last {
                        break;
                    }
                    doc = list.advance_to(bp, list.hdr.last_doc + 1);
                    continue;
                }
                let most = f64::from(list.current_score(bp)) + rest;
                if is_enough(most, threshold) {
                    look_up(doc, most, left, &mut threshold);
                }
                doc = list.next_doc(bp);
            }
            continue;
        }
        for &(_, i) in read {
            let list = &mut scans[i];
            let mut doc = list.advance_to(bp, first);
            while doc <= last {
                let slot = (doc - base) as usize;
                window.seen.insert(slot);
                window.scores[slot] += list.current_score(bp);
                doc = list.next_doc(bp);
            }
        }
        for (at, scores) in window.scores.as_chunks_mut::<64>().0.iter_mut().enumerate() {
            let seen = std::mem::take(&mut window.seen.0[at]);
            if seen == 0 {
                continue;
            }
            let mut promising = seen;
            // To look at all scores at once pays off for more than a few.
            if seen.count_ones() > 8 {
                // What the words that were read have to reach. A little lower, as it is rounded.
                let least =
                    (f64::from(threshold) * 1e-6f64.mul_add(-(n as f64), 1.0) - rest) as f32;
                let mut high = 0u64;
                for (bit, score) in scores.iter().enumerate() {
                    high |= u64::from(*score >= least) << bit;
                }
                promising &= high;
            }
            while promising != 0 {
                let slot = promising.trailing_zeros() as usize;
                promising &= promising - 1;
                let most = f64::from(scores[slot]) + rest;
                if is_enough(most, threshold) {
                    look_up(base + (at * 64 + slot) as u32, most, left, &mut threshold);
                }
            }
            scores.fill(0.0);
        }
    }
    (heap.into_sorted(start.ticks), scored)
}

/// One score for every doc of a segment. A window needs a reader for each list at the same time, and
/// a substring can match more words than there is memory for readers. This takes the lists one after
/// another instead.
struct SegmentScores {
    scores: Vec<f32>,
    seen: Vec<u64>,
}

impl SegmentScores {
    /// `Some` when readers for `lists` lists would take more memory than this does, with
    /// `other_bytes` per doc that the caller needs beside it.
    fn if_smaller(seg: &MmapSegment, lists: usize, other_bytes: usize) -> Option<Self> {
        let docs = seg.meta.doc_count as usize;
        let reader = size_of::<PostingCursor<'_>>() + size_of::<DecodedPosBlock>();
        (lists > 64 && lists * reader > docs * (size_of::<f32>() + other_bytes)).then(|| {
            #[cfg(test)]
            {
                SEGMENT_SCORES_HIGH_WATER.set(SEGMENT_SCORES_HIGH_WATER.get().max(docs));
                super::filter::note_collector_len(docs);
            }
            Self { scores: vec![0.0; docs], seen: vec![0; docs.div_ceil(64)] }
        })
    }

    /// Like [`Self::if_smaller`], but never allocates a whole-segment array when `bounded_readers`
    /// is set or `max_matches` is smaller than the segment's document count so grouped queries
    /// (including disjunctive facet sibling passes) stay on bounded windows.
    fn if_smaller_capped(
        seg: &MmapSegment,
        lists: usize,
        other_bytes: usize,
        max_matches: u64,
        bounded_readers: bool,
    ) -> Option<Self> {
        if bounded_readers
            || (max_matches != u64::MAX && u64::from(seg.meta.doc_count) > max_matches)
        {
            return None;
        }
        Self::if_smaller(seg, lists, other_bytes)
    }

    #[inline]
    fn slot(&mut self, doc: u32) -> &mut f32 {
        self.seen[doc as usize / 64] |= 1 << (doc % 64);
        &mut self.scores[doc as usize]
    }

    /// Calls `hit(doc, score)` in doc order and empties the scores.
    fn drain(&mut self, ticks: &Ticks<'_>, mut hit: impl FnMut(u32, f32)) {
        for (i, word) in self.seen.iter_mut().enumerate() {
            ticks.turn(i);
            let mut bits = std::mem::take(word);
            while bits != 0 {
                let doc = i * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                hit(doc as u32, std::mem::take(&mut self.scores[doc]));
            }
        }
    }
}

/// An OR of more words than this is scored in full.
const MAX_SKIPPING_TERMS: usize = 64;

/// Docs scored together by [`ScoreWindow`]. Its arrays stay inside the CPU's first-level cache.
pub(crate) const WINDOW: usize = 4096;
pub(crate) const WINDOW_LAST: u32 = WINDOW as u32 - 1;
/// What reading the places of a word in a document is for the clock.
pub(crate) const PLACES_STEPS: u32 = 4;
/// What reading a window is for the clock.
pub(crate) const WINDOW_STEPS: u32 = 64;

/// A bit for each doc of a window.
#[derive(Clone, Copy)]
pub(super) struct SlotSet([u64; WINDOW / 64]);

impl Default for SlotSet {
    fn default() -> Self {
        Self([0; WINDOW / 64])
    }
}

impl SlotSet {
    /// The slots from `first` to `last`.
    pub(super) fn range(first: u32, last: u32) -> Self {
        let mut slots = Self::default();
        for (word, start) in slots.0.iter_mut().zip((0..).step_by(64)) {
            if first < start + 64 && last >= start {
                let from = first.saturating_sub(start);
                let to = (last - start).min(63);
                *word = u64::MAX << from & u64::MAX >> (63 - to);
            }
        }
        slots
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.iter().all(|word| *word == 0)
    }

    pub(super) fn count(&self) -> usize {
        self.0.iter().map(|word| word.count_ones() as usize).sum()
    }

    #[inline]
    pub(super) fn remove(&mut self, slot: usize) {
        self.0[slot / 64] &= !(1 << (slot % 64));
    }

    pub(super) fn subtract(&mut self, other: &Self) {
        self.0.iter_mut().zip(other.0).for_each(|(word, gone)| *word &= !gone);
    }

    /// Calls `hit` with every slot in the set, in order.
    #[inline]
    pub(super) fn each(&self, mut hit: impl FnMut(usize)) {
        for (i, &word) in self.0.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                hit(i * 64 + bits.trailing_zeros() as usize);
                bits &= bits - 1;
            }
        }
    }

    /// Calls `hit` with every slot in the set, in order, stopping early on `ControlFlow::Break`.
    #[inline]
    pub(super) fn try_each(
        &self,
        mut hit: impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        for (i, &word) in self.0.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                hit(i * 64 + bits.trailing_zeros() as usize)?;
                bits &= bits - 1;
            }
        }
        ControlFlow::Continue(())
    }

    #[inline]
    pub(super) fn insert(&mut self, slot: usize) {
        self.0[slot / 64] |= 1 << (slot % 64);
    }

    #[inline]
    pub(super) fn has(&self, slot: usize) -> bool {
        self.0[slot / 64] & (1 << (slot % 64)) != 0
    }

    /// The first slot from `from` on that is in the set.
    #[inline]
    pub(super) fn first_from(&self, from: usize) -> Option<usize> {
        let mut i = from / 64;
        let mut bits = self.0.get(i)? & (u64::MAX << (from % 64));
        while bits == 0 {
            i += 1;
            bits = *self.0.get(i)?;
        }
        Some(i * 64 + bits.trailing_zeros() as usize)
    }
}

/// Scores for `WINDOW` consecutive docs in flat arrays, so that adding one term's score to a doc
/// needs neither a hash table nor a merge of all the lists.
pub(crate) struct ScoreWindow {
    scores: Box<[f32; WINDOW]>,
    /// Matched terms, above two bits: a bit is set when some term is *not* in the title, or not in
    /// the title or code.
    matched: Box<[u32; WINDOW]>,
    seen: SlotSet,
}

impl Default for ScoreWindow {
    fn default() -> Self {
        Self {
            scores: Box::new([0.0; WINDOW]),
            matched: Box::new([0; WINDOW]),
            seen: SlotSet::default(),
        }
    }
}

impl ScoreWindow {
    /// First doc of the window that holds the lowest of `docs`, or `None` when all are past `hi`.
    /// An exhausted cursor reports `u32::MAX`.
    pub(crate) fn next_base(docs: impl Iterator<Item = u32>, hi: u32) -> Option<u32> {
        let doc = docs.min()?;
        (doc != u32::MAX && doc <= hi).then_some(doc & !WINDOW_LAST)
    }

    #[inline]
    pub(crate) fn add(&mut self, slot: usize, score: f32, field_flags: u32) {
        self.seen.insert(slot);
        self.scores[slot] += score;
        self.matched[slot] = (self.matched[slot] + 8) | (!field_flags & 7);
    }

    /// Keeps the highest score a doc is given instead of their sum.
    #[inline]
    pub(crate) fn raise(&mut self, slot: usize, score: f32) {
        self.seen.insert(slot);
        self.scores[slot] = self.scores[slot].max(score);
    }

    /// Calls `hit(slot, score, matched terms, field flags all terms share)` in doc order and empties the window.
    pub(crate) fn drain(&mut self, mut hit: impl FnMut(u32, f32, u32, u8)) {
        for (i, word) in self.seen.0.iter_mut().enumerate() {
            let mut bits = std::mem::take(word);
            while bits != 0 {
                let slot = i * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let score = std::mem::take(&mut self.scores[slot]);
                let matched = std::mem::take(&mut self.matched[slot]);
                hit(slot as u32, score, matched >> 3, (!matched & 7) as u8);
            }
        }
    }

    /// Like [`Self::drain`], stopping immediately when `hit` returns `ControlFlow::Break(())`.
    /// Callers breaking early drop the window instead of reusing it.
    pub(crate) fn try_drain(
        &mut self,
        mut hit: impl FnMut(u32, f32, u32, u8) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        for (i, word) in self.seen.0.iter_mut().enumerate() {
            let mut bits = std::mem::take(word);
            while bits != 0 {
                let slot = i * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let score = std::mem::take(&mut self.scores[slot]);
                let matched = std::mem::take(&mut self.matched[slot]);
                hit(slot as u32, score, matched >> 3, (!matched & 7) as u8)?;
            }
        }
        ControlFlow::Continue(())
    }
}

/// Below this many postings in all, an OR reads its lists whole instead of merging cursors.
const SMALL_OR_POSTINGS: u64 = 4096;

/// Scores the union of a few short posting lists, one list after the other. A table of bits finds the
/// docs that are in several lists; there are few when the words are variants of one another. Calls
/// `hit(doc, score, matched_all_terms)` once per match, in no particular order, and
/// returns how many there were. Returns `None`, with nothing scored, when too many docs repeat.
fn score_small_or(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    field_mask: FieldMask,
    expected: u64,
    keep: impl Fn(u32) -> bool,
    mut hit: impl FnMut(u32, f32, bool),
) -> Option<u64> {
    /// In place of the frequency of a doc that has its score. No doc has this many of a word.
    const DONE: u32 = u32::MAX;
    let mut postings: Vec<(u32, u32)> = Vec::with_capacity(expected as usize);
    let mut lists: Vec<(std::ops::Range<usize>, f32)> = Vec::with_capacity(metas.len());
    for &sm in metas {
        let start = postings.len();
        PostingCursor::new(&seg.postings, sm).drain_into(
            bp,
            field_mask == FieldMask::TitleAndCode,
            &mut postings,
        );
        lists.push((start..postings.len(), sm.term_idf));
    }
    // Where docs share a bit, a few that are in one list get the closer look too, which finds the same.
    let words = postings.len().min(seg.meta.doc_count as usize / 64 + 1).next_power_of_two();
    let mut seen = vec![0u64; words];
    let mut repeated: Vec<u32> = Vec::new();
    for &(d, _) in &postings {
        let word = &mut seen[(d as usize / 64) & (words - 1)];
        let bit = 1u64 << (d % 64);
        if *word & bit != 0 {
            repeated.push(d);
        }
        *word |= bit;
    }
    if repeated.len() * 8 > postings.len() {
        return None;
    }
    crate::sort::unstable(&mut repeated);
    repeated.dedup();
    let mut total = 0u64;
    for d in repeated {
        let (mut score, mut matched) = (0.0f32, 0usize);
        for (range, idf) in &lists {
            let list = &mut postings[range.clone()];
            if let Ok(i) = list.binary_search_by_key(&d, |&(doc, _)| doc) {
                score += bm25f_score_from_qtf(*idf, list[i].1);
                matched += 1;
                list[i].1 = DONE;
            }
        }
        if keep(d) {
            total += 1;
            hit(d, score, matched == metas.len());
        }
    }
    let single = metas.len() == 1;
    for (range, idf) in lists {
        for &(d, qtf) in &postings[range] {
            if qtf != DONE && keep(d) {
                total += 1;
                hit(d, bm25f_score_from_qtf(idf, qtf), single);
            }
        }
    }
    Some(total)
}

/// Scores every match of an OR, a [`ScoreWindow`] at a time: for exact totals, facets,
/// `@(title,code)` queries and ORs of many words.
#[expect(clippy::too_many_arguments, reason = "internal OR scorer that visits every match")]
pub(super) fn search_or_exact(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    max_matches: u64,
    bounded_readers: bool,
    ticks: &Ticks<'_>,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let total_terms = metas.len();
    let has_tombstones = !tombstones.is_empty();
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let expected: u64 = metas.iter().map(|m| u64::from(m.meta.df)).sum();
    if total_terms <= 8
        && expected <= SMALL_OR_POSTINGS
        && expected <= max_matches
        && facet_bm_out.is_none()
    {
        let mut heap = TopK::new(limit);
        let mut threshold = 0.0f32;
        let hit = |d, score, all| {
            if heap.len() < limit || score >= threshold {
                push_top_k(&mut heap, &mut threshold, limit, d, score, None, all);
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
            return (heap.into_sorted(ticks), total);
        }
    }
    let open = |&sm| {
        let mut c = PostingCursor::new(&seg.postings, sm);
        if let Some((lo, _)) = bounds {
            c.advance_to(bp, lo);
        }
        c
    };
    let mut heap = TopK::new(limit);
    let mut threshold = 0.0f32;
    let mut total_hits = 0u64;
    let mut facet_acc =
        facet_bm_out.is_some().then(|| DocCollector::new(seg, expected.min(max_matches)));
    // Calls `$hit(doc, score, packed frequency)` for the matches of one list up to doc `$last`.
    macro_rules! scan {
        ($cursor:expr, $last:expr, $hit:expr) => {
            let c = $cursor;
            let mut d = c.current_doc();
            while !c.exhausted && d <= $last {
                if doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones) {
                    let qtf = c.current_packed_tf(bp);
                    if field_mask == FieldMask::All || (qtf & 1) != 0 {
                        $hit(d, bm25f_score_from_qtf(c.term_idf, qtf), qtf);
                    }
                }
                d = c.next_doc(bp);
            }
        };
    }

    if let Some(mut all) =
        SegmentScores::if_smaller_capped(seg, total_terms, 0, max_matches, bounded_readers)
    {
        for sm in metas {
            #[cfg(test)]
            note_open_readers(1);
            ticks.tick_list(sm.meta.df);
            let mut list = open(sm);
            loop {
                let stop = Ticks::stretch(sm.meta.df, list.current_doc(), hi_bound);
                scan!(&mut list, stop, |d, score, _| *all.slot(d) += score);
                if list.exhausted || list.current_doc() > hi_bound {
                    break;
                }
                ticks.look();
            }
        }
        all.drain(ticks, |d, score| {
            total_hits += 1;
            if total_hits > max_matches {
                return;
            }
            if let Some(ref mut acc) = facet_acc {
                acc.insert(d);
            }
            if heap.len() < limit || score > threshold {
                push_top_k(&mut heap, &mut threshold, limit, d, score, None, false);
            }
        });
        if total_hits > max_matches {
            return (Vec::new(), total_hits);
        }
        if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
            *slot = Some(bm.into_bitmap());
        }
        return (heap.into_sorted(ticks), total_hits);
    }

    if (max_matches != u64::MAX || bounded_readers) && total_terms > GROUPED_READER_BATCH {
        // Grouped wide OR (> `GROUPED_READER_BATCH` terms): keep only 4 bytes (`next_doc`) per
        // term and open one `PostingCursor` at a time per window.
        let lo = bounds.map_or(0, |(lo, _)| lo);
        let mut next_doc: Vec<u32> = metas
            .iter()
            .map(|sm| {
                if sm.meta.is_pulsed() {
                    let d = sm.meta.pulsed_doc();
                    if d >= lo && d <= hi_bound {
                        d
                    } else {
                        u32::MAX
                    }
                } else {
                    lo
                }
            })
            .collect();
        let mut window = ScoreWindow::default();
        while let Some(base) = ScoreWindow::next_base(next_doc.iter().copied(), hi_bound) {
            let last = hi_bound.min(base + WINDOW_LAST);
            ticks.tick(WINDOW_STEPS);
            for (&sm, next) in metas.iter().zip(&mut next_doc) {
                if *next > last {
                    continue;
                }
                ticks.tick(1);
                if sm.meta.is_pulsed() {
                    let d = *next;
                    if doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones) {
                        let qtf = sm.meta.pulsed_tf()
                            | Typed::new(&seg.postings, sm.meta, sm.typed).of(0, 0);
                        if field_mask == FieldMask::All || (qtf & 1) != 0 {
                            window.add(
                                (d - base) as usize,
                                bm25f_score_from_qtf(sm.term_idf, qtf),
                                qtf,
                            );
                        }
                    }
                    *next = u32::MAX;
                    continue;
                }
                #[cfg(test)]
                note_open_readers(1);
                let mut c = PostingCursor::new(&seg.postings, sm);
                c.advance_to(bp, *next);
                scan!(&mut c, last, |d: u32, score, qtf| {
                    window.add((d - base) as usize, score, qtf);
                });
                *next = if c.exhausted || c.current_doc() > hi_bound {
                    u32::MAX
                } else {
                    c.current_doc()
                };
            }
            if window
                .try_drain(|slot, score, matched, _| {
                    total_hits += 1;
                    if total_hits > max_matches {
                        return ControlFlow::Break(());
                    }
                    if let Some(ref mut acc) = facet_acc {
                        acc.insert(base + slot);
                    }
                    if heap.len() < limit || score > threshold {
                        let all = matched as usize == total_terms;
                        let d = base + slot;
                        push_top_k(&mut heap, &mut threshold, limit, d, score, None, all);
                    }
                    ControlFlow::Continue(())
                })
                .is_break()
            {
                return (Vec::new(), total_hits);
            }
        }
        if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
            *slot = Some(bm.into_bitmap());
        }
        return (heap.into_sorted(ticks), total_hits);
    }

    let mut cursors: Vec<PostingCursor<'_>> =
        metas.iter().map(open).filter(|c| !c.exhausted && c.current_doc() <= hi_bound).collect();
    #[cfg(test)]
    note_open_readers(cursors.len());
    let mut window = ScoreWindow::default();
    while let Some(base) =
        ScoreWindow::next_base(cursors.iter().map(PostingCursor::current_doc), hi_bound)
    {
        let last = hi_bound.min(base + WINDOW_LAST);
        ticks.tick(WINDOW_STEPS);
        for c in &mut cursors {
            scan!(c, last, |d: u32, score, qtf| window.add((d - base) as usize, score, qtf));
        }
        if window
            .try_drain(|slot, score, matched, _| {
                total_hits += 1;
                if total_hits > max_matches {
                    return ControlFlow::Break(());
                }
                if let Some(ref mut acc) = facet_acc {
                    acc.insert(base + slot);
                }
                if heap.len() < limit || score > threshold {
                    let all = matched as usize == total_terms;
                    let d = base + slot;
                    push_top_k(&mut heap, &mut threshold, limit, d, score, None, all);
                }
                ControlFlow::Continue(())
            })
            .is_break()
        {
            return (Vec::new(), total_hits);
        }
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm.into_bitmap());
    }
    (heap.into_sorted(ticks), total_hits)
}

/// Zero-allocation stack-cursor 2-term AND scorer with ACL range pushdown and exact inline
/// title-weighted proximity scoring.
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
    start: Cutoff<'_>,
    inline_proximity: bool,
) -> (Vec<ScoredDoc>, u64) {
    let mut threshold = start.now();
    let idf_sum = m0.term_idf + m1.term_idf;
    let prox_unit = if inline_proximity { 0.85 * idf_sum } else { 0.0 };
    let max_prox_3 = prox_unit * 3.0;
    if threshold > 0.0 && m0.max_score + m1.max_score + max_prox_3 <= threshold {
        return (Vec::new(), 0);
    }
    let mut heap = TopK::new(limit);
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
        // The title pass may have offered these already.
        let mut offer_both_title = true;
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
                start,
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
                TitlePass1Outcome::RunPass2Full => offer_both_title = false,
            }
        }

        let (rare, common) = if m0.meta.df <= m1.meta.df { (m0, m1) } else { (m1, m0) };
        let bounds = filter_doc_bounds(filter_bm, filter_range);
        let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
        let mut c0 = PostingCursor::new(&seg.postings, rare);
        let mut c1 = PostingCursor::new(&seg.postings, common);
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
        // A doc from the title pass can hold the place of an equal one that comes before it.
        let cut = |t: f32| if skip_both_title { just_below(t) } else { t };
        let has_heading_seg = seg.meta.avgdl_heading > 0.0;
        let non_title_wf = if has_heading_seg
            && seg.dict().max_field_tfs(m0.tid)[3] > 0
            && seg.dict().max_field_tfs(m1.tid)[3] > 0
        {
            2.5
        } else {
            2.0
        };
        let prox_2 = prox_unit * 2.0;
        let prox_25 = prox_unit * 2.5;
        let pass2_max_prox = if !inline_proximity {
            0.0
        } else if skip_both_title {
            prox_unit * non_title_wf
        } else {
            max_prox_3
        };
        let block_prox_bound = |ha: &BlockHeader, hb: &BlockHeader| -> f32 {
            if !inline_proximity {
                0.0
            } else if !skip_both_title && ha.has_title() && hb.has_title() {
                max_prox_3
            } else if has_heading_seg && ha.has_heading() && hb.has_heading() {
                prox_25
            } else if ha.has_title_code() && hb.has_title_code() {
                prox_2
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
            threshold = threshold.max(start.now());
            let has_cutoff = threshold > 0.0;
            if has_cutoff {
                if c0.term_max_score + c1.term_max_score + pass2_max_prox <= cut(threshold) {
                    break;
                }
                let (bm1, end1) = c1.shallow_seek_block_max(target);
                if end1 == u32::MAX {
                    break;
                }
                let bm0 = c0.block_max();
                let b_prox = block_prox_bound(&c0.hdr, c1.shallow_block(target));
                if bm0 + bm1 + b_prox <= cut(threshold) {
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
                let fflags = ((q0 & q1) & 7) as u8;
                if !(skip_both_title && (fflags & 2) != 0) {
                    let base_sc = bm25f_score_from_qtf(c0.term_idf, q0)
                        + bm25f_score_from_qtf(c1.term_idf, q1);
                    total_hits += 1;
                    if inline_proximity {
                        let both_title = !skip_both_title && (fflags & 2) != 0;
                        let both_tc = (fflags & 1) != 0;
                        let doc_max_prox = if both_title {
                            max_prox_3
                        } else if has_heading_seg && (fflags & 4) != 0 {
                            prox_25
                        } else if both_tc {
                            prox_2
                        } else {
                            prox_unit
                        };
                        if !has_cutoff || base_sc + doc_max_prox > cut(threshold) {
                            let allowed_fields = u8::from(both_title)
                                | (u8::from(both_tc) << 1)
                                | 0b0100
                                | if has_heading_seg { (fflags & 4) << 1 } else { 0 };
                            c0.current_positions(bp, &seg.positions, p0, s0, start.ticks);
                            c1.current_positions(bp, &seg.positions, p1, s1, start.ticks);
                            let sc = if let Some(wf) = best_weighted_proximity_masked(
                                &[s0.as_slice(), s1.as_slice()],
                                allowed_fields,
                                start.ticks,
                            ) {
                                base_sc + prox_unit * wf
                            } else {
                                base_sc
                            };
                            push_top_k(&mut heap, &mut threshold, limit, target, sc, None, true);
                            if offer_both_title || !both_title {
                                start.offer(sc);
                            }
                        }
                    } else {
                        push_top_k(&mut heap, &mut threshold, limit, target, base_sc, None, true);
                        start.offer(base_sc);
                    }
                }
            }
            c0.next_doc(bp);
        }
    });

    (heap.into_sorted(start.ticks), total_hits)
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
    start: Cutoff<'_>,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let can_bm_skip = !need_exact_total && facet_bm_out.is_none();
    let start = if can_bm_skip { start } else { start.open() };
    let mut threshold = start.now();
    if threshold > 0.0 && metas.iter().map(|sm| sm.max_score).sum::<f32>() <= threshold {
        return (Vec::new(), 0);
    }
    let mut order: Vec<usize> = (0..metas.len()).collect();
    ScoredMeta::rarest_first(&mut order, metas);
    let mut parts = vec![0.0f32; metas.len()];
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let mut cursors: Vec<PostingCursor<'_>> = order
        .iter()
        .map(|&i| {
            let mut c = PostingCursor::new(&seg.postings, metas[i]);
            if let Some((lo, _)) = bounds {
                c.advance_to(bp, lo);
            }
            c
        })
        .collect();
    if cursors.iter().any(|c| c.exhausted || c.current_doc() > hi_bound) {
        return (Vec::new(), 0);
    }

    let mut heap = TopK::new(limit);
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
        threshold = threshold.max(start.now());
        if can_bm_skip && threshold > 0.0 {
            let mut max_sum = f64::from(cursors[0].block_max());
            let mut min_end = cursors[0].hdr.last_doc;
            for c in &mut cursors[1..] {
                let (bmax, bend) = c.shallow_seek_block_max(target);
                if bend == u32::MAX {
                    break 'and_loop;
                }
                max_sum += f64::from(bmax);
                if bend < min_end {
                    min_end = bend;
                }
            }
            if sum_bound(max_sum, metas.len()) <= threshold {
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
            for (c, &i) in cursors.iter_mut().zip(&order) {
                let qtf = c.current_packed_tf(bp);
                if field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0 {
                    field_ok = false;
                    break;
                }
                parts[i] = bm25f_score_from_qtf(c.term_idf, qtf);
            }
            if field_ok {
                let score = parts.iter().sum::<f32>();
                total_hits += 1;
                if total_hits > start.max_matches() {
                    return (Vec::new(), total_hits);
                }
                if let Some(ref mut fbm) = facet_acc {
                    fbm.insert(target);
                }
                push_top_k(&mut heap, &mut threshold, limit, target, score, None, true);
                start.offer(score);
            }
        }

        cursors[0].next_doc(bp);
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm);
    }
    (heap.into_sorted(start.ticks), total_hits)
}

#[cfg(test)]
mod tests {
    use crate::doc::FilterSpec;
    use crate::schema::StemmerMode;
    use crate::{DocInput, FieldMask, IndexSchema, QueryKind, SearchRequest, TalonEngine};

    /// Numbers that look random, the same in each run.
    struct Numbers(u64);

    impl Numbers {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (self.0 >> 33) % n
        }

        /// The first word is in many texts, and each later one in fewer.
        fn words(&mut self, count: usize) -> Vec<String> {
            let mut word =
                || format!("w{}", self.below(90) * self.below(90) * self.below(90) / 8100);
            (0..count).map(|_| word()).collect()
        }
    }

    /// The hits of a search for any of `terms`, with the exact total or without.
    fn hits(
        engine: &TalonEngine,
        terms: &[String],
        limit: usize,
        year_min: Option<u32>,
        enable_proximity_boost: bool,
        need_exact_total: bool,
    ) -> Vec<(u64, u32)> {
        let query = QueryKind::Terms {
            terms: terms.to_vec(),
            require_all: false,
            field_mask: FieldMask::All,
            highlight: false,
        };
        let req = SearchRequest {
            query,
            filter: FilterSpec { year_min, ..FilterSpec::default() },
            limit,
            enable_proximity_boost,
            need_exact_total,
            ..SearchRequest::default()
        };
        let hits = engine.search(&req).unwrap().hits;
        hits.iter().map(|h| (h.id, h.score.to_bits())).collect()
    }

    /// Common words come and go. A rare word is dense for a while, many times in each text, and then
    /// goes on thinly, so that one of its blocks lies in several windows. The best score jumps from
    /// window to window.
    #[test]
    fn skipping_finds_the_best_when_words_come_and_go() {
        let dir = std::env::temp_dir().join(format!("talon_or_runs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema = IndexSchema { language: StemmerMode::None, ..IndexSchema::default() };
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        let mut numbers = Numbers(11);
        // Where it starts, how many texts it is dense for, and how many times it is in each of those.
        let rare: Vec<_> = (0..40)
            .map(|_| (numbers.below(15_000), 60 + numbers.below(400), 1 + numbers.below(4)))
            .collect();
        // The last text of its run, one text in how many has it, and how many times.
        let mut common = [(0, 1, 0); 8];
        let mut docs = Vec::new();
        for id in 1..=20_000 {
            let mut body = Vec::new();
            for (word, &(start, dense, times)) in rare.iter().enumerate() {
                if (start..start + dense).contains(&id) {
                    body.extend(vec![format!("r{word}"); times as usize]);
                } else if (start..start + 9_000).contains(&id) && numbers.below(40) == 0 {
                    body.push(format!("r{word}"));
                }
            }
            for (word, run) in common.iter_mut().enumerate() {
                if run.0 < id {
                    let every = [2, 5, 100_000][numbers.below(3) as usize];
                    *run = (id + 200 + numbers.below(5_000), every, 1 + numbers.below(5));
                }
                if numbers.below(run.1) == 0 {
                    body.extend(vec![format!("c{word}"); run.2 as usize]);
                }
            }
            body.resize(body.len().max(30), "other".to_string());
            // Texts are kept in the order of their years, the latest first.
            let year = 2030 - (id / 1000) as u32;
            docs.push(DocInput { id, year, body: body.join(" "), ..DocInput::default() });
        }
        engine.upsert_batch_live(docs).unwrap();
        engine.flush_l0(2).unwrap();
        for id in (1..20_000).step_by(17) {
            engine.delete_live(id).unwrap();
        }
        for at in 0..400 {
            let mut terms = vec![format!("r{}", at % 40)];
            terms.extend((0..2 + at % 4).map(|_| format!("c{}", numbers.below(8))));
            let year_min = (at % 4 == 0).then(|| 2010 + numbers.below(20) as u32);
            let search =
                |exact| hits(&engine, &terms, 1 + at / 3 % 3, year_min, at % 8 == 1, exact);
            assert_eq!(search(false), search(true), "{terms:?} {at}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn skipping_finds_what_reading_every_list_finds() {
        let dir = std::env::temp_dir().join(format!("talon_or_best_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema = IndexSchema { language: StemmerMode::None, ..IndexSchema::default() };
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        let mut numbers = Numbers(7);
        let mut docs = Vec::new();
        for id in 1..=14_000 {
            // Long runs of short texts and of long ones, so that windows differ in what they can reach.
            let length = if id / 3000 % 2 == 0 { 4 } else { 14 };
            let title = numbers.words(if id % 5 == 0 { 2 } else { 0 }).join(" ");
            let mut body = numbers.words(length).join(" ");
            if id / 60 % 17 == 0 {
                // Words in a text many times, so that few blocks reach what their list can reach.
                body = [body.as_str(); 9].join(" ");
            }
            let year = 2000 + (id % 20) as u32;
            docs.push(DocInput { id, year, title, body, ..DocInput::default() });
        }
        let last = docs.split_off(13_500);
        let second = docs.split_off(9_000);
        for docs in [docs, second] {
            engine.upsert_batch_live(docs).unwrap();
            engine.flush_l0(2).unwrap();
        }
        engine.upsert_batch_live(last).unwrap();
        for id in (1..14_000).step_by(17) {
            engine.delete_live(id).unwrap();
        }
        for (at, count) in [3, 3, 3, 4, 5, 6, 9, 20, 40, 64, 70].repeat(12).into_iter().enumerate()
        {
            let terms = numbers.words(count);
            for enable_proximity_boost in [false, true] {
                let year_min = (at % 5 == 0).then_some(2012);
                let limit = [1, 20, 5, 300][at % 4];
                let search =
                    |exact| hits(&engine, &terms, limit, year_min, enable_proximity_boost, exact);
                assert_eq!(search(false), search(true), "{terms:?} {enable_proximity_boost}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A block that goes on in the next window may only be passed over in this one.
    #[test]
    fn a_block_in_two_windows_counts_in_both() {
        let dir = std::env::temp_dir().join(format!("talon_or_two_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema = IndexSchema { language: StemmerMode::None, ..IndexSchema::default() };
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        let docs = (1..=12_000).map(|id| {
            let mut words = Vec::new();
            match id {
                // The first block of the word, with the best score until the last document of the second.
                1..=128 => words.extend(["rare"; 3]),
                4_000..=5_000 if id % 8 == 0 => words.push("rare"),
                _ => {}
            }
            if id > 4_200 && id % 3 == 0 || id == 5_000 {
                words.push("often");
            }
            if id > 4_200 && id % 3 == 1 || id == 5_000 {
                words.push("much");
            }
            words.resize(6, "other");
            DocInput { id, body: words.join(" "), ..DocInput::default() }
        });
        engine.upsert_batch_live(docs.collect()).unwrap();
        engine.flush_l0(1).unwrap();
        for need_exact_total in [true, false] {
            let query = QueryKind::Terms {
                terms: ["rare", "often", "much"].map(String::from).to_vec(),
                require_all: false,
                field_mask: FieldMask::All,
                highlight: false,
            };
            let req = SearchRequest {
                query,
                limit: 1,
                enable_proximity_boost: false,
                need_exact_total,
                ..SearchRequest::default()
            };
            let hits = engine.search(&req).unwrap().hits;
            assert_eq!(hits[0].id, 5_000, "{need_exact_total}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
