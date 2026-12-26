//! Finds the documents of a segment that pass conditions on own fields.

use super::file::{OwnColumn, OwnFile};
use super::filter::{Check, OwnFilter};
use super::values::{empty_key, number_key, text_key, SortKey};
use super::FieldKind;
use crate::column::BLOCK;
use crate::segment::MmapSegment;
use roaring::RoaringBitmap;
use std::ops::Range;

/// One document by itself costs about as much as so many in a row of a column.
const ALONE: u64 = 32;
/// So few documents are looked at one by one also when there are sets, which are read whole.
const FEW: u64 = 512;
/// With more ranges than this, each value is looked up among them.
const RANGES_APART: usize = 4;

/// The column of a condition and the condition in its numbers. `None` when there is no such
/// field, so that no document may pass.
fn resolve<'a>(own: Option<&'a OwnFile>, filter: &OwnFilter) -> Option<(OwnColumn<'a>, Check)> {
    let column = own?.column_of(filter.field())?;
    let check = Check::new(filter, |text| column.find_text(text));
    Some((column, check))
}

/// Of the documents `among`, or of all, those that pass every condition on own fields.
pub(crate) fn narrow(
    seg: &MmapSegment,
    filters: &[OwnFilter],
    among: Option<RoaringBitmap>,
) -> RoaringBitmap {
    let docs = seg.meta.doc_count;
    let mut checks = Vec::with_capacity(filters.len());
    for filter in filters {
        let Some(found) = resolve(seg.own(), filter) else {
            return RoaringBitmap::new();
        };
        checks.push(found);
    }
    narrow_by(docs, checks, among)
}

/// As `narrow`, by conditions on columns of a segment with `docs` documents.
pub(super) fn narrow_by(
    docs: u32,
    mut checks: Vec<(OwnColumn<'_>, Check)>,
    among: Option<RoaringBitmap>,
) -> RoaringBitmap {
    // The cheap ones first, and those that leave out before those that let through nearly all.
    for is_first in [
        |(column, _): &(OwnColumn<'_>, Check)| column.has_sets(),
        |(_, check): &(OwnColumn<'_>, Check)| !check.is_exclusion(),
    ] {
        let (first, others): (Vec<_>, Vec<_>) = checks.into_iter().partition(is_first);
        checks = first;
        checks.extend(others);
    }
    let mut left = among;
    for (column, check) in checks {
        let span = left.as_ref().map_or(0..docs, |left| match (left.min(), left.max()) {
            (Some(first), Some(last)) => first..last + 1,
            _ => 0..0,
        });
        left = Some(match left {
            Some(left) if are_few(&left, &column, &span) => passing(&left, &column, &check),
            Some(left) if check.is_exclusion() => left - with_any(&column, &check, span),
            Some(left) => left & with(&column, &check, span),
            None if check.is_exclusion() => {
                let mut all = RoaringBitmap::new();
                all.insert_range(span.clone());
                all - with_any(&column, &check, span)
            }
            None => with(&column, &check, span),
        });
        if left.as_ref().is_some_and(RoaringBitmap::is_empty) {
            break;
        }
    }
    let mut left = left.unwrap_or_default();
    // Searches read it faster so, and it is kept in memory.
    left.optimize();
    left
}

/// Whether it is faster to look at these documents by themselves than at all in `span`.
fn are_few(docs: &RoaringBitmap, column: &OwnColumn<'_>, span: &Range<u32>) -> bool {
    docs.len() <= if column.has_sets() { FEW } else { u64::from(span.end - span.start) / ALONE }
}

fn passing(docs: &RoaringBitmap, column: &OwnColumn<'_>, check: &Check) -> RoaringBitmap {
    let mut reader = column.reader();
    let passes = docs.iter().filter(|&doc| check.passes(reader.read(doc)));
    RoaringBitmap::from_sorted_iter(passes).unwrap_or_default()
}

/// The documents that the conditions leave out, when all conditions only leave out some. `None` when one
/// cannot be answered so.
pub(crate) fn excluded(seg: &MmapSegment, filters: &[OwnFilter]) -> Option<RoaringBitmap> {
    let mut out = RoaringBitmap::new();
    for filter in filters {
        let (column, check) = resolve(seg.own(), filter).filter(|(_, c)| c.is_exclusion())?;
        out |= with_any(&column, &check, 0..seg.meta.doc_count);
    }
    Some(out)
}

/// The documents that have the wanted values. Also some outside of `span`, but none of those has to
/// be there.
fn with(column: &OwnColumn<'_>, check: &Check, span: Range<u32>) -> RoaringBitmap {
    if !check.wants_all() {
        return with_any(column, check, span);
    }
    let mut each = check.spans.iter().map(|&range| in_ranges(column, &[range], span.clone()));
    let mut left = each.next().unwrap_or_default();
    while !are_few(&left, column, &span) {
        let Some(docs) = each.next() else { return left };
        left &= docs;
    }
    passing(&left, column, check)
}

/// The documents that have one of the values, in `span` at least.
fn with_any(column: &OwnColumn<'_>, check: &Check, span: Range<u32>) -> RoaringBitmap {
    if column.has_sets() || check.spans.len() <= RANGES_APART {
        return in_ranges(column, &check.spans, span);
    }
    let mut found = Found::new(column, &span);
    // The places of texts are few enough for a table with one byte for each.
    let table = column.text_count().map(|texts| {
        let mut table = vec![0u8; texts];
        for &(from, to) in &check.spans {
            table[from as usize..=to as usize].fill(1);
        }
        table
    });
    let (first, last) = (check.spans[0].0, check.spans[check.spans.len() - 1].1);
    let mut values = [0.0; BLOCK];
    for (block, words) in found.blocks.clone().zip(found.words.as_chunks_mut::<2>().0) {
        let (least, most) = column.values.bounds(block);
        if most < first || least > last {
            continue;
        }
        let count = column.values.read_block(block, &mut values);
        for (at, &value) in values[..count].iter().enumerate() {
            let is_wanted = match &table {
                Some(table) => u64::from(table[value as usize]),
                None => u64::from(check.wants(value)),
            };
            words[at / 64] |= is_wanted << (at % 64);
        }
    }
    found.docs(column, span)
}

#[cfg(test)]
thread_local! {
    /// How often `in_ranges` looked through a column.
    static LOOKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The documents with a value in one of the ranges, in `span` at least.
fn in_ranges(column: &OwnColumn<'_>, ranges: &[(f64, f64)], span: Range<u32>) -> RoaringBitmap {
    #[cfg(test)]
    LOOKS.set(LOOKS.get() + 1);
    if column.has_sets() {
        let mut all = ranges.iter().flat_map(|&(from, to)| column.sets(from, to));
        let first = all.next().unwrap_or_default();
        return all.fold(first, |all, docs| all | docs);
    }
    let mut found = Found::new(column, &span);
    for &(from, to) in ranges {
        column.values.find_range(from, to, found.blocks.clone(), &mut found.words);
    }
    found.docs(column, span)
}

/// Which values of some blocks of a column are wanted.
struct Found {
    blocks: Range<usize>,
    /// Two for each block.
    words: Vec<u64>,
}

impl Found {
    /// For the blocks with the values of the documents in `span`.
    fn new(column: &OwnColumn<'_>, span: &Range<u32>) -> Self {
        let at = |doc: u32| match column.ends {
            Some(ends) => doc.checked_sub(1).map_or(0, |before| ends.get(before as usize) as usize),
            None => doc as usize,
        };
        let blocks = if span.is_empty() {
            0..0
        } else {
            at(span.start) / BLOCK..at(span.end).div_ceil(BLOCK)
        };
        Self { words: vec![0; blocks.len() * 2], blocks }
    }

    fn docs(self, column: &OwnColumn<'_>, span: Range<u32>) -> RoaringBitmap {
        let first = self.blocks.start * BLOCK;
        let Some(ends) = column.ends else {
            return to_docs(self.words, first, column.present());
        };
        // The document of a value is the first that ends after it.
        let mut docs = vec![0u64; (span.end.next_multiple_of(BLOCK as u32) / 64) as usize];
        let (mut block, mut at, mut doc_ends, mut count) = (0, 0, [0.0; BLOCK], 0);
        let mut least = 0;
        for (word, &bits) in self.words.iter().enumerate() {
            let mut bits = bits;
            while bits != 0 {
                let value = first + word * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if value < least {
                    // The document before has it too.
                    continue;
                }
                while at == count || doc_ends[count - 1] as usize <= value {
                    while block < ends.block_count() && ends.bounds(block).1 as usize <= value {
                        block += 1;
                    }
                    if block == ends.block_count() {
                        return to_docs(docs, 0, None);
                    }
                    (count, at) = (ends.read_block(block, &mut doc_ends), 0);
                    block += 1;
                }
                while doc_ends[at] as usize <= value {
                    at += 1;
                }
                least = doc_ends[at] as usize;
                let doc = (block - 1) * BLOCK + at;
                if let Some(word) = docs.get_mut(doc / 64) {
                    *word |= 1 << (doc % 64);
                }
            }
        }
        to_docs(docs, 0, None)
    }
}

/// `words` has a bit for each document from `first` on. `present` has one byte for eight documents.
fn to_docs(mut words: Vec<u64>, first: usize, present: Option<&[u8]>) -> RoaringBitmap {
    if let Some(present) = present {
        let there = present.get(first / 8..).unwrap_or_default().chunks(8);
        for (word, there) in words.iter_mut().zip(there) {
            let mut bytes = [0; 8];
            bytes[..there.len()].copy_from_slice(there);
            *word &= u64::from_le_bytes(bytes);
        }
    }
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    RoaringBitmap::from_lsb0_bytes(first as u32, &bytes)
}

/// As `sort_key_of` a document. `None` when it cannot be read.
pub(crate) fn sort_key(own: &OwnFile, doc: u32) -> SortKey {
    let mut key = SortKey::default();
    for (part, field) in key.iter_mut().zip(own.order) {
        let Some(column) = field.and_then(|at| own.field(at)) else { continue };
        *part = match column.first_and_last(doc) {
            None => empty_key(column.kind()),
            Some((first, _)) if column.kind() == FieldKind::Text => {
                text_key(std::str::from_utf8(column.text(first as usize)).unwrap_or_default())
            }
            Some((_, last)) => number_key(Some(last)),
        };
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IndexSchema, TalonEngine};
    use serde_json::json;

    /// More values than a document can have rule every document out soon, without a look for the rest.
    #[test]
    fn all_of_many_values_stops_when_no_document_is_left() {
        let dir = std::env::temp_dir().join(format!("talon_own_all_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_value(json!({ "filters": { "n": "number" } })).unwrap();
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        let docs: Vec<_> =
            (0..5_000).map(|id| json!({ "id": id, "title": "x", "n": id })).collect();
        engine.upsert(engine.mapper().docs_from_value(docs.into()).unwrap()).unwrap();
        engine.flush_l0(1).unwrap();
        let wanted: Vec<u32> = (0..3_000).collect();
        let filter = engine.mapper().read_filter(json!({ "n": { "all": wanted } })).unwrap();
        let snap = engine.snap.load_full();
        LOOKS.set(0);
        assert!(narrow(&snap.segments[0], &filter.own, None).is_empty());
        assert!(LOOKS.get() <= 2, "looked {} times", LOOKS.get());
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The few documents that are left are read, instead of the whole column once more for each value.
    #[test]
    fn all_of_many_values_of_one_document_takes_few_looks() {
        let dir = std::env::temp_dir().join(format!("talon_own_all_one_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_value(json!({ "filters": { "n": "number" } })).unwrap();
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        let wanted: Vec<u32> = (0..900).collect();
        let mut docs: Vec<_> =
            (0..5_000).map(|id| json!({ "id": id, "title": "x", "n": [id, id + 1] })).collect();
        docs[4_000]["n"] = json!(wanted);
        engine.upsert(engine.mapper().docs_from_value(docs.into()).unwrap()).unwrap();
        engine.flush_l0(1).unwrap();
        let filter = engine.mapper().read_filter(json!({ "n": { "all": wanted } })).unwrap();
        let snap = engine.snap.load_full();
        LOOKS.set(0);
        let found = narrow(&snap.segments[0], &filter.own, None);
        assert_eq!(found.iter().collect::<Vec<_>>(), [4_000]);
        assert!(LOOKS.get() <= 2, "looked {} times", LOOKS.get());
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
