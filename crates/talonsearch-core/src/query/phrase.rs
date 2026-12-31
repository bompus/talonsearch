use super::cursor::{
    just_below, max_noncompetitive_q6_with, push_top_k, sum_bound, CursorBuf, Cutoff,
    PosScratchPool, ScoredDoc, ScoredMeta, TopK, POS_SCRATCH,
};
use super::filter::{doc_passes_filter, filter_doc_bounds, select_sorted_docs};
use super::scorers::TitlePass1Outcome;
use crate::checked::Checked;
use crate::codec::{bm25f_score_from_qtf, DecodedPosBlock};
use crate::dict::TermMeta;
use crate::doc::{FieldMask, FieldWeights, SortBy};
use crate::memtable::{bm25f_weighted_score, count_field_tfs, find_phrase, has_pair_at_delta};
use crate::segment::{MmapSegment, SegmentTombstones};
use bitpacking::BitPacker4x;
use roaring::RoaringBitmap;
use rustc_hash::FxHashMap;

/// Leaves out the places in fields that do not count.
#[expect(clippy::inline_always, reason = "a call for each word of a document is slower")]
#[inline(always)]
fn keep_wanted(places: &mut Vec<u32>, mask: FieldMask, weights: Option<FieldWeights>) {
    if mask != FieldMask::All || weights.is_some() {
        places.retain(|&p| mask.has(p) && weights.is_none_or(|fw| fw.has(p)));
    }
}

/// Whether a phrase holds a word more than once.
fn repeats_a_word(stems: &[String]) -> bool {
    stems.iter().enumerate().any(|(i, stem)| stems[..i].contains(stem))
}

struct PhrasePassCtx<'a, 's> {
    seg: &'a MmapSegment,
    bp: BitPacker4x,
    stems: &'a [String],
    metas: &'a [ScoredMeta],
    df_order: &'a [usize],
    same: &'a [usize],
    repeats: bool,
    slop: u32,
    cjk_cont: &'a [bool],
    field_mask: FieldMask,
    field_weights: Option<FieldWeights>,
    custom_sort: bool,
    need_all_matches: bool,
    non_title_max: f32,
    max_possible_score: f32,
    bounds: Option<(u32, u32)>,
    hi_bound: u32,
    filter_bm: Option<&'a RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    has_tombstones: bool,
    tombstones: &'a SegmentTombstones,
    limit: usize,
    start: &'a Cutoff<'s>,
    heap: &'a mut TopK,
    threshold: &'a mut f32,
    total_hits: &'a mut u64,
    facet_acc: &'a mut Option<RoaringBitmap>,
    custom_scores: &'a mut FxHashMap<u32, f32>,
    scores: &'a mut [f32],
}

fn run_phrase_pass<const TITLE_ONLY: bool, const SKIP_ALL_TITLE: bool>(
    ctx: &mut PhrasePassCtx<'_, '_>,
    pos_caches: &mut [DecodedPosBlock],
    pos_scratch: &mut [Vec<u32>],
) -> TitlePass1Outcome {
    let PhrasePassCtx {
        seg,
        bp,
        stems,
        metas,
        df_order,
        same,
        repeats,
        slop,
        cjk_cont,
        field_mask,
        field_weights,
        custom_sort,
        need_all_matches,
        non_title_max,
        max_possible_score,
        bounds,
        hi_bound,
        filter_bm,
        filter_range,
        has_tombstones,
        tombstones,
        limit,
        start,
        heap,
        threshold,
        total_hits,
        facet_acc,
        custom_scores,
        scores,
    } = ctx;
    let bp = *bp;
    let repeats = *repeats;
    let slop = *slop;
    let cjk_cont = *cjk_cont;
    // The pair prune below needs its continuation check only when the query carries a
    // continuation term. Without one it uses the any-continuation prune; `find_phrase`
    // still enforces continuation exactly, so results cannot change.
    let query_has_cont = cjk_cont.iter().any(|&c| c);
    let field_mask = *field_mask;
    let field_weights = *field_weights;
    let custom_sort = *custom_sort;
    let need_all_matches = *need_all_matches;
    let non_title_max = *non_title_max;
    let max_possible_score = *max_possible_score;
    let bounds = *bounds;
    let hi_bound = *hi_bound;
    let filter_bm = *filter_bm;
    let filter_range = *filter_range;
    let has_tombstones = *has_tombstones;
    let limit = *limit;
    let threshold: &mut f32 = threshold;
    let total_hits: &mut u64 = total_hits;
    let heap: &mut TopK = heap;
    let facet_acc: &mut Option<RoaringBitmap> = facet_acc;
    let custom_scores: &mut FxHashMap<u32, f32> = custom_scores;
    let scores: &mut [f32] = scores;

    let mut title_metas_vec: Vec<ScoredMeta> = Vec::new();
    let (postings_ref, positions_ref, active_metas): (&Checked, &Checked, &[ScoredMeta]) =
        if TITLE_ONLY {
            title_metas_vec.reserve(metas.len());
            for sm in *metas {
                let Some(tm) = seg.resolve_title_meta(sm.tid, sm.meta) else {
                    return TitlePass1Outcome::RunPass2SkipTitle;
                };
                title_metas_vec.push(ScoredMeta::with_global_idf(sm.tid, tm, sm.term_idf));
            }
            (&seg.title_postings, &seg.title_positions, &title_metas_vec)
        } else {
            (&seg.postings, &seg.positions, *metas)
        };

    let mut pass_order_arr = [0usize; 16];
    let mut pass_order_heap: Vec<usize>;
    let pass_order: &[usize] = if TITLE_ONLY {
        let slice: &mut [usize] = if active_metas.len() <= 16 {
            for (i, slot) in pass_order_arr.iter_mut().enumerate().take(active_metas.len()) {
                *slot = i;
            }
            &mut pass_order_arr[..active_metas.len()]
        } else {
            pass_order_heap = (0..active_metas.len()).collect();
            &mut pass_order_heap
        };
        ScoredMeta::phrase_order(slice, active_metas);
        slice
    } else {
        df_order
    };
    let pass_rarest = pass_order[0];
    let different: Vec<usize>;
    let to_read = if repeats {
        different = pass_order.iter().copied().filter(|&k| same[k] == k).collect();
        &different[..]
    } else {
        pass_order
    };

    let mut cursor_buf = CursorBuf::from_metas(postings_ref, active_metas, bounds, bp);
    let cursors = cursor_buf.as_mut_slice();
    if cursors.iter().any(|c| c.exhausted || c.current_doc() > hi_bound) {
        return TitlePass1Outcome::RunPass2SkipTitle;
    }
    let mut checked_block_end = 0u32;
    let mut has_checked_block = false;
    // What the words can add at most up to `checked_block_end`.
    let mut block_max = [0.0f32; 16];
    let mut others_max = 0.0f32;
    let can_bound = !need_all_matches && active_metas.len() <= block_max.len();
    let pass_sum_max: f32 = active_metas.iter().map(|sm| sm.max_score).sum();
    let pass_sum: f64 = active_metas.iter().map(|sm| f64::from(sm.max_score)).sum();
    let pass_max_score = if SKIP_ALL_TITLE {
        non_title_max
    } else if TITLE_ONLY {
        pass_sum_max * 2.5
    } else {
        max_possible_score
    };
    // The word counts that cannot beat `applied`.
    let (mut min_q_terms, mut applied) = ([0u8; 16], 0.0f32);
    // No sum of the words up to here can beat it, however it was rounded.
    let mut too_low = 0.0f32;
    let rounding = pass_sum_max * f32::EPSILON * 4.0 * stems.len() as f32;
    let mut had_title_nonmatch = false;
    // A doc from the title pass can hold the place of an equal one that comes before it.
    let cut = |t: f32| if SKIP_ALL_TITLE { just_below(t) } else { t };
    let req_bit: u32 = if TITLE_ONLY || SKIP_ALL_TITLE {
        0
    } else {
        match field_mask {
            FieldMask::All | FieldMask::Body => 0,
            FieldMask::Title => 2,
            FieldMask::TitleAndCode | FieldMask::Code => 1,
            FieldMask::Heading => 4,
        }
    };

    let mut turns = 32u32;
    'outer: loop {
        turns -= 1;
        if turns == 0 {
            turns = 32;
            start.ticks.tick(32 + 8 * metas.len() as u32);
        }
        *threshold = threshold.max(start.score());
        let has_cutoff = *threshold > 0.0;
        if threshold.to_bits() != applied.to_bits() {
            applied = *threshold;
            let factor = if SKIP_ALL_TITLE { 1.0 } else { 2.5 };
            too_low = cut(applied) / factor - rounding;
            if TITLE_ONLY {
                for (ti, c) in cursors.iter().enumerate().take(16) {
                    let others = pass_sum - f64::from(c.term_max_score);
                    min_q_terms[ti] = max_noncompetitive_q6_with(c.term_idf, 0, applied, |s| {
                        sum_bound(others + f64::from(s), stems.len()) * 2.5
                    });
                }
            }
        }
        if !need_all_matches && has_cutoff && cut(*threshold) >= pass_max_score {
            break;
        }
        let mut target = if TITLE_ONLY {
            let mq = if pass_rarest < 16 { min_q_terms[pass_rarest] } else { 0 };
            cursors[pass_rarest].advance_to_next_title_doc(bp, mq)
        } else {
            cursors[pass_rarest].current_doc()
        };
        if target == u32::MAX || target > hi_bound {
            break;
        }
        if let Some(fbm) = filter_bm {
            if !fbm.contains(target) {
                match fbm.range(target..=hi_bound).next() {
                    Some(next_f) => {
                        cursors[pass_rarest].advance_to(bp, next_f);
                        continue;
                    }
                    None => break,
                }
            }
        }

        if !need_all_matches && has_cutoff && (!has_checked_block || target > checked_block_end) {
            let mut max_first = target;
            let mut min_end = u32::MAX;
            let mut max_sum = 0.0f32;
            let mut all_have_title = !SKIP_ALL_TITLE;
            for (ti, c) in cursors.iter_mut().enumerate() {
                let Some((fdoc, ldoc, bmax, has_title)) = c.shallow_seek_block_phrase(target)
                else {
                    break 'outer;
                };
                if fdoc > max_first {
                    max_first = fdoc;
                }
                if ldoc < min_end {
                    min_end = ldoc;
                }
                max_sum += bmax;
                if let Some(most) = block_max.get_mut(ti) {
                    *most = bmax;
                }
                all_have_title &= has_title;
            }
            if max_first > hi_bound {
                break;
            }
            if max_first > target {
                cursors[pass_rarest].advance_to(bp, max_first);
                continue;
            }
            let block_upper = if TITLE_ONLY && !all_have_title {
                0.0
            } else if all_have_title {
                max_sum * 2.5
            } else {
                max_sum
            };
            if block_upper <= cut(*threshold) {
                if cursors[pass_rarest]
                    .shallow_seek_block_phrase(min_end.saturating_add(1))
                    .is_none()
                {
                    break;
                }
                if cursors[pass_rarest].current_doc() <= min_end {
                    cursors[pass_rarest].advance_to(bp, min_end.saturating_add(1));
                }
                has_checked_block = false;
                continue;
            }
            checked_block_end = min_end;
            has_checked_block = true;
            if can_bound {
                others_max = max_sum - block_max[pass_rarest];
            }
        }

        // Leaves a doc out as soon as the words read so far and the most that the others can add are
        // not enough.
        let bounded = can_bound && has_cutoff;
        let mut most = 0.0f32;
        if bounded {
            most = others_max + cursors[pass_rarest].current_score(bp);
            if most <= too_low {
                cursors[pass_rarest].next_doc(bp);
                continue;
            }
        }
        let mut aligned = true;
        let mut is_too_low = false;
        for &i in &pass_order[1..] {
            let mut d = cursors[i].advance_to(bp, target);
            if d == u32::MAX || d > hi_bound {
                break 'outer;
            }
            if TITLE_ONLY {
                let mq = if i < 16 { min_q_terms[i] } else { 0 };
                if cursors[i].hdr.max_qtf() <= mq {
                    if !cursors[i].advance_to_title_block(mq) {
                        break 'outer;
                    }
                    d = cursors[i].current_doc();
                    if d == u32::MAX || d > hi_bound {
                        break 'outer;
                    }
                }
            }
            if d > target {
                target = d;
                aligned = false;
                break;
            }
            if bounded {
                most -= block_max[i] - cursors[i].current_score(bp);
                if most <= too_low {
                    is_too_low = true;
                    break;
                }
            }
        }
        if is_too_low {
            cursors[pass_rarest].next_doc(bp);
            continue;
        }
        if !aligned {
            cursors[pass_rarest].advance_to(bp, target);
            continue;
        }

        if doc_passes_filter(target, filter_bm, filter_range, has_tombstones, tombstones) {
            let mut score = 0.0f32;
            let mut flags = 7u32;
            for c in cursors.iter_mut() {
                let qtf = c.current_packed_tf(bp);
                flags &= qtf;
                if TITLE_ONLY && (flags & 2) == 0 {
                    break;
                }
                score += bm25f_score_from_qtf(c.term_idf, qtf);
            }
            let all_in_title = (flags & 2) != 0;
            let eligible = (flags & req_bit) == req_bit
                && if TITLE_ONLY { all_in_title } else { !(SKIP_ALL_TITLE && all_in_title) };
            if eligible {
                let doc_upper = if all_in_title { score * 2.5 } else { score };
                let competitive = need_all_matches || !has_cutoff || doc_upper > cut(*threshold);

                if competitive {
                    let mut pair_ok = true;
                    if slop == 0 && to_read.len() >= 3 {
                        let a = to_read[0];
                        let b = to_read[1];
                        cursors[a].current_positions(
                            bp,
                            positions_ref,
                            &mut pos_caches[a],
                            &mut pos_scratch[a],
                            start.ticks,
                        );
                        keep_wanted(&mut pos_scratch[a], field_mask, field_weights);
                        cursors[b].current_positions(
                            bp,
                            positions_ref,
                            &mut pos_caches[b],
                            &mut pos_scratch[b],
                            start.ticks,
                        );
                        keep_wanted(&mut pos_scratch[b], field_mask, field_weights);
                        let delta = (b as i32) - (a as i32);
                        let cont_b = (query_has_cont && b > 0)
                            .then(|| cjk_cont.get(b).copied().unwrap_or(false));
                        pair_ok =
                            has_pair_at_delta(&pos_scratch[a], &pos_scratch[b], delta, cont_b);
                        if pair_ok {
                            for &k in &to_read[2..] {
                                cursors[k].current_positions(
                                    bp,
                                    positions_ref,
                                    &mut pos_caches[k],
                                    &mut pos_scratch[k],
                                    start.ticks,
                                );
                                keep_wanted(&mut pos_scratch[k], field_mask, field_weights);
                            }
                        }
                    } else {
                        for &k in to_read {
                            cursors[k].current_positions(
                                bp,
                                positions_ref,
                                &mut pos_caches[k],
                                &mut pos_scratch[k],
                                start.ticks,
                            );
                            keep_wanted(&mut pos_scratch[k], field_mask, field_weights);
                        }
                    }

                    if pair_ok {
                        let matched = if repeats {
                            let slices: Vec<&[u32]> =
                                same.iter().map(|&k| pos_scratch[k].as_slice()).collect();
                            find_phrase(&slices, slop, cjk_cont, start.ticks)
                        } else if stems.len() <= 16 {
                            let mut slices = [&[][..]; 16];
                            for i in 0..stems.len() {
                                slices[i] = pos_scratch[i].as_slice();
                            }
                            find_phrase(&slices[..stems.len()], slop, cjk_cont, start.ticks)
                        } else {
                            let slices: Vec<&[u32]> =
                                pos_scratch[..stems.len()].iter().map(Vec::as_slice).collect();
                            find_phrase(&slices, slop, cjk_cont, start.ticks)
                        };
                        if let Some((in_title, first_body_pos)) = matched {
                            *total_hits += 1;
                            if *total_hits > start.max_matches() {
                                break;
                            }
                            if let Some(ref mut acc) = facet_acc {
                                acc.insert(target);
                            }
                            if let Some(fw) = field_weights {
                                score = 0.0;
                                for (k, c) in cursors.iter_mut().enumerate() {
                                    let from = if repeats { same[k] } else { k };
                                    if from != k {
                                        score += scores[from];
                                        continue;
                                    }
                                    // Again, because words outside the wanted fields count too.
                                    c.current_positions(
                                        bp,
                                        positions_ref,
                                        &mut pos_caches[k],
                                        &mut pos_scratch[k],
                                        start.ticks,
                                    );
                                    let (title, code, body, heading) =
                                        count_field_tfs(&pos_scratch[k]);
                                    let of_word = bm25f_weighted_score(
                                        c.term_idf, title, code, body, heading, fw,
                                    );
                                    score += of_word;
                                    if repeats {
                                        scores[k] = of_word;
                                    }
                                }
                            }
                            let final_score = if in_title { score * 2.5 } else { score };
                            if custom_sort {
                                custom_scores.insert(target, final_score);
                            } else {
                                push_top_k(
                                    heap,
                                    threshold,
                                    limit,
                                    target,
                                    final_score,
                                    first_body_pos,
                                    true,
                                );
                                // The title pass may have offered the others already.
                                if TITLE_ONLY || SKIP_ALL_TITLE || !all_in_title {
                                    start.offer(final_score);
                                }
                            }
                        } else if TITLE_ONLY {
                            had_title_nonmatch = true;
                        }
                    } else if TITLE_ONLY {
                        had_title_nonmatch = true;
                    }
                }
            }
        }

        cursors[pass_rarest].next_doc(bp);
    }
    if *threshold > non_title_max {
        TitlePass1Outcome::ExactDone
    } else if !had_title_nonmatch {
        TitlePass1Outcome::RunPass2SkipTitle
    } else {
        heap.clear();
        *threshold = start.now();
        *total_hits = 0;
        TitlePass1Outcome::RunPass2Full
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal phrase scorer with ACL pushdown and facets"
)]
pub(super) fn search_l1_phrase_scored(
    seg: &MmapSegment,
    bp: BitPacker4x,
    stems: &[String],
    cached_metas: Option<&[Option<(u32, TermMeta)>]>,
    slop: u32,
    cjk_cont: &[bool],
    field_mask: FieldMask,
    field_weights: Option<FieldWeights>,
    sort_by: SortBy,
    global_idfs: Option<&[f32]>,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    start: Cutoff<'_>,
    need_exact_total: bool,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let mut metas = Vec::with_capacity(stems.len());
    for (i, st) in stems.iter().enumerate() {
        let found = match cached_metas {
            Some(cm) => cm[i],
            None => seg.dict().lookup_term(st),
        };
        match found {
            Some((tid, m)) => {
                let sm = match global_idfs {
                    Some(gidfs) => ScoredMeta::with_global_idf(tid, m, gidfs[i]),
                    None => ScoredMeta::local(tid, m, seg.meta.doc_count),
                };
                metas.push(sm);
            }
            None => return (Vec::new(), 0),
        }
    }

    let custom_sort = sort_by != SortBy::Relevance;
    let field_weights = field_weights.map(FieldWeights::sanitized);
    // The bounds that let docs be skipped are for the weights the index was built with.
    let need_all_matches =
        need_exact_total || facet_bm_out.is_some() || custom_sort || field_weights.is_some();
    let non_title_max: f32 = metas.iter().map(|sm| sm.max_score).sum();
    let max_possible_score: f32 = non_title_max * 2.5;
    let start = if need_all_matches { start.open() } else { start.for_lists(&metas) };
    let mut threshold = start.now();
    if threshold > 0.0 && max_possible_score <= threshold {
        return (Vec::new(), 0);
    }

    let mut df_order_arr = [0usize; 16];
    let mut df_order_heap: Vec<usize>;
    let df_order: &mut [usize] = if metas.len() <= 16 {
        for (i, slot) in df_order_arr.iter_mut().enumerate().take(metas.len()) {
            *slot = i;
        }
        &mut df_order_arr[..metas.len()]
    } else {
        df_order_heap = (0..metas.len()).collect();
        &mut df_order_heap
    };
    ScoredMeta::phrase_order(df_order, &metas);

    let repeats = repeats_a_word(stems);
    // Of the same words only the first is read, as the places in a long document take much memory.
    let first_of = |i: usize| metas[..i].iter().position(|m| m.tid == metas[i].tid).unwrap_or(i);
    let same: Vec<usize> =
        if repeats { (0..metas.len()).map(first_of).collect() } else { Vec::new() };
    let mut scores = vec![0.0; same.len()];

    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);

    let mut pos_caches_heap: Vec<DecodedPosBlock> = Vec::new();
    let mut pos_scratch_heap: Vec<Vec<u32>> = Vec::new();
    if stems.len() > 4 {
        pos_caches_heap = (0..stems.len()).map(|_| DecodedPosBlock::default()).collect();
        pos_scratch_heap = (0..stems.len()).map(|_| Vec::with_capacity(8)).collect();
    }

    let mut heap = TopK::new(limit);
    let mut total_hits = 0u64;
    let has_tombstones = !tombstones.is_empty();
    let mut facet_acc = (facet_bm_out.is_some() || custom_sort).then(RoaringBitmap::new);
    let mut custom_scores: FxHashMap<u32, f32> = FxHashMap::default();

    let mut ctx = PhrasePassCtx {
        seg,
        bp,
        stems,
        metas: &metas,
        df_order,
        same: &same,
        repeats,
        slop,
        cjk_cont,
        field_mask,
        field_weights,
        custom_sort,
        need_all_matches,
        non_title_max,
        max_possible_score,
        bounds,
        hi_bound,
        filter_bm,
        filter_range,
        has_tombstones,
        tombstones,
        limit,
        start: &start,
        heap: &mut heap,
        threshold: &mut threshold,
        total_hits: &mut total_hits,
        facet_acc: &mut facet_acc,
        custom_scores: &mut custom_scores,
        scores: &mut scores,
    };

    let mut run_phrase_both = |pos_caches: &mut [DecodedPosBlock], pos_scratch: &mut [Vec<u32>]| {
        // The title pass counts on every title match, whichever field was asked for.
        if need_all_matches || field_mask != FieldMask::All {
            let _ = run_phrase_pass::<false, false>(&mut ctx, pos_caches, pos_scratch);
        } else {
            match run_phrase_pass::<true, false>(&mut ctx, pos_caches, pos_scratch) {
                TitlePass1Outcome::ExactDone => {}
                TitlePass1Outcome::RunPass2SkipTitle => {
                    let _ = run_phrase_pass::<false, true>(&mut ctx, pos_caches, pos_scratch);
                }
                TitlePass1Outcome::RunPass2Full => {
                    let _ = run_phrase_pass::<false, false>(&mut ctx, pos_caches, pos_scratch);
                }
            }
        }
    };

    if stems.len() <= 4 {
        POS_SCRATCH.with(|cell| {
            let mut pool = cell.borrow_mut();
            let PosScratchPool { caches, vecs } = &mut *pool;
            run_phrase_both(&mut caches[..stems.len()], &mut vecs[..stems.len()]);
        });
    } else {
        run_phrase_both(&mut pos_caches_heap, &mut pos_scratch_heap);
    }
    if total_hits > start.max_matches() {
        return (Vec::new(), total_hits);
    }

    let out = if custom_sort {
        let bm = facet_acc.as_ref().unwrap();
        select_sorted_docs(seg, bm, Some(&custom_scores), sort_by, limit, start.ticks)
    } else {
        heap.into_sorted(start.ticks)
    };
    if let (Some(slot), Some(bm)) = (facet_bm_out, facet_acc) {
        *slot = Some(bm);
    }
    (out, total_hits)
}
