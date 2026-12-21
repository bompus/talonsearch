use super::cursor::{drain_heap_sorted, push_top_k, PostingCursor, ScoredDoc, ScoredMeta};
use crate::codec::{decode_block_docs, BLOCK_LEN};
use crate::doc::{FacetCounts, FilterSpec, SortBy};
use crate::segment::{CachedFilter, MmapSegment, SegmentTombstones};
use bitpacking::{BitPacker, BitPacker4x};
use roaring::RoaringBitmap;
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::collections::BinaryHeap;
use std::sync::Arc;

/// Smallest-bitmap-first filter intersection (cached per segment in `resolve_filter_cached`).
pub fn build_filter_bitmap<'a>(
    seg: &'a MmapSegment,
    filter: &FilterSpec,
) -> Option<Cow<'a, RoaringBitmap>> {
    if filter.is_empty() {
        return None;
    }
    let mut borrowed: Vec<&'a RoaringBitmap> = Vec::with_capacity(4);
    let mut owned_conjuncts: Vec<RoaringBitmap> = Vec::new();
    if let Some(t) = filter.tenant_id {
        match seg.tenants.get(&t) {
            Some(bm) => borrowed.push(bm),
            None => return Some(Cow::Owned(RoaringBitmap::new())),
        }
    }
    if let Some(ref ts) = filter.tenant_ids {
        let mut u = RoaringBitmap::new();
        for &t in ts {
            if let Some(bm) = seg.tenants.get(&t) {
                u |= bm;
            }
        }
        if u.is_empty() {
            return Some(Cow::Owned(u));
        }
        owned_conjuncts.push(u);
    }
    if let Some(ref s) = filter.status {
        match seg.statuses.get(s) {
            Some(bm) => borrowed.push(bm),
            None => return Some(Cow::Owned(RoaringBitmap::new())),
        }
    }
    if let Some(ref ss) = filter.statuses {
        let mut u = RoaringBitmap::new();
        for s in ss {
            if let Some(bm) = seg.statuses.get(s) {
                u |= bm;
            }
        }
        if u.is_empty() {
            return Some(Cow::Owned(u));
        }
        owned_conjuncts.push(u);
    }
    if let Some(ref c) = filter.category {
        match seg.categories.get(c) {
            Some(bm) => borrowed.push(bm),
            None => return Some(Cow::Owned(RoaringBitmap::new())),
        }
    }
    if let Some(ref cs) = filter.categories {
        let mut u = RoaringBitmap::new();
        for c in cs {
            if let Some(bm) = seg.categories.get(c) {
                u |= bm;
            }
        }
        if u.is_empty() {
            return Some(Cow::Owned(u));
        }
        owned_conjuncts.push(u);
    }

    let has_exclusions = filter.exclude_statuses.as_ref().is_some_and(|v| !v.is_empty())
        || filter.exclude_categories.as_ref().is_some_and(|v| !v.is_empty());

    let mut has_year = filter.year_min.is_some() || filter.year_max.is_some();
    let ymin = filter.year_min.unwrap_or(0);
    let ymax = filter.year_max.unwrap_or(u32::MAX);
    if has_year && ymin > ymax {
        return Some(Cow::Owned(RoaringBitmap::new()));
    }
    if has_year && ymin == ymax {
        match seg.years.get(&ymin) {
            Some(bm) => borrowed.push(bm),
            None => return Some(Cow::Owned(RoaringBitmap::new())),
        }
        has_year = false;
    }

    if !has_year && !has_exclusions && owned_conjuncts.is_empty() && borrowed.len() == 1 {
        return Some(Cow::Borrowed(borrowed[0]));
    }

    let mut acc = if !borrowed.is_empty() || !owned_conjuncts.is_empty() {
        borrowed.sort_unstable_by_key(|bm| bm.len());
        owned_conjuncts.sort_unstable_by_key(RoaringBitmap::len);
        let mut a = if borrowed.is_empty() {
            owned_conjuncts.remove(0)
        } else if owned_conjuncts.is_empty() || borrowed[0].len() <= owned_conjuncts[0].len() {
            let first = borrowed.remove(0);
            first.clone()
        } else {
            owned_conjuncts.remove(0)
        };
        for bm in borrowed {
            a &= bm;
            if a.is_empty() {
                return Some(Cow::Owned(a));
            }
        }
        for bm in &owned_conjuncts {
            a &= bm;
            if a.is_empty() {
                return Some(Cow::Owned(a));
            }
        }
        a
    } else if has_year {
        let mut a = RoaringBitmap::new();
        for (&y, bm) in &seg.years {
            if y >= ymin && y <= ymax {
                a |= bm;
            }
        }
        has_year = false;
        a
    } else if has_exclusions {
        RoaringBitmap::from_sorted_iter(0..seg.meta.doc_count).unwrap_or_default()
    } else {
        return None;
    };

    if has_year {
        let mut inc_cnt = 0usize;
        let mut exc_cnt = 0usize;
        for &y in seg.years.keys() {
            if y >= ymin && y <= ymax {
                inc_cnt += 1;
            } else {
                exc_cnt += 1;
            }
        }
        if inc_cnt == 0 {
            acc.clear();
        } else if exc_cnt <= inc_cnt {
            for (&y, bm) in &seg.years {
                if y < ymin || y > ymax {
                    acc -= bm;
                }
            }
        } else {
            let mut filtered = RoaringBitmap::new();
            for (&y, bm) in &seg.years {
                if y >= ymin && y <= ymax {
                    filtered |= &acc & bm;
                }
            }
            acc = filtered;
        }
    }
    if let Some(ref ex_s) = filter.exclude_statuses {
        for s in ex_s {
            if let Some(bm) = seg.statuses.get(s) {
                acc -= bm;
            }
        }
    }
    if let Some(ref ex_c) = filter.exclude_categories {
        for c in ex_c {
            if let Some(bm) = seg.categories.get(c) {
                acc -= bm;
            }
        }
    }
    Some(Cow::Owned(acc))
}

/// Resolves the year of an internal doc in `seg` directly from `seg.years` bitmaps (no docstore I/O).
#[inline]
pub(super) fn seg_doc_year(seg: &MmapSegment, internal_doc: u32) -> u32 {
    for (&y, bm) in &seg.years {
        if bm.contains(internal_doc) {
            return y;
        }
    }
    0
}

/// Builds a sparse bitmap containing ONLY documents matching any excluded stem (clipped to
/// `[lo, hi]` when a filter range/bitmap bounds the active doc set). Merging this into
/// `SegmentTombstones` avoids allocating a `0..doc_count` bitmap and preserves contiguous ACL ranges.
pub(super) fn build_excluded_bitmap(
    seg: &MmapSegment,
    exclude_stems: &[String],
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
) -> RoaringBitmap {
    let mut excl = RoaringBitmap::new();
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let (lo_bound, hi_bound) = bounds.unwrap_or((0, u32::MAX));
    let bp = BitPacker4x::new();
    let mut docs_buf = [0u32; BLOCK_LEN];
    for st in exclude_stems {
        let Some((tid, meta)) = seg.dict.lookup_term(st) else {
            continue;
        };
        if meta.is_pulsed() {
            let d = meta.pulsed_doc();
            if d >= lo_bound && d <= hi_bound && filter_bm.is_none_or(|bm| bm.contains(d)) {
                excl.insert(d);
            }
            continue;
        }
        let mut cursor =
            PostingCursor::new(&seg.postings_mmap, ScoredMeta::with_global_idf(tid, meta, 1.0));
        if lo_bound > 0 && !cursor.seek_block(lo_bound) {
            continue;
        }
        loop {
            let hdr = cursor.hdr;
            if hdr.first_doc > hi_bound {
                break;
            }
            let skip_block = filter_bm
                .is_some_and(|fbm| fbm.range_cardinality(hdr.first_doc..=hdr.last_doc) == 0);
            if !skip_block {
                let payload = &cursor.postings_slice[cursor.block_offset + hdr.header_bytes()..];
                decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                for &d in &docs_buf[..hdr.count()] {
                    if d < lo_bound {
                        continue;
                    }
                    if d > hi_bound {
                        break;
                    }
                    if filter_bm.is_none_or(|bm| bm.contains(d)) {
                        excl.insert(d);
                    }
                }
            }
            if hdr.last_doc >= hi_bound || !cursor.advance_block() {
                break;
            }
        }
    }
    excl
}

/// Returns `Some(excluded_bitmap)` when `filter` contains ONLY `exclude_statuses` and/or
/// `exclude_categories` (no positive tenant/status/category/year constraints), avoiding a full
/// `0..doc_count` inclusion bitmap allocation.
fn build_pure_exclusion_bitmap(seg: &MmapSegment, filter: &FilterSpec) -> Option<RoaringBitmap> {
    let has_positive = filter.tenant_id.is_some()
        || filter.tenant_ids.is_some()
        || filter.status.is_some()
        || filter.statuses.is_some()
        || filter.category.is_some()
        || filter.categories.is_some()
        || filter.year_min.is_some()
        || filter.year_max.is_some();
    if has_positive {
        return None;
    }
    let has_exclusions = filter.exclude_statuses.as_ref().is_some_and(|v| !v.is_empty())
        || filter.exclude_categories.as_ref().is_some_and(|v| !v.is_empty());
    if !has_exclusions {
        return None;
    }
    let mut excl = RoaringBitmap::new();
    if let Some(ref ex_s) = filter.exclude_statuses {
        for s in ex_s {
            if let Some(bm) = seg.statuses.get(s) {
                excl |= bm;
            }
        }
    }
    if let Some(ref ex_c) = filter.exclude_categories {
        for c in ex_c {
            if let Some(bm) = seg.categories.get(c) {
                excl |= bm;
            }
        }
    }
    Some(excl)
}

/// Resolves a filter via the segment's byte-bounded FIFO cache. Contiguous ACL filters store only
/// an 8-byte `CachedFilter::Range(lo, hi)` (zero bitmap retention), and exclusion-only filters
/// store `CachedFilter::Exclude(bm)` instead of materializing `0..doc_count`.
pub(super) fn resolve_filter_cached(
    seg: &MmapSegment,
    filter: &FilterSpec,
) -> Option<CachedFilter> {
    if filter.is_empty() {
        return None;
    }
    if let Some(hit) = seg.get_cached_filter(filter) {
        return Some(hit);
    }
    if let Some(excl) = build_pure_exclusion_bitmap(seg, filter) {
        if excl.is_empty() {
            return None;
        }
        let entry = if excl.len() >= u64::from(seg.meta.doc_count) {
            CachedFilter::Empty
        } else {
            CachedFilter::Exclude(Arc::new(excl))
        };
        seg.put_cached_filter(filter.clone(), entry.clone());
        return Some(entry);
    }
    let bm = build_filter_bitmap(seg, filter)?;
    let entry = if bm.is_empty() {
        CachedFilter::Empty
    } else if let (Some(lo), Some(hi)) = (bm.min(), bm.max()) {
        if u64::from(hi - lo) + 1 == bm.len() {
            CachedFilter::Range(lo, hi)
        } else {
            CachedFilter::Bitmap(Arc::new(bm.into_owned()))
        }
    } else {
        CachedFilter::Empty
    };
    seg.put_cached_filter(filter.clone(), entry.clone());
    Some(entry)
}

#[inline]
pub(super) fn filter_doc_bounds(
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    if let Some(r) = filter_range {
        return Some(r);
    }
    filter_bm.and_then(|bm| Some((bm.min()?, bm.max()?)))
}

#[inline]
pub(super) fn doc_passes_filter(
    doc: u32,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    has_tombstones: bool,
    tombstones: &SegmentTombstones,
) -> bool {
    if let Some((lo, hi)) = filter_range {
        if doc < lo || doc > hi {
            return false;
        }
    } else if let Some(bm) = filter_bm {
        if !bm.contains(doc) {
            return false;
        }
    }
    !has_tombstones || !tombstones.contains(doc)
}

/// Selects up to `limit` internal docs ordered by `ext_id` (ascending or descending) using a
/// bounded O(limit) heap instead of materializing and sorting all `M` matched docs.
pub(super) fn top_k_by_ext_id<I: Iterator<Item = u32>>(
    seg: &MmapSegment,
    iter: I,
    limit: usize,
    ascending: bool,
) -> Vec<(u64, u32)> {
    if limit == 0 {
        return Vec::new();
    }
    if ascending {
        // Max-heap holding the `limit` smallest `(ext_id, internal_doc)` pairs.
        let mut heap: BinaryHeap<(u64, u32)> = BinaryHeap::with_capacity(limit + 1);
        for d in iter {
            let ext = seg.external_id(d);
            if heap.len() < limit {
                heap.push((ext, d));
            } else if let Some(&(worst_ext, _)) = heap.peek() {
                if ext < worst_ext {
                    heap.pop();
                    heap.push((ext, d));
                }
            }
        }
        let mut v = heap.into_vec();
        v.sort_unstable_by_key(|&(ext, _)| ext);
        v
    } else {
        // Min-heap holding the `limit` largest `(ext_id, internal_doc)` pairs.
        let mut heap: BinaryHeap<std::cmp::Reverse<(u64, u32)>> =
            BinaryHeap::with_capacity(limit + 1);
        for d in iter {
            let ext = seg.external_id(d);
            if heap.len() < limit {
                heap.push(std::cmp::Reverse((ext, d)));
            } else if let Some(&std::cmp::Reverse((worst_ext, _))) = heap.peek() {
                if ext > worst_ext {
                    heap.pop();
                    heap.push(std::cmp::Reverse((ext, d)));
                }
            }
        }
        let mut v: Vec<(u64, u32)> = heap.into_iter().map(|r| r.0).collect();
        v.sort_unstable_by_key(|&(ext, _)| std::cmp::Reverse(ext));
        v
    }
}

/// Selects up to `limit` internal docs from `matched` ordered by `sort_by` (`YearDesc`/`YearAsc`
/// intersect `seg.years` in sorted order without touching docstore; all sorts use bounded O(limit)
/// heaps instead of O(M log M) full materialization).
pub(super) fn select_sorted_docs(
    seg: &MmapSegment,
    matched: &RoaringBitmap,
    scores: Option<&FxHashMap<u32, f32>>,
    sort_by: SortBy,
    limit: usize,
) -> Vec<ScoredDoc> {
    let score_of = |d: u32| scores.and_then(|m| m.get(&d).copied()).unwrap_or(1.0);
    match sort_by {
        SortBy::YearDesc | SortBy::YearAsc => {
            let mut years: Vec<u32> = seg.years.keys().copied().collect();
            if sort_by == SortBy::YearDesc {
                years.sort_unstable_by(|a, b| b.cmp(a));
            } else {
                years.sort_unstable();
            }
            let mut out = Vec::with_capacity(limit.min(matched.len() as usize));
            let mut seen = RoaringBitmap::new();
            for y in years {
                if out.len() >= limit {
                    break;
                }
                if let Some(ybm) = seg.years.get(&y) {
                    let inter = matched & ybm;
                    if inter.is_empty() {
                        continue;
                    }
                    let rem = limit - out.len();
                    for (_, d) in top_k_by_ext_id(seg, inter.iter(), rem, true) {
                        seen.insert(d);
                        out.push(ScoredDoc {
                            doc_id: d,
                            score: score_of(d),
                            body_pos: None,
                            all_terms_matched: true,
                            field_flags: 0,
                        });
                    }
                }
            }
            if out.len() < limit && seen.len() < matched.len() {
                let rem = limit - out.len();
                let diff = matched - &seen;
                for (_, d) in top_k_by_ext_id(seg, diff.iter(), rem, true) {
                    out.push(ScoredDoc {
                        doc_id: d,
                        score: score_of(d),
                        body_pos: None,
                        all_terms_matched: true,
                        field_flags: 0,
                    });
                }
            }
            out
        }
        SortBy::IdAsc | SortBy::IdDesc => {
            let asc = sort_by == SortBy::IdAsc;
            top_k_by_ext_id(seg, matched.iter(), limit, asc)
                .into_iter()
                .map(|(_, d)| ScoredDoc {
                    doc_id: d,
                    score: score_of(d),
                    body_pos: None,
                    all_terms_matched: true,
                    field_flags: 0,
                })
                .collect()
        }
        SortBy::Relevance => {
            let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
            let mut threshold = 0.0f32;
            for d in matched {
                push_top_k(&mut heap, &mut threshold, limit, d, score_of(d), None, true);
            }
            drain_heap_sorted(heap)
        }
    }
}

pub(super) fn merge_into_opt_facets(dst: &mut Option<FacetCounts>, src: FacetCounts) {
    match dst {
        Some(ref mut acc) => merge_facets(acc, src),
        None => *dst = Some(src),
    }
}

pub(super) fn merge_facet_vec<K: Ord>(dst: &mut Vec<(K, u64)>, src: Vec<(K, u64)>) {
    for (k, c) in src {
        match dst.binary_search_by(|(dk, _)| dk.cmp(&k)) {
            Ok(idx) => dst[idx].1 += c,
            Err(idx) => dst.insert(idx, (k, c)),
        }
    }
}

pub(super) fn merge_facets(dst: &mut FacetCounts, src: FacetCounts) {
    merge_facet_vec(&mut dst.tenants, src.tenants);
    merge_facet_vec(&mut dst.statuses, src.statuses);
    merge_facet_vec(&mut dst.categories, src.categories);
    merge_facet_vec(&mut dst.years, src.years);
}

pub(super) fn count_facet_filtered<K: Clone + Ord>(
    map: &FxHashMap<K, RoaringBitmap>,
    matched: &RoaringBitmap,
    include_key: impl Fn(&K) -> bool,
) -> Vec<(K, u64)> {
    let mut out: Vec<(K, u64)> = map
        .iter()
        .filter_map(|(k, bm)| {
            if !include_key(k) {
                return None;
            }
            let c = bm.intersection_len(matched);
            (c > 0).then(|| (k.clone(), c))
        })
        .collect();
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    out
}

pub(super) fn compute_facets(
    seg: &MmapSegment,
    matched: &RoaringBitmap,
    filter: &FilterSpec,
) -> FacetCounts {
    let mlen = matched.len();
    if mlen == 0 {
        return FacetCounts::default();
    }
    let tenants = match filter.tenant_id {
        Some(t) if t != 0 => vec![(t, mlen)],
        Some(_) => Vec::new(),
        None => count_facet_filtered(&seg.tenants, matched, |&k| k != 0),
    };
    let statuses = match &filter.status {
        Some(s) if !s.is_empty() => vec![(s.clone(), mlen)],
        Some(_) => Vec::new(),
        None => count_facet_filtered(&seg.statuses, matched, |k| !k.is_empty()),
    };
    let categories = match &filter.category {
        Some(c) if !c.is_empty() => vec![(c.clone(), mlen)],
        Some(_) => Vec::new(),
        None => count_facet_filtered(&seg.categories, matched, |k| !k.is_empty()),
    };
    let years = match (filter.year_min, filter.year_max) {
        (Some(lo), Some(hi)) if lo == hi => {
            if lo != 0 {
                vec![(lo, mlen)]
            } else {
                Vec::new()
            }
        }
        _ => count_facet_filtered(&seg.years, matched, |&k| k != 0),
    };
    FacetCounts { tenants, statuses, categories, years }
}
