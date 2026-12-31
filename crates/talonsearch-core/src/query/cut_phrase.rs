//! Phrases whose first or last word can be cut: `"*foo bar*"`. An end that is cut stands for many words,
//! often thousands, so its documents are found first, and places are read only where every word of the
//! phrase can be. All of this goes over a stretch of documents at a time.

use super::combined::{List, Weigh, STRETCH};
use super::PLACES_STEPS;
use crate::clock::Ticks;
use crate::codec::bm25f_score_from_qtf;
use crate::memtable::{bm25f_weighted_score, count_field_tfs, find_phrase};

const DOCS: usize = STRETCH as usize;
/// Places of words that a phrase keeps at once, with 16 bytes for each, and entries of the tables that
/// say where those of a document are. More are only kept when one document has more.
const MOST_PLACES: usize = if cfg!(test) { 64 } else { 1 << 18 };

/// A bit for each document of a stretch.
struct Docs(Vec<u64>);

impl Docs {
    fn has(&self, at: usize) -> bool {
        self.0[at / 64] >> (at % 64) & 1 != 0
    }

    /// Those of a document's word of bits that come before it.
    fn before(&self, at: usize) -> u32 {
        (self.0[at / 64] & ((1 << (at % 64)) - 1)).count_ones()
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
        ticks: &Ticks<'_>,
        mut each: impl FnMut(&mut L, usize) -> bool,
    ) -> u32 {
        let mut doc = list.seek(start + from as u32);
        while doc < start + to as u32 {
            ticks.tick(1);
            let at = (doc - start) as usize;
            if self.has(at) {
                if !each(list, at) {
                    break;
                }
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
    /// The number of the document among those that are read, the place in it, and the score of the word
    /// there.
    found: Vec<(u16, u32, f32)>,
    /// For each document where its places end in `sorted`.
    ends: Vec<u32>,
    sorted: Vec<u32>,
    best: Vec<f32>,
}

impl Places {
    /// Puts what was found in the order of the documents and places.
    fn sort(&mut self, docs: usize, several: bool, ticks: &Ticks<'_>) {
        self.ends.clear();
        self.ends.resize(docs + 1, 0);
        self.best.clear();
        self.best.resize(docs, 0.0);
        for some in self.found.chunks(MOST_PLACES) {
            ticks.tick_list(some.len() as u32);
            for &(at, _, score) in some {
                self.ends[usize::from(at) + 1] += 1;
                let best = &mut self.best[usize::from(at)];
                *best = best.max(score);
            }
        }
        for at in 0..docs {
            self.ends[at + 1] += self.ends[at];
        }
        self.sorted.clear();
        self.sorted.resize(self.found.len(), 0);
        // Each end is a start here, and moves to the end as places are put down.
        for some in self.found.chunks(MOST_PLACES) {
            ticks.tick_list(some.len() as u32);
            for &(at, place, _) in some {
                let to = &mut self.ends[usize::from(at)];
                self.sorted[*to as usize] = place;
                *to += 1;
            }
        }
        // One list already gives the places of a document in order.
        if several {
            for at in 0..docs {
                let (start, end) = self.range(at);
                ticks.sort(&mut self.sorted[start..end], u32::cmp);
            }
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
    cjk_cont: &'a [bool],
    /// The first document of the stretch, `u32::MAX` before the first.
    start: u32,
    /// No match is between the end of the stretch and this document.
    later: u32,
    seen: Docs,
    /// The documents that have a word for each slot, and how many of them come before each 64.
    asked: Docs,
    ranks: Vec<u32>,
    scores: Vec<f32>,
    places: Vec<Places>,
}

impl<'a, L: List> CutPhrase<'a, L> {
    pub(super) fn new(
        slots: Vec<Slot<'a, L>>,
        order: Vec<usize>,
        same: Vec<usize>,
        slop: u32,
        cjk_cont: &'a [bool],
    ) -> Self {
        Self {
            next: slots.iter().map(|s| vec![0; s.words]).collect(),
            places: slots.iter().map(|_| Places::default()).collect(),
            slots,
            order,
            same,
            slop,
            cjk_cont,
            start: u32::MAX,
            later: 0,
            seen: Docs(vec![0; DOCS / 64]),
            asked: Docs(Vec::new()),
            ranks: Vec::new(),
            scores: Vec::new(),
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

    /// How many documents of `asked` come before this one.
    fn rank(&self, at: usize) -> usize {
        (self.ranks[at / 64] + self.asked.before(at)) as usize
    }

    /// The end of the range from `from` on that has this many documents of `asked`, or all that are left.
    fn end_of(&self, from: usize, docs: usize) -> usize {
        let upto = self.rank(from) + docs;
        let mut end = 64 * (self.ranks.partition_point(|&n| n as usize <= upto) - 1);
        while end < DOCS && (self.rank(end) < upto || end <= from) {
            end += 1;
        }
        end
    }

    /// Reads the places of `used`, which are words of slots, in the documents `from..to` of the stretch.
    /// Says no when these have too many together.
    fn read_places(
        &mut self,
        used: &[(usize, usize)],
        (from, to): (usize, usize),
        weigh: Weigh,
        buffer: &mut Vec<u32>,
        ticks: &Ticks<'_>,
    ) -> bool {
        let (first, asked, ranks) = (self.rank(from), &self.asked, &self.ranks);
        let docs = if to < DOCS {
            self.rank(to)
        } else {
            self.rank(DOCS - 1) + usize::from(asked.has(DOCS - 1))
        } - first;
        let number = |at: usize| (ranks[at / 64] + asked.before(at)) as usize - first;
        let mut left = if docs > 1 { MOST_PLACES } else { usize::MAX };
        for &(slot, word) in used {
            ticks.tick(1);
            let (mut list, found) = ((self.slots[slot].open)(word), &mut self.places[slot].found);
            let mut fits = true;
            asked.each_of(&mut list, self.start, (from, to), ticks, |list, at| {
                ticks.tick(PLACES_STEPS);
                list.places(buffer, ticks);
                fits = buffer.len() <= left;
                if !fits {
                    return false;
                }
                left -= buffer.len();
                let score = match weigh.weights {
                    // Words outside the wanted fields count too.
                    Some(weights) => {
                        let (title, code, body, heading) = count_field_tfs(buffer);
                        bm25f_weighted_score(list.idf(), title, code, body, heading, weights)
                    }
                    None => bm25f_score_from_qtf(list.idf(), list.tf()),
                };
                let wanted = buffer.iter().filter(|&&place| weigh.has(place));
                found.extend(wanted.map(|&place| (number(at) as u16, place, score)));
                true
            });
            if !fits {
                self.places.iter_mut().for_each(|p| p.found.clear());
                return false;
            }
        }
        // Slots that share the places of another keep none of their own.
        self.order
            .iter()
            .for_each(|&slot| self.places[slot].sort(docs, self.slots[slot].words > 1, ticks));
        #[cfg(test)]
        if docs > 1 {
            let kept = |p: &Places| p.sorted.len() + p.ends.capacity() + p.best.capacity();
            let kept = self.places.iter().map(kept).sum();
            tests::MOST_KEPT.fetch_max(kept, std::sync::atomic::Ordering::Relaxed);
        }
        true
    }

    /// Finds all matches in the stretch that has `doc`.
    pub(super) fn read(
        &mut self,
        doc: u32,
        weigh: Weigh,
        buffer: &mut Vec<u32>,
        ticks: &Ticks<'_>,
    ) {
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
                ticks.tick(1);
                if *next >= start + STRETCH {
                    continue;
                }
                ticks.tick(PLACES_STEPS);
                let mut any = false;
                let mut list = (self.slots[slot].open)(word);
                let stopped = self.seen.each_of(&mut list, start, (0, DOCS), ticks, |_, at| {
                    any = true;
                    here.0[at / 64] |= 1 << (at % 64);
                    true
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
        if self.seen.first_from(0).is_none() {
            return;
        }
        self.scores.resize(DOCS, 0.0);
        self.asked.0.clone_from(&self.seen.0);
        self.ranks.clear();
        let mut before = 0;
        self.ranks.extend(self.asked.0.iter().map(|word| {
            let rank = before;
            before += word.count_ones();
            rank
        }));
        // Two tables for each slot have an entry for each document.
        let most = (MOST_PLACES / (2 * self.order.len())).max(1);
        let (mut from, mut docs) = (0, most);
        while let Some(first) =
            Some(from).filter(|&at| at < DOCS).and_then(|at| self.asked.first_from(at))
        {
            let to = self.end_of(first, docs);
            if self.read_places(&used, (first, to), weigh, buffer, ticks) {
                self.match_places((first, to), ticks);
                from = to;
                docs = most.min(docs * 2);
            } else {
                docs = (docs / 2).max(1);
            }
        }
    }

    /// Leaves the documents `from..to` in which the words stand together, with their scores.
    fn match_places(&mut self, (from, to): (usize, usize), ticks: &Ticks<'_>) {
        let mut slices: Vec<&[u32]> = Vec::with_capacity(self.same.len());
        let mut at = self.asked.first_from(from);
        let mut number = 0;
        while let Some(here) = at.filter(|&here| here < to) {
            at = if here + 1 < DOCS { self.asked.first_from(here + 1) } else { None };
            ticks.tick(PLACES_STEPS);
            let mut score = 0.0f32;
            slices.clear();
            for &slot in &self.same {
                let places = &self.places[slot];
                score += places.best[number];
                slices.push(places.of(number));
            }
            number += 1;
            let found = if slices.iter().any(|s| s.is_empty()) {
                None
            } else {
                find_phrase(&slices, self.slop, self.cjk_cont, ticks)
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
                let query = SearchRequest {
                    need_exact_total: true,
                    search_timeout_ms: Some(0),
                    ..crate::parser::parse_query(&text, 10)
                };
                let found = engine.search(&query).unwrap();
                assert_eq!(found.total_hits, want);
            }
            engine.flush_l0(1).unwrap();
        }
        // The tables have one entry more for each slot, and `Vec` can take twice what it needs.
        let most = 2 * (2 * MOST_PLACES + 2 * 3);
        assert!((1..=most).contains(&MOST_KEPT.load(Ordering::Relaxed)));
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
