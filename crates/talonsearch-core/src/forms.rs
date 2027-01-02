//! Which spellings of a word each document has, for an index with `typed_words_first`.
//!
//! Behind the list of a term in `postings.bin`, and again behind its list in `title_postings.bin`, there are
//! sets of places in that list. The spellings of a term are numbered from 1 on, the most common one of the
//! segment first. Each of the others has a set of the documents that have it. One more set comes first: the
//! documents without the most common one, or of a term with two spellings those that have both, which are
//! fewer. A term with one spelling has no sets, and that one has the number 0.

use crate::checked::Checked;
use crate::codec::{read_varint, write_varint, TYPED};
use crate::dict::TermMeta;

/// A term keeps this many spellings apart. Those after them have the number `NOT_KEPT`, and no document is
/// known to have them.
const MOST_FORMS: usize = 254;
pub(crate) const NOT_KEPT: u8 = 255;
/// The spellings of a term are told apart up to this number while a segment is written.
pub(crate) const MOST_NUMBERS: u16 = 65_000;
/// After this many high bits comes a sample of how many zeros there were.
const SAMPLE_BITS: usize = 512;
/// How many places `Reader::block` gives at a time, as many as a block of a list has.
const BLOCK: u32 = 128;

/// A set of numbers below `n`, as Elias-Fano or as a bitmap, which is faster to read, when that takes at
/// most half as much again.
#[derive(Clone, Copy)]
struct Shape {
    count: usize,
    low_bits: usize,
    high_bits: usize,
    samples: usize,
    is_bitmap: bool,
}

impl Shape {
    fn of(n: usize, count: usize) -> Self {
        let low_bits = n.checked_div(count).map_or(0, |gap| gap.max(1).ilog2() as usize);
        let high_bits = count + (n.saturating_sub(1) >> low_bits) + 1;
        let samples = high_bits / SAMPLE_BITS;
        let is_bitmap = 2 * n <= 3 * (high_bits + count * low_bits + samples * 32);
        Self { count, low_bits, high_bits, samples, is_bitmap }
    }

    fn bytes(self, n: usize) -> usize {
        if self.count == 0 || self.count == n {
            0
        } else if self.is_bitmap {
            n.div_ceil(8)
        } else {
            self.samples * 4 + (self.high_bits + self.count * self.low_bits).div_ceil(8)
        }
    }
}

fn set_bit(bits: &mut [u8], at: usize) {
    bits[at / 8] |= 1 << (at % 8);
}

/// The 8 bytes that begin with the one at a place, with zeros after the end.
#[inline]
fn word_at(bits: &[u8], byte: usize) -> u64 {
    if let Some(word) = bits.get(byte..).and_then(|from| from.first_chunk()) {
        return u64::from_le_bytes(*word);
    }
    let from = bits.get(byte..).unwrap_or_default();
    from.iter().rev().fold(0, |word, &byte| word << 8 | u64::from(byte))
}

/// Fills one set of zeroed bytes with rising numbers.
#[derive(Clone, Copy)]
struct Writer {
    shape: Shape,
    /// Where the set is, and how many numbers it has so far.
    start: usize,
    len: usize,
    added: usize,
}

impl Writer {
    #[inline]
    fn add(&mut self, out: &mut [u8], place: u32) {
        if self.len == 0 {
            return;
        }
        let bits = &mut out[self.start..self.start + self.len];
        if self.shape.is_bitmap {
            set_bit(bits, place as usize);
            return;
        }
        let bits = &mut bits[self.shape.samples * 4..];
        let low_bits = self.shape.low_bits;
        set_bit(bits, (place as usize >> low_bits) + self.added);
        let low = u64::from(place) & ((1 << low_bits) - 1);
        let at = self.shape.high_bits + self.added * low_bits;
        let low = (low << (at % 8)).to_le_bytes();
        bits[at / 8..].iter_mut().zip(low).for_each(|(byte, more)| *byte |= more);
        self.added += 1;
    }

    fn finish(self, out: &mut [u8]) {
        if self.len == 0 || self.shape.is_bitmap {
            return;
        }
        let (samples, bits) =
            out[self.start..self.start + self.len].split_at_mut(self.shape.samples * 4);
        let mut zeros = 0u32;
        let samples = samples.as_chunks_mut::<4>().0;
        for (sample, part) in samples.iter_mut().zip(bits.as_chunks::<{ SAMPLE_BITS / 8 }>().0) {
            zeros += part.iter().map(|b| b.count_zeros()).sum::<u32>();
            *sample = zeros.to_le_bytes();
        }
    }
}

/// Reads one set, a block of places at a time.
#[derive(Clone)]
pub(crate) struct Reader<'a> {
    shape: Shape,
    is_all: bool,
    samples: &'a [u8],
    bits: &'a [u8],
    /// The next number to read: where its bit is in the high bits, or one before it that it follows, and
    /// how many numbers come before it.
    at: usize,
    ones: usize,
    /// All numbers before this one were read or skipped.
    from: usize,
}

impl<'a> Reader<'a> {
    fn new(n: usize, shape: Shape, bytes: &'a [u8]) -> Self {
        let samples = if bytes.is_empty() || shape.is_bitmap { 0 } else { shape.samples * 4 };
        let (samples, bits) = bytes.split_at(samples);
        Self { shape, is_all: shape.count == n && n > 0, samples, bits, at: 0, ones: 0, from: 0 }
    }

    /// Goes to the place behind the first `wanted` zeros of the high bits, unless it is there already.
    #[inline(never)]
    fn seek(&mut self, wanted: usize) {
        let mut zeros = self.at - self.ones;
        if wanted > zeros + SAMPLE_BITS {
            let samples = self.samples.as_chunks::<4>().0;
            let before = samples.partition_point(|&s| (u32::from_le_bytes(s) as usize) < wanted);
            if let Some(&sample) = before.checked_sub(1).and_then(|last| samples.get(last)) {
                (self.at, zeros) = (before * SAMPLE_BITS, u32::from_le_bytes(sample) as usize);
            }
        }
        while zeros < wanted && self.at < self.shape.high_bits {
            let mut rest = !word_at(self.bits, self.at / 8) >> (self.at % 8);
            let (found, left) = (rest.count_ones() as usize, wanted - zeros);
            if found < left {
                self.at += 64 - self.at % 8;
                zeros += found;
                continue;
            }
            for _ in 1..left {
                rest &= rest - 1;
            }
            self.at += rest.trailing_zeros() as usize + 1;
            zeros = wanted;
        }
        self.ones = self.at - zeros;
    }

    /// Which of the 128 places of a block are in the set. Fastest for one block after another.
    pub(crate) fn block(&mut self, block: u32) -> u128 {
        if self.bits.is_empty() {
            return if self.is_all { u128::MAX } else { 0 };
        }
        let from = block as usize * BLOCK as usize;
        if self.shape.is_bitmap {
            let low = word_at(self.bits, from / 8);
            return u128::from(word_at(self.bits, from / 8 + 8)) << 64 | u128::from(low);
        }
        let Shape { count, low_bits, high_bits, .. } = self.shape;
        if from < self.from {
            (self.at, self.ones) = (0, 0);
        }
        let end = from + BLOCK as usize;
        self.from = end;
        // The numbers of a block or two are passed faster one by one.
        if from >> low_bits > self.at - self.ones + 8 {
            self.seek(from >> low_bits);
        }
        let mut found = 0u128;
        let mut ones = self.ones;
        let mut start = self.at / 8;
        let mut word = word_at(self.bits, start) >> (self.at % 8) << (self.at % 8);
        // The low bits of the next numbers, and of how many.
        let (mut lows, mut has_lows) = (0u64, 0);
        while ones < count {
            while word == 0 {
                start += 8;
                if start * 8 >= high_bits {
                    return found;
                }
                word = word_at(self.bits, start);
            }
            let at = start * 8 + word.trailing_zeros() as usize;
            if has_lows == 0 && low_bits > 0 {
                let at = high_bits + ones * low_bits;
                lows = word_at(self.bits, at / 8) >> (at % 8);
                // At least 57 bits are there, and none has more than 32.
                has_lows = 57 / low_bits;
            }
            let low = lows as usize & ((1 << low_bits) - 1);
            (lows, has_lows) = (lows >> low_bits, has_lows.wrapping_sub(1));
            let place = at.saturating_sub(ones) << low_bits | low;
            self.at = at;
            self.ones = ones;
            if place >= end {
                return found;
            }
            if place >= from {
                found |= 1 << (place - from);
            }
            word &= word - 1;
            ones += 1;
            self.at = at + 1;
            self.ones = ones;
        }
        found
    }
}

/// The bytes with the sets of a term, which are behind its list.
fn bytes_of_sets(postings: &Checked, meta: TermMeta) -> &[u8] {
    let start = meta.postings_offset as usize + meta.postings_len() as usize;
    let room = postings.raw().len().saturating_sub(start);
    let head = postings.slice(start, room.min(5));
    let mut cur = 0;
    let len = read_varint(head, &mut cur) as usize;
    postings.slice(start + cur, len)
}

/// Those sets of `n` documents that `wanted` picks by how many there are and their place among them. They
/// are given with that place.
fn read_sets(
    bytes: &[u8],
    n: usize,
    wanted: impl Fn(usize, usize) -> bool,
) -> impl Iterator<Item = (usize, Reader<'_>)> {
    let mut cur = 0;
    let count = read_varint(bytes, &mut cur) as usize;
    let mut start = cur;
    for _ in 0..count {
        read_varint(bytes, &mut start);
    }
    (0..count).filter_map(move |at| {
        let shape = Shape::of(n, read_varint(bytes, &mut cur) as usize);
        let from = start;
        start += shape.bytes(n);
        wanted(count, at).then(|| (at, Reader::new(n, shape, &bytes[from..start])))
    })
}

/// The spellings of a term that a search looks for, by their numbers in a segment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Numbers(u64);

/// How many spellings of one term a search looks for at most.
pub(crate) const MOST_ASKED: usize = 8;

impl Numbers {
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const ALL: Self = Self(u64::MAX);

    pub(crate) fn add(&mut self, number: u8) {
        if number == 0 {
            *self = Self::ALL;
        } else if number != NOT_KEPT && self.0.leading_zeros() >= 8 {
            self.0 = self.0 << 8 | u64::from(number);
        }
    }

    fn each(self) -> impl Iterator<Item = u8> {
        self.0.to_le_bytes().into_iter().take_while(|&number| number != 0)
    }
}

/// Tells of the documents of a list which have a spelling that a search looks for.
pub(crate) enum Typed<'a> {
    No,
    All,
    Some(Box<Few<'a>>),
}

/// The sets that say which documents have one of a few spellings.
pub(crate) struct Few<'a> {
    /// Documents that are in this set do not have the most common one, unless `also` has them.
    without: Option<Reader<'a>>,
    also: Vec<Reader<'a>>,
    /// The last block that was asked for.
    block: u32,
    found: u128,
}

impl<'a> Typed<'a> {
    #[inline]
    pub(crate) fn new(postings: &'a Checked, meta: TermMeta, numbers: Numbers) -> Self {
        match numbers {
            Numbers::NONE => Self::No,
            Numbers::ALL => Self::All,
            _ => Self::some(postings, meta, numbers),
        }
    }

    #[inline(never)]
    fn some(postings: &'a Checked, meta: TermMeta, numbers: Numbers) -> Self {
        Self::Some(Box::new(Few::new(bytes_of_sets(postings, meta), meta.df as usize, numbers)))
    }

    /// `TYPED` when the document at a place of a block has such a spelling, or else 0.
    #[inline]
    pub(crate) fn of(&mut self, block: u32, slot: usize) -> u32 {
        match self {
            Self::No => 0,
            Self::All => TYPED,
            Self::Some(some) => {
                if some.block != block {
                    some.read(block);
                }
                if some.found >> slot & 1 != 0 {
                    TYPED
                } else {
                    0
                }
            }
        }
    }

    /// Whether no document of a block has such a spelling.
    #[inline]
    pub(crate) fn is_none_in(&mut self, block: u32) -> bool {
        let Self::Some(some) = self else { return matches!(self, Self::No) };
        if some.block != block {
            some.read(block);
        }
        some.found == 0
    }

    /// Adds `TYPED` to the frequencies of a block for the documents that have such a spelling.
    #[inline]
    pub(crate) fn mark(&mut self, block: u32, tfs: &mut [u32; BLOCK as usize]) {
        if !matches!(self, Self::No) {
            self.mark_some(block, tfs);
        }
    }

    #[inline(never)]
    fn mark_some(&mut self, block: u32, tfs: &mut [u32; BLOCK as usize]) {
        let mut found = u128::MAX;
        if let Self::Some(some) = self {
            some.read(block);
            found = some.found;
        }
        let is_most = found.count_ones() > BLOCK / 2;
        if is_most {
            for tf in tfs.iter_mut() {
                *tf |= TYPED;
            }
        }
        let others = if is_most { !found } else { found };
        for (tfs, half) in tfs.as_chunks_mut::<64>().0.iter_mut().zip([others, others >> 64]) {
            let mut bits = half as u64;
            while bits != 0 {
                tfs[bits.trailing_zeros() as usize] ^= TYPED;
                bits &= bits - 1;
            }
        }
    }
}

impl<'a> Few<'a> {
    fn new(bytes: &'a [u8], n: usize, numbers: Numbers) -> Self {
        let has = |number: usize| numbers.each().any(|asked| usize::from(asked) == number);
        // The most common one of more than two is where the first set is not. With two, each has a set for
        // the documents that do not have it, but for those with both.
        let wanted = |count, at| match (count, at) {
            (2, 1) => has(1) || has(2),
            (_, 0) => has(1),
            (_, at) => has(at + 1),
        };
        let mut few = Few { without: None, also: Vec::new(), block: u32::MAX, found: 0 };
        let count = read_varint(bytes, &mut 0);
        for (at, set) in read_sets(bytes, n, wanted) {
            if at == 0 && count != 2 {
                few.without = Some(set);
            } else if at == 1 && count == 2 && has(1) {
                few.also.extend(has(2).then(|| set.clone()));
                few.without = Some(set);
            } else {
                few.also.push(set);
            }
        }
        few
    }

    fn read(&mut self, block: u32) {
        self.block = block;
        self.found = self.without.as_mut().map_or(0, |without| !without.block(block));
        for set in &mut self.also {
            self.found |= set.block(block);
        }
    }
}

/// Gives the spellings of the documents of a list, for a merge.
pub(crate) struct FormsOfList<'a> {
    sets: Vec<Reader<'a>>,
    block: u32,
    found: Vec<u128>,
    /// The documents of the block that are in any set.
    has_others: u128,
}

impl<'a> FormsOfList<'a> {
    /// Of a list with blocks.
    pub(crate) fn new(postings: &'a Checked, meta: TermMeta) -> Self {
        let sets = read_sets(bytes_of_sets(postings, meta), meta.df as usize, |_, _| true);
        Self::of_sets(sets.map(|(_, set)| set).collect())
    }

    fn of_sets(sets: Vec<Reader<'a>>) -> Self {
        Self { sets, block: u32::MAX, found: Vec::new(), has_others: 0 }
    }

    /// Whether the document at a place of a block has only the spelling with number 1. To ask before `of`.
    #[inline]
    pub(crate) fn is_usual(&mut self, block: u32, slot: usize) -> bool {
        if self.block != block {
            self.block = block;
            self.found.clear();
            self.found.extend(self.sets.iter_mut().map(|set| set.block(block)));
            self.has_others = self.found.iter().fold(0, |all, found| all | found);
        }
        self.has_others >> slot & 1 == 0
    }

    /// The numbers of the spellings of the document at a place of the block that was asked for.
    pub(crate) fn of(&self, slot: usize, out: &mut Vec<u16>) {
        out.clear();
        let has = |at: usize| self.found.get(at).is_some_and(|found| found >> slot & 1 != 0);
        let has_usual = if self.sets.len() == 2 { has(0) || !has(1) } else { !has(0) };
        out.extend(has_usual.then_some(1));
        out.extend((1..self.sets.len()).filter(|&at| has(at)).map(|at| at as u16 + 1));
    }
}

/// The spellings of a word in the tables that a segment is written from. Each has a place among them, in
/// the order of the texts, so that it does not depend on the tables.
#[derive(Default)]
pub(crate) struct WordForms<'a> {
    found: Vec<(&'a [u8], u32)>,
    /// The place for each number of each table, and where each table begins.
    places: Vec<u16>,
    starts: Vec<u32>,
    /// The place for spellings that cannot be told apart.
    rest: u16,
    /// A spelling that is likely to be the most common one, once it was chosen.
    pub(crate) usual: u16,
    sizes: Vec<usize>,
}

impl<'a> WordForms<'a> {
    /// From the number and text of each spelling in each table. `false` when there is only one.
    pub(crate) fn find(
        &mut self,
        tables: impl Iterator<Item = impl Iterator<Item = (u16, &'a [u8])>>,
    ) -> bool {
        self.found.clear();
        self.places.clear();
        self.starts.clear();
        for table in tables {
            let start = self.places.len();
            self.starts.push(start as u32);
            for (number, text) in table.filter(|&(number, _)| number < MOST_NUMBERS) {
                let at = start + usize::from(number);
                self.places.resize(self.places.len().max(at + 1), u16::MAX);
                self.found.push((text, at as u32));
            }
        }
        self.starts.push(self.places.len() as u32);
        self.found.sort_unstable();
        let mut place = 0;
        for same in self.found.chunk_by(|a, b| a.0 == b.0) {
            for &(_, at) in same {
                self.places[at as usize] = place;
            }
            place = (place + 1).min(MOST_NUMBERS);
        }
        self.rest = place;
        place >= 2
    }

    /// Whether a spelling with this number in a table is the usual one.
    pub(crate) fn is_usual(&self, table: usize, number: u16) -> bool {
        self.place(table, number) == self.usual
    }

    /// How many places there are, with the one for the rest at the end.
    pub(crate) fn len(&self) -> usize {
        usize::from(self.rest) + 1
    }

    /// The places of spellings with these numbers in a table.
    #[inline]
    pub(crate) fn of<'b>(
        &'b self,
        table: usize,
        numbers: &'b [u16],
    ) -> impl Iterator<Item = u16> + 'b {
        numbers.iter().map(move |&number| self.place(table, number))
    }

    /// The place of the spelling with a number in a table.
    pub(crate) fn place(&self, table: usize, number: u16) -> u16 {
        let places = &self.places[self.starts[table] as usize..self.starts[table + 1] as usize];
        places.get(usize::from(number)).copied().unwrap_or(self.rest).min(self.rest)
    }

    /// Finds the usual spelling, from the tables, numbers and sizes of the lists of spellings.
    pub(crate) fn choose_usual(&mut self, sizes: impl Iterator<Item = (usize, u16, usize)>) {
        self.sizes.clear();
        self.sizes.resize(self.len(), 0);
        for (table, number, size) in sizes {
            let place = self.place(table, number);
            self.sizes[usize::from(place)] += size;
        }
        self.usual = 0;
        for (place, &size) in (0..self.rest).zip(&self.sizes) {
            if size > self.sizes[usize::from(self.usual)] {
                self.usual = place;
            }
        }
    }
}

/// How many entries the lists of `NewForms` keep room for between two words.
const KEPT_ROOM: usize = 4096;

/// Gathers the spellings of the documents of a list in its order, and packs them. It is told which
/// spelling most of them may have, and keeps only what differs from that.
#[derive(Default)]
pub(crate) struct NewForms {
    usual: u16,
    docs: u32,
    /// The documents without the usual spelling, and each other spelling of every document.
    without: Vec<u32>,
    pub(crate) others: Vec<(u32, u16)>,
}

impl NewForms {
    pub(crate) fn begin(&mut self, usual: u16) {
        (self.usual, self.docs) = (usual, 0);
        self.without.clear();
        self.others.clear();
    }

    /// To call after a word. Each thread has such lists, and those of a common word take a few MiB, which
    /// it would keep to the end.
    pub(crate) fn give_back(&mut self) {
        self.without.clear();
        self.without.shrink_to(KEPT_ROOM);
        self.others.clear();
        self.others.shrink_to(KEPT_ROOM);
    }

    /// The next document, which has only the usual spelling.
    #[inline]
    pub(crate) fn push_usual(&mut self) {
        self.docs += 1;
    }

    /// Adds a spelling of the next document, which `end_doc` ends, and tells whether it is the usual one.
    /// Without a branch that depends on that.
    #[inline]
    pub(crate) fn add(&mut self, form: u16) -> bool {
        self.others.push((self.docs, form));
        self.others.truncate(self.others.len() - usize::from(form == self.usual));
        form == self.usual
    }

    #[inline]
    pub(crate) fn end_doc(&mut self, has_usual: bool) {
        self.without.push(self.docs);
        self.without.truncate(self.without.len() - usize::from(has_usual));
        self.docs += 1;
    }

    /// The next document, with the spellings that the one has that is being added to `all`. They begin
    /// there at `from`.
    pub(crate) fn add_as(&mut self, all: &Self, from: usize, has_usual: bool) {
        self.others.extend(all.others[from..].iter().map(|&(_, form)| (self.docs, form)));
        self.end_doc(has_usual);
    }

    /// The next document, which has these spellings, or none that is known.
    #[inline]
    pub(crate) fn push(&mut self, forms: impl Iterator<Item = u16>) {
        let mut has_usual = false;
        for form in forms {
            has_usual |= self.add(form);
        }
        self.end_doc(has_usual);
    }

    /// The numbers of `count` spellings, the most common first. All are 0 when the documents have
    /// only one of them. The last is for the rest, which are not kept.
    pub(crate) fn numbers(&mut self, count: usize) -> Vec<u8> {
        let mut docs = vec![0u32; count];
        docs[usize::from(self.usual)] = self.docs - self.without.len() as u32;
        for &(_, form) in &self.others {
            docs[usize::from(form)] += 1;
        }
        let mut order: Vec<usize> = (0..count - 1).filter(|&form| docs[form] > 0).collect();
        if order.len() + usize::from(docs[count - 1] > 0) < 2 {
            return vec![0; count];
        }
        order.sort_by_key(|&form| std::cmp::Reverse(docs[form]));
        if let Some(&most) = order.first() {
            self.change_usual(most as u16);
        }
        let mut numbers = vec![NOT_KEPT; count];
        for (number, form) in (1..=MOST_FORMS as u8).zip(order) {
            numbers[form] = number;
        }
        numbers
    }

    fn change_usual(&mut self, usual: u16) {
        let before = std::mem::replace(&mut self.usual, usual);
        if before == usual {
            return;
        }
        let mut without = std::mem::take(&mut self.without).into_iter().peekable();
        let mut has_new = self.others.iter().filter(|other| other.1 == usual).peekable();
        let mut with_before = Vec::new();
        for doc in 0..self.docs {
            if without.next_if_eq(&doc).is_none() {
                with_before.push((doc, before));
            }
            if has_new.next_if(|other| other.0 == doc).is_none() {
                self.without.push(doc);
            }
        }
        self.others.retain(|other| other.1 != usual);
        self.others.extend(with_before);
        self.others.sort_by_key(|other| other.0);
    }

    /// Whether a document has no spelling that is kept.
    fn has_neither(&self) -> bool {
        let mut others = self.others.iter().map(|other| other.0).peekable();
        self.without.iter().any(|&doc| {
            while others.next_if(|&other| other < doc).is_some() {}
            others.peek() != Some(&doc)
        })
    }

    /// Adds the sets of the documents to `out`, with the numbers from `numbers`, whose number 1 has to be
    /// the usual spelling.
    pub(crate) fn write(&mut self, numbers: &[u8], out: &mut Vec<u8>) {
        if let Some(most) = numbers.iter().position(|&number| number == 1) {
            self.change_usual(most as u16);
        }
        let kept = numbers.iter().filter(|&&number| number != NOT_KEPT).max();
        let kept = kept.map_or(0, |&most| usize::from(most));
        let mut counts = vec![0usize; usize::from(NOT_KEPT)];
        for &(_, form) in &self.others {
            counts[usize::from(numbers[usize::from(form)]) - 1] += 1;
        }
        // Two sets cannot say that a document has neither spelling. Three can, and nothing has the third.
        let kept = if kept == 2 && self.has_neither() { 3 } else { kept };
        counts.truncate(kept);
        let mut without = self.without.iter().copied().peekable();
        let n = self.docs as usize;
        counts[0] = if kept == 2 { counts[1] - self.without.len() } else { self.without.len() };
        let mut head = Vec::new();
        write_varint(kept as u32, &mut head);
        for &count in &counts {
            write_varint(count as u32, &mut head);
        }
        let len = counts.iter().map(|&count| Shape::of(n, count).bytes(n)).sum::<usize>();
        write_varint((head.len() + len) as u32, out);
        out.extend_from_slice(&head);
        let mut start = out.len();
        out.resize(start + len, 0);
        let writer = |&count: &usize| {
            let shape = Shape::of(n, count);
            let len = shape.bytes(n);
            start += len;
            Writer { shape, start: start - len, len, added: 0 }
        };
        let mut writers: Vec<Writer> = counts.iter().map(writer).collect();
        if kept == 2 {
            // Those with both.
            for &(doc, _) in &self.others {
                if without.next_if_eq(&doc).is_none() {
                    writers[0].add(out, doc);
                }
            }
        } else {
            without.for_each(|doc| writers[0].add(out, doc));
        }
        for &(doc, form) in &self.others {
            if let Some(writer) = writers.get_mut(usize::from(numbers[usize::from(form)]) - 1) {
                writer.add(out, doc);
            }
        }
        for writer in &writers {
            writer.finish(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A document whose spelling was not kept has none after a merge, also when only two others are left.
    #[test]
    fn documents_without_a_kept_spelling_stay_without_one() {
        for none in [1usize, 2, 50] {
            let docs: Vec<Vec<u16>> = (0..300)
                .map(|doc| match doc {
                    _ if doc % 301 < none => vec![],
                    298 => vec![1],
                    299 => vec![0, 1],
                    _ => vec![0],
                })
                .collect();
            let mut new = NewForms::default();
            new.begin(0);
            for forms in &docs {
                new.push(forms.iter().copied());
            }
            let numbers = new.numbers(3);
            assert_eq!(numbers, [1, 2, NOT_KEPT]);
            let mut bytes = Vec::new();
            new.write(&numbers, &mut bytes);
            let mut cur = 0;
            read_varint(&bytes, &mut cur);
            let sets = read_sets(&bytes[cur..], docs.len(), |_, _| true).map(|(_, set)| set);
            let mut all = FormsOfList::of_sets(sets.collect());
            let mut few = Few::new(&bytes[cur..], docs.len(), {
                let mut wanted = Numbers::NONE;
                wanted.add(1);
                wanted
            });
            let mut found = Vec::new();
            for (doc, forms) in docs.iter().enumerate() {
                let (block, slot) = (doc as u32 / BLOCK, doc % BLOCK as usize);
                if slot == 0 {
                    few.read(block);
                }
                assert_eq!(all.is_usual(block, slot), *forms == [0]);
                all.of(slot, &mut found);
                let wanted: Vec<u16> = forms.iter().map(|form| form + 1).collect();
                assert_eq!(found, wanted, "document {doc}, {none} without");
                assert_eq!(few.found >> slot & 1 == 1, forms.contains(&0), "document {doc}");
            }
        }
    }

    /// Any spellings of any number of documents come back, a block at a time and out of order.
    #[test]
    fn sets_say_which_documents_have_a_spelling() {
        let mut seed = 7u64;
        let mut below = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (seed >> 33) % n
        };
        for round in 0..400u64 {
            let count = [2, 2, 3, 5, 40, 300][round as usize % 6];
            let n = [1, 2, 127, 128, 129, 700, 5000, 40_000][round as usize % 8] as usize;
            let rare = [1, 2, 30, 2000][round as usize / 8 % 4];
            let docs: Vec<Vec<u16>> = (0..n)
                .map(|_| {
                    let mut forms = vec![if below(rare) == 0 { below(count) } else { 0 } as u16];
                    while below(rare * 3) == 0 {
                        forms.push(below(count) as u16);
                    }
                    forms.sort_unstable();
                    forms.dedup();
                    forms
                })
                .collect();
            let mut new = NewForms::default();
            new.begin(below(3) as u16 % count as u16);
            for forms in &docs {
                if *forms == [new.usual] {
                    new.push_usual();
                } else {
                    new.push(forms.iter().copied());
                }
            }
            let numbers = new.numbers(count as usize + 1);
            if numbers.iter().all(|&number| number == 0) {
                assert!(docs.iter().all(|forms| *forms == docs[0] && forms.len() == 1));
                continue;
            }
            let mut bytes = Vec::new();
            new.write(&numbers, &mut bytes);
            let mut cur = 0;
            assert_eq!(read_varint(&bytes, &mut cur) as usize, bytes.len() - cur);
            let bytes = &bytes[cur..];
            let sets: Vec<_> = read_sets(bytes, n, |_, _| true).map(|(_, set)| set).collect();
            let mut all = FormsOfList::of_sets(sets);
            let mut wanted = Numbers::NONE;
            for _ in 0..=below(4) {
                wanted.add(1 + below(count.min(254)) as u8);
            }
            let is_wanted = |number| wanted.each().any(|wanted| wanted == number);
            let mut few = Few::new(bytes, n, wanted);
            let blocks = n.div_ceil(BLOCK as usize) as u32;
            let mut order: Vec<u32> = (0..blocks).filter(|_| below(4) > 0).collect();
            if round % 3 == 0 {
                order.reverse();
            }
            let (mut found, mut kept) = (Vec::new(), Vec::new());
            for block in order {
                few.read(block);
                for (slot, forms) in
                    docs.chunks(BLOCK as usize).nth(block as usize).unwrap().iter().enumerate()
                {
                    kept.clear();
                    kept.extend(forms.iter().map(|&form| u16::from(numbers[usize::from(form)])));
                    kept.retain(|&number| number != u16::from(NOT_KEPT));
                    kept.sort_unstable();
                    let is_usual = all.is_usual(block, slot);
                    all.of(slot, &mut found);
                    assert_eq!(is_usual, kept == [1]);
                    assert_eq!(found, kept, "round {round}, block {block}, slot {slot}");
                    let has = kept.iter().any(|&number| is_wanted(number as u8));
                    assert_eq!(
                        few.found >> slot & 1 == 1,
                        has,
                        "{round} {block} {slot} {wanted:?}"
                    );
                }
            }
        }
    }
}
