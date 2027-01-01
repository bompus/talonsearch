//! Cuts the best piece out of a text, at whole words, and marks what was found in it.

use crate::analyzer::push_indexed;
use crate::clock::Ticks;
use crate::fold::is_mark;
use std::collections::VecDeque;

/// The longest and shortest snippet that can be asked for, in characters.
const MAX_CHARS: usize = 4096;
const MIN_CHARS: usize = 24;
/// Bytes of marks in one title or snippet. What is found behind them has none. `<mark>` fits 2,520 times,
/// more often than there can be words in the longest snippet.
const MAX_MARK_BYTES: usize = 32 * 1024;

/// Bytes of a word that are looked at together, on top of those of the longest part searched for.
pub(crate) const STRETCH: usize = 4096;
/// Bytes that one letter can have with its marks before it counts as several.
const MAX_LETTER: usize = 256;

/// What is written around a match, and how long a snippet can be.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SnippetOpts<'a> {
    pre: &'a str,
    post: &'a str,
    /// Characters of the text. The marks and the dots come on top.
    pub(crate) max_chars: usize,
    /// Escapes `&`, `<`, `>`, `"`, and `'` in document text slices while leaving `pre`, `post`,
    /// and `"..."` untouched.
    pub(crate) escape_html: bool,
}

impl<'a> SnippetOpts<'a> {
    /// `<mark>` and 180 characters, where nothing else is asked for.
    pub(crate) fn new(
        pre: Option<&'a str>,
        post: Option<&'a str>,
        max_chars: Option<usize>,
        escape_html: bool,
    ) -> Self {
        Self {
            pre: pre.unwrap_or("<mark>"),
            post: post.unwrap_or("</mark>"),
            max_chars: max_chars.unwrap_or(180).clamp(MIN_CHARS, MAX_CHARS),
            escape_html,
        }
    }
}

/// Where something to mark starts and ends in a text, and which of the things searched for it is.
/// Lists of them are in the order of the text. Where some overlap, they get one mark.
pub(crate) type Found = (usize, usize, usize);

/// What is marked of a text, in order. Matches that overlap have one mark together, and there is a limit,
/// so that this does not grow with the text.
pub(crate) struct Marked {
    places: Vec<(usize, usize)>,
    most: usize,
}

impl Marked {
    pub(crate) fn new(opts: SnippetOpts<'_>) -> Self {
        let most = MAX_MARK_BYTES / (opts.pre.len() + opts.post.len()).max(1);
        Self { places: Vec::new(), most }
    }

    /// Takes the next match in `text`, which starts no earlier than the one before.
    pub(crate) fn add(&mut self, text: &str, start: usize, end: usize) {
        let end = past_marks(text, end);
        if let Some(last) = self.places.last_mut().filter(|last| start < last.1) {
            last.1 = last.1.max(end);
        } else if self.places.len() < self.most && start < end {
            self.places.push((start, end));
        }
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.places.is_empty()
    }
}

/// All of `text` with its marks.
pub(crate) fn mark_all(text: &str, marked: &Marked, opts: SnippetOpts<'_>) -> String {
    render(text, 0, text.len(), marked, opts)
}

/// Finds the piece of a text with the most different things that were searched for, and among those
/// with the most matches. It gets the matches one after another and keeps only those near the best
/// piece and near the last match, so that a long text needs no more memory than a short one.
pub(crate) struct BestPiece<'a> {
    text: &'a str,
    opts: SnippetOpts<'a>,
    ascii: bool,
    /// Up to where the characters are counted, in bytes, and how many there are.
    read: (usize, usize),
    /// The last matches, each with the characters before its start and before its end.
    recent: VecDeque<(Found, usize, usize)>,
    /// Which of them is the first that fits into a piece with the last one.
    first: usize,
    /// How often each thing is in that piece, and how many different ones.
    counts: Vec<u32>,
    different: usize,
    best: Option<Best>,
}

struct Best {
    /// How many different things and matches, and how many characters from the first to the last.
    score: (usize, usize, usize),
    first: Found,
    /// Where the last match ends, in bytes and in characters.
    end: (usize, usize),
    /// The matches that can be in a piece around it.
    beside: Vec<Found>,
}

impl<'a> BestPiece<'a> {
    /// The things searched for are numbered below `kinds`.
    pub(crate) fn new(text: &'a str, kinds: usize, opts: SnippetOpts<'a>) -> Self {
        Self {
            text,
            opts,
            ascii: text.is_ascii(),
            read: (0, 0),
            recent: VecDeque::new(),
            first: 0,
            counts: vec![0; kinds.max(1)],
            different: 0,
            best: None,
        }
    }

    /// Takes the next match, which starts no earlier than the one before.
    pub(crate) fn add(&mut self, found: Found) {
        let (start, end, kind) = found;
        let end = past_marks(self.text, end);
        let chars = |from: usize, to: usize| {
            if self.ascii {
                to - from
            } else {
                self.text[from..to].chars().count()
            }
        };
        self.read = (start, self.read.1 + chars(self.read.0, start));
        let (starts, ends, max) =
            (self.read.1, self.read.1 + chars(start, end), self.opts.max_chars);
        self.recent.push_back((found, starts, ends));
        self.different += usize::from(self.counts[kind] == 0);
        self.counts[kind] += 1;
        while self.first + 1 < self.recent.len() && ends - self.recent[self.first].1 > max {
            let left = &mut self.counts[self.recent[self.first].0 .2];
            *left -= 1;
            self.different -= usize::from(*left == 0);
            self.first += 1;
        }
        // A piece can start up to `max` characters before its first match.
        while self.first > 0 && self.recent[0].2 + max < self.recent[self.first].1 {
            self.recent.pop_front();
            self.first -= 1;
        }

        let (matches, span) = (self.recent.len() - self.first, ends - self.recent[self.first].1);
        let score = (self.different, matches, span);
        let first = self.recent[self.first].0;
        let is_better = self.best.as_ref().is_none_or(|best| {
            let (most, more, less) = best.score;
            (score.0, score.1, less) > (most, more, span)
        });
        let near = |best: &&mut Best| starts <= best.end.1 + max;
        if let Some(best) = self.best.as_mut().filter(near) {
            // It has every match up to here.
            best.beside.push(found);
            if is_better {
                (best.score, best.first, best.end) = (score, first, (end, ends));
                if best.beside.len() > 2 * self.recent.len() + 64 {
                    best.beside.drain(..best.beside.len() - self.recent.len());
                }
            }
        } else if is_better {
            let beside = self.recent.iter().map(|recent| recent.0).collect();
            self.best = Some(Best { score, first, end: (end, ends), beside });
        }
    }

    /// The best piece with its marks, or `None` without a match.
    pub(crate) fn finish(self) -> Option<String> {
        let Best { first: (start, least, _), end, beside, .. } = self.best?;
        let least = past_marks(self.text, least);
        let (from, to) = around(self.text, start, least, end.0.max(least), self.opts.max_chars);
        let mut marked = Marked::new(self.opts);
        for (start, end, _) in beside.into_iter().filter(|found| found.0 < to) {
            marked.add(self.text, start.max(from), end);
        }
        Some(render(self.text, from, to, &marked, self.opts))
    }
}

/// How `text` begins, or `None` when it is blank.
pub(crate) fn opening(text: &str, opts: SnippetOpts<'_>) -> Option<String> {
    let from = text.len() - text.trim_start().len();
    let first = text[from..].chars().next()?;
    let to = last_cut(text, from + first.len_utf8(), forward(text, from, opts.max_chars));
    Some(render(text, from, to, &Marked::new(opts), opts))
}

/// Whether the text may have a sign that HTML gives a meaning. Most have none.
/// `#` counts too: with it, `"`, `&` and `'` are one test.
#[inline]
fn may_have_html(text: &[u8]) -> bool {
    // Not 0 for a sign. `<` and `>` differ in one bit, and `"#&'` in two.
    let sign = |b: u8| u8::from(b & !5 == b'"') | u8::from(b & !2 == b'<');
    // All bytes of a piece are looked at together.
    let in_piece = |piece: &[u8; 32]| piece.iter().fold(0, |any, &b| any | sign(b)) != 0;
    text.as_chunks().0.iter().any(in_piece)
        || match text.last_chunk() {
            Some(last) => in_piece(last),
            None => text.iter().any(|&b| sign(b) != 0),
        }
}

fn push_escaped(out: &mut String, s: &str) {
    let mut from = 0;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        let entity = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#39;",
            _ => continue,
        };
        out.push_str(&s[from..i]);
        out.push_str(entity);
        from = i + 1;
    }
    out.push_str(&s[from..]);
}

#[inline(never)]
fn render_escaped(
    text: &str,
    from: usize,
    to: usize,
    marked: &Marked,
    opts: SnippetOpts<'_>,
) -> String {
    let marks = marked.places.len() * (opts.pre.len() + opts.post.len());
    let mut out = String::with_capacity(to - from + marks + 6);
    if !text[..from].trim_start().is_empty() {
        out.push_str("...");
    }
    let mut at = from;
    for &(start, end) in &marked.places {
        let end = end.min(to);
        push_escaped(&mut out, &text[at..start]);
        out.push_str(opts.pre);
        push_escaped(&mut out, &text[start..end]);
        out.push_str(opts.post);
        at = end;
    }
    push_escaped(&mut out, &text[at..to]);
    if !text[to..].trim_end().is_empty() {
        out.push_str("...");
    }
    out
}

fn render(text: &str, from: usize, to: usize, marked: &Marked, opts: SnippetOpts<'_>) -> String {
    if opts.escape_html && may_have_html(&text.as_bytes()[from..to]) {
        return render_escaped(text, from, to, marked, opts);
    }
    let marks = marked.places.len() * (opts.pre.len() + opts.post.len());
    let mut out = String::with_capacity(to - from + marks + 6);
    if !text[..from].trim_start().is_empty() {
        out.push_str("...");
    }
    let mut at = from;
    for &(start, end) in &marked.places {
        let end = end.min(to);
        out.push_str(&text[at..start]);
        out.push_str(opts.pre);
        out.push_str(&text[start..end]);
        out.push_str(opts.post);
        at = end;
    }
    out.push_str(&text[at..to]);
    if !text[to..].trim_end().is_empty() {
        out.push_str("...");
    }
    out
}

/// The piece of `max` characters at most around what stands from `start` to `end`: with some text
/// before it, from the start of a sentence where one is near, and more behind it. Where there is no
/// room for whole words, it can lose its last matches, but not the first, which ends at `least`.
fn around(text: &str, start: usize, least: usize, end: usize, max: usize) -> (usize, usize) {
    let chars = |from: usize, to: usize| text[from..to].chars().count();
    let full = forward(text, start, max);
    if full < end {
        // It does not fit, such as a very long word or phrase.
        let first = text[start..].chars().next().map_or(0, char::len_utf8);
        return (start, last_cut(text, start + first, full));
    }
    let room = max - chars(start, end);
    let behind = forward(text, end, room);
    let unused = if behind == text.len() { room - chars(end, behind) } else { 0 };
    let from = first_sentence(text, back(text, start, unused.max(room / 2)), start)
        .or_else(|| first_word(text, back(text, start, unused.max(room / 3)), start))
        .or_else(|| last_word(text, back(text, start, max - chars(start, least)), start))
        .unwrap_or(start);
    (from, last_cut(text, least, forward(text, from, max)))
}

/// The place `n` characters before `at`, or the start of the text.
fn back(text: &str, at: usize, n: usize) -> usize {
    let from = at.saturating_sub(n);
    if text.as_bytes()[from..at].is_ascii() {
        return from;
    }
    text[..at].char_indices().rev().take(n).last().map_or(at, |(i, _)| i)
}

/// The place `n` characters behind `at`, or the end of the text.
fn forward(text: &str, at: usize, n: usize) -> usize {
    let to = text.len().min(at.saturating_add(n));
    if text.as_bytes()[at..to].is_ascii() {
        return to;
    }
    text[at..].char_indices().nth(n).map_or(text.len(), |(i, _)| at + i)
}

/// Where the first sentence, line or text starts that starts from `lowest` to `at`.
fn first_sentence(text: &str, lowest: usize, at: usize) -> Option<usize> {
    let lowest = if text[..lowest].trim_start().is_empty() { 0 } else { lowest };
    let mut ended = lowest == 0;
    let mut spaced = ended;
    let mut before = None;
    for (i, c) in text[lowest..].char_indices() {
        if lowest + i > at {
            break;
        }
        match c {
            '。' | '！' | '？' | '\n' => (ended, spaced) = (true, true),
            _ if c.is_whitespace() => spaced = ended,
            '」' | '』' | '）' | '》' | '”' | '’' if ended => {}
            _ if ended && spaced => {
                // `e.g. this` and a line that was only broken go on in small letters.
                if lowest == 0 && before.is_none() || !c.is_lowercase() {
                    return Some(lowest + i);
                }
                (ended, spaced) = (false, false);
            }
            '.' | '!' | '?' | '…' => (ended, spaced) = (true, false),
            '"' | '\'' | '»' | ')' | ']' if ended => {}
            _ => ended = false,
        }
        if !c.is_whitespace() {
            before = Some(c);
        }
    }
    None
}

/// Where a text can be cut.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Cut {
    /// Inside what a reader sees as one letter.
    Never,
    /// Inside a word.
    Letter,
    /// Between signs that belong together, as in `e-mail` or an address.
    Sign,
    /// Between words.
    Word,
}

fn cut_between(before: char, next: char) -> Cut {
    if before.is_whitespace() || next.is_whitespace() {
        return Cut::Word;
    }
    if before.is_ascii() && next.is_ascii() {
        let inside = before.is_ascii_alphanumeric() && next.is_ascii_alphanumeric();
        return if inside { Cut::Letter } else { Cut::Sign };
    }
    let joins = |c| matches!(c, '\u{200d}' | '\u{1039}' | '\u{17d2}' | 'เ'..='ไ' | 'ເ'..='ໄ');
    let flag = |c| matches!(c, '\u{1f1e6}'..='\u{1f1ff}');
    if goes_on(next) || joins(before) || (flag(before) && flag(next)) {
        Cut::Never
    } else if is_word_alone(next) || (is_word_alone(before) && next.is_alphanumeric()) {
        Cut::Word
    } else if before.is_alphanumeric() && next.is_alphanumeric() {
        Cut::Letter
    } else {
        Cut::Sign
    }
}

/// Whether `c` belongs to the letter or sign before it, such as an accent of its own, a skin tone, or
/// a vowel that Thai, Lao, Burmese and Khmer write behind a letter.
fn goes_on(c: char) -> bool {
    if c.is_ascii() || c.is_whitespace() {
        return false;
    }
    match c {
        // Skin tones, Korean vowels, halfwidth Katakana voicing marks, then Thai, Lao, Burmese and Khmer.
        '\u{1f3fb}'..='\u{1f3ff}'
        | '\u{1160}'..='\u{11ff}'
        | '\u{ff9e}'
        | '\u{ff9f}'
        | 'ะ'
        | 'า'
        | 'ำ'
        | 'ๅ'
        | 'ະ'
        | 'າ'
        | 'ຳ'
        | '\u{102b}'
        | '\u{102c}'
        | '\u{1031}'
        | '\u{1038}'
        | '\u{17b6}'
        | '\u{17be}'..='\u{17c8}' => true,
        // For letters that are not ASCII, `escape_debug` escapes just those that extend others and those
        // that cannot be seen.
        _ => is_mark(c) || c.escape_debug().len() > 1,
    }
}

/// A stretch of a word in the form that is indexed, and where each letter starts in it and as written.
/// That form lacks accents, so it can be shorter or longer. A letter has all its marks with it.
#[derive(Default)]
struct Stretch {
    indexed: String,
    /// Where each letter starts in `indexed`, and in the word.
    letters: Vec<(usize, usize)>,
}

impl Stretch {
    /// A letter starts at `len`, and at `at` in the word. Signs that are not indexed, such as the Arabic
    /// tatweel, all start at one place of `indexed`. What is before them ends with the first and what is
    /// behind them starts with the last, so only those two are kept.
    fn start_letter(&mut self, len: usize, at: usize) {
        if let [.., first, last] = &mut self.letters[..] {
            if first.0 == len && last.0 == len {
                last.1 = at;
                return;
            }
        }
        self.letters.push((len, at));
    }

    /// Calls `out` for each place from `from` to `last` where one of the `parts` starts, with where it is
    /// in the word. The letters end at `end` there. Returns where to go on.
    fn search(
        &self,
        parts: &Parts<'_>,
        mut from: usize,
        last: usize,
        end: usize,
        out: &mut impl FnMut(Found),
    ) -> usize {
        let bytes = self.indexed.as_bytes();
        while from <= last && from < bytes.len() {
            // The longest one has the others in it. One for each place is enough to choose a piece, and
            // does not grow with the number of parts.
            let here = parts.of.iter().filter(|_| parts.starts[usize::from(bytes[from])]);
            let here = here.copied().find(|(_, part)| bytes[from..].starts_with(part));
            if let Some((kind, part)) = here {
                let first = self.letters.partition_point(|&(at, _)| at <= from);
                let next = self.letters.partition_point(|&(at, _)| at < from + part.len());
                let ends = self.letters.get(next).map_or(end, |letter| letter.1);
                out((self.letters[first.saturating_sub(1)].1, ends, kind));
            }
            from += 1;
        }
        from
    }

    /// Forgets the letters before the one that has `from` in it, and returns where that is then.
    fn forget(&mut self, from: usize) -> usize {
        if self.letters.is_empty() {
            return from;
        }
        let first = self.letters.partition_point(|&(at, _)| at <= from).saturating_sub(1);
        let gone = self.letters[first].0;
        if !self.indexed.is_char_boundary(gone) {
            return from;
        }
        self.indexed.drain(..gone);
        self.letters.drain(..first);
        for letter in &mut self.letters {
            letter.0 -= gone;
        }
        from - gone
    }
}

/// Parts of words to look for, as they are indexed.
pub(crate) struct Parts<'a> {
    /// Each with its number, the longest first.
    of: Vec<(usize, &'a [u8])>,
    /// Whether one of them starts with a byte.
    starts: [bool; 256],
}

impl<'a> Parts<'a> {
    pub(crate) fn new(parts: impl Iterator<Item = (usize, &'a str)>) -> Self {
        Self::from_list(parts.map(|(number, part)| (number, part.as_bytes())).collect())
    }

    /// Apart from `new`, which is compiled again for each kind of iterator.
    fn from_list(mut of: Vec<(usize, &'a [u8])>) -> Self {
        crate::sort::stable_by(&mut of, |a, b| b.1.len().cmp(&a.1.len()));
        let mut starts = [false; 256];
        for first in of.iter().filter_map(|(_, part)| part.first()) {
            starts[usize::from(*first)] = true;
        }
        Self { of, starts }
    }

    /// Calls `out` for every place in `word` where one of them starts, or only for its start, with the
    /// letters as they are written. A text without spaces can be one word, so it is read in stretches. Signs
    /// that are not indexed make a stretch no longer, so there are looks at the clock between them too.
    pub(crate) fn find_in(
        &self,
        word: &str,
        only_start: bool,
        ticks: &Ticks<'_>,
        mut out: impl FnMut(Found),
    ) {
        let longest = self.of.first().map_or(0, |(_, part)| part.len());
        let mut here = Stretch::default();
        let (mut from, mut before) = (0, None);
        for (at, c) in ticks.each(word.char_indices()) {
            let len = here.indexed.len();
            let started = here.letters.last().map_or(0, |letter| letter.0);
            let is_new = before.is_none_or(|before| cut_between(before, c) != Cut::Never);
            // A letter can have any number of marks. After very many, the next one starts another letter.
            if is_new || len - started > MAX_LETTER {
                if len > from + longest + STRETCH {
                    if only_start {
                        break;
                    }
                    ticks.look();
                    from = here.search(self, from, len - longest, at, &mut out);
                    from = here.forget(from);
                }
                let len = here.indexed.len();
                push_indexed(&mut here.indexed, c);
                // A mark can change the character before it.
                if here.indexed.len() >= len && here.indexed.is_char_boundary(len) {
                    here.start_letter(len, at);
                }
            } else {
                push_indexed(&mut here.indexed, c);
                // A combining mark can replace the previous character with a longer UTF-8 sequence.
                while here
                    .letters
                    .last()
                    .is_some_and(|&(off, _)| !here.indexed.is_char_boundary(off))
                {
                    here.letters.pop();
                }
            }
            before = Some(c);
        }
        let last = if only_start { 0 } else { here.indexed.len() };
        here.search(self, from, last, word.len(), &mut out);
    }
}

/// Whether `c` is of a script that is written without spaces, where a text can be cut anywhere.
pub(crate) fn is_word_alone(c: char) -> bool {
    matches!(c,
        '\u{0e00}'..='\u{0eff}' // Thai and Lao
        | '\u{1000}'..='\u{109f}' // Burmese
        | '\u{1780}'..='\u{17ff}' // Khmer
        | '\u{3005}'..='\u{3007}' | '\u{3041}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}' // Japanese
        | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' // Chinese
        | '\u{ff66}'..='\u{ff9f}' | '\u{20000}'..='\u{3ffff}')
}

/// Where the word that ends at `end` really ends: an accent can be a character of its own behind it.
fn past_marks(text: &str, end: usize) -> usize {
    if text.as_bytes().get(end).is_none_or(u8::is_ascii) {
        return end;
    }
    // Only the first ones of very many.
    let marks = text[end..].chars().take(MAX_LETTER).take_while(|&c| goes_on(c));
    end + marks.map(char::len_utf8).sum::<usize>()
}

/// Whether a word starts at `at`.
fn is_word_start(text: &str, at: usize) -> bool {
    let next = text[at..].chars().next().filter(|c| !c.is_whitespace());
    let before = text[..at].chars().next_back();
    next.is_some_and(|c| before.is_none_or(|b| cut_between(b, c) == Cut::Word))
}

/// The first place from `lowest` to `at` where a word starts.
fn first_word(text: &str, lowest: usize, at: usize) -> Option<usize> {
    let places = text[lowest..at].char_indices().map(|(i, _)| lowest + i);
    places.chain([at]).find(|&i| is_word_start(text, i))
}

/// The last such place.
fn last_word(text: &str, lowest: usize, at: usize) -> Option<usize> {
    let mut places = text[lowest..at].char_indices().rev().map(|(i, _)| lowest + i);
    places.find(|&i| is_word_start(text, i))
}

/// The last place from `lowest` to `most` where a word ends, without the space behind it. In a word
/// that is longer than that, the last place where a letter ends.
fn last_cut(text: &str, lowest: usize, most: usize) -> usize {
    let mut best = (Cut::Never, most);
    let mut next = text[most..].chars().next();
    let mut at = most;
    while at >= lowest {
        let Some(c) = text[..at].chars().next_back() else { break };
        let cut = next.map_or(Cut::Word, |next| cut_between(c, next));
        if cut > best.0 && !c.is_whitespace() {
            best = (cut, at);
            if best.0 == Cut::Word {
                break;
            }
        }
        next = Some(c);
        at -= c.len_utf8();
    }
    best.1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Clock;

    /// Numbers that look random and are the same in every run.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (self.0 >> 33) as usize % n
        }

        fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
            of[self.below(of.len())]
        }
    }

    /// `text` in pieces of what a reader sees as one sign, and joined with nothing between.
    const SIGNS: [&str; 23] = [
        "a",
        "Z",
        "7",
        "é",
        "e\u{301}",
        "ß",
        "漢",
        "字",
        "かき",
        "。",
        "กำ",
        "ที่",
        "เก",
        "👩🏽\u{200d}⚕\u{fe0f}",
        "🙂",
        ".",
        "! ",
        " ",
        " ",
        "\n",
        "\u{a0}",
        "-",
        "한",
    ];
    const WORDS: [&str; 13] = [
        "🇩🇪🇫🇷",
        "leave",
        "a",
        "policy",
        "Überstunden",
        "e\u{301}te\u{301}",
        "naïve",
        "24.5",
        "don't",
        "e-mail",
        "Москва",
        "🙂",
        "O(n)",
    ];

    fn best_piece(text: &str, found: &[Found], kinds: usize, opts: SnippetOpts<'_>) -> String {
        let mut best = BestPiece::new(text, kinds, opts);
        for &found in found {
            best.add(found);
        }
        best.finish().unwrap()
    }

    fn opts(max_chars: usize) -> SnippetOpts<'static> {
        SnippetOpts { pre: "⟦", post: "⟧", max_chars, escape_html: false }
    }

    /// Checks what holds for every snippet, and returns where it stands in `text`.
    fn check(text: &str, snippet: &str, max: usize) -> (usize, usize) {
        let mut open = false;
        let mut last = ' ';
        for c in snippet.chars() {
            match c {
                '⟦' => assert!(!std::mem::replace(&mut open, true), "{snippet:?}"),
                '⟧' => assert!(std::mem::replace(&mut open, false) && last != '⟦', "{snippet:?}"),
                _ => {}
            }
            last = c;
        }
        assert!(!open, "{snippet:?}");
        let plain = snippet.replace(['⟦', '⟧'], "");
        // The text can have dots of its own.
        for (front, back) in [(3, 3), (3, 0), (0, 3), (0, 0)] {
            let dots = |n: usize| if n > 0 { "..." } else { "" };
            let Some(piece) = plain.strip_prefix(dots(front)) else { continue };
            let Some(piece) = piece.strip_suffix(dots(back)) else { continue };
            for (from, _) in text.char_indices().filter(|&(i, _)| text[i..].starts_with(piece)) {
                let to = from + piece.len();
                if text[..from].trim_start().is_empty() == (front == 0)
                    && text[to..].trim_end().is_empty() == (back == 0)
                {
                    assert!(piece.chars().count() <= max, "{snippet:?}");
                    return (from, to);
                }
            }
        }
        panic!("{snippet:?} is not a piece of {text:?}");
    }

    /// Some of the words of `text`, in order.
    fn some_words(text: &str, dice: &mut Dice) -> Vec<Found> {
        let mut found = Vec::new();
        let one_in = 1 + dice.below(12);
        let clock = Clock::new(Some(0), None);
        crate::analyzer::for_each_token_span(text, &Ticks::new(&clock), |_, start, end| {
            if dice.below(one_in) == 0 {
                found.push((start, end, dice.below(3)));
            }
            true
        });
        found
    }

    #[test]
    fn snippets_of_words_are_cut_between_words() {
        let mut dice = Dice(1);
        let (mut cut, mut sentences) = (0, 0);
        for _ in 0..20_000 {
            let mut text = String::new();
            for _ in 0..dice.below(120) {
                text += dice.one(&WORDS);
                text += dice.one(&[" ", " ", " ", " ", ". ", ", ", "\n", "  "]);
            }
            let max = 24 + dice.below(200);
            let found = some_words(&text, &mut dice);
            let snippet = if found.is_empty() {
                let Some(opening) = opening(&text, opts(max)) else {
                    assert_eq!(text.trim(), "");
                    continue;
                };
                opening
            } else {
                best_piece(&text, &found, 3, opts(max))
            };
            let (from, to) = check(&text, &snippet, max);
            assert_eq!(snippet.contains('⟦'), !found.is_empty(), "{snippet:?} of {text:?}");
            assert!(
                from == 0 || text[..from].ends_with(char::is_whitespace),
                "{snippet:?} of {text:?}, {max}"
            );
            assert!(to == text.len() || text[to..].starts_with(char::is_whitespace), "{snippet:?}");
            cut += usize::from(from > 0 && to < text.len());
            sentences += usize::from(text[..from].ends_with(". "));
            if !found.is_empty() {
                let mut all = Marked::new(opts(max));
                for f in &found {
                    all.add(&text, f.0, f.1);
                }
                let whole = mark_all(&text, &all, opts(max));
                assert_eq!(check(&text, &whole, text.len()), (0, text.len()));
                assert_eq!(whole.matches('⟦').count(), found.len());
            }
        }
        assert!(cut > 5_000 && sentences > 2_000, "{cut}, {sentences}");
    }

    #[test]
    fn snippets_of_any_text_are_never_cut_inside_a_sign() {
        let mut dice = Dice(2);
        for _ in 0..20_000 {
            // Of few different signs, so that some texts have no space, or are one long word.
            let signs: Vec<&str> = (0..=dice.below(8)).map(|_| dice.one(&SIGNS)).collect();
            let pieces: Vec<&str> = (0..dice.below(300)).map(|_| dice.one(&signs)).collect();
            let text = pieces.concat();
            let max = 24 + dice.below(60);
            let mut found = some_words(&text, &mut dice);
            // A phrase, and words that lie over each other.
            if found.len() > 3 {
                let (first, last) = (found[0], found[dice.below(found.len())]);
                found.insert(0, (first.0, last.1, 0));
            }
            let snippet = if found.is_empty() {
                let Some(opening) = opening(&text, opts(max)) else { continue };
                opening
            } else {
                best_piece(&text, &found, 3, opts(max))
            };
            check(&text, &snippet, max);
            assert_eq!(snippet.contains('⟦'), !found.is_empty(), "{snippet:?} of {text:?}");
            let mut rest = snippet.replace(['⟦', '⟧'], "");
            if !text.contains('.') {
                rest = rest.replace("...", "");
            }
            // It is whole signs, but for the spaces at its ends.
            let mut whole = rest.as_str();
            while let Some(sign) = signs
                .iter()
                .flat_map(|s| [*s, s.trim_end()])
                .find(|s| whole.starts_with(*s) && !s.is_empty())
            {
                whole = &whole[sign.len()..];
            }
            let ends = ["かき", "กำ", "เก", "ที่"];
            assert!(
                whole.is_empty() || ends.iter().any(|s| signs.contains(s)),
                "{whole:?} is left of {snippet:?} of {text:?}"
            );
        }
    }

    #[test]
    fn a_snippet_starts_with_a_sentence_where_one_is_near() {
        let piece = |text: &str, word: &str, max| {
            let at = text.find(word).unwrap();
            best_piece(text, &[(at, at + word.len(), 0)], 1, opts(max))
        };
        let text = "Staff handbook, part 4. Paid leave is granted after twelve months. Ask your manager \
                    first, e.g. in the weekly talk. Unpaid leave needs a letter to the personnel office.";
        assert_eq!(
            piece(text, "manager", 60),
            "...Ask your ⟦manager⟧ first, e.g. in the weekly talk. Unpaid..."
        );
        assert_eq!(
            piece(text, "weekly", 60),
            "...e.g. in the ⟦weekly⟧ talk. Unpaid leave needs a letter to the..."
        );
        assert_eq!(piece(text, "part", 40), "Staff handbook, ⟦part⟧ 4. Paid leave is...");
        // Near the end, the room behind goes to the front.
        assert_eq!(piece(text, "office", 50), "...leave needs a letter to the personnel ⟦office⟧.");
        assert_eq!(
            piece("第一条。员工每年有二十天年假。请先问经理。", "年假", 24),
            "第一条。员工每年有二十天⟦年假⟧。请先问经理。"
        );
    }

    #[test]
    fn a_word_longer_than_the_snippet_is_cut_between_letters() {
        let long = "e\u{301}".repeat(200);
        let snippet = best_piece(&long, &[(0, long.len(), 0)], 1, opts(25));
        assert_eq!(snippet, format!("⟦{}⟧...", "e\u{301}".repeat(12)));
        let address = format!("see https://example.com/{}/leave/end now", "x".repeat(90));
        let at = address.find("leave").unwrap();
        assert_eq!(best_piece(&address, &[(at, at + 5, 0)], 1, opts(24)), "...⟦leave⟧/end now");
        assert_eq!(
            opening(&long[..300], opts(24)).unwrap(),
            format!("{}...", "e\u{301}".repeat(12))
        );
    }

    /// Words of several stretches, letter by letter, against a plain look at each place.
    #[test]
    fn parts_are_found_everywhere_in_a_huge_word() {
        // As written, and as indexed.
        const LETTERS: [(&str, &str); 6] = [
            ("a", "a"),
            ("É", "e"),
            ("e\u{301}", "e"),
            ("東", "東"),
            ("か\u{3099}", "が"),
            ("B", "b"),
        ];
        let clock = Clock::new(Some(0), None);
        let ticks = &Ticks::new(&clock);
        let mut dice = Dice(4);
        let mut found_in_all = 0;
        for round in 0..60 {
            let few = 2 + dice.below(5);
            let letters: Vec<_> =
                (0..dice.below(3 * STRETCH)).map(|_| LETTERS[dice.below(few)]).collect();
            let word: String = letters.iter().map(|l| l.0).collect();
            let long = if round % 4 == 0 { 300 } else { 6 };
            let parts: Vec<String> = (0..=dice.below(4))
                .map(|_| {
                    let from = dice.below(letters.len().max(1));
                    let len = 1 + dice.below(long);
                    letters.iter().skip(from).take(len).map(|l| l.1).collect()
                })
                .filter(|part: &String| !part.is_empty())
                .collect();
            let mut want = Vec::new();
            let indexed: String = letters.iter().map(|l| l.1).collect();
            let (mut at, mut here) = (0, 0);
            for (i, letter) in letters.iter().enumerate() {
                let fits = |part: &&String| indexed[here..].starts_with(part.as_str());
                if let Some(part) = parts.iter().filter(fits).max_by_key(|part| part.len()) {
                    let count = part.chars().count();
                    let len: usize = letters[i..i + count].iter().map(|l| l.0.len()).sum();
                    want.push((at, at + len));
                }
                at += letter.0.len();
                here += letter.1.len();
            }
            let mut found = Vec::new();
            let all = Parts::new(parts.iter().map(String::as_str).enumerate());
            all.find_in(&word, false, ticks, |f| found.push((f.0, f.1)));
            assert!(found == want, "round {round}: {} and {}", found.len(), want.len());
            found_in_all += found.len();
            found.clear();
            all.find_in(&word, true, ticks, |f| found.push((f.0, f.1)));
            assert_eq!(found, want.into_iter().filter(|f| f.0 == 0).collect::<Vec<_>>());
        }
        assert!(found_in_all > 10_000, "{found_in_all}");
    }

    /// Some belong to the letter before them, and others stand between two. The places are the same
    /// however many there are.
    #[test]
    fn signs_that_are_not_indexed_change_no_place() {
        let clock = Clock::new(Some(0), None);
        let ticks = &Ticks::new(&clock);
        let is_dropped = |c: &char| {
            let mut out = "a".to_owned();
            push_indexed(&mut out, *c);
            out == "a"
        };
        let dropped: Vec<char> = (char::MIN..=char::MAX).filter(is_dropped).collect();
        assert!(dropped.len() > 100);
        let parts = Parts::new([(0, "ab")].into_iter());
        for c in dropped {
            for count in [1, 2, 3, 70] {
                let between = c.to_string().repeat(count);
                let mut found = Vec::new();
                parts.find_in(&format!("ab{between}ab"), false, ticks, |f| found.push((f.0, f.1)));
                let belongs = cut_between('b', c) == Cut::Never;
                let ends = if belongs { 2 + between.len() } else { 2 };
                let second = 2 + between.len();
                // A joiner makes one letter of the two beside it, and both places have all of that.
                let want = if cut_between(c, 'a') == Cut::Never {
                    [(0, second + 1), (1, second + 2)]
                } else {
                    [(0, ends), (second, second + 2)]
                };
                assert_eq!(found, want, "{c:?}, {count}");
            }
        }
    }

    #[test]
    fn dropped_char_before_combining_pair_does_not_panic_on_forget() {
        let clock = Clock::new(Some(0), None);
        let ticks = &Ticks::new(&clock);
        let parts = Parts::new([(0, "xy")].into_iter());
        for pad in [4095, 4096, 4097, 4098] {
            let word = format!("{}\u{017f}\u{0640}\u{0307}bbbxy", "a".repeat(pad));
            let mut found = Vec::new();
            parts.find_in(&word, false, ticks, |f| found.push((f.0, f.1)));
            assert_eq!(found.len(), 1, "pad={pad}");
        }
    }

    #[test]
    fn a_sign_of_html_is_found_at_every_place() {
        for len in 0..70 {
            let plain = vec![b'x'; len];
            assert!(!may_have_html(&plain));
            for at in 0..len {
                for byte in 0..=255 {
                    let mut text = plain.clone();
                    text[at] = byte;
                    assert_eq!(
                        may_have_html(&text),
                        b"&<>\"'#".contains(&byte),
                        "{byte} at {at} of {len}"
                    );
                }
            }
        }
    }

    #[test]
    fn escape_html_escapes_document_text_and_keeps_tags_and_ellipsis_raw() {
        let text = r#"<script>alert("x")</script> & 'quoted'"#;
        let start = text.find("alert").unwrap();
        let end = start + "alert".len();

        let raw_opts = SnippetOpts::new(None, None, Some(180), false);
        assert_eq!(
            best_piece(text, &[(start, end, 0)], 1, raw_opts),
            r#"<script><mark>alert</mark>("x")</script> & 'quoted'"#
        );

        let esc_opts = SnippetOpts::new(None, None, Some(180), true);
        assert_eq!(
            best_piece(text, &[(start, end, 0)], 1, esc_opts),
            "&lt;script&gt;<mark>alert</mark>(&quot;x&quot;)&lt;/script&gt; &amp; &#39;quoted&#39;"
        );

        // Escaping applies inside the matched span too, while custom tags stay untouched.
        let custom = SnippetOpts::new(Some(r#"<em class="h">"#), Some("</em>"), Some(180), true);
        let amp_start = text.find('x').unwrap() - 1;
        let amp_end = text.find("'quoted'").unwrap() + "'quoted'".len();
        let mut all = Marked::new(custom);
        all.add(text, amp_start, amp_end);
        assert_eq!(
            mark_all(text, &all, custom),
            r#"&lt;script&gt;alert(<em class="h">&quot;x&quot;)&lt;/script&gt; &amp; &#39;quoted&#39;</em>"#
        );

        // Opening snippet without matches still escapes document text and leaves "..." raw.
        let long = format!("<b>a & b</b> {}", "word ".repeat(30));
        let opened = opening(&long, SnippetOpts::new(None, None, Some(24), true)).unwrap();
        assert!(opened.starts_with("&lt;b&gt;a &amp; b&lt;/b&gt; "), "{opened:?}");
        assert!(opened.ends_with("..."), "{opened:?}");
        assert!(!opened.contains("<b>"));

        // `max_chars` counts unescaped source characters, not expanded HTML entities.
        let lead = "Intro sentence here. ";
        let target = r#"<a&"'>match<a&"'>"#;
        let tail = " trailing sentence here that goes past the window.";
        let full = format!("{lead}{target}{tail}");
        let m_start = full.find("match").unwrap();
        let m_end = m_start + "match".len();
        let raw = best_piece(
            &full,
            &[(m_start, m_end, 0)],
            1,
            SnippetOpts::new(None, None, Some(24), false),
        );
        let esc = best_piece(
            &full,
            &[(m_start, m_end, 0)],
            1,
            SnippetOpts::new(None, None, Some(24), true),
        );
        // Unescaping the escaped snippet (outside <mark>/</mark>) must recover the exact raw snippet.
        let unescaped = esc
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        assert_eq!(unescaped, raw);
        assert!(esc.starts_with("...") || esc.ends_with("..."), "{esc:?}");
    }
}
