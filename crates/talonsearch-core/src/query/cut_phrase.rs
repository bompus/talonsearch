//! Phrases whose first or last word can be cut: `"*foo bar*"`. An end that is cut stands for many words,
//! often thousands, so its documents are found first, and places are read only where every word of the
//! phrase can be. All of this goes over a stretch of documents at a time.

use super::combined::{List, Weigh, STRETCH};
use crate::codec::bm25f_score_from_qtf;
use crate::memtable::{
    bm25f_weighted_score, count_field_tfs, match_exact_phrase, match_phrase_with_slop,
};

const DOCS: usize = STRETCH as usize;
/// Places of words that a phrase keeps at once, with 16 bytes for each. More are only kept when one
/// document has more.
const MOST_PLACES: usize = if cfg!(test) { 64 } else { 1 << 18 };

/// A bit for each document of a stretch.
struct Docs(Vec<u64>);

impl Docs {
    fn has(&self, at: usize) -> bool {
        self.0[at / 64] >> (at % 64) & 1 != 0
    }

    fn first_from(&self, from: usize) -> Option<usize> {
        let mut mask = u64::MAX << (from % 64);
        for (i, word) in self.0.iter().enumerate().skip(from / 64) {
            if word & mask != 0 {
                return Some(i * 64 + (word & mask).trailing_zeros() as usize);
            }
            mask = u64::MAX;
        }
        None
    }

    /// Calls `each` with the documents of `list` that are here and among the numbers `from..to` of the
    /// stretch, and returns where it stopped.
    fn each_of<L: List>(
        &self,
        list: &mut L,
        start: u32,
        (from, to): (usize, usize),
        mut each: impl FnMut(&mut L, usize),
    ) -> u32 {
        let mut doc = list.seek(start + from as u32);
        while doc < start + to as u32 {
            let at = (doc - start) as usize;
            if self.has(at) {
                each(list, at);
                doc = list.next();
            } else {
                match self.first_from(at + 1) {
                    Some(next) => doc = list.seek(start + next as u32),
                    None => break,
                }
            }
        }
        doc
    }
}

/// One place of the phrase: its own word, or all words that a cut one stands for.
pub(super) struct Slot<'a, L> {
    /// Opens the list of a word from its start.
    pub(super) open: Box<dyn Fn(usize) -> L + 'a>,
    pub(super) words: usize,
    /// The highest score of any of them.
    pub(super) top: f32,
}

/// Where the words of one slot are in some of the documents that are left.
#[derive(Default)]
struct Places {
    /// The document, the place in it, and the score of the word there.
    found: Vec<(u16, u32, f32)>,
    /// For each document where its places end in `sorted`.
    ends: Vec<u32>,
    sorted: Vec<u32>,
    best: Vec<f32>,
}

impl Places {
    /// Puts what was found in the order of the documents and places.
    fn sort(&mut self, docs: usize) {
        self.ends.clear();
        self.ends.resize(docs + 1, 0);
        self.best.clear();
        self.best.resize(docs, 0.0);
        for &(at, _, score) in &self.found {
            self.ends[usize::from(at) + 1] += 1;
            let best = &mut self.best[usize::from(at)];
            *best = best.max(score);
        }
        for at in 0..docs {
            self.ends[at + 1] += self.ends[at];
        }
        self.sorted.clear();
        self.sorted.resize(self.found.len(), 0);
        // Each end is a start here, and moves to the end as places are put down.
        for &(at, place, _) in &self.found {
            let to = &mut self.ends[usize::from(at)];
            self.sorted[*to as usize] = place;
            *to += 1;
        }
        for at in 0..docs {
            let (start, end) = self.range(at);
            self.sorted[start..end].sort_unstable();
        }
        // After one very large document its room is given back.
        self.found.clear();
        self.found.shrink_to(MOST_PLACES);
        self.sorted.shrink_to(MOST_PLACES);
    }

    fn range(&self, at: usize) -> (usize, usize) {
        let start = if at == 0 { 0 } else { self.ends[at - 1] as usize };
        (start, self.ends[at] as usize)
    }

    fn of(&self, at: usize) -> &[u32] {
        let (start, end) = self.range(at);
        &self.sorted[start..end]
    }
}

pub(super) struct CutPhrase<'a, L> {
    slots: Vec<Slot<'a, L>>,
    /// For each slot and word a document that none of its documents from the last stretch on is before.
    next: Vec<Vec<u32>>,
    /// The slots with the fewest documents first, without those that have the word of another.
    order: Vec<usize>,
    /// For each slot itself, or the one with the same word that is read for both.
    same: Vec<usize>,
    slop: u32,
    /// The first document of the stretch, `u32::MAX` before the first.
    start: u32,
    /// No match is between the end of the stretch and this document.
    later: u32,
    seen: Docs,
    scores: Vec<f32>,
    places: Vec<Places>,
}

impl<'a, L: List> CutPhrase<'a, L> {
    pub(super) fn new(
        slots: Vec<Slot<'a, L>>,
        order: Vec<usize>,
        same: Vec<usize>,
        slop: u32,
    ) -> Self {
        Self {
            next: slots.iter().map(|s| vec![0; s.words]).collect(),
            places: slots.iter().map(|_| Places::default()).collect(),
            slots,
            order,
            same,
            slop,
            start: u32::MAX,
            later: 0,
            seen: Docs(vec![0; DOCS / 64]),
            scores: vec![0.0; DOCS],
        }
    }

    /// No document scores more than this.
    pub(super) fn top(&self) -> f64 {
        self.slots.iter().map(|s| f64::from(s.top)).sum::<f64>() * 2.5
    }

    /// No document before this one, from `from` on, matches.
    pub(super) fn next_doc(&self, from: u32) -> u32 {
        if self.start == u32::MAX || from < self.start || from >= self.start + STRETCH {
            return from.max(self.later);
        }
        let next = self.seen.first_from((from - self.start) as usize);
        next.map_or(self.later, |at| self.start + at as u32)
    }

    /// The score of a document in the stretch that was read last.
    pub(super) fn score(&self, doc: u32) -> Option<f32> {
        let at = (doc - self.start) as usize;
        self.seen.has(at).then(|| self.scores[at])
    }

    /// Reads the places of `used`, which are words of slots, in the documents `from..to` of the stretch.
    /// Says no when these have too many together.
    fn read_places(
        &mut self,
        used: &[(usize, usize)],
        (from, to): (usize, usize),
        weigh: Weigh,
        buffer: &mut Vec<u32>,
    ) -> bool {
        let mut left = if to - from > 1 { MOST_PLACES } else { usize::MAX };
        for &(slot, word) in used {
            let (mut list, found) = ((self.slots[slot].open)(word), &mut self.places[slot].found);
            let mut fits = true;
            self.seen.each_of(&mut list, self.start, (from, to), |list, at| {
                if !fits {
                    return;
                }
                list.places(buffer);
                fits = buffer.len() <= left;
                if !fits {
                    return;
                }
                left -= buffer.len();
                let score = match weigh.weights {
                    // Words outside the wanted fields count too.
                    Some(weights) => {
                        let (title, code, body) = count_field_tfs(buffer);
                        bm25f_weighted_score(list.idf(), title, code, body, weights)
                    }
                    None => bm25f_score_from_qtf(list.idf(), list.tf()),
                };
                let wanted = buffer.iter().filter(|&&place| weigh.has(place));
                found.extend(wanted.map(|&place| ((at - from) as u16, place, score)));
            });
            if !fits {
                self.places.iter_mut().for_each(|p| p.found.clear());
                return false;
            }
        }
        #[cfg(test)]
        if to - from > 1 {
            let kept = self.places.iter().map(|p| p.found.len()).sum();
            tests::MOST_KEPT.fetch_max(kept, std::sync::atomic::Ordering::Relaxed);
        }
        self.places.iter_mut().for_each(|p| p.sort(to - from));
        true
    }

    /// Finds all matches in the stretch that has `doc`.
    pub(super) fn read(&mut self, doc: u32, weigh: Weigh, buffer: &mut Vec<u32>) {
        let start = doc / STRETCH * STRETCH;
        if start == self.start {
            return;
        }
        self.start = start;
        self.seen.0.fill(u64::MAX);
        let mut used: Vec<(usize, usize)> = Vec::new();
        for &slot in &self.order {
            let mut here = Docs(vec![0; DOCS / 64]);
            for (word, next) in self.next[slot].iter_mut().enumerate() {
                if *next >= start + STRETCH {
                    continue;
                }
                let mut any = false;
                let mut list = (self.slots[slot].open)(word);
                let stopped = self.seen.each_of(&mut list, start, (0, DOCS), |_, at| {
                    any = true;
                    here.0[at / 64] |= 1 << (at % 64);
                });
                *next = (*next).max(stopped);
                if any {
                    used.push((slot, word));
                }
            }
            self.seen = here;
        }
        // A phrase needs a word in each slot, so the slot whose words come last decides.
        let first = |next: &Vec<u32>| next.iter().copied().min().unwrap_or(u32::MAX);
        let later = self.order.iter().map(|&slot| first(&self.next[slot])).max();
        let later = later.unwrap_or(u32::MAX);
        self.later = later.max(start + STRETCH);
        let (mut from, mut docs) = (0, DOCS);
        while let Some(first) = self.seen.first_from(from.min(DOCS - 1)).filter(|&at| at >= from) {
            let to = DOCS.min(first + docs);
            if self.read_places(&used, (first, to), weigh, buffer) {
                self.match_places((first, to));
                from = to;
                docs = DOCS.min(docs * 2);
            } else {
                docs = (to - first) / 2;
            }
        }
    }

    /// Leaves the documents `from..to` in which the words stand together, with their scores.
    fn match_places(&mut self, (from, to): (usize, usize)) {
        let mut slices: Vec<&[u32]> = Vec::with_capacity(self.same.len());
        let mut at = self.seen.first_from(from);
        while let Some(here) = at.filter(|&here| here < to) {
            at = if here + 1 < DOCS { self.seen.first_from(here + 1) } else { None };
            let mut score = 0.0f32;
            slices.clear();
            for &slot in &self.same {
                let places = &self.places[slot];
                score += places.best[here - from];
                slices.push(places.of(here - from));
            }
            let found = if slices.iter().any(|s| s.is_empty()) {
                None
            } else if self.slop == 0 {
                match_exact_phrase(&slices)
            } else {
                match_phrase_with_slop(&slices, self.slop)
            };
            match found {
                Some((in_title, _)) => {
                    self.scores[here] = if in_title { score * 2.5 } else { score };
                }
                None => self.seen.0[here / 64] &= !(1 << (here % 64)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::MOST_PLACES;
    use crate::{DocInput, IndexSchema, SearchRequest, TalonEngine};
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(super) static MOST_KEPT: AtomicUsize = AtomicUsize::new(0);

    /// All 256 words of the phrase are in each document, and 20 times.
    #[test]
    fn a_phrase_keeps_few_places_at_once() {
        let dir = std::env::temp_dir().join(format!("talon_places_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let doc = |id| {
            let mugs = "mug ".repeat(if id % 3 == 0 { 300 } else { 20 });
            DocInput { id, body: mugs, ..DocInput::default() }
        };
        engine.upsert_batch_live((1..=200).map(doc).collect()).unwrap();
        for _ in 0..2 {
            for (words, want) in [(256, 66), (18, 200)] {
                let text = format!("\"*ug {}mu*\"", "mug ".repeat(words - 2));
                let query = crate::parser::parse_query(&text, 10);
                let found =
                    engine.search(&SearchRequest { need_exact_total: true, ..query }).unwrap();
                assert_eq!(found.total_hits, want);
            }
            engine.flush_l0(1).unwrap();
        }
        assert!((1..=MOST_PLACES).contains(&MOST_KEPT.load(Ordering::Relaxed)));
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
