use super::cursor::ScoredMeta;
use super::PARALLEL_SEG_THRESHOLD;
use crate::analyzer::{damerau_levenshtein_bounded, Analyzer};
use crate::codec::idf;
use crate::dict::{pack_gram_key, FrontCodedBlockCache, InfixDict, TermStringCache};
use crate::doc::FieldMask;
use crate::memtable::L0Memtable;
use crate::segment::MmapSegment;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cmp::Ordering;
use std::sync::Arc;

/// A prefix stands for this many words at most, the first ones in byte order.
const MAX_PREFIX_WORDS: usize = 4096;

/// Below this many words, a step over the lists of all segments takes less time than waking
/// other threads for it.
const PARALLEL_WORDS: usize = 2048;

/// What a word must look like to match. All text is in lowercase.
#[derive(Clone, Copy)]
pub(super) enum Pattern<'a> {
    Prefix(&'a str),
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
            Self::Prefix(prefix) => {
                prefix_tids(seg.infix(), &prefix_sids(seg.infix(), prefix), field_mask)
            }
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
    fn matches(
        self,
        segments: &[Arc<MmapSegment>],
        l0: &L0Memtable,
        field_mask: FieldMask,
    ) -> (Vec<Vec<u32>>, FxHashSet<String>) {
        let many = segments.len() >= PARALLEL_SEG_THRESHOLD;
        let mut in_memory = FxHashSet::default();
        match self {
            Self::Prefix(prefix) => {
                let mut sids =
                    for_each_segment(segments, many, |_, seg| prefix_sids(seg.infix(), prefix));
                let mut memory_words = l0.words_with_prefix(prefix);
                let words = sids.iter().map(Vec::len).sum::<usize>() + memory_words.len();
                let last = if words > MAX_PREFIX_WORDS {
                    cut_prefix_words(segments, &memory_words.first(MAX_PREFIX_WORDS), &mut sids)
                } else {
                    None
                };
                let tids = for_each_segment(segments, many && words > PARALLEL_WORDS, |i, seg| {
                    prefix_tids(seg.infix(), &sids[i], field_mask)
                });
                return (tids, memory_words.stems(last.as_deref(), field_mask));
            }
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
    /// The same for memory.
    pub(super) in_memory: Vec<Vec<String>>,
    /// Every stem in `in_memory`, in order, and its weight.
    pub(super) memory_stems: Vec<String>,
    pub(super) memory_idfs: Vec<f32>,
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
    fn add(&mut self, text: &'a str, pattern: usize) -> usize {
        let number = *self.numbers.entry(text).or_insert(self.texts.len());
        if number == self.texts.len() {
            self.texts.push(text);
            self.dfs.push(0);
        }
        let of_pattern = &mut self.of_pattern[pattern];
        if of_pattern.len() <= number {
            of_pattern.resize(number + 1, false);
        }
        of_pattern[number] = true;
        number
    }

    fn is_of(&self, number: usize, pattern: usize) -> bool {
        self.of_pattern[pattern].get(number) == Some(&true)
    }
}

/// A stem in one segment: its pattern, its term ID and the length of its text. The texts follow each
/// other.
type Found = (u32, u32, u32);

/// Whether some document in `seg` has the stem in the fields searched.
fn in_fields(seg: &MmapSegment, tid: u32, field_mask: FieldMask) -> bool {
    let Some([title, code, body]) = seg.dict.max_field_tfs(tid) else {
        return true;
    };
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
/// share a segment.
pub(super) fn expand_everywhere(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    patterns: &[Pattern<'_>],
    field_mask: FieldMask,
    total_docs: u32,
) -> Expanded {
    let mut matches = Vec::with_capacity(patterns.len());
    for pattern in patterns {
        let (tids, in_memory) = pattern.matches(segments, l0, field_mask);
        // Every pattern is required, so the others need no look.
        if in_memory.is_empty() && tids.iter().all(Vec::is_empty) {
            return Expanded {
                segments: vec![Vec::new(); segments.len()],
                in_memory: Vec::new(),
                memory_stems: Vec::new(),
                memory_idfs: Vec::new(),
            };
        }
        matches.push((tids, in_memory));
    }
    let words: usize = matches.iter().flat_map(|(tids, _)| tids).map(Vec::len).sum();
    let many = segments.len() >= PARALLEL_SEG_THRESHOLD;
    // A search can stand for every word of an index, so nothing here is larger than it has to be.
    let (texts, found): (Vec<String>, Vec<Vec<Found>>) =
        for_each_segment(segments, many && words > PARALLEL_WORDS, |i, seg| {
            let mut text = String::new();
            let mut found = Vec::with_capacity(matches.iter().map(|(tids, _)| tids[i].len()).sum());
            let mut cache = TermStringCache::default();
            for (pattern, (tids, _)) in (0u32..).zip(&matches) {
                for &tid in &tids[i] {
                    let stem = seg.dict.get_term_cached(tid, &mut cache);
                    text.push_str(stem);
                    found.push((pattern, tid, stem.len() as u32));
                }
            }
            (text, found)
        })
        .into_iter()
        .unzip();

    let mut stems = Stems { of_pattern: vec![Vec::new(); patterns.len()], ..Stems::default() };
    // For each segment, the number and the term ID of its stems.
    let mut in_segments: Vec<Vec<(u32, u32)>> = Vec::with_capacity(segments.len());
    for (text, found) in texts.iter().zip(found) {
        let mut here = Vec::with_capacity(found.len());
        let mut start = 0;
        for (pattern, tid, len) in found {
            let end = start + len as usize;
            here.push((stems.add(&text[start..end], pattern as usize) as u32, tid));
            start = end;
        }
        // In the order of the segment's dictionary. Two patterns can stand for one stem.
        if patterns.len() > 1 {
            here.sort_unstable_by_key(|&(_, tid)| tid);
            here.dedup();
        }
        in_segments.push(here);
    }
    for (pattern, (_, in_memory)) in matches.iter().enumerate() {
        for text in in_memory {
            stems.add(text, pattern);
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
                let (tid, _) = seg.dict.lookup_term(stems.texts[number])?;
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
            *df = df.saturating_add(seg.dict.term_meta(tid).df);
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
    let idfs: Vec<f32> =
        stems.dfs.iter().map(|&df| idf(total_docs, df.min(total_docs).max(1))).collect();
    let segments = segments
        .iter()
        .zip(in_segments)
        .map(|(seg, mut here)| {
            // The word that matches can be in a title elsewhere, and the stem only in bodies here.
            here.retain(|&(_, tid)| in_fields(seg, tid, field_mask));
            let of = |pattern| -> Vec<ScoredMeta> {
                here.iter()
                    .map(|&(number, tid)| (number as usize, tid))
                    .filter(|&(number, _)| stems.is_of(number, pattern))
                    .map(|(number, tid)| {
                        ScoredMeta::with_global_idf(tid, seg.dict.term_meta(tid), idfs[number])
                    })
                    .collect()
            };
            let lists: Vec<_> = (0..patterns.len()).map(of).collect();
            if lists.iter().any(Vec::is_empty) {
                return Vec::new();
            }
            lists
        })
        .collect();
    let texts_of = |numbers: &mut dyn Iterator<Item = &usize>| -> Vec<String> {
        numbers.map(|&number| stems.texts[number].to_owned()).collect()
    };
    Expanded {
        segments,
        in_memory: (0..patterns.len())
            .map(|p| texts_of(&mut from_memory.iter().filter(|&&number| stems.is_of(number, p))))
            .collect(),
        memory_stems: texts_of(&mut from_memory.iter()),
        memory_idfs: from_memory.iter().map(|&number| idfs[number]).collect(),
    }
}

/// The first words of a segment that start with `prefix`, in order.
fn prefix_sids(infix: &InfixDict, prefix: &str) -> Vec<u32> {
    let mut sids = Vec::with_capacity(64);
    infix.surfaces.collect_prefix_ids(prefix.as_bytes(), MAX_PREFIX_WORDS, &mut sids);
    sids
}

fn prefix_tids(infix: &InfixDict, sids: &[u32], field_mask: FieldMask) -> Vec<u32> {
    let tc_only = field_mask.is_title_or_code();
    let mut tids: Vec<u32> = sids
        .iter()
        .filter(|&&sid| !tc_only || infix.surface_in_title_code(sid))
        .map(|&sid| infix.surface_term_id(sid))
        .collect();
    tids.sort_unstable();
    tids.dedup();
    tids
}

/// Leaves in `sids` only the first `MAX_PREFIX_WORDS` words of all segments and memory together, and
/// returns the last of those, or `None` when there are no more than that.
fn cut_prefix_words(
    segments: &[Arc<MmapSegment>],
    in_memory: &[&str],
    sids: &mut [Vec<u32>],
) -> Option<String> {
    let many = segments.len() >= PARALLEL_SEG_THRESHOLD;
    let texts = for_each_segment(segments, many, |i, seg| {
        let mut cache = FrontCodedBlockCache::default();
        let (mut text, mut ends) = (String::new(), Vec::with_capacity(sids[i].len()));
        for &sid in &sids[i] {
            text.push_str(cache.get(&seg.infix().surfaces, sid));
            ends.push(text.len());
        }
        (text, ends)
    });
    let mut lists: Vec<Vec<&str>> = Vec::with_capacity(texts.len() + 1);
    for (text, ends) in &texts {
        let mut start = 0;
        lists
            .push(ends.iter().map(|&end| &text[std::mem::replace(&mut start, end)..end]).collect());
    }
    let first = lists
        .par_iter()
        .cloned()
        .chain(rayon::iter::once(in_memory.to_vec()))
        .reduce(Vec::new, first_of_both);
    let last = *first.get(MAX_PREFIX_WORDS - 1)?;
    for (sids, words) in sids.iter_mut().zip(&lists) {
        sids.truncate(words.partition_point(|w| *w <= last));
    }
    Some(last.to_owned())
}

/// The first `MAX_PREFIX_WORDS` different words of two sorted lists.
fn first_of_both<'a>(left: Vec<&'a str>, right: Vec<&'a str>) -> Vec<&'a str> {
    if left.is_empty() {
        return right;
    }
    if right.is_empty() {
        return left;
    }
    let mut out = Vec::with_capacity((left.len() + right.len()).min(MAX_PREFIX_WORDS));
    let (mut left, mut right) = (left.into_iter().peekable(), right.into_iter().peekable());
    while out.len() < MAX_PREFIX_WORDS {
        let order = match (left.peek(), right.peek()) {
            (Some(l), Some(r)) => l.cmp(r),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => break,
        };
        let from_left = if order.is_le() { left.next() } else { None };
        let from_right = if order.is_ge() { right.next() } else { None };
        out.extend(from_left.or(from_right));
    }
    out
}

/// Returns true iff `prefix` can be the start of some string within OSA distance `max_dist` of `target`.
#[inline]
fn prefix_within_osa(prefix: &[u8], target: &[u8], max_dist: usize) -> bool {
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

    let infix = seg.infix();
    let title_code = field_mask.is_title_or_code();
    if needle.is_ascii() && infix.surfaces.block_count() >= 64 {
        let nb = needle.as_bytes();
        let width = nb.len().min(3);
        let grams = infix.block_grams(width, title_code);
        let mut raw_lists: Vec<&[u8]> = Vec::with_capacity(nb.len() - width + 1);
        for start in 0..=nb.len() - width {
            let gk = pack_gram_key(&nb[start..start + width]);
            if let Some(blks) = grams.lookup_block_bytes(gk) {
                raw_lists.push(blks);
            } else {
                return tids;
            }
        }
        raw_lists.sort_unstable_by_key(|l| l.len());
        let mut cand_blocks = Vec::new();
        InfixDict::decode_gram_slice(raw_lists[0], &mut cand_blocks);
        if cand_blocks.len() > 8 && raw_lists.len() > 1 {
            let mut scratch = Vec::new();
            for raw in &raw_lists[1..] {
                InfixDict::decode_gram_slice(raw, &mut scratch);
                cand_blocks.retain(|blk| scratch.binary_search(blk).is_ok());
                if cand_blocks.len() <= 4 {
                    break;
                }
            }
        }
        let nb_len = needle.len();
        for blk in cand_blocks {
            let b = blk as usize;
            infix.surfaces.for_each_bytes_in_blocks(b, b + 1, nb_len, usize::MAX, |sid, s| {
                if (!title_code || infix.surface_in_title_code(sid))
                    && contains(s, needle.as_bytes())
                {
                    tids.push(infix.surface_term_id(sid));
                }
            });
        }
    } else {
        let nb_len = needle.len();
        infix.surfaces.for_each_bytes_in_blocks(
            0,
            infix.surfaces.block_count(),
            nb_len,
            usize::MAX,
            |sid, s| {
                if (!title_code || infix.surface_in_title_code(sid))
                    && contains(s, needle.as_bytes())
                {
                    tids.push(infix.surface_term_id(sid));
                }
            },
        );
    }
    tids.sort_unstable();
    tids.dedup();
    tids
}

fn probe_dist1_byte0(
    infix: &InfixDict,
    wanted: impl Fn(u32) -> bool,
    bytes: &[u8],
    sub_buf: &mut [u8],
    ins_buf: &mut [u8],
    tids: &mut Vec<u32>,
) {
    let blen = bytes.len();
    if blen >= 2 {
        if let Some(sid) = infix.surfaces.lookup(&bytes[1..]).filter(|&s| wanted(s)) {
            tids.push(infix.surface_term_id(sid));
        }
        if bytes[0] != bytes[1] {
            sub_buf[0] = bytes[1];
            sub_buf[1] = bytes[0];
            sub_buf[2..blen].copy_from_slice(&bytes[2..]);
            if let Some(sid) = infix.surfaces.lookup(&sub_buf[..blen]).filter(|&s| wanted(s)) {
                tids.push(infix.surface_term_id(sid));
            }
        }
    }
    sub_buf[1..blen].copy_from_slice(&bytes[1..]);
    ins_buf[1..=blen].copy_from_slice(bytes);
    let fb = &infix.surfaces.first_byte_blocks;
    for c in (b'a'..=b'z').chain(b'0'..=b'9') {
        let (s, e) = fb[c as usize];
        if s >= e {
            continue;
        }
        if c != bytes[0] {
            sub_buf[0] = c;
            if let Some(sid) = infix.surfaces.lookup(&sub_buf[..blen]).filter(|&s| wanted(s)) {
                tids.push(infix.surface_term_id(sid));
            }
        }
        ins_buf[0] = c;
        if let Some(sid) = infix.surfaces.lookup(&ins_buf[..=blen]).filter(|&s| wanted(s)) {
            tids.push(infix.surface_term_id(sid));
        }
    }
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
        if let Some((tid, _)) = seg.dict.lookup_term(stem) {
            tids.push(tid);
        }
    });

    let infix = seg.infix();
    let wanted = |sid: u32| !field_mask.is_title_or_code() || infix.surface_in_title_code(sid);
    if infix.surfaces.is_empty() {
        return tids;
    }

    let min_l = lower.len().saturating_sub(max_dist as usize);
    let max_l = lower.len() + max_dist as usize;
    let bytes = lower.as_bytes();

    if max_dist == 1 && !bytes.is_empty() && lower.is_ascii() && infix.surfaces.len() >= 1024 {
        // Exact first-byte bucket with L2-resident 8-byte common-prefix OSA pruning (zero
        // `self.data` dereferences on skipped blocks) + stack-allocated byte-0 probes skipping
        // absent first bytes in O(1).
        let (b_lo, b_hi) = infix.surfaces.block_range_for_first_byte(bytes[0]);
        for blk in b_lo..b_hi {
            if !infix.surfaces.block_len_overlaps(blk, min_l, max_l) {
                continue;
            }
            let (cp_buf, cp_len) = infix.surfaces.block_common_prefix_fast(blk);
            if cp_len >= 2 && !prefix_within_osa(&cp_buf[..cp_len], bytes, 1) {
                continue;
            }
            infix.surfaces.for_each_in_blocks(blk, blk + 1, min_l, max_l, |sid, surf| {
                if damerau_levenshtein_bounded(lower, surf, 1).is_some() && wanted(sid) {
                    tids.push(infix.surface_term_id(sid));
                }
            });
        }

        if bytes.len() <= 63 {
            let mut sub_buf = [0u8; 64];
            let mut ins_buf = [0u8; 64];
            probe_dist1_byte0(infix, wanted, bytes, &mut sub_buf, &mut ins_buf, &mut tids);
        } else {
            let mut sub_buf = vec![0u8; bytes.len()];
            let mut ins_buf = vec![0u8; bytes.len() + 1];
            probe_dist1_byte0(infix, wanted, bytes, &mut sub_buf, &mut ins_buf, &mut tids);
        }
    } else if lower.is_ascii() && infix.surfaces.block_count() >= 64 {
        // Exact block-level common-prefix OSA pruning for d=2 and short d=1: skips >99% of blocks
        // without decompressing them and without extra RAM.
        let md = max_dist as usize;
        let nb = infix.surfaces.block_count();
        for blk in 0..nb {
            if !infix.surfaces.block_len_overlaps(blk, min_l, max_l) {
                continue;
            }
            let (cp_buf, cp_len) = infix.surfaces.block_common_prefix_fast(blk);
            if cp_len > 0 && !prefix_within_osa(&cp_buf[..cp_len], bytes, md) {
                continue;
            }
            infix.surfaces.for_each_in_blocks(blk, blk + 1, min_l, max_l, |sid, surf| {
                if damerau_levenshtein_bounded(lower, surf, max_dist).is_some() && wanted(sid) {
                    tids.push(infix.surface_term_id(sid));
                }
            });
        }
    } else {
        infix.surfaces.for_each_in_blocks(
            0,
            infix.surfaces.block_count(),
            min_l,
            max_l,
            |sid, surf| {
                if damerau_levenshtein_bounded(lower, surf, max_dist).is_some() && wanted(sid) {
                    tids.push(infix.surface_term_id(sid));
                }
            },
        );
    }
    tids.sort_unstable();
    tids.dedup();
    tids
}
