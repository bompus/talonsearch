//! Finds what a search matched in the title, code and body of a hit, to mark it.

use super::expand::Searched;
use super::{HighlightMode, Marked};
use crate::analyzer::{for_each_token_span, with_lower, Analyzer};
use crate::doc::{FieldMask, FieldWeights, QueryKind, SearchRequest};
use crate::schema::StemmerMode;
use crate::snippet::{best_piece, is_word_alone, mark_all, opening, Found, Letters, SnippetOpts};
use rustc_hash::FxHashMap;
use std::cell::RefCell;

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
        let in_title = self.find(title, 0, None, usize::MAX);
        let marked = (!title.is_empty()).then(|| mark_all(title, &in_title, self.opts));
        // Once a phrase is found, only the text beside it can be in the piece with it. A character has
        // four bytes at most.
        let in_body = self.find(body, 2, at, self.opts.max_chars * 4);
        let mut piece = self.piece(body, &in_body);
        if piece.is_none() && in_title.is_empty() {
            piece = self.piece(code, &self.find(code, 1, None, usize::MAX));
        }
        (piece.or_else(|| opening(body, self.opts)), marked)
    }

    fn piece(&self, text: &str, found: &[Found]) -> Option<String> {
        (!found.is_empty()).then(|| best_piece(text, found, self.words.len(), self.opts))
    }

    /// The matches in the text of a field. Of a phrase, only those that start in the `reach` bytes
    /// behind the first one.
    fn find(&self, text: &str, field: u32, at: Option<u32>, reach: usize) -> Vec<Found> {
        let searched = self.fields.has(field) && self.weights.is_none_or(|w| w.has(field));
        if text.is_empty() || self.words.is_empty() || !searched {
            return Vec::new();
        }
        match self.mode {
            HighlightMode::Terms => {
                self.stems(text, |stem| self.words.iter().position(|word| word == stem))
            }
            HighlightMode::Typo(_) => self.stems(text, |stem| {
                self.words.binary_search_by(|word| word.as_str().cmp(stem)).ok().map(|_| 0)
            }),
            HighlightMode::Prefix => self.letters(text, |word, letters| word.starts_with(letters)),
            HighlightMode::Infix => {
                // One letter alone is not looked for.
                self.letters(text, |word, letters| letters.len() >= 2 && word.contains(letters))
            }
            HighlightMode::Phrase => {
                let phrases = |from| {
                    if self.slop == 0 {
                        self.exact_phrases(text, from, reach)
                    } else {
                        self.loose_phrases(text, from, reach)
                    }
                };
                match at.map(|at| phrases(at as usize)) {
                    Some(found) if !found.is_empty() => found,
                    _ => phrases(0),
                }
            }
        }
    }

    /// Every word whose stem `kind` knows.
    fn stems(&self, text: &str, kind: impl Fn(&str) -> Option<usize>) -> Vec<Found> {
        let mut found = Vec::new();
        for_each_token_span(text, |_, start, end| {
            if self.first_letters & letter_bit(text.as_bytes()[start]) == 0 {
                return true;
            }
            let known =
                with_lower(&text[start..end], |lower| self.analyzer.with_stem_lower(lower, &kind));
            found.extend(known.map(|kind| (start, end, kind)));
            true
        });
        found
    }

    /// Every form of a word that fits one of the patterns. In a script without spaces, where a word goes on up to
    /// the next sign, only the letters of the pattern, and so in a word longer than a snippet.
    fn letters(&self, text: &str, fits: impl Fn(&str, &str) -> bool) -> Vec<Found> {
        let mut found = Vec::new();
        let only_start = self.mode == HighlightMode::Prefix;
        for_each_token_span(text, |_, start, end| {
            if self.first_letters & letter_bit(text.as_bytes()[start]) == 0 {
                return true;
            }
            let word = &text[start..end];
            with_lower(word, |lower| {
                let Some(kind) = self.words.iter().position(|letters| fits(lower, letters)) else {
                    found.extend(self.pattern_of(lower).map(|kind| (start, end, kind)));
                    return;
                };
                let alone = !word.is_ascii() && word.chars().any(is_word_alone);
                if !alone && word.len() <= self.opts.max_chars {
                    found.push((start, end, kind));
                    return;
                }
                let written = Letters::of(word);
                let before = found.len();
                for (kind, letters) in self.words.iter().enumerate() {
                    if !fits(lower, letters) {
                        continue;
                    }
                    let places = lower.match_indices(letters.as_str());
                    for (at, _) in places.take(if only_start { 1 } else { usize::MAX }) {
                        let place = written.as_written(&(at..at + letters.len()));
                        found.push((start + place.start, start + place.end, kind));
                    }
                }
                found[before..].sort_unstable();
            });
            true
        });
        found
    }

    /// The pattern that stands for the stem of `lower`.
    fn pattern_of(&self, lower: &str) -> Option<usize> {
        if let Some(&kind) = self.known.borrow().get(lower) {
            return kind;
        }
        let kind = self.analyzer.with_stem_lower(lower, |stem| {
            let at = self.pattern_stems.binary_search_by(|s| s.stem.as_str().cmp(stem)).ok()?;
            Some(self.pattern_stems[at].patterns.trailing_zeros() as usize % self.words.len())
        });
        let mut known = self.known.borrow_mut();
        if known.len() < MAX_KNOWN {
            known.insert(lower.into(), kind);
        }
        kind
    }

    /// Every place with the words of the phrase one after another, from the word `from` on.
    fn exact_phrases(&self, text: &str, from: usize, reach: usize) -> Vec<Found> {
        // A word whose first letter does not fit needs no stem.
        let by_letter = self.first_letters != u64::MAX;
        let mut phrase = PhraseFinder::new(self.words);
        let mut found: Vec<Found> = Vec::new();
        for_each_token_span(text, |at, start, end| {
            if at < from {
                return true;
            }
            if found.first().is_some_and(|first| start - first.0 > reach) {
                return false;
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
            found.extend(from.map(|from| (from, end, 0)));
            true
        });
        found
    }

    /// Every place with the words of the phrase in order and few others between them.
    fn loose_phrases(&self, text: &str, from: usize, reach: usize) -> Vec<Found> {
        // The words that the phrase has, each with its number, and its stem as a place in the phrase.
        let mut words: Vec<(usize, usize, usize, usize)> = Vec::new();
        let number = |stem: &str| self.words.iter().position(|word| word == stem);
        let most = self.words.len() - 1 + self.slop as usize;
        let mut found: Vec<Found> = Vec::new();
        let mut open = 0;
        let mut check = |words: &[(usize, usize, usize, usize)], at: usize| {
            // A phrase can be complete once no more words of it can come.
            while let Some(&(first, start, end, kind)) = words.get(open) {
                if first + most >= at {
                    break;
                }
                open += 1;
                if number(&self.words[0]) != Some(kind)
                    || found.last().is_some_and(|before| start < before.1)
                {
                    continue;
                }
                let mut last = (open, end);
                let complete = self.words[1..].iter().all(|word| {
                    let want = number(word);
                    let near = words[last.0..].iter().take_while(|w| w.0 <= first + most);
                    let next = near.enumerate().find(|(_, w)| Some(w.3) == want);
                    next.map(|(i, w)| last = (last.0 + i + 1, w.2)).is_some()
                });
                if complete {
                    found.push((start, last.1, 0));
                }
            }
            found.first().is_none_or(|first| words.last().is_none_or(|w| w.1 - first.0 <= reach))
        };
        for_each_token_span(text, |at, start, end| {
            if at < from {
                return true;
            }
            if self.first_letters & letter_bit(text.as_bytes()[start]) == 0 {
                return check(&words, at);
            }
            let known =
                with_lower(&text[start..end], |lower| self.analyzer.with_stem_lower(lower, number));
            words.extend(known.map(|kind| (at, start, end, kind)));
            check(&words, at)
        });
        check(&words, usize::MAX);
        found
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
