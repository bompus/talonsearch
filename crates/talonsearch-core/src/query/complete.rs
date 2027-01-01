//! Completes the last word of a search while someone types it.
//!
//! The words come from the dictionary of stems, which is read in small pieces, so the first call
//! after opening is fast too. What is shown is read from the texts of documents that the search may
//! see, so it is never a word, or a form of one, that only others have.

use super::cursor::{PostingCursor, ScoredMeta};
use super::filter::resolve_filter_cached;
use super::{has_work_for_threads, Part};
use crate::analyzer::{
    cjk_cluster_len, for_each_token_span, irregular_singulars, is_cjk, is_cjk_start,
    is_irregular_plural, lowercase, push_indexed, with_lower, words, words_grouped_cjk, Analyzer,
};
use crate::clock::{Clock, Ticks, LONG};
use crate::dict::{TermMeta, TermStringCache};
use crate::doc::{DocInput, FieldMask, FilterSpec, MAX_QUERY_BYTES};
use crate::fold::{is_mark, shown, with_ending};
use crate::keyed::{KeyedMap, KeyedSet};
use crate::mapping::DocMapper;
use crate::memtable::TableFilter;
use crate::packing::{BitPacker, BitPacker4x};
use crate::schema::{IndexSchema, StemmerMode};
use crate::segment::{CachedFilter, MmapSegment, SegmentTombstones};
use crate::text_query;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io;
use std::sync::Arc;

/// Words of one segment that are looked at. The dictionary holds them in pieces of 1,024. Of those in memory,
/// so many of the most common ones are kept.
const MAX_WORDS: u32 = 65_536;
/// Documents of a word that are looked at to count it. More are estimated from these.
const STEPS: usize = 256;
/// Bytes of the longest word that is shown. A text without spaces can be one word of many MB, which nobody means
/// by its first letters.
const LONGEST: usize = 1 << 16;
/// What such a count is for the clock.
const COUNT_STEPS: u32 = 8;
/// Most words that one segment names, and most times in one call that a segment counts a word that it has
/// not named. Codes that are each in one document would otherwise all be compared.
const MOST_NAMED: usize = 512;
const MOST_COUNTS: usize = 4_096;
/// Below this many counts, waking other threads takes longer.
const PARALLEL_COUNTS: usize = 128;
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
pub(super) fn allowed(
    seg: &MmapSegment,
    filter: &FilterSpec,
    deleted: &SegmentTombstones,
    ticks: &Ticks<'_>,
) -> RoaringBitmap {
    let range = |first, end| {
        let mut docs = RoaringBitmap::new();
        docs.insert_range(first..end);
        docs
    };
    let all = || range(0, seg.meta.doc_count);
    let docs = match resolve_filter_cached(seg, filter, ticks) {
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
pub(super) fn count(seg: &MmapSegment, allowed: &RoaringBitmap, word: TermMeta) -> (f64, Vec<u32>) {
    let bp = BitPacker4x::new();
    let mut cursor = PostingCursor::new(&seg.postings, ScoredMeta::with_global_idf(0, word, 1.0));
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

/// Like [`count`], but keeps advancing past `STEPS` while no allowed document has matched yet,
/// so a sparse or non-contiguous filter never reports zero when a match exists later in the list.
pub(super) fn count_any(
    seg: &MmapSegment,
    allowed: &RoaringBitmap,
    word: TermMeta,
    ticks: &Ticks<'_>,
) -> f64 {
    let bp = BitPacker4x::new();
    let mut cursor = PostingCursor::new(&seg.postings, ScoredMeta::with_global_idf(0, word, 1.0));
    let (mut doc, mut n, mut steps) = (0u32, 0.0f64, 0usize);
    while steps < STEPS || n == 0.0 {
        if steps >= STEPS {
            ticks.tick(1);
        }
        steps += 1;
        let at = cursor.advance_to(bp, doc);
        let next = if allowed.contains(at) { Some(at) } else { allowed.range(at..).next() };
        let Some(next) = next else {
            return n;
        };
        doc = next;
        if next == at {
            n += 1.0;
            doc += 1;
        }
    }
    let share = n / allowed.rank(doc - 1) as f64;
    (share * allowed.len() as f64).min(f64::from(word.df))
}

/// Like [`count_any`], but without a filter, skipping only deleted documents.
pub(super) fn count_live(
    seg: &MmapSegment,
    deleted: &SegmentTombstones,
    word: TermMeta,
    ticks: &Ticks<'_>,
) -> f64 {
    if deleted.is_empty() {
        return f64::from(word.df);
    }
    let bp = BitPacker4x::new();
    let mut cursor = PostingCursor::new(&seg.postings, ScoredMeta::with_global_idf(0, word, 1.0));
    let (mut doc, mut n, mut seen, mut steps) = (0u32, 0.0f64, 0u32, 0usize);
    while steps < STEPS || n == 0.0 {
        if steps >= STEPS {
            ticks.tick(1);
        }
        steps += 1;
        let at = cursor.advance_to(bp, doc);
        if at == u32::MAX {
            return n;
        }
        seen += 1;
        if !deleted.contains(at) {
            n += 1.0;
        }
        doc = at + 1;
    }
    let share = n / f64::from(seen);
    (share * f64::from(word.df)).min(f64::from(word.df))
}

/// The words of one segment that could complete the search, those that most documents have first.
struct Words<'a> {
    at: (usize, usize),
    seg: &'a MmapSegment,
    allowed: RoaringBitmap,
    /// In how many documents each is, deleted ones and those that the filter leaves out included, and
    /// its term ID. The first `next` are counted.
    all: Vec<(u32, u32)>,
    next: usize,
    /// The first `named` have been told, the most common first.
    counted: Vec<(f64, u32, Vec<u32>)>,
    named: usize,
    clock: &'a Clock,
}

/// The stems of the words of a segment that are spelled with `typed` at the start, of about `MAX_WORDS`
/// words at most: in how many documents each is, and its term ID.
fn spelled_from(seg: &MmapSegment, typed: &str, ticks: &Ticks<'_>) -> Vec<(u32, u32)> {
    let (infix, mut terms, mut words) = (seg.infix(), Vec::new(), 0);
    for block in infix.blocks_with_prefix(typed.as_bytes()) {
        ticks.tick(1);
        infix.for_each_in_block(block, typed.len()..usize::MAX, |word, spelling| {
            if word.starts_with(typed.as_bytes()) {
                terms.push(spelling.term());
                words += 1;
            }
        });
        if words >= MAX_WORDS {
            break;
        }
    }
    crate::sort::unstable(&mut terms);
    terms.dedup();
    terms.into_iter().map(|tid| (seg.dict().term_meta(tid).df, tid)).collect()
}

impl<'a> Words<'a> {
    /// Those whose stem starts with one of `starts`, or is one of `short`, or those that are spelled
    /// with `spelled` at the start.
    fn new(
        at: (usize, usize),
        seg: &'a MmapSegment,
        allowed: RoaringBitmap,
        starts: &[String],
        short: &[String],
        spelled: Option<&str>,
        clock: &'a Clock,
    ) -> Self {
        let mut all = Vec::new();
        if let Some(typed) = spelled.filter(|_| !allowed.is_empty()) {
            all = spelled_from(seg, typed, &Ticks::new(clock));
            crate::sort::unstable_by(&mut all, |a, b| b.cmp(a));
        } else if !allowed.is_empty() {
            let short = short.iter().filter_map(|stem| seg.dict().lookup_term(stem));
            all.extend(short.map(|(tid, m)| (m.df, tid)));
            for start in starts {
                let first = seg.dict().lower_bound(start.as_bytes());
                let end = seg.dict().lower_bound(&[start.as_bytes(), &[0xff]].concat());
                let end = end.min(first.saturating_add(MAX_WORDS));
                all.extend((first..end).map(|tid| (seg.dict().term_meta(tid).df, tid)));
            }
            crate::sort::unstable_by(&mut all, |a, b| b.cmp(a));
        }
        Self { at, seg, allowed, all, next: 0, counted: Vec::new(), named: 0, clock }
    }

    /// Tells more words, until the `want` most common are known.
    fn name(&mut self, want: usize) -> Vec<Found> {
        debug_assert!(want <= MOST_NAMED);
        // How many documents each of the `want` most common has, the least on top.
        let mut best: BinaryHeap<Reverse<OrderedCount>> = BinaryHeap::with_capacity(want + 1);
        let mut add = |n: f64| {
            best.push(Reverse(OrderedCount(n)));
            if best.len() > want {
                best.pop();
            }
            if best.len() < want {
                0.0
            } else {
                best.peek().map_or(0.0, |n| n.0 .0)
            }
        };
        let ticks = Ticks::new(self.clock);
        let mut least = self.counted.iter().fold(0.0, |_, w| add(w.0));
        while let Some(&(docs, tid)) = self.all.get(self.next) {
            // Neither this word nor any after it is in more documents.
            if f64::from(docs) <= least {
                break;
            }
            self.next += 1;
            ticks.tick(COUNT_STEPS);
            let (n, places) = count(self.seg, &self.allowed, self.seg.dict().term_meta(tid));
            if n > 0.0 {
                least = add(n);
                self.counted.push((n, tid, places));
            }
        }
        // No word that was counted now is in more documents than one named before.
        let rest = &mut self.counted[self.named..];
        let more = rest.len().min(want.saturating_sub(self.named));
        if more < rest.len() {
            crate::sort::select_nth_unstable_by(rest, more, |a, b| b.0.total_cmp(&a.0));
        }
        crate::sort::unstable_by(&mut rest[..more], |a, b| b.0.total_cmp(&a.0));
        let new = self.named..self.named + more;
        self.named = new.end;
        let mut cache = TermStringCache::default();
        let named = self.counted[new].iter().map(|(n, tid, places)| {
            (self.seg.dict().get_term_cached(*tid, &mut cache).to_owned(), *n, self.places(places))
        });
        named.collect()
    }

    fn places(&self, docs: &[u32]) -> Vec<Place> {
        docs.iter().map(|&doc| (self.at.0, self.at.1, doc)).collect()
    }

    /// No word that was not named is in more documents than this.
    fn most_unnamed(&self) -> f64 {
        let counted = self.counted[self.named..].iter().map(|w| w.0);
        counted.fold(self.all.get(self.next).map_or(0.0, |w| f64::from(w.0)), f64::max)
    }

    /// Counts a word that was not named.
    fn count(&self, stem: &str) -> (f64, Vec<Place>) {
        self.seg.dict().lookup_term(stem).map_or_else(Default::default, |(_, word)| {
            let (n, places) = count(self.seg, &self.allowed, word);
            (n, self.places(&places))
        })
    }
}

/// A count of documents, which is never NaN.
#[derive(PartialEq)]
struct OrderedCount(f64);

impl Eq for OrderedCount {}

impl Ord for OrderedCount {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl PartialOrd for OrderedCount {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// What is known of a word over all segments and memory.
#[derive(Default)]
struct Known {
    /// In about how many documents it is, of those in `segments` and memory.
    docs: f64,
    /// The segments that have counted it.
    segments: Vec<usize>,
    /// Each with its number in its segment, so that every segment and memory have their turn.
    places: Vec<(usize, Place)>,
}

impl Known {
    fn add(&mut self, docs: f64, places: Vec<Place>) {
        self.docs += docs;
        self.places.extend(places.into_iter().enumerate());
    }
}

/// The same of the documents in memory, each of which counts.
pub(super) fn in_memory(
    index: usize,
    &Part { l0, clock, .. }: &Part<'_>,
    filter: &FilterSpec,
    starts: &[String],
    short: &[String],
) -> Vec<Found> {
    if l0.is_empty() || (starts.is_empty() && short.is_empty()) {
        return Vec::new();
    }
    let is_asked = |stem: &str| {
        starts.iter().any(|s| stem.starts_with(s))
            || short.binary_search_by(|s| s.as_str().cmp(stem)).is_ok()
    };
    let mut found = Vec::new();
    let ticks = Ticks::new(clock);
    let keep_common = |words: &mut Vec<(&String, f64, Vec<Place>)>| {
        if words.len() > MAX_WORDS as usize {
            ticks.select(words, MAX_WORDS as usize, |a, b| {
                b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0))
            });
            words.truncate(MAX_WORDS as usize);
        }
    };
    for part in l0.read().iter() {
        let mut words = Vec::new();
        let filter = TableFilter::new(part, filter, &ticks);
        let count_one = |docs: &[crate::memtable::L0Posting]| {
            let allowed = |&d: &u32| {
                ticks.tick(1);
                part.allows(d, &filter)
            };
            let mut docs = docs.iter().map(|&p| p.local_idx()).filter(allowed);
            let places: Vec<Place> =
                docs.by_ref().take(PLACES).map(|d| (index, MEMORY, part.base + d)).collect();
            (!places.is_empty()).then(|| ((places.len() + docs.count()) as f64, places))
        };
        if starts.is_empty() {
            let mut prev: Option<&str> = None;
            for asked in short {
                if prev == Some(asked.as_str()) {
                    continue;
                }
                prev = Some(asked.as_str());
                ticks.tick(1);
                if let Some((stem, docs)) = part.postings.get_key_value(asked.as_str()) {
                    if let Some((count, places)) = count_one(docs) {
                        words.push((stem, count, places));
                        if words.len() == 2 * MAX_WORDS as usize {
                            keep_common(&mut words);
                        }
                    }
                }
            }
        } else {
            for (stem, docs) in &part.postings {
                ticks.tick(1);
                if is_asked(stem) {
                    if let Some((count, places)) = count_one(docs) {
                        words.push((stem, count, places));
                        if words.len() == 2 * MAX_WORDS as usize {
                            keep_common(&mut words);
                        }
                    }
                }
            }
        }
        keep_common(&mut words);
        found.extend(words.into_iter().map(|(stem, n, places)| (stem.clone(), n, places)));
    }
    found
}

/// For each stem that is `wanted`, the words in some texts that start with what was typed, and how often. A long
/// text can have millions of others.
type Forms = KeyedMap<String, KeyedMap<String, u32>>;

fn read_forms(
    doc: &DocInput,
    typed: &str,
    analyzer: Analyzer,
    wanted: &KeyedMap<String, Known>,
    forms: &mut Forms,
    ticks: &Ticks<'_>,
) {
    for text in [&doc.title, &doc.heading, &doc.code, &doc.body] {
        for_each_token_span(text, ticks, |_, start, end| {
            let written = &text[start..end];
            if written.len() > LONGEST {
                return true;
            }
            with_lower(written, |word| {
                if word.len() > typed.len() && word.starts_with(typed) {
                    let stem = analyzer.stem_lower(word);
                    if wanted.contains_key(&*stem) {
                        let known = forms.entry(stem.into_owned()).or_default();
                        *known.entry(shown(written)).or_default() += 1;
                    }
                }
            });
            true
        });
    }
}

/// The start of a word as it was typed, and without its accents.
struct Accents<'a> {
    plain: &'a str,
    typed: String,
}

impl Accents<'_> {
    /// 0 for a word that has the accents that were typed, 1 for one that has some there, and 2 for one
    /// without. Someone who types none can mean any.
    fn fit(&self, word: &str) -> u8 {
        if self.typed == self.plain || word.starts_with(&self.typed) {
            return 0;
        }
        // Not every letter with an accent can be one character.
        let is_plain = |rest: &str| !rest.starts_with(is_mark);
        1 + u8::from(word.strip_prefix(self.plain).is_some_and(is_plain))
    }
}

/// Whether a word that starts with `typed` can have a stem that does not start as `typed` or a piece of
/// it does.
fn starts_otherwise(stemmer: StemmerMode, typed: &str) -> bool {
    match stemmer {
        // It loses its article or a conjunction, as `العالم` does, or a prefix, as `bermain` does. Serbian
        // stems are in Latin letters, also those of words in Cyrillic ones.
        StemmerMode::Arabic | StemmerMode::Indonesian | StemmerMode::Serbian => true,
        // The stem of `mueller` has no `e`, and with a `b` behind it, `ausgeue` has one less too.
        StemmerMode::German => {
            let with_b = format!("{typed}b");
            with_ending(&with_b, stemmer) != with_b
        }
        // The stem of `हिन्दी` starts with `हिं`, so `हिन` can go on otherwise too.
        StemmerMode::Hindi => {
            with_ending(typed, stemmer) != typed
                || typed.trim_end_matches('\u{94d}').ends_with(['ङ', 'ञ', 'ण', 'न', 'म'])
        }
        _ => false,
    }
}

/// `q` with its last word completed, up to `limit` times.
pub(crate) fn complete<'a>(
    parts: &[Part<'a>],
    schema: &IndexSchema,
    q: &str,
    filter: &FilterSpec,
    limit: usize,
) -> io::Result<Vec<String>> {
    parts.iter().flat_map(|p| p.segments).try_for_each(|s| s.check_filter(filter))?;
    let Some(clock) = parts.first().map(|p| p.clock) else { return Ok(Vec::new()) };
    if q.len() > MAX_QUERY_BYTES {
        return Ok(Vec::new());
    }
    // The last word, unless something follows it.
    let written = words_grouped_cjk(q).last().filter(|word| q.ends_with(word)).unwrap_or("");
    let before = &q[..q.len() - written.len()];
    // A letter with its marks can take several times the bytes of the plain one.
    if written.len() > 16 * MAX_TYPED {
        return Ok(Vec::new());
    }
    let typed = lowercase(written);
    // A word can be missing in the field that `@title` asks for.
    let in_field = || {
        q.contains('@')
            && text_query::read(q, &DocMapper::new(schema)).last_fields != FieldMask::All
    };
    if typed.chars().nth(1).is_none() || typed.len() > MAX_TYPED || in_field() {
        return Ok(Vec::new());
    }
    let accents = Accents { plain: &typed, typed: shown(written) };
    if !written.is_ascii()
        && written.chars().next().is_some_and(is_cjk)
        && cjk_cluster_len(written) < written.len()
    {
        return complete_cjk(parts, before, written, &typed, &accents, filter, limit, clock);
    }
    let analyzer = Analyzer::new(schema.language);
    let english = schema.language == StemmerMode::English;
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
    // Where a stem can start otherwise than its word, the words are looked for by their spelling.
    let spelled = starts_otherwise(schema.language, &typed).then_some(typed.as_str());
    if spelled.is_some() {
        starts.clear();
        let words = parts
            .iter()
            .flat_map(|part| part.l0.words(part.clock, |word| word.starts_with(&typed)));
        short = words.map(|word| analyzer.stem_owned(&word)).collect();
    }
    crate::sort::unstable(&mut short);
    short.dedup();

    let has_segments = parts.iter().any(|p| !p.segments.is_empty());
    let mut want =
        if cfg!(target_family = "wasm") && !has_segments { MOST_NAMED } else { limit * 2 };
    let (mut segments, mut named, many): (Vec<Words<'_>>, Vec<Vec<Found>>, bool) = {
        let segments: Vec<_> = parts
            .iter()
            .enumerate()
            .flat_map(|(p, part)| {
                let segments = part.segments.iter().zip(part.tombstones).enumerate();
                segments.map(move |(s, (seg, deleted))| ((p, s), seg, deleted))
            })
            .collect();
        let start =
            |&(at, seg, deleted): &((usize, usize), &'a Arc<MmapSegment>, &SegmentTombstones)| {
                let part_filter = parts[at.0].filter_for(filter);
                let mut words = Words::new(
                    at,
                    seg,
                    allowed(seg, &part_filter, deleted, &Ticks::new(clock)),
                    &starts,
                    &short,
                    spelled,
                    clock,
                );
                let named = words.name(want);
                (words, named)
            };
        #[cfg(target_family = "wasm")]
        let (segments, named, many) = {
            let (segments, named) = segments.iter().map(start).unzip();
            (segments, named, false)
        };
        #[cfg(not(target_family = "wasm"))]
        let (segments, named, many) = {
            let many = has_work_for_threads(segments.iter().map(|(_, seg, _)| *seg));
            let (segments, named) = if many {
                segments.par_iter().map(|x| clock.thread(|| start(x))).unzip()
            } else {
                segments.iter().map(start).unzip()
            };
            (segments, named, many)
        };
        (segments, named, many)
    };
    let ticks = &Ticks::new(clock);
    let mut all: KeyedMap<String, Known> = KeyedMap::default();
    for (p, part) in parts.iter().enumerate() {
        let part_filter = part.filter_for(filter);
        for (stem, n, places) in in_memory(p, part, &part_filter, &starts, &short) {
            ticks.tick(1);
            all.entry(stem).or_default().add(n, places);
        }
    }

    // Each segment names its most common words, and counts those that the others have named. A word
    // that nobody has named can still be more common than these over all, so more are named until none can.
    let (mut forms, mut counts) = (Forms::default(), 0);
    // Those of which no document that is read has the accents that were typed.
    let mut others: KeyedSet<String> = KeyedSet::default();
    loop {
        for (i, (stem, n, places)) in
            named.into_iter().enumerate().flat_map(|(i, l)| l.into_iter().map(move |w| (i, w)))
        {
            let known = all.entry(stem).or_default();
            if !known.segments.contains(&i) {
                known.segments.push(i);
                known.add(n, places);
            }
        }
        let unnamed: Vec<f64> = segments.iter().map(Words::most_unnamed).collect();
        let all_unnamed = unnamed.iter().sum::<f64>();
        let mut most_left = all_unnamed;

        // Only words that can still be among the first `want` are worth counting everywhere.
        let mut docs: Vec<f64> = ticks.each(all.values()).map(|k| k.docs).collect();
        let enough = if docs.len() > want {
            ticks.select(&mut docs, want, |a, b| b.total_cmp(a));
            docs[want]
        } else {
            0.0
        };
        let mut open: Vec<(f64, &String, &mut Known)> = Vec::new();
        for (stem, known) in ticks.each(all.iter_mut()) {
            let seen = known.segments.iter().map(|&i| unnamed[i]).sum::<f64>();
            let most = known.docs + (all_unnamed - seen);
            if most < enough {
                most_left = most_left.max(most);
            } else if most > known.docs {
                open.push((most, stem, known));
            }
        }
        // When there are too many of them, those that can be in the most documents.
        let budget = MOST_COUNTS - counts;
        let first = |a: &(f64, &String, &mut Known), b: &(f64, &String, &mut Known)| {
            b.0.total_cmp(&a.0).then(b.2.docs.total_cmp(&a.2.docs)).then_with(|| a.1.cmp(b.1))
        };
        if open.len() > budget {
            ticks.select(&mut open, budget, first);
            most_left = open[budget..].iter().fold(most_left, |most, word| most.max(word.0));
            open.truncate(budget);
        }
        crate::sort::unstable_by(&mut open, first);
        let mut ask = Vec::new();
        for (most, stem, known) in open {
            let is_open = |i: &usize| unnamed[*i] > 0.0 && !known.segments.contains(i);
            // How many there are at least is enough to see that they do not fit.
            let room = MOST_COUNTS - counts;
            let left: Vec<usize> = (0..segments.len()).filter(is_open).take(room + 1).collect();
            if left.len() > room {
                // Nor any word after it, which would take the place of one that can be in more.
                counts = MOST_COUNTS;
                most_left = most_left.max(most);
                break;
            }
            if !left.is_empty() {
                counts += left.len();
                ask.push((stem, known, left));
            }
        }
        debug_assert!(counts <= MOST_COUNTS);
        {
            let count = |(stem, known, left): &mut (&String, &mut Known, Vec<usize>)| {
                let ticks = Ticks::new(clock);
                for i in left.drain(..) {
                    ticks.tick(COUNT_STEPS);
                    let (n, places) = segments[i].count(stem);
                    known.segments.push(i);
                    known.add(n, places);
                }
            };
            #[cfg(target_family = "wasm")]
            ask.iter_mut().for_each(count);
            #[cfg(not(target_family = "wasm"))]
            if ask.iter().map(|(_, _, left)| left.len()).sum::<usize>() >= PARALLEL_COUNTS {
                ask.par_iter_mut().for_each(|x| clock.thread(|| count(x)));
            } else {
                ask.iter_mut().for_each(count);
            }
        }

        let last = most_left == 0.0 || want == MOST_NAMED || counts == MOST_COUNTS;
        let sure =
            ticks.each(all.iter()).filter(|(_, k)| k.docs > 0.0 && (last || k.docs >= most_left));
        let mut sure: Vec<_> = sure.collect();
        let first = |(a, x): &(&String, &Known), (b, y): &(&String, &Known)| {
            y.docs.total_cmp(&x.docs).then_with(|| a.cmp(b))
        };
        // Of nearly every word a longer form is found, so more are not read.
        if sure.len() > MOST_NAMED {
            ticks.select(&mut sure, MOST_NAMED, first);
            sure.truncate(MOST_NAMED);
        }
        crate::sort::unstable_by(&mut sure, first);
        let mut out = Vec::new();
        for (stem, known) in sure {
            let mut places: Vec<_> = known.places.iter().collect();
            crate::sort::stable_by(&mut places, |a, b| a.0.cmp(&b.0));
            for &&(_, (index, segment, doc)) in places.iter().take(PLACES) {
                let fits =
                    |known: &KeyedMap<String, u32>| known.keys().any(|w| accents.fit(w) == 0);
                if others.contains(stem) || forms.get(stem).is_some_and(fits) {
                    break;
                }
                let ticks = Ticks::new(clock);
                ticks.look();
                let doc = match parts[index].segments.get(segment) {
                    Some(segment) => Some(segment.get_doc_by_internal_id(doc)?),
                    None => parts[index].l0.doc_at(doc),
                };
                if let Some(doc) = doc {
                    read_forms(&doc, &typed, analyzer, &all, &mut forms, &ticks);
                }
            }
            // One with the accents that were typed, of those the most common form, and of two equally
            // common ones the shorter.
            let known = forms.get(stem).into_iter().flatten();
            let best =
                known.min_by_key(|(word, n)| (accents.fit(word), Reverse(**n), word.len(), *word));
            if best.is_some_and(|(word, _)| accents.fit(word) > 0) {
                others.insert(stem.clone());
            }
            out.extend(best.map(|(word, _)| format!("{before}{word}")));
            if out.len() == limit {
                break;
            }
        }
        if last || out.len() == limit {
            return Ok(out);
        }
        want = (want * 4).min(MOST_NAMED);
        let name = |words: &mut Words<'_>| words.name(want);
        #[cfg(target_family = "wasm")]
        {
            let _ = many;
            named = segments.iter_mut().map(name).collect();
        }
        #[cfg(not(target_family = "wasm"))]
        {
            named = if many {
                segments.par_iter_mut().map(|x| clock.thread(|| name(x))).collect()
            } else {
                segments.iter_mut().map(name).collect()
            };
        }
    }
}

/// Maximum raw UTF-8 byte length of a single CJK completion suffix returned by `complete_cjk`,
/// keeping per-position candidate recovery bounded in time and memory on long unbroken runs.
const CJK_MAX_COMPLETION_BYTES: usize = 128;
/// Maximum distinct folded CJK completion candidates tracked in one `complete_cjk` call.
const CJK_MAX_CANDIDATES: usize = MOST_NAMED;
/// Maximum distinct accent/shown spelling variants kept per folded CJK completion candidate.
const CJK_MAX_FORMS_PER_CAND: usize = 8;

#[cfg(test)]
static CJK_DOCS_INSPECTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Bounded Space-Saving heavy-hitter table for CJK completions. Keeps at most `CJK_MAX_CANDIDATES`
/// distinct folded spellings in memory while ensuring frequent later candidates always displace
/// low-frequency singletons instead of being permanently dropped.
#[derive(Default)]
struct CjkHeavyHitters {
    entries: KeyedMap<String, CjkCandidate>,
}

#[derive(Default)]
struct CjkCandidate {
    /// Upper-bound estimated document count (Space-Saving counter).
    count: f64,
    /// Maximum possible over-estimation inherited from the evicted entry when inserted.
    err: f64,
    /// Observed display/accent spellings for this folded candidate.
    forms: KeyedMap<String, u32>,
}

impl CjkHeavyHitters {
    fn evict_min(&mut self) -> f64 {
        let Some((min_key, min_count)) = self
            .entries
            .iter()
            .min_by(|(ka, va), (kb, vb)| {
                va.count
                    .total_cmp(&vb.count)
                    .then_with(|| vb.err.total_cmp(&va.err))
                    .then_with(|| ka.cmp(kb))
            })
            .map(|(k, v)| (k.clone(), v.count))
        else {
            return 0.0;
        };
        self.entries.remove(&min_key);
        min_count
    }

    fn record_one(&mut self, key: &str, count_delta: f64, shown_form: String) {
        let entry = if let Some(existing) = self.entries.get_mut(key) {
            existing.count += count_delta;
            existing
        } else {
            let err = if self.entries.len() >= CJK_MAX_CANDIDATES { self.evict_min() } else { 0.0 };
            self.entries.entry(key.to_owned()).or_insert_with(|| CjkCandidate {
                count: err + count_delta,
                err,
                forms: KeyedMap::default(),
            })
        };
        if let Some(count) = entry.forms.get_mut(shown_form.as_str()) {
            *count = count.saturating_add(1);
        } else if entry.forms.len() < CJK_MAX_FORMS_PER_CAND {
            entry.forms.insert(shown_form, 1);
        }
    }

    fn record_form_only(&mut self, key: &str, shown_form: String) {
        if let Some(entry) = self.entries.get_mut(key) {
            if let Some(count) = entry.forms.get_mut(shown_form.as_str()) {
                *count = count.saturating_add(1);
            } else if entry.forms.len() < CJK_MAX_FORMS_PER_CAND {
                entry.forms.insert(shown_form, 1);
            }
        }
    }

    fn merge_scaled(&mut self, local: Self, weight: f64) {
        // Sort entries and display forms deterministically so randomized hash iteration order
        // never changes tie evictions or the 8 retained display spellings across runs.
        let mut ordered: Vec<(f64, String, CjkCandidate)> = local
            .entries
            .into_iter()
            .filter_map(|(key, cand)| {
                let delta = (cand.count - cand.err).max(0.0) * weight;
                (delta > 0.0).then_some((delta, key, cand))
            })
            .collect();
        crate::sort::unstable_by(&mut ordered, |a, b| {
            b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1))
        });
        for (delta, key, cand) in ordered {
            let entry = if let Some(existing) = self.entries.get_mut(&key) {
                existing.count += delta;
                existing
            } else {
                let err =
                    if self.entries.len() >= CJK_MAX_CANDIDATES { self.evict_min() } else { 0.0 };
                self.entries.entry(key).or_insert_with(|| CjkCandidate {
                    count: err + delta,
                    err,
                    forms: KeyedMap::default(),
                })
            };
            let mut forms: Vec<(String, u32)> = cand.forms.into_iter().collect();
            crate::sort::unstable_by(&mut forms, |a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            for (form, count) in forms {
                if let Some(existing) = entry.forms.get_mut(form.as_str()) {
                    *existing = existing.saturating_add(count);
                } else if entry.forms.len() < CJK_MAX_FORMS_PER_CAND {
                    entry.forms.insert(form, count);
                }
            }
        }
    }
}

/// Extracts contiguous CJK completions starting with `typed` (strictly longer than `typed`, up to
/// `CJK_MAX_COMPLETION_BYTES`) from a single text field using reusable scratch buffers.
#[expect(clippy::too_many_arguments, reason = "reusable scratch buffers for bounded CJK recovery")]
fn read_cjk_completions(
    text: &str,
    typed: &str,
    typed_first_cluster: &str,
    ticks: &Ticks<'_>,
    matched_folded: &mut String,
    cand_folded: &mut String,
    seen_in_doc: &mut KeyedSet<String>,
    found: &mut CjkHeavyHitters,
) {
    if text.is_ascii() || text.len() <= typed.len() / 2 {
        return;
    }
    let mut next_tick = LONG;
    let mut idx = 0usize;
    let bytes = text.as_bytes();
    while idx < bytes.len() {
        if idx >= next_tick {
            next_tick = idx + LONG;
            ticks.look();
        }
        if bytes[idx] < 0x80 {
            idx += 1;
            continue;
        }
        let c = text[idx..].chars().next().unwrap();
        if !is_cjk_start(c) {
            idx += c.len_utf8();
            continue;
        }
        let run_start = idx;
        let mut run_end = run_start + cjk_cluster_len(&text[run_start..]);
        while run_end < text.len() && text[run_end..].chars().next().is_some_and(is_cjk_start) {
            if run_end >= next_tick {
                next_tick = run_end + LONG;
                ticks.look();
            }
            run_end += cjk_cluster_len(&text[run_end..]);
        }
        idx = run_end;
        let run = &text[run_start..run_end];
        if run.len() > LONGEST {
            continue;
        }
        let mut pos = 0usize;
        while pos < run.len() {
            ticks.tick(1);
            let c1_len = cjk_cluster_len(&run[pos..]);
            if run.len() - pos > CJK_MAX_COMPLETION_BYTES {
                pos += c1_len;
                continue;
            }
            let first_matches = with_lower(&run[pos..pos + c1_len], |f| f == typed_first_cluster);
            if first_matches {
                let mut matched_raw = c1_len;
                matched_folded.clear();
                matched_folded.push_str(typed_first_cluster);
                while matched_folded.len() < typed.len() && pos + matched_raw < run.len() {
                    let clen = cjk_cluster_len(&run[pos + matched_raw..]);
                    with_lower(&run[pos + matched_raw..pos + matched_raw + clen], |f| {
                        matched_folded.push_str(f);
                    });
                    matched_raw += clen;
                    if !typed.starts_with(matched_folded.as_str()) {
                        break;
                    }
                }
                if matched_folded.as_str() == typed && pos + matched_raw < run.len() {
                    ticks.look();
                    let cand_raw = &run[pos..];
                    cand_folded.clear();
                    for ch in cand_raw.chars() {
                        push_indexed(cand_folded, ch);
                    }
                    if cand_folded.len() > typed.len() {
                        let key = cand_folded.as_str();
                        let shown_form = shown(cand_raw);
                        if seen_in_doc.contains(key) {
                            found.record_form_only(key, shown_form);
                        } else {
                            seen_in_doc.insert(key.to_owned());
                            found.record_one(key, 1.0, shown_form);
                        }
                    }
                }
            }
            pos += c1_len;
        }
    }
}

/// Appends `doc_id` to a deterministic systematic sample whose size stays in `[1..=2*target]`
/// (1 KiB buffer) by doubling `stride` and keeping every even entry whenever the buffer fills.
/// This yields evenly-spaced samples across the entire population with zero random variance.
#[inline]
fn systematic_push(
    sampled: &mut Vec<u32>,
    matched: usize,
    stride: &mut usize,
    target: usize,
    doc_id: u32,
) {
    if matched.is_multiple_of(*stride) {
        if sampled.len() >= target * 2 {
            let mut write = 0usize;
            for read in (0..sampled.len()).step_by(2) {
                sampled[write] = sampled[read];
                write += 1;
            }
            sampled.truncate(write);
            *stride *= 2;
            if !matched.is_multiple_of(*stride) {
                return;
            }
        }
        sampled.push(doc_id);
    }
}

/// Bigram-backed autocomplete for 2+ cluster CJK prefixes (e.g. `한국` -> `한국어`, `東京タ` ->
/// `東京タワー`). Samples every L0 shard and segment independently across its entire remaining
/// posting range (exact head scan up to `PHASE1` helpful docs, then either exact full-tail
/// reservoir sampling or distributed stratified probing all the way to the tail) with Space-Saving
/// heavy-hitter tracking so neither early segments, long tails, nor singleton floods hide common
/// completions.
#[cold]
#[inline(never)]
#[expect(clippy::too_many_arguments, reason = "internal CJK completion helper")]
fn complete_cjk(
    parts: &[Part<'_>],
    before: &str,
    written: &str,
    typed: &str,
    accents: &Accents<'_>,
    filter: &FilterSpec,
    limit: usize,
    clock: &Clock,
) -> io::Result<Vec<String>> {
    const PHASE1: usize = STEPS / 2;
    const PHASE1_MAX_INSPECTED: usize = STEPS + PHASE1;
    const PHASE2: usize = STEPS / 2;
    const L0_EXACT_RESERVOIR_MAX: usize = 16_384;
    const L0_BUCKET_PROBES: usize = 64;
    const SEG_EXACT_RESERVOIR_MAX: u32 = 65_536;
    const SEG_STRATUM_PROBES: usize = 16;

    if limit == 0 {
        return Ok(Vec::new());
    }
    let bigrams: Vec<String> = words(written).map(lowercase).collect();
    if bigrams.is_empty() {
        return Ok(Vec::new());
    }
    let ticks = Ticks::new(clock);
    let typed_first_cluster = &typed[..cjk_cluster_len(typed)];
    let mut global_found = CjkHeavyHitters::default();
    let mut seen_in_doc: KeyedSet<String> = KeyedSet::default();
    let mut matched_folded = String::with_capacity(typed.len());
    let mut cand_folded = String::with_capacity(CJK_MAX_COMPLETION_BYTES);

    let mut visit_doc = |doc: &DocInput, local: &mut CjkHeavyHitters| -> bool {
        #[cfg(test)]
        CJK_DOCS_INSPECTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        seen_in_doc.clear();
        for text in [&doc.title, &doc.heading, &doc.code, &doc.body] {
            read_cjk_completions(
                text,
                typed,
                typed_first_cluster,
                &ticks,
                &mut matched_folded,
                &mut cand_folded,
                &mut seen_in_doc,
                local,
            );
        }
        !seen_in_doc.is_empty()
    };

    for part in parts {
        let part_filter = part.filter_for(filter);
        for l0_part in part.l0.read().iter() {
            let mut lists: Vec<&[crate::memtable::L0Posting]> = Vec::with_capacity(bigrams.len());
            let mut all_present = true;
            for bg in &bigrams {
                if let Some(postings) = l0_part.postings.get(bg.as_str()) {
                    lists.push(postings.as_slice());
                } else {
                    all_present = false;
                    break;
                }
            }
            if !all_present {
                continue;
            }
            crate::sort::unstable_by(&mut lists, |a, b| a.len().cmp(&b.len()));
            let table_filter = TableFilter::new(l0_part, &part_filter, &ticks);
            let mut p1_local = CjkHeavyHitters::default();
            let mut p1_helpful = 0usize;
            let mut p1_inspected = 0usize;
            let mut pos = 0usize;
            while pos < lists[0].len() && p1_helpful < PHASE1 && p1_inspected < PHASE1_MAX_INSPECTED
            {
                ticks.tick(1);
                let d = lists[0][pos].local_idx();
                pos += 1;
                if !l0_part.allows(d, &table_filter) {
                    continue;
                }
                if lists[1..].iter().all(|l| l.binary_search_by_key(&d, |p| p.local_idx()).is_ok())
                {
                    ticks.look();
                    if let Some(entry) = l0_part.docs.get(d as usize) {
                        p1_inspected += 1;
                        p1_helpful += usize::from(visit_doc(&entry.doc, &mut p1_local));
                    }
                }
            }
            global_found.merge_scaled(p1_local, 1.0);

            if pos < lists[0].len() {
                let rem_slice = &lists[0][pos..];
                let rem_len = rem_slice.len();
                let mut sampled: Vec<u32> = Vec::with_capacity(PHASE2 * 2);
                let est_rem: f64 = if rem_len <= L0_EXACT_RESERVOIR_MAX {
                    // Exact deterministic systematic sample over the entire remaining slice.
                    let mut rem_matched = 0usize;
                    let mut stride = 1usize;
                    for posting in rem_slice {
                        ticks.tick(1);
                        let d = posting.local_idx();
                        if !l0_part.allows(d, &table_filter) {
                            continue;
                        }
                        if lists[1..]
                            .iter()
                            .all(|l| l.binary_search_by_key(&d, |p| p.local_idx()).is_ok())
                        {
                            systematic_push(&mut sampled, rem_matched, &mut stride, PHASE2, d);
                            rem_matched += 1;
                        }
                    }
                    rem_matched as f64
                } else {
                    // Distributed stratified sampling across the entire remaining slice `[0..rem_len)`.
                    let mut tested_posts = 0usize;
                    let mut matched_posts = 0usize;
                    for k in 0..PHASE2 {
                        let b_start = (k * rem_len) / PHASE2;
                        let b_end = ((k + 1) * rem_len) / PHASE2;
                        let b_len = b_end.saturating_sub(b_start);
                        if b_len == 0 {
                            continue;
                        }
                        let probes = b_len.min(L0_BUCKET_PROBES);
                        let offset = b_len / 2;
                        for step in 0..probes {
                            ticks.tick(1);
                            tested_posts += 1;
                            let idx = b_start + ((offset + step) % b_len);
                            let d = rem_slice[idx].local_idx();
                            if !l0_part.allows(d, &table_filter) {
                                continue;
                            }
                            if lists[1..]
                                .iter()
                                .all(|l| l.binary_search_by_key(&d, |p| p.local_idx()).is_ok())
                            {
                                matched_posts += 1;
                                sampled.push(d);
                                break;
                            }
                        }
                    }
                    if tested_posts > 0 {
                        (rem_len as f64) * (matched_posts as f64 / tested_posts as f64)
                    } else {
                        0.0
                    }
                };
                if !sampled.is_empty() && est_rem > 0.0 {
                    let mut p2_local = CjkHeavyHitters::default();
                    for d in &sampled {
                        ticks.look();
                        if let Some(entry) = l0_part.docs.get(*d as usize) {
                            visit_doc(&entry.doc, &mut p2_local);
                        }
                    }
                    global_found.merge_scaled(p2_local, est_rem / sampled.len() as f64);
                }
            }
        }
        for (seg, deleted) in part.segments.iter().zip(part.tombstones) {
            let mut metas: Vec<TermMeta> = Vec::with_capacity(bigrams.len());
            let mut all_present = true;
            for bg in &bigrams {
                if let Some((_, m)) = seg.dict().lookup_term(bg) {
                    metas.push(m);
                } else {
                    all_present = false;
                    break;
                }
            }
            if !all_present {
                continue;
            }
            let allowed_docs = allowed(seg, &part_filter, deleted, &ticks);
            if allowed_docs.is_empty() {
                continue;
            }
            crate::sort::unstable_by(&mut metas, |a, b| a.df.cmp(&b.df));
            let rarest_df = metas[0].df;
            let bp = BitPacker4x::new();
            let mut cursors: Vec<PostingCursor<'_>> = metas
                .into_iter()
                .map(|m| PostingCursor::new(&seg.postings, ScoredMeta::with_global_idf(0, m, 1.0)))
                .collect();
            let mut p1_local = CjkHeavyHitters::default();
            let mut p1_helpful = 0usize;
            let mut p1_matched = 0usize;
            let mut next_doc = 0u32;
            let mut exhausted = false;
            'p1: while p1_helpful < PHASE1 && p1_matched < PHASE1_MAX_INSPECTED {
                ticks.tick(1);
                let doc_id = cursors[0].advance_to(bp, next_doc);
                if doc_id == u32::MAX {
                    exhausted = true;
                    break;
                }
                if !allowed_docs.contains(doc_id) {
                    let Some(next_allowed) = allowed_docs.range(doc_id..).next() else {
                        exhausted = true;
                        break;
                    };
                    next_doc = next_allowed;
                    continue;
                }
                for c in &mut cursors[1..] {
                    let d = c.advance_to(bp, doc_id);
                    if d == u32::MAX {
                        exhausted = true;
                        break 'p1;
                    }
                    if d > doc_id {
                        next_doc = d;
                        continue 'p1;
                    }
                }
                p1_matched += 1;
                ticks.look();
                let doc = seg.get_doc_by_internal_id(doc_id)?;
                p1_helpful += usize::from(visit_doc(&doc, &mut p1_local));
                next_doc = doc_id.saturating_add(1);
            }
            global_found.merge_scaled(p1_local, 1.0);

            if !exhausted {
                let base_rank = allowed_docs.rank(next_doc.saturating_sub(1));
                let rem_allowed = allowed_docs.len().saturating_sub(base_rank);
                let mut sampled: Vec<u32> = Vec::with_capacity(PHASE2 * 2);
                let est_rem: f64 = if rarest_df <= SEG_EXACT_RESERVOIR_MAX
                    || rem_allowed <= u64::from(SEG_EXACT_RESERVOIR_MAX)
                {
                    // Exact deterministic systematic sample over the entire remaining posting stream.
                    let mut rem_matched = 0usize;
                    let mut stride = 1usize;
                    'p2: loop {
                        ticks.tick(1);
                        let doc_id = cursors[0].advance_to(bp, next_doc);
                        if doc_id == u32::MAX {
                            break;
                        }
                        if !allowed_docs.contains(doc_id) {
                            let Some(next_allowed) = allowed_docs.range(doc_id..).next() else {
                                break;
                            };
                            next_doc = next_allowed;
                            continue;
                        }
                        for c in &mut cursors[1..] {
                            let d = c.advance_to(bp, doc_id);
                            if d == u32::MAX {
                                break 'p2;
                            }
                            if d > doc_id {
                                next_doc = d;
                                continue 'p2;
                            }
                        }
                        systematic_push(&mut sampled, rem_matched, &mut stride, PHASE2, doc_id);
                        rem_matched += 1;
                        next_doc = doc_id.saturating_add(1);
                    }
                    rem_matched as f64
                } else {
                    // Distributed stratified skip-table seeks spanning the entire remaining
                    // allowed doc range `[base_rank .. allowed_docs.len())`.
                    let mut tested_probes = 0usize;
                    let mut matched_probes = 0usize;
                    let mut cur_min = next_doc;
                    'strata: for k in 0..PHASE2 {
                        let r_start = base_rank + ((k as u64) * rem_allowed) / (PHASE2 as u64);
                        let r_end = base_rank + (((k + 1) as u64) * rem_allowed) / (PHASE2 as u64);
                        let Some(start_doc) = allowed_docs.select(r_start as u32) else {
                            break;
                        };
                        let end_doc = if r_end < allowed_docs.len() {
                            allowed_docs.select(r_end as u32).unwrap_or(u32::MAX)
                        } else {
                            u32::MAX
                        };
                        let mut probe = start_doc.max(cur_min);
                        for _ in 0..SEG_STRATUM_PROBES {
                            if probe >= end_doc {
                                break;
                            }
                            ticks.tick(1);
                            tested_probes += 1;
                            let doc_id = cursors[0].advance_to(bp, probe);
                            if doc_id == u32::MAX {
                                break 'strata;
                            }
                            cur_min = doc_id.saturating_add(1);
                            if doc_id >= end_doc {
                                break;
                            }
                            if !allowed_docs.contains(doc_id) {
                                let Some(next_allowed) = allowed_docs.range(doc_id..).next() else {
                                    break 'strata;
                                };
                                probe = next_allowed;
                                continue;
                            }
                            let mut ok = true;
                            for c in &mut cursors[1..] {
                                let d = c.advance_to(bp, doc_id);
                                if d == u32::MAX {
                                    break 'strata;
                                }
                                if d > doc_id {
                                    probe = d;
                                    ok = false;
                                    break;
                                }
                            }
                            if ok {
                                matched_probes += 1;
                                sampled.push(doc_id);
                                break;
                            }
                        }
                    }
                    let upper = f64::from(rarest_df.saturating_sub(p1_matched as u32))
                        .min(rem_allowed as f64);
                    if tested_probes > 0 {
                        upper * (matched_probes as f64 / tested_probes as f64)
                    } else {
                        0.0
                    }
                };
                if !sampled.is_empty() && est_rem > 0.0 {
                    sampled.sort_unstable();
                    let mut p2_local = CjkHeavyHitters::default();
                    for doc_id in &sampled {
                        ticks.look();
                        let doc = seg.get_doc_by_internal_id(*doc_id)?;
                        visit_doc(&doc, &mut p2_local);
                    }
                    global_found.merge_scaled(p2_local, est_rem / sampled.len() as f64);
                }
            }
        }
    }

    if global_found.entries.is_empty() {
        return Ok(Vec::new());
    }

    let mut ranked: Vec<(f64, u8, u32, String)> = global_found
        .entries
        .into_values()
        .filter_map(|cand| {
            let lower_count = (cand.count - cand.err).max(0.0);
            let (word, form_count) = cand.forms.into_iter().min_by(|(wa, na), (wb, nb)| {
                accents
                    .fit(wa)
                    .cmp(&accents.fit(wb))
                    .then_with(|| nb.cmp(na))
                    .then_with(|| wa.len().cmp(&wb.len()))
                    .then_with(|| wa.cmp(wb))
            })?;
            Some((lower_count, accents.fit(&word), form_count, word))
        })
        .collect();
    crate::sort::unstable_by(&mut ranked, |a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.3.len().cmp(&b.3.len()))
            .then_with(|| a.3.cmp(&b.3))
    });
    ranked.truncate(limit);
    Ok(ranked.into_iter().map(|(_, _, _, word)| format!("{before}{word}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// To free the forms of millions of words takes seconds, and nothing can stop that.
    #[test]
    fn only_forms_of_words_that_can_be_told_are_kept() {
        let words = (0..1_000).map(|n| format!("aa{n} ")).collect::<Vec<_>>().concat();
        let doc = DocInput { body: words + "Aabest aabest", ..DocInput::default() };
        let wanted = std::iter::once(("aabest".to_owned(), Known::default())).collect();
        let mut forms = Forms::default();
        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);
        read_forms(&doc, "aa", Analyzer::default(), &wanted, &mut forms, &ticks);
        assert_eq!(forms.keys().collect::<Vec<_>>(), ["aabest"]);
        assert_eq!(forms["aabest"].values().sum::<u32>(), 2);
    }

    /// Documents in memory are not in pieces as a dictionary is, and one can have millions of words.
    #[test]
    fn of_very_many_words_in_memory_the_most_common_are_kept() {
        let dir = std::env::temp_dir().join(format!("talon_words_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = crate::TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let words = (0..2 * MAX_WORDS + 9_000).map(|n| format!("aa{n} "));
        let docs = [(1, words.collect::<Vec<_>>().concat() + "aabest"), (2, "aabest".into())];
        let doc = |(id, body)| DocInput { id, body, ..DocInput::default() };
        engine.upsert_batch_live(docs.map(doc).to_vec()).unwrap();
        let snap = engine.snap.load();
        let clock = Clock::new(Some(0), None);
        let part = Part::new(None, &snap.segments, &snap.tombstones, &snap.l0, &clock);
        let found = in_memory(0, &part, &FilterSpec::default(), &["aa".into()], &[]);
        assert_eq!(found.len(), MAX_WORDS as usize);
        assert!(found.iter().any(|(stem, n, _)| stem == "aabest" && *n > 1.0));
        // Empty asks return immediately without scanning L0; exact-stem lookup matches directly.
        assert_eq!(in_memory(0, &part, &FilterSpec::default(), &[], &[]), Vec::new());
        let exact = in_memory(
            0,
            &part,
            &FilterSpec::default(),
            &[],
            &["aabest".into(), "aabest".into(), "missing".into()],
        );
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].0, "aabest");
        assert!((exact[0].1 - 2.0).abs() < f64::EPSILON);
        assert_eq!(exact[0].2.len(), 2);
        drop(engine);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cjk_complete_is_bounded_on_repetitive_run_and_stops_on_expired_clock() {
        let dir = std::env::temp_dir().join(format!("talon_cjk_bound_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = crate::TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let body = "哈".repeat(20_000);
        engine.upsert_batch_live(vec![DocInput { id: 1, body, ..DocInput::default() }]).unwrap();
        let snap = engine.snap.load();

        // Bounded fast execution on a 20,000-copy repetitive CJK run with limit = 1.
        let started = std::time::Instant::now();
        let clock = Clock::new(Some(0), None);
        let part = Part::new(None, &snap.segments, &snap.tombstones, &snap.l0, &clock);
        let got = complete(&[part], engine.schema(), "哈哈", &FilterSpec::default(), 1).unwrap();
        assert_eq!(got, ["哈哈哈"]);
        assert!(started.elapsed().as_secs() < 5, "took {:?}", started.elapsed());

        // An already-expired clock aborts CJK recovery with a search timeout error.
        let expired = crate::clock::Deadline::after(1);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let stopped = crate::whole(|| {
            let clock = Clock::new(None, Some(&expired));
            let part = Part::new(None, &snap.segments, &snap.tombstones, &snap.l0, &clock);
            complete(&[part], engine.schema(), "哈哈", &FilterSpec::default(), 1)
        });
        assert!(stopped.is_err(), "expected timeout on expired clock, got {stopped:?}");
        assert!(crate::is_search_timeout(&stopped.unwrap_err()));

        drop(engine);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cjk_complete_exact_only_corpus_bounds_stored_doc_reads() {
        use std::sync::atomic::Ordering::Relaxed;

        let measure_docs = |n_docs: u64, flush: bool| -> usize {
            let dir = std::env::temp_dir()
                .join(format!("talon_cjk_exact_bound_{n_docs}_{flush}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let engine = crate::TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
            let batch: Vec<DocInput> = (1..=n_docs)
                .map(|id| DocInput { id, title: "東京".into(), ..DocInput::default() })
                .collect();
            engine.upsert_batch_live(batch).unwrap();
            if flush {
                engine.flush_l0(1).unwrap();
            }
            let snap = engine.snap.load();
            let clock = Clock::new(Some(0), None);
            let part = Part::new(None, &snap.segments, &snap.tombstones, &snap.l0, &clock);
            CJK_DOCS_INSPECTED.store(0, Relaxed);
            let got =
                complete(&[part], engine.schema(), "東京", &FilterSpec::default(), 5).unwrap();
            let visited = CJK_DOCS_INSPECTED.load(Relaxed);
            assert!(got.is_empty(), "exact-only corpus should return no longer completions");
            drop(engine);
            let _ = std::fs::remove_dir_all(&dir);
            visited
        };

        for flush in [false, true] {
            let docs_1k = measure_docs(1_000, flush);
            let docs_8k = measure_docs(8_000, flush);
            // Stored-doc reads are strictly bounded at PHASE1_MAX_INSPECTED (384) + Phase 2
            // (<= 256), never scaling linearly with exact-only corpus size.
            assert!(
                docs_1k <= 640 && docs_8k <= 640,
                "flush={flush}: docs_1k={docs_1k}, docs_8k={docs_8k}"
            );
        }
    }

    #[test]
    fn cjk_heavy_hitters_merge_is_deterministic_across_insertion_orders_and_ties() {
        let make_shard = |reverse: bool| -> CjkHeavyHitters {
            let mut hh = CjkHeavyHitters::default();
            // Fill to exact capacity (`CJK_MAX_CANDIDATES`) with identical entries in opposite
            // insertion orders (no pre-merge eviction), plus tied counts and 8 display forms.
            let keys: Vec<String> =
                (0..(CJK_MAX_CANDIDATES - 1)).map(|i| format!("東京{i:04}")).collect();
            if reverse {
                for (idx, k) in keys.iter().enumerate().rev() {
                    let count = if idx % 10 == 0 { 3.0 } else { 1.0 };
                    hh.record_one(k, count, k.clone());
                }
            } else {
                for (idx, k) in keys.iter().enumerate() {
                    let count = if idx % 10 == 0 { 3.0 } else { 1.0 };
                    hh.record_one(k, count, k.clone());
                }
            }
            let forms: Vec<String> =
                (0..CJK_MAX_FORMS_PER_CAND).map(|i| format!("東京大学_s{i:02}")).collect();
            if reverse {
                for (i, f) in forms.iter().enumerate().rev() {
                    for _ in 0..=(i % 3) {
                        hh.record_one("東京大学", 1.0, f.clone());
                    }
                }
            } else {
                for (i, f) in forms.iter().enumerate() {
                    for _ in 0..=(i % 3) {
                        hh.record_one("東京大学", 1.0, f.clone());
                    }
                }
            }
            hh
        };

        let run_merge = |reverse_shard: bool| {
            let mut global = CjkHeavyHitters::default();
            for i in 0..(CJK_MAX_CANDIDATES - 1) {
                let k = format!("東京前{i:04}");
                global.record_one(&k, 1.0, k.clone());
            }
            for i in 0..5 {
                global.record_one("東京大学", 1.0, format!("東京大学_g{i:02}"));
            }
            // Over-capacity merge: 512 global + 512 shard entries (> 512) and 5 + 8 forms (> 8).
            global.merge_scaled(make_shard(reverse_shard), 1.0);
            let mut ranked: Vec<(String, f64)> = global
                .entries
                .iter()
                .map(|(k, c)| (k.clone(), (c.count - c.err).max(0.0)))
                .collect();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let mut dom_forms: Vec<(String, u32)> =
                global.entries.get("東京大学").unwrap().forms.clone().into_iter().collect();
            dom_forms.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            (ranked, dom_forms)
        };

        let (ranked_fwd, forms_fwd) = run_merge(false);
        let (ranked_rev, forms_rev) = run_merge(true);
        assert_eq!(ranked_fwd.first().map(|(k, _)| k.as_str()), Some("東京大学"));
        assert_eq!(ranked_fwd, ranked_rev, "merged heavy-hitter rankings must be order-invariant");
        assert_eq!(forms_fwd.len(), CJK_MAX_FORMS_PER_CAND);
        assert_eq!(forms_fwd, forms_rev, "retained display forms must be order-invariant");
    }
}
