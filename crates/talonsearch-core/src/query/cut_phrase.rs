//! Phrases whose first or last word can be cut: `"*foo bar*"`. An end that is cut stands for many words,
//! often thousands, so its documents are found first, and places are read only where every word of the
//! phrase can be. All of this goes over a stretch of documents at a time.

use super::combined::{List, Weigh, STRETCH};
use crate::codec::bm25f_score_from_qtf;
use crate::memtable::{
    bm25f_weighted_score, count_field_tfs, match_exact_phrase, match_phrase_with_slop,
};

const DOCS: usize = STRETCH as usize;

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

    /// Calls `each` with the documents of `list` that are here, and returns where it stopped.
    fn each_of<L: List>(
        &self,
        list: &mut L,
        start: u32,
        mut each: impl FnMut(&mut L, usize),
    ) -> u32 {
        let mut doc = list.seek(start);
        while doc < start + STRETCH {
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

/// Where the words of one slot are in the documents that are left.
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
    fn sort(&mut self) {
        self.ends.clear();
        self.ends.resize(DOCS + 1, 0);
        self.best.clear();
        self.best.resize(DOCS, 0.0);
        for &(at, _, score) in &self.found {
            self.ends[usize::from(at) + 1] += 1;
            let best = &mut self.best[usize::from(at)];
            *best = best.max(score);
        }
        for at in 0..DOCS {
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
        self.found.clear();
    }

    fn of(&mut self, at: usize) -> &[u32] {
        let start = if at == 0 { 0 } else { self.ends[at - 1] as usize };
        let places = &mut self.sorted[start..self.ends[at] as usize];
        places.sort_unstable();
        places
    }
}

pub(super) struct CutPhrase<'a, L> {
    slots: Vec<Slot<'a, L>>,
    /// For each slot and word a document that none of its documents from the last stretch on is before.
    next: Vec<Vec<u32>>,
    /// The slots with the fewest documents first.
    order: Vec<usize>,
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
    pub(super) fn new(slots: Vec<Slot<'a, L>>, order: Vec<usize>, slop: u32) -> Self {
        Self {
            next: slots.iter().map(|s| vec![0; s.words]).collect(),
            places: slots.iter().map(|_| Places::default()).collect(),
            slots,
            order,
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
                let stopped = self.seen.each_of(&mut list, start, |_, at| {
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
        let later = self.next.iter().map(first).max().unwrap_or(u32::MAX);
        self.later = later.max(start + STRETCH);
        if self.seen.first_from(0).is_none() {
            return;
        }
        for (slot, word) in used {
            let (mut list, found) = ((self.slots[slot].open)(word), &mut self.places[slot].found);
            self.seen.each_of(&mut list, start, |list, at| {
                list.places(buffer);
                let score = match weigh.weights {
                    // Words outside the wanted fields count too.
                    Some(weights) => {
                        let (title, code, body) = count_field_tfs(buffer);
                        bm25f_weighted_score(list.idf(), title, code, body, weights)
                    }
                    None => bm25f_score_from_qtf(list.idf(), list.tf()),
                };
                let wanted = buffer.iter().filter(|&&place| weigh.has(place));
                found.extend(wanted.map(|&place| (at as u16, place, score)));
            });
        }
        self.places.iter_mut().for_each(Places::sort);
        let mut at = self.seen.first_from(0);
        while let Some(here) = at {
            at = self.seen.first_from(here + 1);
            let mut score = 0.0f32;
            let mut slices: Vec<&[u32]> = Vec::with_capacity(self.places.len());
            for places in &mut self.places {
                score += places.best[here];
                slices.push(places.of(here));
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
