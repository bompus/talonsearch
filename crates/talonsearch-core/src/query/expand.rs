use super::cursor::ScoredMeta;
use super::many::{StemList, Weights};
use super::CustomerRange;
use super::PARALLEL_SEG_THRESHOLD;
use crate::analyzer::{byte_edits_bounded, Analyzer};
use crate::codec::idf;
use crate::dict::TermStringCache;
use crate::doc::FieldMask;
use crate::infix::Spelling;
use crate::memtable::L0Memtable;
use crate::segment::MmapSegment;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;

/// Below this many words, a step over the lists of all segments takes less time than waking
/// other threads for it.
const PARALLEL_WORDS: usize = 2048;
/// The same for counting the documents of one customer, which reads the list of each word.
const PARALLEL_COUNTS: usize = 64;

/// What a word must look like to match. All text is in lowercase.
#[derive(Clone, Copy)]
pub(super) enum Pattern<'a> {
    Prefix(&'a str),
    /// Words that end with this.
    End(&'a str),
    /// Any one of these substrings.
    Parts(&'a [String]),
    Typo {
        word: &'a str,
        max_dist: u8,
        analyzer: Analyzer,
    },
}

impl Pattern<'_> {
    /// The stems, in order, of the words in one segment that match.
    pub(super) fn tids_in(self, seg: &MmapSegment, field_mask: FieldMask) -> Vec<u32> {
        match self {
            Self::Prefix(prefix) => resolve_prefix_tids(seg, prefix, field_mask),
            Self::End(end) => resolve_end_tids(seg, end.as_bytes(), field_mask),
            Self::Parts([part]) => resolve_infix_tids(seg, part, field_mask),
            Self::Parts(parts) => {
                let mut tids = Vec::new();
                for part in parts {
                    tids.extend(resolve_infix_tids(seg, part, field_mask));
                }
                tids.sort_unstable();
                tids.dedup();
                tids
            }
            Self::Typo { word, max_dist, analyzer } => {
                resolve_fuzzy_tids(seg, analyzer, word, max_dist, field_mask)
            }
        }
    }

    /// `tids_in` for every segment, and the stems of the words in memory that match.
    pub(super) fn matches(
        self,
        segments: &[Arc<MmapSegment>],
        l0: &L0Memtable,
        field_mask: FieldMask,
    ) -> (Vec<Vec<u32>>, FxHashSet<String>) {
        let many = segments.len() >= PARALLEL_SEG_THRESHOLD;
        let mut in_memory = FxHashSet::default();
        match self {
            Self::Prefix(prefix) => l0.collect_prefix_stems(prefix, field_mask, &mut in_memory),
            Self::End(end) => l0.collect_end_stems(end, field_mask, &mut in_memory),
            Self::Parts(parts) => {
                for part in parts {
                    l0.collect_infix_stems(part, field_mask, &mut in_memory);
                }
            }
            Self::Typo { word, max_dist, analyzer } => {
                l0.collect_fuzzy_stems(word, max_dist, field_mask, &mut in_memory);
                in_memory.insert(analyzer.stem_lower(word).into_owned());
            }
        }
        (for_each_segment(segments, many, |_, seg| self.tids_in(seg, field_mask)), in_memory)
    }
}

fn for_each_segment<T: Send>(
    segments: &[Arc<MmapSegment>],
    parallel: bool,
    run: impl Fn(usize, &MmapSegment) -> T + Sync,
) -> Vec<T> {
    if parallel {
        segments.par_iter().enumerate().map(|(i, seg)| run(i, seg)).collect()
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
pub(super) struct Searched {
    pub(super) stem: String,
    pub(super) idf: f32,
    /// A bit for each pattern that the stem is of. 0 if it was a word of the search itself.
    pub(super) patterns: u64,
}

/// The different stems that the patterns stand for, each under a number.
#[derive(Default)]
struct Stems<'a> {
    numbers: FxHashMap<&'a str, usize>,
    texts: Vec<&'a str>,
    /// How many documents have each.
    dfs: Vec<u32>,
    /// For each pattern, whether it stands for each stem. A list ends after its last stem.
    of_pattern: Vec<Vec<bool>>,
}

impl<'a> Stems<'a> {
    fn add(&mut self, text: &'a str) -> usize {
        let number = *self.numbers.entry(text).or_insert(self.texts.len());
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
    let [title, code, body] = seg.dict().max_field_tfs(tid);
    match field_mask {
        FieldMask::All => true,
        FieldMask::TitleAndCode => title > 0 || code > 0,
        FieldMask::Title => title > 0,
        FieldMask::Code => code > 0,
        FieldMask::Body => body > 0,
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
    patterns: &[Pattern<'_>],
    each: bool,
    field_mask: FieldMask,
    mut total_docs: u32,
    customer: Option<u32>,
    keep_stems: bool,
) -> Expanded {
    let mut matches = Vec::with_capacity(patterns.len());
    for pattern in patterns {
        let (tids, in_memory) = pattern.matches(segments, l0, field_mask);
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
    let many = segments.len() >= PARALLEL_SEG_THRESHOLD;
    // A search can stand for every word of an index, so nothing here is larger than it has to be.
    let (texts, found): (Vec<String>, Vec<Vec<Found>>) =
        for_each_segment(segments, many && words > PARALLEL_WORDS, |i, seg| {
            // Many patterns can stand for one stem. It is read once, in the order of the dictionary.
            let mut tids: Vec<u32> =
                matches.iter().flat_map(|(tids, _)| &tids[i]).copied().collect();
            if patterns.len() > 1 {
                tids.sort_unstable();
                tids.dedup();
            }
            let mut text = String::new();
            let mut cache = TermStringCache::default();
            let found = tids.into_iter().map(|tid| {
                let stem = seg.dict().get_term_cached(tid, &mut cache);
                text.push_str(stem);
                (tid, stem.len() as u32)
            });
            let found = found.collect();
            (text, found)
        })
        .into_iter()
        .unzip();

    let mut stems = Stems { of_pattern: vec![Vec::new(); patterns.len()], ..Stems::default() };
    // For each segment, the number and the term ID of its stems.
    let mut in_segments: Vec<Vec<(u32, u32)>> = Vec::with_capacity(segments.len());
    for (i, (text, found)) in texts.iter().zip(found).enumerate() {
        let mut here = Vec::with_capacity(found.len());
        let mut start = 0;
        for (tid, len) in found {
            let end = start + len as usize;
            here.push((stems.add(&text[start..end]) as u32, tid));
            start = end;
        }
        for (pattern, (tids, _)) in matches.iter().enumerate() {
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
            let number = stems.add(text);
            stems.mark(number, pattern);
        }
    }

    let count = stems.texts.len();
    let missing: usize = in_segments.iter().map(|here| count - here.len()).sum();
    if missing > 0 {
        let others = for_each_segment(segments, many && missing > PARALLEL_WORDS, |i, seg| {
            let mut known = vec![false; count];
            for &(number, _) in &in_segments[i] {
                known[number as usize] = true;
            }
            let unknown = (0..count).filter(|&number| !known[number]);
            let found = unknown.filter_map(|number| {
                let (tid, _) = seg.dict().lookup_term(stems.texts[number])?;
                Some((number as u32, tid))
            });
            found.collect::<Vec<_>>()
        });
        for (here, others) in in_segments.iter_mut().zip(others) {
            if !others.is_empty() {
                here.extend(others);
                here.sort_unstable_by_key(|&(_, tid)| tid);
            }
        }
    }
    for (seg, here) in segments.iter().zip(&in_segments) {
        for &(number, tid) in here {
            let df = &mut stems.dfs[number as usize];
            *df = df.saturating_add(seg.dict().term_meta(tid).df);
        }
    }

    let mut from_memory: Vec<usize> = Vec::new();
    if !l0.is_empty() {
        for (number, text) in stems.texts.iter().enumerate() {
            let df = l0.term_df(text);
            if df > 0 {
                stems.dfs[number] = stems.dfs[number].saturating_add(df);
                from_memory.push(number);
            }
        }
        // Also in the order of a dictionary, so that sums round the same way.
        from_memory.sort_unstable_by_key(|&number| stems.texts[number]);
    }
    if let Some(customer) = customer {
        (total_docs, stems.dfs) = l0.customer_counts(customer, &stems.texts);
        let words: usize = in_segments.iter().map(Vec::len).sum();
        let counts = for_each_segment(segments, many && words > PARALLEL_COUNTS, |i, seg| {
            let (range, docs) = CustomerRange::of(seg, customer)?;
            let df = |&(_, tid): &(u32, u32)| range.df(tid, seg.dict().term_meta(tid));
            Some((docs, in_segments[i].iter().map(df).collect::<Vec<_>>()))
        });
        for (here, found) in in_segments.iter().zip(counts) {
            let Some((docs, dfs)) = found else { continue };
            total_docs += docs;
            for (&(number, _), df) in here.iter().zip(dfs) {
                stems.dfs[number as usize] += df;
            }
        }
        total_docs = total_docs.max(1);
    }
    let idfs: Vec<f32> =
        stems.dfs.iter().map(|&df| idf(total_docs, df.min(total_docs).max(1))).collect();
    let mut all_stems = Vec::new();
    if keep_stems {
        let of = |number| {
            let bits = (0..patterns.len().min(64)).filter(|&p| stems.is_of(number, p));
            bits.fold(0, |all, p| all | 1 << p)
        };
        all_stems.extend(stems.texts.iter().zip(&idfs).enumerate().map(
            |(number, (&stem, &idf))| Searched { stem: stem.to_owned(), idf, patterns: of(number) },
        ));
        all_stems.sort_unstable_by(|a, b| a.stem.cmp(&b.stem));
    }
    let lists_of = |(seg, mut here): (&Arc<MmapSegment>, Vec<(u32, u32)>)| {
        // The word that matches can be in a title elsewhere, and the stem only in bodies here.
        here.retain(|&(_, tid)| in_fields(seg, tid, field_mask));
        let of = |pattern| -> Vec<ScoredMeta> {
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
    let words: usize = in_segments.iter().map(Vec::len).sum();
    let segments = if many && words * patterns.len() > PARALLEL_WORDS {
        segments.par_iter().zip(in_segments).map(lists_of).collect()
    } else {
        segments.iter().zip(in_segments).map(lists_of).collect()
    };
    Expanded {
        segments,
        in_memory: (0..patterns.len())
            .map(|p| (0..from_memory.len()).filter(|&i| stems.is_of(from_memory[i], p)).collect())
            .collect(),
        memory_stems: from_memory.iter().map(|&n| stems.texts[n].to_owned()).collect(),
        memory_idfs: from_memory.iter().map(|&number| idfs[number]).collect(),
        stems: all_stems,
    }
}

/// The stems that each pattern stands for in one index.
pub(super) fn stems_of(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    patterns: &[Pattern<'_>],
    field_mask: FieldMask,
) -> Vec<StemList> {
    let many = segments.len() >= PARALLEL_SEG_THRESHOLD;
    let of = |pattern: &Pattern<'_>| {
        let (tids, in_memory) = pattern.matches(segments, l0, field_mask);
        let words: usize = tids.iter().map(Vec::len).sum();
        let mut lists = for_each_segment(segments, many && words > PARALLEL_WORDS, |i, seg| {
            let mut cache = TermStringCache::default();
            let mut list = StemList::default();
            for &tid in &tids[i] {
                list.push(seg.dict().get_term_cached(tid, &mut cache));
            }
            list
        });
        if let ([list], true) = (&mut *lists, in_memory.is_empty()) {
            return std::mem::take(list);
        }
        let saved = lists.iter().flat_map(StemList::iter);
        StemList::of(saved.chain(in_memory.iter().map(String::as_str)).collect())
    };
    patterns.iter().map(of).collect()
}

/// As `expand_everywhere`, for stems and weights that were found over several indexes. The stems for an
/// explanation come from `Weights::into_searched`, once for all indexes. `of_pattern` says for each
/// pattern where its stems are among those of `weights`.
pub(super) fn expand_weighed(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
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
    let many = segments.len() >= PARALLEL_SEG_THRESHOLD && words > PARALLEL_WORDS;
    let segments = for_each_segment(segments, many, |_, seg| {
        // Only what is here, because the other indexes can have many more.
        let find = |&number: &usize| {
            let (tid, meta) = seg.dict().lookup_term(&texts[number])?;
            let counts = in_fields(seg, tid, field_mask);
            counts.then(|| (number, ScoredMeta::with_global_idf(tid, meta, weights.idfs[number])))
        };
        let here: Vec<(usize, ScoredMeta)> = wanted.iter().filter_map(find).collect();
        let of = |places: &Vec<usize>| {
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
        from_memory.extend(wanted.iter().copied().filter(|&i| l0.term_df(&texts[i]) > 0));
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

fn resolve_prefix_tids(seg: &MmapSegment, prefix: &str, field_mask: FieldMask) -> Vec<u32> {
    let infix = seg.infix();
    let mut tids = Vec::with_capacity(64);
    if prefix.is_empty() {
        return tids;
    }
    for block in infix.blocks_with_prefix(prefix.as_bytes()) {
        infix.for_each_in_block(block, prefix.len()..usize::MAX, |word, spelling| {
            if word.starts_with(prefix.as_bytes()) && is_in(field_mask, spelling) {
                tids.push(spelling.term());
            }
        });
    }
    tids.sort_unstable();
    tids.dedup();
    tids
}

fn resolve_end_tids(seg: &MmapSegment, end: &[u8], field_mask: FieldMask) -> Vec<u32> {
    let mut tids: Vec<u32> = Vec::new();
    if end.is_empty() {
        return tids;
    }
    let infix = seg.infix();
    let mut find_in = |block: usize| {
        infix.for_each_in_block(block, end.len()..usize::MAX, |word, spelling| {
            if word.ends_with(end) && is_in(field_mask, spelling) {
                tids.push(spelling.term());
            }
        });
    };
    if end.len() > 1 {
        let blocks = infix.blocks_with(end, field_mask.is_title_or_code());
        for block in blocks {
            find_in(block as usize);
        }
    } else {
        // No table says which blocks have a single letter.
        (0..infix.block_count()).for_each(find_in);
    }
    tids.sort_unstable();
    tids.dedup();
    tids
}

fn is_in(field_mask: FieldMask, spelling: Spelling) -> bool {
    !field_mask.is_title_or_code() || spelling.in_title_code()
}

/// Returns true iff `prefix` can be the start of some string within OSA distance `max_dist` of `target`.
#[inline]
pub(super) fn prefix_within_osa(prefix: &[u8], target: &[u8], max_dist: usize) -> bool {
    let m = prefix.len();
    if m <= max_dist {
        return true;
    }
    let tlen = target.len().min(m + max_dist).min(63);
    let mut prev2 = [0u8; 64];
    let mut prev1 = [0u8; 64];
    let mut curr = [0u8; 64];
    let md = max_dist as u8;
    for (j, slot) in prev1.iter_mut().enumerate().take(tlen + 1) {
        *slot = j.min(255) as u8;
    }
    for i in 1..=m {
        curr[0] = i.min(255) as u8;
        let mut row_min = curr[0];
        for j in 1..=tlen {
            let cost = u8::from(prefix[i - 1] != target[j - 1]);
            let mut v = (prev1[j].saturating_add(1))
                .min(curr[j - 1].saturating_add(1))
                .min(prev1[j - 1].saturating_add(cost));
            if i > 1 && j > 1 && prefix[i - 1] == target[j - 2] && prefix[i - 2] == target[j - 1] {
                v = v.min(prev2[j - 2].saturating_add(1));
            }
            curr[j] = v;
            if v < row_min {
                row_min = v;
            }
        }
        if row_min > md {
            return false;
        }
        prev2[..=tlen].copy_from_slice(&prev1[..=tlen]);
        prev1[..=tlen].copy_from_slice(&curr[..=tlen]);
    }
    true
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

fn resolve_infix_tids(seg: &MmapSegment, needle: &str, field_mask: FieldMask) -> Vec<u32> {
    let mut tids: Vec<u32> = Vec::new();
    if needle.len() < 2 {
        return tids;
    }

    let (infix, needle) = (seg.infix(), needle.as_bytes());
    for block in infix.blocks_with(needle, field_mask.is_title_or_code()) {
        infix.for_each_in_block(block as usize, needle.len()..usize::MAX, |word, spelling| {
            if is_in(field_mask, spelling) && contains(word, needle) {
                tids.push(spelling.term());
            }
        });
    }
    tids.sort_unstable();
    tids.dedup();
    tids
}

fn resolve_fuzzy_tids(
    seg: &MmapSegment,
    analyzer: Analyzer,
    lower: &str,
    max_dist: u8,
    field_mask: FieldMask,
) -> Vec<u32> {
    let max_dist = max_dist.min(2);
    let mut tids: Vec<u32> = Vec::new();

    analyzer.with_stem_lower(lower, |stem| {
        if let Some((tid, _)) = seg.dict().lookup_term(stem) {
            tids.push(tid);
        }
    });

    let infix = seg.infix();
    let (bytes, most) = (lower.as_bytes(), usize::from(max_dist));
    let lengths = lower.len().saturating_sub(most)..lower.len() + most + 1;
    let mut find_in = |block: usize| {
        infix.for_each_in_block(block, lengths.clone(), |word, spelling| {
            if byte_edits_bounded(bytes, word, max_dist).is_some() && is_in(field_mask, spelling) {
                tids.push(spelling.term());
            }
        });
    };
    let can_have = |block: usize| {
        let (start, len) = infix.common_start(block);
        infix.has_length(block, lengths.start, lengths.end - 1)
            && prefix_within_osa(&start[..len], bytes, most)
    };
    if max_dist == 1 && lower.is_ascii() && bytes.len() > 2 {
        // One mistake is either after the first letter, or it leaves all the other letters in place,
        // or it swaps the first two.
        let same_letter = infix.blocks_with_prefix(&bytes[..1]);
        same_letter.clone().filter(|&block| can_have(block)).for_each(&mut find_in);
        for block in infix.blocks_with(&bytes[1..], field_mask.is_title_or_code()) {
            if !same_letter.contains(&(block as usize)) {
                find_in(block as usize);
            }
        }
        let mut swapped = bytes.to_vec();
        swapped.swap(0, 1);
        tids.extend(infix.lookup(&swapped).filter(|&s| is_in(field_mask, s)).map(Spelling::term));
    } else {
        (0..infix.block_count()).filter(|&block| can_have(block)).for_each(find_in);
    }
    tids.sort_unstable();
    tids.dedup();
    tids
}
