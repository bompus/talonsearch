//! Finds what a search matched in the title, code and body of a hit, to mark it.

use super::expand::Searched;
use super::{HighlightMode, Marked};
use crate::analyzer::{for_each_token_span, with_lower, Analyzer};
use crate::doc::{FieldMask, FieldWeights, QueryKind, SearchRequest};
use crate::schema::StemmerMode;
use crate::snippet::{is_word_alone, mark_all, opening, BestPiece, Found, Letters, SnippetOpts};
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::collections::VecDeque;

/// The most words that a loose phrase can have between its own, as in `match_phrase_with_slop`.
const MAX_SLOP: u32 = 32;

/// The most words that a page remembers.
const MAX_KNOWN: usize = 1 << 16;

/// What to mark in the hits of one search, and how.
pub(super) struct Marks<'a> {
    /// Stems, or the letters of patterns.
    words: &'a [String],
    /// The stems that a prefix or a part stands for, in order. They find every form of a word.
    pattern_stems: &'a [Searched],
    /// The first of `words` that each of them is of, where one pattern has several.
    parts_of_stems: &'a [usize],
    mode: HighlightMode,
    slop: u32,
    /// Only fields that were searched have marks.
    fields: FieldMask,
    /// No match in a field of weight 0 counts, so it has none either.
    weights: Option<FieldWeights>,
    analyzer: Analyzer,
    /// The first letters of the stems and of a prefix, a bit for each from a to z and 0 to 9. A word that
    /// starts with another one needs no closer look.
    first_letters: u64,
    /// The words of a page that no pattern fits as they are written, and the pattern of their stem.
    /// Long texts repeat them.
    known: RefCell<FxHashMap<Box<str>, Option<usize>>>,
    opts: SnippetOpts<'a>,
}

/// The bit of `letter` in `first_letters`, or all of them for one that is not ASCII. A word that starts
/// with an accent of its own letter, as `é` does, so gets the closer look that takes the accent off.
fn letter_bit(letter: u8) -> u64 {
    match letter {
        b'0'..=b'9' => 1 << (letter - b'0'),
        b'a'..=b'z' => 1 << (letter - b'a' + 10),
        b'A'..=b'Z' => 1 << (letter - b'A' + 10),
        _ => u64::MAX,
    }
}

impl<'a> Marks<'a> {
    pub(super) fn new(
        words: &'a [String],
        pattern_stems: &'a [Searched],
        parts_of_stems: &'a [usize],
        mode: HighlightMode,
        req: &SearchRequest,
        stemmer: StemmerMode,
        opts: SnippetOpts<'a>,
    ) -> Self {
        let slop = if let QueryKind::Phrase { slop, .. } = req.query { slop } else { 0 };
        // Only the English stemmer and none are known to keep the first letter of a word.
        let kept = matches!(stemmer, StemmerMode::English | StemmerMode::None);
        let first_letters = if kept {
            let first = |word: &String| letter_bit(word.bytes().next().unwrap_or(0));
            // The stems of a pattern are also those of the words that fit it as they are written.
            let letters = words.iter().filter(|_| mode != HighlightMode::Infix).map(first);
            letters
                .chain(pattern_stems.iter().map(|s| first(&s.stem)))
                .fold(0, |all, bit| all | bit)
        } else {
            u64::MAX
        };
        Self {
            words,
            pattern_stems,
            parts_of_stems,
            mode,
            first_letters,
            known: RefCell::default(),
            slop: slop.min(MAX_SLOP),
            fields: req.query.field_mask(),
            weights: req.field_weights.map(FieldWeights::sanitized),
            analyzer: Analyzer::new(stemmer),
            opts,
        }
    }

    /// The best piece of the body, and the whole title, both with marks. `at` is the word of the body
    /// where a phrase starts, if that is known.
    ///
    /// Without a match in the body, the piece is its beginning, or the code when only that matches.
    pub(super) fn of(&self, title: &str, code: &str, body: &str, at: Option<u32>) -> Marked {
        let mut in_title = Vec::new();
        self.find(title, 0, None, usize::MAX, &mut |found| in_title.push(found));
        let marked = (!title.is_empty()).then(|| mark_all(title, &in_title, self.opts));
        let mut piece = self.piece(body, 2, at);
        if piece.is_none() && in_title.is_empty() {
            piece = self.piece(code, 1, None);
        }
        (piece.or_else(|| opening(body, self.opts)), marked)
    }

    fn piece(&self, text: &str, field: u32, at: Option<u32>) -> Option<String> {
        let mut best = BestPiece::new(text, self.words.len(), self.opts);
        self.find(text, field, at, self.opts.max_chars, &mut |found| best.add(found));
        best.finish()
    }

    /// Calls `out` with each match in the text of a field, in order. `max` characters of the text are
    /// shown at most. No phrase starts before the word `at`.
    fn find(
        &self,
        text: &str,
        field: u32,
        at: Option<u32>,
        max: usize,
        out: &mut impl FnMut(Found),
    ) {
        let searched = self.fields.has(field) && self.weights.is_none_or(|w| w.has(field));
        if text.is_empty() || self.words.is_empty() || !searched {
            return;
        }
        match self.mode {
            HighlightMode::Terms => {
                self.stems(text, |stem| self.words.iter().position(|word| word == stem), out);
            }
            HighlightMode::Typo(_) => {
                let find = |stem: &str| self.words.binary_search_by(|word| word.as_str().cmp(stem));
                self.stems(text, |stem| find(stem).ok().map(|_| 0), out);
            }
            HighlightMode::Prefix => {
                self.letters(text, max, |word, letters| word.starts_with(letters), out);
            }
            HighlightMode::Infix => {
                // One letter alone is not looked for.
                let fits = |word: &str, letters: &str| letters.len() >= 2 && word.contains(letters);
                self.letters(text, max, fits, out);
            }
            HighlightMode::Phrase => {
                let from = at.unwrap_or(0) as usize;
                if !self.phrases(text, from, out) && from > 0 {
                    self.phrases(text, 0, out);
                }
            }
        }
    }

    /// Finds the phrase from the word `from` on, and says whether it is there.
    fn phrases(&self, text: &str, from: usize, out: &mut impl FnMut(Found)) -> bool {
        let mut any = false;
        let mut out = |found| {
            any = true;
            out(found);
        };
        if self.slop == 0 {
            self.exact_phrases(text, from, &mut out);
        } else {
            self.loose_phrases(text, from, &mut out);
        }
        any
    }

    /// Every word whose stem `kind` knows.
    fn stems(&self, text: &str, kind: impl Fn(&str) -> Option<usize>, out: &mut impl FnMut(Found)) {
        for_each_token_span(text, |_, start, end| {
            if self.first_letters & letter_bit(text.as_bytes()[start]) == 0 {
                return true;
            }
            let known =
                with_lower(&text[start..end], |lower| self.analyzer.with_stem_lower(lower, &kind));
            if let Some(kind) = known {
                out((start, end, kind));
            }
            true
        });
    }

    /// Every form of a word that fits one of the patterns. In a script without spaces, where a word goes
    /// on up to the next sign, only the letters of the pattern, and so in a word longer than `max`
    /// characters.
    fn letters(
        &self,
        text: &str,
        max: usize,
        fits: impl Fn(&str, &str) -> bool,
        out: &mut impl FnMut(Found),
    ) {
        let only_start = self.mode == HighlightMode::Prefix;
        for_each_token_span(text, |_, start, end| {
            if self.first_letters & letter_bit(text.as_bytes()[start]) == 0 {
                return true;
            }
            let word = &text[start..end];
            with_lower(word, |lower| {
                let Some(kind) = self.words.iter().position(|letters| fits(lower, letters)) else {
                    if let Some(kind) = self.pattern_of(lower) {
                        out((start, end, kind));
                    }
                    return;
                };
                let alone = !word.is_ascii() && word.chars().any(is_word_alone);
                if !alone && (word.len() <= max || word.chars().count() <= max) {
                    out((start, end, kind));
                    return;
                }
                let written = Letters::of(word);
                let mut found: Vec<Found> = Vec::new();
                for (kind, letters) in self.words.iter().enumerate() {
                    if !fits(lower, letters) {
                        continue;
                    }
                    let mut from = 0;
                    while let Some(next) = lower[from..].find(letters.as_str()) {
                        let at = from + next;
                        let place = written.as_written(&(at..at + letters.len()));
                        found.push((start + place.start, start + place.end, kind));
                        if only_start {
                            break;
                        }
                        // The next place can start in this one.
                        from = at + letters.chars().next().map_or(1, char::len_utf8);
                    }
                }
                found.sort_unstable();
                found.into_iter().for_each(&mut *out);
            });
            true
        });
    }

    /// The pattern that stands for the stem of `lower`.
    fn pattern_of(&self, lower: &str) -> Option<usize> {
        if let Some(&kind) = self.known.borrow().get(lower) {
            return kind;
        }
        let kind = self.analyzer.with_stem_lower(lower, |stem| {
            let at = self.pattern_stems.binary_search_by(|s| s.stem.as_str().cmp(stem)).ok()?;
            let pattern = || self.pattern_stems[at].patterns.trailing_zeros() as usize;
            let number = self.parts_of_stems.get(at).copied().unwrap_or_else(pattern);
            Some(number % self.words.len())
        });
        let mut known = self.known.borrow_mut();
        if known.len() < MAX_KNOWN {
            known.insert(lower.into(), kind);
        }
        kind
    }

    /// Every place with the words of the phrase one after another, from the word `from` on.
    fn exact_phrases(&self, text: &str, from: usize, out: &mut impl FnMut(Found)) {
        // A word whose first letter does not fit needs no stem.
        let by_letter = self.first_letters != u64::MAX;
        let mut phrase = PhraseFinder::new(self.words);
        for_each_token_span(text, |at, start, end| {
            if at < from {
                return true;
            }
            let word = &text[start..end];
            phrase.word_at(start);
            let letter = word.as_bytes()[0].to_ascii_lowercase();
            let fits = |want: &str| want.as_bytes()[0] == letter;
            if by_letter && letter.is_ascii() && !phrase.keep_while_next(fits) {
                return true;
            }
            let from = with_lower(word, |lower| {
                self.analyzer.with_stem_lower(lower, |stem| phrase.push(stem))
            });
            if let Some(from) = from {
                out((from, end, 0));
            }
            true
        });
    }

    /// Every place with the words of the phrase in order and few others between them.
    fn loose_phrases(&self, text: &str, from: usize, out: &mut impl FnMut(Found)) {
        let number = |stem: &str| self.words.iter().position(|word| word == stem);
        let wanted: Vec<_> = self.words.iter().map(|word| number(word)).collect();
        let most = self.words.len() - 1 + self.slop as usize;
        // The words that the phrase has, from one that can start it to all that can be with that one:
        // each with its number, its place, and its stem as a place in the phrase.
        let mut words: VecDeque<(usize, usize, usize, usize)> = VecDeque::new();
        let mut last_end = 0;
        let mut check_first = |words: &mut VecDeque<(usize, usize, usize, usize)>| {
            let Some((first, start, mut end, kind)) = words.pop_front() else { return };
            if wanted[0] != Some(kind) || start < last_end {
                return;
            }
            let mut rest = words.iter().take_while(|word| word.0 <= first + most);
            let complete = wanted[1..].iter().all(|want| {
                let next = rest.find(|word| Some(word.3) == *want);
                next.map(|word| end = word.2).is_some()
            });
            if complete {
                last_end = end;
                out((start, end, 0));
            }
        };
        for_each_token_span(text, |at, start, end| {
            if at >= from && self.first_letters & letter_bit(text.as_bytes()[start]) != 0 {
                let known = with_lower(&text[start..end], |lower| {
                    self.analyzer.with_stem_lower(lower, number)
                });
                if let Some(kind) = known {
                    while words.front().is_some_and(|first| first.0 + most < at) {
                        check_first(&mut words);
                    }
                    words.push_back((at, start, end, kind));
                }
            }
            true
        });
        while !words.is_empty() {
            check_first(&mut words);
        }
    }
}

/// Finds a phrase in a text that is read one word at a time.
struct PhraseFinder<'a> {
    phrase: &'a [String],
    /// After a word that does not fit, the end of what matched can still be the start of the
    /// phrase. `restart[i]` is how many words of it, once `i + 1` had matched.
    restart: Vec<usize>,
    /// Where each of the last words starts, as many as the phrase has.
    starts: Vec<usize>,
    words: usize,
    matched: usize,
}

impl<'a> PhraseFinder<'a> {
    fn new(phrase: &'a [String]) -> Self {
        let mut restart = vec![0; phrase.len()];
        for i in 1..phrase.len() {
            let mut n = restart[i - 1];
            while n > 0 && phrase[i] != phrase[n] {
                n = restart[n - 1];
            }
            restart[i] = n + usize::from(phrase[i] == phrase[n]);
        }
        Self { phrase, restart, starts: vec![0; phrase.len()], words: 0, matched: 0 }
    }

    /// Call this for every word, before the others.
    fn word_at(&mut self, start: usize) {
        self.starts[self.words % self.phrase.len()] = start;
        self.words += 1;
    }

    /// Falls back to the longest match whose next word passes `fits`, or returns `false`.
    #[inline]
    fn keep_while_next(&mut self, fits: impl Fn(&str) -> bool) -> bool {
        while !fits(&self.phrase[self.matched]) {
            if self.matched == 0 {
                return false;
            }
            self.matched = self.restart[self.matched - 1];
        }
        true
    }

    /// Takes the word's stem, and returns where the phrase starts once it is complete. The next one
    /// starts behind it.
    #[inline]
    fn push(&mut self, stem: &str) -> Option<usize> {
        if !self.keep_while_next(|want| want == stem) {
            return None;
        }
        self.matched += 1;
        if self.matched < self.phrase.len() {
            return None;
        }
        self.matched = 0;
        Some(self.starts[self.words % self.phrase.len()])
    }
}
