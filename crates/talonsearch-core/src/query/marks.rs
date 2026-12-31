//! Finds what a search matched in the title, code and body of a hit, to mark it.

use super::expand::Searched;
use super::HighlightMode;
use crate::analyzer::{for_each_token_span, is_cjk, lowercase_up_to, with_lower, Analyzer};
use crate::clock::Ticks;
use crate::doc::{FieldMask, FieldWeights, QueryKind, SearchRequest};
use crate::keyed::KeyedMap;
use crate::schema::StemmerMode;
use crate::snippet::{
    is_word_alone, mark_all, opening, BestPiece, Found, Marked, Parts, SnippetOpts, STRETCH,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::VecDeque;

/// The most words that a loose phrase can have between its own, as in `match_phrase_with_slop`.
pub(super) const MAX_SLOP: u32 = 32;

/// The most words that a page remembers, and the most bytes of one.
const MAX_KNOWN: usize = 1 << 16;
const MAX_KNOWN_BYTES: usize = 64;

/// The most bytes that a stem is shorter than its word.
const MAX_ENDING: usize = 256;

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
    cjk_cont: &'a [bool],
    /// Only fields that were searched have marks.
    fields: FieldMask,
    /// No match in a field of weight 0 counts, so it has none either.
    weights: Option<FieldWeights>,
    analyzer: Analyzer,
    /// The first letters of the stems and of a prefix, a bit for each from a to z and 0 to 9. A word that
    /// starts with another one needs no closer look.
    first_letters: u64,
    /// Bytes of the longest of `words`.
    longest: usize,
    /// The words of a page that no pattern fits as they are written, and the pattern of their stem.
    /// Long texts repeat them.
    known: RefCell<KeyedMap<Box<str>, Option<usize>>>,
    recent: RecentWords,
    opts: SnippetOpts<'a>,
    ticks: &'a Ticks<'a>,
}

/// Words of a page as they were written, and what each of them matched, or 0. The texts of a page repeat
/// their words, and to compare one number is less work than to find the stem of a word again. A word takes
/// the place of another one.
#[derive(Default)]
struct RecentWords(OnceCell<Box<[RecentWord; 64]>>);

type RecentWord = Cell<(u128, usize)>;

impl RecentWords {
    /// What `text[start..end]` matches, which `find` says for a word that is not remembered.
    #[inline]
    fn kind(
        &self,
        text: &str,
        start: usize,
        end: usize,
        find: impl Fn() -> Option<usize>,
    ) -> Option<usize> {
        let len = end - start;
        if len > 16 {
            return find();
        }
        // No word has a zero in it, so its bytes also tell its length.
        let word = if let Some(bytes) = text.as_bytes()[start..].first_chunk() {
            u128::from_le_bytes(*bytes) << (128 - 8 * len)
        } else {
            let mut bytes = [0; 16];
            bytes[16 - len..].copy_from_slice(&text.as_bytes()[start..end]);
            u128::from_le_bytes(bytes)
        };
        let words = self.0.get_or_init(|| Box::new([const { Cell::new((0, 0)) }; 64]));
        let mixed = (word as u64 ^ (word >> 64) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let place = &words[(mixed >> 58) as usize];
        let (known, kind) = place.get();
        if known == word {
            return kind.checked_sub(1);
        }
        let kind = find();
        place.set((word, kind.map_or(0, |kind| kind + 1)));
        kind
    }
}

/// The bit of `letter` in `first_letters`, or all of them for one that is not ASCII. A word that starts
/// with an accent of its own letter, as `é` does, so gets the closer look that takes the accent off.
#[inline]
fn letter_bit(letter: u8) -> u64 {
    if letter.is_ascii() {
        // Large and small letters have one place, apart from those of the digits.
        1 << ((letter & 31) + (letter >> 6) * 32)
    } else {
        u64::MAX
    }
}

/// The best piece of the body, and the whole title, both with the matches that `find` gives, in order,
/// for the text of a field with this number, of which so many characters are shown at most. Their kinds
/// are below `kinds`.
///
/// Without a match in the body, the piece is the heading, the code when title does not match, or the
/// beginning of the body.
pub(super) fn marked(
    title: &str,
    code: &str,
    body: &str,
    heading: &str,
    kinds: usize,
    opts: SnippetOpts<'_>,
    find: impl Fn(&str, u32, usize, &mut dyn FnMut(Found)),
) -> super::Marked {
    let piece = |text: &str, field: u32| {
        let mut best = BestPiece::new(text, kinds, opts);
        find(text, field, opts.max_chars, &mut |found| best.add(found));
        best.finish()
    };
    let mut in_title = Marked::new(opts);
    find(title, 0, usize::MAX, &mut |(start, end, _)| in_title.add(title, start, end));
    let whole = (!title.is_empty()).then(|| mark_all(title, &in_title, opts));
    let mut snippet = piece(body, 2);
    if snippet.is_none() {
        snippet = piece(heading, 3);
    }
    if snippet.is_none() && in_title.is_empty() {
        snippet = piece(code, 1);
    }
    (snippet.or_else(|| opening(body, opts)), whole)
}

impl<'a> Marks<'a> {
    #[expect(
        clippy::too_many_arguments,
        reason = "the words, what they stand for and how to mark them"
    )]
    pub(super) fn new(
        words: &'a [String],
        pattern_stems: &'a [Searched],
        parts_of_stems: &'a [usize],
        mode: HighlightMode,
        req: &'a SearchRequest,
        stemmer: StemmerMode,
        opts: SnippetOpts<'a>,
        ticks: &'a Ticks<'a>,
    ) -> Self {
        let (slop, cjk_cont) = match &req.query {
            QueryKind::Phrase { slop, cjk_cont, .. } => (*slop, cjk_cont.as_slice()),
            _ => (0, &[][..]),
        };
        // Only the English stemmer and none are known to keep the first letter of a word.
        let kept = matches!(stemmer, StemmerMode::English | StemmerMode::None);
        let first_letters = if kept {
            let first = |word: &String| word.bytes().next().map_or(u64::MAX, letter_bit);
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
            longest: words.iter().map(String::len).max().unwrap_or(0),
            known: RefCell::default(),
            recent: RecentWords::default(),
            slop: slop.min(MAX_SLOP),
            cjk_cont,
            fields: req.query.field_mask(),
            weights: req.field_weights.map(FieldWeights::sanitized),
            analyzer: Analyzer::new(stemmer),
            opts,
            ticks,
        }
    }

    /// The snippet and the title of a document with marks. `at` is the word of the body where a phrase
    /// starts, if that is known.
    pub(super) fn of(
        &self,
        title: &str,
        code: &str,
        body: &str,
        heading: &str,
        at: Option<u32>,
    ) -> super::Marked {
        marked(title, code, body, heading, self.words.len(), self.opts, |text, field, max, out| {
            self.find(text, field, at.filter(|_| field == 2), max, &mut |found| out(found));
        })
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
                // One-byte needles in `InfixTerms` match only as exact stems via `pattern_stems`,
                // not as substrings inside longer words.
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
        for_each_token_span(text, self.ticks, |_, start, end| {
            if self.first_letters & letter_bit(text.as_bytes()[start]) == 0 {
                return true;
            }
            let find = || self.with_stem(&text[start..end], &kind);
            if let Some(kind) = self.recent.kind(text, start, end, find) {
                out((start, end, kind));
            }
            true
        });
    }

    fn with_stem<R>(&self, word: &str, f: impl FnOnce(&str) -> R) -> R {
        with_stem(self.analyzer, word, self.longest, f)
    }

    /// Every form of a word that fits one of the patterns. In a script without spaces, where a word goes
    /// on up to the next sign, only the letters of the pattern, and so in a word longer than `max`
    /// characters. A word of more than `STRETCH` bytes is marked only where it fits as it is written.
    fn letters(
        &self,
        text: &str,
        max: usize,
        fits: impl Fn(&str, &str) -> bool,
        out: &mut impl FnMut(Found),
    ) {
        let only_start = self.mode == HighlightMode::Prefix;
        let looked_for = self.words.iter().map(String::as_str).enumerate();
        let parts = Parts::new(looked_for.filter(|(_, part)| fits(part, part)));
        for_each_token_span(text, self.ticks, |_, start, end| {
            if self.first_letters & letter_bit(text.as_bytes()[start]) == 0 {
                return true;
            }
            let word = &text[start..end];
            let is_long = word.len() > STRETCH;
            if !is_long {
                let known = with_lower(word, |lower| {
                    let fitting = self.words.iter().position(|letters| fits(lower, letters));
                    fitting
                        .map(|kind| (kind, true))
                        .or_else(|| Some((self.pattern_of(lower)?, false)))
                });
                let Some((kind, fits)) = known else { return true };
                if !fits || is_marked_whole(word, max) {
                    out((start, end, kind));
                    return true;
                }
            } else if is_marked_whole(word, max) {
                let mut first = None;
                parts
                    .find_in(word, only_start, self.ticks, |found| first = first.or(Some(found.2)));
                if let Some(kind) = first {
                    out((start, end, kind));
                }
                return true;
            }
            parts.find_in(word, only_start, self.ticks, |(from, to, kind)| {
                out((start + from, start + to, kind));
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
        if known.len() < MAX_KNOWN && lower.len() <= MAX_KNOWN_BYTES {
            known.insert(lower.into(), kind);
        }
        kind
    }

    /// Every place with the words of the phrase one after another, from the word `from` on.
    fn exact_phrases(&self, text: &str, from: usize, out: &mut impl FnMut(Found)) {
        // A word whose first letter does not fit needs no stem.
        let by_letter = self.first_letters != u64::MAX;
        let mut phrase = PhraseFinder::new(self.words, self.cjk_cont);
        for_each_token_span(text, self.ticks, |at, start, end| {
            let (pos, cont) = (at >> 1, (at & 1) != 0);
            if pos < from {
                return true;
            }
            let word = &text[start..end];
            phrase.word_at(start);
            let letter = word.as_bytes()[0].to_ascii_lowercase();
            let fits = |want: &str, want_cont: Option<bool>| {
                want.as_bytes()[0] == letter && want_cont.is_none_or(|c| c == cont)
            };
            if by_letter && letter.is_ascii() && !phrase.keep_while_next(fits) {
                return true;
            }
            // Short phrases often occur in both the title and the body of many hits.
            // Remember which stem matched, independent of where we are in the phrase.
            let from = if self.words.len() <= 4 {
                let find =
                    || self.with_stem(word, |stem| self.words.iter().position(|w| w == stem));
                if let Some(i) = self.recent.kind(text, start, end, find) {
                    phrase.push(&self.words[i], cont)
                } else {
                    phrase.matched = 0;
                    None
                }
            } else {
                self.with_stem(word, |stem| phrase.push(stem, cont))
            };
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
        for_each_token_span(text, self.ticks, |at, start, end| {
            let pos = at >> 1;
            if pos >= from && self.first_letters & letter_bit(text.as_bytes()[start]) != 0 {
                let known = self.with_stem(&text[start..end], number);
                if let Some(kind) = known {
                    while words.front().is_some_and(|first| first.0 + most < pos) {
                        check_first(&mut words);
                    }
                    words.push_back((pos, start, end, kind));
                }
            }
            true
        });
        while !words.is_empty() {
            check_first(&mut words);
        }
    }
}

/// Calls `f` with the stem of `word`. A word that is too long to have one of those searched for, of which
/// the longest has `longest` bytes, gets one that no word has, so that this takes no memory for it.
pub(super) fn with_stem<R>(
    analyzer: Analyzer,
    word: &str,
    longest: usize,
    f: impl FnOnce(&str) -> R,
) -> R {
    if word.len() <= STRETCH {
        return with_lower(word, |lower| analyzer.with_stem_lower(lower, f));
    }
    match lowercase_up_to(word, longest + MAX_ENDING) {
        Some(lower) => analyzer.with_stem_lower(&lower, f),
        None => f("\0"),
    }
}

/// Whether a match in `word` marks all of it, and not only the letters that match.
pub(super) fn is_marked_whole(word: &str, max: usize) -> bool {
    // Only as much is read of a huge word as it takes.
    (word.len() <= max || word.chars().nth(max).is_none())
        && (word.is_ascii() || !word.chars().any(|c| is_word_alone(c) || is_cjk(c)))
}

/// Finds a phrase in a text that is read one word at a time.
struct PhraseFinder<'a> {
    phrase: &'a [String],
    cjk_cont: &'a [bool],
    /// After a word that does not fit, the end of what matched can still be the start of the
    /// phrase. `restart[i]` is how many words of it, once `i + 1` had matched.
    restart: Vec<usize>,
    /// Where each of the last words starts, as many as the phrase has.
    starts: Vec<usize>,
    words: usize,
    matched: usize,
}

impl<'a> PhraseFinder<'a> {
    fn new(phrase: &'a [String], cjk_cont: &'a [bool]) -> Self {
        let want_cont = |idx: usize| cjk_cont.get(idx).copied().unwrap_or(false);
        let mut restart = vec![0; phrase.len()];
        for i in 1..phrase.len() {
            let mut n = restart[i - 1];
            while n > 0 && (phrase[i] != phrase[n] || want_cont(i) != want_cont(n)) {
                n = restart[n - 1];
            }
            if phrase[i] == phrase[n] && (n == 0 || want_cont(i) == want_cont(n)) {
                n += 1;
            }
            restart[i] = n;
        }
        Self { phrase, cjk_cont, restart, starts: vec![0; phrase.len()], words: 0, matched: 0 }
    }

    #[inline]
    fn want_cont(&self, idx: usize) -> Option<bool> {
        (idx > 0).then(|| self.cjk_cont.get(idx).copied().unwrap_or(false))
    }

    /// Call this for every word, before the others.
    fn word_at(&mut self, start: usize) {
        self.starts[self.words % self.phrase.len()] = start;
        self.words += 1;
    }

    /// Falls back to the longest match whose next word passes `fits`, or returns `false`.
    #[inline]
    fn keep_while_next(&mut self, fits: impl Fn(&str, Option<bool>) -> bool) -> bool {
        while !fits(&self.phrase[self.matched], self.want_cont(self.matched)) {
            if self.matched == 0 {
                return false;
            }
            self.matched = self.restart[self.matched - 1];
        }
        true
    }

    /// Takes the word's stem and CJK continuation flag, and returns where the phrase starts once
    /// it is complete. The next one starts behind it.
    #[inline]
    fn push(&mut self, stem: &str, cont: bool) -> Option<usize> {
        if !self
            .keep_while_next(|want, want_cont| want == stem && want_cont.is_none_or(|c| c == cont))
        {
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

#[cfg(test)]
mod tests {
    use super::RecentWords;

    #[test]
    fn a_remembered_word_matches_what_it_matched_before() {
        // More words than there are places, of 1 to 20 bytes, some of which differ in one letter only.
        let words = (0..400u32).flat_map(|n| {
            let word = format!("{n:o}éabcdefghijklmnop");
            let ends = (1..=20).filter_map(move |len| word.get(..len).map(str::to_owned));
            ends.collect::<Vec<_>>()
        });
        let mut words: Vec<String> = words.collect();
        words
            .sort_by_key(|word| word.bytes().fold(7u32, |all, b| all * 31 % 65_521 + u32::from(b)));
        let matches =
            |word: &str| (word.len() % 3 != 0).then(|| word.len() + word.matches('1').count());
        let (recent, mut asked) = (RecentWords::default(), 0);
        // Twice each, in the middle of a text and at its end.
        for word in &words {
            for text in [format!("a {word} longer than sixteen"), format!("a {word}")] {
                let again = std::cell::Cell::new(false);
                let find = || {
                    again.set(true);
                    matches(word)
                };
                assert_eq!(recent.kind(&text, 2, 2 + word.len(), find), matches(word), "{text}");
                asked += usize::from(again.get());
            }
        }
        assert!(asked < 2 * words.len(), "none was remembered");
    }
}
