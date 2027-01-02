//! What a combined search shows of its parts: marks in a snippet, and the score of each part.

use super::combined::score_parts;
use super::cursor::InternalHit;
use super::expand::Searched;
use super::marks::{is_marked_whole, marked, with_stem, MAX_SLOP};
use super::plan::Plan;
use super::Marked;
use crate::analyzer::{for_each_token_span, with_lower, Analyzer};
use crate::clock::{Clock, Ticks};
use crate::doc::{
    FieldMask, FieldWeights, PartExplain, SearchRequest, TermExplain, MAX_PHRASE_WORDS,
};
use crate::keyed::{KeyedMap, KeyedSet};
use crate::memtable::L0Memtable;
use crate::schema::StemmerMode;
use crate::segment::MmapSegment;
use crate::snippet::{Found, Parts, SnippetOpts, STRETCH};
use rustc_hash::FxHashMap;
use std::cmp::Reverse;
use std::sync::Arc;

/// What is marked of a part.
pub(super) enum Mark {
    /// Every word with one of its stems.
    Stems,
    /// Every word that starts with this.
    Start(String),
    /// Every word that has this in it.
    Inside(String),
    Phrase {
        /// For each place of the phrase the words that fit there.
        words: Vec<Arc<Vec<Searched>>>,
        slop: u32,
        cjk_cont: Vec<bool>,
    },
}

/// A part that is not left out, as `Planner` went over it.
pub(super) struct Shown {
    pub(super) text: String,
    pub(super) fields: FieldMask,
    pub(super) mark: Mark,
    /// None for a phrase, which has them in `mark`. A pattern can stand for a million, so parts share them.
    pub(super) words: Arc<Vec<Searched>>,
    /// Only the best word counts, in a phrase the best for each place.
    pub(super) best: bool,
}

impl Shown {
    /// The words of each place of a phrase, and otherwise all together.
    fn places(&self) -> &[Arc<Vec<Searched>>] {
        match &self.mark {
            Mark::Phrase { words, .. } => words,
            _ => std::slice::from_ref(&self.words),
        }
    }
}

/// The plan of a search and its parts, for the hits of a page.
pub(super) struct Combined {
    pub(super) plan: Plan,
    pub(super) shown: Vec<Shown>,
}

/// Finds what to mark in a text.
pub(super) struct Marker<'a> {
    shown: &'a [Shown],
    opts: SnippetOpts<'a>,
    /// No match in a field of weight 0 counts, so it has none either.
    weights: Option<FieldWeights>,
    analyzer: Analyzer,
    /// For each stem the numbers under which it is marked, each with its fields.
    stems: KeyedMap<&'a str, Vec<(usize, FieldMask)>>,
    /// For each stem the places of phrases that it fits, each with a number.
    in_phrases: KeyedMap<&'a str, Vec<usize>>,
    /// For each part the numbers of its places.
    numbers: Vec<Vec<usize>>,
    places: usize,
    /// How many different things can be marked.
    count: usize,
    /// Bytes of the longest stem that a huge word is compared with.
    longest: usize,
    ticks: &'a Ticks<'a>,
}

/// Words that are read before the phrases among them are looked for. Longer than any phrase, so that each
/// one that starts in a piece ends in the next one at the latest.
const PIECE: usize = if cfg!(test) { 300 } else { 1_024 };
const _: () = assert!(PIECE > MAX_PHRASE_WORDS + MAX_SLOP as usize);

/// The number of a word in which only the letters that fit are marked. They are looked for when its turn
/// comes, as there can be very many.
const LETTERS: usize = usize::MAX;

/// Puts marks in order. Of two that start together the longer one is first.
fn sort(marks: &mut [Found]) {
    crate::sort::unstable_by(marks, |&(s1, e1, n1), &(s2, e2, n2)| {
        (s1, Reverse(e1), n1).cmp(&(s2, Reverse(e2), n2))
    });
}

impl<'a> Marker<'a> {
    pub(super) fn new(
        shown: &'a [Shown],
        req: &SearchRequest,
        stemmer: StemmerMode,
        opts: SnippetOpts<'a>,
        ticks: &'a Ticks<'a>,
    ) -> Self {
        let weights = req.field_weights.map(FieldWeights::sanitized);
        let mut stems: KeyedMap<&str, Vec<_>> = KeyedMap::default();
        let mut in_phrases: KeyedMap<&str, Vec<usize>> = KeyedMap::default();
        // The same word in two places is looked for once, and so are the words of the same pattern.
        let mut single: KeyedMap<&str, usize> = KeyedMap::default();
        let mut several: FxHashMap<*const Vec<Searched>, usize> = FxHashMap::default();
        let (mut numbers, mut places) = (vec![Vec::new(); shown.len()], 0);
        // Each part has the number of its place, and each further word of a list one of its own.
        let mut count = shown.len();
        for (part, s) in shown.iter().enumerate() {
            match &s.mark {
                Mark::Stems => {
                    let is_list = s.words.first().is_some_and(|w| w.patterns == 0);
                    for (i, word) in s.words.iter().enumerate() {
                        let number = if is_list && i > 0 { count } else { part };
                        count += usize::from(number == count);
                        stems.entry(&word.stem).or_default().push((number, s.fields));
                    }
                }
                Mark::Phrase { words, .. } => {
                    for words in words {
                        let number = match &words[..] {
                            [one] => *single.entry(&one.stem).or_insert(places),
                            _ => *several.entry(Arc::as_ptr(words)).or_insert(places),
                        };
                        numbers[part].push(number);
                        if number == places {
                            places += 1;
                            for word in &**words {
                                in_phrases.entry(&word.stem).or_default().push(number);
                            }
                        }
                    }
                }
                // They stand for every form of the words that fit.
                Mark::Start(_) | Mark::Inside(_) => {
                    let is_same =
                        |o: &Shown| Arc::ptr_eq(&o.words, &s.words) && o.fields == s.fields;
                    if shown[..part].iter().any(is_same) {
                        continue;
                    }
                    for word in &*s.words {
                        stems.entry(&word.stem).or_default().push((part, s.fields));
                    }
                }
            }
        }
        // Of a word that a pattern found, only pieces are looked at when it is huge. A list has what was
        // typed, and a typo has no other word of that size.
        let longest = shown.iter().flat_map(|s| s.places().iter().map(move |words| (s, words)));
        let longest = longest.flat_map(|(s, words)| words.iter().map(move |w| (s, w)));
        let longest = longest.filter(|(s, w)| {
            matches!(s.mark, Mark::Stems) || w.patterns == 0 || w.stem.len() <= STRETCH
        });
        Self {
            longest: longest.map(|(_, w)| w.stem.len()).max().unwrap_or(0),
            shown,
            opts,
            weights,
            analyzer: Analyzer::new(stemmer),
            stems,
            in_phrases,
            numbers,
            places,
            count,
            ticks,
        }
    }

    /// The letters that part `number` looks for in the words of a field, and whether only at the start.
    fn letters_of(&self, number: usize, field: u32) -> Option<(&'a str, bool)> {
        // The further words of a list have numbers behind those of the parts.
        let shown = self.shown.get(number)?;
        let (letters, only_start) = match &shown.mark {
            Mark::Start(letters) => (letters, true),
            Mark::Inside(letters) => (letters, false),
            _ => return None,
        };
        let is_looked_for = letters.len() >= if only_start { 1 } else { 2 };
        (is_looked_for && shown.fields.has(field)).then_some((letters, only_start))
    }

    /// Calls `out` with the letters of `word`, which starts at `start` of its text, that fit a pattern.
    fn in_word(&self, word: &str, start: usize, field: u32, out: &mut dyn FnMut(Found)) {
        let of = |starts: bool| {
            let parts = (0..self.shown.len()).filter_map(move |number| {
                let (letters, only_start) = self.letters_of(number, field)?;
                (only_start == starts).then_some((number, letters))
            });
            parts
        };
        let mut at = |(from, to, number)| out((start + from, start + to, number));
        if word.len() > STRETCH {
            // One for each place, which is the longest.
            Parts::new(of(true)).find_in(word, true, self.ticks, &mut at);
            return Parts::new(of(false)).find_in(word, false, self.ticks, &mut at);
        }
        let mut found: Vec<Found> = Vec::new();
        for (only_start, one) in of(true).map(|p| (true, p)).chain(of(false).map(|p| (false, p))) {
            let part = Parts::new(std::iter::once(one));
            part.find_in(word, only_start, self.ticks, |f| found.push(f));
        }
        sort(&mut found);
        found.into_iter().for_each(at);
    }

    /// Gives the marks of `text` that start before `upto`, in order.
    fn give(
        &self,
        text: &str,
        field: u32,
        marks: &mut Vec<Found>,
        upto: usize,
        out: &mut dyn FnMut(Found),
    ) {
        sort(marks);
        for (start, end, number) in marks.drain(..marks.partition_point(|m| m.0 < upto)) {
            if number == LETTERS {
                self.in_word(&text[start..end], start, field, out);
            } else {
                out((start, end, number));
            }
        }
    }

    /// Calls `out` with what to mark in the text of a field, in order: the matches of the parts that looked
    /// there. It keeps those of `PIECE` words or two at most, however long the text is.
    fn find(&self, text: &str, field: u32, max: usize, out: &mut dyn FnMut(Found)) {
        if !self.weights.is_none_or(|w| w.has(field))
            || !self.shown.iter().any(|s| s.fields.has(field))
        {
            return;
        }
        let mut marks: Vec<Found> = Vec::new();
        // For each stem of a phrase its places in the text: `(logical_pos, cjk_cont, start, end)`.
        let mut places: Vec<Vec<(usize, bool, usize, usize)>> = vec![Vec::new(); self.places];
        let has_patterns = (0..self.shown.len()).any(|n| self.letters_of(n, field).is_some());
        // The patterns that a word fits as it is written.
        let mut fits: Vec<usize> = Vec::new();
        // Where each part can match again, as phrases do not overlap themselves.
        let mut free = vec![0; self.shown.len()];
        // The word that the last piece ended with, and where it starts.
        let mut before = (0, 0);
        for_each_token_span(text, self.ticks, |at, start, end| {
            let (pos, cont) = (at >> 1, (at & 1) != 0);
            if pos >= before.0 + PIECE {
                self.phrases(&mut places, before.0, field, &mut free, &mut marks);
                self.give(text, field, &mut marks, before.1, out);
                before = (pos, start);
            }
            fits.clear();
            let word = &text[start..end];
            let is_long = word.len() > STRETCH;
            if is_long && !is_marked_whole(word, max) {
                marks.push((start, end, LETTERS));
            } else if is_long {
                let mut first = None;
                self.in_word(word, start, field, &mut |found| first = first.or(Some(found.2)));
                marks.extend(first.map(|number| (start, end, number)));
            } else if has_patterns {
                with_lower(word, |lower| {
                    fits.extend((0..self.shown.len()).filter(|&number| {
                        self.letters_of(number, field).is_some_and(|(letters, only_start)| {
                            let is_there =
                                if only_start { str::starts_with } else { str::contains };
                            is_there(lower, letters)
                        })
                    }));
                });
                if !fits.is_empty() && is_marked_whole(word, max) {
                    marks.extend(fits.iter().map(|&number| (start, end, number)));
                } else if !fits.is_empty() {
                    marks.push((start, end, LETTERS));
                }
            }
            with_stem(self.analyzer, word, self.longest, |stem| {
                let known = self.stems.get(stem).into_iter().flatten();
                // As in other searches, a pattern marks a huge word only where it fits as it is written.
                let here = known.filter(|&&(n, fields)| {
                    let is_pattern = || self.letters_of(n, field).is_some();
                    fields.has(field) && !fits.contains(&n) && !(is_long && is_pattern())
                });
                marks.extend(here.map(|(number, _)| (start, end, *number)));
                for &number in self.in_phrases.get(stem).into_iter().flatten() {
                    places[number].push((pos, cont, start, end));
                }
            });
            true
        });
        self.phrases(&mut places, usize::MAX, field, &mut free, &mut marks);
        self.give(text, field, &mut marks, usize::MAX, out);
    }

    /// Finds the phrases that start before the word `upto`, and forgets the places before it.
    fn phrases(
        &self,
        places: &mut [Vec<(usize, bool, usize, usize)>],
        upto: usize,
        field: u32,
        free: &mut [usize],
        marks: &mut Vec<Found>,
    ) {
        for (part, s) in self.shown.iter().enumerate() {
            let (Mark::Phrase { slop, cjk_cont, .. }, true) = (&s.mark, s.fields.has(field)) else {
                continue;
            };
            let lists: Vec<_> = self.numbers[part].iter().map(|&n| &places[n]).collect();
            let Some((first, others)) = lists.split_first() else { continue };
            self.ticks.tick(1 + first.len() as u32);
            for &(at, _, start, end) in first.iter().take_while(|p| p.0 < upto) {
                if start < free[part] {
                    continue;
                }
                let most = at + others.len() + (*slop).min(MAX_SLOP) as usize;
                let last =
                    others.iter().enumerate().try_fold((at, start, end), |before, (i, list)| {
                        let next = list.partition_point(|p| p.0 <= before.0);
                        let cand = list.get(next).copied()?;
                        if *slop == 0 {
                            let want_cont = cjk_cont.get(i + 1).copied().unwrap_or(false);
                            (cand.0 == before.0 + 1 && cand.1 == want_cont)
                                .then_some((cand.0, cand.2, cand.3))
                        } else {
                            (cand.0 <= most).then_some((cand.0, cand.2, cand.3))
                        }
                    });
                if let Some((_, _, end)) = last {
                    marks.push((start, end, part));
                    free[part] = end;
                }
            }
        }
        for list in places {
            list.drain(..list.partition_point(|p| p.0 < upto));
        }
    }

    /// The snippet and the title of a document with marks.
    pub(super) fn of(&self, title: &str, code: &str, body: &str, heading: &str) -> Marked {
        marked(title, code, body, heading, self.count, self.opts, |text, field, max, out| {
            self.find(text, field, max, out);
        })
    }
}

impl Combined {
    /// Every word of the parts once. A document is only explained with those that it has.
    pub(super) fn words(&self) -> Vec<Searched> {
        let mut seen = KeyedSet::default();
        let words = self.shown.iter().flat_map(Shown::places).flat_map(|words| &**words);
        let words = words.filter(|w| seen.insert(w.stem.as_str()));
        words.map(|w| Searched { stem: w.stem.clone(), idf: w.idf, patterns: 1 }).collect()
    }

    /// The words that make the score of a hit, for which its parts gave `parts`. `explain` says what a word
    /// has in the fields of a part. With them comes the sum of what they gave to all parts, and the fields
    /// they were found in.
    pub(super) fn contributions(
        &self,
        parts: &[(bool, f32)],
        explain: impl Fn(&Searched, [bool; 4]) -> Option<TermExplain>,
    ) -> (Vec<TermExplain>, f32, [bool; 4]) {
        let (mut terms, mut sum, mut found) = (Vec::new(), 0.0, [false; 4]);
        let mut seen = KeyedSet::default();
        let better = |a: &TermExplain, b: &TermExplain| a.score.total_cmp(&b.score);
        for (shown, _) in self.shown.iter().zip(parts).filter(|(_, &(_, score))| score > 0.0) {
            let fields = [0, 1, 2, 3].map(|f| shown.fields.has(f));
            for words in shown.places() {
                let words = words.iter().filter_map(|word| explain(word, fields));
                let counted: Vec<TermExplain> = if shown.best {
                    words.max_by(better).into_iter().collect()
                } else {
                    words.collect()
                };
                for term in counted {
                    sum += term.score;
                    let here = [term.tf_title, term.tf_code, term.tf_body, term.tf_heading];
                    for f in 0..4 {
                        found[f] |= fields[f] && here[f] > 0;
                    }
                    if seen.insert(term.term.clone()) {
                        terms.push(term);
                    }
                }
            }
        }
        (terms, sum, found)
    }

    /// Compact per-part match and score results for each hit of a page.
    pub(super) fn explain_scores(
        &self,
        segments: &[Arc<MmapSegment>],
        l0: &L0Memtable,
        clock: &Clock,
        page: &[InternalHit],
    ) -> Vec<Vec<(bool, f32)>> {
        score_parts(&self.plan, segments, l0, clock, page)
    }

    /// Materializes `PartExplain` entries for a single hit right before accounting its answer bytes.
    pub(super) fn part_explains(&self, scores: &[(bool, f32)]) -> Vec<PartExplain> {
        self.shown
            .iter()
            .zip(scores)
            .map(|(s, &(matched, score))| PartExplain { part: s.text.clone(), matched, score })
            .collect()
    }
}
