use crate::clock::{Ticks, LONG};
use crate::fold;
use crate::schema::StemmerMode;
use rust_stemmers::{Algorithm, Stemmer};
use rustc_hash::FxHasher;
use std::borrow::Cow;
use std::cell::RefCell;
use std::hash::Hasher;

thread_local! {
    static RECENT_STEMS: RefCell<RecentStems> = RefCell::default();
    static EN_STEMMER: RefCell<Stemmer> = RefCell::new(Stemmer::create(Algorithm::English));
    static EXTRA_STEMMER: RefCell<Option<(StemmerMode, Stemmer)>> = const { RefCell::new(None) };
}

/// Which rules made the words of a segment. One with another number is not opened, because a search
/// would miss words in it. Raise it with every change of the words or stems that a text gives.
///
/// `StoredDocs` still reads the documents of every earlier number, because an index can be the only place
/// that has them. So a change of `docstore.*`, `docids.bin`, `tomb_*.roar` or `l0.wal` raises the number
/// too, and the reader for the files from before it stays. `tests/formats` has an index of each number;
/// add one of the old number with the change. Format 13 raised it for the hash-chained manifest
/// generations in `manifest.json` (the segments are unchanged, and the fingerprint below is the same).
pub(crate) const WORD_RULES: u32 = 13;

/// Whether `c` is a CJK base character (Han/Kanji, Hiragana, Katakana, Halfwidth Katakana, or
/// Hangul) tokenized into overlapping character bigrams when contiguous.
///
/// Excludes punctuation and combining marks inside those Unicode blocks (such as `U+3099`/`U+309A`
/// combining voiced marks, `U+30A0` double hyphen, and `U+30FB` katakana middle dot `・`) so marks
/// stay attached to their base character and middle dots split words.
///
/// Always `false` in a browser engine without `web-cjk`.
#[inline]
pub const fn is_cjk(c: char) -> bool {
    crate::HAS_CJK
        && matches!(
            c,
            '\u{1100}'..='\u{115F}' // Hangul Choseong Jamo (starts an NFD Hangul syllable)
                | '\u{3005}'..='\u{3007}' // 々, 〆, 〇
                | '\u{3041}'..='\u{3096}' // Hiragana letters
                | '\u{309D}'..='\u{309F}' // Hiragana iteration marks & digraph
                | '\u{30A1}'..='\u{30FA}' // Katakana letters
                | '\u{30FC}'..='\u{30FF}' // Katakana prolonged sound mark ー & iteration marks
                | '\u{31F0}'..='\u{31FF}' // Katakana Phonetic Extensions
                | '\u{3400}'..='\u{4DBF}' // CJK Unified Ideographs Extension A
                | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs
                | '\u{AC00}'..='\u{D7AF}' // Hangul Syllables
                | '\u{F900}'..='\u{FAFF}' // CJK Compatibility Ideographs
                | '\u{FF66}'..='\u{FF9D}' // Halfwidth Katakana letters & prolonged sound mark (excludes ﾞ/ﾟ)
                | '\u{20000}'..='\u{3FFFF}' // CJK Unified Ideographs Extensions B–I
        )
}

#[inline]
pub(crate) fn is_cjk_start(c: char) -> bool {
    c.is_alphanumeric() && is_cjk(c)
}

/// Byte length of one CJK character cluster starting at `text[0]` (the base character plus any
/// trailing combining marks, Hangul Jungseong/Jongseong Jamo, or halfwidth Katakana voicing marks
/// `ﾞ`/`ﾟ`).
#[inline]
fn cjk_cluster_len_with(text: &str, mut check: impl FnMut(usize)) -> usize {
    let mut chars = text.char_indices();
    let Some((_, base)) = chars.next() else {
        return 0;
    };
    let hangul = matches!(base, '\u{1100}'..='\u{115F}' | '\u{AC00}'..='\u{D7AF}');
    let halfwidth_kana = matches!(base, '\u{FF66}'..='\u{FF9D}');
    for (at, c) in chars {
        check(at);
        let cont = fold::is_mark(c)
            || (hangul && matches!(c, '\u{1160}'..='\u{11FF}'))
            || (halfwidth_kana && matches!(c, '\u{FF9E}' | '\u{FF9F}'));
        if !cont {
            return at;
        }
    }
    text.len()
}

#[inline]
pub(crate) fn cjk_cluster_len(text: &str) -> usize {
    cjk_cluster_len_with(text, |_| {})
}

/// Walks one contiguous CJK run starting at `base_offset` in `text`, emitting either the single
/// unigram (if the run has 1 cluster) or overlapping character bigrams (if `>= 2` clusters).
/// `emit(start, end, continues)` receives `continues == true` for every bigram after the first in
/// the same contiguous run. Returns `(bytes_consumed, keep_going)`.
#[inline]
fn for_each_cjk_run_span(
    text: &str,
    base_offset: usize,
    mut check: impl FnMut(usize),
    mut emit: impl FnMut(usize, usize, bool) -> bool,
) -> (usize, bool) {
    let first_len = cjk_cluster_len_with(&text[base_offset..], |at| check(base_offset + at));
    let mut prev_start = base_offset;
    let mut prev_end = base_offset + first_len;
    let mut emitted_bigram = false;

    while let Some(c) = text[prev_end..].chars().next() {
        check(prev_end);
        if !is_cjk_start(c) {
            break;
        }
        let next_len = cjk_cluster_len_with(&text[prev_end..], |at| check(prev_end + at));
        let next_end = prev_end + next_len;
        let continues = emitted_bigram;
        emitted_bigram = true;
        if !emit(prev_start, next_end, continues) {
            return (next_end - base_offset, false);
        }
        prev_start = prev_end;
        prev_end = next_end;
    }

    if !emitted_bigram && !emit(base_offset, prev_end, false) {
        return (prev_end - base_offset, false);
    }
    (prev_end - base_offset, true)
}

/// Longest word that `RecentStems` keeps, in bytes.
const STEM_CACHE_WORD: usize = 23;
const STEM_CACHE_SLOTS: usize = 2048;

/// A short string without an allocation of its own.
#[derive(Clone, Copy, Default)]
struct ShortStr {
    len: u8,
    bytes: [u8; STEM_CACHE_WORD],
}

impl ShortStr {
    fn new(s: &str) -> Option<Self> {
        let mut bytes = [0; STEM_CACHE_WORD];
        bytes.get_mut(..s.len())?.copy_from_slice(s.as_bytes());
        Some(Self { len: s.len() as u8, bytes })
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

/// Words this thread has stemmed lately and their stems, one word per slot. Text repeats its words.
#[derive(Default)]
struct RecentStems {
    mode: StemmerMode,
    slots: Vec<(ShortStr, ShortStr)>,
}

impl RecentStems {
    /// The slot for `lower`, and whether its stem is there already.
    #[inline]
    fn slot(&mut self, mode: StemmerMode, lower: &str) -> (&mut (ShortStr, ShortStr), bool) {
        if self.mode != mode || self.slots.is_empty() {
            self.mode = mode;
            self.slots.clear();
            self.slots.resize(STEM_CACHE_SLOTS, Default::default());
        }
        // Words with the same slot take it from each other, and nothing more.
        let mut hasher = FxHasher::default();
        hasher.write(lower.as_bytes());
        let slot = &mut self.slots[hasher.finish() as usize % STEM_CACHE_SLOTS];
        let known = slot.0.as_bytes() == lower.as_bytes();
        (slot, known)
    }
}

fn snowball_algorithm(mode: StemmerMode) -> Option<Algorithm> {
    match mode {
        StemmerMode::English => Some(Algorithm::English),
        StemmerMode::None => None,
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Arabic => Some(Algorithm::Arabic),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Catalan => Some(Algorithm::Catalan),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Czech => Some(Algorithm::Czech),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Danish => Some(Algorithm::Danish),
        // The other one, `Dutch`, keeps `goed` and `goede` apart, and joins `gezondheid` and `zon`.
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Dutch => Some(Algorithm::DutchPorter),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Estonian => Some(Algorithm::Estonian),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Finnish => Some(Algorithm::Finnish),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::French => Some(Algorithm::French),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::German => Some(Algorithm::German),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Greek => Some(Algorithm::Greek),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Hindi => Some(Algorithm::Hindi),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Hungarian => Some(Algorithm::Hungarian),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Indonesian => Some(Algorithm::Indonesian),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Italian => Some(Algorithm::Italian),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Lithuanian => Some(Algorithm::Lithuanian),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Norwegian => Some(Algorithm::Norwegian),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Persian => Some(Algorithm::Persian),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Polish => Some(Algorithm::Polish),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Portuguese => Some(Algorithm::Portuguese),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Romanian => Some(Algorithm::Romanian),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Russian => Some(Algorithm::Russian),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Serbian => Some(Algorithm::Serbian),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Spanish => Some(Algorithm::Spanish),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Swedish => Some(Algorithm::Swedish),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Tamil => Some(Algorithm::Tamil),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Turkish => Some(Algorithm::Turkish),
        #[cfg(feature = "all-stemmers")]
        StemmerMode::Ukrainian => Some(Algorithm::Ukrainian),
        #[cfg(not(feature = "all-stemmers"))]
        _ => None,
    }
}

/// The form of a word that is indexed and searched: in lower case and without accents.
#[inline]
pub fn lowercase(text: &str) -> String {
    if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        without_accents(text)
    }
}

/// Adds `c`, a character of a word as written, to the form of it that is indexed.
pub(crate) fn push_indexed(out: &mut String, c: char) {
    if c.is_ascii_alphanumeric() {
        out.push(c.to_ascii_lowercase());
    } else {
        c.to_lowercase().for_each(|c| fold::push(out, c));
    }
}

/// Apart from the way of plain text, which stays short.
#[cold]
#[inline(never)]
fn without_accents(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    text.chars().for_each(|c| push_indexed(&mut out, c));
    // Marks alone are kept, so that every word has a text.
    if out.is_empty() {
        return text.to_owned();
    }
    out
}

/// Whether a word as it is shown differs from `indexed`, its form in the index.
#[cold]
#[inline(never)]
pub(crate) fn has_accents(written: &str, indexed: &str) -> bool {
    written != indexed && fold::shown(written) != indexed
}

/// `lowercase` of `word`, or `None` when that has more than `most` bytes. It takes no more memory than that.
pub(crate) fn lowercase_up_to(word: &str, most: usize) -> Option<String> {
    let mut out = String::new();
    for c in word.chars() {
        push_indexed(&mut out, c);
        // A mark after the last letter can still change it, but not make it longer.
        if out.len() > most {
            return None;
        }
    }
    Some(out)
}

/// `text` in lower case and otherwise as written.
#[inline]
pub(crate) fn as_typed(text: &str) -> String {
    #[cold]
    fn other(text: &str) -> String {
        text.to_lowercase()
    }
    if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        other(text)
    }
}

/// How many bytes the first character of `text` takes, or 0 when it belongs to a word.
#[cold]
fn non_word_len(text: &str) -> usize {
    text.chars().next().filter(|c| !c.is_alphanumeric()).map_or(0, char::len_utf8)
}

/// Cold path for `possessive_tail_len`, called only when the next byte is `'` or `0xE2`.
#[cold]
#[inline(never)]
fn possessive_tail_cold(after: &str) -> usize {
    let bytes = after.as_bytes();
    let apo_len = match bytes {
        [b'\'', ..] => 1,
        // UTF-8 encoding of U+2019 RIGHT SINGLE QUOTATION MARK (`’`).
        [0xE2, 0x80, 0x99, ..] => 3,
        _ => return 0,
    };
    let s_end = apo_len + 1;
    if !matches!(bytes.get(apo_len), Some(b's' | b'S')) {
        return 0;
    }
    match bytes.get(s_end) {
        None => s_end,
        Some(&b) if b < 0x80 => {
            if b.is_ascii_alphanumeric() {
                0
            } else {
                s_end
            }
        }
        Some(_) => {
            if after[s_end..].chars().next().is_some_and(fold::in_word) {
                0
            } else {
                s_end
            }
        }
    }
}

/// Byte length of a trailing possessive `'s` or `’s` (ASCII `'` or U+2019 `’`, followed by `s`/`S`
/// and end-of-text or a non-word character) immediately following a word token, or `0` if none.
#[inline]
pub(crate) fn possessive_tail_len(after: &str) -> usize {
    match after.as_bytes().first() {
        Some(b'\'' | 0xE2) => possessive_tail_cold(after),
        _ => 0,
    }
}

/// Cold ASCII-only check for trailing `'s` / `'S` at byte offset `at`.
#[cold]
#[inline(never)]
fn is_ascii_possessive_at(bytes: &[u8], at: usize) -> bool {
    matches!(bytes.get(at + 1), Some(b's' | b'S'))
        && bytes.get(at + 2).is_none_or(|b| !b.is_ascii_alphanumeric())
}

/// The words of `text` as written, paired with whether each token is physically attached to the
/// preceding token with no space or separator (either an overlapping CJK bigram or a direct
/// script transition such as `rust検索` or `検索v2`).
pub(crate) fn words_with_cont(text: &str) -> impl Iterator<Item = (&str, bool)> {
    let mut rest = text;
    let mut in_cjk = false;
    let mut prev_end = usize::MAX;
    std::iter::from_fn(move || {
        if in_cjk {
            let len1 = cjk_cluster_len(rest);
            let len2 = cjk_cluster_len(&rest[len1..]);
            let bigram = &rest[..len1 + len2];
            if rest[len1 + len2..].chars().next().is_some_and(is_cjk_start) {
                rest = &rest[len1..];
            } else {
                let end = len1 + len2;
                let tail = possessive_tail_len(&rest[end..]);
                let abs_end = text.len() - rest.len() + end;
                prev_end = if tail > 0 { usize::MAX } else { abs_end };
                rest = &rest[end + tail..];
                in_cjk = false;
            }
            return Some((bigram, true));
        }
        let bytes = rest.as_bytes();
        let start = bytes.iter().position(|b| b.is_ascii_alphanumeric() || !b.is_ascii())?;
        let len = bytes[start..].iter().position(|b| !b.is_ascii_alphanumeric());
        let end = len.map_or(bytes.len(), |len| start + len);
        if bytes.get(end).is_none_or(u8::is_ascii) {
            let word = &rest[start..end];
            let tok_start = text.len() - rest.len() + start;
            let attached = tok_start == prev_end;
            let tail = if word.is_empty() { 0 } else { possessive_tail_len(&rest[end..]) };
            prev_end = if word.is_empty() || tail > 0 {
                usize::MAX
            } else {
                text.len() - rest.len() + end
            };
            rest = &rest[end + tail..];
            return (!word.is_empty()).then_some((word, attached));
        }
        // Non-ASCII byte reached: skip leading non-alphanumeric chars (no word starts with a mark).
        let s = rest[start..].trim_start_matches(|c: char| !c.is_alphanumeric());
        let Some(first) = s.chars().next() else {
            rest = "";
            prev_end = usize::MAX;
            return None;
        };
        let tok_start = text.len() - s.len();
        let attached = tok_start == prev_end;
        if is_cjk(first) {
            let len1 = cjk_cluster_len(s);
            if s[len1..].chars().next().is_some_and(is_cjk_start) {
                let len2 = cjk_cluster_len(&s[len1..]);
                let bigram = &s[..len1 + len2];
                if s[len1 + len2..].chars().next().is_some_and(is_cjk_start) {
                    rest = &s[len1..];
                    in_cjk = true;
                } else {
                    let after = len1 + len2;
                    let tail = possessive_tail_len(&s[after..]);
                    prev_end = if tail > 0 { usize::MAX } else { tok_start + after };
                    rest = &s[after + tail..];
                }
                return Some((bigram, attached));
            }
            let word = &s[..len1];
            let tail = possessive_tail_len(&s[len1..]);
            prev_end = if tail > 0 { usize::MAX } else { tok_start + len1 };
            rest = &s[len1 + tail..];
            return Some((word, attached));
        }
        let word_end = fold::word_len_non_cjk(s);
        let word = &s[..word_end];
        let tail = if word.is_empty() { 0 } else { possessive_tail_len(&s[word_end..]) };
        prev_end = if word.is_empty() || tail > 0 { usize::MAX } else { tok_start + word_end };
        rest = &s[word_end + tail..];
        (!word.is_empty()).then_some((word, attached))
    })
}

/// The words of `text` as written.
pub fn words(text: &str) -> impl Iterator<Item = &str> {
    words_with_cont(text).map(|(word, _)| word)
}

/// The words of `text` as written, keeping each contiguous CJK run together as a single word
/// (splitting at whitespace, punctuation, and CJK/non-CJK boundaries).
pub(crate) fn words_grouped_cjk(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let bytes = rest.as_bytes();
        let start = bytes.iter().position(|b| b.is_ascii_alphanumeric() || !b.is_ascii())?;
        let len = bytes[start..].iter().position(|b| !b.is_ascii_alphanumeric());
        let end = len.map_or(bytes.len(), |len| start + len);
        if bytes.get(end).is_none_or(u8::is_ascii) {
            let word = &rest[start..end];
            let tail = if word.is_empty() { 0 } else { possessive_tail_len(&rest[end..]) };
            rest = &rest[end + tail..];
            return (!word.is_empty()).then_some(word);
        }
        // Non-ASCII byte reached: skip leading non-alphanumeric chars (no word starts with a mark).
        let s = rest[start..].trim_start_matches(|c: char| !c.is_alphanumeric());
        let Some(first) = s.chars().next() else {
            rest = "";
            return None;
        };
        if is_cjk(first) {
            let mut run_end = cjk_cluster_len(s);
            while s[run_end..].chars().next().is_some_and(is_cjk_start) {
                run_end += cjk_cluster_len(&s[run_end..]);
            }
            let word = &s[..run_end];
            let tail = possessive_tail_len(&s[run_end..]);
            rest = &s[run_end + tail..];
            return Some(word);
        }
        let word_end = fold::word_len_non_cjk(s);
        let word = &s[..word_end];
        let tail = if word.is_empty() { 0 } else { possessive_tail_len(&s[word_end..]) };
        rest = &s[word_end + tail..];
        (!word.is_empty()).then_some(word)
    })
}

/// Whether `c` is a combining mark or halfwidth Kana voicing mark that can start a cut phrase
/// fragment (e.g. `*\u{309a}くせい`, `*\u{301}abc東京`, `*ﾟﾝ`).
#[inline]
pub(crate) fn is_cut_mark(c: char) -> bool {
    fold::is_mark(c) || matches!(c, '\u{FF9E}' | '\u{FF9F}')
}

/// Splits a cut-start fragment `cut` into `(first_fragment, rest, first_attached)`:
/// - `first_fragment` is the mark-prefixed cut token (empty if `cut` starts with non-word punctuation);
/// - `rest` is the remaining slice to tokenize with `words_with_cont`;
/// - `first_attached` is `true` when no possessive tail was consumed after `first_fragment` (so the
///   first token of `rest` carries `cont = true` whenever it starts directly at `rest[0]`).
pub(crate) fn split_cut_start_marks(cut: &str) -> (&str, &str, bool) {
    let marks_len =
        cut.char_indices().find_map(|(i, c)| (!is_cut_mark(c)).then_some(i)).unwrap_or(cut.len());
    let after_marks = &cut[marks_len..];
    if after_marks.chars().next().is_some_and(is_cjk_start) {
        let c1 = cjk_cluster_len(after_marks);
        let first_end = marks_len + c1;
        if after_marks[c1..].chars().next().is_some_and(is_cjk_start) {
            // CJK run continues past the cut fragment (e.g. `*\u{309a}くせい`): the next bigram
            // starts at the CJK base inside `first_fragment` and overlaps it.
            (&cut[..first_end], after_marks, first_end > 0)
        } else {
            let tail = possessive_tail_len(&cut[first_end..]);
            (&cut[..first_end], &cut[first_end + tail..], first_end > 0 && tail == 0)
        }
    } else {
        let non_cjk_len = if cut[..marks_len].ends_with(['\u{FF9E}', '\u{FF9F}']) {
            0
        } else {
            fold::word_len_non_cjk(after_marks)
        };
        let len = marks_len + non_cjk_len;
        let tail = if len > 0 { possessive_tail_len(&cut[len..]) } else { 0 };
        (&cut[..len], &cut[len + tail..], len > 0 && tail == 0)
    }
}

/// Whether `text` contains a CJK character and tokenizes into 2 or more indexed tokens (e.g. a
/// 3+ character CJK run like `"東京都"` or `"한국어"`).
#[inline]
pub(crate) fn is_cjk_compound(text: &str) -> bool {
    !text.is_ascii() && text.chars().any(is_cjk) && words_with_cont(text).nth(1).is_some()
}

/// Number of indexed tokens `text` expands to when it is a multi-bigram CJK compound, or `1`
/// otherwise. Used by `check_size` so structured CJK compounds obey the same word/phrase limits
/// as their pre-tokenized equivalents.
#[inline]
pub(crate) fn cjk_expanded_len(text: &str) -> usize {
    if is_cjk_compound(text) {
        words_with_cont(text).count()
    } else {
        1
    }
}

/// The contiguous words of `text` as written (splitting at whitespace and punctuation while
/// keeping contiguous alphanumeric+CJK tokens such as `"東京都"` or `"Rust検索"` intact until
/// query normalization so configured synonyms can match before script-boundary splitting).
pub(crate) fn words_contiguous(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let bytes = rest.as_bytes();
        let start = bytes.iter().position(|b| b.is_ascii_alphanumeric() || !b.is_ascii())?;
        let len = bytes[start..].iter().position(|b| !b.is_ascii_alphanumeric());
        let end = len.map_or(bytes.len(), |len| start + len);
        if bytes.get(end).is_none_or(u8::is_ascii) {
            let word = &rest[start..end];
            let tail = if word.is_empty() { 0 } else { possessive_tail_len(&rest[end..]) };
            rest = &rest[end + tail..];
            return (!word.is_empty()).then_some(word);
        }
        let s = rest[start..].trim_start_matches(|c: char| !c.is_alphanumeric());
        if s.is_empty() {
            rest = "";
            return None;
        }
        let word_end = fold::word_len(s);
        let word = &s[..word_end];
        let tail = if word.is_empty() { 0 } else { possessive_tail_len(&s[word_end..]) };
        rest = &s[word_end + tail..];
        (!word.is_empty()).then_some(word)
    })
}

/// The words to search for when `text` is typed outside a phrase. A Persian verb with a half-space, as in
/// `می‌روم`, comes without its prefix, by which it would find every other verb. Texts keep the prefix as
/// a word, because as many people write a space there. Contiguous alphanumeric+CJK tokens stay grouped
/// so synonyms (including mixed-script compounds like `Rust検索`) and exclusions preserve run boundaries
/// until query normalization.
pub(crate) fn typed_words(text: &str) -> impl Iterator<Item = &str> {
    words_contiguous(text).filter(|word| {
        let after = &text[word.as_ptr().addr() - text.as_ptr().addr() + word.len()..];
        !(matches!(*word, "می" | "نمی" | "مي" | "نمي") && fold::starts_with_joined_word(after))
    })
}

/// Zero-allocation handle to the thread-local stemmer (or no-op in `StemmerMode::None`).
#[derive(Debug, Clone, Copy, Default)]
pub struct Analyzer {
    mode: StemmerMode,
}

impl Analyzer {
    #[inline]
    pub const fn new(mode: StemmerMode) -> Self {
        Self { mode }
    }

    /// Whether a word is its own stem because it is so short, or without rules for endings. Not in Serbian,
    /// where it can be in one of two scripts.
    #[inline]
    fn is_stem(self, lower: &str) -> bool {
        (lower.len() < 3 && self.mode != StemmerMode::Serbian) || self.mode == StemmerMode::None
    }

    #[inline]
    pub fn with_stem_lower<R>(&self, lower: &str, f: impl FnOnce(&str) -> R) -> R {
        if self.is_stem(lower) {
            return f(lower);
        }
        if lower.len() > STEM_CACHE_WORD {
            return self.with_new_stem(lower, f);
        }
        RECENT_STEMS.with(|cell| {
            // `f` can come back here for another word, which then goes without the cache.
            let Ok(mut recent) = cell.try_borrow_mut() else {
                return self.with_new_stem(lower, f);
            };
            let (slot, known) = recent.slot(self.mode, lower);
            if !known {
                let stem = self.with_new_stem(lower, |stem| {
                    ShortStr::new(stem).ok_or_else(|| stem.to_owned())
                });
                match stem {
                    Ok(stem) => *slot = (ShortStr::new(lower).unwrap_or_default(), stem),
                    Err(long) => return f(&long),
                }
            }
            f(std::str::from_utf8(slot.1.as_bytes()).unwrap_or(lower))
        })
    }

    fn with_new_stem<R>(self, lower: &str, f: impl FnOnce(&str) -> R) -> R {
        if self.mode == StemmerMode::English {
            return EN_STEMMER.with(|cell| {
                let st = cell.borrow();
                let stemmed = st.stem(regular(lower));
                f(stemmed.as_ref())
            });
        }
        let Some(alg) = snowball_algorithm(self.mode) else {
            return f(lower);
        };
        let word = fold::with_ending(lower, self.mode);
        // `f` can come back here, so the stemmer is free again before it runs.
        let stemmed = EXTRA_STEMMER.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.as_ref().is_none_or(|(m, _)| *m != self.mode) {
                *slot = Some((self.mode, Stemmer::create(alg)));
            }
            slot.as_ref().unwrap().1.stem(&word)
        });
        if stemmed.is_empty() {
            // Some short words in Greek and Turkish are all ending, and would all be one word.
            f(&lowercase(&word))
        } else if stemmed.is_ascii() {
            f(stemmed.as_ref())
        } else {
            f(&lowercase(&stemmed))
        }
    }

    #[inline]
    pub fn stem_lower<'a>(&self, lower: &'a str) -> Cow<'a, str> {
        if self.is_stem(lower) {
            return Cow::Borrowed(lower);
        }
        if self.mode == StemmerMode::English {
            return EN_STEMMER.with(|cell| {
                let st = cell.borrow();
                let word = regular(lower);
                match st.stem(word) {
                    Cow::Borrowed(s) if s.len() == word.len() => Cow::Borrowed(word),
                    Cow::Borrowed(s) => Cow::Owned(s.to_owned()),
                    Cow::Owned(o) => Cow::Owned(o),
                }
            });
        }
        Cow::Owned(self.with_new_stem(lower, str::to_owned))
    }

    #[inline]
    pub fn stem_owned(&self, raw: &str) -> String {
        self.stem_lower(&lowercase(raw)).into_owned()
    }

    /// Cold non-ASCII token path hoisted out of the hot ASCII tokenizer loops so English/ASCII
    /// indexing pays zero extra instructions or register pressure. `pos` is `(logical_pos << 2)`;
    /// bit 0 (`cont_prev`) marks tokens physically attached to the previous token, and bit 1
    /// (`cont_next`) marks tokens physically followed by another attached token. Returns
    /// `Some((next_i, next_pos))` when tokens were emitted, consuming any physically-attached
    /// script-transition chain (e.g. `rust検索v2`).
    #[cold]
    #[inline(never)]
    fn tokenize_non_ascii<const POSSESSIVE: bool, F>(
        text: &str,
        start: usize,
        i: usize,
        mut pos: u32,
        cb: &mut F,
    ) -> Option<(usize, u32)>
    where
        F: FnMut(&str, u32, Option<&str>),
    {
        let mut cur;
        let mut attached;
        if text[i..].chars().next().is_some_and(is_cjk_start) {
            if i > start {
                let prefix = &text[start..i];
                cb(&prefix.to_ascii_lowercase(), pos | 2, None);
                pos += 4;
                cur = i;
                attached = true;
            } else {
                cur = start;
                attached = false;
            }
        } else {
            let word_len = fold::word_len_non_cjk(&text[start..]);
            if start + word_len <= i {
                return None;
            }
            let word = &text[start..start + word_len];
            cur = start + word_len;
            let cont_next = text[cur..].chars().next().is_some_and(char::is_alphanumeric);
            cb(&lowercase(word), pos | (u32::from(cont_next) << 1), Some(word));
            pos += 4;
            attached = true;
        }

        while let Some(c) = text[cur..].chars().next() {
            if !c.is_alphanumeric() {
                break;
            }
            if is_cjk(c) {
                let mut first = true;
                let (consumed, _) = for_each_cjk_run_span(
                    text,
                    cur,
                    |_| {},
                    |from, to, continues| {
                        let tok = &text[from..to];
                        let cont_prev = continues || (first && attached);
                        let cont_next =
                            text[to..].chars().next().is_some_and(char::is_alphanumeric);
                        first = false;
                        cb(
                            &lowercase(tok),
                            pos | (u32::from(cont_next) << 1) | u32::from(cont_prev),
                            Some(tok),
                        );
                        pos += 4;
                        true
                    },
                );
                cur += consumed;
                attached = true;
            } else {
                let word_len = fold::word_len_non_cjk(&text[cur..]);
                if word_len == 0 {
                    break;
                }
                let word = &text[cur..cur + word_len];
                let written = (!word.is_ascii()).then_some(word);
                cur += word_len;
                let cont_next = text[cur..].chars().next().is_some_and(char::is_alphanumeric);
                cb(
                    &lowercase(word),
                    pos | (u32::from(cont_next) << 1) | u32::from(attached),
                    written,
                );
                pos += 4;
                attached = true;
            }
        }

        let next_i = if POSSESSIVE { cur + possessive_tail_len(&text[cur..]) } else { cur };
        Some((next_i, pos))
    }

    /// Zero-allocation single-pass ASCII fast-path tokenizer yielding lowercased surface tokens
    /// and logical 0-based positions (`0, 1, 2, ...`) without invoking the stemmer
    /// (only words with bytes >= 0x80 take longer, and come with how they are written).
    #[inline]
    pub fn tokenize_raw_lower<F>(text: &str, mut cb: F)
    where
        F: FnMut(&str, u32, Option<&str>),
    {
        Self::tokenize_raw_lower_packed(text, |lower, packed, written| {
            cb(lower, packed >> 2, written);
        });
    }

    /// Internal indexing fast-path tokenizer yielding lowercased surface tokens and packed
    /// positions `(logical_pos << 2) | (cont_next << 1) | cont_prev` without invoking the stemmer.
    #[inline]
    pub(crate) fn tokenize_raw_lower_packed<F>(text: &str, mut cb: F)
    where
        F: FnMut(&str, u32, Option<&str>),
    {
        let bytes = text.as_bytes();
        if memchr::memchr2(b'\'', 0xE2, bytes).is_some() {
            Self::tokenize_raw_lower_possessive(text, cb);
            return;
        }
        let len = bytes.len();
        let mut i = 0usize;
        let mut pos = 0u32;
        let mut buf = [0u8; 64];
        let mut long_buf = String::new();

        'words: while i < len {
            let mut b = bytes[i];
            while !b.is_ascii_alphanumeric() {
                if b >= 0x80 {
                    match non_word_len(&text[i..]) {
                        0 => break,
                        n => i += n - 1,
                    }
                }
                i += 1;
                if i >= len {
                    return;
                }
                b = bytes[i];
            }
            let start = i;
            while i < len {
                let c = bytes[i];
                if c >= 0x80 {
                    if let Some((next_i, next_pos)) =
                        Self::tokenize_non_ascii::<false, _>(text, start, i, pos, &mut cb)
                    {
                        i = next_i;
                        pos = next_pos;
                        continue 'words;
                    }
                    break;
                }
                if !c.is_ascii_alphanumeric() {
                    break;
                }
                i += 1;
            }
            let tok_len = i - start;
            if tok_len <= buf.len() {
                for (dst, &src) in buf[..tok_len].iter_mut().zip(&bytes[start..i]) {
                    *dst = src.to_ascii_lowercase();
                }
                #[expect(
                    unsafe_code,
                    reason = "all bytes in slice verified < 0x80 so lowercased bytes are valid UTF-8"
                )]
                let lower = unsafe { std::str::from_utf8_unchecked(&buf[..tok_len]) };
                cb(lower, pos, None);
            } else {
                long_buf.clear();
                for &src in &bytes[start..i] {
                    long_buf.push(src.to_ascii_lowercase() as char);
                }
                cb(&long_buf, pos, None);
            }
            pos += 4;
        }
    }

    #[cold]
    #[inline(never)]
    fn tokenize_raw_lower_possessive<F>(text: &str, mut cb: F)
    where
        F: FnMut(&str, u32, Option<&str>),
    {
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut pos = 0u32;
        let mut buf = [0u8; 64];
        let mut long_buf = String::new();

        'words: while i < len {
            let mut b = bytes[i];
            while !b.is_ascii_alphanumeric() {
                if b >= 0x80 {
                    match non_word_len(&text[i..]) {
                        0 => break,
                        n => i += n - 1,
                    }
                }
                i += 1;
                if i >= len {
                    return;
                }
                b = bytes[i];
            }
            let start = i;
            while i < len {
                let c = bytes[i];
                if c >= 0x80 {
                    if let Some((next_i, next_pos)) =
                        Self::tokenize_non_ascii::<true, _>(text, start, i, pos, &mut cb)
                    {
                        i = next_i;
                        pos = next_pos;
                        continue 'words;
                    }
                    break;
                }
                if !c.is_ascii_alphanumeric() {
                    break;
                }
                i += 1;
            }
            let tok_len = i - start;
            if tok_len <= buf.len() {
                for (dst, &src) in buf[..tok_len].iter_mut().zip(&bytes[start..i]) {
                    *dst = src.to_ascii_lowercase();
                }
                #[expect(
                    unsafe_code,
                    reason = "all bytes in slice verified < 0x80 so lowercased bytes are valid UTF-8"
                )]
                let lower = unsafe { std::str::from_utf8_unchecked(&buf[..tok_len]) };
                cb(lower, pos, None);
            } else {
                long_buf.clear();
                for &src in &bytes[start..i] {
                    long_buf.push(src.to_ascii_lowercase() as char);
                }
                cb(&long_buf, pos, None);
            }
            if i < len && matches!(bytes[i], b'\'' | 0xE2) {
                i += possessive_tail_cold(&text[i..]);
            }
            pos += 4;
        }
    }

    /// Tokenize and yield `(surface_lower, stem, position)`.
    #[inline]
    pub fn tokenize_for_each<F>(&self, text: &str, mut cb: F)
    where
        F: FnMut(&str, &str, u32),
    {
        Self::tokenize_raw_lower(text, |lower, pos, _| {
            self.with_stem_lower(lower, |stem| cb(lower, stem, pos));
        });
    }
}

/// English plurals that no ending gives, in order, each with its singular. `bases`, `axes` and `media`
/// are left out, because they are also of `base` and `axe`, or a word of their own.
const IRREGULAR_PLURALS: [(&str, &str); 46] = [
    ("analyses", "analysis"),
    ("antennae", "antenna"),
    ("appendices", "appendix"),
    ("bacteria", "bacterium"),
    ("calves", "calf"),
    ("children", "child"),
    ("crises", "crisis"),
    ("criteria", "criterion"),
    ("curricula", "curriculum"),
    ("diagnoses", "diagnosis"),
    ("elves", "elf"),
    ("emphases", "emphasis"),
    ("feet", "foot"),
    ("fungi", "fungus"),
    ("geese", "goose"),
    ("halves", "half"),
    ("hypotheses", "hypothesis"),
    ("indices", "index"),
    ("knives", "knife"),
    ("larvae", "larva"),
    ("loaves", "loaf"),
    ("matrices", "matrix"),
    ("men", "man"),
    ("mice", "mouse"),
    ("nuclei", "nucleus"),
    ("oases", "oasis"),
    ("ova", "ovum"),
    ("oxen", "ox"),
    ("parentheses", "parenthesis"),
    ("people", "person"),
    ("phenomena", "phenomenon"),
    ("radii", "radius"),
    ("scarves", "scarf"),
    ("selves", "self"),
    ("shelves", "shelf"),
    ("stimuli", "stimulus"),
    ("syllabi", "syllabus"),
    ("syntheses", "synthesis"),
    ("teeth", "tooth"),
    ("theses", "thesis"),
    ("thieves", "thief"),
    ("vertebrae", "vertebra"),
    ("vertices", "vertex"),
    ("wives", "wife"),
    ("wolves", "wolf"),
    ("women", "woman"),
];

/// The singular of an irregular plural, or `lower` itself.
fn regular(lower: &str) -> &str {
    let at = IRREGULAR_PLURALS.binary_search_by(|(plural, _)| (*plural).cmp(lower));
    at.map_or(lower, |i| IRREGULAR_PLURALS[i].1)
}

/// Whether `lower` is an irregular English plural.
pub(crate) fn is_irregular_plural(lower: &str) -> bool {
    regular(lower) != lower
}

/// The singulars of the irregular English plurals that start with `typed` and are longer.
pub(crate) fn irregular_singulars(typed: &str) -> impl Iterator<Item = &'static str> + '_ {
    let first = IRREGULAR_PLURALS.partition_point(|(plural, _)| *plural <= typed);
    let plurals = IRREGULAR_PLURALS[first..].iter();
    plurals.take_while(move |(plural, _)| plural.starts_with(typed)).map(|(_, one)| *one)
}

/// Exact O(L) Optimal String Alignment distance check for `max_dist == 1`.
#[inline]
fn damerau_dist_1(ab: &[u8], bb: &[u8]) -> Option<u8> {
    let alen = ab.len();
    let blen = bb.len();
    let min_len = alen.min(blen);
    let mut i = 0usize;
    while i < min_len && ab[i] == bb[i] {
        i += 1;
    }
    if i == alen && i == blen {
        return Some(0);
    }
    if alen == blen {
        // Substitution or adjacent transposition
        if ab[i + 1..] == bb[i + 1..] {
            return Some(1);
        }
        if i + 1 < alen && ab[i] == bb[i + 1] && ab[i + 1] == bb[i] && ab[i + 2..] == bb[i + 2..] {
            return Some(1);
        }
        return None;
    }
    if alen == blen + 1 {
        return (ab[i + 1..] == bb[i..]).then_some(1);
    }
    if blen == alen + 1 {
        return (ab[i..] == bb[i + 1..]).then_some(1);
    }
    None
}

#[inline]
fn ascii_char_mask(bytes: &[u8]) -> u64 {
    let mut m = 0u64;
    for &b in bytes {
        m |= 1u64 << (b & 63);
    }
    m
}

/// Bounded Optimal String Alignment (Damerau-Levenshtein) distance with O(L) dist-1 fast path.
#[inline]
pub fn damerau_levenshtein_bounded(a: &str, b: &str, max_dist: u8) -> Option<u8> {
    byte_edits_bounded(a.as_bytes(), b.as_bytes(), max_dist)
}

/// `damerau_levenshtein_bounded`, for words that are not checked to be text.
#[inline]
pub(crate) fn byte_edits_bounded(ab: &[u8], bb: &[u8], max_dist: u8) -> Option<u8> {
    let max_dist = max_dist.min(2);
    let alen = ab.len();
    let blen = bb.len();
    let md = max_dist as usize;
    if alen.abs_diff(blen) > md {
        return None;
    }
    if ab == bb {
        return Some(0);
    }
    if max_dist == 1 {
        return damerau_dist_1(ab, bb);
    }
    if alen > 63 || blen > 63 {
        return None;
    }

    let ma = ascii_char_mask(ab);
    let mb = ascii_char_mask(bb);
    if (ma & !mb).count_ones() > u32::from(max_dist)
        || (mb & !ma).count_ones() > u32::from(max_dist)
    {
        return None;
    }

    let mut prev2 = [0u8; 64];
    let mut prev1 = [0u8; 64];
    let mut curr = [0u8; 64];
    for (j, slot) in prev1.iter_mut().enumerate().take(blen + 1) {
        *slot = j as u8;
    }
    for i in 1..=alen {
        let j_lo = i.saturating_sub(md).max(1);
        let j_hi = (i + md).min(blen);
        curr[0] = i as u8;
        if j_lo > 1 {
            curr[j_lo - 1] = max_dist + 1;
        }
        let mut row_min = max_dist + 1;
        for j in j_lo..=j_hi {
            let cost = u8::from(ab[i - 1] != bb[j - 1]);
            let up = if j <= i - 1 + md { prev1[j] } else { max_dist + 1 };
            let mut val = (up + 1).min(curr[j - 1] + 1).min(prev1[j - 1] + cost);
            if i > 1 && j > 1 && ab[i - 1] == bb[j - 2] && ab[i - 2] == bb[j - 1] {
                val = val.min(prev2[j - 2] + 1);
            }
            curr[j] = val;
            if val < row_min {
                row_min = val;
            }
        }
        if j_hi < blen {
            curr[j_hi + 1] = max_dist + 1;
        }
        if (row_min as usize) > md {
            return None;
        }
        prev2[..=blen].copy_from_slice(&prev1[..=blen]);
        prev1[..=blen].copy_from_slice(&curr[..=blen]);
    }
    let d = prev1[blen];
    (d <= max_dist).then_some(d)
}

/// The highest bit of each byte that is a letter or a digit, for eight bytes of ASCII.
#[inline]
const fn alphanumeric(eight: u64) -> u64 {
    const ONES: u64 = u64::MAX / 255;
    // No byte of ASCII reaches the next one with what is added here.
    const fn from(eight: u64, first: u8) -> u64 {
        eight + ONES * (0x80 - first as u64)
    }
    let small = eight | (ONES * 0x20);
    let letter = from(small, b'a') & !from(small, b'z' + 1);
    let digit = from(eight, b'0') & !from(eight, b'9' + 1);
    (letter | digit) & (ONES * 0x80)
}

/// Counts tokens in an ASCII string using 8-byte SWAR (matching `tokenize_raw_lower` and
/// `for_each_token_span` identically, including possessive `'s` stripping).
#[inline]
pub(crate) fn count_ascii_tokens(text: &str) -> u32 {
    debug_assert!(text.is_ascii());
    let bytes = text.as_bytes();
    let (eights, rest) = bytes.as_chunks::<8>();
    let mut last = [0; 8];
    last[..rest.len()].copy_from_slice(rest);
    if memchr::memchr(b'\'', bytes).is_none() {
        let (mut count, mut before) = (0u32, 0u64);
        for eight in eights.iter().chain([&last]) {
            let inside = alphanumeric(u64::from_le_bytes(*eight));
            // Each transition from non-alphanumeric to alphanumeric starts one token.
            let starts = inside & !(inside << 8 | before);
            before = inside >> 56;
            count += starts.count_ones();
        }
        return count;
    }
    count_ascii_tokens_possessive(bytes)
}

#[cold]
#[inline(never)]
fn count_ascii_tokens_possessive(bytes: &[u8]) -> u32 {
    let (eights, rest) = bytes.as_chunks::<8>();
    let mut last = [0; 8];
    last[..rest.len()].copy_from_slice(rest);
    let (mut count, mut in_tok, mut before, mut skip_possessive) = (0u32, false, 0u64, false);
    for (n, eight) in eights.iter().chain([&last]).enumerate() {
        let inside = alphanumeric(u64::from_le_bytes(*eight));
        let mut turns = inside ^ (inside << 8 | before);
        before = inside >> 56;
        while turns != 0 {
            let at = n * 8 + turns.trailing_zeros() as usize / 8;
            turns &= turns - 1;
            if in_tok {
                if skip_possessive {
                    skip_possessive = false;
                } else {
                    count += 1;
                    if bytes.get(at) == Some(&b'\'') && is_ascii_possessive_at(bytes, at) {
                        skip_possessive = true;
                    }
                }
            }
            in_tok = !in_tok;
        }
    }
    count
}

/// ASCII 8-byte SWAR token-span loop, specialized on whether `text` contains `'`.
#[inline]
fn for_each_ascii_span<const CHECK_POSSESSIVE: bool>(
    bytes: &[u8],
    ticks: &Ticks<'_>,
    mut cb: impl FnMut(usize, usize, usize) -> bool,
) {
    let mut tok_idx = 0usize;
    let mut next = LONG;
    // Eight bytes at a time: where a word starts or ends, a letter or digit has another sign beside it.
    let (eights, rest) = bytes.as_chunks::<8>();
    let mut last = [0; 8];
    last[..rest.len()].copy_from_slice(rest);
    let (mut start, mut in_tok, mut before, mut skip_possessive) = (0, false, 0, false);
    for (n, eight) in eights.iter().chain([&last]).enumerate() {
        let inside = alphanumeric(u64::from_le_bytes(*eight));
        let mut turns = inside ^ (inside << 8 | before);
        before = inside >> 56;
        while turns != 0 {
            let at = n * 8 + turns.trailing_zeros() as usize / 8;
            turns &= turns - 1;
            if in_tok {
                if CHECK_POSSESSIVE && skip_possessive {
                    skip_possessive = false;
                } else {
                    if at >= next {
                        next = at + LONG;
                        ticks.look();
                    }
                    if !cb(tok_idx, start, at) {
                        return;
                    }
                    tok_idx += 2;
                    if CHECK_POSSESSIVE
                        && bytes.get(at) == Some(&b'\'')
                        && is_ascii_possessive_at(bytes, at)
                    {
                        skip_possessive = true;
                    }
                }
            }
            start = at;
            in_tok = !in_tok;
        }
    }
}

/// Walks alphanumeric token byte spans `(tok_idx, start_byte, end_byte)` in `text` (fast ASCII
/// path + Unicode fallback), stopping early if `cb` returns `false`.
#[inline]
pub(crate) fn for_each_token_span(
    text: &str,
    ticks: &Ticks<'_>,
    mut cb: impl FnMut(usize, usize, usize) -> bool,
) {
    // It took a while to unpack.
    if text.len() > LONG {
        ticks.look();
    }
    if text.is_ascii() {
        let bytes = text.as_bytes();
        if memchr::memchr(b'\'', bytes).is_none() {
            for_each_ascii_span::<false>(bytes, ticks, cb);
        } else {
            for_each_ascii_span::<true>(bytes, ticks, cb);
        }
    } else {
        let mut tok_idx = 0usize;
        let mut next = LONG;
        let mut check = |at| {
            if at >= next {
                next = at + LONG;
                ticks.look();
            }
        };
        let mut rest = text;
        let mut prev_end = usize::MAX;
        while let Some(c) = rest.chars().next() {
            let start = text.len() - rest.len();
            check(start);
            if !c.is_alphanumeric() {
                rest = &rest[c.len_utf8()..];
                continue;
            }
            let attached = start == prev_end;
            if is_cjk(c) {
                let mut first = true;
                let (consumed, keep_going) =
                    for_each_cjk_run_span(text, start, &mut check, |from, to, continues| {
                        let cont = continues || (first && attached);
                        first = false;
                        let go = cb((tok_idx << 1) | usize::from(cont), from, to);
                        tok_idx += 1;
                        go
                    });
                if !keep_going {
                    return;
                }
                let tail = possessive_tail_len(&rest[consumed..]);
                prev_end = if tail > 0 { usize::MAX } else { start + consumed };
                rest = &rest[consumed + tail..];
                continue;
            }
            let len = fold::word_len_non_cjk_with(rest, |at| check(start + at));
            if !cb((tok_idx << 1) | usize::from(attached), start, start + len) {
                return;
            }
            tok_idx += 1;
            let tail = possessive_tail_len(&rest[len..]);
            prev_end = if tail > 0 { usize::MAX } else { start + len };
            rest = &rest[len + tail..];
        }
    }
}

/// Calls `f` with the form of `token` that is indexed. A short ASCII token needs no allocation.
#[inline]
pub(crate) fn with_lower<R>(token: &str, f: impl FnOnce(&str) -> R) -> R {
    let mut buf = [0u8; 64];
    match buf.get_mut(..token.len()) {
        Some(buf) if token.is_ascii() => {
            buf.copy_from_slice(token.as_bytes());
            buf.make_ascii_lowercase();
            #[expect(unsafe_code, reason = "an ASCII token in lower case is valid UTF-8")]
            f(unsafe { std::str::from_utf8_unchecked(buf) })
        }
        _ => f(&without_accents(token)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Clock;
    use crate::fold::in_word;

    /// Every order of three pieces, so each stands first, last, beside a letter and beside a space.
    #[test]
    fn other_words_or_stems_get_a_new_number() {
        let text = "Children's running shoes, children RAN; ran-in 24h 3.5 e-mail o'clock état \
                    Équipées naïve straße STRASSE Ελλάδα 東京都 mice geese criteria indices leaves \
                    policies policy's universities relational x2 a_b foo.bar trabajadores niños";
        let mut hasher = crc32fast::Hasher::new();
        for mode in [StemmerMode::English, StemmerMode::None, StemmerMode::Spanish] {
            let analyzer = Analyzer::new(mode);
            Analyzer::tokenize_raw_lower_packed(text, |word, at, _| {
                hasher.update(word.as_bytes());
                hasher.update(&at.to_le_bytes());
                analyzer.with_stem_lower(word, |stem| hasher.update(stem.as_bytes()));
            });
        }
        // Words with endings of every language, and those that `fold` changes for the rules of one.
        for (mode, text) in [
            (StemmerMode::Arabic, "المدينة الكتب كِتَاب أحمد والعالم"),
            (StemmerMode::Catalan, "col·lecció gats universitats sabates ràpidament"),
            (StemmerMode::Czech, "městům nejlepších knihách"),
            (StemmerMode::Danish, "hænderne størrelser venlighed"),
            (StemmerMode::Dutch, "mogelijkheden goede geïnteresseerd"),
            (StemmerMode::English, "university international organic adding archaeologists"),
            (StemmerMode::Estonian, "raamatud lastele võimalused luua"),
            (StemmerMode::Finnish, "taloissamme järvellä kysymyksiä 100"),
            (StemmerMode::French, "élèves généralement chevaux nationalité bijoux"),
            (
                StemmerMode::German,
                "ausgeuebt Baeuerin Europaeer Mueller Häuser neuer Quelle treuebonus bietet Regeln",
            ),
            (StemmerMode::Greek, "ανθρώπους θάλασσες καλύτερος ίδιο"),
            (StemmerMode::Hindi, "हिन्दी पाँच फ़िल्म लड़कियों किताबें पढ़ना"),
            (StemmerMode::Hungarian, "könyvként házból emberekért asztalánál"),
            (StemmerMode::Indonesian, "permainan bermain melakukan terbaik"),
            (StemmerMode::Italian, "città velocemente nazionali"),
            (StemmerMode::Lithuanian, "knygų geriausias vaikams"),
            (StemmerMode::Norwegian, "bøkene hyggelige størrelser"),
            (StemmerMode::Persian, "کتاب‌ها اخبار رئیس شده‌است"),
            (StemmerMode::Polish, "książkami możliwości wydają"),
            (StemmerMode::Portuguese, "informações rapidamente cidadãos"),
            (StemmerMode::Romanian, "posibilităţi lucrează română frumoşi"),
            (StemmerMode::Russian, "ёлками книгами красивейший"),
            (StemmerMode::Serbian, "књигама knjigama аутомобила у играч igrač"),
            (StemmerMode::Spanish, "participación canciones"),
            (StemmerMode::Swedish, "möjligheter flickorna vänlighet priset"),
            (StemmerMode::Tamil, "புத்தகங்கள் வீடுகளில்"),
            (StemmerMode::Turkish, "kitapları gelmiş evlerimizden aldım leri"),
            (StemmerMode::Ukrainian, "книгами дитини найкращих об'єкти обʼєкт"),
        ] {
            let analyzer = Analyzer::new(mode);
            words(text).for_each(|word| hasher.update(analyzer.stem_owned(word).as_bytes()));
        }
        // When this fails, raise `WORD_RULES` and put the new pair here.
        assert_eq!((WORD_RULES, hasher.finalize()), (13, 270_192_304));
    }

    #[test]
    fn words_beside_other_scripts_are_those_of_a_plain_unicode_split() {
        let long = "Ab9".repeat(30);
        let scripts = "|,|-|Plain|7|É|é|İstanbul|ıI|ΟΔΟΣ|Σ|ς|e\u{301}|\u{301}|naïve|x²|٣|漢字|かな|。|🙂|👩‍⚕️|’|—|\u{a0}|ß|\u{fb01}";
        let pieces: Vec<&str> = scripts.split('|').chain([" ", &long]).collect();
        let clock = Clock::new(Some(0), None);
        let reference = |text: &str| -> Vec<String> {
            let mut out = Vec::new();
            for chunk in text
                .split(|c: char| !in_word(c))
                .map(|w| w.trim_start_matches(|c: char| !c.is_alphanumeric()))
                .filter(|w| !w.is_empty())
            {
                let mut rest = chunk;
                while let Some(c) = rest.chars().next() {
                    if is_cjk_start(c) {
                        let (consumed, _) = for_each_cjk_run_span(
                            rest,
                            0,
                            |_| {},
                            |from, to, _| {
                                out.push(lowercase(&rest[from..to]));
                                true
                            },
                        );
                        rest = &rest[consumed..];
                    } else {
                        let end = rest
                            .char_indices()
                            .find_map(|(i, ch)| is_cjk_start(ch).then_some(i))
                            .unwrap_or(rest.len());
                        out.push(lowercase(&rest[..end]));
                        rest = &rest[end..];
                    }
                }
            }
            out
        };
        for a in &pieces {
            for b in &pieces {
                for c in &pieces {
                    let text = format!("{a}{b}{c}");
                    let want = reference(&text);
                    let from_words: Vec<(String, bool)> =
                        words_with_cont(&text).map(|(w, cont)| (lowercase(w), cont)).collect();
                    assert_eq!(
                        from_words.iter().map(|(w, _)| w.as_str()).collect::<Vec<_>>(),
                        want,
                        "words({text:?})"
                    );
                    let mut got = Vec::new();
                    Analyzer::tokenize_raw_lower_packed(&text, |word, pos, _| {
                        let idx = (pos >> 2) as usize;
                        assert_eq!(idx, got.len(), "{text:?}");
                        assert_eq!((pos & 1) != 0, from_words[idx].1, "cont({text:?})");
                        got.push(word.to_owned());
                    });
                    assert_eq!(got, want, "tokenize_raw_lower_packed({text:?})");
                    let mut got_pub = Vec::new();
                    Analyzer::tokenize_raw_lower(&text, |word, pos, _| {
                        assert_eq!(pos as usize, got_pub.len(), "pub pos({text:?})");
                        got_pub.push(word.to_owned());
                    });
                    assert_eq!(got_pub, want, "tokenize_raw_lower({text:?})");
                    let mut spans = Vec::new();
                    for_each_token_span(&text, &Ticks::new(&clock), |at, start, end| {
                        let idx = at >> 1;
                        assert_eq!(idx, spans.len(), "{text:?}");
                        assert_eq!((at & 1) != 0, from_words[idx].1, "span cont({text:?})");
                        spans.push(lowercase(&text[start..end]));
                        true
                    });
                    assert_eq!(spans, want, "for_each_token_span({text:?})");
                }
            }
        }
    }

    #[test]
    fn cjk_bigrams_and_mixed_boundaries_are_consistent_across_tokenizers() {
        // Basic script classification checks.
        for c in ['東', '京', '㐀', '\u{f900}', 'あ', 'ん', 'ア', 'ー', '々', 'ｶ', '서', '울', '한']
        {
            assert!(is_cjk(c), "expected is_cjk({c:?}) == true");
        }
        for c in [
            'a', 'Z', '0', 'é', 'Д', 'α', 'ع', 'क', 'ก', '・', '。', '\u{3099}', '\u{309a}',
            '\u{ff9e}', '\u{ff9f}',
        ] {
            assert!(!is_cjk(c), "expected is_cjk({c:?}) == false");
        }

        let cases: &[(&str, &[&str])] = &[
            // Single CJK character emits a unigram.
            ("茶", &["茶"]),
            ("東", &["東"]),
            ("あ", &["あ"]),
            ("ア", &["ア"]),
            ("한", &["한"]),
            ("か\u{3099}", &["が"]),
            // 2-character runs emit a single bigram.
            ("東京", &["東京"]),
            ("検索", &["検索"]),
            ("한국", &["한국"]),
            ("人々", &["人々"]),
            // Multi-character CJK runs emit overlapping bigrams.
            ("検索結果", &["検索", "索結", "結果"]),
            ("東京タワー", &["東京", "京タ", "タワ", "ワー"]),
            ("検索エンジン", &["検索", "索エ", "エン", "ンジ", "ジン"]),
            ("서울특별시", &["서울", "울특", "특별", "별시"]),
            ("ひらがなカタカナ", &["ひら", "らが", "がな", "なカ", "カタ", "タカ", "カナ"]),
            ("ｶﾀｶﾅ", &["ｶﾀ", "ﾀｶ", "ｶﾅ"]),
            // Halfwidth Katakana voicing marks (ﾞ/ﾟ) stay attached to their preceding Kana.
            ("ﾊﾟﾝ", &["ﾊﾟﾝ"]),
            ("ﾎﾟﾝ", &["ﾎﾟﾝ"]),
            ("ﾊﾟﾝﾀﾞ", &["ﾊﾟﾝ", "ﾝﾀﾞ"]),
            // Katakana middle dot splits runs.
            ("サーチ・エンジン", &["サー", "ーチ", "エン", "ンジ", "ジン"]),
            // Mixed Latin, CJK, and digits split cleanly at script boundaries.
            ("Rust検索エンジンv2", &["rust", "検索", "索エ", "エン", "ンジ", "ジン", "v2"]),
            ("café東京123", &["cafe", "東京", "123"]),
            ("v1茶v2", &["v1", "茶", "v2"]),
            ("Größe 茶", &["grosse", "茶"]),
            // Combining marks on Kana and NFD Hangul Jamo stay attached to their base cluster.
            ("東京か\u{3099}く", &["東京", "京が", "がく"]),
            ("\u{1112}\u{1161}\u{11ab}국어", &["한국", "국어"]),
            ("하\u{11ab}국", &["한국"]),
            // Possessive 's / ’s after CJK runs is stripped consistently.
            ("東京's tower", &["東京", "tower"]),
            ("東京’s tower", &["東京", "tower"]),
        ];

        let clock = Clock::new(Some(0), None);
        for &(text, want) in cases {
            let from_words_cont: Vec<(&str, bool)> = words_with_cont(text).collect();
            let from_words: Vec<&str> = from_words_cont.iter().map(|&(w, _)| w).collect();
            let from_words_lower: Vec<String> = from_words.iter().map(|w| lowercase(w)).collect();
            assert_eq!(from_words_lower, want, "words({text:?})");

            let mut from_raw = Vec::new();
            Analyzer::tokenize_raw_lower_packed(text, |w, pos, written| {
                let idx = (pos >> 2) as usize;
                assert_eq!(idx, from_raw.len(), "{text:?}");
                assert_eq!((pos & 1) != 0, from_words_cont[idx].1, "raw cont({text:?})");
                if let Some(raw) = written {
                    assert_eq!(raw, from_words[idx], "written({text:?})");
                }
                from_raw.push(w.to_owned());
            });
            assert_eq!(from_raw, want, "tokenize_raw_lower_packed({text:?})");

            let mut from_pub = Vec::new();
            Analyzer::tokenize_raw_lower(text, |w, pos, _| {
                assert_eq!(pos as usize, from_pub.len(), "pub pos({text:?})");
                from_pub.push(w.to_owned());
            });
            assert_eq!(from_pub, want, "tokenize_raw_lower({text:?})");

            let mut from_spans = Vec::new();
            let mut raw_spans = Vec::new();
            for_each_token_span(text, &Ticks::new(&clock), |at, start, end| {
                let idx = at >> 1;
                assert_eq!(idx, from_spans.len(), "{text:?}");
                assert_eq!((at & 1) != 0, from_words_cont[idx].1, "span cont({text:?})");
                assert!(text.is_char_boundary(start) && text.is_char_boundary(end), "{text:?}");
                let slice = &text[start..end];
                assert_eq!(slice, from_words[idx], "span slice({text:?})");
                raw_spans.push((start, end));
                from_spans.push(lowercase(slice));
                true
            });
            assert_eq!(from_spans, want, "for_each_token_span({text:?})");

            // Early termination inside a CJK run stops immediately.
            for stop in 1..=want.len() {
                let mut partial = Vec::new();
                for_each_token_span(text, &Ticks::new(&clock), |at, start, end| {
                    assert_eq!(at >> 1, partial.len());
                    partial.push((start, end));
                    partial.len() < stop
                });
                assert_eq!(partial, raw_spans[..stop], "early stop {stop} on {text:?}");
            }
        }

        // Verify exact overlapping byte spans and continuation bits on contiguous vs separated CJK.
        let sample = "東京タワー";
        let mut spans = Vec::new();
        for_each_token_span(sample, &Ticks::new(&clock), |at, start, end| {
            spans.push((at >> 1, (at & 1) != 0, start, end, &sample[start..end]));
            true
        });
        assert_eq!(
            spans,
            vec![
                (0, false, 0, 6, "東京"),
                (1, true, 3, 9, "京タ"),
                (2, true, 6, 12, "タワ"),
                (3, true, 9, 15, "ワー"),
            ]
        );

        let separated = "東京 京都";
        let mut sep_spans = Vec::new();
        for_each_token_span(separated, &Ticks::new(&clock), |at, start, end| {
            sep_spans.push((at >> 1, (at & 1) != 0, start, end, &separated[start..end]));
            true
        });
        assert_eq!(sep_spans, vec![(0, false, 0, 6, "東京"), (1, false, 7, 13, "京都")]);
    }

    #[test]
    fn non_cjk_word_len_is_linear_on_repeated_joiners() {
        let count_inspections = |repeats: usize| -> usize {
            let text = "é·".repeat(repeats);
            let mut inspections = 0usize;
            let mut rest = text.as_str();
            while let Some(c) = rest.chars().next() {
                if !c.is_alphanumeric() {
                    rest = &rest[c.len_utf8()..];
                    continue;
                }
                let len = fold::word_len_non_cjk_with(rest, |_| inspections += 1);
                rest = &rest[len..];
            }
            inspections
        };
        let n1 = count_inspections(1_000);
        let n2 = count_inspections(2_000);
        let n4 = count_inspections(4_000);
        assert_eq!(n2, n1 * 2, "expected linear scaling: n1={n1}, n2={n2}");
        assert_eq!(n4, n1 * 4, "expected linear scaling: n1={n1}, n4={n4}");
    }

    /// Through the cache, for more words than it has slots, in languages that take turns.
    #[test]
    fn irregular_plurals_have_the_stem_of_their_singular() {
        assert!(IRREGULAR_PLURALS.is_sorted());
        let english = Analyzer::new(StemmerMode::English);
        for (plural, singular) in IRREGULAR_PLURALS {
            let stem = english.stem_owned(singular);
            assert_eq!(english.stem_owned(plural), stem);
            // The marks of a snippet rely on this.
            assert_eq!(plural.as_bytes()[0], stem.as_bytes()[0]);
            english.with_stem_lower(plural, |s| assert_eq!(s, stem));
            assert_eq!(Analyzer::new(StemmerMode::None).stem_owned(plural), plural);
        }
    }

    #[test]
    fn a_stem_can_be_looked_up_while_another_is_used() {
        let long = "donaudampfschifffahrtsgesellschaften";
        for mode in [StemmerMode::German, StemmerMode::English] {
            let analyzer = Analyzer::new(mode);
            let inner = analyzer.with_stem_lower(long, |_| analyzer.stem_owned(long));
            assert_eq!(inner, analyzer.stem_owned(long));
        }
    }

    #[test]
    fn remembered_stems_are_the_stems_the_stemmer_gives() {
        let endings = ["", "s", "ing", "ed", "ation", "ational", "ness", "lich", "ungen", "ement"];
        let mut words: Vec<String> = Vec::new();
        for i in 0..900u32 {
            let c = |n: u32| char::from(b'a' + (n % 26) as u8);
            let root: String = [c(i), 'a', c(i / 26), c(i * 7), 'e', c(i / 3)].iter().collect();
            words.extend(endings.iter().map(|e| format!("{root}{e}")));
        }
        words.extend(
            ["happy", "bücher", "straßen", "organizationalization", "a", ""].map(Into::into),
        );
        words.push("internationalisierungsbestrebungen".into());
        for round in 0..3 {
            for mode in [StemmerMode::English, StemmerMode::German, StemmerMode::None] {
                let analyzer = Analyzer::new(mode);
                for word in &words {
                    let want = analyzer.stem_lower(word).into_owned();
                    // Worked out, then remembered.
                    for _ in 0..2 {
                        analyzer.with_stem_lower(word, |s| assert_eq!(s, want, "{word}, {round}"));
                    }
                }
            }
        }
        // A callback can ask for another stem.
        let english = Analyzer::new(StemmerMode::English);
        english.with_stem_lower("policies", |a| {
            english.with_stem_lower("nurses", |b| assert_eq!((a, b), ("polici", "nurs")));
        });
    }

    /// Compares the words of an ASCII text with those that a walk over its bytes finds, also when the walk
    /// is stopped after each of them.
    fn check_spans(text: &str) {
        let (mut want, mut start) = (Vec::new(), None);
        for (at, b) in text.bytes().chain(std::iter::once(b' ')).enumerate() {
            match start {
                None if b.is_ascii_alphanumeric() => start = Some(at),
                Some(from) if !b.is_ascii_alphanumeric() => {
                    want.push((want.len(), from, at));
                    start = None;
                }
                _ => {}
            }
        }
        let clock = Clock::new(Some(0), None);
        for stop in 1..=want.len() + 1 {
            let mut found = Vec::new();
            for_each_token_span(text, &Ticks::new(&clock), |n, from, to| {
                assert_eq!(n & 1, 0, "ASCII tokens never set continuation bit");
                found.push((n >> 1, from, to));
                found.len() < stop
            });
            assert_eq!(found, want[..stop.min(want.len())], "{text:?} {stop}");
        }
        assert_eq!(count_ascii_tokens(text) as usize, want.len(), "count_ascii({text:?})");
    }

    #[test]
    fn words_of_ascii_are_those_of_a_walk_over_its_bytes() {
        for len in 0..=40 {
            for from in 0..=len {
                for to in from..=len {
                    // One word, and then the same place as a gap between two.
                    for (inside, outside) in [("x", " "), ("-", "7")] {
                        let sides = [outside.repeat(from), outside.repeat(len - to)];
                        check_spans(&sides.join(&inside.repeat(to - from)));
                    }
                }
            }
        }
        for b in 0..128 {
            for at in 0..17 {
                let b = char::from(b);
                check_spans(&format!("{}a{b}Z{b}", " ".repeat(at)));
                check_spans(&format!("{}{b}{b}9", "z".repeat(at)));
            }
        }
    }

    #[test]
    fn possessive_s_is_stripped_consistently_across_tokenizers() {
        let cases: &[(&str, &[&str])] = &[
            ("children's shoes", &["children", "shoes"]),
            ("children’s shoes", &["children", "shoes"]),
            ("CHILDREN'S SHOES", &["children", "shoes"]),
            ("children’S", &["children"]),
            ("abcdef's", &["abcdef"]),
            ("abcdefg's", &["abcdefg"]),
            ("abcdefgh's", &["abcdefgh"]),
            ("café's menu", &["cafe", "menu"]),
            ("café’s menu", &["cafe", "menu"]),
            ("naïve’s", &["naive"]),
            // Contractions and non-possessive apostrophes are preserved as before.
            ("don't stop", &["don", "t", "stop"]),
            ("o'clock", &["o", "clock"]),
            ("O'Sullivan", &["o", "sullivan"]),
            ("'s'", &["s"]),
            ("'small'", &["small"]),
            ("foo'small", &["foo", "small"]),
            ("об'єкт", &["обєкт"]),
            ("cat's, dog's. bird’s!", &["cat", "dog", "bird"]),
        ];
        let clock = Clock::new(Some(0), None);
        for &(text, want) in cases {
            let from_words: Vec<String> = words(text).map(lowercase).collect();
            let mut from_raw = Vec::new();
            Analyzer::tokenize_raw_lower(text, |w, pos, _| {
                assert_eq!(pos as usize, from_raw.len(), "{text:?}");
                from_raw.push(w.to_owned());
            });
            let mut from_spans = Vec::new();
            for_each_token_span(text, &Ticks::new(&clock), |idx, start, end| {
                assert_eq!(idx & 1, 0, "{text:?}");
                assert_eq!(idx >> 1, from_spans.len(), "{text:?}");
                from_spans.push(lowercase(&text[start..end]));
                true
            });
            assert_eq!(from_words, want, "words({text:?})");
            assert_eq!(from_raw, want, "tokenize_raw_lower({text:?})");
            assert_eq!(from_spans, want, "for_each_token_span({text:?})");
            if text.is_ascii() {
                assert_eq!(count_ascii_tokens(text) as usize, want.len(), "count_ascii({text:?})");
            }
        }
        // Irregular plural possessive stems to singular.
        let english = Analyzer::new(StemmerMode::English);
        let stems: Vec<String> = words("children's").map(|w| english.stem_owned(w)).collect();
        assert_eq!(stems, vec!["child"]);
    }

    #[test]
    fn public_tokenizers_emit_logical_positions_without_continuation_bits() {
        let analyzer = Analyzer::new(StemmerMode::English);
        for (text, want) in [
            ("one two three", vec![("one", 0), ("two", 1), ("three", 2)]),
            ("東京タワー", vec![("東京", 0), ("京タ", 1), ("タワ", 2), ("ワー", 3)]),
            (
                "Rust検索エンジンv2",
                vec![
                    ("rust", 0),
                    ("検索", 1),
                    ("索エ", 2),
                    ("エン", 3),
                    ("ンジ", 4),
                    ("ジン", 5),
                    ("v2", 6),
                ],
            ),
        ] {
            let mut raw = Vec::new();
            Analyzer::tokenize_raw_lower(text, |w, pos, _| raw.push((w.to_owned(), pos)));
            let expected: Vec<(String, u32)> =
                want.iter().map(|&(w, p)| (w.to_owned(), p)).collect();
            assert_eq!(raw, expected, "tokenize_raw_lower({text:?})");

            let mut stems = Vec::new();
            analyzer.tokenize_for_each(text, |w, _, pos| stems.push((w.to_owned(), pos)));
            assert_eq!(stems, expected, "tokenize_for_each({text:?})");
        }
    }
}
