use super::cursor::{push_top_k, PostingCursor, ScoredDoc, ScoredMeta, TopK};
use super::profile::count_doc_block;
use super::scorers::{ScoreWindow, SlotSet, GROUPED_READER_BATCH, WINDOW_LAST, WINDOW_STEPS};
use crate::checked::Checked;
use crate::clock::{in_pieces, Clock, Ticks, PIECE_STEPS};
use crate::codec::{decode_block_docs, for_each_run, BLOCK_LEN};
use crate::doc::{FacetCounts, FilterSpec, SortBy};
use crate::keyed::KeyedMap;
use crate::own::{self, OwnFilter};
use crate::packing::{BitPacker, BitPacker4x};
use crate::segment::{CachedFilter, MmapSegment, RoaringMaps, SegmentTombstones};
use roaring::RoaringBitmap;
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::collections::BinaryHeap;
use std::ops::ControlFlow;
use std::sync::Arc;

#[cfg(test)]
thread_local! {
    static COLLECTOR_HIGH_WATER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_collector_high_water() {
    COLLECTOR_HIGH_WATER.set(0);
}

#[cfg(test)]
pub(crate) fn collector_high_water() -> usize {
    COLLECTOR_HIGH_WATER.get()
}

#[cfg(test)]
#[inline]
pub(super) fn note_collector_len(len: usize) {
    COLLECTOR_HIGH_WATER.set(COLLECTOR_HIGH_WATER.get().max(len));
}

pub(super) fn doc_range(docs: std::ops::Range<u32>) -> RoaringBitmap {
    let mut all = RoaringBitmap::new();
    all.insert_range(docs);
    all
}

/// Once-per-query sortedness and cacheability flags for `id_filter` slices so multi-segment L1
/// queries never rescan `ids.is_sorted()` on every disjoint segment.
#[derive(Clone, Copy)]
pub(super) struct FilterFlags {
    ids_sorted: bool,
    cacheable: bool,
}

impl FilterFlags {
    pub(super) const PLAIN: Self = Self { ids_sorted: true, cacheable: true };

    #[inline]
    pub(super) fn of(filter: &FilterSpec) -> Self {
        // One discriminant check for plain filters: `may_have_ids` is false only when
        // there is no ID filter at the root or in any branch (see `FilterSpec`).
        if !filter.may_have_ids() {
            return Self::PLAIN;
        }
        Self::of_slow(filter)
    }

    #[cold]
    #[inline(never)]
    fn of_slow(filter: &FilterSpec) -> Self {
        if !filter.has_ids() {
            return Self::PLAIN;
        }
        Self {
            ids_sorted: filter.ids_are_sorted(),
            cacheable: filter.id_filter_len() <= FILTER_CACHE_MAX_ID_ENTRIES,
        }
    }
}

/// The documents that a filter allows, or `None` for all (cached per segment in
/// `resolve_filter_cached`).
fn build_filter_bitmap<'a>(
    seg: &'a MmapSegment,
    filter: &FilterSpec,
    ids_sorted: bool,
    ticks: &Ticks<'_>,
) -> Option<Cow<'a, RoaringBitmap>> {
    build_filter_bitmap_within(seg, filter, None, ids_sorted, ticks)
}

/// Evaluates `filter` restricted to `scope` (or the whole segment when `scope` is `None`).
///
/// Returns `None` when `filter` matches every document in `scope`, or `Some(bm)` with `bm`
/// containing the exact matching subset of `scope` (`bm ⊆ scope` when `scope` is `Some`).
fn build_filter_bitmap_within<'a>(
    seg: &'a MmapSegment,
    filter: &FilterSpec,
    scope: Option<&RoaringBitmap>,
    ids_sorted: bool,
    ticks: &Ticks<'_>,
) -> Option<Cow<'a, RoaringBitmap>> {
    if scope.is_some_and(RoaringBitmap::is_empty) {
        return Some(Cow::Owned(RoaringBitmap::new()));
    }
    // Zonemap: a year range outside the segment's years means no document here passes, so the
    // filter maps of this segment need no reading at all.
    if seg.meta.years_disjoint(filter.year_min, filter.year_max) {
        return Some(Cow::Owned(RoaringBitmap::new()));
    }
    let built_in = build_built_in_bitmap_within(seg, filter, scope, ids_sorted, ticks);
    if built_in.as_ref().is_some_and(|bm| bm.is_empty()) {
        return built_in;
    }
    let acc = if filter.own.is_empty() {
        built_in
    } else {
        let among = built_in.or_else(|| scope.map(Cow::Borrowed));
        Some(Cow::Owned(own::segment::narrow(seg, &filter.own, among, ticks)))
    };
    if acc.as_ref().is_some_and(|bm| bm.is_empty()) {
        return acc;
    }
    if let Some(ref groups) = filter.any {
        if !groups.is_empty() {
            return narrow_any_groups(seg, acc, scope, groups, ids_sorted, ticks);
        }
    }
    acc
}

/// Reuses an already-cached flat branch resolution on unscoped OR queries without polluting the
/// segment's bounded filter cache or holding any lock across evaluation.
fn cached_unscoped_branch(seg: &MmapSegment, branch: &FilterSpec) -> Option<CachedFilter> {
    if branch.is_empty()
        || branch.has_any()
        || branch.steps() > 16
        || branch.id_filter_len() > FILTER_CACHE_MAX_ID_ENTRIES
    {
        return None;
    }
    seg.get_cached_filter(branch)
}

#[cfg(test)]
thread_local! {
    /// How many `any` branches were evaluated by `narrow_any_groups`.
    static BRANCH_EVALS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[inline(never)]
fn narrow_any_groups<'a>(
    seg: &'a MmapSegment,
    mut acc: Option<Cow<'a, RoaringBitmap>>,
    outer_scope: Option<&RoaringBitmap>,
    groups: &[Vec<FilterSpec>],
    ids_sorted: bool,
    ticks: &Ticks<'_>,
) -> Option<Cow<'a, RoaringBitmap>> {
    if acc.as_ref().is_some_and(|bm| bm.is_empty())
        || outer_scope.is_some_and(RoaringBitmap::is_empty)
    {
        return Some(Cow::Owned(RoaringBitmap::new()));
    }
    for group in groups {
        let mut group_bm = RoaringBitmap::new();
        let mut matches_all = false;
        if let Some(scope) = acc.as_deref().or(outer_scope) {
            let last_idx = group.len().saturating_sub(1);
            let mut remaining = Cow::Borrowed(scope);
            for (idx, branch) in group.iter().enumerate() {
                ticks.tick(1);
                #[cfg(test)]
                BRANCH_EVALS.set(BRANCH_EVALS.get() + 1);
                match build_filter_bitmap_within(
                    seg,
                    branch,
                    Some(remaining.as_ref()),
                    ids_sorted,
                    ticks,
                ) {
                    None => {
                        matches_all = true;
                        break;
                    }
                    Some(bm) if bm.is_empty() => {}
                    Some(bm) => {
                        if idx < last_idx {
                            let rem = remaining.to_mut();
                            *rem -= bm.as_ref();
                            if rem.is_empty() {
                                matches_all = true;
                                break;
                            }
                        }
                        if group_bm.is_empty() {
                            group_bm = bm.into_owned();
                        } else {
                            group_bm |= bm.as_ref();
                        }
                    }
                }
            }
            if matches_all {
                continue;
            }
            // Every branch result was evaluated within `scope`, so `group_bm ⊆ scope`.
            acc = Some(Cow::Owned(group_bm));
        } else {
            for branch in group {
                ticks.tick(1);
                #[cfg(test)]
                BRANCH_EVALS.set(BRANCH_EVALS.get() + 1);
                if let Some(hit) = cached_unscoped_branch(seg, branch) {
                    match hit {
                        CachedFilter::Empty => {}
                        CachedFilter::Range(lo, hi) => {
                            if lo == 0 && hi.checked_add(1) == Some(seg.meta.doc_count) {
                                matches_all = true;
                                break;
                            }
                            group_bm.insert_range(lo..=hi);
                        }
                        CachedFilter::Bitmap(bm) => {
                            group_bm |= bm.as_ref();
                        }
                        CachedFilter::Exclude(excl) => {
                            let included = doc_range(0..seg.meta.doc_count) - excl.as_ref();
                            if group_bm.is_empty() {
                                group_bm = included;
                            } else {
                                group_bm |= included;
                            }
                        }
                    }
                    continue;
                }
                match build_filter_bitmap_within(seg, branch, None, ids_sorted, ticks) {
                    None => {
                        matches_all = true;
                        break;
                    }
                    Some(bm) => {
                        if group_bm.is_empty() {
                            group_bm = bm.into_owned();
                        } else {
                            group_bm |= bm.as_ref();
                        }
                    }
                }
            }
            if matches_all {
                continue;
            }
            acc = Some(Cow::Owned(group_bm));
        }
        if acc.as_ref().is_some_and(|bm| bm.is_empty()) {
            return acc;
        }
    }
    acc
}

/// Filters with more primary-ID entries than this (across root and nested `any` branches) bypass
/// the per-segment FIFO `filter_cache` so large ephemeral ID lists (e.g. hybrid reranking) neither
/// clone large keys nor evict hot tenant/status filters.
const FILTER_CACHE_MAX_ID_ENTRIES: usize = 64;

#[inline(never)]
fn id_inclusion_bitmap(
    seg: &MmapSegment,
    ids: &[u64],
    scope: Option<&RoaringBitmap>,
    ids_sorted: bool,
    ticks: &Ticks<'_>,
) -> RoaringBitmap {
    if seg.meta.doc_count == 0 || ids.is_empty() || scope.is_some_and(RoaringBitmap::is_empty) {
        return RoaringBitmap::new();
    }
    if ids_sorted {
        let clipped = seg.clip_sorted_ids(ids);
        if clipped.is_empty() {
            return RoaringBitmap::new();
        }
        let expected = scope.map_or(clipped.len() as u64, |s| s.len().min(clipped.len() as u64));
        let mut docs = DocCollector::new(seg, expected);
        seg.for_each_sorted_in_range(clipped, ticks, |doc| {
            if scope.is_none_or(|s| s.contains(doc)) {
                docs.insert(doc);
            }
        });
        return docs.into_bitmap();
    }
    let expected = scope.map_or(ids.len() as u64, |s| s.len().min(ids.len() as u64));
    let mut docs = DocCollector::new(seg, expected);
    for &ext_id in ids {
        ticks.tick(1);
        if let Some(doc) = seg.find_internal_id_by_ext_id(ext_id) {
            if scope.is_none_or(|s| s.contains(doc)) {
                docs.insert(doc);
            }
        }
    }
    docs.into_bitmap()
}

#[inline(never)]
fn remove_excluded_ids(
    seg: &MmapSegment,
    ex_ids: &[u64],
    ids_sorted: bool,
    acc: &mut RoaringBitmap,
    ticks: &Ticks<'_>,
) {
    if acc.is_empty() {
        return;
    }
    seg.for_each_internal_id(ex_ids, ids_sorted, ticks, |doc| {
        acc.remove(doc);
    });
}

#[inline(never)]
fn insert_excluded_ids(
    seg: &MmapSegment,
    ex_ids: &[u64],
    ids_sorted: bool,
    excl: &mut RoaringBitmap,
    ticks: &Ticks<'_>,
) {
    seg.for_each_internal_id(ex_ids, ids_sorted, ticks, |doc| {
        excl.insert(doc);
    });
}

fn union_in_scope<K: Eq + std::hash::Hash>(
    map: &KeyedMap<K, RoaringBitmap>,
    keys: &[K],
    scope: Option<&RoaringBitmap>,
    ticks: &Ticks<'_>,
) -> RoaringBitmap {
    let mut u = RoaringBitmap::new();
    for k in keys {
        ticks.tick(1);
        if let Some(bm) = map.get(k) {
            if let Some(s) = scope {
                if s.len() < bm.len() {
                    u |= s & bm;
                } else {
                    u |= bm;
                }
            } else {
                u |= bm;
            }
        }
    }
    u
}

/// Narrows `base` to documents whose year is in `ymin..=ymax`. Returns `base` unchanged (still
/// `Cow::Borrowed` if passed borrowed) when every year in `rm.years` falls within the range.
fn filter_years_within<'b>(
    rm: &RoaringMaps,
    ymin: u32,
    ymax: u32,
    base: Cow<'b, RoaringBitmap>,
    ticks: &Ticks<'_>,
) -> Cow<'b, RoaringBitmap> {
    let mut inc_cnt = 0usize;
    let mut exc_cnt = 0usize;
    for &y in rm.years.keys() {
        ticks.tick(1);
        if y >= ymin && y <= ymax {
            inc_cnt += 1;
        } else {
            exc_cnt += 1;
        }
    }
    if inc_cnt == 0 {
        return Cow::Owned(RoaringBitmap::new());
    }
    if exc_cnt == 0 {
        return base;
    }
    if exc_cnt <= inc_cnt {
        let mut acc = base.into_owned();
        for (&y, bm) in &rm.years {
            ticks.tick(1);
            if y < ymin || y > ymax {
                acc -= bm;
                if acc.is_empty() {
                    break;
                }
            }
        }
        Cow::Owned(acc)
    } else {
        let mut filtered = RoaringBitmap::new();
        let base = base.as_ref();
        for (&y, bm) in &rm.years {
            ticks.tick(1);
            if y >= ymin && y <= ymax {
                filtered |= base & bm;
            }
        }
        Cow::Owned(filtered)
    }
}

/// Smallest-bitmap-first intersection of all conditions but those on own fields, optionally
/// restricted to `scope`.
fn build_built_in_bitmap_within<'a>(
    seg: &'a MmapSegment,
    filter: &FilterSpec,
    scope: Option<&RoaringBitmap>,
    ids_sorted: bool,
    ticks: &Ticks<'_>,
) -> Option<Cow<'a, RoaringBitmap>> {
    if filter.has_only_own_local() {
        return None;
    }
    let mut borrowed: Vec<&'a RoaringBitmap> = Vec::with_capacity(4);
    let mut owned_conjuncts: Vec<RoaringBitmap> = Vec::new();
    if let Some(ids) = filter.id_filter.as_deref().and_then(|idf| idf.ids.as_ref()) {
        let u = id_inclusion_bitmap(seg, ids, scope, ids_sorted, ticks);
        if u.is_empty() {
            return Some(Cow::Owned(u));
        }
        owned_conjuncts.push(u);
    }
    let rm = filter.needs_roaring_local().then(|| seg.roaring());
    if let Some(rm) = rm {
        if let Some(t) = filter.tenant_id {
            match rm.tenants.get(&t) {
                Some(bm) => borrowed.push(bm),
                None => return Some(Cow::Owned(RoaringBitmap::new())),
            }
        }
        if let Some(ref ts) = filter.tenant_ids {
            let u = union_in_scope(&rm.tenants, ts, scope, ticks);
            if u.is_empty() {
                return Some(Cow::Owned(u));
            }
            owned_conjuncts.push(u);
        }
        if let Some(ref s) = filter.status {
            match rm.statuses.get(s) {
                Some(bm) => borrowed.push(bm),
                None => return Some(Cow::Owned(RoaringBitmap::new())),
            }
        }
        if let Some(ref ss) = filter.statuses {
            let u = union_in_scope(&rm.statuses, ss, scope, ticks);
            if u.is_empty() {
                return Some(Cow::Owned(u));
            }
            owned_conjuncts.push(u);
        }
        if let Some(ref c) = filter.category {
            match rm.categories.get(c) {
                Some(bm) => borrowed.push(bm),
                None => return Some(Cow::Owned(RoaringBitmap::new())),
            }
        }
        if let Some(ref cs) = filter.categories {
            let u = union_in_scope(&rm.categories, cs, scope, ticks);
            if u.is_empty() {
                return Some(Cow::Owned(u));
            }
            owned_conjuncts.push(u);
        }
    }

    let has_exclusions = filter.exclude_statuses.as_ref().is_some_and(|v| !v.is_empty())
        || filter.exclude_categories.as_ref().is_some_and(|v| !v.is_empty())
        || filter
            .id_filter
            .as_deref()
            .and_then(|idf| idf.exclude_ids.as_ref())
            .is_some_and(|v| !v.is_empty());

    let mut has_year = filter.year_min.is_some() || filter.year_max.is_some();
    let ymin = filter.year_min.unwrap_or(0);
    let ymax = filter.year_max.unwrap_or(u32::MAX);
    if has_year && ymin > ymax {
        return Some(Cow::Owned(RoaringBitmap::new()));
    }
    if has_year && ymin == ymax {
        match rm.and_then(|rm| rm.years.get(&ymin)) {
            Some(bm) => borrowed.push(bm),
            None => return Some(Cow::Owned(RoaringBitmap::new())),
        }
        has_year = false;
    }

    if scope.is_none()
        && !has_year
        && !has_exclusions
        && owned_conjuncts.is_empty()
        && borrowed.len() == 1
    {
        return Some(Cow::Borrowed(borrowed[0]));
    }

    let mut acc = if !borrowed.is_empty() || !owned_conjuncts.is_empty() {
        crate::sort::unstable_by(&mut borrowed, |a, b| a.len().cmp(&b.len()));
        crate::sort::unstable_by(&mut owned_conjuncts, |a, b| a.len().cmp(&b.len()));
        let mut a = if let Some(s) = scope {
            if !borrowed.is_empty()
                && (owned_conjuncts.is_empty() || borrowed[0].len() <= owned_conjuncts[0].len())
            {
                s & borrowed.remove(0)
            } else {
                let first = owned_conjuncts.remove(0);
                if s.len() < first.len() {
                    s & &first
                } else {
                    let mut first = first;
                    first &= s;
                    first
                }
            }
        } else if borrowed.is_empty() {
            owned_conjuncts.remove(0)
        } else if owned_conjuncts.is_empty() || borrowed[0].len() <= owned_conjuncts[0].len() {
            borrowed.remove(0).clone()
        } else {
            owned_conjuncts.remove(0)
        };
        if a.is_empty() {
            return Some(Cow::Owned(a));
        }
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
        has_year = false;
        if let Some(rm) = rm {
            if let Some(s) = scope {
                match filter_years_within(rm, ymin, ymax, Cow::Borrowed(s), ticks) {
                    Cow::Borrowed(_) if !has_exclusions => return None,
                    Cow::Borrowed(_) => s.clone(),
                    Cow::Owned(a) if a.is_empty() => return Some(Cow::Owned(a)),
                    Cow::Owned(a) => a,
                }
            } else {
                let mut a = RoaringBitmap::new();
                for (&y, bm) in &rm.years {
                    ticks.tick(1);
                    if y >= ymin && y <= ymax {
                        a |= bm;
                    }
                }
                a
            }
        } else {
            RoaringBitmap::new()
        }
    } else if has_exclusions {
        scope.map_or_else(|| doc_range(0..seg.meta.doc_count), RoaringBitmap::clone)
    } else {
        return None;
    };

    if has_year {
        if let Some(rm) = rm {
            acc = filter_years_within(rm, ymin, ymax, Cow::Owned(acc), ticks).into_owned();
            if acc.is_empty() {
                return Some(Cow::Owned(acc));
            }
        }
    }
    if let Some(rm) = rm {
        if let Some(ref ex_s) = filter.exclude_statuses {
            for s in ex_s {
                ticks.tick(1);
                if let Some(bm) = rm.statuses.get(s) {
                    acc -= bm;
                    if acc.is_empty() {
                        return Some(Cow::Owned(acc));
                    }
                }
            }
        }
        if let Some(ref ex_c) = filter.exclude_categories {
            for c in ex_c {
                ticks.tick(1);
                if let Some(bm) = rm.categories.get(c) {
                    acc -= bm;
                    if acc.is_empty() {
                        return Some(Cow::Owned(acc));
                    }
                }
            }
        }
    }
    if let Some(ex_ids) = filter.id_filter.as_deref().and_then(|idf| idf.exclude_ids.as_ref()) {
        remove_excluded_ids(seg, ex_ids, ids_sorted, &mut acc, ticks);
    }
    Some(Cow::Owned(acc))
}

/// Collects matching docs of one segment. Setting a bit in a plain bit array costs a fraction of
/// inserting into a compressed bitmap, so large sets are compressed once, at the end.
pub(super) struct DocCollector {
    dense: Vec<u8>,
    sparse: RoaringBitmap,
    #[cfg(test)]
    inserted: usize,
}

impl DocCollector {
    /// `expected` is an upper bound on how many docs will be inserted.
    pub(super) fn new(seg: &MmapSegment, expected: u64) -> Self {
        let docs = seg.meta.doc_count as usize;
        let bytes =
            if expected.saturating_mul(64) >= docs as u64 { docs.div_ceil(64) * 8 } else { 0 };
        Self {
            dense: vec![0; bytes],
            sparse: RoaringBitmap::new(),
            #[cfg(test)]
            inserted: 0,
        }
    }

    /// Returns `true` when `doc` was not in the set yet.
    #[inline]
    pub(super) fn insert(&mut self, doc: u32) -> bool {
        let new = if let Some(byte) = self.dense.get_mut((doc >> 3) as usize) {
            let bit = 1u8 << (doc & 7);
            let new = *byte & bit == 0;
            *byte |= bit;
            new
        } else {
            self.sparse.insert(doc)
        };
        #[cfg(test)]
        if new {
            self.inserted += 1;
            note_collector_len(self.inserted);
        }
        new
    }

    pub(super) fn into_bitmap(self) -> RoaringBitmap {
        let bm = if self.dense.is_empty() {
            self.sparse
        } else {
            RoaringBitmap::from_lsb0_bytes(0, &self.dense)
        };
        #[cfg(test)]
        note_collector_len(bm.len() as usize);
        bm
    }

    /// Adds docs in rising order. The bits of 64 neighbours are put together before they are written,
    /// because a write that waits for the one before it takes most of the time.
    fn insert_rising(&mut self, docs: &[u32]) {
        #[cfg(test)]
        {
            self.inserted = self.inserted.saturating_add(docs.len());
            note_collector_len(self.inserted);
        }
        if self.dense.is_empty() {
            self.sparse.extend(docs);
            return;
        }
        let (words, _) = self.dense.as_chunks_mut::<8>();
        let mut write = |at: u32, bits: u64| {
            let word = &mut words[at as usize];
            *word = (u64::from_le_bytes(*word) | bits).to_le_bytes();
        };
        let (mut at, mut bits) = (docs.first().map_or(0, |d| d / 64), 0u64);
        for &d in docs {
            if d / 64 != at {
                write(at, bits);
                (at, bits) = (d / 64, 0);
            }
            bits |= 1 << (d % 64);
        }
        write(at, bits);
    }

    /// Adds `len` docs from `first` on. Only for a dense set.
    fn insert_run(&mut self, first: u32, len: u32) {
        #[cfg(test)]
        {
            self.inserted = self.inserted.saturating_add(len as usize);
            note_collector_len(self.inserted);
        }
        let (words, _) = self.dense.as_chunks_mut::<8>();
        let (mut at, end) = (first, first + len);
        while at < end {
            let word = &mut words[at as usize / 64];
            let next = (at / 64 + 1) * 64;
            let bits = u64::MAX << (at % 64) & u64::MAX >> (next.max(end) - end);
            *word = (u64::from_le_bytes(*word) | bits).to_le_bytes();
            at = next;
        }
    }

    /// Adds the docs of a term from `lo` to `hi`, without reading term frequencies. Its list is in
    /// `postings`. Leaves out most of those that are not in `filter_bm`.
    pub(super) fn insert_term(
        &mut self,
        postings: &Checked,
        bp: BitPacker4x,
        sm: ScoredMeta,
        filter_bm: Option<&RoaringBitmap>,
        (lo, hi): (u32, u32),
        ticks: &Ticks<'_>,
    ) {
        ticks.tick_list(sm.meta.df);
        if sm.meta.is_pulsed() {
            let d = sm.meta.pulsed_doc();
            if d >= lo && d <= hi {
                self.insert(d);
            }
            return;
        }
        let mut docs_buf = [0u32; BLOCK_LEN];
        let mut cursor = PostingCursor::new(postings, sm);
        if lo > 0 && !cursor.seek_block(lo) {
            return;
        }
        let mut stop = Ticks::stretch(sm.meta.df, cursor.hdr.first_doc, hi);
        loop {
            let hdr = cursor.hdr;
            if hdr.first_doc > stop {
                if hdr.first_doc > hi {
                    break;
                }
                ticks.look();
                stop = Ticks::stretch(sm.meta.df, hdr.first_doc, hi);
            }
            let skip_block = filter_bm
                .is_some_and(|fbm| fbm.range_cardinality(hdr.first_doc..=hdr.last_doc) == 0);
            if !skip_block {
                let payload = &cursor.postings_slice[cursor.block_offset + hdr.header_bytes()..];
                count_doc_block();
                let whole = hdr.first_doc >= lo && hdr.last_doc <= hi;
                let in_runs = whole
                    && !self.dense.is_empty()
                    && for_each_run(&hdr, payload, |first, len| self.insert_run(first, len));
                if !in_runs {
                    decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                    let mut docs = &docs_buf[..hdr.count()];
                    if !whole {
                        let from = docs.partition_point(|&d| d < lo);
                        docs = &docs[from..docs.partition_point(|&d| d <= hi)];
                    }
                    self.insert_rising(docs);
                }
            }
            if hdr.last_doc >= hi || !cursor.advance_block() {
                break;
            }
        }
    }
}

/// Every live doc that has any of the terms and passes the filter.
pub(super) fn docs_with_any(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    ticks: &Ticks<'_>,
) -> RoaringBitmap {
    let bounds = filter_doc_bounds(filter_bm, filter_range).unwrap_or((0, u32::MAX));
    let mut docs = DocCollector::new(seg, metas.iter().map(|m| u64::from(m.meta.df)).sum());
    for &sm in metas {
        docs.insert_term(&seg.postings, bp, sm, filter_bm, bounds, ticks);
    }
    let mut docs = docs.into_bitmap();
    if let Some(bm) = filter_bm {
        docs &= bm;
    }
    if !tombstones.is_empty() {
        docs -= tombstones.to_roaring().as_ref();
    }
    docs
}

/// Live docs matching any term in `metas` and passing the filter, stopping before buffering more
/// than `max_matches` docs. Returns `Err(count)` (`count == max_matches + 1`) on overflow.
#[expect(clippy::too_many_arguments, reason = "bounded companion to docs_with_any")]
pub(super) fn docs_with_any_capped(
    seg: &MmapSegment,
    postings: &Checked,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    max_matches: u64,
    ticks: &Ticks<'_>,
) -> Result<RoaringBitmap, u64> {
    if metas.is_empty() || seg.meta.doc_count == 0 {
        return Ok(RoaringBitmap::new());
    }
    let (lo, hi) = filter_doc_bounds(filter_bm, filter_range)
        .unwrap_or((0, seg.meta.doc_count.saturating_sub(1)));
    let hi = hi.min(seg.meta.doc_count - 1);
    if lo > hi {
        return Ok(RoaringBitmap::new());
    }
    let has_tombstones = !tombstones.is_empty();
    let mut out = RoaringBitmap::new();
    let mut count = 0u64;

    if let [sm] = metas {
        if sm.meta.is_pulsed() {
            let d = sm.meta.pulsed_doc();
            if d >= lo
                && d <= hi
                && doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones)
            {
                count += 1;
                if count > max_matches {
                    return Err(count);
                }
                out.insert(d);
                #[cfg(test)]
                note_collector_len(out.len() as usize);
            }
            return Ok(out);
        }
        let mut docs_buf = [0u32; BLOCK_LEN];
        let mut cursor = PostingCursor::new(postings, *sm);
        if lo > 0 && !cursor.seek_block(lo) {
            return Ok(out);
        }
        let mut block = 0usize;
        loop {
            ticks.turn(block);
            block += 1;
            let hdr = cursor.hdr;
            if hdr.first_doc > hi {
                break;
            }
            let skip_block = filter_bm
                .is_some_and(|fbm| fbm.range_cardinality(hdr.first_doc..=hdr.last_doc) == 0);
            if !skip_block {
                let payload = &cursor.postings_slice[cursor.block_offset + hdr.header_bytes()..];
                count_doc_block();
                decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                let whole = hdr.first_doc >= lo && hdr.last_doc <= hi;
                let mut docs = &docs_buf[..hdr.count()];
                if !whole {
                    let from = docs.partition_point(|&d| d < lo);
                    docs = &docs[from..docs.partition_point(|&d| d <= hi)];
                }
                for &d in docs {
                    if filter_bm.is_some_and(|fbm| !fbm.contains(d))
                        || (has_tombstones && tombstones.contains(d))
                    {
                        continue;
                    }
                    count += 1;
                    if count > max_matches {
                        return Err(count);
                    }
                    out.insert(d);
                    #[cfg(test)]
                    note_collector_len(out.len() as usize);
                }
            }
            if hdr.last_doc >= hi || !cursor.advance_block() {
                break;
            }
        }
        return Ok(out);
    }

    // Multi-term OR: sweep one `WINDOW` (4,096 docs) at a time with a 512-byte stack `SlotSet`,
    // stopping before inserting more than `max_matches` docs into `out`.
    if metas.len() <= GROUPED_READER_BATCH {
        let mut cursors: Vec<PostingCursor<'_>> = metas
            .iter()
            .filter_map(|&sm| {
                let mut c = PostingCursor::new(postings, sm);
                if lo > 0 {
                    c.advance_to(bp, lo);
                }
                (!c.exhausted && c.current_doc() <= hi).then_some(c)
            })
            .collect();
        #[cfg(test)]
        super::scorers::note_open_readers(cursors.len());
        while let Some(base) =
            ScoreWindow::next_base(cursors.iter().map(PostingCursor::current_doc), hi)
        {
            let last = hi.min(base + WINDOW_LAST);
            ticks.tick(WINDOW_STEPS);
            let mut seen = SlotSet::default();
            for c in &mut cursors {
                let mut d = c.current_doc();
                while !c.exhausted && d <= last {
                    if doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones) {
                        seen.insert((d - base) as usize);
                    }
                    d = c.next_doc(bp);
                }
            }
            if seen
                .try_each(|slot| {
                    count += 1;
                    if count > max_matches {
                        return ControlFlow::Break(());
                    }
                    out.insert(base + slot as u32);
                    #[cfg(test)]
                    note_collector_len(out.len() as usize);
                    ControlFlow::Continue(())
                })
                .is_break()
            {
                return Err(count);
            }
        }
        return Ok(out);
    }

    // Wide OR (> `GROUPED_READER_BATCH` terms): keep only 4 bytes (`next_doc`) per term and open
    // one `PostingCursor` at a time per window instead of holding all cursors open simultaneously.
    let mut next_doc: Vec<u32> = metas
        .iter()
        .map(|sm| {
            if sm.meta.is_pulsed() {
                let d = sm.meta.pulsed_doc();
                if d >= lo && d <= hi {
                    d
                } else {
                    u32::MAX
                }
            } else {
                lo
            }
        })
        .collect();
    while let Some(base) = ScoreWindow::next_base(next_doc.iter().copied(), hi) {
        let last = hi.min(base + WINDOW_LAST);
        ticks.tick(WINDOW_STEPS);
        let mut seen = SlotSet::default();
        for (&sm, next) in metas.iter().zip(&mut next_doc) {
            if *next > last {
                continue;
            }
            ticks.tick(1);
            if sm.meta.is_pulsed() {
                let d = *next;
                if doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones) {
                    seen.insert((d - base) as usize);
                }
                *next = u32::MAX;
                continue;
            }
            #[cfg(test)]
            super::scorers::note_open_readers(1);
            let mut c = PostingCursor::new(postings, sm);
            let mut d = c.advance_to(bp, *next);
            while !c.exhausted && d <= last {
                if doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones) {
                    seen.insert((d - base) as usize);
                }
                d = c.next_doc(bp);
            }
            *next = if c.exhausted || d > hi { u32::MAX } else { d };
        }
        if seen
            .try_each(|slot| {
                count += 1;
                if count > max_matches {
                    return ControlFlow::Break(());
                }
                out.insert(base + slot as u32);
                #[cfg(test)]
                note_collector_len(out.len() as usize);
                ControlFlow::Continue(())
            })
            .is_break()
        {
            return Err(count);
        }
    }
    Ok(out)
}

/// Builds a sparse bitmap containing ONLY documents matching any excluded stem (clipped to
/// `[lo, hi]` when a filter range/bitmap bounds the active doc set). Merging this into
/// `SegmentTombstones` avoids allocating a `0..doc_count` bitmap and preserves contiguous ACL ranges.
pub(super) fn build_excluded_bitmap(
    seg: &MmapSegment,
    exclude_stems: &[String],
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    ticks: &Ticks<'_>,
) -> RoaringBitmap {
    let metas: Vec<ScoredMeta> = exclude_stems
        .iter()
        .filter_map(|st| seg.dict().lookup_term(st))
        .map(|(tid, meta)| ScoredMeta::with_global_idf(tid, meta, 1.0))
        .collect();
    let none = SegmentTombstones::empty();
    docs_with_any(seg, BitPacker4x::new(), &metas, filter_bm, filter_range, &none, ticks)
}

/// Returns `Some(excluded_bitmap)` when `filter` contains ONLY `exclude_statuses`,
/// `exclude_categories`, `exclude_ids`, and own fields that leave out some documents (no positive
/// tenant/status/category/year/id constraints), avoiding a full `0..doc_count` inclusion bitmap
/// allocation.
fn build_pure_exclusion_bitmap(
    seg: &MmapSegment,
    filter: &FilterSpec,
    ids_sorted: bool,
    ticks: &Ticks<'_>,
) -> Option<RoaringBitmap> {
    if filter.has_any() {
        return None;
    }
    let has_positive = filter.tenant_id.is_some()
        || filter.tenant_ids.is_some()
        || filter.status.is_some()
        || filter.statuses.is_some()
        || filter.category.is_some()
        || filter.categories.is_some()
        || filter.year_min.is_some()
        || filter.year_max.is_some()
        || filter.id_filter.as_deref().is_some_and(|idf| idf.ids.is_some())
        || !filter.own.iter().all(OwnFilter::is_exclusion);
    if has_positive {
        return None;
    }
    let has_exclusions = filter.exclude_statuses.as_ref().is_some_and(|v| !v.is_empty())
        || filter.exclude_categories.as_ref().is_some_and(|v| !v.is_empty())
        || filter
            .id_filter
            .as_deref()
            .and_then(|idf| idf.exclude_ids.as_ref())
            .is_some_and(|v| !v.is_empty())
        || !filter.own.is_empty();
    if !has_exclusions {
        return None;
    }
    let mut excl = own::segment::excluded(seg, &filter.own, ticks)?;
    if filter.has_only_own() {
        return Some(excl);
    }
    if filter.needs_roaring() {
        let rm = seg.roaring();
        if let Some(ref ex_s) = filter.exclude_statuses {
            for s in ex_s {
                ticks.tick(1);
                if let Some(bm) = rm.statuses.get(s) {
                    excl |= bm;
                }
            }
        }
        if let Some(ref ex_c) = filter.exclude_categories {
            for c in ex_c {
                ticks.tick(1);
                if let Some(bm) = rm.categories.get(c) {
                    excl |= bm;
                }
            }
        }
    }
    if let Some(ex_ids) = filter.id_filter.as_deref().and_then(|idf| idf.exclude_ids.as_ref()) {
        insert_excluded_ids(seg, ex_ids, ids_sorted, &mut excl, ticks);
    }
    Some(excl)
}

/// Resolves a filter via the segment's byte-bounded FIFO cache. Contiguous ACL filters store only
/// an 8-byte `CachedFilter::Range(lo, hi)` (zero bitmap retention), and exclusion-only filters
/// store `CachedFilter::Exclude(bm)` instead of materializing `0..doc_count`.
pub(super) fn resolve_filter_cached(
    seg: &MmapSegment,
    filter: &FilterSpec,
    ticks: &Ticks<'_>,
) -> Option<CachedFilter> {
    if filter.is_empty() {
        return None;
    }
    resolve_filter_with_flags(seg, filter, FilterFlags::of(filter), ticks)
}

/// Same as [`resolve_filter_cached`] using once-per-query [`FilterFlags`].
/// Caller must have already verified `!filter.is_empty()`.
#[inline]
pub(super) fn resolve_filter_with_flags(
    seg: &MmapSegment,
    filter: &FilterSpec,
    flags: FilterFlags,
    ticks: &Ticks<'_>,
) -> Option<CachedFilter> {
    if flags.cacheable {
        if let Some(hit) = seg.get_cached_filter(filter) {
            return Some(hit);
        }
    }
    resolve_filter_uncached(seg, filter, flags, ticks)
}

#[inline(never)]
fn resolve_filter_uncached(
    seg: &MmapSegment,
    filter: &FilterSpec,
    flags: FilterFlags,
    ticks: &Ticks<'_>,
) -> Option<CachedFilter> {
    if let Some(excl) = build_pure_exclusion_bitmap(seg, filter, flags.ids_sorted, ticks) {
        if excl.is_empty() {
            return None;
        }
        let entry = if excl.len() >= u64::from(seg.meta.doc_count) {
            CachedFilter::Empty
        } else {
            CachedFilter::Exclude(Arc::new(excl))
        };
        if flags.cacheable {
            seg.put_cached_filter(filter.clone(), entry.clone());
        }
        return Some(entry);
    }
    let entry = match build_filter_bitmap(seg, filter, flags.ids_sorted, ticks) {
        None => {
            let last = seg.meta.doc_count.checked_sub(1)?;
            CachedFilter::Range(0, last)
        }
        Some(bm) if bm.is_empty() => CachedFilter::Empty,
        Some(bm) => match (bm.min(), bm.max()) {
            (Some(lo), Some(hi)) if u64::from(hi - lo) + 1 == bm.len() => {
                CachedFilter::Range(lo, hi)
            }
            (Some(_), Some(_)) => CachedFilter::Bitmap(Arc::new(bm.into_owned())),
            _ => CachedFilter::Empty,
        },
    };
    if flags.cacheable {
        seg.put_cached_filter(filter.clone(), entry.clone());
    }
    Some(entry)
}

/// Adds the IDs of the documents in `seg` that `filter` allows.
pub(crate) fn add_live_ids(
    seg: &MmapSegment,
    dead: &SegmentTombstones,
    filter: &FilterSpec,
    ids: &mut Vec<u64>,
) {
    let mut add = |docs: &mut dyn Iterator<Item = u32>| {
        ids.extend(docs.filter(|&d| !dead.contains(d)).map(|d| seg.external_id(d)));
    };
    let mut all = 0..seg.meta.doc_count;
    // A write has no limit of time.
    let clock = Clock::new(Some(0), None);
    match resolve_filter_cached(seg, filter, &Ticks::new(&clock)) {
        None => add(&mut all),
        Some(CachedFilter::Empty) => {}
        Some(CachedFilter::Range(first, last)) => add(&mut (first..=last)),
        Some(CachedFilter::Bitmap(docs)) => add(&mut docs.iter()),
        Some(CachedFilter::Exclude(docs)) => add(&mut all.filter(|&d| !docs.contains(d))),
    }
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
/// bounded O(limit) heap instead of materializing and sorting all `M` matched docs. It looks at the clock
/// before each of the `pieces`.
pub(super) fn top_k_by_ext_id<I: Iterator<Item = u32>>(
    seg: &MmapSegment,
    pieces: impl Iterator<Item = I>,
    limit: usize,
    ascending: bool,
    ticks: &Ticks<'_>,
) -> Vec<(u64, u32)> {
    if limit == 0 {
        return Vec::new();
    }
    let mut ids = seg.ext_id_decoder();
    if ascending {
        // Max-heap holding the `limit` smallest `(ext_id, internal_doc)` pairs.
        let mut heap: BinaryHeap<(u64, u32)> =
            BinaryHeap::with_capacity(limit.saturating_add(1).min(4_096));
        for docs in pieces {
            ticks.tick(PIECE_STEPS);
            for d in docs {
                let ext = ids.external_id(d);
                if heap.len() < limit {
                    heap.push((ext, d));
                } else if let Some(&(worst_ext, _)) = heap.peek() {
                    if ext < worst_ext {
                        heap.pop();
                        heap.push((ext, d));
                    }
                }
            }
        }
        let mut v = heap.into_vec();
        ticks.sort(&mut v, |a, b| a.0.cmp(&b.0));
        v
    } else {
        // Min-heap holding the `limit` largest `(ext_id, internal_doc)` pairs.
        let mut heap: BinaryHeap<std::cmp::Reverse<(u64, u32)>> =
            BinaryHeap::with_capacity(limit.saturating_add(1).min(4_096));
        for docs in pieces {
            ticks.tick(PIECE_STEPS);
            for d in docs {
                let ext = ids.external_id(d);
                if heap.len() < limit {
                    heap.push(std::cmp::Reverse((ext, d)));
                } else if let Some(&std::cmp::Reverse((worst_ext, _))) = heap.peek() {
                    if ext > worst_ext {
                        heap.pop();
                        heap.push(std::cmp::Reverse((ext, d)));
                    }
                }
            }
        }
        let mut v = heap.into_vec();
        ticks.sort(&mut v, |a, b| b.0 .0.cmp(&a.0 .0));
        if v.len() > crate::clock::LONG {
            unwrap_rev_long(v, ticks)
        } else {
            v.into_iter().map(|r| r.0).collect()
        }
    }
}

#[cold]
#[inline(never)]
fn unwrap_rev_long(v: Vec<std::cmp::Reverse<(u64, u32)>>, ticks: &Ticks<'_>) -> Vec<(u64, u32)> {
    let mut out = Vec::with_capacity(v.len());
    for (i, r) in v.into_iter().enumerate() {
        ticks.turn(i);
        out.push(r.0);
    }
    out
}

/// The years of a segment, the first in the order of `sort_by` first.
pub(super) fn sorted_years(rm: &RoaringMaps, sort_by: SortBy, ticks: &Ticks<'_>) -> Vec<u32> {
    let mut years: Vec<u32> = rm.years.keys().copied().collect();
    ticks.sort(&mut years, |a, b| if sort_by == SortBy::YearDesc { b.cmp(a) } else { a.cmp(b) });
    years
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
    ticks: &Ticks<'_>,
) -> Vec<ScoredDoc> {
    let score_of = |d: u32| scores.and_then(|m| m.get(&d).copied()).unwrap_or(1.0);
    match sort_by {
        SortBy::YearDesc | SortBy::YearAsc => {
            let rm = seg.roaring();
            let years = sorted_years(rm, sort_by, ticks);
            let mut out = Vec::with_capacity(limit.min(matched.len() as usize));
            let mut seen = RoaringBitmap::new();
            for y in years {
                ticks.tick(1);
                if out.len() >= limit {
                    break;
                }
                if let Some(ybm) = rm.years.get(&y) {
                    let inter = matched & ybm;
                    if inter.is_empty() {
                        continue;
                    }
                    let rem = limit - out.len();
                    for (_, d) in top_k_by_ext_id(seg, in_pieces(&inter), rem, true, ticks) {
                        seen.insert(d);
                        out.push(ScoredDoc::with_score(d, score_of(d)));
                    }
                }
            }
            if out.len() < limit && seen.len() < matched.len() {
                let rem = limit - out.len();
                let diff = matched - &seen;
                for (_, d) in top_k_by_ext_id(seg, in_pieces(&diff), rem, true, ticks) {
                    out.push(ScoredDoc::with_score(d, score_of(d)));
                }
            }
            out
        }
        SortBy::IdAsc | SortBy::IdDesc => {
            let asc = sort_by == SortBy::IdAsc;
            // With many matches, walking all docs in ID order meets enough of them sooner than
            // reading every match's ID.
            let docs = u64::from(seg.meta.doc_count);
            let want = (limit as u64).min(matched.len());
            if !seg.docids_monotonic() && want * docs < matched.len() * matched.len() {
                let n = docs as usize;
                return (0..n)
                    .inspect(|&i| ticks.turn(i))
                    .map(|i| seg.doc_at_id_rank(if asc { i } else { n - 1 - i }))
                    .filter(|&d| matched.contains(d))
                    .take(limit)
                    .map(|d| ScoredDoc::with_score(d, score_of(d)))
                    .collect();
            }
            top_k_by_ext_id(seg, in_pieces(matched), limit, asc, ticks)
                .into_iter()
                .map(|(_, d)| ScoredDoc::with_score(d, score_of(d)))
                .collect()
        }
        SortBy::Relevance => {
            let mut heap = TopK::new(limit);
            let mut threshold = 0.0f32;
            for (n, d) in matched.iter().enumerate() {
                ticks.turn(n);
                push_top_k(&mut heap, &mut threshold, limit, d, score_of(d), None, true);
            }
            heap.into_sorted(ticks)
        }
    }
}

pub(super) fn merge_into_opt_facets(
    dst: &mut Option<FacetCounts>,
    src: FacetCounts,
    clock: &Clock,
) {
    match dst {
        Some(ref mut acc) => merge_facets(acc, src, &Ticks::new(clock)),
        None => *dst = Some(src),
    }
}

/// Adds the counts of one sorted list to another.
fn merge_facet_vec<K: Ord>(dst: &mut Vec<(K, u64)>, src: &mut Vec<(K, u64)>, ticks: &Ticks<'_>) {
    dst.append(src);
    // This sort finds the two sorted parts and merges them.
    crate::sort::stable_by(dst, |a, b| {
        ticks.tick(1);
        a.0.cmp(&b.0)
    });
    dst.dedup_by(|next, kept| {
        ticks.tick(1);
        let same = next.0 == kept.0;
        if same {
            kept.1 += next.1;
        }
        same
    });
}

pub(super) fn merge_facets(dst: &mut FacetCounts, mut src: FacetCounts, ticks: &Ticks<'_>) {
    merge_facet_vec(&mut dst.tenants, &mut src.tenants, ticks);
    merge_facet_vec(&mut dst.statuses, &mut src.statuses, ticks);
    merge_facet_vec(&mut dst.categories, &mut src.categories, ticks);
    merge_facet_vec(&mut dst.years, &mut src.years, ticks);
}

/// `matched` is `None` when every doc matches.
fn count_facet_filtered<K: Clone + Ord>(
    map: &KeyedMap<K, RoaringBitmap>,
    matched: Option<&RoaringBitmap>,
    include_key: impl Fn(&K) -> bool,
    ticks: &Ticks<'_>,
) -> Vec<(K, u64)> {
    let mut out: Vec<(K, u64)> = map
        .iter()
        .filter_map(|(k, bm)| {
            ticks.tick(1);
            if !include_key(k) {
                return None;
            }
            let c = matched.map_or_else(|| bm.len(), |matched| bm.intersection_len(matched));
            (c > 0).then(|| (k.clone(), c))
        })
        .collect();
    ticks.sort(&mut out, |a, b| a.0.cmp(&b.0));
    out
}

pub(super) fn compute_facets(
    seg: &MmapSegment,
    matched: &RoaringBitmap,
    filter: &FilterSpec,
    ticks: &Ticks<'_>,
) -> FacetCounts {
    let mlen = matched.len();
    if mlen == 0 {
        return FacetCounts::default();
    }
    let rm = seg.roaring();
    let matched = (mlen < u64::from(seg.meta.doc_count)).then_some(matched);
    let tenants = match filter.tenant_id {
        Some(t) if t != 0 => vec![(t, mlen)],
        Some(_) => Vec::new(),
        None => count_facet_filtered(&rm.tenants, matched, |&k| k != 0, ticks),
    };
    let statuses = match &filter.status {
        Some(s) if !s.is_empty() => vec![(s.clone(), mlen)],
        Some(_) => Vec::new(),
        None => count_facet_filtered(&rm.statuses, matched, |k| !k.is_empty(), ticks),
    };
    let categories = match &filter.category {
        Some(c) if !c.is_empty() => vec![(c.clone(), mlen)],
        Some(_) => Vec::new(),
        None => count_facet_filtered(&rm.categories, matched, |k| !k.is_empty(), ticks),
    };
    let years = match (filter.year_min, filter.year_max) {
        (Some(lo), Some(hi)) if lo == hi => {
            if lo != 0 {
                vec![(lo, mlen)]
            } else {
                Vec::new()
            }
        }
        _ => count_facet_filtered(&rm.years, matched, |&k| k != 0, ticks),
    };
    FacetCounts { tenants, statuses, categories, years }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_the_counts_of_two_sorted_lists() {
        let clock = Clock::new(Some(0), None);
        let ticks = &Ticks::new(&clock);
        let mut counts = vec![("a", 1), ("c", 2), ("d", 3)];
        merge_facet_vec(&mut counts, &mut vec![("b", 10), ("c", 20), ("e", 30)], ticks);
        assert_eq!(counts, [("a", 1), ("b", 10), ("c", 22), ("d", 3), ("e", 30)]);
        merge_facet_vec(&mut counts, &mut Vec::new(), ticks);
        assert_eq!(counts.len(), 5);
    }

    #[test]
    fn runs_and_lists_of_docs_set_the_same_bits() {
        for (first, len) in [(0, 128), (1, 63), (60, 8), (64, 64), (63, 1), (130, 126), (5, 200)] {
            let empty = || DocCollector {
                dense: vec![0; 256],
                sparse: RoaringBitmap::from([1_000]),
                inserted: 0,
            };
            let (mut run, mut list) = (empty(), empty());
            run.insert_run(first, len);
            list.insert_rising(&(first..first + len).collect::<Vec<_>>());
            assert_eq!(run.dense, list.dense);
            assert!(run.into_bitmap().iter().eq(first..first + len));
        }
    }

    #[test]
    fn a_filter_in_the_order_on_disk_finds_one_run_of_documents() {
        let dir = std::env::temp_dir().join(format!("talon_one_run_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fields = r#"{"fields": {"shop": "customer", "made": "number", "brand": "filter"}}"#;
        let engine =
            crate::TalonEngine::create_empty(&dir, serde_json::from_str(fields).unwrap()).unwrap();
        let docs: Vec<_> = (0..600)
            .map(|id| serde_json::json!({ "id": id, "shop": id % 3, "brand": if id / 3 % 2 == 0 { "a" } else { "b" }, "made": 2000 + id * 7 % 25 }))
            .collect();
        engine
            .upsert(engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap())
            .unwrap();
        engine.compact(1).unwrap();
        let folder = std::fs::read_dir(&dir).unwrap().map(|entry| entry.unwrap().path());
        let segments: Vec<_> = folder.filter(|path| path.join("meta.json").exists()).collect();
        let seg = MmapSegment::open(&segments[0]).unwrap();
        let clock = Clock::new(Some(0), None);
        let wanted = serde_json::json!({ "shop": 1, "brand": "b", "made": { "min": 2010 } });
        let filter = engine.mapper().read_filter(wanted).unwrap();
        let count = docs
            .iter()
            .filter(|d| d["shop"] == 1 && d["brand"] == "b" && d["made"].as_u64() >= Some(2010))
            .count();
        let found = resolve_filter_cached(&seg, &filter, &Ticks::new(&clock));
        assert!(
            matches!(found, Some(CachedFilter::Range(lo, hi)) if (hi - lo) as usize + 1 == count)
        );
        drop((seg, engine));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn materialize_bitmap(
        seg: &MmapSegment,
        res: Option<Cow<'_, RoaringBitmap>>,
        scope: Option<&RoaringBitmap>,
    ) -> RoaringBitmap {
        match res {
            Some(bm) => bm.into_owned(),
            None => scope.map_or_else(|| doc_range(0..seg.meta.doc_count), RoaringBitmap::clone),
        }
    }

    fn expected_ids(docs: &[crate::doc::DocInput], filter: &FilterSpec) -> Vec<u64> {
        let mut out: Vec<u64> =
            docs.iter().filter(|d| filter.matches_doc(d)).map(|d| d.id).collect();
        out.sort_unstable();
        out
    }

    fn bitmap_ext_ids(seg: &MmapSegment, bm: &RoaringBitmap) -> Vec<u64> {
        let mut out: Vec<u64> = bm.iter().map(|d| seg.external_id(d)).collect();
        out.sort_unstable();
        out
    }

    fn assert_scoped_matches_unscoped(
        seg: &MmapSegment,
        docs: &[crate::doc::DocInput],
        filter: &FilterSpec,
        scopes: &[RoaringBitmap],
        label: &str,
    ) {
        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);
        let ids_sorted = filter.ids_are_sorted();
        let unscoped =
            materialize_bitmap(seg, build_filter_bitmap(seg, filter, ids_sorted, &ticks), None);
        assert_eq!(bitmap_ext_ids(seg, &unscoped), expected_ids(docs, filter), "unscoped {label}");
        for (i, scope) in scopes.iter().enumerate() {
            let scoped_res =
                build_filter_bitmap_within(seg, filter, Some(scope), ids_sorted, &ticks);
            if let Some(ref bm) = scoped_res {
                assert!(bm.is_subset(scope), "scoped result not subset of scope[{i}] for {label}");
            }
            let scoped = materialize_bitmap(seg, scoped_res, Some(scope));
            let expected = &unscoped & scope;
            assert_eq!(scoped, expected, "scoped[{i}] mismatch for {label}");
        }
    }

    #[test]
    fn scoped_and_unscoped_builtin_or_filters_are_equivalent() {
        let dir = std::env::temp_dir().join(format!("talon_or_builtin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = crate::TalonEngine::create_empty(&dir, crate::IndexSchema::default()).unwrap();
        let statuses = ["active", "draft", "archived", "deleted"];
        let categories = ["docs", "notes", "tickets", "reports"];
        let docs: Vec<crate::doc::DocInput> = (0..400u64)
            .map(|i| crate::doc::DocInput {
                id: 1000 + i,
                tenant_id: (1 + i / 20) as u32,
                status: statuses[(i % 4) as usize].to_owned(),
                category: categories[((i / 3) % 4) as usize].to_owned(),
                year: 2015 + (i % 10) as u32,
                title: format!("doc {i}"),
                ..crate::doc::DocInput::default()
            })
            .collect();
        engine.upsert(docs.clone()).unwrap();
        engine.compact(1).unwrap();
        let snap = engine.snap.load_full();
        let seg = &snap.segments[0];

        let mut small_scope = RoaringBitmap::new();
        for d in [0, 5, 19, 20, 21, 77, 199, 399] {
            small_scope.insert(d);
        }
        let mut wide_scope = RoaringBitmap::new();
        wide_scope.insert_range(50..350);
        let scopes =
            [RoaringBitmap::new(), small_scope, wide_scope, doc_range(0..seg.meta.doc_count)];

        let with_any = |mut base: FilterSpec, groups: Vec<Vec<FilterSpec>>| {
            base.extend_any_groups(groups);
            base
        };

        let mut id_only = FilterSpec::default();
        id_only.id_filter_mut().ids = Some(vec![1000, 1005, 1019, 1020, 1399, 999_999]);
        let mut id_empty = FilterSpec::default();
        id_empty.id_filter_mut().ids = Some(Vec::new());
        let mut excl_ids = FilterSpec::default();
        excl_ids.id_filter_mut().exclude_ids = Some(vec![1000, 1001, 1005, 1019, 1020]);
        let mut ids_and_excl = FilterSpec::default();
        ids_and_excl.id_filter_mut().ids = Some(vec![1000, 1001, 1002, 1005, 1020]);
        ids_and_excl.id_filter_mut().exclude_ids = Some(vec![1001, 1005]);

        let cases: Vec<(&str, FilterSpec)> = vec![
            // Exclusion-only branches under selective tenant
            (
                "excl_only_branches",
                with_any(
                    FilterSpec { tenant_id: Some(1), ..FilterSpec::default() },
                    vec![vec![
                        FilterSpec {
                            exclude_statuses: Some(vec!["deleted".into(), "archived".into()]),
                            ..FilterSpec::default()
                        },
                        FilterSpec {
                            exclude_categories: Some(vec!["docs".into(), "notes".into()]),
                            ..FilterSpec::default()
                        },
                        excl_ids.clone(),
                    ]],
                ),
            ),
            // Empty exclusion vecs & match-all branches
            (
                "match_all_branch_default",
                with_any(
                    FilterSpec { tenant_id: Some(2), ..FilterSpec::default() },
                    vec![vec![
                        FilterSpec { status: Some("draft".into()), ..FilterSpec::default() },
                        FilterSpec::default(),
                        FilterSpec { status: Some("active".into()), ..FilterSpec::default() },
                    ]],
                ),
            ),
            (
                "empty_exclusion_vec_match_all",
                with_any(
                    FilterSpec { tenant_id: Some(2), ..FilterSpec::default() },
                    vec![vec![FilterSpec {
                        exclude_statuses: Some(Vec::new()),
                        ..FilterSpec::default()
                    }]],
                ),
            ),
            // Year ranges: narrow (inc < exc), wide (exc <= inc), single year, out of range, inverted, all-years
            (
                "year_ranges_mixed",
                with_any(
                    FilterSpec { tenant_id: Some(3), ..FilterSpec::default() },
                    vec![vec![
                        FilterSpec {
                            year_min: Some(2016),
                            year_max: Some(2017),
                            ..FilterSpec::default()
                        },
                        FilterSpec {
                            year_min: Some(2022),
                            year_max: Some(2022),
                            ..FilterSpec::default()
                        },
                        FilterSpec {
                            year_min: Some(2099),
                            year_max: Some(2100),
                            ..FilterSpec::default()
                        },
                        FilterSpec {
                            year_min: Some(2025),
                            year_max: Some(2010),
                            ..FilterSpec::default()
                        },
                    ]],
                ),
            ),
            (
                "year_wide_exc_le_inc_and_all_years",
                with_any(
                    FilterSpec { tenant_id: Some(4), ..FilterSpec::default() },
                    vec![
                        vec![FilterSpec {
                            year_min: Some(2016),
                            year_max: Some(2024),
                            exclude_statuses: Some(vec!["deleted".into()]),
                            ..FilterSpec::default()
                        }],
                        vec![
                            FilterSpec {
                                year_min: Some(2000),
                                year_max: Some(2099),
                                ..FilterSpec::default()
                            },
                            FilterSpec { status: Some("active".into()), ..FilterSpec::default() },
                        ],
                    ],
                ),
            ),
            (
                "year_all_with_exclusion",
                with_any(
                    FilterSpec { tenant_id: Some(4), ..FilterSpec::default() },
                    vec![vec![FilterSpec {
                        year_min: Some(2000),
                        year_max: Some(2099),
                        exclude_categories: Some(vec!["reports".into()]),
                        ..FilterSpec::default()
                    }]],
                ),
            ),
            // Multi-value unions (statuses, categories, tenant_ids) + ID filters
            (
                "multi_value_and_ids",
                with_any(
                    FilterSpec { tenant_ids: Some(vec![1, 2, 3]), ..FilterSpec::default() },
                    vec![
                        vec![
                            FilterSpec {
                                statuses: Some(vec!["active".into(), "draft".into()]),
                                categories: Some(vec!["docs".into(), "reports".into()]),
                                ..FilterSpec::default()
                            },
                            id_only.clone(),
                            id_empty.clone(),
                            ids_and_excl.clone(),
                        ],
                        vec![
                            FilterSpec {
                                exclude_statuses: Some(vec!["deleted".into()]),
                                ..FilterSpec::default()
                            },
                            FilterSpec { year_min: Some(2020), ..FilterSpec::default() },
                        ],
                    ],
                ),
            ),
            // 3-level nested any/all with a branch carrying no local predicates
            (
                "nested_three_levels",
                with_any(
                    FilterSpec { tenant_id: Some(1), ..FilterSpec::default() },
                    vec![vec![
                        with_any(
                            FilterSpec::default(),
                            vec![vec![
                                FilterSpec {
                                    status: Some("active".into()),
                                    ..FilterSpec::default()
                                },
                                with_any(
                                    FilterSpec::default(),
                                    vec![vec![
                                        FilterSpec {
                                            category: Some("tickets".into()),
                                            year_min: Some(2018),
                                            ..FilterSpec::default()
                                        },
                                        excl_ids.clone(),
                                    ]],
                                ),
                            ]],
                        ),
                        FilterSpec { status: Some("archived".into()), ..FilterSpec::default() },
                    ]],
                ),
            ),
            // Empty outer acc & empty any group
            (
                "empty_outer_tenant",
                with_any(
                    FilterSpec { tenant_id: Some(999_999), ..FilterSpec::default() },
                    vec![vec![
                        FilterSpec { status: Some("active".into()), ..FilterSpec::default() },
                        FilterSpec::default(),
                    ]],
                ),
            ),
            (
                "empty_any_group",
                with_any(
                    FilterSpec { tenant_id: Some(1), ..FilterSpec::default() },
                    vec![Vec::new()],
                ),
            ),
            // Unscoped group 1 narrows acc for group 2
            (
                "unscoped_group1_scopes_group2",
                with_any(
                    FilterSpec::default(),
                    vec![
                        vec![FilterSpec { tenant_id: Some(5), ..FilterSpec::default() }],
                        vec![
                            FilterSpec {
                                exclude_statuses: Some(vec!["deleted".into(), "archived".into()]),
                                ..FilterSpec::default()
                            },
                            FilterSpec { year_min: Some(2023), ..FilterSpec::default() },
                        ],
                    ],
                ),
            ),
        ];

        for (label, filter) in &cases {
            assert_scoped_matches_unscoped(seg, &docs, filter, &scopes, label);
        }

        drop((snap, engine));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scoped_and_unscoped_own_field_or_filters_are_equivalent() {
        let dir = std::env::temp_dir().join(format!("talon_or_own_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema: crate::IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": {
                "id": "id",
                "shop": "customer",
                "title": "title",
                "kind": "filter",
                "tags": "filter",
                "score": "number",
                "published": "date"
            }
        }))
        .unwrap();
        let engine = crate::TalonEngine::create_empty(&dir, schema).unwrap();
        let kinds = ["public", "draft", "internal", "archived"];
        let raw_docs: Vec<serde_json::Value> = (0..300u64)
            .map(|i| {
                let mut v = serde_json::json!({
                    "id": i + 1,
                    "shop": 1 + i / 25,
                    "title": "handbook",
                    "kind": kinds[(i % 4) as usize],
                    "tags": [format!("t{}", i % 7), format!("g{}", i % 5)],
                    "score": (i * 13) % 100
                });
                if i % 3 != 0 {
                    v["published"] =
                        serde_json::json!(format!("{}-0{}-10", 2020 + (i % 6), 1 + (i % 9)));
                }
                v
            })
            .collect();
        let docs = engine.mapper().docs_from_value(raw_docs.into()).unwrap();
        engine.upsert(docs.clone()).unwrap();
        engine.compact(1).unwrap();
        let snap = engine.snap.load_full();
        let seg = &snap.segments[0];

        let mut small_scope = RoaringBitmap::new();
        for d in [0, 1, 2, 10, 24, 25, 100, 299] {
            small_scope.insert(d);
        }
        let scopes = [RoaringBitmap::new(), small_scope, doc_range(0..seg.meta.doc_count)];

        let read = |val: serde_json::Value| engine.mapper().read_filter(val).unwrap();
        let cases: Vec<(&str, FilterSpec)> = vec![
            (
                "own_mixed_types_and_exclusions",
                read(serde_json::json!({
                    "shop": 1,
                    "any": [
                        { "kind": "public", "score": { "min": 40 } },
                        { "tags": { "all": ["t1", "g1"] } },
                        { "published": { "exists": false } },
                        { "kind": { "not": ["archived", "draft"] }, "published": { "max": "2023-01-01" } }
                    ]
                })),
            ),
            (
                "own_nested_all_any",
                read(serde_json::json!({
                    "shop": 2,
                    "all": [
                        { "any": [{ "kind": "public" }, { "kind": "draft", "score": { "max": 50 } }] },
                        { "any": [{ "published": { "exists": false } }, { "published": { "min": "2023-01-01" } }] }
                    ]
                })),
            ),
            (
                "own_branch1_covers_all_of_shop",
                read(serde_json::json!({
                    "shop": 3,
                    "any": [
                        { "score": { "min": 0 } },
                        { "kind": "draft" },
                        { "published": { "exists": false } }
                    ]
                })),
            ),
            (
                "own_two_branches_partition_shop",
                read(serde_json::json!({
                    "shop": 4,
                    "any": [
                        { "score": { "max": 49 } },
                        { "score": { "min": 50 } },
                        { "tags": "t0" }
                    ]
                })),
            ),
            (
                "own_outer_and_inner_exclusions",
                read(serde_json::json!({
                    "shop": 5,
                    "kind": { "not": "archived" },
                    "any": [
                        { "tags": { "not": "t0" } },
                        { "published": { "min": "2024-01-01" } }
                    ]
                })),
            ),
        ];

        for (label, filter) in &cases {
            assert_scoped_matches_unscoped(seg, &docs, filter, &scopes, label);
        }

        drop((snap, engine));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn l1_id_filter_sorted_and_unsorted_across_disjoint_and_overlapping_segments() {
        use crate::segment::build_segment_from_docs;
        use crate::{DocInput, IndexSchema};
        use std::collections::BTreeSet;

        let dir = std::env::temp_dir().join(format!("talon_l1_id_clip_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let schema = IndexSchema::default();

        // Seg A: consecutive IDs 100..=199 (`DOCID_MODE_CONSECUTIVE`).
        let docs_a: Vec<DocInput> = (100..=199u64)
            .map(|id| DocInput { id, title: format!("a {id}"), ..Default::default() })
            .collect();
        // Seg B: strided IDs 150..=348 step 2 (`DOCID_MODE_U32_OFFSET`, non-monotonic clustered by
        // tenant/status/year) — overlaps Seg A on 150..=198.
        let docs_b: Vec<DocInput> = (0..100u64)
            .map(|k| {
                let id = 150 + k * 2;
                DocInput {
                    id,
                    tenant_id: ((k % 4) + 1) as u32,
                    status: if k % 3 == 0 { "active".into() } else { "draft".into() },
                    year: 2020 + (k % 5) as u32,
                    title: format!("b {id}"),
                    ..Default::default()
                }
            })
            .collect();
        // Seg C: wide 64-bit IDs (`DOCID_MODE_RAW_U64`, non-monotonic) — disjoint from A & B.
        let wide_base = u64::from(u32::MAX) + 10_000;
        let docs_c: Vec<DocInput> = (0..90u64)
            .map(|k| {
                let id = if k == 89 { 1_000_000_000_000 } else { wide_base + k * 7 };
                DocInput {
                    id,
                    tenant_id: ((k % 3) + 1) as u32,
                    status: if k % 2 == 0 { "open".into() } else { "closed".into() },
                    year: 2018 + (k % 7) as u32,
                    title: format!("c {id}"),
                    ..Default::default()
                }
            })
            .collect();

        let segs: Vec<(MmapSegment, BTreeSet<u64>)> =
            [("a", &docs_a), ("b", &docs_b), ("c", &docs_c)]
                .into_iter()
                .map(|(name, docs)| {
                    let p = dir.join(name);
                    build_segment_from_docs(docs, &p, &schema, 1).unwrap();
                    let seg = MmapSegment::open(&p).unwrap();
                    let set: BTreeSet<u64> = docs.iter().map(|d| d.id).collect();
                    (seg, set)
                })
                .collect();
        assert!(segs[0].0.docids_monotonic());
        assert!(!segs[1].0.docids_monotonic());
        assert!(!segs[2].0.docids_monotonic());

        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);

        let mut large_sorted: Vec<u64> = (95..=355).step_by(2).collect();
        large_sorted.push(100);
        large_sorted.push(199);
        large_sorted.push(wide_base - 1);
        large_sorted.push(wide_base);
        large_sorted.push(wide_base + 7 * 40);
        large_sorted.push(wide_base + 7 * 40); // duplicate in sorted slice
        large_sorted.push(1_000_000_000_000);
        large_sorted.push(1_000_000_000_001);
        large_sorted.sort_unstable();

        let cases: Vec<(&str, Vec<u64>)> = vec![
            ("empty", vec![]),
            ("below_all", vec![0, 1, 50, 99]),
            ("above_all", vec![1_000_000_000_001, u64::MAX]),
            ("straddle_gap", vec![1, 99, 349, 350, wide_base - 1, 1_000_000_000_001]),
            (
                "exact_boundaries",
                vec![
                    99,
                    100,
                    150,
                    199,
                    200,
                    348,
                    349,
                    wide_base - 1,
                    wide_base,
                    1_000_000_000_000,
                    1_000_000_000_001,
                ],
            ),
            ("sorted_with_dups", vec![100, 100, 150, 150, 151, 198, 198, 348, 348]),
            ("large_sorted", large_sorted),
            (
                "unsorted_direct_api",
                vec![1_000_000_000_000, 199, 150, 100, 348, 150, 99, wide_base, 200, 151],
            ),
        ];

        for (label, ids) in &cases {
            let asked: BTreeSet<u64> = ids.iter().copied().collect();
            let is_sorted = ids.is_sorted();
            for (seg_idx, (seg, present)) in segs.iter().enumerate() {
                let expected: BTreeSet<u64> = present.intersection(&asked).copied().collect();

                let inc = id_inclusion_bitmap(seg, ids, None, is_sorted, &ticks);
                let got_inc: BTreeSet<u64> = inc.iter().map(|d| seg.external_id(d)).collect();
                assert_eq!(got_inc, expected, "include case={label} seg={seg_idx}");

                let mut excl = RoaringBitmap::new();
                insert_excluded_ids(seg, ids, is_sorted, &mut excl, &ticks);
                let got_excl: BTreeSet<u64> = excl.iter().map(|d| seg.external_id(d)).collect();
                assert_eq!(got_excl, expected, "insert_excl case={label} seg={seg_idx}");

                let mut acc = doc_range(0..seg.meta.doc_count);
                remove_excluded_ids(seg, ids, is_sorted, &mut acc, &ticks);
                let got_rem: BTreeSet<u64> = acc.iter().map(|d| seg.external_id(d)).collect();
                let expected_rem: BTreeSet<u64> = present.difference(&asked).copied().collect();
                assert_eq!(got_rem, expected_rem, "remove_excl case={label} seg={seg_idx}");
            }
        }

        drop(segs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scoped_or_short_circuits_and_avoids_full_own_scans() {
        let dir =
            std::env::temp_dir().join(format!("talon_or_shortcircuit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema: crate::IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": {
                "id": "id",
                "shop": "customer",
                "title": "title",
                "n": "number",
                "tag": "filter"
            }
        }))
        .unwrap();
        let engine = crate::TalonEngine::create_empty(&dir, schema).unwrap();
        let raw_docs: Vec<serde_json::Value> = (0..5_000u64)
            .map(|i| {
                serde_json::json!({
                    "id": i + 1,
                    "shop": 1 + i / 20,
                    "title": "x",
                    "n": i % 100,
                    "tag": if i % 2 == 0 { "even" } else { "odd" }
                })
            })
            .collect();
        let docs = engine.mapper().docs_from_value(raw_docs.into()).unwrap();
        engine.upsert(docs.clone()).unwrap();
        engine.compact(1).unwrap();
        let snap = engine.snap.load_full();
        let seg = &snap.segments[0];
        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);

        // 1. Branch 1 covers 100% of shop=1 (20 docs): branches 2 and 3 must not run, and own::segment
        //    takes the doc-by-doc `are_few` path with 0 full-column scans.
        let cover_one = engine
            .mapper()
            .read_filter(serde_json::json!({
                "shop": 1,
                "any": [
                    { "n": { "min": 0 } },
                    { "n": { "min": 50 } },
                    { "tag": "odd" }
                ]
            }))
            .unwrap();
        BRANCH_EVALS.set(0);
        own::segment::reset_looks();
        let bm = materialize_bitmap(seg, build_filter_bitmap(seg, &cover_one, true, &ticks), None);
        assert_eq!(bitmap_ext_ids(seg, &bm), expected_ids(&docs, &cover_one));
        assert_eq!(BRANCH_EVALS.get(), 1, "should short-circuit after branch 1 covers 100%");
        assert_eq!(own::segment::looks(), 0, "should not scan whole own column on 20-doc scope");

        // 2. Branch 1 + Branch 2 together cover 100% of shop=1: branch 3 must not run.
        let cover_two = engine
            .mapper()
            .read_filter(serde_json::json!({
                "shop": 1,
                "any": [
                    { "tag": "even" },
                    { "tag": "odd" },
                    { "n": { "min": 10, "max": 90 } }
                ]
            }))
            .unwrap();
        BRANCH_EVALS.set(0);
        own::segment::reset_looks();
        let bm = materialize_bitmap(seg, build_filter_bitmap(seg, &cover_two, true, &ticks), None);
        assert_eq!(bitmap_ext_ids(seg, &bm), expected_ids(&docs, &cover_two));
        assert_eq!(BRANCH_EVALS.get(), 2, "should short-circuit after branch 2 finishes remaining");
        assert_eq!(own::segment::looks(), 0, "should not scan whole own column on 20-doc scope");

        // 3. Empty outer acc (missing shop): zero branches evaluated.
        let empty_outer = engine
            .mapper()
            .read_filter(serde_json::json!({
                "shop": 999_999,
                "any": [{ "n": { "min": 0 } }, { "tag": "even" }]
            }))
            .unwrap();
        BRANCH_EVALS.set(0);
        own::segment::reset_looks();
        let bm =
            materialize_bitmap(seg, build_filter_bitmap(seg, &empty_outer, true, &ticks), None);
        assert!(bm.is_empty());
        assert_eq!(BRANCH_EVALS.get(), 0, "should skip all branches when outer acc is empty");
        assert_eq!(own::segment::looks(), 0);

        // 4. Match-all branch (`FilterSpec::default()`) short-circuits remaining branches.
        let mut match_all_branch = FilterSpec { tenant_id: Some(1), ..FilterSpec::default() };
        match_all_branch.push_any_group(vec![
            FilterSpec::default(),
            engine.mapper().read_filter(serde_json::json!({ "n": { "min": 10 } })).unwrap(),
        ]);
        BRANCH_EVALS.set(0);
        let bm = materialize_bitmap(
            seg,
            build_filter_bitmap(seg, &match_all_branch, true, &ticks),
            None,
        );
        assert_eq!(bitmap_ext_ids(seg, &bm), expected_ids(&docs, &match_all_branch));
        assert_eq!(BRANCH_EVALS.get(), 1);

        drop((snap, engine));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unscoped_or_reuses_cached_flat_branches() {
        let dir = std::env::temp_dir().join(format!("talon_or_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema: crate::IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": {
                "id": "id",
                "shop": "customer",
                "title": "title",
                "n": "number",
                "tag": "filter"
            }
        }))
        .unwrap();
        let engine = crate::TalonEngine::create_empty(&dir, schema).unwrap();
        let raw_docs: Vec<serde_json::Value> = (0..1_000u64)
            .map(|i| {
                serde_json::json!({
                    "id": i + 1,
                    "shop": 1 + i / 200,
                    "title": "x",
                    "n": i % 50,
                    "tag": if i % 4 == 0 { "rare" } else { "common" }
                })
            })
            .collect();
        let docs = engine.mapper().docs_from_value(raw_docs.into()).unwrap();
        engine.upsert(docs.clone()).unwrap();
        engine.compact(1).unwrap();
        let snap = engine.snap.load_full();
        let seg = &snap.segments[0];
        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);

        let b_empty = engine.mapper().read_filter(serde_json::json!({ "n": 999 })).unwrap();
        let b_range = engine.mapper().read_filter(serde_json::json!({ "shop": 1 })).unwrap();
        let b_bitmap =
            engine.mapper().read_filter(serde_json::json!({ "n": { "min": 40 } })).unwrap();
        let b_excl =
            engine.mapper().read_filter(serde_json::json!({ "tag": { "not": "common" } })).unwrap();
        let b_all = engine.mapper().read_filter(serde_json::json!({ "n": { "min": 0 } })).unwrap();

        // Warm segment filter cache with all CachedFilter variants.
        assert!(matches!(resolve_filter_cached(seg, &b_empty, &ticks), Some(CachedFilter::Empty)));
        assert!(matches!(
            resolve_filter_cached(seg, &b_range, &ticks),
            Some(CachedFilter::Range(_, _))
        ));
        assert!(matches!(
            resolve_filter_cached(seg, &b_bitmap, &ticks),
            Some(CachedFilter::Bitmap(_))
        ));
        assert!(matches!(
            resolve_filter_cached(seg, &b_excl, &ticks),
            Some(CachedFilter::Exclude(_))
        ));
        assert!(matches!(
            resolve_filter_cached(seg, &b_all, &ticks),
            Some(CachedFilter::Range(0, 999))
        ));

        // Unscoped OR using cached Empty + Range + Bitmap + Exclude must match `matches_doc` with 0 scans.
        let mut or_cached = FilterSpec::default();
        or_cached.push_any_group(vec![b_empty.clone(), b_range.clone(), b_bitmap.clone(), b_excl]);
        own::segment::reset_looks();
        let bm = materialize_bitmap(seg, build_filter_bitmap(seg, &or_cached, true, &ticks), None);
        assert_eq!(bitmap_ext_ids(seg, &bm), expected_ids(&docs, &or_cached));
        assert_eq!(own::segment::looks(), 0, "cached branches should not rescan own columns");

        // Unscoped OR with full-segment cached Range short-circuits immediately.
        let mut or_full = FilterSpec::default();
        or_full.push_any_group(vec![b_all.clone(), b_bitmap]);
        BRANCH_EVALS.set(0);
        own::segment::reset_looks();
        let res = build_filter_bitmap(seg, &or_full, true, &ticks);
        assert!(res.is_none(), "full-segment cached Range should resolve as match-all");
        assert_eq!(BRANCH_EVALS.get(), 1);
        assert_eq!(own::segment::looks(), 0);

        // Warm only the second branch (full-segment Range), put an uncached own-field branch
        // first, and call `resolve_filter_cached` twice on the enclosing OR. The enclosing OR must
        // be cached as `Range(0, 999)` so the second call adds 0 branch evaluations and 0 scans.
        let b_uncached =
            engine.mapper().read_filter(serde_json::json!({ "n": { "min": 25 } })).unwrap();
        assert!(seg.get_cached_filter(&b_uncached).is_none());
        let mut or_second_warm = FilterSpec::default();
        or_second_warm.push_any_group(vec![b_uncached, b_all]);
        BRANCH_EVALS.set(0);
        own::segment::reset_looks();
        assert!(matches!(
            resolve_filter_cached(seg, &or_second_warm, &ticks),
            Some(CachedFilter::Range(0, 999))
        ));
        assert_eq!(BRANCH_EVALS.get(), 2);
        assert!(own::segment::looks() > 0);

        BRANCH_EVALS.set(0);
        own::segment::reset_looks();
        assert!(matches!(
            resolve_filter_cached(seg, &or_second_warm, &ticks),
            Some(CachedFilter::Range(0, 999))
        ));
        assert_eq!(
            BRANCH_EVALS.get(),
            0,
            "second resolve_filter_cached call must hit cache with zero branch evaluations"
        );
        assert_eq!(own::segment::looks(), 0);

        drop((snap, engine));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scoped_or_respects_expired_deadline() {
        let dir = std::env::temp_dir().join(format!("talon_or_deadline_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema: crate::IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "id": "id", "shop": "customer", "title": "title", "n": "number" }
        }))
        .unwrap();
        let engine = crate::TalonEngine::create_empty(&dir, schema).unwrap();
        let raw_docs: Vec<serde_json::Value> = (0..100u64)
            .map(|i| serde_json::json!({ "id": i + 1, "shop": 1, "title": "handbook", "n": i }))
            .collect();
        let docs = engine.mapper().docs_from_value(raw_docs.into()).unwrap();
        engine.upsert(docs).unwrap();
        engine.compact(1).unwrap();

        let deadline = crate::Deadline::after(1);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let body: crate::SearchBody = serde_json::from_value(serde_json::json!({
            "q": "handbook",
            "filter": {
                "shop": 1,
                "any": [{ "n": { "min": 10 } }, { "n": { "max": 5 } }]
            }
        }))
        .unwrap();
        let mut req = body.into_search_request(engine.mapper()).unwrap();
        req.deadline = Some(deadline);
        let err = engine.search(&req).unwrap_err();
        assert!(crate::is_search_timeout(&err), "expected timeout, got: {err}");

        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn l1_filter_cache_keeps_hot_filter_across_ephemeral_large_id_queries() {
        use crate::segment::build_segment_from_docs;
        use crate::{DocInput, IndexSchema};

        let dir = std::env::temp_dir().join(format!("talon_l1_cache_prot_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let docs: Vec<DocInput> = (1..=400u64)
            .map(|id| DocInput {
                id,
                tenant_id: ((id % 4) + 1) as u32,
                status: if id % 2 == 0 { "active".into() } else { "archived".into() },
                category: if id % 3 == 0 { "a".into() } else { "b".into() },
                year: 2020 + (id % 5) as u32,
                title: format!("doc {id}"),
                ..Default::default()
            })
            .collect();
        build_segment_from_docs(&docs, &dir, &IndexSchema::default(), 1).unwrap();
        let seg = MmapSegment::open(&dir).unwrap();
        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);

        // Prime a hot tenant + status filter and a small static ID filter (<= 64 IDs).
        let hot_filter =
            FilterSpec { tenant_id: Some(1), status: Some("active".into()), ..Default::default() };
        assert!(resolve_filter_cached(&seg, &hot_filter, &ticks).is_some());
        assert!(seg.get_cached_filter(&hot_filter).is_some());

        let mut small_id_filter = FilterSpec::default();
        small_id_filter.id_filter_mut().ids = Some(vec![2, 4, 6, 8, 10]);
        assert!(resolve_filter_cached(&seg, &small_id_filter, &ticks).is_some());
        assert!(seg.get_cached_filter(&small_id_filter).is_some());

        // Issue > 256 distinct large positive-ID, large exclude-ID, and nested `any` ID queries.
        for q in 0..300u64 {
            let ids: Vec<u64> = (1..=80u64).map(|k| ((k + q) % 400) + 1).collect();
            let mut f_inc = FilterSpec::default();
            f_inc.id_filter_mut().ids = Some(ids.clone());
            assert!(resolve_filter_cached(&seg, &f_inc, &ticks).is_some());
            assert!(seg.get_cached_filter(&f_inc).is_none());

            let mut f_exc = FilterSpec::default();
            f_exc.id_filter_mut().exclude_ids = Some(ids);
            assert!(resolve_filter_cached(&seg, &f_exc, &ticks).is_some());
            assert!(seg.get_cached_filter(&f_exc).is_none());

            let mut br1 = FilterSpec::default();
            br1.id_filter_mut().ids = Some((1..=40u64).map(|k| ((k + q) % 400) + 1).collect());
            let mut br2 = FilterSpec::default();
            br2.id_filter_mut().ids = Some((41..=80u64).map(|k| ((k + q) % 400) + 1).collect());
            let mut f_any = FilterSpec::default();
            f_any.push_any_group(vec![br1, br2]);
            assert!(resolve_filter_cached(&seg, &f_any, &ticks).is_some());
            assert!(seg.get_cached_filter(&f_any).is_none());
        }

        // Both the hot tenant/status filter and small static ID filter remain cached.
        assert!(
            seg.get_cached_filter(&hot_filter).is_some(),
            "hot tenant/status filter was evicted by ephemeral large-ids queries"
        );
        assert!(
            seg.get_cached_filter(&small_id_filter).is_some(),
            "small static id_filter was evicted by ephemeral large-ids queries"
        );

        drop(seg);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
