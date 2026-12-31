use super::cursor::{PostingCursor, ScoredMeta};
use super::has_work_for_threads;
use super::many::{StemList, Weights};
use super::CustomerRange;
use crate::analyzer::{byte_edits_bounded, Analyzer};
use crate::checked::stop;
use crate::clock::{Clock, Stopped, Ticks, MOST_WORDS};
use crate::codec::{idf, DecodedPosBlock};
use crate::dict::{TermMeta, TermStringCache};
use crate::doc::FieldMask;
use crate::infix::Spelling;
use crate::keyed::{KeyedMap, KeyedSet};
use crate::memtable::L0Memtable;
use crate::segment::{MmapSegment, SegmentTombstones};
use bitpacking::{BitPacker, BitPacker4x};
use memchr::memmem;
use rayon::prelude::*;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use std::sync::Arc;

/// Below this many words, a step over the lists of all segments takes less time than waking
/// other threads for it.
const PARALLEL_WORDS: usize = 2048;
/// The same for counting the documents of one customer, which reads the list of each word.
const PARALLEL_COUNTS: usize = 64;
/// A word with this many bytes or more has looks at the clock in it.
const LONG_WORD: usize = if cfg!(test) { 32 } else { 1 << 16 };
/// Words in memory that are counted together.
const AT_ONCE: usize = 256;

/// What the patterns of one search share while the words are looked for that they stand for.
pub(super) struct Lookup<'a> {
    pub(super) clock: &'a Clock,
    /// How many more words they can stand for. All segments that are looked at at the same time take from it.
    left: AtomicIsize,
    /// Words of memory that were kept.
    #[cfg(test)]
    kept: std::sync::atomic::AtomicUsize,
}

impl<'a> Lookup<'a> {
    pub(super) const fn new(clock: &'a Clock) -> Self {
        Self {
            clock,
            left: AtomicIsize::new(MOST_WORDS as isize),
            #[cfg(test)]
            kept: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Ends the search when these are too many words.
    fn take(&self, words: usize, pattern: Pattern<'_>) {
        let words = words.cast_signed();
        if words > 0 && self.left.fetch_sub(words, Relaxed) < words {
            stop(Stopped::Words(pattern.text()).into());
        }
    }
}

/// The stem of each word that matches in one segment.
struct Collected<'a> {
    tids: Vec<u32>,
    /// How many of them were counted.
    counted: usize,
    pattern: Pattern<'a>,
    look: &'a Lookup<'a>,
    ticks: &'a Ticks<'a>,
}

impl Collected<'_> {
    /// Counts the words when there are some more. Call it before each block.
    #[inline]
    fn next_block(&mut self) {
        self.ticks.tick(4);
        self.count_some();
    }

    #[inline]
    fn count_some(&mut self) {
        if self.tids.len() >= self.counted + AT_ONCE {
            self.count();
        }
    }

    /// Counts the words since the last call.
    fn count(&mut self) {
        let new = self.tids.len() - std::mem::replace(&mut self.counted, self.tids.len());
        self.look.take(new, self.pattern);
    }
}

/// What a word must look like to match. All text is in lowercase.
#[derive(Clone, Copy)]
pub(super) enum Pattern<'a> {
    Prefix(&'a str),
    /// Words that end with this.
    End(&'a str),
    /// Any one of these substrings.
    Parts(&'a [String]),
    /// Any one of these substrings (`InfixTerms`), falling back to exact-stem lookup for
    /// non-empty 1-byte needles.
    InfixTerms {
        parts: &'a [String],
        analyzer: Analyzer,
    },
    Typo {
        word: &'a str,
        max_dist: u8,
        analyzer: Analyzer,
    },
}

impl Pattern<'_> {
    /// How it is typed.
    pub(super) fn text(self) -> String {
        match self {
            Self::Prefix(start) => format!("{start}*"),
            Self::End(end) => format!("\"*{end}\""),
            Self::Parts(parts) => {
                parts.iter().map(|part| format!("*{part}*")).collect::<Vec<_>>().join(" OR ")
            }
            Self::InfixTerms { parts, .. } => parts
                .iter()
                .map(|part| if part.len() >= 2 { format!("*{part}*") } else { part.clone() })
                .collect::<Vec<_>>()
                .join(" OR "),
            Self::Typo { word, max_dist, .. } => format!("{word}~{max_dist}"),
        }
    }

    /// The stems, in order, of the words in one segment that match.
    pub(super) fn tids_in(
        self,
        seg: &MmapSegment,
        field_mask: FieldMask,
        look: &Lookup<'_>,
    ) -> Vec<u32> {
        let ticks = &Ticks::new(look.clock);
        let mut out = Collected { tids: Vec::new(), counted: 0, pattern: self, look, ticks };
        match self {
            Self::Prefix(prefix) => resolve_prefix_tids(seg, prefix, field_mask, &mut out),
            Self::End(end) => resolve_end_tids(seg, end.as_bytes(), field_mask, &mut out),
            Self::Parts(parts) => {
                for part in parts {
                    resolve_infix_tids(seg, part, field_mask, &mut out);
                }
            }
            Self::InfixTerms { parts, analyzer } => {
                for part in parts {
                    if part.len() >= 2 {
                        resolve_infix_tids(seg, part, field_mask, &mut out);
                    } else if !part.is_empty() {
                        resolve_exact_tid(seg, analyzer, part, field_mask, &mut out);
                    }
                }
            }
            Self::Typo { word, max_dist, analyzer } => {
                resolve_fuzzy_tids(seg, analyzer, word, max_dist, field_mask, &mut out);
            }
        }
        out.count();
        let mut tids = out.tids;
        crate::sort::unstable(&mut tids);
        tids.dedup();
        tids
    }

    /// `tids_in` for every segment, and the stems of the words in memory that match.
    pub(super) fn matches(
        self,
        segments: &[Arc<MmapSegment>],
        l0: &L0Memtable,
        field_mask: FieldMask,
        look: &Lookup<'_>,
    ) -> (Vec<Vec<u32>>, KeyedSet<String>) {
        let many = has_work_for_threads(segments);
        let mut in_memory = KeyedSet::default();
        let (ticks, mut new) = (&Ticks::new(look.clock), 0);
        let found = |stem: &str| {
            new += 1;
            if new == AT_ONCE {
                look.take(std::mem::take(&mut new), self);
                ticks.tick(AT_ONCE as u32);
            }
            if !in_memory.contains(stem) {
                in_memory.insert(stem.to_owned());
                #[cfg(test)]
                look.kept.fetch_add(1, Relaxed);
            }
        };
        match self {
            Self::Prefix(prefix) => l0.stems_with_prefix(prefix, field_mask, ticks, found),
            Self::End(end) => l0.stems_with_end(end, field_mask, ticks, found),
            Self::Parts(parts) => {
                let mut found = found;
                for part in parts {
                    l0.stems_with_infix(part, field_mask, ticks, &mut found);
                }
            }
            Self::InfixTerms { parts, analyzer } => {
                let mut found = found;
                for part in parts {
                    if part.len() >= 2 {
                        l0.stems_with_infix(part, field_mask, ticks, &mut found);
                    } else if !part.is_empty() {
                        ticks.tick(1);
                        analyzer.with_stem_lower(part, |stem| {
                            if l0.term_df(stem) > 0 {
                                found(stem);
                            }
                        });
                    }
                }
            }
            Self::Typo { word, max_dist, analyzer } => {
                l0.stems_near(word, max_dist, field_mask, ticks, found);
                in_memory.insert(analyzer.stem_lower(word).into_owned());
            }
        }
        look.take(new, self);
        let find = |_: usize, seg: &MmapSegment| self.tids_in(seg, field_mask, look);
        #[cfg(target_family = "wasm")]
        let tids = for_each_segment(segments, false, look.clock, find);
        #[cfg(not(target_family = "wasm"))]
        let tids = {
            if many && segments.len() <= super::SERIAL_LIST_LIMIT {
                let start = super::Instant::now();
                let first = find(0, &segments[0]);
                let parallel = super::worth_waking(start, segments.len() - 1);
                let mut tids = for_each_segment(&segments[1..], parallel, look.clock, find);
                tids.insert(0, first);
                tids
            } else {
                for_each_segment(segments, many, look.clock, find)
            }
        };
        (tids, in_memory)
    }
}

fn for_each_segment<T: Send>(
    segments: &[Arc<MmapSegment>],
    parallel: bool,
    clock: &Clock,
    run: impl Fn(usize, &MmapSegment) -> T + Sync,
) -> Vec<T> {
    #[cfg(target_family = "wasm")]
    {
        let _ = (parallel, clock);
        segments.iter().enumerate().map(|(i, seg)| run(i, seg)).collect()
    }
    #[cfg(not(target_family = "wasm"))]
    if parallel {
        segments.par_iter().enumerate().map(|(i, seg)| clock.thread(|| run(i, seg))).collect()
    } else {
        segments.iter().enumerate().map(|(i, seg)| run(i, seg)).collect()
    }
}

/// What to search for in each segment and in memory.
pub(super) struct Expanded {
    /// For each segment, the stems it has for each pattern. Empty when a pattern has none there.
    pub(super) segments: Vec<Vec<Vec<ScoredMeta>>>,
    /// Every stem found in memory, in order, and its weight.
    pub(super) memory_stems: Vec<String>,
    pub(super) memory_idfs: Vec<f32>,
    /// For each pattern, where its stems are in `memory_stems`.
    pub(super) in_memory: Vec<Vec<usize>>,
    /// Every stem, in the order of a dictionary, if asked for.
    pub(super) stems: Vec<Searched>,
}

/// A stem that was searched for.
#[derive(Clone)]
pub(super) struct Searched {
    pub(super) stem: String,
    pub(super) idf: f32,
    /// A bit for each pattern that the stem is of. 0 if it was a word of the search itself.
    pub(super) patterns: u64,
}

/// The different stems that the patterns stand for, each under a number.
#[derive(Default)]
struct Stems<'a> {
    numbers: Option<KeyedMap<&'a str, usize>>,
    texts: Vec<&'a str>,
    /// How many documents have each.
    dfs: Vec<u32>,
    /// For each pattern, whether it stands for each stem. A list ends after its last stem.
    of_pattern: Vec<Vec<bool>>,
}

impl<'a> Stems<'a> {
    fn add(&mut self, text: &'a str) -> usize {
        // Most patterns match only a few stems. Look in the list we already have.
        let number = if self.texts.len() < 8 {
            self.texts.iter().position(|&word| word == text).unwrap_or(self.texts.len())
        } else {
            let numbers = self.numbers.get_or_insert_with(|| {
                self.texts.iter().enumerate().map(|(i, &word)| (word, i)).collect()
            });
            *numbers.entry(text).or_insert(self.texts.len())
        };
        if number == self.texts.len() {
            self.texts.push(text);
            self.dfs.push(0);
        }
        number
    }

    fn mark(&mut self, number: usize, pattern: usize) {
        let of_pattern = &mut self.of_pattern[pattern];
        if of_pattern.len() <= number {
            of_pattern.resize(number + 1, false);
        }
        of_pattern[number] = true;
    }

    fn is_of(&self, number: usize, pattern: usize) -> bool {
        self.of_pattern[pattern].get(number) == Some(&true)
    }
}

/// A stem in one segment: its term ID and the length of its text. The texts follow each other.
type Found = (u32, u32);

/// Whether some document in `seg` has the stem in the fields searched.
fn in_fields(seg: &MmapSegment, tid: u32, field_mask: FieldMask) -> bool {
    let [title, code, body, heading] = seg.dict().max_field_tfs(tid);
    match field_mask {
        FieldMask::All => true,
        FieldMask::TitleAndCode => title > 0 || code > 0,
        FieldMask::Title => title > 0,
        FieldMask::Code => code > 0,
        FieldMask::Body => body > 0,
        FieldMask::Heading => heading > 0,
    }
}

/// Finds the stems that `patterns` stand for, over all segments and memory, and then looks each stem
/// up everywhere. A segment can have a stem without having a word that matches: with `leaving`
/// elsewhere, `leavin*` finds `leave` here. So what is found does not depend on which documents
/// share a segment. With `each`, a document needs a word of every pattern, so nothing is found where
/// one of them has none.
#[expect(clippy::too_many_arguments, reason = "the index, the patterns and how to count")]
pub(super) fn expand_everywhere(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    look: &Lookup<'_>,
    patterns: &[Pattern<'_>],
    each: bool,
    field_mask: FieldMask,
    mut total_docs: u32,
    customer: Option<u32>,
    keep_stems: bool,
) -> Expanded {
    let mut matches = Vec::with_capacity(patterns.len());
    for pattern in patterns {
        let (tids, in_memory) = pattern.matches(segments, l0, field_mask, look);
        // The others need no look.
        if each && in_memory.is_empty() && tids.iter().all(Vec::is_empty) {
            return Expanded {
                segments: vec![Vec::new(); segments.len()],
                in_memory: Vec::new(),
                memory_stems: Vec::new(),
                memory_idfs: Vec::new(),
                stems: Vec::new(),
            };
        }
        matches.push((tids, in_memory));
    }
    let words: usize = matches.iter().flat_map(|(tids, _)| tids).map(Vec::len).sum();
    let many = has_work_for_threads(segments);
    // A search can stand for every word of an index, so nothing here is larger than it has to be.
    let (texts, found): (Vec<String>, Vec<Vec<Found>>) =
        for_each_segment(segments, many && words > PARALLEL_WORDS, look.clock, |i, seg| {
            // Many patterns can stand for one stem. It is read once, in the order of the dictionary.
            let mut combined: Vec<u32>;
            let tids = if let [(tids, _)] = &matches[..] {
                &tids[i]
            } else {
                combined = matches.iter().flat_map(|(tids, _)| &tids[i]).copied().collect();
                crate::sort::unstable(&mut combined);
                combined.dedup();
                &combined
            };
            let mut text = String::new();
            let mut cache = TermStringCache::default();
            let ticks = Ticks::new(look.clock);
            let found = tids.iter().map(|&tid| {
                let stem = seg.dict().get_term_cached(tid, &mut cache);
                ticks.tick(1 + (stem.len() / 1024) as u32);
                text.push_str(stem);
                (tid, stem.len() as u32)
            });
            let found = found.collect();
            (text, found)
        })
        .into_iter()
        .unzip();

    let ticks = Ticks::new(look.clock);
    let mut stems = Stems { of_pattern: vec![Vec::new(); patterns.len()], ..Stems::default() };
    // For each segment, the number and the term ID of its stems.
    let mut in_segments: Vec<Vec<(u32, u32)>> = Vec::with_capacity(segments.len());
    for (i, (text, found)) in texts.iter().zip(found).enumerate() {
        let mut here = Vec::with_capacity(found.len());
        let mut start = 0;
        for (tid, len) in found {
            ticks.tick(1);
            let end = start + len as usize;
            here.push((stems.add(&text[start..end]) as u32, tid));
            start = end;
        }
        for (pattern, (tids, _)) in matches.iter().enumerate() {
            ticks.tick_list(here.len() as u32);
            let mut all = here.iter();
            for tid in &tids[i] {
                // Both are in the order of the dictionary.
                if let Some(&(number, _)) = all.find(|(_, t)| t == tid) {
                    stems.mark(number as usize, pattern);
                }
            }
        }
        in_segments.push(here);
    }
    for (pattern, (_, in_memory)) in matches.iter().enumerate() {
        for text in in_memory {
            ticks.tick(1);
            let number = stems.add(text);
            stems.mark(number, pattern);
        }
    }

    let count = stems.texts.len();
    let missing: usize = in_segments.iter().map(|here| count - here.len()).sum();
    if missing > 0 {
        {
            let others = for_each_segment(
                segments,
                many && missing > PARALLEL_WORDS,
                look.clock,
                |i, seg| {
                    let mut known = vec![false; count];
                    for &(number, _) in &in_segments[i] {
                        known[number as usize] = true;
                    }
                    let unknown = (0..count).filter(|&number| !known[number]);
                    let ticks = Ticks::new(look.clock);
                    let found = unknown.filter_map(|number| {
                        ticks.tick(1);
                        let (tid, _) = seg.dict().lookup_term(stems.texts[number])?;
                        Some((number as u32, tid))
                    });
                    found.collect::<Vec<_>>()
                },
            );
            for (here, others) in in_segments.iter_mut().zip(others) {
                if !others.is_empty() {
                    here.extend(others);
                    crate::sort::unstable_by(here, |a, b| a.1.cmp(&b.1));
                }
            }
        }
    }
    for (seg, here) in segments.iter().zip(&in_segments) {
        for &(number, tid) in here {
            ticks.tick(1);
            let df = &mut stems.dfs[number as usize];
            *df = df.saturating_add(seg.dict().term_meta(tid).df);
        }
    }

    let mut from_memory: Vec<usize> = Vec::new();
    if !l0.is_empty() {
        for (number, text) in stems.texts.iter().enumerate() {
            ticks.tick(1);
            let df = l0.term_df(text);
            if df > 0 {
                stems.dfs[number] = stems.dfs[number].saturating_add(df);
                from_memory.push(number);
            }
        }
        // Also in the order of a dictionary, so that sums round the same way.
        ticks.sort(&mut from_memory, |&a, &b| stems.texts[a].cmp(stems.texts[b]));
    }
    if let Some(customer) = customer {
        (total_docs, stems.dfs) = l0.customer_counts(customer, &stems.texts, look.clock);
        {
            let words: usize = in_segments.iter().map(Vec::len).sum();
            let counts = for_each_segment(
                segments,
                many && words > PARALLEL_COUNTS,
                look.clock,
                |i, seg| {
                    let (range, docs) = CustomerRange::of(seg, customer)?;
                    let ticks = Ticks::new(look.clock);
                    let df = |&(_, tid): &(u32, u32)| {
                        ticks.tick(1);
                        range.df(tid, seg.dict().term_meta(tid))
                    };
                    Some((docs, in_segments[i].iter().map(df).collect::<Vec<_>>()))
                },
            );
            for (here, found) in in_segments.iter().zip(counts) {
                let Some((docs, dfs)) = found else { continue };
                total_docs += docs;
                for (&(number, _), df) in here.iter().zip(dfs) {
                    stems.dfs[number as usize] += df;
                }
            }
        }
        total_docs = total_docs.max(1);
    }
    let idfs: Vec<f32> =
        stems.dfs.iter().map(|&df| idf(total_docs, df.min(total_docs).max(1))).collect();
    let mut all_stems = Vec::new();
    if keep_stems {
        let of = |number| {
            ticks.tick(1);
            let bits = (0..patterns.len().min(64)).filter(|&p| stems.is_of(number, p));
            bits.fold(0, |all, p| all | 1 << p)
        };
        all_stems.extend(stems.texts.iter().zip(&idfs).enumerate().map(
            |(number, (&stem, &idf))| Searched { stem: stem.to_owned(), idf, patterns: of(number) },
        ));
        ticks.sort(&mut all_stems, |a: &Searched, b| a.stem.cmp(&b.stem));
    }
    let segments = {
        let lists_of = |(seg, mut here): (&Arc<MmapSegment>, Vec<(u32, u32)>)| {
            // The word that matches can be in a title elsewhere, and the stem only in bodies here.
            let ticks = Ticks::new(look.clock);
            ticks.tick_list(here.len() as u32);
            here.retain(|&(_, tid)| in_fields(seg, tid, field_mask));
            let of = |pattern| -> Vec<ScoredMeta> {
                ticks.tick_list(here.len() as u32);
                here.iter()
                    .map(|&(number, tid)| (number as usize, tid))
                    .filter(|&(number, _)| stems.is_of(number, pattern))
                    .map(|(number, tid)| {
                        ScoredMeta::with_global_idf(tid, seg.dict().term_meta(tid), idfs[number])
                    })
                    .collect()
            };
            let lists: Vec<_> = (0..patterns.len()).map(of).collect();
            if each && lists.iter().any(Vec::is_empty) {
                return Vec::new();
            }
            lists
        };
        #[cfg(target_family = "wasm")]
        {
            let _ = many;
            segments.iter().zip(in_segments).map(lists_of).collect()
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let words: usize = in_segments.iter().map(Vec::len).sum();
            if many && words * patterns.len() > PARALLEL_WORDS {
                segments
                    .par_iter()
                    .zip(in_segments)
                    .map(|x| look.clock.thread(|| lists_of(x)))
                    .collect()
            } else {
                segments.iter().zip(in_segments).map(lists_of).collect()
            }
        }
    };
    let in_memory = |pattern| {
        ticks.tick_list(from_memory.len() as u32);
        (0..from_memory.len()).filter(|&i| stems.is_of(from_memory[i], pattern)).collect()
    };
    Expanded {
        segments,
        in_memory: (0..patterns.len()).map(in_memory).collect(),
        memory_stems: from_memory.iter().map(|&n| stems.texts[n].to_owned()).collect(),
        memory_idfs: from_memory.iter().map(|&number| idfs[number]).collect(),
        stems: all_stems,
    }
}

/// The stems that each pattern stands for in one index.
pub(super) fn stems_of(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    look: &Lookup<'_>,
    patterns: &[Pattern<'_>],
    field_mask: FieldMask,
) -> Vec<StemList> {
    let many = has_work_for_threads(segments);
    let of = |pattern: &Pattern<'_>| {
        let (tids, in_memory) = pattern.matches(segments, l0, field_mask, look);
        let words: usize = tids.iter().map(Vec::len).sum();
        let mut lists =
            for_each_segment(segments, many && words > PARALLEL_WORDS, look.clock, |i, seg| {
                let mut cache = TermStringCache::default();
                let mut list = StemList::default();
                for &tid in Ticks::new(look.clock).each(tids[i].iter()) {
                    list.push(seg.dict().get_term_cached(tid, &mut cache));
                }
                list
            });
        if let ([list], true) = (&mut *lists, in_memory.is_empty()) {
            return std::mem::take(list);
        }
        let saved = lists.iter().flat_map(StemList::iter);
        let stems = saved.chain(in_memory.iter().map(String::as_str)).collect();
        StemList::of(stems, look.clock)
    };
    patterns.iter().map(of).collect()
}

/// As `expand_everywhere`, for stems and weights that were found over several indexes. The stems for an
/// explanation come from `Weights::into_searched`, once for all indexes. `of_pattern` says for each
/// pattern where its stems are among those of `weights`.
pub(super) fn expand_weighed(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    clock: &Clock,
    weights: &Weights,
    of_pattern: &[Vec<usize>],
    each: bool,
    field_mask: FieldMask,
) -> Expanded {
    let texts = &weights.stems.all;
    let mut wanted = of_pattern.concat();
    if of_pattern.len() > 1 {
        wanted.sort_unstable();
        wanted.dedup();
    }
    if each && of_pattern.iter().any(Vec::is_empty) {
        wanted.clear();
    }
    let words = wanted.len() * segments.len();
    let many = has_work_for_threads(segments) && words > PARALLEL_WORDS;
    let segments = for_each_segment(segments, many, clock, |_, seg| {
        // Only what is here, because the other indexes can have many more.
        let ticks = Ticks::new(clock);
        let find = |&number: &usize| {
            ticks.tick(1);
            let (tid, meta) = seg.dict().lookup_term(&texts[number])?;
            let counts = in_fields(seg, tid, field_mask);
            counts.then(|| (number, ScoredMeta::with_global_idf(tid, meta, weights.idfs[number])))
        };
        let here: Vec<(usize, ScoredMeta)> = wanted.iter().filter_map(find).collect();
        let of = |places: &Vec<usize>| {
            ticks.tick_list(here.len() as u32);
            // Both are in order.
            let mut rest = places.iter().copied().peekable();
            let is_of = |&&(number, _): &&(usize, ScoredMeta)| {
                while rest.next_if(|&place| place < number).is_some() {}
                rest.peek() == Some(&number)
            };
            here.iter().filter(is_of).map(|&(_, meta)| meta).collect()
        };
        let lists: Vec<Vec<ScoredMeta>> = of_pattern.iter().map(of).collect();
        if each && lists.iter().any(Vec::is_empty) {
            Vec::new()
        } else {
            lists
        }
    });
    let mut from_memory: Vec<usize> = Vec::new();
    if !l0.is_empty() {
        let ticks = Ticks::new(clock);
        from_memory.extend(wanted.iter().copied().filter(|&i| {
            ticks.tick(1);
            l0.term_df(&texts[i]) > 0
        }));
    }
    let places = |of: &Vec<usize>| {
        of.iter().filter_map(|i| from_memory.binary_search(i).ok()).collect::<Vec<_>>()
    };
    Expanded {
        segments,
        in_memory: of_pattern.iter().map(places).collect(),
        memory_stems: from_memory.iter().map(|&i| texts[i].clone()).collect(),
        memory_idfs: from_memory.iter().map(|&i| weights.idfs[i]).collect(),
        stems: Vec::new(),
    }
}

fn resolve_prefix_tids(
    seg: &MmapSegment,
    prefix: &str,
    field_mask: FieldMask,
    out: &mut Collected<'_>,
) {
    let infix = seg.infix();
    if prefix.is_empty() {
        return;
    }
    let need = required_mark(field_mask);
    for block in infix.blocks_with_prefix(prefix.as_bytes()) {
        out.next_block();
        infix.for_each_in_block(block, prefix.len()..usize::MAX, |word, spelling| {
            if word.starts_with(prefix.as_bytes()) && (spelling.marks() & need) == need {
                out.tids.push(spelling.term());
            }
        });
    }
}

#[inline]
fn doc_allowed_by_filter(doc: u32, cf: Option<&crate::segment::CachedFilter>) -> bool {
    use crate::segment::CachedFilter;
    match cf {
        None => true,
        Some(CachedFilter::Empty) => false,
        Some(CachedFilter::Range(lo, hi)) => doc >= *lo && doc <= *hi,
        Some(CachedFilter::Bitmap(bm)) => bm.contains(doc),
        Some(CachedFilter::Exclude(ex)) => !ex.contains(doc),
    }
}

/// Whether `tid` in `seg` has at least one non-tombstoned posting allowed by `cf` and matching
/// `field_mask`.
fn has_live_term_in_seg(
    seg: &MmapSegment,
    ts: &SegmentTombstones,
    cf: Option<&crate::segment::CachedFilter>,
    tid: u32,
    meta: TermMeta,
    field_mask: FieldMask,
    ticks: &Ticks<'_>,
) -> bool {
    use crate::segment::CachedFilter;
    if matches!(cf, Some(CachedFilter::Empty)) || !in_fields(seg, tid, field_mask) {
        return false;
    }
    if meta.is_pulsed() {
        let doc = meta.pulsed_doc();
        return !ts.contains(doc)
            && doc_allowed_by_filter(doc, cf)
            && field_mask.has(meta.pulsed_pos());
    }
    if ts.is_empty() && cf.is_none() {
        return true;
    }
    let bounds = match cf {
        Some(CachedFilter::Range(lo, hi)) => Some((*lo, *hi)),
        Some(CachedFilter::Bitmap(bm)) => bm.min().zip(bm.max()),
        None | Some(CachedFilter::Empty | CachedFilter::Exclude(_)) => None,
    };
    let bp = BitPacker4x::new();
    let mut cursor = PostingCursor::new(&seg.postings, ScoredMeta::with_global_idf(tid, meta, 1.0));
    if let Some((lo, _)) = bounds {
        if !cursor.seek_block(lo) {
            return false;
        }
        while !cursor.exhausted && cursor.current_doc() < lo {
            cursor.next_doc(bp);
        }
    }
    let mut pos_block = DecodedPosBlock::default();
    let mut positions = Vec::new();
    while !cursor.exhausted {
        ticks.tick(1);
        let doc = cursor.current_doc();
        if let Some((_, hi)) = bounds {
            if doc > hi {
                break;
            }
        }
        if !ts.contains(doc) && doc_allowed_by_filter(doc, cf) {
            let matched = match field_mask {
                FieldMask::All => true,
                FieldMask::TitleAndCode => cursor.current_packed_tf(bp) & 1 != 0,
                FieldMask::Title => cursor.current_packed_tf(bp) & 2 != 0,
                FieldMask::Heading => cursor.current_packed_tf(bp) & 4 != 0,
                FieldMask::Code => {
                    cursor.current_packed_tf(bp) & 1 != 0 && {
                        cursor.current_positions(
                            bp,
                            &seg.positions,
                            &mut pos_block,
                            &mut positions,
                            ticks,
                        );
                        positions.iter().any(|&p| field_mask.has(p))
                    }
                }
                FieldMask::Body => {
                    cursor.current_packed_tf(bp) & 5 == 0 || {
                        cursor.current_positions(
                            bp,
                            &seg.positions,
                            &mut pos_block,
                            &mut positions,
                            ticks,
                        );
                        positions.iter().any(|&p| field_mask.has(p))
                    }
                }
            };
            if matched {
                return true;
            }
        }
        cursor.next_doc(bp);
    }
    false
}

/// Whether `prefix` matches at least one live exact/synonym stem or dictionary prefix in `parts`
/// allowed by `filter` and within `field_mask`.
pub(super) fn has_prefix_match(
    parts: &[super::Part<'_>],
    schema: &crate::schema::IndexSchema,
    prefix: &str,
    field_mask: FieldMask,
    filter: &crate::doc::FilterSpec,
) -> bool {
    use crate::segment::CachedFilter;
    let lower = crate::analyzer::lowercase(prefix);
    if lower.is_empty() {
        return true;
    }
    let analyzer = Analyzer::new(schema.language);
    let exact_stems = schema.synonyms.stems(&lower, analyzer);
    for part in parts {
        let ticks = Ticks::new(part.clock);
        let part_filter = part.filter_for(filter);
        if part.l0.has_live_terms_or_prefix(&exact_stems, &lower, field_mask, &part_filter, &ticks)
        {
            return true;
        }
        let filter_empty = part_filter.is_empty();
        let filter_flags = if filter_empty {
            super::filter::FilterFlags::PLAIN
        } else {
            super::filter::FilterFlags::of(&part_filter)
        };
        for (seg, ts) in part.segments.iter().zip(part.tombstones) {
            if u64::from(seg.meta.doc_count) <= ts.len() {
                continue;
            }
            let cf = if filter_empty {
                None
            } else {
                let resolved = super::filter::resolve_filter_with_flags(
                    seg,
                    &part_filter,
                    filter_flags,
                    &ticks,
                );
                if matches!(resolved, Some(CachedFilter::Empty)) {
                    continue;
                }
                resolved
            };
            for stem in &exact_stems {
                if seg.dict().lookup_term(stem).is_some_and(|(tid, meta)| {
                    has_live_term_in_seg(seg, ts, cf.as_ref(), tid, meta, field_mask, &ticks)
                }) {
                    return true;
                }
            }
            let infix = seg.infix();
            let need = required_mark(field_mask);
            let mut seen_tids = KeyedSet::default();
            for block in infix.blocks_with_prefix(lower.as_bytes()) {
                ticks.tick(4);
                let mut found = false;
                infix.for_each_in_block(block, lower.len()..usize::MAX, |word, spelling| {
                    if !found
                        && word.starts_with(lower.as_bytes())
                        && (spelling.marks() & need) == need
                    {
                        let tid = spelling.term();
                        if seen_tids.insert(tid)
                            && has_live_term_in_seg(
                                seg,
                                ts,
                                cf.as_ref(),
                                tid,
                                seg.dict().term_meta(tid),
                                field_mask,
                                &ticks,
                            )
                        {
                            found = true;
                        }
                    }
                });
                if found {
                    return true;
                }
            }
        }
    }
    false
}

fn resolve_end_tids(seg: &MmapSegment, end: &[u8], field_mask: FieldMask, out: &mut Collected<'_>) {
    if end.is_empty() {
        return;
    }
    let (infix, ticks, need) = (seg.infix(), out.ticks, required_mark(field_mask));
    let mut find_in = |block: usize| {
        out.next_block();
        infix.for_each_in_block(block, end.len()..usize::MAX, |word, spelling| {
            if word.ends_with(end) && (spelling.marks() & need) == need {
                out.tids.push(spelling.term());
            }
        });
    };
    if end.len() > 1 {
        let blocks = infix.blocks_with(end, field_mask.is_title_or_code(), ticks);
        for block in blocks {
            find_in(block as usize);
        }
    } else {
        // No table says which blocks have a single letter.
        (0..infix.block_count()).for_each(find_in);
    }
}

#[inline]
const fn required_mark(field_mask: FieldMask) -> u8 {
    match field_mask {
        FieldMask::Heading => crate::infix::IN_HEADING,
        FieldMask::TitleAndCode | FieldMask::Title | FieldMask::Code => crate::infix::IN_TITLE_CODE,
        FieldMask::All | FieldMask::Body => 0,
    }
}

/// `str::contains` prepares a search first, which takes longer than comparing a single word.
#[inline]
fn contains(word: &[u8], needle: &[u8]) -> bool {
    let (first, rest) = (needle[0], &needle[1..]);
    word.len() >= needle.len()
        && word[..=word.len() - needle.len()]
            .iter()
            .enumerate()
            .any(|(i, &b)| b == first && word[i + 1..].starts_with(rest))
}

/// The same for a word that is not shorter than `needle` and can have millions of letters. The time is that of
/// reading both, also when they have the same letters again and again.
#[inline(never)]
fn long_contains(word: &[u8], needle: &[u8], ticks: &Ticks<'_>) -> bool {
    let (more, piece) = (needle.len() - 1, needle.len().max(LONG_WORD));
    let finder = memmem::Finder::new(needle);
    (0..word.len() - more).step_by(piece).any(|from| {
        ticks.look();
        finder.find(&word[from..word.len().min(from + piece + more)]).is_some()
    })
}

fn resolve_exact_tid(
    seg: &MmapSegment,
    analyzer: Analyzer,
    needle: &str,
    field_mask: FieldMask,
    out: &mut Collected<'_>,
) {
    out.ticks.tick(1);
    analyzer.with_stem_lower(needle, |stem| {
        if let Some((tid, _)) = seg.dict().lookup_term(stem) {
            if in_fields(seg, tid, field_mask) {
                out.tids.push(tid);
            }
        }
    });
}

fn resolve_infix_tids(
    seg: &MmapSegment,
    needle: &str,
    field_mask: FieldMask,
    out: &mut Collected<'_>,
) {
    if needle.len() < 2 {
        return;
    }

    let (infix, needle, ticks, need) =
        (seg.infix(), needle.as_bytes(), out.ticks, required_mark(field_mask));
    for block in infix.blocks_with(needle, field_mask.is_title_or_code(), ticks) {
        out.next_block();
        let (block, lengths) = (block as usize, needle.len()..usize::MAX);
        if infix.has_length(block, LONG_WORD, usize::MAX) {
            infix.for_each_in_block(block, lengths, |word, spelling| {
                if (spelling.marks() & need) == need && long_contains(word, needle, ticks) {
                    out.tids.push(spelling.term());
                }
            });
            continue;
        }
        infix.for_each_in_block(block, lengths, |word, spelling| {
            if (spelling.marks() & need) == need && contains(word, needle) {
                out.tids.push(spelling.term());
            }
        });
    }
}

fn resolve_fuzzy_tids(
    seg: &MmapSegment,
    analyzer: Analyzer,
    lower: &str,
    max_dist: u8,
    field_mask: FieldMask,
    out: &mut Collected<'_>,
) {
    let max_dist = max_dist.min(2);

    analyzer.with_stem_lower(lower, |stem| {
        if let Some((tid, _)) = seg.dict().lookup_term(stem) {
            out.tids.push(tid);
        }
    });
    // The word itself is found again below if it is here.
    out.counted = out.tids.len();

    let (infix, bytes, ticks) = (seg.infix(), lower.as_bytes(), out.ticks);
    let first = (bytes.len() / 3).min(3);
    let mut swapped = bytes.to_vec();
    if first > 0 {
        swapped.swap(first - 1, first);
    }
    let need = required_mark(field_mask);
    let mut seen = false;
    let mut find = |word: &[u8], spelling: Spelling| {
        if (spelling.marks() & need) == need {
            seen |= word == swapped;
            out.tids.push(spelling.term());
            out.count_some();
        }
    };
    if max_dist == 1 && bytes.len() > 2 {
        // One mistake is either after the first letters, or it leaves all the other letters in place,
        // or it swaps the two between them.
        let same_start = infix.blocks_with_prefix(&bytes[..first]);
        infix.for_each_near(same_start.clone(), bytes, 1, ticks, &mut find);
        for block in infix.blocks_with(&bytes[first..], field_mask.is_title_or_code(), ticks) {
            if !same_start.contains(&(block as usize)) {
                ticks.tick(4);
                infix.for_each_in_block(
                    block as usize,
                    bytes.len() - 1..bytes.len() + 2,
                    |w, s| {
                        if byte_edits_bounded(bytes, w, 1).is_some() {
                            find(w, s);
                        }
                    },
                );
            }
        }
        // It can be in a block of the others.
        if !seen {
            let swapped = infix.lookup(&swapped).filter(|&s| (s.marks() & need) == need);
            out.tids.extend(swapped.map(Spelling::term));
        }
    } else {
        infix.for_each_near(0..infix.block_count(), bytes, max_dist, ticks, &mut find);
    }
}

/// Collects `(surface_spelling, stem, edit_distance)` pairs within `max_dist` UTF-8 byte edits of
/// `lower` across L0 and all segments of every source index, preserving surface spellings even
/// under stemming.
#[cold]
#[inline(never)]
pub(super) fn surfaces_near_everywhere(
    sources: &[(&[Arc<MmapSegment>], &L0Memtable)],
    analyzer: Analyzer,
    lower: &str,
    max_dist: u8,
    field_mask: FieldMask,
    clock: &Clock,
) -> Vec<(String, String, u8)> {
    let max_dist = max_dist.min(2);
    let ticks = Ticks::new(clock);
    let look = Lookup::new(clock);
    let pattern = Pattern::Typo { word: lower, max_dist, analyzer };
    let mut best: KeyedMap<(String, String), u8> = KeyedMap::default();
    let mut seen_count = 0usize;

    let mut record = |surface: &str, stem: &str, dist: u8| {
        if let Some(prev) = best.get_mut(&(surface.to_owned(), stem.to_owned())) {
            if dist < *prev {
                *prev = dist;
            }
            return;
        }
        seen_count += 1;
        if seen_count >= AT_ONCE {
            look.take(std::mem::take(&mut seen_count), pattern);
        }
        best.insert((surface.to_owned(), stem.to_owned()), dist);
    };

    // Always include the exact spelling when its stem exists in any source's L0 or segments.
    let exact_stem = analyzer.stem_lower(lower).into_owned();
    let exact_exists = sources.iter().any(|&(segments, l0)| {
        l0.term_df(&exact_stem) > 0
            || segments.iter().any(|seg| {
                seg.dict()
                    .lookup_term(&exact_stem)
                    .is_some_and(|(tid, _)| in_fields(seg, tid, field_mask))
            })
    });
    if exact_exists {
        record(lower, &exact_stem, 0);
    }

    if max_dist > 0 {
        for &(segments, l0) in sources {
            l0.surfaces_near(lower, max_dist, field_mask, &ticks, |w, stem, d| {
                record(w, stem, d);
            });
            #[cfg(not(target_family = "wasm"))]
            {
                let bytes = lower.as_bytes();
                let first = (bytes.len() / 3).min(3);
                let mut swapped = bytes.to_vec();
                if first > 0 {
                    swapped.swap(first - 1, first);
                }
                let need = required_mark(field_mask);
                for seg in segments {
                    let infix = seg.infix();
                    let mut cache = TermStringCache::default();
                    let mut seen_swapped = false;
                    let mut find = |word: &[u8], spelling: Spelling| {
                        if (spelling.marks() & need) == need {
                            if let Some(d) = byte_edits_bounded(bytes, word, max_dist) {
                                seen_swapped |= word == swapped;
                                if let Ok(ws) = std::str::from_utf8(word) {
                                    let stem =
                                        seg.dict().get_term_cached(spelling.term(), &mut cache);
                                    record(ws, stem, d);
                                }
                            }
                        }
                    };
                    if max_dist == 1 && bytes.len() > 2 {
                        let same_start = infix.blocks_with_prefix(&bytes[..first]);
                        infix.for_each_near(same_start.clone(), bytes, 1, &ticks, &mut find);
                        for block in infix.blocks_with(
                            &bytes[first..],
                            field_mask.is_title_or_code(),
                            &ticks,
                        ) {
                            if !same_start.contains(&(block as usize)) {
                                ticks.tick(4);
                                infix.for_each_in_block(
                                    block as usize,
                                    bytes.len() - 1..bytes.len() + 2,
                                    |w, s| find(w, s),
                                );
                            }
                        }
                        if !seen_swapped {
                            if let Some(s) =
                                infix.lookup(&swapped).filter(|&s| (s.marks() & need) == need)
                            {
                                if let Some(d) = byte_edits_bounded(bytes, &swapped, max_dist) {
                                    if let Ok(ws) = std::str::from_utf8(&swapped) {
                                        let stem = seg.dict().get_term_cached(s.term(), &mut cache);
                                        record(ws, stem, d);
                                    }
                                }
                            }
                        }
                    } else {
                        infix.for_each_near(
                            0..infix.block_count(),
                            bytes,
                            max_dist,
                            &ticks,
                            &mut find,
                        );
                    }
                }
            }
            #[cfg(target_family = "wasm")]
            let _ = segments;
        }
    }
    look.take(seen_count, pattern);

    let mut out: Vec<(String, String, u8)> =
        best.into_iter().map(|((surface, stem), dist)| (surface, stem, dist)).collect();
    out.sort_unstable_by(|a, b| {
        a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)).then_with(|| a.1.cmp(&b.1))
    });
    out
}

/// Collects all distinct stems of non-CJK surface words having exact UTF-8 byte length `len`
/// across L0 and all segments of every source index, bounded by `MOST_WORDS`.
#[cold]
#[inline(never)]
pub(super) fn non_cjk_stems_of_len_everywhere(
    sources: &[(&[Arc<MmapSegment>], &L0Memtable)],
    len: usize,
    field_mask: FieldMask,
    clock: &Clock,
) -> Vec<String> {
    let ticks = Ticks::new(clock);
    let look = Lookup::new(clock);
    let pattern = Pattern::Prefix("");
    let mut seen: KeyedSet<String> = KeyedSet::default();
    let mut batch = 0usize;
    let mut add = |stem: &str| {
        if !seen.contains(stem) {
            seen.insert(stem.to_owned());
            batch += 1;
            if batch >= AT_ONCE {
                look.take(std::mem::take(&mut batch), pattern);
            }
        }
    };
    for &(segments, l0) in sources {
        l0.non_cjk_stems_of_len(len, field_mask, &ticks, &mut add);
        #[cfg(not(target_family = "wasm"))]
        {
            let need = required_mark(field_mask);
            for seg in segments {
                let infix = seg.infix();
                let mut cache = TermStringCache::default();
                for block in 0..infix.block_count() {
                    ticks.tick(4);
                    infix.for_each_in_block(block, len..len + 1, |w, s| {
                        if (s.marks() & need) == need
                            && std::str::from_utf8(w).is_ok_and(|ws| {
                                !ws.chars().next().is_some_and(crate::analyzer::is_cjk_start)
                            })
                        {
                            let stem = seg.dict().get_term_cached(s.term(), &mut cache);
                            add(stem);
                        }
                    });
                }
            }
        }
        #[cfg(target_family = "wasm")]
        let _ = segments;
    }
    look.take(batch, pattern);
    let mut out: Vec<String> = seen.into_iter().collect();
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checked::whole;
    use crate::clock::Deadline;
    use crate::schema::{IndexSchema, StemmerMode};
    use crate::{DocInput, TalonEngine};

    fn engine(name: &str, body: String) -> TalonEngine {
        let dir = std::env::temp_dir().join(format!("talon_words_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        engine.upsert_batch_live(vec![DocInput { id: 1, body, ..DocInput::default() }]).unwrap();
        // Nothing is written after this.
        std::fs::remove_dir_all(&dir).unwrap();
        engine
    }

    /// At each letter, the time would be that of the word times that of the part.
    #[test]
    fn a_long_part_is_compared_once_with_each_piece_of_a_long_word() {
        let find = |word: &str, part: &str| {
            let (deadline, looks) = Deadline::at_look(u64::MAX);
            let clock = Clock::new(None, Some(&deadline));
            let found = long_contains(word.as_bytes(), part.as_bytes(), &Ticks::new(&clock));
            (found, looks.count.load(Relaxed))
        };
        let of = |letters: usize, end: &str| "a".repeat(letters) + end;
        for before in [0, 1, 31, 32, 33, 4_999, 5_000, 5_001, 10_000] {
            let word = of(before + 5_000, "b") + &of(20, "");
            let (found, looks) = find(&word, &of(5_000, "b"));
            assert!(found && looks <= 5, "{before}: {found}, {looks} looks");
            let (found, looks) = find(&word, &of(5_000, "c"));
            assert!(!found && looks <= 5, "{before}: {found}, {looks} looks");
        }
        for before in 0..100 {
            let word = of(before, "bc") + &of(70, "");
            assert!(find(&word, "bc").0 && find(&word, "abca").0 == (before > 0), "{before}");
        }
        assert!(find("abc", "abc").0 && !find("abc", "abd").0);
    }

    /// The word itself is looked for as well, also if no word is like it.
    #[test]
    fn a_word_counts_once_in_memory_and_in_a_segment() {
        let dir = std::env::temp_dir().join(format!("talon_words_once_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let body = "mug llama leaving cup cap tea eta".to_owned();
        engine.upsert_batch_live(vec![DocInput { id: 1, body, ..DocInput::default() }]).unwrap();
        let analyzer = Analyzer::new(StemmerMode::English);
        let clock = Clock::new(Some(0), None);
        for place in ["memory", "a segment"] {
            let snap = engine.snap.load_full();
            for (word, max_dist, words) in [
                ("mug", 1, 1),
                ("mug", 2, 2),
                ("llama", 1, 1),
                ("leaving", 1, 1),
                ("leavin", 1, 1),
                ("cup", 1, 2),
                ("leave", 1, 0),
                ("tea", 1, 2),
                ("eta", 1, 2),
            ] {
                let look = Lookup::new(&clock);
                let pattern = Pattern::Typo { word, max_dist, analyzer };
                pattern.matches(&snap.segments, &snap.l0, FieldMask::All, &look);
                let taken = MOST_WORDS as isize - look.left.load(Relaxed);
                assert_eq!(taken, words, "{word}~{max_dist} in {place}");
            }
            engine.flush_l0(1).unwrap();
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each could keep as many as are allowed for all of them before it counts them.
    #[test]
    fn indexes_in_memory_share_the_words_that_they_keep() {
        const EACH: usize = MOST_WORDS / 4 * 3;
        let words = (0..EACH).map(|n| format!("co{n}")).collect::<Vec<_>>().join(" ");
        let engines = ["a", "b"].map(|name| engine(name, words.clone()));
        let clock = Clock::new(Some(0), None);
        let look = Lookup::new(&clock);
        let most = |engine: &TalonEngine| {
            let snap = engine.snap.load_full();
            let error = whole(|| {
                Pattern::Prefix("co").matches(&[], &snap.l0, FieldMask::All, &look);
                Ok(())
            });
            error.is_err()
        };
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        // Neither is done before both have begun.
        let (a, b) = pool.install(|| rayon::join(|| most(&engines[0]), || most(&engines[1])));
        assert!(a || b);
        let kept = look.kept.load(Relaxed);
        assert!(kept <= MOST_WORDS + 2 * AT_ONCE, "{kept}");
    }
}
