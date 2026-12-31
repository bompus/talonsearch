//! The spellings of a segment (`infix.zst`), for searches of the start or a part of a word and for
//! words with typing mistakes.
//!
//! The file is mapped into memory and holds the spellings in order, in blocks of 32 and parts of
//! `PART_BLOCKS` blocks. Each part is packed on its own, and a search unpacks only the parts with
//! blocks that can match: `BlockKeys` says how the words of each block begin and how long they are,
//! and `Grams` which blocks have three given letters.

use crate::checked::Checked;
use crate::clock::Ticks;
use crate::codec::{
    unpack_part, unpack_part_with_limit, write_varint, MAX_DECOMPRESSED_PART, MOST_PER_PACKED_BYTE,
};
use crate::dict::{pack_checked, pack_prefix_u64, CheckedPacker, FrontCodedStrings, FC_BLOCK};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::io;
use std::ops::Range;
use std::sync::OnceLock;
#[cfg(not(target_family = "wasm"))]
use zstd::bulk::Decompressor;

const MAGIC: u32 = 0x544C_4938;
const PART_BLOCKS: usize = 8;
/// How many numbers the header has: the magic, a checksum of the rest of the header and the first
/// section, how many spellings there are, and how long each of the sections is that follow it.
const HEADER: usize = 10;

/// What is known of a spelling, as bits: a document has it in a title or code.
pub(crate) const IN_TITLE_CODE: u8 = 1;
/// A document writes it in another way than it is indexed, mostly with accents.
pub(crate) const HAS_ACCENTS: u8 = 2;
/// A document has it in a heading.
pub(crate) const IN_HEADING: u8 = 4;
const MARKS: u32 = 3;

/// A spelling's term, with the bits above under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spelling(u32);

impl Spelling {
    pub(crate) const fn new(term: u32, marks: u8) -> Self {
        Self(term << MARKS | marks as u32)
    }

    pub const fn term(self) -> u32 {
        self.0 >> MARKS
    }

    pub(crate) const fn marks(self) -> u8 {
        self.0 as u8 & (IN_TITLE_CODE | HAS_ACCENTS | IN_HEADING)
    }

    pub const fn in_title_code(self) -> bool {
        self.marks() & IN_TITLE_CODE != 0
    }

    pub(crate) const fn has_accents(self) -> bool {
        self.marks() & HAS_ACCENTS != 0
    }

    pub const fn in_heading(self) -> bool {
        self.marks() & IN_HEADING != 0
    }
}

#[derive(Debug)]
struct Part {
    words: FrontCodedStrings,
    of_words: Vec<Spelling>,
    /// The number of each among the spellings of its term (`forms`), in an index that has them.
    forms: Vec<u8>,
}

/// What is known of each block without unpacking it.
#[derive(Debug, Default)]
struct BlockKeys {
    /// The first 8 bytes of the first word.
    first: Vec<u64>,
    shortest: Vec<u8>,
    longest: Vec<u8>,
}

/// Which blocks have a word with three given bytes in a row. A word ends with a 0, so that its last
/// two bytes are found too.
#[derive(Debug, Default)]
struct Grams {
    keys: Vec<u32>,
    /// Where the list of each key ends in the file. A list has the distances of its blocks.
    ends: Vec<u32>,
}

fn gram(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])
}

/// Whether two bytes in a row can occur in a word: a spelling is valid UTF-8 and a gram's last byte
/// is 0 only at the end of a word, so it is never the middle byte. Longer-range UTF-8 restrictions
/// (overlong forms, surrogates) are left out: saying yes too often only costs a gram table lookup.
fn pair_can_occur(a: u8, b: u8) -> bool {
    match a {
        0x00..=0x7f => matches!(b, 0x01..=0x7f | 0xc2..=0xf4),
        0x80..=0xbf => matches!(b, 0x01..=0xbf | 0xc2..=0xf4),
        0xc2..=0xf4 => matches!(b, 0x80..=0xbf),
        _ => false,
    }
}

fn damaged(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("infix.zst is damaged: {what}"))
}

/// A length of 255 can stand for a much longer word. Read just the block lengths
/// before making room for the text. Each spelling then has one varint and,
/// when the index ranks forms, one more byte.
fn check_long_part_prefix(prefix: &[u8], size: u64, count: usize) -> io::Result<()> {
    let mut cur = 0usize;
    let mut text = 0u32;
    for _ in 0..count.div_ceil(FC_BLOCK) {
        text = text
            .checked_add(InfixDict::read_varint_checked(prefix, &mut cur)?)
            .ok_or_else(|| damaged("the word offsets overflow"))?;
    }
    let remaining = size
        .checked_sub(cur as u64)
        .and_then(|r| r.checked_sub(u64::from(text)))
        .ok_or_else(|| damaged("a part has a wrong length for its blocks"))?;
    if !(count as u64..=6 * count as u64).contains(&remaining) {
        return Err(damaged("a part has a wrong length for its blocks"));
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
fn check_long_part(packed: &[u8], size: u64, count: usize) -> io::Result<()> {
    use std::io::Read;
    let blocks = count.div_ceil(FC_BLOCK);
    let max_prefix = blocks.saturating_mul(5);
    let mut input = zstd::Decoder::with_buffer(packed)?.take(size.min(max_prefix as u64));
    let mut prefix = Vec::with_capacity(max_prefix);
    input.read_to_end(&mut prefix)?;
    check_long_part_prefix(&prefix, size, count)
}

#[cfg(target_family = "wasm")]
fn check_long_part(packed: &[u8], size: u64, count: usize) -> io::Result<()> {
    let blocks = count.div_ceil(FC_BLOCK);
    let max_prefix = blocks.saturating_mul(5);
    let prefix = crate::block_zstd::read_part_prefix(packed, max_prefix)?;
    check_long_part_prefix(&prefix, size, count)
}

/// The spellings of an open segment.
#[derive(Debug)]
pub struct InfixDict {
    file: Checked,
    count: usize,
    /// Where the sections are: the ends of the parts, the keys of the blocks, the parts, and twice
    /// the keys of grams and their lists.
    sections: [Range<usize>; 7],
    keys: OnceLock<BlockKeys>,
    parts: Vec<OnceLock<Box<Part>>>,
    grams: [OnceLock<Grams>; 2],
}

/// What `read` gives, which is kept. An error ends the request and is not kept, so the next one tries
/// again.
fn kept<'a, T>(
    file: &Checked,
    kept: &'a OnceLock<T>,
    read: impl FnOnce() -> io::Result<T>,
) -> &'a T {
    kept.get_or_init(|| read().unwrap_or_else(|e| file.stop(&e)))
}

impl InfixDict {
    #[cfg(not(target_family = "wasm"))]
    pub(crate) const fn file(&self) -> &Checked {
        &self.file
    }

    pub(crate) fn open(file: Checked) -> io::Result<Self> {
        let mmap = file.raw();
        let number = |at: usize| {
            let bytes = mmap.get(at * 4..at * 4 + 4).ok_or_else(|| damaged("it is too short"))?;
            io::Result::Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
        };
        if number(0)? != MAGIC {
            let why = "infix.zst is of another version; build the index again";
            return Err(io::Error::new(io::ErrorKind::InvalidData, why));
        }
        let count = number(2)? as usize;
        let mut sections: [Range<usize>; 7] = Default::default();
        let mut start = HEADER * 4;
        for (at, section) in sections.iter_mut().enumerate() {
            let end = start + number(at + 3)? as usize;
            *section = start..end;
            start = end;
        }
        let parts = count.div_ceil(PART_BLOCKS * FC_BLOCK);
        if start != mmap.len() || sections[0].len() != parts * 4 {
            return Err(damaged("its length is wrong"));
        }
        if number(1)? != crc32fast::hash(&mmap[8..sections[0].end]) {
            return Err(damaged("its header is not what was written"));
        }
        file.try_slice(0, sections[0].end)?;
        let parts = std::iter::repeat_with(OnceLock::new).take(parts).collect();
        Ok(Self { file, count, sections, keys: OnceLock::new(), parts, grams: Default::default() })
    }

    /// Reads the whole file.
    pub(crate) fn is_whole(&self) -> bool {
        self.file.all().is_ok()
    }

    fn section(&self, at: usize) -> io::Result<&[u8]> {
        let Range { start, end } = self.sections[at].clone();
        Ok(self.file.try_slice(start, end - start)?)
    }

    pub const fn block_count(&self) -> usize {
        self.count.div_ceil(FC_BLOCK)
    }

    pub const fn len(&self) -> usize {
        self.count
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn keys(&self) -> &BlockKeys {
        let read = || {
            let blocks = self.block_count();
            let expected = blocks
                .checked_mul(10)
                .ok_or_else(|| damaged("the list of its blocks has a wrong length"))?;
            let raw = unpack_part_with_limit(self.section(1)?, expected)?;
            if raw.len() != expected {
                return Err(damaged("the list of its blocks has a wrong length"));
            }
            let (first, lengths) = raw.split_at(blocks * 8);
            let (shortest, longest) = lengths.split_at(blocks);
            let first = first.as_chunks().0.iter().map(|b| u64::from_be_bytes(*b));
            Ok(BlockKeys {
                first: first.collect(),
                shortest: shortest.to_vec(),
                longest: longest.to_vec(),
            })
        };
        kept(&self.file, &self.keys, read)
    }

    fn read_varint_checked(buf: &[u8], cursor: &mut usize) -> io::Result<u32> {
        let mut result = 0u32;
        let mut shift = 0u32;
        loop {
            let b = *buf.get(*cursor).ok_or_else(|| damaged("a part is truncated"))?;
            *cursor += 1;
            if shift == 28 && b > 0x0f {
                return Err(damaged("a varint overflows u32"));
            }
            result |= u32::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Ok(result);
            }
            shift += 7;
        }
    }

    fn decode_part_bytes(raw: &[u8], count: usize) -> io::Result<Part> {
        let mut cur = 0;
        let mut block_ends = vec![0u32];
        for _ in 0..count.div_ceil(FC_BLOCK) {
            let next = block_ends[block_ends.len() - 1]
                .checked_add(Self::read_varint_checked(raw, &mut cur)?)
                .ok_or_else(|| damaged("the word offsets overflow"))?;
            block_ends.push(next);
        }
        let words_end = cur
            .checked_add(block_ends[block_ends.len() - 1] as usize)
            .ok_or_else(|| damaged("a part is truncated"))?;
        if words_end > raw.len() {
            return Err(damaged("a part is truncated"));
        }
        let words = raw[cur..words_end].to_vec();
        cur = words_end;
        let mut before = 0i32;
        let mut of_words = Vec::with_capacity(count);
        for _ in 0..count {
            let n = Self::read_varint_checked(raw, &mut cur)?;
            before = before.wrapping_add((n >> 1) as i32 ^ -((n & 1) as i32));
            of_words.push(Spelling(before as u32));
        }
        let forms = raw[cur..].to_vec();
        if !forms.is_empty() && forms.len() != count {
            return Err(damaged("a part has a wrong length"));
        }
        let words = FrontCodedStrings::try_from_raw(count as u32, block_ends, words)?;
        Ok(Part { words, of_words, forms })
    }

    fn validate_part_size(&self, at: usize, packed: &[u8], count: usize) -> io::Result<usize> {
        #[cfg(not(target_family = "wasm"))]
        let size = zstd::zstd_safe::get_frame_content_size(packed).ok().flatten();
        #[cfg(target_family = "wasm")]
        let size = crate::block_zstd::frame_content_size(packed);

        let blocks = count.div_ceil(FC_BLOCK);
        let most = packed.len().saturating_mul(MOST_PER_PACKED_BYTE).min(MAX_DECOMPRESSED_PART);
        let size = size.filter(|&size| size <= most as u64);
        let size = size.ok_or_else(|| damaged("a part has no size that it can have"))?;
        // With short words each has at most 255 bytes, three u32 varints and an optional form byte.
        if size > (count * (255 + 15 + 1) + blocks * 5) as u64 {
            if let Some(keys) = self.keys.get() {
                let start = at * PART_BLOCKS;
                if !keys.longest[start..start + blocks].contains(&u8::MAX) {
                    return Err(damaged("a part is too large for its words"));
                }
            }
            check_long_part(packed, size, count)?;
        }
        usize::try_from(size).map_err(|_| damaged("a part has no size that it can have"))
    }

    #[cfg(target_family = "wasm")]
    fn read_part_wasm(&self, at: usize) -> io::Result<Part> {
        let ends = self.section(0)?;
        let end = |at: usize| u32::from_le_bytes(ends[at * 4..at * 4 + 4].try_into().unwrap());
        let start = if at == 0 { 0 } else { end(at - 1) as usize };
        let end = end(at) as usize;
        if start > end || end > self.sections[2].len() {
            return Err(damaged("a part is missing"));
        }
        let packed = self.file.try_slice(self.sections[2].start + start, end - start)?;
        let count = (self.count - at * PART_BLOCKS * FC_BLOCK).min(PART_BLOCKS * FC_BLOCK);
        let size = self.validate_part_size(at, packed, count)?;
        let raw = unpack_part_with_limit(packed, size)?;
        Self::decode_part_bytes(&raw, count)
    }

    #[cfg(not(target_family = "wasm"))]
    fn read_part(&self, unpacker: &mut Decompressor<'_>, at: usize) -> io::Result<Part> {
        let ends = self.section(0)?;
        let end = |at: usize| u32::from_le_bytes(ends[at * 4..at * 4 + 4].try_into().unwrap());
        let start = if at == 0 { 0 } else { end(at - 1) as usize };
        let end = end(at) as usize;
        if start > end || end > self.sections[2].len() {
            return Err(damaged("a part is missing"));
        }
        let packed = self.file.try_slice(self.sections[2].start + start, end - start)?;
        let count = (self.count - at * PART_BLOCKS * FC_BLOCK).min(PART_BLOCKS * FC_BLOCK);
        let size = self.validate_part_size(at, packed, count)?;
        let raw = unpacker.decompress(packed, size)?;
        Self::decode_part_bytes(&raw, count)
    }

    fn part(&self, at: usize) -> &Part {
        #[cfg(target_family = "wasm")]
        {
            let read = || self.read_part_wasm(at).map(Box::new);
            kept(&self.file, &self.parts[at], read).as_ref()
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let read = || self.read_part(&mut Decompressor::new()?, at).map(Box::new);
            kept(&self.file, &self.parts[at], read).as_ref()
        }
    }

    /// Calls `each` for the words of a block that have a length in `lengths`, in order.
    #[inline]
    pub fn for_each_in_block(
        &self,
        block: usize,
        lengths: Range<usize>,
        mut each: impl FnMut(&[u8], Spelling),
    ) {
        let part = self.part(block / PART_BLOCKS);
        let (block, longest) = (block % PART_BLOCKS, lengths.end.saturating_sub(1));
        let each = |at: u32, word: &[u8]| each(word, part.of_words[at as usize]);
        part.words.for_each_bytes_in_blocks(block, block + 1, lengths.start, longest, each);
    }

    /// Calls `each` for all words of a block in order, with how many bytes each one shares with the
    /// word before it.
    #[inline]
    pub(crate) fn for_each_shared(
        &self,
        block: usize,
        mut each: impl FnMut(&[u8], Spelling, usize),
    ) {
        let part = self.part(block / PART_BLOCKS);
        let block = block % PART_BLOCKS;
        part.words.for_each_shared_in_blocks(
            block,
            block + 1,
            0,
            usize::MAX,
            |at, word, shared| {
                each(word, part.of_words[at as usize], shared);
            },
        );
    }

    /// All spellings in order with their numbers, or 0 in an index without, and without keeping them
    /// unpacked.
    pub(crate) fn for_each(&self, mut each: impl FnMut(&[u8], Spelling, u8)) -> io::Result<()> {
        #[cfg(target_family = "wasm")]
        {
            let _ = (self, &mut each);
            Err(io::Error::new(io::ErrorKind::Unsupported, "zstd is unavailable in wasm"))
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let mut unpacker = Decompressor::new()?;
            for at in 0..self.parts.len() {
                let part = self.read_part(&mut unpacker, at)?;
                part.words.for_each_bytes_in_blocks(0, PART_BLOCKS, 0, usize::MAX, |at, word| {
                    let form = part.forms.get(at as usize).copied().unwrap_or(0);
                    each(word, part.of_words[at as usize], form);
                });
            }
            Ok(())
        }
    }

    /// Whether a block has a word with a length from `shortest` to `longest`.
    #[inline]
    pub fn has_length(&self, block: usize, shortest: usize, longest: usize) -> bool {
        let keys = self.keys();
        keys.shortest.get(block).is_some_and(|&least| {
            usize::from(least) <= longest && shortest.min(255) <= usize::from(keys.longest[block])
        })
    }

    /// Up to 8 bytes that all words of a block begin with, and how many they are.
    #[inline]
    pub fn common_start(&self, block: usize) -> ([u8; 8], usize) {
        let first = &self.keys().first;
        let (Some(a), Some(b)) = (first.get(block), first.get(block + 1)) else {
            return ([0; 8], 0);
        };
        let bytes = a.to_be_bytes();
        let same = ((a ^ b).leading_zeros() / 8) as usize;
        (bytes, bytes[..same].iter().position(|&b| b == 0).unwrap_or(same))
    }

    /// The last block whose first word begins with the same `len` bytes, 1 to 8, as that of `block`.
    /// The blocks between the two have only words that begin so.
    pub(crate) fn last_with_start(&self, block: usize, len: usize) -> usize {
        let first = &self.keys().first[block..];
        let last = first[0] | u64::MAX.checked_shr(8 * len as u32).unwrap_or(0);
        // Mostly it is close.
        let mut most = 1;
        while first.get(most).is_some_and(|&key| key <= last) {
            most *= 2;
        }
        let least = most / 2;
        let rest = &first[least..most.min(first.len())];
        block + least + rest.partition_point(|&key| key <= last) - 1
    }

    /// The blocks that can have words from `from` up to and including `to`, by their first 8 bytes.
    fn blocks_between(&self, from: u64, to: u64) -> Range<usize> {
        let first = &self.keys().first;
        let start = first.partition_point(|&key| key < from).saturating_sub(1);
        start..first.partition_point(|&key| key <= to)
    }

    /// The blocks that can have words starting with `prefix`.
    pub fn blocks_with_prefix(&self, prefix: &[u8]) -> Range<usize> {
        let from = pack_prefix_u64(prefix);
        let rest = u64::MAX.checked_shr(8 * prefix.len() as u32).unwrap_or(0);
        self.blocks_between(from, from | rest)
    }

    pub fn lookup(&self, word: &[u8]) -> Option<Spelling> {
        let key = pack_prefix_u64(word);
        let mut found = None;
        for block in self.blocks_between(key, key) {
            if self.has_length(block, word.len(), word.len()) {
                self.for_each_in_block(block, word.len()..word.len() + 1, |other, spelling| {
                    if other == word {
                        found = Some(spelling);
                    }
                });
            }
        }
        found
    }

    /// The term of a word, and the number of the word among its spellings. `None` when no document has
    /// it, or in an index without these numbers.
    pub(crate) fn form(&self, word: &[u8]) -> Option<(u32, u8)> {
        let (key, len) = (pack_prefix_u64(word), word.len());
        let mut found = None;
        for block in self.blocks_between(key, key).filter(|&at| self.has_length(at, len, len)) {
            let (part, at) = (self.part(block / PART_BLOCKS), block % PART_BLOCKS);
            part.words.for_each_bytes_in_blocks(at, at + 1, len, len, |at, other| {
                if other == word {
                    let form = part.forms.get(at as usize);
                    found = form.map(|&form| (part.of_words[at as usize].term(), form));
                }
            });
        }
        found
    }

    fn decode_grams(raw: &[u8], lists: &[u8]) -> io::Result<Grams> {
        // The lists themselves are not packed.
        let sum = crc32fast::hash(lists).to_le_bytes();
        if raw.get(..4) != Some(&sum[..]) {
            return Err(damaged("the lists of its letters are not what was written"));
        }
        let (mut cur, mut key, mut end) = (4usize, 0u32, 0u32);
        let mut grams = Grams::default();
        while cur < raw.len() {
            key = key
                .checked_add(Self::read_varint_checked(raw, &mut cur)?)
                .ok_or_else(|| damaged("the gram keys overflow"))?;
            end = end
                .checked_add(Self::read_varint_checked(raw, &mut cur)?)
                .ok_or_else(|| damaged("the gram list offsets overflow"))?;
            grams.keys.push(key);
            grams.ends.push(end);
        }
        if end as usize != lists.len() {
            return Err(damaged("the lists of its letters have a wrong length"));
        }
        Ok(grams)
    }

    fn unpack_block_list(list: &[u8], blocks: &mut Vec<u32>, ticks: &Ticks<'_>) -> io::Result<()> {
        ticks.tick_list(list.len() as u32);
        let (mut cur, mut block) = (0usize, 0u32);
        while cur < list.len() {
            block = block
                .checked_add(Self::read_varint_checked(list, &mut cur)?)
                .ok_or_else(|| damaged("a block list overflows"))?;
            blocks.push(block);
        }
        Ok(())
    }

    // Leaves only those that are in `list` too. Both are in order.
    fn keep_block_list(list: &[u8], blocks: &mut Vec<u32>, ticks: &Ticks<'_>) -> io::Result<()> {
        let (mut cur, mut block, mut at, mut kept) = (0usize, 0u32, 0usize, 0usize);
        for turn in 0.. {
            if cur == list.len() || at == blocks.len() {
                break;
            }
            ticks.turn(turn);
            block = block
                .checked_add(Self::read_varint_checked(list, &mut cur)?)
                .ok_or_else(|| damaged("a block list overflows"))?;
            while at < blocks.len() && blocks[at] < block {
                at += 1;
            }
            if blocks.get(at) == Some(&block) {
                blocks[kept] = block;
                kept += 1;
                at += 1;
            }
        }
        blocks.truncate(kept);
        Ok(())
    }

    fn grams(&self, table: usize) -> &Grams {
        let read = || {
            let raw = unpack_part(self.section(3 + 2 * table)?)?;
            Self::decode_grams(&raw, self.section(4 + 2 * table)?)
        };
        kept(&self.file, &self.grams[table], read)
    }

    /// The blocks that can have a word with `part`, which has two bytes or more, in order. With
    /// `title_code`, a block may be left out if only words of other fields have it.
    pub(crate) fn blocks_with(&self, part: &[u8], title_code: bool, ticks: &Ticks<'_>) -> Vec<u32> {
        // Without a table of their own, words in a title or code are most of the words.
        let table = usize::from(title_code && !self.sections[5].is_empty());
        // A pair that cannot occur in a word (a continuation byte after plain ASCII, a plain byte
        // after a lead byte of three or more, and so on) has no blocks. Stop here, before reading
        // the gram table, which is kept unpacked once it is read.
        if let [a, b] = *part {
            if !pair_can_occur(a, b) {
                return Vec::new();
            }
        }
        let lists = self.section(4 + 2 * table).unwrap_or_else(|e| self.file.stop(&e));
        let grams = self.grams(table);
        let list = |at: usize| {
            let start = if at == 0 { 0 } else { grams.ends[at - 1] };
            &lists[start as usize..grams.ends[at] as usize]
        };
        let mut blocks = Vec::new();
        if let [a, b] = *part {
            let from = gram(&[a, b, 0]);
            let start = grams.keys.partition_point(|&key| key < from);
            let end = grams.keys.partition_point(|&key| key <= from | 0xff);
            let most = self.block_count();
            if start == end || most == 0 {
                return blocks;
            }
            // Every list is in order, so their union is their blocks again, with repeats. A bit for
            // each block collects it in order without sorting the repeats.
            let mut bits = vec![0u32; most.div_ceil(32)];
            for at in start..end {
                let list = list(at);
                ticks.tick_list(list.len() as u32);
                let (mut cur, mut block) = (0usize, 0u32);
                while cur < list.len() {
                    block = block
                        .checked_add(
                            Self::read_varint_checked(list, &mut cur)
                                .unwrap_or_else(|e| self.file.stop(&e)),
                        )
                        .filter(|&block| (block as usize) < most)
                        .unwrap_or_else(|| {
                            self.file.stop(&damaged("a block list is out of range"))
                        });
                    bits[block as usize / 32] |= 1 << (block % 32);
                }
            }
            for (at, word) in bits.iter().enumerate() {
                let mut word = *word;
                while word != 0 {
                    blocks.push(at as u32 * 32 + word.trailing_zeros());
                    word &= word - 1;
                }
            }
            return blocks;
        }
        let of = |w: &[u8]| grams.keys.binary_search(&gram(w)).ok().map(list);
        let found: Option<Vec<&[u8]>> = part.windows(3).map(of).collect();
        let Some(mut found) = found else {
            return blocks;
        };
        // Three letters that come again have the same list, which is read once.
        crate::sort::unstable_by(&mut found, |a, b| {
            (a.len(), a.as_ptr()).cmp(&(b.len(), b.as_ptr()))
        });
        found.dedup_by_key(|list| list.as_ptr());
        Self::unpack_block_list(found[0], &mut blocks, ticks)
            .unwrap_or_else(|e| self.file.stop(&e));
        for list in &found[1..] {
            // To look through a few blocks takes less time than another list.
            if blocks.len() <= 8 {
                break;
            }
            ticks.tick_list(list.len() as u32);
            Self::keep_block_list(list, &mut blocks, ticks).unwrap_or_else(|e| self.file.stop(&e));
        }
        blocks
    }
}

/// The spellings of a segment that is being written.
#[derive(Debug)]
pub struct NewInfixDict {
    words: FrontCodedStrings,
    of_words: Vec<Spelling>,
    forms: Vec<u8>,
}

/// The grams of some of the blocks, in order, each with the end of its blocks in `blocks`.
struct SomeGrams {
    keys: Vec<(u32, u32)>,
    blocks: Vec<u32>,
}

impl NewInfixDict {
    /// From words in order. `forms` has their numbers among the spellings of their terms, or nothing.
    pub(crate) fn new(words: &[&str], of_words: Vec<Spelling>, forms: Vec<u8>) -> Self {
        let mut words = FrontCodedStrings::build_from_sorted_for_serialize(words, words.len());
        words.rebuild_block_index();
        Self { words, of_words, forms }
    }

    pub(crate) fn len(&self) -> usize {
        self.of_words.len()
    }

    /// The bytes of `infix.zst`.
    pub fn pack(&self) -> io::Result<Vec<u8>> {
        let in_title = self.of_words.iter().filter(|s| s.in_title_code()).count();
        // Where most are in a title or code, a table for them would be a second copy.
        let has_title_table = in_title * 2 < self.len();
        let ((parts, keys), (all, titles)) = rayon::join(
            || rayon::join(|| self.pack_parts(), || self.pack_keys()),
            || {
                let titles =
                    || if has_title_table { self.pack_grams(true) } else { Ok(<_>::default()) };
                rayon::join(|| self.pack_grams(false), titles)
            },
        );
        let (ends, parts) = parts?;
        let (all, titles) = (all?, titles?);
        let sections = [ends, keys?, parts, all.0, all.1, titles.0, titles.1];
        let total = sections.iter().map(Vec::len).sum::<usize>();
        if u32::try_from(total).is_err() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the spellings exceed 4 GiB"));
        }
        let mut out = Vec::with_capacity(HEADER * 4 + total);
        out.extend_from_slice(&MAGIC.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(self.len() as u32).to_le_bytes());
        for section in &sections {
            out.extend_from_slice(&(section.len() as u32).to_le_bytes());
        }
        let checked = 8..HEADER * 4 + sections[0].len();
        for section in sections {
            out.extend_from_slice(&section);
        }
        let sum = crc32fast::hash(&out[checked]);
        out[4..8].copy_from_slice(&sum.to_le_bytes());
        Ok(out)
    }

    /// Where each part ends, and the parts.
    fn pack_parts(&self) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let offsets = &self.words.block_offsets;
        let part = |(at, of_words): (usize, &[Spelling])| {
            let blocks = at * PART_BLOCKS..at * PART_BLOCKS + of_words.len().div_ceil(FC_BLOCK);
            let mut raw = Vec::new();
            for block in blocks.clone() {
                write_varint(offsets[block + 1] - offsets[block], &mut raw);
            }
            let words = offsets[blocks.start] as usize..offsets[blocks.end] as usize;
            raw.extend_from_slice(&self.words.data[words]);
            let mut before = 0i32;
            for spelling in of_words {
                let step = (spelling.0 as i32).wrapping_sub(before);
                write_varint((step << 1 ^ step >> 31) as u32, &mut raw);
                before = spelling.0 as i32;
            }
            let forms = self.forms.chunks(PART_BLOCKS * FC_BLOCK).nth(at);
            raw.extend_from_slice(forms.unwrap_or_default());
            raw
        };
        let parts = self.of_words.par_chunks(PART_BLOCKS * FC_BLOCK).enumerate();
        let packed = CheckedPacker::pack_all(parts, part)?;
        let (mut ends, mut parts) = (Vec::with_capacity(packed.len() * 4), Vec::new());
        for part in packed {
            parts.extend_from_slice(&part);
            ends.extend_from_slice(&(parts.len() as u32).to_le_bytes());
        }
        Ok((ends, parts))
    }

    fn pack_keys(&self) -> io::Result<Vec<u8>> {
        let words = &self.words;
        let mut raw: Vec<u8> =
            words.first_key_u64.iter().flat_map(|key| key.to_be_bytes()).collect();
        raw.extend_from_slice(&words.block_min_len);
        raw.extend_from_slice(&words.block_max_len);
        pack_checked(&raw)
    }

    /// The keys with the length of each list, and the lists.
    fn pack_grams(&self, title_code: bool) -> io::Result<(Vec<u8>, Vec<u8>)> {
        const BLOCKS: usize = 512;
        let blocks = self.words.block_count();
        let of_some = |start: usize| self.grams_of(start..(start + BLOCKS).min(blocks), title_code);
        let some: Vec<SomeGrams> =
            (0..blocks).into_par_iter().step_by(BLOCKS).map(of_some).collect();
        let mut all: Vec<(u32, u32, &[u32])> = Vec::new();
        for (at, of_some) in some.iter().enumerate() {
            let mut start = 0;
            all.extend(of_some.keys.iter().map(|&(key, end)| {
                (
                    key,
                    at as u32,
                    &of_some.blocks[std::mem::replace(&mut start, end as usize)..end as usize],
                )
            }));
        }
        all.par_sort_unstable_by_key(|&(key, at, _)| (key, at));
        // The lists of the keys that share their first bits, and how long each is.
        let pack = |some: &[(u32, u32, &[u32])]| {
            let (mut lengths, mut lists) = (Vec::new(), Vec::new());
            for of_key in some.chunk_by(|a, b| a.0 == b.0) {
                let (start, mut last) = (lists.len(), 0);
                for &block in of_key.iter().flat_map(|(_, _, blocks)| *blocks) {
                    write_varint(block - last, &mut lists);
                    last = block;
                }
                lengths.push((of_key[0].0, (lists.len() - start) as u32));
            }
            (lengths, lists)
        };
        let packed: Vec<_> = all.par_chunk_by(|a, b| a.0 >> 10 == b.0 >> 10).map(pack).collect();
        // First the checksum of the lists.
        let (mut keys, mut lists, mut before) = (vec![0; 4], Vec::new(), 0);
        for (lengths, some) in packed {
            for (key, length) in lengths {
                write_varint(key - before, &mut keys);
                write_varint(length, &mut keys);
                before = key;
            }
            lists.extend_from_slice(&some);
        }
        keys[..4].copy_from_slice(&crc32fast::hash(&lists).to_le_bytes());
        Ok((pack_checked(&keys)?, lists))
    }

    fn grams_of(&self, blocks: Range<usize>, title_code: bool) -> SomeGrams {
        // Each gram gets a number when it is first seen. `found` has the numbers in each block, one
        // block after another, and a list is counted before it is filled, so nothing is sorted but
        // the grams themselves.
        let mut numbers: FxHashMap<u32, u32> = FxHashMap::default();
        let mut grams: Vec<Gram> = Vec::new();
        let (mut found, mut ends) = (Vec::new(), Vec::with_capacity(blocks.len()));
        let mut ended = Vec::new();
        for block in blocks.clone() {
            self.words.for_each_bytes_in_blocks(block, block + 1, 2, usize::MAX, |at, word| {
                if title_code && !self.of_words[at as usize].in_title_code() {
                    return;
                }
                ended.clear();
                ended.extend_from_slice(word);
                ended.push(0);
                for window in ended.windows(3) {
                    let key = gram(window);
                    let number = *numbers.entry(key).or_insert_with(|| {
                        grams.push(Gram { key, last: u32::MAX, count: 0 });
                        grams.len() as u32 - 1
                    });
                    let gram = &mut grams[number as usize];
                    if gram.last != block as u32 {
                        gram.last = block as u32;
                        gram.count += 1;
                        found.push(number);
                    }
                }
            });
            ends.push(found.len());
        }
        let mut order: Vec<u32> = (0..grams.len() as u32).collect();
        order.sort_unstable_by_key(|&number| grams[number as usize].key);
        let mut keys = Vec::with_capacity(grams.len());
        let mut next = vec![0; grams.len()];
        let mut end = 0;
        for number in order {
            let gram = &grams[number as usize];
            next[number as usize] = end as usize;
            end += gram.count;
            keys.push((gram.key, end));
        }
        let mut lists = vec![0; found.len()];
        let mut start = 0;
        for (block, end) in blocks.zip(ends) {
            for &number in &found[start..end] {
                let to = &mut next[number as usize];
                lists[*to] = block as u32;
                *to += 1;
            }
            start = end;
        }
        SomeGrams { keys, blocks: lists }
    }
}

struct Gram {
    key: u32,
    /// The last block that has it, and how many do.
    last: u32,
    count: u32,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{InfixDict, NewInfixDict, Spelling};
    use crate::checked::{whole, Checked};
    use crate::clock::{Clock, Ticks};
    use std::collections::BTreeMap;

    /// Words of few letters, so that many share their start or a part, some of them long.
    pub(crate) fn words(count: u64, seed: u64) -> BTreeMap<Vec<u8>, Spelling> {
        let mut state = seed;
        let mut below = |n: u64| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (state >> 33) % n
        };
        let letters = ["a", "b", "c", "d", "x", "7", "é", "東"];
        let mut word = |n: u64| {
            let length = if n % 97 == 0 { 300 } else { 1 + below(11) };
            let word: String = (0..length).map(|_| letters[below(8) as usize]).collect();
            (word.into_bytes(), Spelling::new(below(5000) as u32, below(4) as u8))
        };
        (0..count).map(&mut word).collect()
    }

    fn bytes_of(words: &BTreeMap<Vec<u8>, Spelling>) -> Vec<u8> {
        let text: Vec<_> = words.keys().map(|w| std::str::from_utf8(w).unwrap()).collect();
        NewInfixDict::new(&text, words.values().copied().collect(), Vec::new()).pack().unwrap()
    }

    pub(crate) fn open(words: &BTreeMap<Vec<u8>, Spelling>, name: &str) -> InfixDict {
        let path = std::env::temp_dir().join(format!("talon_{name}_{}", std::process::id()));
        std::fs::write(&path, bytes_of(words)).unwrap();
        let infix = InfixDict::open(Checked::unchecked(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        infix
    }

    #[test]
    fn a_search_of_some_blocks_finds_the_words_of_all() {
        let clock = Clock::new(Some(0), None);
        // Around the 32 words of a block, the 256 of a part and the 16,384 that one thread takes.
        for count in [0, 1, 2, 31, 32, 33, 255, 256, 257, 3000, 40_000] {
            let mut all = words(count * 2, count + 1);
            while all.len() > count as usize {
                all.pop_last();
            }
            let infix = open(&all, &format!("infix_{count}"));
            assert_eq!(infix.len(), all.len());
            let mut seen = Vec::new();
            infix.for_each(|word, spelling, _| seen.push((word.to_vec(), spelling))).unwrap();
            assert!(seen.iter().map(|(w, s)| (w, s)).eq(&all), "{count}");

            let parts = ["ab", "7x", "abc", "é", "東a", "xx7d", "abcdabcd", "zz", "\u{e9}é", "d7"];
            for part in parts.map(str::as_bytes) {
                for title_code in [false, true] {
                    let is_wanted = |s: &Spelling| !title_code || s.in_title_code();
                    let find = |blocks: Vec<usize>, matches: &dyn Fn(&[u8]) -> bool| {
                        let mut found = Vec::new();
                        for block in blocks {
                            infix.for_each_in_block(block, 0..usize::MAX, |word, s| {
                                if matches(word) && is_wanted(&s) {
                                    found.push(word.to_vec());
                                }
                            });
                        }
                        found
                    };
                    let want = |matches: &dyn Fn(&[u8]) -> bool| -> Vec<Vec<u8>> {
                        let of_word = all.iter().filter(|(w, s)| matches(w) && is_wanted(s));
                        of_word.map(|(w, _)| w.clone()).collect()
                    };
                    let contains = |w: &[u8]| w.windows(part.len()).any(|at| at == part);
                    let blocks = infix.blocks_with(part, title_code, &Ticks::new(&clock));
                    let blocks = blocks.into_iter().map(|b| b as usize).collect();
                    assert_eq!(find(blocks, &contains), want(&contains), "{count} {part:?}");
                    let starts = |w: &[u8]| w.starts_with(part);
                    let blocks = infix.blocks_with_prefix(part).collect();
                    assert_eq!(find(blocks, &starts), want(&starts), "{count} {part:?}");
                }
                assert_eq!(infix.lookup(part), all.get(part).copied());
            }
            for (word, spelling) in all.iter().step_by(all.len() / 200 + 1) {
                assert_eq!(infix.lookup(word), Some(*spelling));
            }
        }
    }

    #[test]
    fn a_long_spelling_can_have_a_five_byte_number_and_a_form() {
        let word = "a".repeat(1024);
        let spelling = Spelling::new(1 << 26, super::HAS_ACCENTS);
        let raw = NewInfixDict::new(&[&word], vec![spelling], vec![7]).pack().unwrap();
        let path = std::env::temp_dir().join(format!("talon_long_form_{}", std::process::id()));
        std::fs::write(&path, raw).unwrap();
        let infix = InfixDict::open(Checked::unchecked(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(infix.form(word.as_bytes()), Some((spelling.term(), 7)));
    }

    #[test]
    fn a_part_cannot_hold_more_text_than_its_blocks() {
        let packed = super::pack_checked(&[0; 1024]).unwrap();
        assert!(super::check_long_part(&packed, 1024, 1).is_err());
        let all = BTreeMap::from([(vec![b'a'; 1024], Spelling::new(1, super::HAS_ACCENTS))]);
        let infix = open(&all, "long_spelling");
        assert_eq!(infix.lookup(&[b'a'; 1024]), Some(Spelling::new(1, super::HAS_ACCENTS)));
        let other = open(&all, "short_block");
        let mut keys = super::BlockKeys::default();
        keys.longest.push(10);
        other.keys.set(keys).unwrap();
        assert!(other.read_part(&mut super::Decompressor::new().unwrap(), 0).is_err());
    }

    #[test]
    fn one_wrong_byte_is_noticed() {
        let all = words(300, 3);
        let right = bytes_of(&all);
        let path = std::env::temp_dir().join(format!("talon_infix_byte_{}", std::process::id()));
        let clock = Clock::new(Some(0), None);
        for at in 4..right.len() {
            let mut bytes = right.clone();
            bytes[at] ^= 1;
            std::fs::write(&path, bytes).unwrap();
            let Ok(infix) = InfixDict::open(Checked::unchecked(&path).unwrap()) else {
                continue;
            };
            let mut seen = 0;
            let read = infix.for_each(|word, spelling, _| {
                assert_eq!(all.get(word), Some(&spelling), "byte {at}");
                seen += 1;
            });
            // Not all bytes are of the spellings themselves.
            assert!(read.is_err() || seen == all.len(), "byte {at}");
            let has = |block: &u32| {
                let mut has = false;
                infix.for_each_in_block(*block as usize, 0..usize::MAX, |w, _| {
                    has |= w.windows(2).any(|w| w == b"ab");
                });
                has
            };
            let is_right =
                whole(|| Ok(infix.blocks_with(b"ab", false, &Ticks::new(&clock)).iter().all(has)));
            assert!(read.is_err() || is_right.unwrap_or(true), "byte {at}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_search_unpacks_few_parts() {
        let infix = open(&words(40_000, 5), "infix_parts");
        let unpacked = || infix.parts.iter().filter(|part| part.get().is_some()).count();
        assert!(infix.parts.len() > 100 && unpacked() == 0);
        assert!(infix.lookup(b"no such word").is_none() && unpacked() <= 1);
        for block in infix.blocks_with_prefix(b"abcd") {
            infix.for_each_in_block(block, 4..usize::MAX, |_, _| {});
        }
        assert!((1..5).contains(&unpacked()), "{}", unpacked());
    }

    #[test]
    fn decode_part_bytes_rejects_truncated_and_overflowing_varints() {
        // Valid 5-byte u32::MAX decodes cleanly.
        let mut cur = 0;
        let max_bytes = [0xff, 0xff, 0xff, 0xff, 0x0f];
        assert_eq!(InfixDict::read_varint_checked(&max_bytes, &mut cur).unwrap(), u32::MAX);
        assert_eq!(cur, 5);

        // Truncated continuation bytes and overflowing varints in block offsets.
        for bad_offsets in [
            &[0x80][..],
            &[0x80, 0x80][..],
            &[0xff, 0xff, 0xff, 0xff, 0x10][..],
            &[0xff, 0xff, 0xff, 0xff, 0x80, 0x00][..],
        ] {
            assert!(
                InfixDict::decode_part_bytes(bad_offsets, 1).is_err(),
                "block offsets {bad_offsets:?}"
            );
        }

        // Valid 1-word block length (2 bytes of word data) followed by malformed spelling delta.
        for bad_spelling in [
            &[0x02, b'a', b'b', 0x80][..],
            &[0x02, b'a', b'b', 0x80, 0x80][..],
            &[0x02, b'a', b'b', 0xff, 0xff, 0xff, 0xff, 0x10][..],
            &[0x02, b'a', b'b', 0xff, 0xff, 0xff, 0xff, 0x80, 0x00][..],
        ] {
            assert!(
                InfixDict::decode_part_bytes(bad_spelling, 1).is_err(),
                "spelling delta {bad_spelling:?}"
            );
        }
    }

    #[test]
    fn gram_table_and_block_lists_reject_truncated_and_overflowing_varints() {
        let lists = [0u8; 1];
        let sum = crc32fast::hash(&lists).to_le_bytes();

        // Gram table shorter than 4-byte checksum is rejected.
        assert!(InfixDict::decode_grams(&[0, 1, 2], &lists).is_err());

        // Truncated continuation byte or overflow in gram key or gram list offset.
        for tail in [
            &[0x80][..],
            &[0x01, 0x80][..],
            &[0xff, 0xff, 0xff, 0xff, 0x10, 0x01][..],
            &[0x01, 0xff, 0xff, 0xff, 0xff, 0x10][..],
        ] {
            let mut raw = sum.to_vec();
            raw.extend_from_slice(tail);
            assert!(InfixDict::decode_grams(&raw, &lists).is_err(), "gram tail {tail:?}");
        }

        // Truncated continuation byte or overflow in block list unpack & intersect.
        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);
        for bad_list in [
            &[0x80][..],
            &[0x00, 0x80][..],
            &[0xff, 0xff, 0xff, 0xff, 0x10][..],
            &[0xff, 0xff, 0xff, 0xff, 0x80, 0x00][..],
        ] {
            let mut out = Vec::new();
            assert!(
                InfixDict::unpack_block_list(bad_list, &mut out, &ticks).is_err(),
                "unpack {bad_list:?}"
            );
            let mut keep_in = vec![0u32, 1, 2];
            assert!(
                InfixDict::keep_block_list(bad_list, &mut keep_in, &ticks).is_err(),
                "keep {bad_list:?}"
            );
        }

        // End-to-end `blocks_with` on a crafted infix.zst with a truncated continuation byte in
        // section 4 (block lists) must return Err via `whole` without panicking.
        let all = BTreeMap::from([(b"abcdef".to_vec(), Spelling::new(1, 0))]);
        let raw = bytes_of(&all);
        let mut lens = [0usize; 7];
        for (i, len) in lens.iter_mut().enumerate() {
            *len = u32::from_le_bytes(raw[(i + 3) * 4..(i + 4) * 4].try_into().unwrap()) as usize;
        }
        let mut starts = [0usize; 7];
        let mut off = super::HEADER * 4;
        for i in 0..7 {
            starts[i] = off;
            off += lens[i];
        }
        // Replace section 4 (block lists) with a single truncated continuation byte `[0x80]`
        // and update section 3 (compressed gram table) so its CRC and end offset match.
        let bad_lists = vec![0x80u8];
        let mut gram_raw = crc32fast::hash(&bad_lists).to_le_bytes().to_vec();
        super::write_varint(super::gram(b"abc"), &mut gram_raw);
        super::write_varint(1, &mut gram_raw);
        let bad_grams = super::pack_checked(&gram_raw).unwrap();

        let mut rebuilt = Vec::new();
        rebuilt.extend_from_slice(&raw[..super::HEADER * 4]);
        let mut new_sections: [Vec<u8>; 7] =
            std::array::from_fn(|i| raw[starts[i]..starts[i] + lens[i]].to_vec());
        new_sections[3] = bad_grams;
        new_sections[4] = bad_lists;
        for (i, sec) in new_sections.iter().enumerate() {
            rebuilt[(i + 3) * 4..(i + 4) * 4].copy_from_slice(&(sec.len() as u32).to_le_bytes());
        }
        for sec in &new_sections {
            rebuilt.extend_from_slice(sec);
        }
        let hdr_end = super::HEADER * 4 + new_sections[0].len();
        let hdr_crc = crc32fast::hash(&rebuilt[8..hdr_end]);
        rebuilt[4..8].copy_from_slice(&hdr_crc.to_le_bytes());

        let len = rebuilt.len();
        let infix = InfixDict::open(Checked::from_bytes(
            std::sync::Arc::new(rebuilt),
            0..len,
            "bundle".to_owned(),
            "infix.zst",
            std::sync::Arc::new(std::sync::OnceLock::new()),
        ))
        .unwrap();
        let err = whole(|| Ok(infix.blocks_with(b"abc", false, &ticks))).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");
    }

    #[test]
    fn oversized_key_table_and_inconsistent_long_word_part_are_rejected_within_bounds() {
        // Compress 1 MiB of zeros (tiny compressed payload, far above a 1-block key table's
        // 10-byte structural bound).
        let huge_zeros = vec![0u8; 1024 * 1024];
        let huge_packed = super::pack_checked(&huge_zeros).unwrap();
        assert!(huge_packed.len() < 1024);
        assert!(super::unpack_part_with_limit(&huge_packed, 10).is_err());

        // Replace section 1 (block keys) of a 1-block infix dict with the 1 MiB packed payload.
        let all = BTreeMap::from([(b"alpha".to_vec(), Spelling::new(1, 0))]);
        let raw = bytes_of(&all);
        let mut lens = [0usize; 7];
        for (i, len) in lens.iter_mut().enumerate() {
            *len = u32::from_le_bytes(raw[(i + 3) * 4..(i + 4) * 4].try_into().unwrap()) as usize;
        }
        let mut starts = [0usize; 7];
        let mut off = super::HEADER * 4;
        for i in 0..7 {
            starts[i] = off;
            off += lens[i];
        }
        let mut sections: [Vec<u8>; 7] =
            std::array::from_fn(|i| raw[starts[i]..starts[i] + lens[i]].to_vec());
        sections[1] = huge_packed.clone();

        let mut rebuilt = Vec::new();
        rebuilt.extend_from_slice(&raw[..super::HEADER * 4]);
        for (i, sec) in sections.iter().enumerate() {
            rebuilt[(i + 3) * 4..(i + 4) * 4].copy_from_slice(&(sec.len() as u32).to_le_bytes());
        }
        for sec in &sections {
            rebuilt.extend_from_slice(sec);
        }
        let hdr_end = super::HEADER * 4 + sections[0].len();
        let hdr_crc = crc32fast::hash(&rebuilt[8..hdr_end]);
        rebuilt[4..8].copy_from_slice(&hdr_crc.to_le_bytes());

        let len = rebuilt.len();
        let infix = InfixDict::open(Checked::from_bytes(
            std::sync::Arc::new(rebuilt),
            0..len,
            "bundle".to_owned(),
            "infix.zst",
            std::sync::Arc::new(std::sync::OnceLock::new()),
        ))
        .unwrap();
        let err = whole(|| Ok(infix.lookup(b"alpha"))).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");

        // An inconsistent long-word part (declared size 1 MiB, block length 0 -> remaining >> 6*count)
        // is rejected before decompressing the full payload.
        assert!(super::check_long_part(&huge_packed, huge_zeros.len() as u64, 1).is_err());

        // A valid long word (> 255 bytes) passes structural validation and still loads cleanly.
        let long_word = vec![b'z'; 1024];
        let valid_long =
            BTreeMap::from([(long_word.clone(), Spelling::new(7, super::HAS_ACCENTS))]);
        let valid_raw = bytes_of(&valid_long);
        let valid_len = valid_raw.len();
        let valid_infix = InfixDict::open(Checked::from_bytes(
            std::sync::Arc::new(valid_raw),
            0..valid_len,
            "bundle".to_owned(),
            "infix.zst",
            std::sync::Arc::new(std::sync::OnceLock::new()),
        ))
        .unwrap();
        assert_eq!(valid_infix.lookup(&long_word), Some(Spelling::new(7, super::HAS_ACCENTS)));
    }

    #[test]
    fn a_pair_that_cannot_occur_has_no_blocks_and_reads_no_gram_table() {
        let infix = open(&words(600, 11), "pair_stop");
        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);
        // A continuation byte after plain ASCII, a plain byte after a three-byte lead, and a byte
        // that starts no character: none of these pairs occur in a word, so no gram table is read.
        for part in [[0x61u8, 0x80], [0xe4, 0x61], [0xff, 0x61], [0x61, 0x00]] {
            assert_eq!(infix.blocks_with(&part, false, &ticks).len(), 0, "{part:?}");
            assert!(infix.grams[0].get().is_none(), "{part:?}");
        }
        // A pair that can occur does read the table.
        let pair = infix
            .blocks_with_prefix(&[])
            .flat_map(|block| {
                let mut pairs = Vec::new();
                infix.for_each_in_block(block, 2..usize::MAX, |word, _| {
                    pairs.push([word[0], word[1]]);
                });
                pairs
            })
            .find(|pair| super::pair_can_occur(pair[0], pair[1]))
            .expect("a word of two bytes or more");
        assert_ne!(infix.blocks_with(&pair, false, &ticks).len(), 0);
        assert!(infix.grams[0].get().is_some());
    }
}
