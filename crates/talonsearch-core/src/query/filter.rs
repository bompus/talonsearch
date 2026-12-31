use super::cursor::{push_top_k, PostingCursor, ScoredDoc, ScoredMeta, TopK};
use super::profile::count_doc_block;
use super::scorers::{ScoreWindow, SlotSet, GROUPED_READER_BATCH, WINDOW_LAST, WINDOW_STEPS};
use crate::checked::Checked;
use crate::clock::{in_pieces, Clock, Ticks, PIECE_STEPS};
use crate::codec::{decode_block_docs, for_each_run, BLOCK_LEN};
use crate::doc::{FacetCounts, FilterSpec, SortBy};
use crate::keyed::KeyedMap;
use crate::own::{self, OwnFilter};
use crate::segment::{CachedFilter, MmapSegment, RoaringMaps, SegmentTombstones};
use bitpacking::{BitPacker, BitPacker4x};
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

/// The documents that a filter allows, or `None` for all (cached per segment in
/// `resolve_filter_cached`).
fn build_filter_bitmap<'a>(
    seg: &'a MmapSegment,
    filter: &FilterSpec,
    ticks: &Ticks<'_>,
) -> Option<Cow<'a, RoaringBitmap>> {
    let built_in = build_built_in_bitmap(seg, filter, ticks);
    let acc = if filter.own.is_empty() {
        built_in
    } else {
        Some(Cow::Owned(own::segment::narrow(
            seg,
            &filter.own,
            built_in.map(Cow::into_owned),
            ticks,
        )))
    };
    if let Some(ref groups) = filter.any {
        if !groups.is_empty() {
            return narrow_any_groups(seg, acc, groups, ticks);
        }
    }
    acc
}

#[inline(never)]
fn narrow_any_groups<'a>(
    seg: &'a MmapSegment,
    mut acc: Option<Cow<'a, RoaringBitmap>>,
    groups: &[Vec<FilterSpec>],
    ticks: &Ticks<'_>,
) -> Option<Cow<'a, RoaringBitmap>> {
    if acc.as_ref().is_some_and(|bm| bm.is_empty()) {
        return acc;
    }
    for group in groups {
        let mut group_bm = RoaringBitmap::new();
        let mut matches_all = false;
        for branch in group {
            ticks.tick(1);
            match build_filter_bitmap(seg, branch, ticks) {
                None => {
                    matches_all = true;
                    break;
                }
                Some(bm) => {
                    group_bm |= bm.as_ref();
                }
            }
        }
        if matches_all {
            continue;
        }
        acc = match acc {
            None => Some(Cow::Owned(group_bm)),
            Some(existing) => {
                let mut narrowed = existing.into_owned();
                narrowed &= &group_bm;
                Some(Cow::Owned(narrowed))
            }
        };
        if acc.as_ref().is_some_and(|bm| bm.is_empty()) {
            return acc;
        }
    }
    acc
}

#[inline(never)]
fn id_inclusion_bitmap(seg: &MmapSegment, ids: &[u64], ticks: &Ticks<'_>) -> RoaringBitmap {
    let mut u = RoaringBitmap::new();
    for &ext_id in ids {
        ticks.tick(1);
        if let Some(doc) = seg.find_internal_id_by_ext_id(ext_id) {
            u.insert(doc);
        }
    }
    u
}

#[inline(never)]
fn remove_excluded_ids(
    seg: &MmapSegment,
    ex_ids: &[u64],
    acc: &mut RoaringBitmap,
    ticks: &Ticks<'_>,
) {
    for &ext_id in ex_ids {
        ticks.tick(1);
        if let Some(doc) = seg.find_internal_id_by_ext_id(ext_id) {
            acc.remove(doc);
        }
    }
}

#[inline(never)]
fn insert_excluded_ids(
    seg: &MmapSegment,
    ex_ids: &[u64],
    excl: &mut RoaringBitmap,
    ticks: &Ticks<'_>,
) {
    for &ext_id in ex_ids {
        ticks.tick(1);
        if let Some(doc) = seg.find_internal_id_by_ext_id(ext_id) {
            excl.insert(doc);
        }
    }
}

/// Smallest-bitmap-first intersection of all conditions but those on own fields.
fn build_built_in_bitmap<'a>(
    seg: &'a MmapSegment,
    filter: &FilterSpec,
    ticks: &Ticks<'_>,
) -> Option<Cow<'a, RoaringBitmap>> {
    if filter.has_only_own_local() {
        return None;
    }
    let mut borrowed: Vec<&'a RoaringBitmap> = Vec::with_capacity(4);
    let mut owned_conjuncts: Vec<RoaringBitmap> = Vec::new();
    if let Some(ids) = filter.id_filter.as_deref().and_then(|idf| idf.ids.as_ref()) {
        let u = id_inclusion_bitmap(seg, ids, ticks);
        if u.is_empty() {
            return Some(Cow::Owned(u));
        }
        owned_conjuncts.push(u);
    }
    let rm = filter.needs_roaring().then(|| seg.roaring());
    if let Some(rm) = rm {
        if let Some(t) = filter.tenant_id {
            match rm.tenants.get(&t) {
                Some(bm) => borrowed.push(bm),
                None => return Some(Cow::Owned(RoaringBitmap::new())),
            }
        }
        if let Some(ref ts) = filter.tenant_ids {
            let mut u = RoaringBitmap::new();
            for &t in ts {
                ticks.tick(1);
                if let Some(bm) = rm.tenants.get(&t) {
                    u |= bm;
                }
            }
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
            let mut u = RoaringBitmap::new();
            for s in ss {
                ticks.tick(1);
                if let Some(bm) = rm.statuses.get(s) {
                    u |= bm;
                }
            }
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
            let mut u = RoaringBitmap::new();
            for c in cs {
                ticks.tick(1);
                if let Some(bm) = rm.categories.get(c) {
                    u |= bm;
                }
            }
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

    if !has_year && !has_exclusions && owned_conjuncts.is_empty() && borrowed.len() == 1 {
        return Some(Cow::Borrowed(borrowed[0]));
    }

    let mut acc = if !borrowed.is_empty() || !owned_conjuncts.is_empty() {
        crate::sort::unstable_by(&mut borrowed, |a, b| a.len().cmp(&b.len()));
        crate::sort::unstable_by(&mut owned_conjuncts, |a, b| a.len().cmp(&b.len()));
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
        if let Some(rm) = rm {
            for (&y, bm) in &rm.years {
                ticks.tick(1);
                if y >= ymin && y <= ymax {
                    a |= bm;
                }
            }
        }
        has_year = false;
        a
    } else if has_exclusions {
        doc_range(0..seg.meta.doc_count)
    } else {
        return None;
    };

    if has_year {
        if let Some(rm) = rm {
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
                acc.clear();
            } else if exc_cnt <= inc_cnt {
                for (&y, bm) in &rm.years {
                    ticks.tick(1);
                    if y < ymin || y > ymax {
                        acc -= bm;
                    }
                }
            } else {
                let mut filtered = RoaringBitmap::new();
                for (&y, bm) in &rm.years {
                    ticks.tick(1);
                    if y >= ymin && y <= ymax {
                        filtered |= &acc & bm;
                    }
                }
                acc = filtered;
            }
        }
    }
    if let Some(rm) = rm {
        if let Some(ref ex_s) = filter.exclude_statuses {
            for s in ex_s {
                ticks.tick(1);
                if let Some(bm) = rm.statuses.get(s) {
                    acc -= bm;
                }
            }
        }
        if let Some(ref ex_c) = filter.exclude_categories {
            for c in ex_c {
                ticks.tick(1);
                if let Some(bm) = rm.categories.get(c) {
                    acc -= bm;
                }
            }
        }
    }
    if let Some(ex_ids) = filter.id_filter.as_deref().and_then(|idf| idf.exclude_ids.as_ref()) {
        remove_excluded_ids(seg, ex_ids, &mut acc, ticks);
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
        insert_excluded_ids(seg, ex_ids, &mut excl, ticks);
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
    if let Some(hit) = seg.get_cached_filter(filter) {
        return Some(hit);
    }
    if let Some(excl) = build_pure_exclusion_bitmap(seg, filter, ticks) {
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
    let bm = build_filter_bitmap(seg, filter, ticks)?;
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
    if ascending {
        // Max-heap holding the `limit` smallest `(ext_id, internal_doc)` pairs.
        let mut heap: BinaryHeap<(u64, u32)> =
            BinaryHeap::with_capacity(limit.saturating_add(1).min(4_096));
        for docs in pieces {
            ticks.tick(PIECE_STEPS);
            for d in docs {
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
}
