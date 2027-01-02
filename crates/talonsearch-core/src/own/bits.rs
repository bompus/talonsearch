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

/// Whether a stored set has a document.
pub(super) fn has(bytes: &[u8], doc: u32) -> bool {
    let (part, at) = ((doc >> 16) as usize, doc as usize & 0xffff);
    let mut has = false;
    let _ = for_each_part(bytes, |key, _, docs| {
        if key == part {
            has = match docs {
                Docs::List(list) => {
                    list.as_chunks::<2>().0.binary_search_by_key(&at, |doc| short(doc, 0)).is_ok()
                }
                Docs::Bits(bits) => bits[at / 8] >> (at % 8) & 1 == 1,
                Docs::Runs(runs) => {
                    let runs = runs.as_chunks::<4>().0;
                    let after = runs.partition_point(|run| short(run, 0) <= at);
                    after > 0 && at - short(&runs[after - 1], 0) <= short(&runs[after - 1], 2)
                }
            };
        }
    });
    has
}

/// The bits from `first` up to and including `last` of a word that begins at `start`.
fn bits_between(start: usize, first: usize, last: usize) -> u64 {
    let from = first.saturating_sub(start);
    let to = (last - start).min(63);
    u64::MAX << from & u64::MAX >> (63 - to)
}

/// A set with one bit for each document of a segment, in words.
pub(crate) struct Words {
    /// 1,024 words for each part of 65,536 documents that has some.
    bits: Vec<u64>,
    /// Which of these are of each part.
    places: Vec<Option<usize>>,
}

const PART_WORDS: usize = 1024;

impl Words {
    /// `count` is how many documents the segment has.
    pub(crate) fn of(docs: &RoaringBitmap, count: u32) -> Self {
        let mut words = Vec::new();
        let mut places = vec![None; (count as usize).div_ceil(1 << 16)];
        let mut bytes = Vec::with_capacity(docs.serialized_size());
        // Writing to memory cannot fail.
        let _ = docs.serialize_into(&mut bytes);
        let _ = for_each_part(&bytes, |key, _, docs| {
            let base = words.len();
            places[key] = Some(base / PART_WORDS);
            words.resize(base + PART_WORDS, 0);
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
        Self { bits: words, places }
    }

    /// The words of a part, unless it has no documents.
    fn part(&self, key: usize) -> Option<&[u64]> {
        let at = (*self.places.get(key)?)?;
        self.bits.get(at * PART_WORDS..(at + 1) * PART_WORDS)
    }

    #[inline]
    pub(crate) fn has(&self, doc: u32) -> bool {
        let at = doc as usize & 0xffff;
        self.part((doc >> 16) as usize).is_some_and(|words| words[at / 64] >> (at % 64) & 1 == 1)
    }

    /// How many documents of a stored set are in this one.
    pub(super) fn count_in(&self, bytes: &[u8]) -> u64 {
        let mut sum = 0u64;
        let _ = for_each_part(bytes, |key, _, docs| {
            let Some(words) = self.part(key) else { return };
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

    /// Calls `each` with the documents of a stored set that are in this one, in order.
    pub(super) fn each_in(&self, bytes: &[u8], mut each: impl FnMut(u32)) {
        let _ = for_each_part(bytes, |key, _, docs| {
            let Some(words) = self.part(key) else { return };
            let base = (key as u32) << 16;
            let mut add = |at: usize, mut both: u64| {
                while both != 0 {
                    each(base + at as u32 * 64 + both.trailing_zeros());
                    both &= both - 1;
                }
            };
            match docs {
                Docs::List(list) => {
                    for doc in list.as_chunks::<2>().0 {
                        let doc = usize::from(u16::from_le_bytes(*doc));
                        add(doc / 64, words[doc / 64] & 1 << (doc % 64));
                    }
                }
                Docs::Bits(bits) => {
                    for (at, (word, bits)) in words.iter().zip(bits.as_chunks::<8>().0).enumerate()
                    {
                        add(at, word & u64::from_le_bytes(*bits));
                    }
                }
                Docs::Runs(runs) => for_each_word(runs, |at, bits| add(at, words[at] & bits)),
            }
        });
    }

    /// The documents of a stored set that are in this one.
    pub(super) fn docs_in(&self, bytes: &[u8]) -> RoaringBitmap {
        let mut found = RoaringBitmap::new();
        let _ = for_each_part(bytes, |key, _, docs| {
            let Some(words) = self.part(key) else { return };
            let base = (key as u32) << 16;
            if let Docs::List(list) = docs {
                let docs = list.as_chunks::<2>().0.iter().map(|doc| u16::from_le_bytes(*doc));
                let is_in = |doc: &u16| words[usize::from(*doc) / 64] >> (doc % 64) & 1 == 1;
                // They come in order, after those of the parts before.
                let _ = found.append(docs.filter(is_in).map(|doc| base + u32::from(doc)));
                return;
            }
            // The documents found are often those of one customer, which are next to each other.
            let has_docs = |word: &u64| *word != 0;
            let first = words.iter().position(has_docs).unwrap_or(0);
            let last = words.iter().rposition(has_docs).unwrap_or(0);
            let mut both = vec![[0; 8]; last + 1 - first];
            match docs {
                Docs::List(_) => {}
                Docs::Bits(bits) => both.copy_from_slice(&bits.as_chunks().0[first..=last]),
                Docs::Runs(runs) => for_each_word(runs, |at, bits| {
                    if (first..=last).contains(&at) {
                        let word = &mut both[at - first];
                        *word = (u64::from_le_bytes(*word) | bits).to_le_bytes();
                    }
                }),
            }
            for (both, word) in both.iter_mut().zip(&words[first..]) {
                *both = (u64::from_le_bytes(*both) & word).to_le_bytes();
            }
            found |= RoaringBitmap::from_lsb0_bytes(base + first as u32 * 64, both.as_flattened());
        });
        found
    }

    /// The bits of the documents in one block of a column.
    pub(super) fn block(&self, block: usize) -> u128 {
        let of_part = PART_WORDS / 2;
        let Some(words) = self.part(block / of_part) else { return 0 };
        let at = block % of_part * 2;
        u128::from(words[at]) | u128::from(words[at + 1]) << 64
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
                let found =
                    (0..docs).filter(|&d| words.block(d as usize / 128) >> (d % 128) & 1 == 1);
                assert!(found.eq(a.iter()));
                assert_eq!(len(&store(a)), a.len());
                let stored = store(a);
                for doc in (0..docs).step_by(7).chain(a.iter().take(500)) {
                    assert_eq!([words.has(doc), has(&stored, doc)], [a.contains(doc); 2]);
                }
                for b in &sets {
                    assert_eq!(words.count_in(&store(b)), a.intersection_len(b));
                    assert_eq!(words.docs_in(&store(b)), a & b);
                    let mut each = Vec::new();
                    words.each_in(&store(b), |doc| each.push(doc));
                    assert!(each.into_iter().eq(a & b));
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
