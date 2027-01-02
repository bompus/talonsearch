//! Finds the first documents of a segment, or of a table in memory, in the order of own fields.
//!
//! Every document has a key for each field: its number, or the place of its text in the alphabet, the
//! other way round for a descending order. Without a value it is infinite, and so the last either way.
//!
//! Texts are compared as words are searched, in lower case and without accents, because a reader looks for
//! "Ärzte" beside "Arzt" and not after "Zebra".

use super::bits::{self, Words};
use super::file::OwnColumn;
use super::filter::Check;
use super::segment::narrow_by;
use super::sort::{After, OwnSort, SortBy};
use super::table::{Field, Table};
use super::tally::Found;
use super::FieldKind;
use crate::analyzer::lowercase;
use crate::clock::{Clock, Ticks};
use crate::column::BLOCK;
use crate::segment::{ByIdRank, ExtIdDecoder, MmapSegment};
use roaring::RoaringBitmap;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// The key of a document without a value.
const NO_VALUE: f64 = f64::INFINITY;

/// A document with its keys. `tie` decides between equal ones: the ID, or in a search with scores its
/// place, as those are put in the order of relevance later.
#[derive(Clone, Copy, Debug)]
struct Entry {
    keys: [f64; super::MAX_SORTS],
    /// How many keys there are.
    count: u8,
    tie: u64,
    doc: u32,
}

impl Ord for Entry {
    fn cmp(&self, other: &Self) -> Ordering {
        let count = usize::from(self.count);
        let keys = self.keys[..count].iter().zip(&other.keys[..count]);
        let first = keys.map(|(a, b)| a.total_cmp(b)).find(|order| order.is_ne());
        first.unwrap_or(Ordering::Equal).then_with(|| self.tie.cmp(&other.tie))
    }
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Entry {}

/// Where a page begins.
#[derive(Clone, Copy)]
struct Begin {
    after: Entry,
    /// Whether an equal entry is on the page, as it is one of another index.
    with_equal: bool,
}

impl Begin {
    #[inline]
    fn is_before(&self, entry: &Entry) -> bool {
        self.is_order(self.after.cmp(entry))
    }

    /// The same for a document that has equal values.
    #[inline]
    fn is_before_tie(&self, tie: u64) -> bool {
        self.is_order(self.after.tie.cmp(&tie))
    }

    fn is_order(&self, order: Ordering) -> bool {
        order.is_lt() || (self.with_equal && order.is_eq())
    }
}

/// The first entries of many.
struct Best {
    count: usize,
    after: Option<Begin>,
    heap: BinaryHeap<Entry>,
}

impl Best {
    fn new(count: usize, after: Option<Begin>) -> Self {
        Self { count, after, heap: BinaryHeap::with_capacity(count.min(4096) + 1) }
    }

    /// No entry with a larger first key is wanted.
    #[inline]
    fn limit(&self) -> f64 {
        match self.heap.peek() {
            Some(last) if self.heap.len() == self.count => last.keys[0],
            _ => f64::INFINITY,
        }
    }

    #[inline]
    fn offer(&mut self, entry: Entry) {
        if self.after.is_some_and(|after| !after.is_before(&entry)) {
            return;
        }
        if self.heap.len() < self.count {
            self.heap.push(entry);
        } else if let Some(mut last) = self.heap.peek_mut() {
            if entry < *last {
                *last = entry;
            }
        }
    }
}

/// The first of documents that only their ties tell apart.
struct FirstTies {
    count: usize,
    heap: BinaryHeap<(u64, u32)>,
}

impl FirstTies {
    fn new(count: usize) -> Self {
        Self { count, heap: BinaryHeap::with_capacity(count.min(4096) + 1) }
    }

    #[inline]
    fn offer(&mut self, tie: u64, doc: u32) {
        if self.heap.len() < self.count || self.heap.peek().is_some_and(|last| tie < last.0) {
            self.put(tie, doc);
        }
    }

    /// Apart from `offer`, which refuses most documents.
    #[inline(never)]
    fn put(&mut self, tie: u64, doc: u32) {
        if self.heap.len() < self.count {
            self.heap.push((tie, doc));
        } else if let Some(mut last) = self.heap.peek_mut() {
            *last = (tie, doc);
        }
    }

    fn docs(self) -> Vec<u32> {
        self.heap.into_sorted_vec().into_iter().map(|(_, doc)| doc).collect()
    }
}

/// A value to sort by, as all segments and tables compare it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SortValue {
    None,
    Number(f64),
    /// In lower case without accents, and as the document has it.
    Text(String, String),
}

impl SortValue {
    /// Those without a value are the last in both directions.
    pub(crate) fn order(&self, other: &Self, descending: bool) -> Ordering {
        let order = match (self, other) {
            (Self::None, Self::None) => return Ordering::Equal,
            (Self::None, _) => return Ordering::Greater,
            (_, Self::None) => return Ordering::Less,
            (Self::Number(a), Self::Number(b)) => a.total_cmp(b),
            (Self::Text(a, _), Self::Text(b, _)) => a.cmp(b),
            // One field has one kind.
            _ => Ordering::Equal,
        };
        if descending {
            order.reverse()
        } else {
            order
        }
    }

    fn of_after(after: &After) -> Self {
        match after {
            After::Number(bits) => Self::Number(f64::from_bits(*bits)),
            After::Text(text) => Self::Text(lowercase(text), text.clone()),
            After::None | After::Id(_) | After::Index(_) => Self::None,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// How often `TableOrder::new` put all texts of a table in order, and how often `SegmentOrder::values`
    /// read those of a document.
    pub(crate) static READS: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
    /// How many documents were passed in the order of their IDs.
    pub(crate) static PASSED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// What a search is sorted by.
#[derive(Clone, Copy)]
pub(crate) struct Order<'a> {
    pub(crate) sorts: &'a [OwnSort],
    /// The values of the last hit before the page. None for the first page.
    pub(crate) after: &'a [After],
    /// The number of the index that is searched.
    pub(crate) index: usize,
    /// Whether equal documents come by relevance. In a search for all documents they come by ID.
    pub(crate) has_scores: bool,
}

/// Where the first hits of a numeric order can come from.
pub(crate) enum Leading<'a> {
    Blocks([(usize, bool); 8]),
    Sets(OwnColumn<'a>, bool),
}

impl OwnColumn<'_> {
    /// The first stored value with a match. Stop after a few small sets, since
    /// many seeks or a scattered set can cost as much as reading the word.
    pub(crate) fn first_set(
        &self,
        descending: bool,
        mut matches: impl FnMut(&RoaringBitmap) -> bool,
    ) -> Option<RoaringBitmap> {
        let mut first = None;
        let mut left = 8;
        self.for_each_set_until(descending, |_, bytes| {
            if bytes.len() > 64 {
                return false;
            }
            let Ok(set) = RoaringBitmap::deserialize_from(bytes) else { return false };
            if set.len() * 16 > u64::from(self.docs) {
                return false;
            }
            if matches(&set) {
                first = Some(set);
                return false;
            }
            left -= 1;
            left > 0
        });
        first
    }
}

impl<'a> Order<'a> {
    /// The name and kind of each field, and its direction.
    fn fields(&self) -> impl Iterator<Item = ((&'a str, FieldKind), bool)> + 'a {
        self.sorts.iter().filter_map(|sort| match &sort.by {
            SortBy::Field(name, kind) => Some(((name.as_str(), *kind), sort.descending)),
            SortBy::Id => None,
        })
    }

    /// Use stored sets where available, otherwise the best blocks in document order.
    /// A block marked true beats even the best possible value in every omitted block.
    pub(crate) fn leading<'s>(
        &self,
        seg: &'s MmapSegment,
        docs: std::ops::Range<u32>,
        ticks: &Ticks<'_>,
    ) -> Option<Leading<'s>> {
        let (field, descending) = self.fields().next()?;
        if field.1 == FieldKind::Text {
            return None;
        }
        let column = seg.own()?.column_of(field)?;
        if column.ends.is_some() {
            return None;
        }
        if column.has_sets() {
            return column.ranks().is_none().then_some(Leading::Sets(column, descending));
        }
        let first = docs.start as usize / crate::column::BLOCK;
        let n = (docs.end as usize).div_ceil(crate::column::BLOCK) - first;
        if n < 64 || column.present().is_some() {
            return None;
        }
        let bounds = |i| {
            let (lo, hi) = column.values.bounds(first + i);
            if descending {
                (-hi, -lo)
            } else {
                (lo, hi)
            }
        };
        // Scattered values usually have overlapping ranges even far apart.
        let middle = bounds(n / 2);
        if [0, n / 4, n * 3 / 4, n - 1].iter().all(|&i| {
            let (lo, hi) = bounds(i);
            lo <= middle.1 && hi >= middle.0
        }) {
            return None;
        }
        let mut best = [(f64::INFINITY, 0usize); 9];
        let reverse = bounds(0).0 > bounds(n - 1).0;
        for at in ticks.each(0..n) {
            let block = if reverse { n - 1 - at } else { at };
            let key = bounds(block).0;
            if key < best[8].0 {
                let i = best.partition_point(|&(k, _)| k <= key);
                best.copy_within(i..8, i + 1);
                best[i] = (key, block);
            }
        }
        let mut blocks = std::array::from_fn(|i| {
            let block = best[i].1;
            (first + block, bounds(block).1 < best[8].0)
        });
        crate::sort::unstable(&mut blocks);
        Some(Leading::Blocks(blocks))
    }

    /// Whether IDs decide between equal documents, and in which direction.
    pub(crate) fn by_id(&self) -> Option<bool> {
        let last = self.sorts.last().filter(|sort| sort.by == SortBy::Id);
        last.map(|sort| sort.descending).or((!self.has_scores).then_some(false))
    }

    /// The value of each field of the last hit before the page.
    pub(crate) fn values_after(&self) -> Vec<SortValue> {
        self.after.iter().map(SortValue::of_after).collect()
    }

    fn tie(&self, id: u64, place: u64) -> u64 {
        match self.by_id() {
            None => place,
            Some(false) => id,
            Some(true) => !id,
        }
    }

    /// The entry that all wanted ones come after. `key` gives that of a value of the field at a place in
    /// the order.
    fn after(&self, key: impl Fn(usize, &SortValue) -> f64) -> Option<Begin> {
        let last = self.after.last()?;
        let count = self.fields().count() as u8;
        let mut entry = Entry { keys: [0.0; super::MAX_SORTS], count, tie: 0, doc: 0 };
        for (at, value) in self.after.iter().enumerate() {
            match value {
                After::Id(id) => entry.tie = self.tie(*id, 0),
                After::Index(_) => {}
                _ => entry.keys[at] = key(at, &SortValue::of_after(value)),
            }
        }
        // Equal hits come in the order of their indexes.
        let with_equal = matches!(last, After::Index(index) if *index < self.index);
        Some(Begin { after: entry, with_equal })
    }
}

const fn directed(number: f64, descending: bool) -> f64 {
    if descending {
        -number
    } else {
        number
    }
}

/// Where a text would be among sorted ones: the number of an equal one, or between two.
fn place_among(count: usize, is_before: impl Fn(usize) -> Ordering) -> f64 {
    let (mut from, mut to) = (0, count);
    while from < to {
        let middle = from.midpoint(to);
        match is_before(middle) {
            Ordering::Less => from = middle + 1,
            Ordering::Greater => to = middle,
            Ordering::Equal => return middle as f64,
        }
    }
    from as f64 - 0.5
}

/// One field of the order in a segment.
struct SortColumn<'a> {
    column: OwnColumn<'a>,
    descending: bool,
}

impl SortColumn<'_> {
    fn text(&self, place: usize) -> Cow<'_, str> {
        String::from_utf8_lossy(self.column.text(place))
    }

    /// The number that decides, of a value in the column.
    #[inline]
    fn rank(&self, value: f64) -> f64 {
        self.column.ranks().map_or(value, |ranks| ranks.get(value as usize))
    }

    /// The value of a document that decides: the lowest, or the highest in a descending order.
    fn value(&self, doc: u32) -> Option<f64> {
        let (first, last) = self.column.first_and_last(doc)?;
        if self.column.ranks().is_some() && first.to_bits() != last.to_bits() {
            return self.deciding(self.column.reader().read(doc));
        }
        Some(if self.descending { last } else { first })
    }

    /// The same of all values of a document, which are in the order of the column.
    fn deciding(&self, values: &[f64]) -> Option<f64> {
        if self.column.ranks().is_none() || values.len() < 2 {
            return if self.descending { values.last() } else { values.first() }.copied();
        }
        // The order of the alphabet is another one.
        let by_rank =
            |a: &f64, b: &f64| self.rank(*a).total_cmp(&self.rank(*b)).then(a.total_cmp(b));
        let values = values.iter().copied();
        if self.descending {
            values.max_by(by_rank)
        } else {
            values.min_by(by_rank)
        }
    }

    fn key(&self, doc: u32) -> f64 {
        self.value(doc).map_or(NO_VALUE, |value| directed(self.rank(value), self.descending))
    }

    /// The key that a value has or would have here.
    fn key_of(&self, value: &SortValue, ticks: &Ticks<'_>) -> f64 {
        let rank = match value {
            SortValue::None => return NO_VALUE,
            SortValue::Number(number) => *number,
            SortValue::Text(text, _) => {
                let count = self.column.text_count().unwrap_or(0);
                let lower = |place: usize| lowercase(&self.text(place));
                if let Some(ranks) = self.column.ranks() {
                    // They are in no order, so all are compared.
                    let (mut before, mut equal) = (f64::NEG_INFINITY, None);
                    for place in 0..count {
                        ticks.tick(1);
                        match lower(place).as_str().cmp(text) {
                            Ordering::Less => before = before.max(ranks.get(place)),
                            Ordering::Equal => equal = Some(ranks.get(place)),
                            Ordering::Greater => {}
                        }
                    }
                    equal.unwrap_or(before.max(-1.0) + 0.5)
                } else {
                    place_among(count, |place| lower(place).as_str().cmp(text))
                }
            }
        };
        directed(rank, self.descending)
    }
}

/// The order of a search in one segment.
pub(crate) struct SegmentOrder<'a> {
    pub(crate) seg: &'a MmapSegment,
    order: Order<'a>,
    columns: Vec<SortColumn<'a>>,
    ticks: Ticks<'a>,
}

impl<'a> SegmentOrder<'a> {
    /// `None` when a field cannot be read.
    pub(crate) fn new(seg: &'a MmapSegment, order: Order<'a>, clock: &'a Clock) -> Option<Self> {
        let column = |(field, descending)| {
            Some(SortColumn { column: seg.own()?.column_of(field)?, descending })
        };
        let columns = order.fields().map(column).collect::<Option<_>>()?;
        Some(Self { seg, order, columns, ticks: Ticks::new(clock) })
    }

    fn tie(&self, doc: u32) -> u64 {
        match self.order.by_id() {
            // Without a look at the ID.
            None => u64::from(doc),
            Some(_) => self.order.tie(self.seg.external_id(doc), 0),
        }
    }

    /// `tie` with the ID read through a bulk decoder, for loops over many documents. Callers
    /// pass `None` (and build no decoder) when the ID does not decide, so nothing is read.
    #[inline]
    fn tie_decoded(&self, ids: Option<&ExtIdDecoder<'_>>, doc: u32) -> u64 {
        match (self.order.by_id(), ids) {
            (Some(_), Some(ids)) => self.order.tie(ids.external_id(doc), 0),
            (Some(_), None) => self.order.tie(self.seg.external_id(doc), 0),
            (None, _) => u64::from(doc),
        }
    }

    /// The entry of a document whose keys up to `known` are given.
    fn entry(&self, doc: u32, known: &[f64]) -> Entry {
        let mut keys = [0.0; super::MAX_SORTS];
        keys[..known.len()].copy_from_slice(known);
        for (key, column) in keys.iter_mut().zip(&self.columns).skip(known.len()) {
            *key = column.key(doc);
        }
        Entry { keys, count: self.columns.len() as u8, tie: self.tie(doc), doc }
    }

    /// The first `count` of the documents that were found, in order.
    pub(crate) fn first(&self, found: &Found<'_>, count: usize) -> Vec<u32> {
        let after = self.order.after(|at, value| self.columns[at].key_of(value, &self.ticks));
        let Some(first) = self.columns.first() else {
            return self.first_by_tie(&found.docs, count, after);
        };
        let is_plain = first.column.ends.is_none() && first.column.ranks().is_none();
        if is_plain && first.column.has_sets() {
            return self.first_of_sets(first, found, count, after);
        }
        let mut best = Best::new(count, after);
        if is_plain {
            self.offer_blocks(first, found.words(), &mut best);
        } else {
            let mut reader = first.column.reader();
            for docs in self.ticks.pieces(&found.docs) {
                for doc in docs {
                    let value = first.deciding(reader.read(doc));
                    let key = value
                        .map_or(NO_VALUE, |value| directed(first.rank(value), first.descending));
                    if key <= best.limit() {
                        best.offer(self.entry(doc, &[key]));
                    }
                }
            }
        }
        docs_of(best)
    }

    /// The first `count` of documents that only their IDs or places tell apart, after one of them.
    fn first_by_tie(&self, docs: &RoaringBitmap, count: usize, after: Option<Begin>) -> Vec<u32> {
        let Some(descending) = self.order.by_id() else {
            return docs.iter().take(count).collect();
        };
        if self.seg.docids_monotonic() {
            let mut docs = docs.iter();
            if after.is_some() {
                let is_after = |doc| after.is_none_or(|after| after.is_before_tie(self.tie(doc)));
                // Find the boundary in the segment, then skip straight to a matching document.
                let (mut lo, mut hi) = (0, self.seg.meta.doc_count);
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    if is_after(mid) == descending {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                if descending {
                    let Some(last) = lo.checked_sub(1) else { return Vec::new() };
                    docs.advance_back_to(last);
                } else {
                    docs.advance_to(lo);
                }
            }
            return if descending {
                self.ticks.each(docs.rev()).take(count).collect()
            } else {
                self.ticks.each(docs).take(count).collect()
            };
        }
        if self.are_many(docs.len(), count) {
            let (len, all) = (docs.len(), u64::from(self.seg.meta.doc_count));
            let is_in = |doc| len == all || docs.contains(doc);
            if let Some(page) = self.walk_by_id(descending, after, len, count, is_in) {
                return page;
            }
        }
        let mut first = FirstTies::new(count);
        let ids = self.order.by_id().map(|_| self.seg.ext_id_decoder());
        for docs in self.ticks.pieces(docs) {
            docs.for_each(|doc| {
                let tie = self.tie_decoded(ids.as_ref(), doc);
                if after.is_none_or(|after| after.is_before_tie(tie)) {
                    first.offer(tie, doc);
                }
            });
        }
        first.docs()
    }

    /// The first `count` of the `len` documents that `is_in` accepts, by going through the segment in the order of
    /// the IDs. The wanted ones can all be far away, so a long way without one ends it with `None`: then reading
    /// the ID of each of them is faster.
    #[cold]
    fn walk_by_id(
        &self,
        descending: bool,
        after: Option<Begin>,
        len: u64,
        count: usize,
        is_in: impl Fn(u32) -> bool,
    ) -> Option<Vec<u32>> {
        let all = self.seg.meta.doc_count as usize;
        let by_rank = ByIdRank::new(self.seg);
        let at = |n| by_rank.doc(if descending { all - 1 - n } else { n });
        let (mut from, mut to) = (0, if after.is_some() { all } else { 0 });
        while from < to {
            let middle = from.midpoint(to);
            if after.is_none_or(|after| after.is_before_tie(self.tie(at(middle)))) {
                to = middle;
            } else {
                from = middle + 1;
            }
        }
        // Spread out evenly, they take half of this way.
        let way = self.way_to(count, len) as usize * 2;
        let end = all.min(from.saturating_add(count + way));
        let mut page = Vec::with_capacity(count.min(end - from));
        for n in self.ticks.each(from..end) {
            #[cfg(test)]
            PASSED.set(PASSED.get() + 1);
            let doc = at(n);
            if is_in(doc) {
                page.push(doc);
                if page.len() == count {
                    return Some(page);
                }
            }
        }
        (end == all).then_some(page)
    }

    /// How many documents in the order of their IDs have `count` of `len` among them, when those are spread out evenly.
    fn way_to(&self, count: usize, len: u64) -> u64 {
        (count as u64).min(len) * u64::from(self.seg.meta.doc_count) / len.max(1)
    }

    /// Whether going through all documents in the order of their IDs meets `count` of `len` sooner than reading
    /// the ID of each.
    fn are_many(&self, len: u64, count: usize) -> bool {
        self.way_to(count, len) < len
    }

    /// `first_by_tie` for those of a stored set that were found.
    fn first_of_set(
        &self,
        set: &[u8],
        (found, all): (&Words, u64),
        count: usize,
        after: Option<Begin>,
    ) -> Vec<u32> {
        // At most so many, as counting those that were found takes as long as reading them.
        let len = bits::len(set).min(all);
        if self.are_many(len, count) {
            let by_id = self.order.by_id().filter(|_| !self.seg.docids_monotonic());
            let Some(descending) = by_id else {
                return self.first_by_tie(&found.docs_in(set), count, after);
            };
            // Of a large set, few can have been found. Looking for those among all documents would take long.
            let len = found.count_in(set);
            if self.are_many(len, count) {
                let is_in = |doc| found.has(doc) && bits::has(set, doc);
                if let Some(page) = self.walk_by_id(descending, after, len, count, is_in) {
                    return page;
                }
            }
        }
        // Few enough for one look before them.
        self.ticks.tick_list(len as u32);
        let mut first = FirstTies::new(count);
        let ids = self.order.by_id().map(|_| self.seg.ext_id_decoder());
        found.each_in(set, |doc| {
            let tie = self.tie_decoded(ids.as_ref(), doc);
            if after.is_none_or(|after| after.is_before_tie(tie)) {
                first.offer(tie, doc);
            }
        });
        first.docs()
    }

    /// Goes through the values in order, so that it ends when there are enough documents.
    fn first_of_sets(
        &self,
        first: &SortColumn<'_>,
        found: &Found<'_>,
        count: usize,
        after: Option<Begin>,
    ) -> Vec<u32> {
        let mut out = Vec::new();
        let begins_at = after.map_or(f64::NEG_INFINITY, |begin| begin.after.keys[0]);
        let words = found.words();
        // Only the documents with the value of the last hit can come before it.
        let after_equal =
            |key: f64| after.filter(|begin| begin.after.keys[0].to_bits() == key.to_bits());
        first.column.for_each_set_until(first.descending, |value, set| {
            self.ticks.tick_list(set.len() as u32 / 2);
            let (key, left) = (directed(value, first.descending), count - out.len());
            if key >= begins_at {
                if self.columns.len() == 1 {
                    out.extend(self.first_of_set(
                        set,
                        (words, found.docs.len()),
                        left,
                        after_equal(key),
                    ));
                } else {
                    let (mut best, mut n) = (Best::new(left, after), 0);
                    words.each_in(set, |doc| {
                        self.ticks.turn(n);
                        n += 1;
                        best.offer(self.entry(doc, &[key]));
                    });
                    out.extend(docs_of(best));
                }
            }
            out.len() < count
        });
        let left = count - out.len();
        if let Some(present) = first.column.present_docs().filter(|_| left > 0) {
            let docs = &*found.docs - present;
            if self.columns.len() == 1 {
                out.extend(self.first_by_tie(&docs, left, after_equal(NO_VALUE)));
            } else {
                let mut best = Best::new(left, after);
                for docs in self.ticks.pieces(&docs) {
                    docs.for_each(|doc| best.offer(self.entry(doc, &[NO_VALUE])));
                }
                out.extend(docs_of(best));
            }
        }
        out
    }

    /// Offers the documents that can still get among the best. Whole blocks are passed over by their
    /// lowest or highest value.
    fn offer_blocks(&self, first: &SortColumn<'_>, words: &Words, best: &mut Best) {
        let column = &first.column;
        let begins_at = best.after.map_or(f64::NEG_INFINITY, |begin| begin.after.keys[0]);
        let mut values = [0.0; BLOCK];
        let mut without = Vec::new();
        for block in self.ticks.each(0..column.values.block_count()) {
            let found = words.block(block);
            let mut wanted = found & column.present_in(block);
            if found != wanted {
                without.push((block, found & !wanted));
            }
            if wanted == 0 {
                continue;
            }
            let (least, most) = column.values.bounds(block);
            let (nearest, farthest) =
                if first.descending { (-most, -least) } else { (least, most) };
            if nearest > best.limit() || farthest < begins_at {
                continue;
            }
            column.values.read_block(block, &mut values);
            while wanted != 0 {
                let at = wanted.trailing_zeros();
                wanted &= wanted - 1;
                let key = directed(values[at as usize], first.descending);
                if key <= best.limit() {
                    best.offer(self.entry((block * BLOCK) as u32 + at, &[key]));
                }
            }
        }
        if best.limit() < NO_VALUE {
            return;
        }
        for (block, mut docs) in self.ticks.each(without.into_iter()) {
            while docs != 0 {
                let doc = (block * BLOCK) as u32 + docs.trailing_zeros();
                docs &= docs - 1;
                best.offer(self.entry(doc, &[NO_VALUE]));
            }
        }
    }

    /// The values that a document is sorted by.
    pub(crate) fn values(&self, doc: u32) -> Vec<SortValue> {
        #[cfg(test)]
        READS.set((READS.get().0, READS.get().1 + 1));
        let value = |column: &SortColumn<'_>| match column.value(doc) {
            None => SortValue::None,
            Some(value) if column.column.kind() == FieldKind::Text => {
                let text = column.text(value as usize).into_owned();
                SortValue::Text(lowercase(&text), text)
            }
            Some(value) => SortValue::Number(value),
        };
        self.columns.iter().map(value).collect()
    }

    /// Those of `docs` that have the same `values`.
    pub(crate) fn equal(&self, values: &[SortValue], docs: &RoaringBitmap) -> RoaringBitmap {
        let mut checks = Vec::new();
        let mut keys = Vec::new();
        for (column, value) in self.columns.iter().zip(values) {
            let key = column.key_of(value, &self.ticks);
            keys.push(key);
            // Which of several values decides is only known for one document after another.
            if column.column.ends.is_some() {
                continue;
            }
            let rank = directed(key, column.descending);
            let check = if *value == SortValue::None {
                Check::without_value()
            } else if let Some(ranks) = column.column.ranks() {
                let places = self
                    .ticks
                    .each(0..ranks.len())
                    .filter(|&at| ranks.get(at).to_bits() == rank.to_bits());
                Check::any_of(places.map(|at| (at as f64, at as f64)).collect())
            } else {
                Check::any_of(vec![(rank, rank)])
            };
            checks.push((column.column, check));
        }
        let found = narrow_by(
            self.seg.meta.doc_count,
            checks,
            Some(std::borrow::Cow::Borrowed(docs)),
            &self.ticks,
        );
        if self.columns.iter().all(|column| column.column.ends.is_none()) {
            return found;
        }
        let is_equal = |doc: &u32| {
            self.columns.iter().zip(&keys).all(|(c, key)| c.key(*doc).to_bits() == key.to_bits())
        };
        self.ticks.each(found.iter()).filter(is_equal).collect()
    }
}

fn docs_of(best: Best) -> Vec<u32> {
    best.heap.into_sorted_vec().into_iter().map(|entry| entry.doc).collect()
}

/// The order of a search in one table in memory.
pub(crate) struct TableOrder<'a> {
    table: &'a Table,
    order: Order<'a>,
    /// For each text field of the order, the place of each text in the alphabet. Equal ones have the same.
    /// Nothing for the others.
    ranks: Vec<Vec<f64>>,
    /// The keys of the values that the caller looks for.
    keys: [f64; super::MAX_SORTS],
    ticks: &'a Ticks<'a>,
}

impl<'a> TableOrder<'a> {
    /// `wanted` has a value for each field, or nothing.
    pub(crate) fn new(
        table: &'a Table,
        order: Order<'a>,
        wanted: &[SortValue],
        ticks: &'a Ticks<'a>,
    ) -> Self {
        #[cfg(test)]
        READS.set((READS.get().0 + 1, READS.get().1));
        let (mut ranks, mut keys) = (Vec::new(), [0.0; super::MAX_SORTS]);
        for (at, (field, descending)) in order.fields().enumerate() {
            let texts = table.field(field).filter(|field| field.kind == FieldKind::Text);
            let lower: Vec<String> = texts.map_or_else(Vec::new, |field| {
                let lower = |at| {
                    ticks.tick(1);
                    lowercase(field.texts.text(at))
                };
                (0..field.texts.len()).map(lower).collect()
            });
            let of_field = ranks_of(&lower, |texts| ticks.sort(texts, Ord::cmp));
            if let Some(value) = wanted.get(at) {
                keys[at] = key_of(value, &lower, &of_field, descending);
            }
            ranks.push(of_field);
        }
        Self { table, order, ranks, keys, ticks }
    }

    /// The fields of the order. `None` when the table has not all of them: as in a segment, no document of
    /// such an index is in the order.
    fn fields(&self) -> Option<Vec<(&'a Field, bool)>> {
        let field = |(field, descending)| Some((self.table.field(field)?, descending));
        self.order.fields().map(field).collect()
    }

    /// The number that decides, of a value in the field at `at` of the order.
    #[inline]
    fn rank(&self, at: usize, value: f64) -> f64 {
        self.ranks[at].get(value as usize).map_or(value, |rank| *rank)
    }

    /// The value of the document at a place that decides in the field at `at` of the order.
    #[inline]
    fn value(&self, at: usize, field: &Field, place: u32, descending: bool) -> Option<f64> {
        let values = field.of(place as usize);
        if values.len() < 2 {
            return values.first().copied();
        }
        let by_rank = |a: &f64, b: &f64| self.rank(at, *a).total_cmp(&self.rank(at, *b));
        let values = values.iter().copied();
        if descending {
            values.max_by(by_rank)
        } else {
            values.min_by(by_rank)
        }
    }

    #[inline]
    fn key(&self, at: usize, field: &Field, place: u32, descending: bool) -> f64 {
        let value = self.value(at, field, place, descending);
        value.map_or(NO_VALUE, |value| directed(self.rank(at, value), descending))
    }

    /// The first `count` of the documents at `places`. `id` gives the ID of one.
    pub(crate) fn first(&self, places: &[u32], count: usize, id: impl Fn(u32) -> u64) -> Vec<u32> {
        let mut best = Best::new(count, self.order.after(|at, _| self.keys[at]));
        let Some(fields) = self.fields() else { return Vec::new() };
        for &place in self.ticks.each(places.iter()) {
            let mut keys = [0.0; super::MAX_SORTS];
            if let Some(&(first, descending)) = fields.first() {
                keys[0] = self.key(0, first, place, descending);
                // Most documents end here, before anything else of them is read.
                if keys[0] > best.limit() {
                    continue;
                }
            }
            for (at, &(field, descending)) in fields.iter().enumerate().skip(1) {
                keys[at] = self.key(at, field, place, descending);
            }
            let tie = self.order.tie(id(place), u64::from(place));
            best.offer(Entry { keys, count: fields.len() as u8, tie, doc: place });
        }
        docs_of(best)
    }

    /// Those of `places` whose documents have the values that were looked for.
    pub(crate) fn equal(&self, places: &[u32]) -> Vec<u32> {
        let Some(fields) = self.fields() else { return Vec::new() };
        let is_equal = |&place: &u32| {
            let mut fields = fields.iter().enumerate();
            fields.all(|(at, &(field, descending))| {
                self.key(at, field, place, descending).to_bits() == self.keys[at].to_bits()
            })
        };
        self.ticks.each(places.iter().copied()).filter(is_equal).collect()
    }
}

/// The key that `value` has among the texts of a table, given as they are compared.
fn key_of(value: &SortValue, lower: &[String], ranks: &[f64], descending: bool) -> f64 {
    match value {
        SortValue::None => NO_VALUE,
        SortValue::Number(number) => directed(*number, descending),
        SortValue::Text(text, _) => {
            let (mut before, mut equal) = (-1.0f64, None);
            for (lower, &rank) in lower.iter().zip(ranks) {
                match lower.cmp(text) {
                    Ordering::Less => before = before.max(rank),
                    Ordering::Equal => equal = Some(rank),
                    Ordering::Greater => {}
                }
            }
            directed(equal.unwrap_or(before + 0.5), descending)
        }
    }
}

/// The values that the document at a place of a table is sorted by.
pub(crate) fn values_in(table: &Table, order: Order<'_>, place: u32) -> Vec<SortValue> {
    let value = |(field, descending)| {
        let Some(field) = table.field(field) else { return SortValue::None };
        let of_doc = field.of(place as usize).iter();
        if field.kind != FieldKind::Text {
            let value = if descending { of_doc.last() } else { of_doc.clone().next() };
            return value.map_or(SortValue::None, |value| SortValue::Number(*value));
        }
        let texts = of_doc.map(|value| field.texts.text(*value as usize));
        let texts = texts.map(|text| (lowercase(text), text));
        let by_lower = |a: &(String, &str), b: &(String, &str)| a.0.cmp(&b.0);
        let decides = if descending { texts.max_by(by_lower) } else { texts.min_by(by_lower) };
        decides.map_or(SortValue::None, |(lower, text)| SortValue::Text(lower, text.to_owned()))
    };
    order.fields().map(value).collect()
}

/// The place of each text in the alphabet, from 0 on. Equal ones have the same. `sort` puts texts in order.
pub(super) fn ranks_of(texts: &[String], sort: impl FnOnce(&mut [(&str, u64)])) -> Vec<f64> {
    let mut order: Vec<(&str, u64)> = texts.iter().map(String::as_str).zip(0..).collect();
    sort(&mut order);
    let mut ranks = vec![0.0; texts.len()];
    for (rank, same) in order.chunk_by(|a, b| a.0 == b.0).enumerate() {
        for &(_, at) in same {
            ranks[at as usize] = rank as f64;
        }
    }
    ranks
}
