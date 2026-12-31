//! Counts the values of own fields in the documents that a search found.
//!
//! Each segment, and the documents in memory, count for themselves (`Tally`). `finish` adds these up and
//! picks what the answer lists, so every count is that of all documents.

use super::bits::{len, Words};
use super::counts::{
    text_value, to_value, By, FieldCounts, LeftOut, OwnCount, RangeCount, ValueCount,
};
use super::file::OwnColumn;
use super::filter::OwnFilter;
use super::segment::narrow;
use super::table::Table;
use super::values::{is_in_calendar, Period};
use super::FieldKind;
use crate::clock::{Clock, Ticks, LONG, TURNS};
use crate::column::{tens, BLOCK};
use crate::segment::MmapSegment;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::OnceLock;

/// Of a text field with at most so many different values, the documents of each value are counted.
/// With more it is quicker to look at the value of each document.
const SETS_TO_READ: usize = 64;
/// To read one set takes about as long as to look at so many documents by themselves.
const DOCS_FOR_A_SET: u64 = 32;
/// One document by itself costs about as much as so many in a row.
const ALONE: u64 = 16;

/// Periods that get a table with a count for each.
const MOST_PERIODS: f64 = 1e6;
/// Different numbers that get one, such as prices up to 40,000 with their cents.
const MOST_NUMBERS: f64 = 4e6;
/// Numbers up to here come out as the same whole ones after a division and a multiplication, 2^51.
const WHOLE: f64 = 2_251_799_813_685_248.0;
/// Up to so many edges are compared with a whole block of values at once.
const EDGES_AT_ONCE: usize = 16;

/// What a tally counted, by the number that stands for it, in order: a value, the place of a text, a
/// bucket or a period.
type Keys = Vec<(f64, u64)>;

/// The texts that the numbers of a tally stand for.
enum Names<'a> {
    None,
    Stored(Box<OwnColumn<'a>>),
    Memory(Vec<String>),
}

impl Names<'_> {
    fn get(&self, key: f64) -> &[u8] {
        match self {
            Self::None => &[],
            Self::Stored(column) => column.text(key as usize),
            Self::Memory(texts) => texts[key as usize].as_bytes(),
        }
    }
}

/// The documents of a segment that a search found, for as many fields as are counted.
pub(crate) struct Found<'a> {
    pub(crate) docs: Cow<'a, RoaringBitmap>,
    count: u32,
    words: OnceLock<Words>,
}

impl<'a> Found<'a> {
    /// `count` is how many documents the segment has.
    pub(crate) const fn new(docs: Cow<'a, RoaringBitmap>, count: u32) -> Self {
        Self { docs, count, words: OnceLock::new() }
    }

    pub(super) fn words(&self) -> &Words {
        self.words.get_or_init(|| Words::of(&self.docs, self.count))
    }
}

/// The counts of one field in one segment or in memory.
pub(crate) struct Tally<'a> {
    docs: u64,
    with_value: u64,
    lowest: f64,
    highest: f64,
    keys: Keys,
    names: Names<'a>,
}

impl Default for Tally<'_> {
    fn default() -> Self {
        Self {
            docs: 0,
            with_value: 0,
            lowest: f64::INFINITY,
            highest: f64::NEG_INFINITY,
            keys: Keys::new(),
            names: Names::None,
        }
    }
}

/// What a value counts for.
enum Classes {
    Value,
    /// The number of edges up to it.
    Ranges(Vec<f64>),
    /// The kind of period, and the number of the period for each day from the first one on.
    Period(Period, i64, Vec<f64>),
}

/// Days that get a table, which is about 270 years.
const MOST_DAYS: i64 = 100_000;

impl Classes {
    /// For values from `least` up to `most`.
    fn of(by: &By, least: f64, most: f64) -> Self {
        match by {
            By::Value => Self::Value,
            By::Ranges(edges) => {
                Self::Ranges(edges.iter().map(|&edge| f64::from_bits(edge)).collect())
            }
            By::Period(period) => {
                let day = |seconds: f64| (seconds / 86_400.0).floor() as i64;
                let (first, last) = (day(least), day(most));
                // With few values, a table for all their days is more work than it saves.
                let days = if *period != Period::Hour && last - first < MOST_DAYS && least <= most {
                    (first..=last).map(|day| period.of_day(day) as f64).collect()
                } else {
                    Vec::new()
                };
                Self::Period(*period, first, days)
            }
        }
    }

    #[inline]
    fn key(&self, value: f64) -> f64 {
        match self {
            Self::Value => value,
            Self::Ranges(edges) => edges.partition_point(|&edge| edge <= value) as f64,
            Self::Period(period, first, days) => {
                let day = (value / 86_400.0).floor() as i64 - first;
                match days.get(day as usize) {
                    Some(&number) => number,
                    None => period.of(value) as f64,
                }
            }
        }
    }
}

/// Below this many numbers a sort is done before anybody would look at the clock.
const MANY: usize = 1 << 20;

/// Sorts on several threads. Never while a table in memory is held: others in the pool may wait for it.
fn sort_shared(found: &mut [f64], clock: &Clock) {
    #[cfg(target_family = "wasm")]
    {
        let _ = clock;
        crate::sort::unstable_by(found, f64::total_cmp);
    }
    #[cfg(not(target_family = "wasm"))]
    if found.len() > MANY {
        found.par_sort_unstable_by(clock.counted(f64::total_cmp));
    } else if found.len() > 50_000 {
        found.par_sort_unstable_by(f64::total_cmp);
    } else {
        found.sort_unstable_by(f64::total_cmp);
    }
}

/// Puts equal keys, which are in order, together.
fn add_up(found: &[f64]) -> Keys {
    let same = |a: &f64, b: &f64| a.to_bits() == b.to_bits();
    found.chunk_by(same).map(|keys| (keys[0], keys.len() as u64)).collect()
}

/// Adds a count to that of the last key, or a new key. The keys come in order.
fn add_last(keys: &mut Keys, key: f64, count: u64) {
    match keys.last_mut() {
        Some((last, sum)) if last.to_bits() == key.to_bits() => *sum += count,
        _ if count > 0 => keys.push((key, count)),
        _ => {}
    }
}

impl<'a> Tally<'a> {
    /// Counts one document after another. `values` gives those of the next one, and `sort` puts keys in order.
    fn one_by_one<T>(
        docs: impl Iterator<Item = T>,
        classes: &Classes,
        sort: impl Fn(&mut [f64]),
        ticks: &Ticks<'_>,
        mut values: impl FnMut(T, &mut Vec<f64>),
    ) -> Self {
        let (mut tally, mut found, mut of_doc) = (Self::default(), Vec::new(), Vec::new());
        for doc in ticks.each(docs) {
            tally.docs += 1;
            of_doc.clear();
            values(doc, &mut of_doc);
            let (Some(&first), Some(&last)) = (of_doc.first(), of_doc.last()) else { continue };
            tally.with_value += 1;
            tally.lowest = tally.lowest.min(first);
            tally.highest = tally.highest.max(last);
            let start = found.len();
            for &value in &of_doc {
                let key = classes.key(value);
                // Two values in one bucket are one document there.
                if found[start..].last().is_none_or(|&last: &f64| last.to_bits() != key.to_bits()) {
                    found.push(key);
                }
            }
        }
        ticks.tick_list(found.len() as u32);
        sort(&mut found);
        tally.keys = add_up(&found);
        tally
    }

    /// Counts a field in the documents `docs` of a segment.
    pub(crate) fn of_segment(
        seg: &'a MmapSegment,
        found: &Found<'_>,
        wanted: &OwnCount,
        clock: &Clock,
    ) -> Self {
        let ticks = &Ticks::new(clock);
        let sort_shared = |found: &mut [f64]| sort_shared(found, clock);
        let docs = &*found.docs;
        let Some(column) = seg.own().and_then(|own| own.column_of(wanted.field())) else {
            return Self { docs: docs.len(), ..Self::default() };
        };
        let is_text = column.kind() == FieldKind::Text;
        let bounds = (0..column.values.block_count()).map(|block| column.values.bounds(block));
        let (least, most) = if matches!(wanted.by, By::Period(_)) {
            bounds.fold((f64::INFINITY, f64::NEG_INFINITY), |(least, most), (first, last)| {
                (least.min(first), most.max(last))
            })
        } else {
            (0.0, 0.0)
        };
        let classes = Classes::of(&wanted.by, least, most);
        let names = if is_text { Names::Stored(Box::new(column)) } else { Names::None };
        let sets = column.set_count().filter(|&sets| sets <= SETS_TO_READ || !is_text);
        let is_few = match sets {
            Some(sets) => docs.len() <= sets as u64 * DOCS_FOR_A_SET,
            None => docs.len() * ALONE <= u64::from(column.docs),
        };
        // Several values of a document can be in one bucket.
        let is_apart = column.ends.is_none() || matches!(classes, Classes::Value);
        let tally = if is_few || !is_apart {
            let mut reader = column.reader();
            Self::one_by_one(docs.iter(), &classes, sort_shared, ticks, |doc, out| {
                out.extend(reader.read(doc));
            })
        } else if sets.is_some() {
            Self::of_sets(&column, found, &classes, ticks)
        } else if is_text {
            Self::of_texts(&column, found, ticks)
        } else if let Some(tally) = Self::of_numbers(&column, found, &classes, ticks) {
            tally
        } else if column.ends.is_some() || matches!(classes, Classes::Value) {
            let mut reader = column.reader();
            Self::one_by_one(docs.iter(), &classes, sort_shared, ticks, |doc, out| {
                out.extend(reader.read(doc));
            })
        } else {
            Self::of_blocks(&column, found, &classes, most, clock)
        };
        Self { names, ..tally }
    }

    /// Counts the documents of each value, which are stored.
    fn of_sets(
        column: &OwnColumn<'_>,
        found: &Found<'_>,
        classes: &Classes,
        ticks: &Ticks<'_>,
    ) -> Self {
        let docs = &*found.docs;
        let mut tally = Self { docs: docs.len(), ..Self::default() };
        let has_all = docs.len() == u64::from(column.docs);
        column.for_each_set(|value, set| {
            // Two bytes for a document.
            ticks.tick_list(set.len() as u32 / 2);
            let count = if has_all { len(set) } else { found.words().count_in(set) };
            if count > 0 {
                tally.lowest = tally.lowest.min(value);
                tally.highest = value;
                add_last(&mut tally.keys, classes.key(value), count);
            }
        });
        tally.with_value = if column.ends.is_none() {
            tally.keys.iter().map(|(_, count)| count).sum()
        } else {
            with_value(column, found.words())
        };
        tally
    }

    /// Counts texts, each at its place in a table.
    fn of_texts(column: &OwnColumn<'_>, found: &Found<'_>, ticks: &Ticks<'_>) -> Self {
        let mut counts = vec![0u32; column.text_count().unwrap_or(0)];
        let (docs, words) = (&*found.docs, found.words());
        let mut places = [0; BLOCK];
        for_wanted_values(column, words, docs.len(), ticks, |block, mut wanted| {
            let (least, most) = column.values.bounds(block);
            if least.to_bits() == most.to_bits() {
                counts[least as usize] += wanted.count_ones();
                return;
            }
            let least = column.values.read_places(block, &mut places);
            if wanted == u128::MAX {
                for &place in &places {
                    counts[(least + place) as usize] += 1;
                }
                return;
            }
            while wanted != 0 {
                counts[(least + places[wanted.trailing_zeros() as usize]) as usize] += 1;
                wanted &= wanted - 1;
            }
        });
        let with_value = with_value(column, words);
        ticks.tick_list(counts.len() as u32);
        let keys = (0..).zip(counts).filter(|(_, count)| *count > 0);
        let keys = keys.map(|(place, count)| (f64::from(place), u64::from(count))).collect();
        Self { docs: docs.len(), with_value, keys, ..Self::default() }
    }

    /// Counts each value of a field of numbers in a table, if they are close enough to each other, as
    /// prices are.
    fn of_numbers(
        column: &OwnColumn<'_>,
        found: &Found<'_>,
        classes: &Classes,
        ticks: &Ticks<'_>,
    ) -> Option<Self> {
        if !matches!(classes, Classes::Value) {
            return None;
        }
        let docs = &*found.docs;
        let tens = tens(column.values.decimals()?);
        let bounds = (0..column.values.block_count()).map(|block| column.values.bounds(block));
        let (least, most) = bounds
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(least, most), (first, last)| {
                (least.min(first), most.max(last))
            });
        // Each was a whole number when it was packed, but with the decimals of its own block. Beyond this, one
        // from a block with fewer can become the number beside it.
        if least.abs().max(most.abs()) * tens >= WHOLE {
            return None;
        }
        let least = (least * tens).round();
        let size = (most * tens).round() - least + 1.0;
        // A table that is much larger than the documents takes longer than sorting them.
        if size.is_nan() || size > MOST_NUMBERS.min(docs.len() as f64 * 8.0) {
            return None;
        }
        let mut counts = vec![0u32; size as usize];
        let words = found.words();
        let mut values = [0.0; BLOCK];
        for_wanted_values(column, words, docs.len(), ticks, |block, mut wanted| {
            column.values.read_block(block, &mut values);
            while wanted != 0 {
                let value = values[wanted.trailing_zeros() as usize];
                counts[((value * tens).round() - least) as usize] += 1;
                wanted &= wanted - 1;
            }
        });
        let keys = (0..).zip(counts).filter(|(_, count)| *count > 0);
        let value = |at: u32| (least + f64::from(at)) / tens;
        let keys: Keys = keys.map(|(at, count)| (value(at), u64::from(count))).collect();
        Some(Self {
            docs: docs.len(),
            with_value: with_value(column, words),
            lowest: keys.first().map_or(f64::INFINITY, |key| key.0),
            highest: keys.last().map_or(f64::NEG_INFINITY, |key| key.0),
            keys,
            names: Names::None,
        })
    }

    /// Counts numbers in buckets or periods. A block whose values are all in one is not unpacked.
    fn of_blocks(
        column: &OwnColumn<'_>,
        found: &Found<'_>,
        classes: &Classes,
        most: f64,
        clock: &Clock,
    ) -> Self {
        let ticks = &Ticks::new(clock);
        let (docs, words) = (&*found.docs, found.words());
        let mut tally = Self { docs: docs.len(), ..Self::default() };
        let mut values = [0.0; BLOCK];
        // The number of the first class, and the count of each from there on.
        let (first, count) = match classes {
            Classes::Period(period, _, days) => {
                let first = days.first().copied();
                let first = first.unwrap_or_else(|| period.of(column.values.least()) as f64);
                (first, classes.key(most) - first + 1.0)
            }
            Classes::Ranges(edges) => (0.0, edges.len() as f64 + 1.0),
            Classes::Value => return tally,
        };
        if count > MOST_PERIODS {
            // Hours of hundreds of years, of which most have no document.
            let mut reader = column.reader();
            let values = |doc, out: &mut Vec<f64>| out.extend(reader.read(doc));
            let sort = |found: &mut [f64]| sort_shared(found, clock);
            return Self::one_by_one(docs.iter(), classes, sort, ticks, values);
        }
        let mut counts = vec![0u64; count as usize];
        for block in ticks.each(0..column.values.block_count()) {
            let mut wanted = words.block(block) & column.present_in(block);
            if wanted == 0 {
                continue;
            }
            let count = wanted.count_ones();
            tally.with_value += u64::from(count);
            let (least, most) = column.values.bounds(block);
            let key = classes.key(least);
            let is_one = key.to_bits() == classes.key(most).to_bits();
            let is_known = tally.lowest <= least && most <= tally.highest;
            if is_known {
                if is_one {
                    counts[(key - first) as usize] += u64::from(count);
                    continue;
                }
                if let Classes::Ranges(edges) = classes {
                    if edges.len() <= EDGES_AT_ONCE {
                        // Those from each edge on. All are at least in the lowest range.
                        let mut from = [0; EDGES_AT_ONCE + 1];
                        let add = |edge: usize, count| from[edge] = count;
                        if column.values.count_from(block, edges, wanted, add).is_some() {
                            counts[0] += u64::from(count - from[0]);
                            for edge in 0..edges.len() {
                                counts[edge + 1] += u64::from(from[edge] - from[edge + 1]);
                            }
                            continue;
                        }
                    }
                }
            }
            column.values.read_block(block, &mut values);
            while wanted != 0 {
                let value = values[wanted.trailing_zeros() as usize];
                wanted &= wanted - 1;
                tally.lowest = tally.lowest.min(value);
                tally.highest = tally.highest.max(value);
                counts[(classes.key(value) - first) as usize] += 1;
            }
        }
        let keys = counts.into_iter().enumerate().filter(|(_, count)| *count > 0);
        tally.keys = keys.map(|(at, count)| (first + at as f64, count)).collect();
        tally
    }

    /// Counts a field in the documents at some places of a table in memory.
    pub(crate) fn of_table(
        table: &Table,
        places: &[u32],
        wanted: &OwnCount,
        ticks: &Ticks<'_>,
    ) -> Self {
        let Some(field) = table.field(wanted.field()) else {
            return Self { docs: places.len() as u64, ..Self::default() };
        };
        // An empty range, as there is no table for a few values.
        let classes = Classes::of(&wanted.by, 1.0, 0.0);
        let sort = |keys: &mut [f64]| ticks.sort(keys, f64::total_cmp);
        let mut tally = Self::one_by_one(places.iter(), &classes, sort, ticks, |&place, out| {
            out.extend(field.of(place as usize));
        });
        if wanted.kind == FieldKind::Text {
            let mut texts: Vec<(&str, u64)> = Vec::with_capacity(tally.keys.len());
            texts.extend(tally.keys.iter().map(|&(at, n)| (field.texts.text(at as usize), n)));
            ticks.sort(&mut texts, Ord::cmp);
            tally.keys = (0..).zip(&texts).map(|(at, (_, n))| (f64::from(at), *n)).collect();
            let texts = ticks.each(texts.iter()).map(|(text, _)| (*text).to_owned());
            tally.names = Names::Memory(texts.collect());
        }
        tally
    }
}

/// Calls `each` with every block that has values of the documents, and a bit for each such value. `count`
/// is how many documents there are.
fn for_wanted_values(
    column: &OwnColumn<'_>,
    words: &Words,
    count: u64,
    ticks: &Ticks<'_>,
    mut each: impl FnMut(usize, u128),
) {
    let Some(ends) = column.ends else {
        for block in ticks.each(0..column.values.block_count()) {
            let wanted = words.block(block) & column.present_in(block);
            if wanted != 0 {
                each(block, wanted);
            }
        }
        return;
    };
    let all = |block: usize| match column.values.len() - block * BLOCK {
        len if len < BLOCK => (1 << len) - 1,
        _ => u128::MAX,
    };
    if count == u64::from(column.docs) {
        ticks.each(0..column.values.block_count()).for_each(|block| each(block, all(block)));
        return;
    }
    let (mut here, mut wanted) = (0, 0u128);
    let mut of_docs = [0.0; BLOCK];
    let mut before = 0;
    for block in ticks.each(0..ends.block_count()) {
        let mut docs = words.block(block) & column.present_in(block);
        if docs != 0 {
            ends.read_block(block, &mut of_docs);
        }
        while docs != 0 {
            let doc = docs.trailing_zeros() as usize;
            docs &= docs - 1;
            let mut start = if doc == 0 { before } else { of_docs[doc - 1] as usize };
            let end = of_docs[doc] as usize;
            while start < end {
                if start / BLOCK != here {
                    if wanted != 0 {
                        each(here, wanted);
                    }
                    (here, wanted) = (start / BLOCK, 0);
                }
                let (first, count) = (start % BLOCK, (end - start).min(BLOCK - start % BLOCK));
                wanted |= u128::MAX >> (BLOCK - count) << first;
                start += count;
            }
        }
        before = ends.bounds(block).1 as usize;
    }
    if wanted != 0 {
        each(here, wanted);
    }
}

/// How many of the documents have a value.
fn with_value(column: &OwnColumn<'_>, words: &Words) -> u64 {
    let blocks = 0..(column.docs as usize).div_ceil(BLOCK);
    let found = blocks.map(|block| words.block(block) & column.present_in(block));
    found.map(|bits| u64::from(bits.count_ones())).sum()
}

/// The first `limit` by how common they are, then in order. `cmp` compares two keys.
fn most_common<K: Copy>(
    keys: Vec<(K, u64)>,
    limit: usize,
    ticks: &Ticks<'_>,
    cmp: impl Fn(&K, &K) -> Ordering,
) -> Vec<(K, u64)> {
    ticks.first(keys, limit, |a, b| b.1.cmp(&a.1).then_with(|| cmp(&a.0, &b.0)))
}

/// The keys of all tallies in order, with the sums of their counts.
fn merge_numbers(tallies: &[Tally<'_>], ticks: &Ticks<'_>) -> Keys {
    if let [one] = tallies {
        return one.keys.clone();
    }
    let mut all: Keys = tallies.iter().flat_map(|tally| &tally.keys).copied().collect();
    // Finds the parts that are in order, and merges them.
    let order = |a: &(f64, u64), b: &(f64, u64)| a.0.total_cmp(&b.0);
    let long = all.len() > LONG;
    crate::sort::stable_by(&mut all, |a, b| {
        if long {
            ticks.tick(1);
        }
        order(a, b)
    });
    all.dedup_by(|next, kept| {
        let same = next.0.to_bits() == kept.0.to_bits();
        kept.1 += if same { next.1 } else { 0 };
        same
    });
    all
}

/// As `merge_numbers`, for texts.
fn merge_texts<'t>(tallies: &'t [Tally<'_>], clock: &Clock) -> Vec<(&'t [u8], u64)> {
    let ticks = &Ticks::new(clock);
    let mut all: Vec<(&[u8], u64)> =
        Vec::with_capacity(tallies.iter().map(|tally| tally.keys.len()).sum());
    for tally in tallies {
        for keys in tally.keys.chunks(TURNS) {
            ticks.look();
            all.extend(keys.iter().map(|&(key, n)| (tally.names.get(key), n)));
        }
    }
    let order = |a: &(&[u8], u64), b: &(&[u8], u64)| a.0.cmp(b.0);
    #[cfg(target_family = "wasm")]
    {
        crate::sort::stable_by(&mut all, order);
    }
    #[cfg(not(target_family = "wasm"))]
    if all.len() > LONG {
        all.par_sort_by(clock.counted(order));
    } else {
        all.par_sort_by(order);
    }
    all.dedup_by(|next, kept| {
        let same = next.0 == kept.0;
        kept.1 += if same { next.1 } else { 0 };
        same
    });
    all
}

/// Adds up the tallies of all places. `having` counts the documents of the search that a filter lets
/// through; it is only asked when documents have several values and some are left out.
pub(crate) fn finish(
    wanted: &OwnCount,
    tallies: &[Tally<'_>],
    having: impl Fn(&OwnFilter) -> u64,
    clock: &Clock,
) -> FieldCounts {
    let ticks = &Ticks::new(clock);
    let sum = |of: fn(&Tally<'_>) -> u64| tallies.iter().map(of).sum::<u64>();
    let (docs, with_value) = (sum(|t| t.docs), sum(|t| t.with_value));
    let mut counts = FieldCounts { without_value: docs - with_value, ..FieldCounts::default() };
    let value = |number: f64| to_value(wanted.kind, number);
    if wanted.kind.has_ranges() && with_value > 0 {
        let lowest = tallies.iter().map(|t| t.lowest).fold(f64::INFINITY, f64::min);
        let highest = tallies.iter().map(|t| t.highest).fold(f64::NEG_INFINITY, f64::max);
        (counts.lowest, counts.highest) = (Some(value(lowest)), Some(value(highest)));
    }
    // How many different ones there are, and what the listed ones count.
    let (all, all_sum, shown_sum, shown);
    match &wanted.by {
        By::Value if wanted.kind == FieldKind::Text => {
            let (top, texts): (Vec<(&[u8], u64)>, _);
            if let [one] = tallies {
                // Reads only the texts that are listed.
                (texts, all_sum) = (one.keys.len(), one.keys.iter().map(|k| k.1).sum::<u64>());
                let keys = most_common(one.keys.clone(), wanted.limit, ticks, f64::total_cmp);
                top = keys.into_iter().map(|(key, n)| (one.names.get(key), n)).collect();
            } else {
                let merged = merge_texts(tallies, clock);
                (texts, all_sum) = (merged.len(), merged.iter().map(|k| k.1).sum());
                top = most_common(merged, wanted.limit, ticks, Ord::cmp);
            }
            all = texts;
            shown_sum = top.iter().map(|k| k.1).sum::<u64>();
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            shown = OwnFilter::any_text(wanted, top.iter().map(|k| text(k.0)));
            let list = top
                .iter()
                .map(|(t, count)| ValueCount { value: text_value(&text(t)), count: *count });
            counts.values = Some(list.collect());
        }
        By::Value => {
            let merged = merge_numbers(tallies, ticks);
            (all, all_sum) = (merged.len(), merged.iter().map(|k| k.1).sum());
            let top = most_common(merged, wanted.limit, ticks, f64::total_cmp);
            shown_sum = top.iter().map(|k| k.1).sum();
            shown = OwnFilter::any_number(wanted, top.iter().map(|k| (k.0, k.0)));
            let list = top.iter().map(|&(key, count)| ValueCount { value: value(key), count });
            counts.values = Some(list.collect());
        }
        By::Ranges(edges) => {
            let mut of_range = vec![0; edges.len() + 1];
            for (key, count) in merge_numbers(tallies, ticks) {
                of_range[key as usize] = count;
            }
            let edge = |at: usize| edges.get(at).map(|&edge| value(f64::from_bits(edge)));
            let range = |(at, count): (usize, u64)| RangeCount {
                from: at.checked_sub(1).and_then(edge),
                to: edge(at),
                count,
            };
            counts.ranges = Some(of_range.into_iter().enumerate().map(range).collect());
            return counts;
        }
        By::Period(period) => {
            let mut merged = merge_numbers(tallies, ticks);
            (all, all_sum) = (merged.len(), merged.iter().map(|k| k.1).sum());
            // The latest are the ones that a caller looks for first.
            merged.drain(..merged.len().saturating_sub(wanted.limit));
            shown_sum = merged.iter().map(|k| k.1).sum();
            let span = |key: f64| (period.start(key as i64), period.start(key as i64 + 1));
            let spans = merged.iter().map(|k| span(k.0)).map(|(from, to)| (from, to.next_down()));
            shown = OwnFilter::any_number(wanted, spans);
            let range = |&(key, count): &(f64, u64)| {
                let end = |at: f64| is_in_calendar(at).then(|| value(at));
                let (from, to) = span(key);
                RangeCount { from: end(from), to: end(to), count }
            };
            counts.ranges = Some(merged.iter().map(range).collect());
        }
    }
    let listed = all.min(wanted.limit);
    if listed < all {
        let documents = if all_sum == with_value { shown_sum } else { having(&shown) };
        counts.left_out =
            LeftOut { values: (all - listed) as u64, documents: with_value - documents };
    }
    counts
}

/// How many of the documents `docs` of a segment a filter lets through.
pub(crate) fn having(
    seg: &MmapSegment,
    docs: &RoaringBitmap,
    filter: &OwnFilter,
    ticks: &Ticks<'_>,
) -> u64 {
    narrow(seg, std::slice::from_ref(filter), Some(std::borrow::Cow::Borrowed(docs)), ticks).len()
}
