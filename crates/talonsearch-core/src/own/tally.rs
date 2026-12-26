//! Counts the values of own fields in the documents that a search found.
//!
//! Each segment, and the documents in memory, count for themselves (`Tally`). `finish` adds these up and
//! picks what the answer lists, so every count is that of all documents.

use super::bits::{len, Words};
use super::counts::{to_value, By, FieldCounts, LeftOut, OwnCount, RangeCount, ValueCount};
use super::file::OwnColumn;
use super::filter::OwnFilter;
use super::segment::narrow;
use super::table::Table;
use super::FieldKind;
use crate::column::BLOCK;
use crate::segment::MmapSegment;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::cmp::Ordering;

/// Of a field with at most so many different values, the documents of each value are counted. With
/// more it is quicker to look at the value of each document.
const SETS_TO_READ: usize = 64;
/// One document by itself costs about as much as so many in a row.
const ALONE: u64 = 16;

/// Periods that get a table with a count for each.
const MOST_PERIODS: f64 = 1e6;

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
    Period(super::values::Period),
}

impl Classes {
    fn of(by: &By) -> Self {
        match by {
            By::Value => Self::Value,
            By::Ranges(edges) => {
                Self::Ranges(edges.iter().map(|&edge| f64::from_bits(edge)).collect())
            }
            By::Period(period) => Self::Period(*period),
        }
    }

    #[inline]
    fn key(&self, value: f64) -> f64 {
        match self {
            Self::Value => value,
            Self::Ranges(edges) => edges.partition_point(|&edge| edge <= value) as f64,
            Self::Period(period) => period.of(value) as f64,
        }
    }
}

/// Puts equal keys together.
fn add_up(mut found: Vec<f64>) -> Keys {
    if found.len() > 50_000 {
        found.par_sort_unstable_by(f64::total_cmp);
    } else {
        found.sort_unstable_by(f64::total_cmp);
    }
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
    /// Counts one document after another. `values` gives those of the next one.
    fn one_by_one<T>(
        docs: impl Iterator<Item = T>,
        classes: &Classes,
        mut values: impl FnMut(T, &mut Vec<f64>),
    ) -> Self {
        let (mut tally, mut found, mut of_doc) = (Self::default(), Vec::new(), Vec::new());
        for doc in docs {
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
        tally.keys = add_up(found);
        tally
    }

    /// Counts a field in the documents `docs` of a segment.
    pub(crate) fn of_segment(
        seg: &'a MmapSegment,
        docs: &RoaringBitmap,
        wanted: &OwnCount,
    ) -> Self {
        let Some(column) = seg.own().and_then(|own| own.field(wanted.field)) else {
            return Self::default();
        };
        let classes = Classes::of(&wanted.by);
        let is_text = column.kind() == FieldKind::Text;
        let names = if is_text { Names::Stored(Box::new(column)) } else { Names::None };
        let is_few = docs.len() * ALONE <= u64::from(column.docs);
        let use_sets = column.set_count().is_some_and(|sets| sets <= SETS_TO_READ || !is_text);
        // Several values of a document can be in one bucket.
        let is_apart = column.ends.is_none() || matches!(classes, Classes::Value);
        let tally = if is_few || !is_apart {
            let mut reader = column.reader();
            Self::one_by_one(docs.iter(), &classes, |doc, out| out.extend(reader.read(doc)))
        } else if use_sets {
            Self::of_sets(&column, docs, &classes)
        } else if is_text {
            Self::of_texts(&column, docs)
        } else if column.ends.is_some() || matches!(classes, Classes::Value) {
            let mut reader = column.reader();
            Self::one_by_one(docs.iter(), &classes, |doc, out| out.extend(reader.read(doc)))
        } else {
            Self::of_blocks(&column, docs, &classes)
        };
        Self { names, ..tally }
    }

    /// Counts the documents of each value, which are stored.
    fn of_sets(column: &OwnColumn<'_>, docs: &RoaringBitmap, classes: &Classes) -> Self {
        let mut tally = Self { docs: docs.len(), ..Self::default() };
        let has_all = docs.len() == u64::from(column.docs);
        let words = Words::of(docs, column.docs);
        column.for_each_set(|value, set| {
            let count = if has_all { len(set) } else { words.count_in(set) };
            if count > 0 {
                tally.lowest = tally.lowest.min(value);
                tally.highest = value;
                add_last(&mut tally.keys, classes.key(value), count);
            }
        });
        tally.with_value = if column.ends.is_none() {
            tally.keys.iter().map(|(_, count)| count).sum()
        } else {
            with_value(column, &words)
        };
        tally
    }

    /// Counts texts, each at its place in a table.
    fn of_texts(column: &OwnColumn<'_>, docs: &RoaringBitmap) -> Self {
        let mut counts = vec![0u32; column.text_count().unwrap_or(0)];
        let words = Words::of(docs, column.docs);
        let mut values = [0.0; BLOCK];
        if let Some(ends) = column.ends {
            let mut ends = crate::column::Reader::new(ends);
            let mut reader = crate::column::Reader::new(column.values);
            let mut start = 0;
            for doc in 0..column.docs as usize {
                let end = ends.get(doc) as usize;
                if words.0[doc / 64] >> (doc % 64) & 1 == 1 {
                    (start..end).for_each(|at| counts[reader.get(at) as usize] += 1);
                }
                start = end;
            }
        } else {
            for block in 0..column.values.block_count() {
                let mut wanted = words.block(block) & column.present_in(block);
                if wanted == 0 {
                    continue;
                }
                let (least, most) = column.values.bounds(block);
                if least.to_bits() == most.to_bits() {
                    counts[least as usize] += wanted.count_ones();
                    continue;
                }
                column.values.read_block(block, &mut values);
                if wanted == u128::MAX {
                    for &value in &values {
                        counts[value as usize] += 1;
                    }
                    continue;
                }
                while wanted != 0 {
                    counts[values[wanted.trailing_zeros() as usize] as usize] += 1;
                    wanted &= wanted - 1;
                }
            }
        }
        let with_value = with_value(column, &words);
        let keys = (0..).zip(counts).filter(|(_, count)| *count > 0);
        let keys = keys.map(|(place, count)| (f64::from(place), u64::from(count))).collect();
        Self { docs: docs.len(), with_value, keys, ..Self::default() }
    }

    /// Counts numbers in buckets or periods. A block whose values are all in one is not unpacked.
    fn of_blocks(column: &OwnColumn<'_>, docs: &RoaringBitmap, classes: &Classes) -> Self {
        let mut tally = Self { docs: docs.len(), ..Self::default() };
        let words = Words::of(docs, column.docs);
        let mut values = [0.0; BLOCK];
        // Of a period from the first one on.
        let bounds = (0..column.values.block_count()).map(|block| column.values.bounds(block));
        let (least, most) = bounds
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(least, most), (first, last)| {
                (least.min(first), most.max(last))
            });
        let first = classes.key(least);
        if classes.key(most) - first > MOST_PERIODS {
            // Hours of thousands of years, of which most have no document.
            let mut reader = column.reader();
            let values = |doc, out: &mut Vec<f64>| out.extend(reader.read(doc));
            return Self::one_by_one(docs.iter(), classes, values);
        }
        let mut counts: Vec<u64> = Vec::new();
        let mut add = |key: f64, count: u32| {
            let at = (key - first) as usize;
            if at >= counts.len() {
                counts.resize(at + 1, 0);
            }
            counts[at] += u64::from(count);
        };
        for block in 0..column.values.block_count() {
            let mut wanted = words.block(block) & column.present_in(block);
            if wanted == 0 {
                continue;
            }
            tally.with_value += u64::from(wanted.count_ones());
            let (least, most) = column.values.bounds(block);
            let key = classes.key(least);
            let is_one = key.to_bits() == classes.key(most).to_bits();
            let is_known = tally.lowest <= least && most <= tally.highest;
            if is_one && is_known {
                add(key, wanted.count_ones());
                continue;
            }
            column.values.read_block(block, &mut values);
            while wanted != 0 {
                let value = values[wanted.trailing_zeros() as usize];
                wanted &= wanted - 1;
                tally.lowest = tally.lowest.min(value);
                tally.highest = tally.highest.max(value);
                add(if is_one { key } else { classes.key(value) }, 1);
            }
        }
        let keys = counts.into_iter().enumerate().filter(|(_, count)| *count > 0);
        tally.keys = keys.map(|(at, count)| (first + at as f64, count)).collect();
        tally
    }

    /// Counts a field in the documents at some places of a table in memory.
    pub(crate) fn of_table(table: &Table, places: &[u32], wanted: &OwnCount) -> Self {
        let Some(field) = table.field(wanted.field) else {
            return Self { docs: places.len() as u64, ..Self::default() };
        };
        let mut tally = Self::one_by_one(places.iter(), &Classes::of(&wanted.by), |&place, out| {
            out.extend(field.of(place as usize));
        });
        if wanted.kind == FieldKind::Text {
            let mut texts: Vec<(&str, u64)> = Vec::with_capacity(tally.keys.len());
            texts.extend(tally.keys.iter().map(|&(at, n)| (field.texts.text(at as usize), n)));
            texts.sort_unstable();
            tally.keys = (0..).zip(&texts).map(|(at, (_, n))| (f64::from(at), *n)).collect();
            tally.names = Names::Memory(texts.iter().map(|(text, _)| (*text).to_owned()).collect());
        }
        tally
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
    mut keys: Vec<(K, u64)>,
    limit: usize,
    cmp: impl Fn(&K, &K) -> Ordering,
) -> Vec<(K, u64)> {
    let order = |a: &(K, u64), b: &(K, u64)| b.1.cmp(&a.1).then_with(|| cmp(&a.0, &b.0));
    if keys.len() > limit {
        keys.select_nth_unstable_by(limit, order);
        keys.truncate(limit);
    }
    keys.sort_unstable_by(order);
    keys
}

/// The keys of all tallies in order, with the sums of their counts.
fn merge_numbers(tallies: &[Tally<'_>]) -> Keys {
    if let [one] = tallies {
        return one.keys.clone();
    }
    let mut all: Keys = tallies.iter().flat_map(|tally| &tally.keys).copied().collect();
    // Finds the parts that are in order, and merges them.
    all.sort_by(|a, b| a.0.total_cmp(&b.0));
    all.dedup_by(|next, kept| {
        let same = next.0.to_bits() == kept.0.to_bits();
        kept.1 += if same { next.1 } else { 0 };
        same
    });
    all
}

/// As `merge_numbers`, for texts.
fn merge_texts<'t>(tallies: &'t [Tally<'_>]) -> Vec<(&'t [u8], u64)> {
    let named = |tally: &'t Tally<'_>| tally.keys.iter().map(|&(key, n)| (tally.names.get(key), n));
    let mut all: Vec<(&[u8], u64)> = tallies.iter().flat_map(named).collect();
    all.par_sort_by(|a, b| a.0.cmp(b.0));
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
) -> FieldCounts {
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
                let keys = most_common(one.keys.clone(), wanted.limit, f64::total_cmp);
                top = keys.into_iter().map(|(key, n)| (one.names.get(key), n)).collect();
            } else {
                let merged = merge_texts(tallies);
                (texts, all_sum) = (merged.len(), merged.iter().map(|k| k.1).sum());
                top = most_common(merged, wanted.limit, Ord::cmp);
            }
            all = texts;
            shown_sum = top.iter().map(|k| k.1).sum::<u64>();
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            shown = OwnFilter::any_text(wanted, top.iter().map(|k| text(k.0)));
            let list =
                top.iter().map(|(t, count)| ValueCount { value: text(t).into(), count: *count });
            counts.values = Some(list.collect());
        }
        By::Value => {
            let merged = merge_numbers(tallies);
            (all, all_sum) = (merged.len(), merged.iter().map(|k| k.1).sum());
            let top = most_common(merged, wanted.limit, f64::total_cmp);
            shown_sum = top.iter().map(|k| k.1).sum();
            shown = OwnFilter::any_number(wanted, top.iter().map(|k| (k.0, k.0)));
            let list = top.iter().map(|&(key, count)| ValueCount { value: value(key), count });
            counts.values = Some(list.collect());
        }
        By::Ranges(edges) => {
            let mut of_range = vec![0; edges.len() + 1];
            for (key, count) in merge_numbers(tallies) {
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
            let mut merged = merge_numbers(tallies);
            (all, all_sum) = (merged.len(), merged.iter().map(|k| k.1).sum());
            // The latest are the ones that a caller looks for first.
            merged.drain(..merged.len().saturating_sub(wanted.limit));
            shown_sum = merged.iter().map(|k| k.1).sum();
            let span = |key: f64| (period.start(key as i64), period.start(key as i64 + 1));
            let spans = merged.iter().map(|k| span(k.0)).map(|(from, to)| (from, to.next_down()));
            shown = OwnFilter::any_number(wanted, spans);
            let range = |&(key, count): &(f64, u64)| {
                let (from, to) = span(key);
                RangeCount { from: Some(value(from)), to: Some(value(to)), count }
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
pub(crate) fn having(seg: &MmapSegment, docs: &RoaringBitmap, filter: &OwnFilter) -> u64 {
    narrow(seg, std::slice::from_ref(filter), Some(docs.clone())).len()
}
