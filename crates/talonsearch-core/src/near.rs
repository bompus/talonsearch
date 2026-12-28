//! The words of a segment that are at most two typing mistakes away from a word.
//!
//! The words are in order, so a word mostly begins like the one before it. `Near` remembers for each
//! byte that it read how far each number of mistakes gets, and reads only what differs. When a
//! beginning has too many mistakes, all blocks of words that begin so are skipped.

use crate::analyzer::byte_edits_bounded;
use crate::clock::Ticks;
use crate::infix::{InfixDict, Spelling};
use std::ops::Range;

/// A word that is looked for has a bit for each of its lengths, from 0 up to this one.
const LONGEST: usize = 63;

/// Bit `n` of number `mistakes` says whether the first `n` bytes of the word that is looked for can
/// become what was read with so many mistakes or fewer.
type Reached = [u64; 3];

/// How near the beginning of a word is, for up to two mistakes.
struct Near {
    /// Bit `n` says whether byte `n - 1` of the word that is looked for is this one.
    places: [u64; 256],
    len: usize,
    read: [u8; LONGEST + 1],
    /// What was reached after each number of bytes of `read`.
    reached: [Reached; LONGEST + 2],
    /// How many bytes were read, up to the first one that is a mistake too many.
    known: usize,
}

impl Near {
    #[inline]
    fn new(word: &[u8]) -> Self {
        // Filled in place: what is copied into it afterwards is noticed in a short search.
        let mut near = Self {
            places: [0; 256],
            len: word.len(),
            read: [0; LONGEST + 1],
            reached: [[0; 3]; LONGEST + 2],
            known: 0,
        };
        for (n, &byte) in word.iter().enumerate() {
            near.places[usize::from(byte)] |= 2 << n;
        }
        near.reached[0] = [1, 3, 7].map(|bits| bits & all_lengths(word.len()));
        near
    }

    /// Forgets what was read after the first `shared` bytes.
    fn keep(&mut self, shared: usize) {
        self.known = self.known.min(shared);
    }

    /// Whether the bytes that were read have too many mistakes, whatever follows them.
    fn is_too_far(&self) -> bool {
        self.reached[self.known][2] == 0
    }

    /// Reads the rest of `text`, whose first `known` bytes were read already, and says whether a
    /// word that begins so can be near enough.
    fn read(&mut self, text: &[u8]) -> bool {
        while !self.is_too_far() {
            let Some(&byte) = text.get(self.known) else {
                return true;
            };
            self.step(byte);
        }
        false
    }

    #[inline]
    fn step(&mut self, byte: u8) {
        let at = self.known;
        let same = self.places[usize::from(byte)];
        // The two bytes in the other order.
        let (swapped, before) = if at == 0 {
            (0, [0; 3])
        } else {
            let last = self.places[usize::from(self.read[at - 1])];
            (last & (same << 1), self.reached[at - 1])
        };
        let last = self.reached[at];
        let mut now = [(last[0] << 1) & same, 0, 0];
        for n in 1..3 {
            now[n] = ((last[n] << 1) & same)
                | last[n - 1]
                | (last[n - 1] << 1)
                | (now[n - 1] << 1)
                | ((before[n - 1] << 2) & swapped);
        }
        self.read[at] = byte;
        self.reached[at + 1] = now.map(|bits| bits & all_lengths(self.len));
        self.known = at + 1;
    }

    /// Whether what was read is near enough as a whole word.
    fn is_near(&self) -> bool {
        self.reached[self.known][2] >> self.len & 1 == 1
    }
}

/// The bits from 0 up to and including `len`.
const fn all_lengths(len: usize) -> u64 {
    u64::MAX >> (LONGEST - len)
}

/// Whether a word that begins with `start` can be at most one mistake from `word`.
fn begins_near(start: &[u8], word: &[u8]) -> bool {
    let same = start.iter().zip(word).take_while(|(a, b)| a == b).count();
    let (start, word) = (&start[same..], &word[same..]);
    let fits = |a: usize, b: usize| {
        let (Some(start), Some(word)) = (start.get(a..), word.get(b..)) else {
            return false;
        };
        start.iter().zip(word).all(|(a, b)| a == b)
    };
    let swapped = || start[0] == word[1] && start[1] == word[0] && fits(2, 2);
    start.len() < 2 || word.len() < 2 || fits(1, 1) || fits(1, 0) || fits(0, 1) || swapped()
}

impl InfixDict {
    /// Calls `each` for the words in `blocks` that are at most `most` mistakes from `word`, in order:
    /// a byte too many, missing or changed, or two in the wrong order.
    pub(crate) fn for_each_near(
        &self,
        blocks: Range<usize>,
        word: &[u8],
        most: u8,
        ticks: &Ticks<'_>,
        each: &mut dyn FnMut(&[u8], Spelling),
    ) {
        let most = most.min(2);
        let edits = usize::from(most);
        let lengths = word.len().saturating_sub(edits)..word.len() + edits + 1;
        let compare = |block: usize, each: &mut dyn FnMut(&[u8], Spelling)| {
            ticks.tick(3);
            self.for_each_in_block(block, lengths.clone(), |other, spelling| {
                if byte_edits_bounded(word, other, most).is_some() {
                    each(other, spelling);
                }
            });
        };
        let has_length = |block: usize| self.has_length(block, lengths.start, lengths.end - 1);
        // A single mistake is seen sooner in the whole word.
        if most < 2 || word.len() + edits > LONGEST {
            for block in blocks {
                ticks.tick(1);
                let (start, len) = self.common_start(block);
                if has_length(block) && (most > 1 || begins_near(&start[..len], word)) {
                    compare(block, each);
                }
            }
            return;
        }
        let mut near = Near::new(word);
        let mut block = blocks.start;
        while block < blocks.end {
            ticks.tick(1);
            let (start, len) = self.common_start(block);
            let start = &start[..len];
            let read = &near.read[..near.known];
            near.keep(read.iter().zip(start).take_while(|(a, b)| a == b).count());
            if !near.read(start) {
                block = self.last_with_start(block, near.known);
                continue;
            }
            if has_length(block) {
                ticks.tick(3);
                self.for_each_shared(block, |other, spelling, shared| {
                    near.keep(shared.max(len));
                    if lengths.contains(&other.len()) && near.read(other) && near.is_near() {
                        each(other, spelling);
                    }
                });
            }
            block += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::analyzer::byte_edits_bounded;
    use crate::clock::{Clock, Ticks};
    use crate::infix::tests::{open, words};
    use crate::infix::Spelling;
    use crate::schema::StemmerMode;
    use crate::{DocInput, IndexSchema, QueryKind, SearchRequest, TalonEngine};
    use std::collections::BTreeSet;

    #[test]
    fn the_near_words_are_those_with_few_enough_mistakes() {
        let mut all = words(6000, 7);
        // Words that begin alike over many blocks, and words around the longest with a bit for each length.
        for n in 0..3000 {
            let word = format!("begin{:05}", n * 7);
            all.insert(word.into_bytes(), Spelling::new(n, false));
            let word = "longest".repeat(9) + &"x".repeat(n as usize % 8) + &(n % 5).to_string();
            all.insert(word.into_bytes()[n as usize % 6..].to_vec(), Spelling::new(n, true));
        }
        let infix = open(&all, "near_words");
        let clock = Clock::new(Some(0), None);
        let ticks = Ticks::new(&clock);
        let mut looked_for: Vec<_> = all.keys().step_by(53).cloned().collect();
        looked_for.extend(all.keys().filter(|word| (58..70).contains(&word.len())).cloned());
        looked_for.extend(["", "b", "eb", "beign05005", "begni0500", "xxbegin14"].map(Vec::from));
        for word in looked_for {
            for most in [1, 2] {
                let mut found = Vec::new();
                infix.for_each_near(
                    0..infix.block_count(),
                    &word,
                    most,
                    &ticks,
                    &mut |near, spelling| {
                        found.push((near.to_vec(), spelling));
                    },
                );
                let is_near = |other: &[u8]| byte_edits_bounded(&word, other, most).is_some();
                let want = all.iter().filter(|(other, _)| is_near(other));
                assert!(found.iter().map(|(w, s)| (w, s)).eq(want), "{word:?} {most}");
            }
        }
    }

    #[test]
    fn a_mistake_is_found_wherever_it_is() {
        let dir = std::env::temp_dir().join(format!("talon_near_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema = IndexSchema { language: StemmerMode::None, ..IndexSchema::default() };
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        let mut all = BTreeSet::new();
        for word in ["cat", "lamp", "horse", "castle", "kitchen", "mountain", "chocolate", "жираф"]
        {
            let letters: Vec<char> = word.chars().collect();
            for at in 0..=letters.len() {
                let (start, end) = letters.split_at(at);
                let with = |new: &[char], end: &[char]| [start, new, end].concat().iter().collect();
                all.insert(with(&['x'], end));
                if let [first, rest @ ..] = end {
                    all.extend([with(&[], rest), with(&['x'], rest)]);
                    if let [second, rest @ ..] = rest {
                        all.insert(with(&[*second, *first], rest));
                    }
                }
            }
        }
        let all: Vec<String> = all.into_iter().collect();
        let docs = all.iter().zip(1..).map(|(word, id)| DocInput {
            id,
            body: word.clone(),
            ..DocInput::default()
        });
        engine.upsert_batch_live(docs.collect()).unwrap();
        engine.flush_l0(2).unwrap();
        for word in &all {
            for max_dist in [1, 2] {
                let query = QueryKind::Fuzzy {
                    term: word.clone(),
                    max_dist,
                    field_mask: crate::FieldMask::All,
                    highlight: false,
                };
                let req = SearchRequest { query, limit: 1000, ..SearchRequest::default() };
                let hits = engine.search(&req).unwrap().hits;
                let found: BTreeSet<u64> = hits.iter().map(|hit| hit.id).collect();
                let is_near = |other: &String| {
                    byte_edits_bounded(word.as_bytes(), other.as_bytes(), max_dist).is_some()
                };
                let want = all.iter().zip(1..).filter(|(other, _)| is_near(other));
                assert_eq!(found, want.map(|(_, id)| id).collect(), "{word} {max_dist}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
