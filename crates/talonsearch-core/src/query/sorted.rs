//! Hits in the order of own fields.
//!
//! 1. A search without scores finds all documents (`rank`).
//! 2. Each segment and the documents in memory give their first ones, one more than the page reaches.
//! 3. These are merged by their values, and equal ones by ID if the order has it or the search is for
//!    all documents.
//! 4. Else equal ones come by relevance. Then a search with scores looks
//!    at the documents that are equal to another on the page, and at no others.

use super::cursor::InternalHit;
use super::plan::has_score;
use super::{Matched, Part};
use crate::doc::{SearchRequest, SortBy};
use crate::own::order::{Order, SegmentOrder, SortValue};
use crate::own::tally::Found;
use crate::own::{to_value, Few, OwnSort, SortBy as By};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::FxHashSet;
use serde_json::Value;
use std::borrow::Cow;
use std::cmp::Ordering;

const MEMORY: usize = usize::MAX;
/// Below this many documents, waking other threads takes longer.
const PARALLEL_DOCS: u64 = 200_000;

/// The only documents that a search looks at.
#[derive(Default)]
pub(super) struct Only {
    /// For each segment.
    pub(super) segments: Vec<RoaringBitmap>,
    /// The slots in memory that it leaves out, which are all others that were found.
    pub(super) not_slots: FxHashSet<u32>,
}

/// A hit with the values that it is sorted by, and the number of its index.
pub(super) struct SortedHit {
    pub(super) index: usize,
    pub(super) hit: InternalHit,
    values: Vec<SortValue>,
}

impl SortedHit {
    /// The values as the answer gives them.
    pub(super) fn answer(&self, sorts: &[OwnSort], id: &Value) -> Vec<Value> {
        let mut values = self.values.iter();
        let one = |sort: &OwnSort| match (&sort.by, values.next()) {
            (By::Id, _) => id.clone(),
            (By::Field(_, kind), Some(SortValue::Number(number))) => to_value(*kind, *number),
            (_, Some(SortValue::Text(_, text))) => Value::from(text.clone()),
            _ => Value::Null,
        };
        sorts.iter().map(one).collect()
    }
}

/// Runs a search by relevance in all indexes, each with its own `Only`, and gives the first hits.
pub(super) type ByRelevance<'a> = dyn Fn(&[Only], usize) -> Vec<(usize, InternalHit)> + 'a;

const fn hit(ext_id: u64, seg_idx: usize, internal_doc: u32) -> InternalHit {
    InternalHit { ext_id, score: 1.0, seg_idx, internal_doc, body_pos: None, sort_year: 0 }
}

/// The hits from `offset` on, `limit` at most, of all documents in `found`, which has those of each index.
pub(super) fn page(
    parts: &[Part<'_>],
    found: &[Matched],
    req: &SearchRequest,
    offset: usize,
    limit: usize,
    by_relevance: &ByRelevance<'_>,
) -> Vec<SortedHit> {
    let has_scores = has_score(&req.query);
    let order = Order {
        sorts: &req.sort,
        after: (!req.after.is_empty()).then_some(&req.after),
        has_scores,
    };
    let end = offset.saturating_add(limit);
    // One more says whether the last ones of the page are equal to some after it.
    let mut hits = first(parts, found, &order, end.saturating_add(1));
    if order.by_id().is_none() {
        order_equal_ones(&mut hits, parts, found, &order, offset..end, by_relevance);
    }
    hits.truncate(end);
    hits.drain(..offset.min(hits.len()));
    hits
}

fn first(parts: &[Part<'_>], found: &[Matched], order: &Order<'_>, count: usize) -> Vec<SortedHit> {
    let of_segment = |(index, at, docs): (usize, usize, &RoaringBitmap)| -> Vec<SortedHit> {
        let seg = &parts[index].segments[at];
        let Some(in_order) = SegmentOrder::new(seg, order) else {
            return Vec::new();
        };
        let found = Found::new(Cow::Borrowed(docs), seg.meta.doc_count);
        let first = in_order.first(&found, count.min(docs.len() as usize)).into_iter();
        let one = |doc| {
            let hit = hit(seg.external_id(doc), at, doc);
            SortedHit { index, hit, values: in_order.values(doc) }
        };
        first.map(one).collect()
    };
    let segments: Vec<_> = found
        .iter()
        .enumerate()
        .flat_map(|(index, m)| m.segments.iter().map(move |(at, docs)| (index, *at, docs)))
        .filter(|(.., docs)| !docs.is_empty())
        .collect();
    let docs: u64 = segments.iter().map(|(.., docs)| docs.len()).sum();
    let mut lists: Vec<Vec<SortedHit>> = if docs < PARALLEL_DOCS {
        segments.into_iter().map(of_segment).collect()
    } else {
        segments.into_par_iter().map(of_segment).collect()
    };
    for (index, (part, matched)) in parts.iter().zip(found).enumerate() {
        let of_table = part.l0.first_in_order(&matched.slots, order, count).into_iter();
        let one = |(slot, id, values)| SortedHit { index, hit: hit(id, MEMORY, slot), values };
        lists.push(of_table.map(one).collect());
    }
    lists.retain(|list| !list.is_empty());
    if lists.len() == 1 {
        return lists.pop().unwrap_or_default();
    }
    let mut all: Vec<SortedHit> = lists.into_iter().flatten().collect();
    all.sort_by(|a, b| {
        let by_id = match order.by_id() {
            None => Ordering::Equal,
            Some(false) => a.hit.ext_id.cmp(&b.hit.ext_id),
            Some(true) => b.hit.ext_id.cmp(&a.hit.ext_id),
        };
        compare(order, a, b).then(by_id).then_with(|| a.index.cmp(&b.index))
    });
    all.truncate(count);
    all
}

fn compare(order: &Order<'_>, a: &SortedHit, b: &SortedHit) -> Ordering {
    let pairs = a.values.iter().zip(&b.values).zip(order.sorts);
    let orders = pairs.map(|((a, b), sort)| a.order(b, sort.descending));
    orders.into_iter().find(|order| order.is_ne()).unwrap_or(Ordering::Equal)
}

/// Puts hits with the same values in the order of relevance, as far as the page shows them.
fn order_equal_ones(
    hits: &mut Vec<SortedHit>,
    parts: &[Part<'_>],
    found: &[Matched],
    order: &Order<'_>,
    page: std::ops::Range<usize>,
    by_relevance: &ByRelevance<'_>,
) {
    let mut groups = Vec::new();
    let mut start = 0;
    for same in hits.chunk_by(|a, b| compare(order, a, b).is_eq()) {
        let group = start..start + same.len();
        start = group.end;
        if same.len() > 1 && group.end > page.start && group.start < page.end {
            groups.push(group);
        }
    }
    // More documents than were asked for can be equal to the last one.
    let last = groups.pop_if(|group| group.end == hits.len() && hits.len() > page.end);
    if !groups.is_empty() {
        let mut only = only_none(parts, found);
        for hit in groups.iter().flat_map(|group| &hits[group.clone()]) {
            if hit.hit.seg_idx == MEMORY {
                only[hit.index].not_slots.remove(&hit.hit.internal_doc);
            } else {
                only[hit.index].segments[hit.hit.seg_idx].insert(hit.hit.internal_doc);
            }
        }
        let count = groups.iter().map(std::ops::Range::len).sum();
        // The place of each in the order of relevance.
        let ranked: rustc_hash::FxHashMap<(usize, usize, u32), usize> = by_relevance(&only, count)
            .into_iter()
            .enumerate()
            .map(|(at, (index, hit))| ((index, hit.seg_idx, hit.internal_doc), at))
            .collect();
        for group in groups {
            hits[group].sort_by_key(|hit| {
                ranked.get(&(hit.index, hit.hit.seg_idx, hit.hit.internal_doc)).copied()
            });
        }
    }
    if let Some(last) = last {
        let values = hits[last.start].values.clone();
        let mut only = only_none(parts, found);
        for ((part, matched), only) in parts.iter().zip(found).zip(&mut only) {
            for (at, docs) in &matched.segments {
                if let Some(in_order) = SegmentOrder::new(&part.segments[*at], order) {
                    only.segments[*at] = in_order.equal(&values, docs);
                }
            }
            for slot in part.l0.equal_in_order(&matched.slots, order, &values) {
                only.not_slots.remove(&slot);
            }
        }
        let best = by_relevance(&only, page.end - last.start);
        hits.truncate(last.start);
        let sorted = best.into_iter().map(|(index, found)| {
            let hit = hit(found.ext_id, found.seg_idx, found.internal_doc);
            let part = &parts[index];
            // Equal ones can still differ in their capitals.
            let own = if hit.seg_idx == MEMORY {
                part.l0.values_in_order(hit.internal_doc, order)
            } else {
                let in_order = SegmentOrder::new(&part.segments[hit.seg_idx], order);
                in_order.map(|in_order| in_order.values(hit.internal_doc))
            };
            SortedHit { index, hit, values: own.unwrap_or_else(|| values.clone()) }
        });
        let sorted: Vec<SortedHit> = sorted.collect();
        hits.extend(sorted);
    }
}

/// For each index, no document at all.
fn only_none(parts: &[Part<'_>], found: &[Matched]) -> Vec<Only> {
    let none = |(part, matched): (&Part<'_>, &Matched)| Only {
        segments: vec![RoaringBitmap::new(); part.segments.len()],
        not_slots: matched.slots.iter().copied().collect(),
    };
    parts.iter().zip(found).map(none).collect()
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
        facets: Few::NONE,
        need_facets: false,
        need_exact_total: false,
        explain: false,
        ..req.clone()
    }
}
