//! One number for each document, packed: the values of an own field.
//!
//! The values are in blocks of 128. A block keeps its least and largest value, so that a filter or a
//! search for the smallest passes over most blocks, and the rest as distances from the least in as few
//! bits as the largest of them needs. Decimals such as prices become whole numbers first.

use bitpacking::{BitPacker, BitPacker4x};
use std::io;
use std::ops::Range;

const BLOCK: usize = BitPacker4x::BLOCK_LEN;
/// The bytes of a block's entry in the table: the least and the largest value, where its bytes are, how
/// many bits a distance has, and how many decimals the values have.
const ENTRY: usize = 8 + 8 + 4 + 1 + 1;
/// More decimals than this, or whole numbers from 2^53 on, are kept as they are.
const MOST_DECIMALS: u8 = 6;
/// Stands for the bits of a block whose values are not packed.
const RAW: u8 = 64;
/// Largest whole number up to which every one has an `f64` of its own.
const WHOLE: f64 = 9_007_199_254_740_992.0;

const fn tens(decimals: u8) -> f64 {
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
    fn value(&self, distance: u32) -> f64 {
        // Both were whole numbers that `scaled` took.
        let least = (self.least * tens(self.decimals)).round();
        (least + f64::from(distance)) / tens(self.decimals)
    }

    /// The distances of the values from `from` up to and including `to`. For a packed block that has
    /// some of them.
    fn distances(&self, from: f64, to: f64) -> Range<u64> {
        let least = (self.least * tens(self.decimals)).round();
        let near = |bound: f64| {
            ((bound.clamp(self.least, self.most)) * tens(self.decimals)).round() - least
        };
        let (mut start, mut end) = (near(from).max(0.0) as u64, near(to).max(0.0) as u64);
        // Rounding can be one off on each side.
        start = start.saturating_sub(1);
        while self.value(start as u32) < from {
            start += 1;
        }
        end += 1;
        while end > 0 && self.value(end as u32) > to {
            end -= 1;
        }
        start..(end + 1).max(start)
    }
}

/// Packs the values of all documents, in order. None is NaN, and -0 is 0.
pub(crate) fn pack(values: &[f64]) -> Vec<u8> {
    let packer = BitPacker4x::new();
    let blocks = values.len().div_ceil(BLOCK);
    let mut out = Vec::with_capacity(4 + blocks * ENTRY + values.len() * 2);
    out.extend_from_slice(&(values.len() as u32).to_le_bytes());
    let mut data = Vec::new();
    for block in values.chunks(BLOCK) {
        let least = block.iter().copied().fold(f64::INFINITY, f64::min);
        let most = block.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let distances = |decimals: u8| -> Option<[u32; BLOCK]> {
            let least = scaled(least, decimals)?;
            let mut distances = [0; BLOCK];
            for (to, &value) in distances.iter_mut().zip(block) {
                *to = u32::try_from(scaled(value, decimals)? - least).ok()?;
            }
            Some(distances)
        };
        let packed =
            (0..=MOST_DECIMALS).find_map(|decimals| Some((decimals, distances(decimals)?)));
        let at = data.len() as u32;
        let (bits, decimals) = if let Some((decimals, distances)) = packed {
            let bits = packer.num_bits(&distances);
            data.resize(data.len() + BLOCK / 8 * usize::from(bits), 0);
            packer.compress(&distances, &mut data[at as usize..], bits);
            (bits, decimals)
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
    out
}

/// The packed values, in memory or in a mapped file.
#[derive(Clone, Copy)]
pub(crate) struct Column<'a> {
    len: usize,
    entries: &'a [u8],
    data: &'a [u8],
}

fn damaged() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "the values of a field are damaged")
}

impl<'a> Column<'a> {
    pub(crate) fn open(bytes: &'a [u8]) -> io::Result<Self> {
        let (len, rest) = bytes.split_first_chunk().ok_or_else(damaged)?;
        let len = u32::from_le_bytes(*len) as usize;
        let (entries, data) =
            rest.split_at_checked(len.div_ceil(BLOCK) * ENTRY).ok_or_else(damaged)?;
        let column = Self { len, entries, data };
        // So that no search reads past the end.
        let mut end = 0;
        for block in 0..column.block_count() {
            let entry = column.entry(block);
            let bytes = match entry.bits {
                0..=32 => BLOCK / 8 * usize::from(entry.bits),
                RAW => 8 * column.block_len(block),
                _ => return Err(damaged()),
            };
            if entry.at != end || entry.decimals > MOST_DECIMALS {
                return Err(damaged());
            }
            end += bytes;
        }
        if end == data.len() {
            Ok(column)
        } else {
            Err(damaged())
        }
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
            let mut distances = [0; BLOCK];
            BitPacker4x::new().decompress(data, &mut distances, entry.bits);
            let (least, tens) =
                ((entry.least * tens(entry.decimals)).round(), tens(entry.decimals));
            for (to, distance) in out[..len].iter_mut().zip(distances) {
                *to = (least + f64::from(distance)) / tens;
            }
        }
        len
    }

    /// One value, without its block.
    pub(crate) fn get(&self, at: usize) -> f64 {
        let (entry, slot) = (self.entry(at / BLOCK), at % BLOCK);
        let data = &self.data[entry.at..];
        if entry.bits == RAW {
            return f64::from_le_bytes(data[slot * 8..slot * 8 + 8].try_into().unwrap());
        }
        let bits = usize::from(entry.bits);
        if bits == 0 {
            return entry.least;
        }
        // `BitPacker4x` packs four values side by side, each into every fourth word.
        let (lane, first) = (slot % 4, slot / 4 * bits);
        let word = |word: usize| {
            let at = (word * 4 + lane) * 4;
            u64::from(u32::from_le_bytes(data[at..at + 4].try_into().unwrap()))
        };
        let (at, shift) = (first / 32, first % 32);
        let mut distance = word(at) >> shift;
        if shift + bits > 32 {
            distance |= word(at + 1) << (32 - shift);
        }
        entry.value((distance & ((1 << bits) - 1)) as u32)
    }

    /// For each value a bit that says whether it is from `from` up to and including `to`.
    pub(crate) fn in_range(&self, from: f64, to: f64) -> Vec<u64> {
        let mut found = vec![0; self.len.div_ceil(64)];
        let mut distances = [0; BLOCK];
        for block in 0..self.block_count() {
            let (entry, len) = (self.entry(block), self.block_len(block));
            if entry.most < from || entry.least > to {
                continue;
            }
            let all = if len == BLOCK { !0u128 } else { (1 << len) - 1 };
            let bits = if entry.least >= from && entry.most <= to {
                all
            } else if entry.bits == RAW {
                let values = self.data[entry.at..].as_chunks().0.iter().take(len);
                let is_in = |value: &[u8; 8]| (from..=to).contains(&f64::from_le_bytes(*value));
                values.enumerate().fold(0, |bits, (at, v)| bits | u128::from(is_in(v)) << at)
            } else {
                BitPacker4x::new().decompress(&self.data[entry.at..], &mut distances, entry.bits);
                let Range { start, end } = entry.distances(from, to);
                let is_in = |distance: u32| (start..end).contains(&u64::from(distance));
                let bits = distances.iter().enumerate();
                bits.fold(0, |bits, (at, &d)| bits | u128::from(is_in(d)) << at) & all
            };
            found[block * 2] = bits as u64;
            if let Some(high) = found.get_mut(block * 2 + 1) {
                *high = (bits >> 64) as u64;
            }
        }
        found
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
            some("whole and large", Box::new(|n| 9_007_199_254_740_991.0 - n(1 << 31) as f64)),
        ]
    }

    #[test]
    fn values_come_back_as_they_were() {
        for (name, values) in kinds() {
            for len in [0, 1, 127, 128, 129, 1000] {
                let bytes = pack(&values[..len]);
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
            let bytes = pack(&values);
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
                    _ => (bound(), bound()),
                };
                let found = column.in_range(from, to);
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

    #[test]
    fn usual_values_take_few_bytes() {
        let size = |wanted: &str| {
            let (_, values) = kinds().into_iter().find(|(name, _)| *name == wanted).unwrap();
            (pack(&values).len() - 4 - values.len().div_ceil(BLOCK) * ENTRY) as f64 / 1000.0
        };
        assert!(size("prices") < 2.6 && size("dates") < 3.7 && size("yes or no") < 0.2);
        assert!(size("one value") == 0.0 && size("thirds") <= 8.1);
    }

    #[test]
    fn damaged_bytes_are_refused_or_give_other_values() {
        let (_, values) = kinds().swap_remove(9);
        let right = pack(&values);
        for at in 0..right.len() {
            for bit in [1, 128] {
                let mut bytes = right.clone();
                bytes[at] ^= bit;
                if let Ok(column) = Column::open(&bytes) {
                    let _ = column.in_range(1.0, 7.0);
                    (0..column.len()).for_each(|at| _ = column.get(at));
                }
            }
        }
        for len in 0..right.len() {
            assert!(Column::open(&right[..len]).is_err());
        }
    }
}
