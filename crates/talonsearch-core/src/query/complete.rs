//! Completes the last word of a search while someone types it.
//!
//! The words come from the dictionary of stems, which is read in small pieces, so the first call
//! after opening is fast too. What is shown is read from the texts of documents that the search may
//! see, so it is never a word, or a form of one, that only others have.

use super::cursor::{PostingCursor, ScoredMeta};
use super::filter::resolve_filter_cached;
use super::{Part, PARALLEL_SEG_THRESHOLD};
use crate::analyzer::{irregular_singulars, is_irregular_plural, lowercase, Analyzer};
use crate::dict::{TermMeta, TermStringCache};
use crate::doc::{DocInput, FilterSpec};
use crate::memtable::L0Memtable;
use crate::schema::{IndexSchema, StemmerMode};
use crate::segment::{CachedFilter, MmapSegment, SegmentTombstones};
use bitpacking::{BitPacker, BitPacker4x};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::FxHashMap;
use std::sync::Arc;

/// Words of one segment that are looked at. The dictionary holds them in pieces of 1,024.
const MAX_WORDS: u32 = 65_536;
/// Documents of a word that are looked at to count it. More are estimated from these.
const STEPS: usize = 256;
/// Documents that one word is read from, at most.
const PLACES: usize = 4;
/// Bytes of a word that is completed. Work grows with the square of this, as a stem can end anywhere in it.
const MAX_TYPED: usize = 64;

/// Where a document is: the number of its index, that of its segment, or `MEMORY`, and its number there.
type Place = (usize, usize, u32);
const MEMORY: usize = usize::MAX;

/// A stem, in about how many documents that count it is, and some of them.
type Found = (String, f64, Vec<Place>);

/// The documents of a segment that the filter allows and that are not deleted.
fn allowed(seg: &MmapSegment, filter: &FilterSpec, deleted: &SegmentTombstones) -> RoaringBitmap {
    let range = |first, end| {
        let mut docs = RoaringBitmap::new();
        docs.insert_range(first..end);
        docs
    };
    let all = || range(0, seg.meta.doc_count);
    let docs = match resolve_filter_cached(seg, filter) {
        None => all(),
        Some(CachedFilter::Empty) => RoaringBitmap::new(),
        Some(CachedFilter::Range(first, last)) => range(first, last + 1),
        Some(CachedFilter::Bitmap(docs)) => RoaringBitmap::clone(&docs),
        Some(CachedFilter::Exclude(docs)) => all() - &*docs,
    };
    if deleted.is_empty() {
        return docs;
    }
    docs - &*deleted.to_roaring()
}

/// In about how many of the documents `allowed` a word is, and the first of them.
fn count(seg: &MmapSegment, allowed: &RoaringBitmap, word: TermMeta) -> (f64, Vec<u32>) {
    let bp = BitPacker4x::new();
    let mut cursor =
        PostingCursor::new(&seg.postings_mmap, ScoredMeta::with_global_idf(0, word, 1.0));
    let (mut doc, mut n, mut places) = (0, 0.0, Vec::new());
    for _ in 0..STEPS {
        let at = cursor.advance_to(bp, doc);
        // Most are allowed, and asking that first is faster.
        let next = if allowed.contains(at) { Some(at) } else { allowed.range(at..).next() };
        let Some(next) = next else {
            return (n, places);
        };
        doc = next;
        if next == at {
            n += 1.0;
            if places.len() < PLACES {
                places.push(at);
            }
            doc += 1;
        }
    }
    let share = n / allowed.rank(doc - 1) as f64;
    ((share * allowed.len() as f64).min(f64::from(word.df)), places)
}

/// The best words of a segment whose stem starts with one of `starts`, or is one of `short`.
fn in_segment(
    at: (usize, usize),
    seg: &MmapSegment,
    allowed: &RoaringBitmap,
    starts: &[String],
    short: &[String],
    want: usize,
) -> Vec<Found> {
    if allowed.is_empty() {
        return Vec::new();
    }
    let short = short.iter().filter_map(|stem| seg.dict.lookup_term(stem));
    let mut words: Vec<(u32, u32)> = short.map(|(tid, m)| (m.df, tid)).collect();
    for start in starts {
        let first = seg.dict.lower_bound(start.as_bytes());
        let end = seg.dict.lower_bound(&[start.as_bytes(), &[0xff]].concat());
        let end = end.min(first.saturating_add(MAX_WORDS));
        words.extend((first..end).map(|tid| (seg.dict.term_meta(tid).df, tid)));
    }
    words.sort_unstable_by(|a, b| b.cmp(a));
    let mut best: Vec<(f64, u32, Vec<u32>)> = Vec::with_capacity(want + 1);
    for (docs, tid) in words {
        let least = best.get(want - 1).map_or(0.0, |b| b.0);
        // Neither this word nor any after it is in more documents.
        if f64::from(docs) <= least {
            break;
        }
        let (n, places) = count(seg, allowed, seg.dict.term_meta(tid));
        if n > least {
            best.insert(best.partition_point(|b| b.0 >= n), (n, tid, places));
            best.truncate(want);
        }
    }
    let mut cache = TermStringCache::default();
    let found = best.into_iter().map(|(n, tid, places)| {
        let places = places.into_iter().map(|doc| (at.0, at.1, doc)).collect();
        (seg.dict.get_term_cached(tid, &mut cache).to_owned(), n, places)
    });
    found.collect()
}

/// The same of the documents in memory, all of them.
fn in_memory(
    index: usize,
    l0: &L0Memtable,
    filter: &FilterSpec,
    starts: &[String],
    short: &[String],
) -> Vec<Found> {
    if l0.is_empty() {
        return Vec::new();
    }
    let is_asked =
        |stem: &str| starts.iter().any(|s| stem.starts_with(s)) || short.iter().any(|s| s == stem);
    let mut found = Vec::new();
    for part in l0.read().iter() {
        for (stem, docs) in part.postings.iter().filter(|(stem, _)| is_asked(stem)) {
            let allowed = |&d: &u32| part.allows(d, filter);
            let docs = docs.iter().map(|&p| p.local_idx()).filter(allowed);
            let slots = docs.clone().map(|d| part.base + d);
            let places: Vec<Place> = slots.take(PLACES).map(|slot| (index, MEMORY, slot)).collect();
            if !places.is_empty() {
                found.push((stem.clone(), docs.count() as f64, places));
            }
        }
    }
    found
}

/// For each stem, the words in some texts that start with what was typed, and how often.
type Forms = FxHashMap<String, FxHashMap<String, u32>>;

fn read_forms(doc: &DocInput, typed: &str, analyzer: Analyzer, forms: &mut Forms) {
    for text in [&doc.title, &doc.code, &doc.body] {
        Analyzer::tokenize_raw_lower(text, |word, _| {
            if word.len() > typed.len() && word.starts_with(typed) {
                let known = forms.entry(analyzer.stem_lower(word).into_owned()).or_default();
                *known.entry(word.to_owned()).or_default() += 1;
            }
        });
    }
}

/// `q` with its last word completed, up to `limit` times.
pub(crate) fn complete(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    q: &str,
    filter: &FilterSpec,
    limit: usize,
) -> Vec<String> {
    let before = q.trim_end_matches(char::is_alphanumeric);
    let typed = lowercase(&q[before.len()..]);
    // A word can be missing in the field that `@title` asks for.
    if typed.chars().nth(1).is_none()
        || typed.len() > MAX_TYPED
        || before.trim_start().starts_with('@')
    {
        return Vec::new();
    }
    let analyzer = Analyzer::new(schema.stemmer);
    let english = schema.stemmer == StemmerMode::English;
    // Only the word `men` itself has the stem of `man`, and not a longer one like `mental`.
    let stem_of_start =
        |part: &str| (!english || !is_irregular_plural(part)).then(|| analyzer.stem_owned(part));
    let mut starts = vec![typed.clone()];
    // A stem can be shorter than what was typed, and end otherwise: `running` has the stem `run`,
    // `studying` has `studi`, `making` has `make`, `ability` has `abl`, `dying` has `die`, and
    // `skies` has `sky`. It can also lack accents: in German, `häuser` has the stem `haus`.
    let mut short = Vec::new();
    for end in typed.char_indices().map(|(at, _)| at).skip(2).chain([typed.len()]) {
        let part = &typed[..end];
        short.extend(stem_of_start(part));
        for (from, to) in [("", ""), ("", "e"), ("b", "bl"), ("y", "ie"), ("i", "y")] {
            short.extend(part.strip_suffix(from).map(|rest| format!("{rest}{to}")));
        }
    }
    // `people` has the stem of `person`.
    if english {
        short.extend(irregular_singulars(&typed).map(|one| analyzer.stem_owned(one)));
    }
    let longer = |stem: &String| *stem != typed && stem.chars().count() >= typed.chars().count();
    starts.extend(stem_of_start(&typed).filter(longer));
    // Or it would count twice.
    short.retain(|stem| !starts.iter().any(|start| stem.starts_with(start)));
    short.sort_unstable();
    short.dedup();

    let segments: Vec<_> = parts
        .iter()
        .enumerate()
        .flat_map(|(p, part)| {
            let segments = part.segments.iter().zip(part.tombstones).enumerate();
            segments.map(move |(s, (seg, deleted))| ((p, s), seg, deleted))
        })
        .collect();
    let one = |&(at, seg, deleted): &((usize, usize), &Arc<MmapSegment>, &SegmentTombstones)| {
        in_segment(at, seg, &allowed(seg, filter, deleted), &starts, &short, limit * 2)
    };
    let lists: Vec<Vec<Found>> = if segments.len() >= PARALLEL_SEG_THRESHOLD {
        segments.par_iter().map(one).collect()
    } else {
        segments.iter().map(one).collect()
    };
    // Each place with its number in its list, so that every segment and memory have their turn.
    let mut all: FxHashMap<String, (f64, Vec<(usize, Place)>)> = FxHashMap::default();
    let live = parts.iter().enumerate();
    let live = live.flat_map(|(p, part)| in_memory(p, part.l0, filter, &starts, &short));
    for (stem, n, places) in lists.into_iter().flatten().chain(live) {
        let known = all.entry(stem).or_default();
        known.0 += n;
        known.1.extend(places.into_iter().enumerate());
    }
    let mut all: Vec<_> = all.into_iter().collect();
    all.sort_unstable_by(|(a, (x, _)), (b, (y, _))| y.total_cmp(x).then_with(|| a.cmp(b)));

    let (mut forms, mut out) = (Forms::default(), Vec::new());
    for (stem, (_, places)) in &mut all {
        places.sort_by_key(|(nth, _)| *nth);
        for &(_, (index, segment, doc)) in places.iter().take(PLACES) {
            if forms.contains_key(stem) {
                break;
            }
            let doc = match parts[index].segments.get(segment) {
                Some(segment) => segment.get_doc_by_internal_id(doc),
                None => parts[index].l0.doc_at(doc),
            };
            if let Some(doc) = doc {
                read_forms(&doc, &typed, analyzer, &mut forms);
            }
        }
        // The most common form, and of two equally common ones the shorter.
        let known = forms.get(stem).into_iter().flatten();
        let best = known.min_by_key(|(word, n)| (std::cmp::Reverse(**n), word.len(), *word));
        out.extend(best.map(|(word, _)| format!("{before}{word}")));
        if out.len() == limit {
            break;
        }
    }
    out
}
