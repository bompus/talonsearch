//! One number for each document, packed: the values of an own field.
//!
//! The values are in blocks of 128. A block keeps its least and largest value, so that a filter or a
//! search for the smallest passes over most blocks, and the rest as distances from the least in as few
//! bits as the largest of them needs. Decimals such as prices become whole numbers first.

use crate::packing::{BitPacker, BitPacker4x};
use std::io;
use std::ops::Range;

pub(crate) const BLOCK: usize = BitPacker4x::BLOCK_LEN;
/// The bytes of a block's entry in the table: the least and the largest value, where its bytes are, how
/// many bits a distance has, and how many decimals the values have.
const ENTRY: usize = 8 + 8 + 4 + 1 + 1;
/// More decimals than this, or whole numbers from 2^53 on, are kept as they are.
const MOST_DECIMALS: u8 = 6;
/// Distances with more bits than this are packed in two parts: the lowest 32 bits, then the rest.
/// Moments of several years to the millisecond are such ones.
const NARROW: u8 = 32;
/// The most bits of a distance that is packed, as `WHOLE` is the end of the whole numbers.
const WIDEST: u8 = 53;
/// Stands for the bits of a block whose values are not packed.
const RAW: u8 = 64;
/// Largest whole number up to which every one has an `f64` of its own.
const WHOLE: f64 = 9_007_199_254_740_992.0;

pub(crate) const fn tens(decimals: u8) -> f64 {
    [1.0, 10.0, 100.0, 1e3, 1e4, 1e5, 1e6][decimals as usize]
}

/// The value as a whole number of `10^-decimals`, if that is exactly the same value.
fn scaled(value: f64, decimals: u8) -> Option<i64> {
    let whole = (value * tens(decimals)).round();
    let is_same = whole.abs() < WHOLE && (whole / tens(decimals)).to_bits() == value.to_bits();
    is_same.then_some(whole as i64)
}

/// How a block is packed. The values of a packed block are `(least + distance) / 10^decimals`.
#[derive(Clone, Copy)]
struct Entry {
    least: f64,
    most: f64,
    at: usize,
    bits: u8,
    decimals: u8,
}

impl Entry {
    fn value(&self, distance: u64) -> f64 {
        // Both were whole numbers that `scaled` took, and so is their sum.
        let least = (self.least * tens(self.decimals)).round();
        (least + distance as f64) / tens(self.decimals)
    }

    /// The distances of the values from `from` up to and including `to`. For a packed block that has
    /// some of them.
    fn distances(&self, from: f64, to: f64) -> Range<u64> {
        let least = (self.least * tens(self.decimals)).round();
        let near = |bound: f64| {
            ((bound.clamp(self.least, self.most)) * tens(self.decimals)).round() - least
        };
        let max_dist = near(self.most).max(0.0).min((1u64 << WIDEST) as f64) as u64;
        let (mut start, mut end) = (
            near(from).max(0.0).min(max_dist as f64) as u64,
            near(to).max(0.0).min(max_dist as f64) as u64,
        );
        // Rounding can be some off on each side.
        start = start.saturating_sub(2);
        while start <= max_dist && self.value(start) < from {
            start += 1;
        }
        // A block has none after its largest. A search without an end would take those before the first.
        end = end.saturating_add(2).min(max_dist);
        while end > 0 && self.value(end) > to {
            end -= 1;
        }
        start..(end.saturating_add(1)).max(start)
    }
}

/// Packs values, in order. None is NaN, and -0 is 0.
pub(crate) fn pack(values: &[f64]) -> io::Result<Vec<u8>> {
    let too_many = |_| io::Error::other("a field has too many values for one segment");
    let packer = BitPacker4x::new();
    let blocks = values.len().div_ceil(BLOCK);
    let mut out = Vec::with_capacity(4 + blocks * ENTRY + values.len() * 2);
    out.extend_from_slice(&u32::try_from(values.len()).map_err(too_many)?.to_le_bytes());
    let mut data = Vec::new();
    for block in values.chunks(BLOCK) {
        let least = block.iter().copied().fold(f64::INFINITY, f64::min);
        let most = block.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let distances = |decimals: u8| -> Option<[u64; BLOCK]> {
            let least = scaled(least, decimals)?;
            let mut distances = [0; BLOCK];
            for (to, &value) in distances.iter_mut().zip(block) {
                *to = (scaled(value, decimals)? - least) as u64;
            }
            distances.iter().all(|&distance| distance < 1 << WIDEST).then_some(distances)
        };
        let packed =
            (0..=MOST_DECIMALS).find_map(|decimals| Some((decimals, distances(decimals)?)));
        let at = u32::try_from(data.len()).map_err(too_many)?;
        let (bits, decimals) = if let Some((decimals, distances)) = packed {
            let mut add = |part: [u32; BLOCK], bits: u8| {
                let start = data.len();
                data.resize(start + BLOCK / 8 * usize::from(bits), 0);
                packer.compress(&part, &mut data[start..], bits);
            };
            let low = distances.map(|distance| distance as u32);
            let high = distances.map(|distance| (distance >> NARROW) as u32);
            let bits = packer.num_bits(&high);
            if bits == 0 {
                let bits = packer.num_bits(&low);
                add(low, bits);
                (bits, decimals)
            } else {
                add(low, NARROW);
                add(high, bits);
                (NARROW + bits, decimals)
            }
        } else {
            for value in block {
                data.extend_from_slice(&value.to_le_bytes());
            }
            (RAW, 0)
        };
        out.extend_from_slice(&least.to_le_bytes());
        out.extend_from_slice(&most.to_le_bytes());
        out.extend_from_slice(&at.to_le_bytes());
        out.extend_from_slice(&[bits, decimals]);
    }
    out.extend_from_slice(&data);
    Ok(out)
}

/// The packed values, in memory or in a mapped file.
#[derive(Clone, Copy)]
pub(crate) struct Column<'a> {
    len: usize,
    entries: &'a [u8],
    data: &'a [u8],
}

impl<'a> Column<'a> {
    /// Reads what `pack` wrote in O(1). Call `open_checked` once per segment before reading blocks.
    pub(crate) fn open(bytes: &'a [u8]) -> Option<Self> {
        let (len, rest) = bytes.split_first_chunk()?;
        let len = u32::from_le_bytes(*len) as usize;
        let (entries, data) = rest.split_at_checked(len.div_ceil(BLOCK).checked_mul(ENTRY)?)?;
        Some(Self { len, entries, data })
    }

    /// Reads what `pack` wrote and validates every block's metadata and byte range.
    pub(crate) fn open_checked(bytes: &'a [u8]) -> Option<Self> {
        let col = Self::open(bytes)?;
        let blocks = col.block_count();
        for block in 0..blocks {
            let e = col.entry(block);
            let blen = col.block_len(block);
            if e.bits == RAW {
                if e.decimals != 0 || e.at.checked_add(blen.checked_mul(8)?)? > col.data.len() {
                    return None;
                }
            } else {
                if e.bits > WIDEST || e.decimals > MOST_DECIMALS {
                    return None;
                }
                let least_s = scaled(e.least, e.decimals)?;
                let most_s = scaled(e.most, e.decimals)?;
                if most_s < least_s || (most_s - least_s) >= (1i64 << WIDEST) {
                    return None;
                }
                let packed_len = (BLOCK / 8).checked_mul(usize::from(e.bits))?;
                if e.at.checked_add(packed_len)? > col.data.len() {
                    return None;
                }
            }
        }
        Some(col)
    }

    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    pub(crate) const fn block_count(&self) -> usize {
        self.len.div_ceil(BLOCK)
    }

    fn block_len(&self, block: usize) -> usize {
        (self.len - block * BLOCK).min(BLOCK)
    }

    fn entry(&self, block: usize) -> Entry {
        let entry = &self.entries[block * ENTRY..][..ENTRY];
        let number = |at: usize| f64::from_le_bytes(entry[at..at + 8].try_into().unwrap());
        Entry {
            least: number(0),
            most: number(8),
            at: u32::from_le_bytes(entry[16..20].try_into().unwrap()) as usize,
            bits: entry[20],
            decimals: entry[21],
        }
    }

    /// The least of all values.
    pub(crate) fn least(&self) -> f64 {
        (0..self.block_count()).map(|block| self.bounds(block).0).fold(f64::INFINITY, f64::min)
    }

    /// The least and the largest value of a block.
    pub(crate) fn bounds(&self, block: usize) -> (f64, f64) {
        let entry = self.entry(block);
        (entry.least, entry.most)
    }

    /// Unpacks a block, and gives how many values it has.
    pub(crate) fn read_block(&self, block: usize, out: &mut [f64; BLOCK]) -> usize {
        let (entry, len) = (self.entry(block), self.block_len(block));
        let data = &self.data[entry.at..];
        if entry.bits == RAW {
            for (to, value) in out[..len].iter_mut().zip(data.as_chunks().0) {
                *to = f64::from_le_bytes(*value);
            }
        } else {
            let mut low = [0; BLOCK];
            BitPacker4x::new().decompress(data, &mut low, entry.bits.min(NARROW));
            if entry.decimals == 0 && entry.bits <= NARROW {
                // Most columns are such, and a division takes longer than all the rest.
                for (to, distance) in out[..len].iter_mut().zip(low) {
                    *to = entry.least + f64::from(distance);
                }
                return len;
            }
            let (least, tens) =
                ((entry.least * tens(entry.decimals)).round(), tens(entry.decimals));
            if entry.bits > NARROW {
                let distances = widened(&low, data, entry.bits);
                for (to, distance) in out[..len].iter_mut().zip(distances) {
                    *to = (least + distance as f64) / tens;
                }
            } else {
                for (to, distance) in out[..len].iter_mut().zip(low) {
                    *to = (least + f64::from(distance)) / tens;
                }
            }
        }
        len
    }

    /// Unpacks a block of whole numbers from 0 on that fit into 32 bits, such as places in a list. Gives
    /// the least, which has to be added to each of `out`.
    pub(crate) fn read_places(&self, block: usize, out: &mut [u32; BLOCK]) -> u32 {
        let entry = self.entry(block);
        BitPacker4x::new().decompress(&self.data[entry.at..], out, entry.bits.min(NARROW));
        entry.least as u32
    }

    /// For each of `edges`, which rise, how many of the values of a block that `wanted` has a bit for
    /// are the edge or more. `None` when the block is not packed in 32 bits.
    pub(crate) fn count_from(
        &self,
        block: usize,
        edges: &[f64],
        wanted: u128,
        mut each: impl FnMut(usize, u32),
    ) -> Option<()> {
        let entry = self.entry(block);
        if entry.bits > NARROW {
            return None;
        }
        let mut distances = [0; BLOCK];
        BitPacker4x::new().decompress(&self.data[entry.at..], &mut distances, entry.bits);
        for (at, &edge) in edges.iter().enumerate() {
            if edge <= entry.least {
                each(at, wanted.count_ones());
            } else if edge <= entry.most {
                let first = entry.distances(edge, f64::INFINITY).start as u32;
                let is_from = bits_of(&distances.map(|distance| u8::from(distance >= first)));
                each(at, (is_from & wanted).count_ones());
            }
        }
        Some(())
    }

    /// The most decimals that a packed block has. `None` when one is not packed.
    pub(crate) fn decimals(&self) -> Option<u8> {
        let of_block = |block| Some(self.entry(block)).filter(|entry| entry.bits != RAW);
        (0..self.block_count()).try_fold(0, |most, block| Some(of_block(block)?.decimals.max(most)))
    }

    /// One value, without its block.
    pub(crate) fn get(&self, at: usize) -> f64 {
        let (entry, slot) = (self.entry(at / BLOCK), at % BLOCK);
        let data = &self.data[entry.at..];
        if entry.bits == RAW {
            return f64::from_le_bytes(data[slot * 8..slot * 8 + 8].try_into().unwrap());
        }
        if entry.bits == 0 {
            return entry.least;
        }
        let low = one_of(data, entry.bits.min(NARROW), slot);
        let high = if entry.bits > NARROW {
            one_of(&data[BLOCK / 8 * usize::from(NARROW)..], entry.bits - NARROW, slot)
        } else {
            0
        };
        entry.value(high << NARROW | low)
    }

    /// Sets the bit of each value of some blocks that is from `from` up to and including `to`. `found`
    /// has two words for each block.
    pub(crate) fn find_range(&self, from: f64, to: f64, blocks: Range<usize>, found: &mut [u64]) {
        let mut distances = [0; BLOCK];
        for (block, words) in blocks.zip(found.as_chunks_mut::<2>().0) {
            let (entry, len) = (self.entry(block), self.block_len(block));
            // Also when a bound is NaN, which stands for a value that is not there.
            let is_near = entry.most >= from && entry.least <= to;
            if !is_near {
                continue;
            }
            let all = if len == BLOCK { !0u128 } else { (1 << len) - 1 };
            let bits = if entry.least >= from && entry.most <= to {
                all
            } else if entry.bits == RAW {
                let mut is_in = [0; BLOCK];
                for (is_in, value) in is_in.iter_mut().zip(self.data[entry.at..].as_chunks().0) {
                    let value = f64::from_le_bytes(*value);
                    *is_in = u8::from(from <= value) & u8::from(value <= to);
                }
                bits_of(&is_in) & all
            } else {
                let Range { start, end } = entry.distances(from, to);
                if start >= end {
                    continue;
                }
                let data = &self.data[entry.at..];
                BitPacker4x::new().decompress(data, &mut distances, entry.bits.min(NARROW));
                let last = end - 1 - start;
                let is_in = if entry.bits > NARROW {
                    let distances = widened(&distances, data, entry.bits);
                    distances.map(|d| u8::from(d.wrapping_sub(start) <= last))
                } else {
                    let (first, last) = (start as u32, last.min(u64::from(u32::MAX)) as u32);
                    distances.map(|d| u8::from(d.wrapping_sub(first) <= last))
                };
                bits_of(&is_in) & all
            };
            words[0] |= bits as u64;
            words[1] |= (bits >> 64) as u64;
        }
    }
}

/// One number that `BitPacker4x` packed, without the others of its block.
fn one_of(data: &[u8], bits: u8, slot: usize) -> u64 {
    let bits = usize::from(bits);
    // Four numbers are side by side, each in every fourth word.
    let (lane, first) = (slot % 4, slot / 4 * bits);
    let word = |word: usize| {
        let at = (word * 4 + lane) * 4;
        u64::from(u32::from_le_bytes(data[at..at + 4].try_into().unwrap()))
    };
    let (at, shift) = (first / 32, first % 32);
    let mut number = word(at) >> shift;
    if shift + bits > 32 {
        number |= word(at + 1) << (32 - shift);
    }
    number & ((1 << bits) - 1)
}

/// The distances of a block with more than `NARROW` bits, of which `low` has the lowest.
fn widened(low: &[u32; BLOCK], data: &[u8], bits: u8) -> [u64; BLOCK] {
    let mut high = [0; BLOCK];
    let data = &data[BLOCK / 8 * usize::from(NARROW)..];
    BitPacker4x::new().decompress(data, &mut high, bits - NARROW);
    let mut distances = [0; BLOCK];
    for ((to, &low), high) in distances.iter_mut().zip(low).zip(high) {
        *to = u64::from(high) << NARROW | u64::from(low);
    }
    distances
}

/// One bit for each byte, which is 0 or 1.
fn bits_of(bytes: &[u8; BLOCK]) -> u128 {
    let eights = bytes.as_chunks::<8>().0.iter().enumerate();
    eights.fold(0, |bits, (at, eight)| {
        // Moves the lowest bit of each byte into the highest byte.
        let byte = u64::from_le_bytes(*eight).wrapping_mul(0x0102_0408_1020_4080) >> 56;
        bits | u128::from(byte) << (at * 8)
    })
}

/// Reads single values of a column that are mostly close to each other.
pub(crate) struct Reader<'a> {
    column: Column<'a>,
    block: usize,
    values: [f64; BLOCK],
}

impl<'a> Reader<'a> {
    pub(crate) const fn new(column: Column<'a>) -> Self {
        Self { column, block: usize::MAX, values: [0.0; BLOCK] }
    }

    pub(crate) fn get(&mut self, at: usize) -> f64 {
        if at / BLOCK != self.block {
            self.block = at / BLOCK;
            self.column.read_block(self.block, &mut self.values);
        }
        self.values[at % BLOCK]
    }
}

#[cfg(test)]
mod tests {
    use super::{pack, Column, BLOCK, ENTRY};

    fn numbers(seed: u64) -> impl FnMut(u64) -> u64 {
        let mut state = seed;
        move |below| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (state >> 33) % below
        }
    }

    /// Makes a value from a source of random numbers below a limit.
    type Value = Box<dyn FnMut(&mut dyn FnMut(u64) -> u64) -> f64>;

    /// Values as programs have them: prices, dates, measures, and what no packing fits.
    fn kinds() -> Vec<(&'static str, Vec<f64>)> {
        let mut below = numbers(7);
        let mut some = |name, mut value: Value| {
            (name, (0..1000).map(|_| value(&mut below)).collect::<Vec<f64>>())
        };
        vec![
            some("prices", Box::new(|n| n(1_000_000) as f64 / 100.0)),
            some("negative", Box::new(|n| n(2000) as f64 / 10.0 - 100.0)),
            some("dates", Box::new(|n| 1_600_000_000.0 + n(200_000_000) as f64)),
            some("milliseconds", Box::new(|n| 1.6e12 + n(1 << 31) as f64 * 100.0)),
            some("yes or no", Box::new(|n| n(2) as f64)),
            some("one value", Box::new(|_| 0.1)),
            some("thirds", Box::new(|n| n(1000) as f64 / 3.0)),
            some("huge", Box::new(|n| n(1000) as f64 * 1e300)),
            some("tiny", Box::new(|n| n(1000) as f64 * f64::MIN_POSITIVE)),
            some("one odd", Box::new(|n| if n(200) == 0 { 1.0 / 3.0 } else { n(50) as f64 })),
            some("moments", Box::new(|n| (1_600_000_000_000 + n(1 << 33) * 23) as f64 / 1000.0)),
            some(
                "far apart",
                Box::new(|n| (n(1 << 26) << 26 | n(1 << 26)) as f64 * (1.0 - 2.0 * n(2) as f64)),
            ),
            some("too far apart", Box::new(|n| (n(1 << 27) << 26 | n(1 << 26)) as f64 - 4.6e15)),
            some("whole and large", Box::new(|n| 9_007_199_254_740_991.0 - n(1 << 31) as f64)),
        ]
    }

    #[test]
    fn values_come_back_as_they_were() {
        for (name, values) in kinds() {
            for len in [0, 1, 127, 128, 129, 1000] {
                let bytes = pack(&values[..len]).unwrap();
                let column = Column::open(&bytes).unwrap();
                assert_eq!(column.len(), len);
                let mut read = Vec::new();
                for block in 0..column.block_count() {
                    let mut out = [0.0; BLOCK];
                    let count = column.read_block(block, &mut out);
                    let (least, most) = column.bounds(block);
                    assert!(out[..count].iter().all(|v| (least..=most).contains(v)));
                    read.extend_from_slice(&out[..count]);
                }
                let same = |a: f64, b: f64| assert_eq!(a.to_bits(), b.to_bits(), "{name}");
                assert_eq!(read.len(), len);
                for (at, &value) in values[..len].iter().enumerate() {
                    same(read[at], value);
                    same(column.get(at), value);
                }
            }
        }
    }

    #[test]
    fn a_range_finds_what_a_plain_comparison_finds() {
        let mut below = numbers(3);
        for (name, values) in kinds() {
            let bytes = pack(&values).unwrap();
            let column = Column::open(&bytes).unwrap();
            for round in 0..300 {
                let mut bound = || {
                    let value = values[below(1000) as usize];
                    // At a value, just beside it, or between two.
                    match below(5) {
                        0 => value.next_up(),
                        1 => value.next_down(),
                        2 => value + 0.005,
                        _ => value,
                    }
                };
                let (from, to) = match round {
                    0 => (f64::NEG_INFINITY, f64::INFINITY),
                    1 => (f64::INFINITY, f64::NEG_INFINITY),
                    2 => (f64::NAN, f64::NAN),
                    _ => (bound(), bound()),
                };
                let mut found = vec![0; column.block_count() * 2];
                column.find_range(from, to, 0..column.block_count(), &mut found);
                for (at, &value) in values.iter().enumerate() {
                    let is_found = found[at / 64] >> (at % 64) & 1 == 1;
                    assert_eq!(
                        is_found,
                        from <= value && value <= to,
                        "{name} {from} {to} {value}"
                    );
                }
            }
        }
    }

    /// Every pair of `bounds` finds in a block what a plain comparison finds.
    fn assert_ranges(values: &[f64], bounds: &[f64]) {
        let bytes = pack(values).unwrap();
        let column = Column::open(&bytes).unwrap();
        for &from in bounds {
            for &to in bounds {
                let mut found = [0; 2];
                column.find_range(from, to, 0..1, &mut found);
                let found = u128::from(found[0]) | u128::from(found[1]) << 64;
                for (at, &value) in values.iter().enumerate() {
                    let is_found = found >> at & 1 == 1;
                    assert_eq!(is_found, from <= value && value <= to, "{from} {to}: {value}");
                }
            }
        }
    }

    /// Bounds at each value and just beside it, and those that no value reaches.
    fn bounds_of(values: &[f64]) -> Vec<f64> {
        let near = |&value: &f64| [value.next_down(), value, value.next_up()];
        let mut bounds: Vec<f64> = values.iter().flat_map(near).collect();
        bounds.extend([f64::NEG_INFINITY, f64::MIN, -0.0, 0.0, f64::MAX, f64::INFINITY, f64::NAN]);
        bounds
    }

    /// Every width that packed distances can have, with the first and last distances and one between.
    #[test]
    fn ranges_are_right_for_every_width_of_a_block() {
        for bits in 0..=53u32 {
            let largest = (1u64 << bits) - 1;
            for least in [0.0, 1.0, -7.0, -1_000_003.0] {
                for tens in [1.0, 100.0] {
                    let distances = [0, 1, 2, largest / 2, largest.saturating_sub(1), largest];
                    let mut values: Vec<f64> = distances
                        .iter()
                        .filter(|&&distance| distance <= largest)
                        .map(|&distance| (least + distance as f64) / tens)
                        .collect();
                    values.dedup();
                    assert_ranges(&values, &bounds_of(&values));
                    // The same in a full block, whose places after the last value are not empty.
                    let full: Vec<f64> = values.iter().copied().cycle().take(BLOCK).collect();
                    assert_ranges(&full, &bounds_of(&values));
                }
            }
        }
    }

    /// Every value and every range of blocks that need up to five bits.
    #[test]
    fn ranges_are_right_for_every_value_of_small_widths() {
        for bits in 0..=5 {
            for least in [-3.0, 0.0] {
                let values: Vec<f64> = (0..1 << bits).map(|n| least + f64::from(n)).collect();
                assert_ranges(&values, &bounds_of(&values));
            }
        }
    }

    /// Those that cannot be packed.
    #[test]
    fn ranges_are_right_for_numbers_as_they_are() {
        let values = [f64::MIN, -1e300, -f64::MIN_POSITIVE, 0.0, 5e-324, 1.0 / 3.0, 1e16, f64::MAX];
        assert_ranges(&values, &bounds_of(&values));
        assert_ranges(&values[3..4], &bounds_of(&values));
    }

    #[test]
    fn usual_values_take_few_bytes() {
        let size = |wanted: &str| {
            let (_, values) = kinds().into_iter().find(|(name, _)| *name == wanted).unwrap();
            (pack(&values).unwrap().len() - 4 - values.len().div_ceil(BLOCK) * ENTRY) as f64
                / 1000.0
        };
        assert!(size("prices") < 2.6 && size("dates") < 3.7 && size("yes or no") < 0.2);
        assert!(size("moments") < 5.0);
        assert!(size("one value") == 0.0 && size("thirds") <= 8.1);
    }

    #[test]
    fn malformed_column_metadata_is_rejected() {
        // Out-of-range least/most that would overflow u64 distance arithmetic must not open.
        let mut raw = Vec::new();
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&(-2e19_f64).to_le_bytes());
        raw.extend_from_slice(&100.0_f64.to_le_bytes());
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(&[0u8, 0u8]);
        assert!(Column::open_checked(&raw).is_none());
    }
}
