//! Reads sets of documents from the bytes that `roaring` writes, without making a set of them in memory.
//!
//! The format is public and fixed (<https://github.com/RoaringBitmap/RoaringFormatSpec>). A set has a part for
//! each 65,536 documents: a sorted list of them, a bit for each, or runs.

use roaring::RoaringBitmap;

const WITH_RUNS: u32 = 12_347;
const LIST_UP_TO: usize = 4096;

/// The documents of one part, without their upper 16 bits.
enum Docs<'a> {
    /// Two bytes for each.
    List(&'a [u8]),
    /// 8,192 bytes, one bit for each.
    Bits(&'a [u8]),
    /// The first and how many follow it, two bytes each.
    Runs(&'a [u8]),
}

fn short(bytes: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}

/// Calls `each` with the place of a part, how many documents it has, and them. The bytes are ones that
/// were written, so the only care is not to read past their end: `None` then.
fn for_each_part<'a>(bytes: &'a [u8], mut each: impl FnMut(usize, usize, Docs<'a>)) -> Option<()> {
    let cookie = u32::from_le_bytes(*bytes.first_chunk()?);
    let has_runs = cookie & 0xffff == WITH_RUNS;
    let (count, mut at) = if has_runs {
        ((cookie >> 16) as usize + 1, 4)
    } else {
        (u32::from_le_bytes(*bytes.get(4..)?.first_chunk()?) as usize, 8)
    };
    let is_run = bytes.get(at..at + if has_runs { count.div_ceil(8) } else { 0 })?;
    at += is_run.len();
    let heads = bytes.get(at..at + count * 4)?;
    at += heads.len();
    // Where each part is. They follow each other, so it is not needed.
    if !has_runs || count >= 4 {
        at += count * 4;
    }
    for part in 0..count {
        let (key, len) = (short(heads, part * 4), short(heads, part * 4 + 2) + 1);
        let runs = is_run.get(part / 8).is_some_and(|bits| bits >> (part % 8) & 1 == 1);
        let (skip, size) = if runs {
            (2, bytes.get(at..at + 2).map(|b| short(b, 0))? * 4)
        } else if len <= LIST_UP_TO {
            (0, len * 2)
        } else {
            (0, 8192)
        };
        let docs = bytes.get(at + skip..at + skip + size)?;
        at += skip + size;
        each(
            key,
            len,
            match (runs, len <= LIST_UP_TO) {
                (true, _) => Docs::Runs(docs),
                (false, true) => Docs::List(docs),
                (false, false) => Docs::Bits(docs),
            },
        );
    }
    Some(())
}

/// How many documents a stored set has.
pub(super) fn len(bytes: &[u8]) -> u64 {
    let mut sum = 0;
    let _ = for_each_part(bytes, |_, len, _| sum += len as u64);
    sum
}

/// The bits from `first` up to and including `last` of a word that begins at `start`.
fn bits_between(start: usize, first: usize, last: usize) -> u64 {
    let from = first.saturating_sub(start);
    let to = (last - start).min(63);
    u64::MAX << from & u64::MAX >> (63 - to)
}

/// A set with one bit for each document of a segment, in words.
pub(crate) struct Words {
    bits: Vec<u64>,
    /// Whether each part of 65,536 has any.
    has_any: Vec<bool>,
}

impl Words {
    pub(crate) fn of(docs: &RoaringBitmap, count: u32) -> Self {
        let mut words = vec![0; (count as usize).div_ceil(64)];
        let mut has_any = vec![false; (count as usize).div_ceil(1 << 16)];
        let mut bytes = Vec::with_capacity(docs.serialized_size());
        // Writing to memory cannot fail.
        let _ = docs.serialize_into(&mut bytes);
        let _ = for_each_part(&bytes, |key, _, docs| {
            let base = key << 10;
            has_any[key] = true;
            match docs {
                Docs::List(list) => {
                    for doc in list.as_chunks::<2>().0 {
                        let doc = usize::from(u16::from_le_bytes(*doc));
                        words[base + doc / 64] |= 1 << (doc % 64);
                    }
                }
                Docs::Bits(bits) => {
                    for (word, bits) in words[base..].iter_mut().zip(bits.as_chunks::<8>().0) {
                        *word = u64::from_le_bytes(*bits);
                    }
                }
                Docs::Runs(runs) => for_each_word(runs, |at, bits| words[base + at] |= bits),
            }
        });
        Self { bits: words, has_any }
    }

    /// How many documents of a stored set are in this one.
    pub(super) fn count_in(&self, bytes: &[u8]) -> u64 {
        let mut sum = 0u64;
        let _ = for_each_part(bytes, |key, _, docs| {
            if self.has_any.get(key) != Some(&true) {
                return;
            }
            let words = &self.bits[key << 10..];
            sum += match docs {
                Docs::List(list) => {
                    let is_in = |doc: &[u8; 2]| {
                        let doc = usize::from(u16::from_le_bytes(*doc));
                        words[doc / 64] >> (doc % 64) & 1
                    };
                    list.as_chunks::<2>().0.iter().map(is_in).sum()
                }
                Docs::Bits(bits) => {
                    let both = |(word, bits): (&u64, &[u8; 8])| word & u64::from_le_bytes(*bits);
                    let pairs = words.iter().zip(bits.as_chunks::<8>().0);
                    pairs.map(|pair| u64::from(both(pair).count_ones())).sum()
                }
                Docs::Runs(runs) => {
                    let mut sum = 0;
                    for_each_word(runs, |at, bits| {
                        sum += u64::from((words[at] & bits).count_ones());
                    });
                    sum
                }
            };
        });
        sum
    }

    /// The bits of the documents in one block of a column.
    pub(super) fn block(&self, block: usize) -> u128 {
        let word = |at: usize| u128::from(self.bits.get(at).copied().unwrap_or(0));
        word(block * 2) | word(block * 2 + 1) << 64
    }
}

fn for_each_word(runs: &[u8], mut each: impl FnMut(usize, u64)) {
    for run in runs.as_chunks::<4>().0 {
        let first = short(run, 0);
        let last = first + short(run, 2);
        for word in first / 64..=last / 64 {
            each(word, bits_between(word * 64, first, last));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_sets_are_read_as_roaring_reads_them() {
        let docs = 200_000u32;
        let mut state = 5u64;
        let mut below = |n: u32| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (state >> 33) as u32 % n
        };
        let mut sets =
            vec![RoaringBitmap::new(), RoaringBitmap::from([0, 65_535, 65_536, 199_999])];
        for one_in in [2, 3, 20, 5_000] {
            sets.push((0..docs).filter(|_| below(one_in) == 0).collect());
        }
        // Runs of all lengths, in few parts and in many.
        for (first, len, step) in
            [(0, docs, docs), (63, 2, 64), (100, 70_000, 90_000), (7, 500, 900)]
        {
            let mut set = RoaringBitmap::new();
            for start in (first..docs).step_by(step as usize) {
                set.insert_range(start..(start + len).min(docs));
            }
            sets.push(set);
        }
        for optimized in [false, true] {
            let store = |set: &RoaringBitmap| {
                let mut set = set.clone();
                if optimized {
                    set.optimize();
                }
                let mut bytes = Vec::new();
                set.serialize_into(&mut bytes).unwrap();
                bytes
            };
            for a in &sets {
                let words = Words::of(a, docs);
                let found = (0..docs).filter(|&d| words.bits[d as usize / 64] >> (d % 64) & 1 == 1);
                assert!(found.eq(a.iter()));
                assert_eq!(len(&store(a)), a.len());
                for b in &sets {
                    assert_eq!(words.count_in(&store(b)), a.intersection_len(b));
                }
            }
            let whole = store(&sets[4]);
            assert_eq!(
                len(&whole[..whole.len() / 2]).min(docs.into()),
                len(&whole[..whole.len() / 2])
            );
        }
    }
}
