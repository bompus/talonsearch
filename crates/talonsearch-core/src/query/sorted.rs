//! Hits in the order of own fields.
//!
//! 1. A search without scores finds the matches needed for the page (`rank`).
//! 2. Each segment and the documents in memory give their first ones, one more than the page reaches.
//! 3. These are merged by their values, and equal ones by ID if the order has it or the search is for
//!    all documents, then by index.
//! 4. Else equal ones come by relevance. Then a search with scores looks
//!    at the documents that are equal to another on the page, and at no others.
//! 5. The values are read for the hits on the page.

use super::cursor::InternalHit;
use super::group::{Collapsed, Collapser};
use super::plan::has_score;
use super::{Matched, Part};
use crate::clock::{group_cap_error, Ticks, MOST_GROUP_CANDIDATES};
use crate::doc::{GroupBy, SearchRequest, SortBy};
use crate::mapping::MAX_JS_INTEGER;
use crate::memtable::{L0Exclude, L0Memtable};
use crate::own::order::{values_in, Leading, Order, SegmentOrder, SortValue, TableOrder};
use crate::own::tally::Found;
use crate::own::{text_value, to_value, Few, OwnSort, SortBy as By};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BinaryHeap;

const MEMORY: usize = usize::MAX;
/// Below this many documents, waking other threads takes longer.
const PARALLEL_DOCS: u64 = 200_000;

/// The only documents that a search looks at.
#[derive(Default)]
pub(crate) struct Only {
    /// For each segment.
    pub(super) segments: Vec<RoaringBitmap>,
    /// The slots in memory.
    slots: FxHashSet<u32>,
}

impl Only {
    pub(super) const fn in_memory(&self) -> L0Exclude<'_> {
        L0Exclude::AllBut(&self.slots)
    }

    /// Total number of candidate documents allowed by this `Only` subset.
    pub(super) fn len(&self) -> usize {
        self.segments
            .iter()
            .map(|bm| bm.len() as usize)
            .fold(self.slots.len(), usize::saturating_add)
    }
}

/// A hit with the values that it is sorted by, and the number of its index.
pub(super) struct SortedHit {
    pub(super) index: usize,
    pub(super) hit: InternalHit,
    /// Equal hits have the same number.
    group: usize,
    /// Read last, once the hit is on the page for sure.
    values: Vec<SortValue>,
}

impl SortedHit {
    /// The values as the answer gives them, in a form that `after` takes from every client.
    pub(super) fn answer(&self, sorts: &[OwnSort], id: &Value, has_several: bool) -> Vec<Value> {
        let mut values = self.values.iter();
        let one = |sort: &OwnSort| match (&sort.by, values.next()) {
            (By::Id, _) => for_javascript(id.clone()),
            (By::Field(_, kind), Some(SortValue::Number(number))) => {
                for_javascript(to_value(*kind, *number))
            }
            (_, Some(SortValue::Text(_, text))) => text_value(text),
            _ => Value::Null,
        };
        let index = has_several.then(|| Value::from(self.index));
        sorts.iter().map(one).chain(index).collect()
    }
}

/// A number that JavaScript would round as a text.
fn for_javascript(value: Value) -> Value {
    if value.as_f64().is_some_and(|number| number.abs() > MAX_JS_INTEGER as f64) {
        return Value::String(value.to_string());
    }
    value
}

/// Runs a search by relevance in all indexes, each with its own `Only`, and gives the first hits.
pub(super) type ByRelevance<'a> = dyn Fn(&[Only], usize) -> Vec<(usize, InternalHit)> + 'a;

const fn hit(ext_id: u64, seg_idx: usize, internal_doc: u32) -> InternalHit {
    InternalHit { ext_id, score: 1.0, seg_idx, internal_doc, body_pos: None, sort_year: 0 }
}

fn order_of(req: &SearchRequest) -> Order<'_> {
    let has_scores = has_score(&req.query);
    Order { sorts: &req.sort, after: &req.after, index: 0, has_scores }
}

/// A dense word may fill the page in the first few blocks of a numeric order.
/// Keep the boundary ties too, so the ordinary sort can break them by relevance or ID.
pub(super) fn leading_word(
    req: &SearchRequest,
    sorted_end: Option<usize>,
    seg: &crate::segment::MmapSegment,
    word: super::ScoredMeta,
    range: Option<(u32, u32)>,
    tombstones: &crate::segment::SegmentTombstones,
    ticks: &Ticks<'_>,
) -> Option<(RoaringBitmap, u64)> {
    let count = sorted_end?.checked_add(1)?;
    if count > 32 || u64::from(word.meta.df) * 256 < count as u64 * u64::from(seg.meta.doc_count) {
        return None;
    }
    // Disk order starts over at each customer. A boundary block can also
    // contain a neighbour's documents, so clip the postings walk as well.
    let (first, end) = match range {
        Some((lo, hi)) => (lo, hi + 1),
        None if seg.roaring().tenants.len() <= 1 => (0, seg.meta.doc_count),
        None => return None,
    };
    let blocks = match order_of(req).leading(seg, first..end, ticks)? {
        Leading::Blocks(blocks) => blocks,
        Leading::Sets(column, descending) => {
            // Reading a short or tightly packed list costs less than probing several values.
            if range.is_some()
                || !tombstones.is_empty()
                || word.meta.df < 1024
                || word.meta.postings_len() < 1024
            {
                return None;
            }
            let bp = <bitpacking::BitPacker4x as bitpacking::BitPacker>::new();
            let set = column.first_set(descending, |set| {
                let mut cursor = super::PostingCursor::new(&seg.postings, word);
                let mut runs = set.iter();
                while let Some(run) = runs.next_range() {
                    if cursor.advance_to(bp, *run.start()) <= *run.end() {
                        return true;
                    }
                }
                false
            })?;
            if set.max()? >= seg.meta.doc_count || set.len() < count as u64 {
                return None;
            }
            // Collect every tie before applying secondary keys and relevance.
            let mut docs = super::filter::DocCollector::new(seg, u64::from(word.meta.df));
            let mut runs = set.iter();
            while let Some(run) = runs.next_range() {
                docs.insert_term(&seg.postings, bp, word, None, run.into_inner(), ticks);
            }
            let docs = docs.into_bitmap();
            return (docs.len() >= count as u64).then_some((docs, u64::from(word.meta.df)));
        }
    };
    let mut cursor = super::PostingCursor::new(&seg.postings, word);
    let bp = <bitpacking::BitPacker4x as bitpacking::BitPacker>::new();
    let mut docs = RoaringBitmap::new();
    let mut ahead = 0;
    for (block, beats_rest) in blocks {
        let start = (block * crate::column::BLOCK) as u32;
        let stop = start.saturating_add(crate::column::BLOCK as u32).min(end);
        let mut doc = cursor.advance_to(bp, start.max(first));
        while doc < stop {
            if !tombstones.contains(doc) {
                docs.insert(doc);
                ahead += usize::from(beats_rest);
            }
            doc = cursor.next_doc(bp);
        }
    }
    if ahead < count {
        return None;
    }
    let allowed = req.filter.tenant_id.and_then(|id| seg.roaring().tenants.get(&id));
    let total = if range.is_some() {
        super::CustomerRange { seg, first, end }.df(word.tid, word.meta)
    } else {
        word.meta.df
    };
    let live = super::scorers::live_word_count(
        seg,
        &seg.postings,
        word,
        allowed,
        tombstones,
        u64::from(total),
        ticks,
    );
    Some((docs, live))
}

/// The hits from `offset` on, `limit` at most, of all documents in `found`, which has those of each index.
/// They have no values until `read_values`.
pub(super) fn page(
    parts: &[Part<'_>],
    found: &[Matched],
    req: &SearchRequest,
    offset: usize,
    limit: usize,
    by_relevance: &ByRelevance<'_>,
) -> Vec<SortedHit> {
    let order = order_of(req);
    let end = offset.saturating_add(limit);
    // One more says whether the last ones of the page are equal to some after it.
    let mut hits = first(parts, found, order, end.saturating_add(1));
    if order.by_id().is_none() {
        order_equal_ones(&mut hits, parts, found, order, offset..end, by_relevance);
    }
    hits.truncate(end);
    hits.drain(..offset.min(hits.len()));
    if req.explain && order.has_scores {
        let mut hits: Vec<_> =
            hits.iter_mut().map(|sorted| (sorted.index, &mut sorted.hit)).collect();
        read_scores(parts, &mut hits, by_relevance);
    }
    hits
}

/// Streams all matched hits in `req.sort` order directly into `group_by` collapsing, batching
/// equal-sort-key tie chunks so relevance tie-breaking runs in one pass per batch rather than once
/// per tie, and refusing queries exceeding `MOST_GROUP_CANDIDATES` before allocating sort buffers.
pub(super) fn collapse_in_order(
    parts: &[Part<'_>],
    found: &[Matched],
    req: &SearchRequest,
    group_by: &GroupBy,
    offset: usize,
    limit: usize,
    by_relevance: &ByRelevance<'_>,
) -> std::io::Result<Collapsed> {
    const TIE_BATCH: usize = 65_536;
    let Some(clock) = parts.first().map(|part| part.clock) else {
        return Ok(Collapsed { hits: Vec::new(), total_groups: 0 });
    };
    let total: u64 = found
        .iter()
        .map(|m| m.segments.iter().map(|(_, bm)| bm.len()).sum::<u64>() + m.slots.len() as u64)
        .sum();
    if total == 0 {
        return Ok(Collapsed { hits: Vec::new(), total_groups: 0 });
    }
    if total > MOST_GROUP_CANDIDATES as u64 {
        return Err(group_cap_error(MOST_GROUP_CANDIDATES));
    }
    let order = order_of(req);
    let mut lists = build_lists(parts, found, order, total as usize);
    let mut heads: BinaryHeap<Head<'_>> =
        lists.iter_mut().enumerate().filter_map(|(at, list)| pop_head(order, at, list)).collect();
    let ticks = Ticks::new(clock);
    let mut collapser = Collapser::new(parts, group_by, offset, limit);
    if order.by_id().is_some() {
        while let Some(mut next) = heads.peek_mut() {
            ticks.tick(1);
            let list = next.list;
            let Head { index, hit, .. } = match pop_head(order, list, &mut lists[list]) {
                Some(after) => std::mem::replace(&mut *next, after),
                None => std::collections::binary_heap::PeekMut::pop(next),
            };
            collapser.push(index, hit)?;
        }
        return Ok(collapser.finish());
    }
    let mut pending: Vec<(usize, InternalHit)> = Vec::new();
    let mut tie_ranges: Vec<std::ops::Range<usize>> = Vec::new();
    let mut cur_start = 0usize;
    let mut cur_values: Vec<SortValue> = Vec::new();
    let flush_batch = |pending: &mut Vec<(usize, InternalHit)>,
                       tie_ranges: &mut Vec<std::ops::Range<usize>>,
                       collapser: &mut Collapser<'_>|
     -> std::io::Result<()> {
        if !tie_ranges.is_empty() {
            order_tie_batches(pending, tie_ranges, parts, by_relevance, &ticks);
        }
        for (index, hit) in pending.drain(..) {
            collapser.push(index, hit)?;
        }
        tie_ranges.clear();
        Ok(())
    };
    while let Some(mut next) = heads.peek_mut() {
        ticks.tick(1);
        let list = next.list;
        let Head { index, hit, values, .. } = match pop_head(order, list, &mut lists[list]) {
            Some(after) => std::mem::replace(&mut *next, after),
            None => std::collections::binary_heap::PeekMut::pop(next),
        };
        if !pending.is_empty() && compare(order, &cur_values, &values).is_ne() {
            let run_len = pending.len() - cur_start;
            if run_len > 1 {
                tie_ranges.push(cur_start..pending.len());
            } else if tie_ranges.is_empty() {
                // Fast path for unique sort keys with no prior ties: stream straight to collapser.
                for (pi, ph) in pending.drain(..) {
                    collapser.push(pi, ph)?;
                }
            }
            if pending.len() >= TIE_BATCH {
                flush_batch(&mut pending, &mut tie_ranges, &mut collapser)?;
            }
            cur_start = pending.len();
            cur_values = values;
        } else if pending.is_empty() {
            cur_start = 0;
            cur_values = values;
        }
        pending.push((index, hit));
    }
    if !pending.is_empty() {
        if pending.len() - cur_start > 1 {
            tie_ranges.push(cur_start..pending.len());
        }
        flush_batch(&mut pending, &mut tie_ranges, &mut collapser)?;
    }
    Ok(collapser.finish())
}

/// Gives hits of any order their scores, by a search that looks at no other documents.
pub(super) fn read_scores(
    parts: &[Part<'_>],
    hits: &mut [(usize, &mut InternalHit)],
    by_relevance: &ByRelevance<'_>,
) {
    let scored = by_relevance(&only(parts, hits.iter().map(|(at, hit)| (*at, &**hit))), hits.len());
    let scores: FxHashMap<_, _> =
        scored.iter().map(|(index, hit)| (place(*index, hit), hit.score)).collect();
    for (index, hit) in hits {
        hit.score = scores.get(&place(*index, hit)).copied().unwrap_or(hit.score);
    }
}

/// The first documents of one segment or of one table in memory. They are few numbers, and their texts are
/// read once it is their turn.
enum List<'a> {
    #[cfg(not(target_family = "wasm"))]
    Segment(SegmentOrder<'a>, usize, std::vec::IntoIter<u32>),
    /// The slots. No list keeps the lock of its memory, because a search that waits for a second one while it
    /// has the first can stop two writers and itself for ever.
    Memory(&'a L0Memtable, Order<'a>, std::vec::IntoIter<u32>),
}

impl List<'_> {
    fn next(&mut self) -> Option<(InternalHit, Vec<SortValue>)> {
        match self {
            #[cfg(not(target_family = "wasm"))]
            Self::Segment(in_order, at, docs) => {
                let doc = docs.next()?;
                Some((hit(in_order.seg.external_id(doc), *at, doc), in_order.values(doc)))
            }
            Self::Memory(l0, order, slots) => {
                let slot = slots.next()?;
                let tables = l0.read();
                let (part, place) = tables.at(slot)?;
                let id = part.docs[place].doc.id;
                Some((hit(id, MEMORY, slot), values_in(&part.own, *order, place as u32)))
            }
        }
    }
}

/// The next hit of a list. The first in the order is the greatest, as a heap gives that one.
struct Head<'a> {
    order: Order<'a>,
    list: usize,
    index: usize,
    hit: InternalHit,
    values: Vec<SortValue>,
}

impl Ord for Head<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        let by_id = match self.order.by_id() {
            None => Ordering::Equal,
            Some(false) => self.hit.ext_id.cmp(&other.hit.ext_id),
            Some(true) => other.hit.ext_id.cmp(&self.hit.ext_id),
        };
        let by_values = compare(self.order, &self.values, &other.values);
        by_values
            .then(by_id)
            .then((self.index, self.list).cmp(&(other.index, other.list)))
            .reverse()
    }
}

impl PartialOrd for Head<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Head<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Head<'_> {}

fn pop_head<'a>(
    order: Order<'a>,
    list: usize,
    (index, hits): &mut (usize, List<'a>),
) -> Option<Head<'a>> {
    hits.next().map(|(hit, values)| Head { order, list, index: *index, hit, values })
}

fn build_lists<'a>(
    parts: &'a [Part<'a>],
    found: &[Matched],
    order: Order<'a>,
    count: usize,
) -> Vec<(usize, List<'a>)> {
    let Some(clock) = parts.first().map(|part| part.clock) else { return Vec::new() };
    #[cfg(target_family = "wasm")]
    let mut lists: Vec<(usize, List<'_>)> = Vec::new();
    #[cfg(not(target_family = "wasm"))]
    let mut lists: Vec<(usize, List<'_>)> = {
        let of_segment = |(index, at, docs): (usize, usize, &RoaringBitmap)| {
            let seg = &parts[index].segments[at];
            let in_order = SegmentOrder::new(seg, Order { index, ..order }, clock)?;
            let found = Found::new(Cow::Borrowed(docs), seg.meta.doc_count);
            let first = in_order.first(&found, count.min(docs.len() as usize)).into_iter();
            Some((index, List::Segment(in_order, at, first)))
        };
        let segments: Vec<_> = found
            .iter()
            .enumerate()
            .flat_map(|(index, m)| m.segments.iter().map(move |(at, docs)| (index, *at, docs)))
            .filter(|(.., docs)| !docs.is_empty())
            .collect();
        let docs: u64 = segments.iter().map(|(.., docs)| docs.len()).sum();
        if docs < PARALLEL_DOCS {
            segments.into_iter().filter_map(of_segment).collect()
        } else {
            let of_segment = |segment| clock.thread(|| of_segment(segment));
            segments.into_par_iter().filter_map(of_segment).collect()
        }
    };
    let after = order.values_after();
    for (index, (part, matched)) in parts.iter().zip(found).enumerate() {
        if matched.slots.is_empty() {
            continue;
        }
        let order = Order { index, ..order };
        let ticks = Ticks::new(clock);
        for (table, places) in part.l0.read().places_of(&matched.slots) {
            let id = |place: u32| table.docs[place as usize].doc.id;
            let in_order = TableOrder::new(&table.own, order, &after, &ticks);
            let mut first = in_order.first(&places, count, id);
            for place in &mut first {
                *place += table.base;
            }
            lists.push((index, List::Memory(part.l0, order, first.into_iter())));
        }
    }
    lists
}

/// The first `count` hits. Only the last has values.
fn first(parts: &[Part<'_>], found: &[Matched], order: Order<'_>, count: usize) -> Vec<SortedHit> {
    let Some(clock) = parts.first().map(|part| part.clock) else { return Vec::new() };
    let mut lists = build_lists(parts, found, order, count);
    let mut heads: BinaryHeap<Head<'_>> =
        lists.iter_mut().enumerate().filter_map(|(at, list)| pop_head(order, at, list)).collect();
    let mut out: Vec<SortedHit> = Vec::new();
    let ticks = Ticks::new(clock);
    while out.len() < count {
        ticks.tick(1);
        let Some(mut next) = heads.peek_mut() else { break };
        let list = next.list;
        let Head { index, hit, values, .. } = match pop_head(order, list, &mut lists[list]) {
            Some(after) => std::mem::replace(&mut *next, after),
            None => std::collections::binary_heap::PeekMut::pop(next),
        };
        let group = out.last_mut().map_or(0, |last| {
            let is_equal = compare(order, &last.values, &values).is_eq();
            last.values = Vec::new();
            last.group + usize::from(!is_equal)
        });
        out.push(SortedHit { index, hit, group, values });
    }
    out
}

fn compare(order: Order<'_>, a: &[SortValue], b: &[SortValue]) -> Ordering {
    let pairs = a.iter().zip(b).zip(order.sorts);
    let orders = pairs.map(|((a, b), sort)| a.order(b, sort.descending));
    orders.into_iter().find(|order| order.is_ne()).unwrap_or(Ordering::Equal)
}

/// What tells a hit from all others.
const fn place(index: usize, hit: &InternalHit) -> (usize, usize, u32) {
    (index, hit.seg_idx, hit.internal_doc)
}

/// Applies the permutation `order[dst].1 = src` in place in O(N) time and swaps, ticking `ticks`.
fn apply_permutation<T>(slice: &mut [T], order: &mut [(u64, u64)], ticks: &Ticks<'_>) {
    const DONE: u64 = u64::MAX;
    for start in 0..slice.len() {
        ticks.tick(1);
        let first = order[start].1;
        if first == DONE || first as usize == start {
            order[start].1 = DONE;
            continue;
        }
        let mut cur = start;
        loop {
            ticks.tick(1);
            let next = order[cur].1 as usize;
            order[cur].1 = DONE;
            if next == start {
                break;
            }
            slice.swap(cur, next);
            cur = next;
        }
    }
}

/// Orders all equal-sort-key tie ranges inside `pending` by relevance in a single `by_relevance`
/// pass, then reorders each tied slice in place in O(N log N) time with clock ticks.
fn order_tie_batches(
    pending: &mut [(usize, InternalHit)],
    tie_ranges: &[std::ops::Range<usize>],
    parts: &[Part<'_>],
    by_relevance: &ByRelevance<'_>,
    ticks: &Ticks<'_>,
) {
    let count: usize = tie_ranges.iter().map(std::ops::Range::len).sum();
    let wanted =
        tie_ranges.iter().flat_map(|r| &pending[r.clone()]).map(|(index, hit)| (*index, hit));
    let ranked: FxHashMap<(usize, usize, u32), usize> = by_relevance(&only(parts, wanted), count)
        .iter()
        .enumerate()
        .map(|(at, (index, hit))| (place(*index, hit), at))
        .collect();
    for range in tie_ranges {
        let same = &mut pending[range.clone()];
        let mut order: Vec<(u64, u64)> = same
            .iter()
            .map(|(index, hit)| ranked.get(&place(*index, hit)).map_or(0, |&at| at as u64 + 1))
            .zip(0..)
            .collect();
        ticks.sort(&mut order, Ord::cmp);
        apply_permutation(same, &mut order, ticks);
    }
}

/// Puts hits with the same values in the order of relevance, as far as the page shows them.
fn order_equal_ones(
    hits: &mut Vec<SortedHit>,
    parts: &[Part<'_>],
    found: &[Matched],
    order: Order<'_>,
    page: std::ops::Range<usize>,
    by_relevance: &ByRelevance<'_>,
) {
    let Some(clock) = parts.first().map(|part| part.clock) else { return };
    let ticks = Ticks::new(clock);
    let mut groups = Vec::new();
    let mut start = 0;
    for same in hits.chunk_by(|a, b| a.group == b.group) {
        let group = start..start + same.len();
        start = group.end;
        if same.len() > 1 && group.end > page.start && group.start < page.end {
            groups.push(group);
        }
    }
    // More documents than were asked for can be equal to the last one.
    let last = groups.pop_if(|group| group.end == hits.len() && hits.len() > page.end);
    if !groups.is_empty() {
        let wanted = groups.iter().flat_map(|group| &hits[group.clone()]);
        let wanted = wanted.map(|sorted| (sorted.index, &sorted.hit));
        let count = groups.iter().map(std::ops::Range::len).sum();
        // The place of each in the order of relevance.
        let ranked: FxHashMap<(usize, usize, u32), usize> =
            by_relevance(&only(parts, wanted), count)
                .iter()
                .enumerate()
                .map(|(at, (index, hit))| (place(*index, hit), at))
                .collect();
        for group in groups {
            let same = &mut hits[group];
            let rank = |hit: &SortedHit| ranked.get(&place(hit.index, &hit.hit));
            let mut order: Vec<(u64, u64)> =
                same.iter().map(|hit| rank(hit).map_or(0, |&at| at as u64 + 1)).zip(0..).collect();
            ticks.sort(&mut order, Ord::cmp);
            apply_permutation(same, &mut order, &ticks);
        }
    }
    if let Some(last) = last {
        let Some(SortedHit { group, values, .. }) = hits.pop() else { return };
        let mut only = only_none(parts);
        for (index, ((part, matched), only)) in parts.iter().zip(found).zip(&mut only).enumerate() {
            let order = Order { index, ..order };
            #[cfg(not(target_family = "wasm"))]
            for (at, docs) in &matched.segments {
                if let Some(in_order) = SegmentOrder::new(&part.segments[*at], order, part.clock) {
                    only.segments[*at] = in_order.equal(&values, docs);
                }
            }
            only.slots.extend(part.l0.equal_in_order(&matched.slots, order, &values, part.clock));
        }
        hits.truncate(last.start);
        let best = by_relevance(&only, page.end - last.start).into_iter();
        // Equal ones can still differ in their capitals, so each has its own values.
        hits.extend(best.map(|(index, found)| {
            let hit = hit(found.ext_id, found.seg_idx, found.internal_doc);
            SortedHit { index, hit, group, values: Vec::new() }
        }));
    }
}

/// Reads the values of a hit if it has none yet.
pub(super) fn read_values(last: &mut SortedHit, part: &Part<'_>, req: &SearchRequest) {
    if !last.values.is_empty() {
        return;
    }
    let (order, doc) = (order_of(req), last.hit.internal_doc);
    #[cfg(target_family = "wasm")]
    let read = {
        let tables = part.l0.read();
        let found = tables.at(doc);
        found.map(|(table, place)| values_in(&table.own, order, place as u32))
    };
    #[cfg(not(target_family = "wasm"))]
    let read = if let Some(seg) = part.segments.get(last.hit.seg_idx) {
        SegmentOrder::new(seg, order, part.clock).map(|own| own.values(doc))
    } else {
        let tables = part.l0.read();
        let found = tables.at(doc);
        found.map(|(table, place)| values_in(&table.own, order, place as u32))
    };
    last.values = read.unwrap_or_default();
}

/// The documents of some hits and no others.
fn only<'a>(
    parts: &[Part<'_>],
    hits: impl IntoIterator<Item = (usize, &'a InternalHit)>,
) -> Vec<Only> {
    let mut only = only_none(parts);
    for (index, hit) in hits {
        if hit.seg_idx == MEMORY {
            only[index].slots.insert(hit.internal_doc);
        } else {
            only[index].segments[hit.seg_idx].insert(hit.internal_doc);
        }
    }
    only
}

/// For each index, no document at all.
fn only_none(parts: &[Part<'_>]) -> Vec<Only> {
    let none = |part: &Part<'_>| Only {
        segments: vec![RoaringBitmap::new(); part.segments.len()],
        slots: FxHashSet::default(),
    };
    parts.iter().map(none).collect()
}

/// The search that finds the documents to sort.
pub(super) fn unsorted(req: &SearchRequest) -> Cow<'_, SearchRequest> {
    if req.sort.is_empty() {
        return Cow::Borrowed(req);
    }
    Cow::Owned(SearchRequest { sort_by: SortBy::IdAsc, ..req.clone() })
}

/// The search for the relevance of some of them.
pub(super) fn scored(req: &SearchRequest) -> SearchRequest {
    SearchRequest {
        sort_by: SortBy::Relevance,
        sort: Few::NONE,
        after: Few::NONE,
        group_by: None,
        facets: Few::NONE,
        need_facets: false,
        need_exact_total: false,
        explain: false,
        ..req.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checked::whole;
    use crate::clock::{is_search_timeout, Clock, Deadline};

    #[test]
    fn apply_permutation_large_rotation_is_linear_and_exact() {
        let n = 50_000usize;
        let mut items: Vec<usize> = (0..n).collect();
        // Promote the last element to first (the worst-case O(N^2) pattern for naive swapping).
        let mut order: Vec<(u64, u64)> = (0..n)
            .map(|i| {
                let rank = if i == n - 1 { 0 } else { (i + 1) as u64 };
                (rank, i as u64)
            })
            .collect();
        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);
        ticks.sort(&mut order, Ord::cmp);
        apply_permutation(&mut items, &mut order, &ticks);
        assert_eq!(items[0], n - 1);
        for (i, &v) in items.iter().enumerate().skip(1) {
            assert_eq!(v, i - 1);
        }
    }

    #[test]
    fn apply_permutation_honors_deadline() {
        let n = 10_000usize;
        let mut items: Vec<usize> = (0..n).collect();
        let mut order: Vec<(u64, u64)> = (0..n).map(|i| ((n - 1 - i) as u64, i as u64)).collect();
        let (deadline, _) = Deadline::at_look(1);
        let clock = Clock::new(None, Some(&deadline));
        let err = whole(|| {
            let ticks = Ticks::new(&clock);
            apply_permutation(&mut items, &mut order, &ticks);
            Ok(())
        })
        .unwrap_err();
        assert!(is_search_timeout(&err), "{err}");
    }
}
