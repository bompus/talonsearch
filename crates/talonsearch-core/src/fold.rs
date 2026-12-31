//! Takes the accents off letters, so that "Jose" finds "José", and makes one of the two ways to
//! write such a letter: as one character, or as a letter and a mark.
//!
//! A mark goes when a letter without it is read as the same letter, as in Latin and Greek, and so do
//! the vowel points of Hebrew and Arabic. It stays where it makes another letter: `й`, `が`, and the
//! scripts of India and South East Asia. The tables are made by `tests/fold_tables.rs`.

use crate::analyzer::as_typed;
use crate::schema::StemmerMode;
use std::borrow::Cow;
use tables::{CLASSES, GREEK, GREEK_MORE, HEBREW, LATIN, LATIN_MORE, MARKS, PAIRS, WHOLE};

#[rustfmt::skip]
mod tables;

/// Whether `c` goes on with a word: a letter, a digit, a mark on one, or a soft hyphen.
#[inline]
pub(crate) fn in_word(c: char) -> bool {
    c.is_alphanumeric() || is_mark(c)
}

/// Endings that Persian writes behind a word and a half-space, and other people without either.
const PLURALS: [&str; 13] = [
    "ها",
    "های",
    "هایی",
    "هایم",
    "هایت",
    "هایش",
    "هایمان",
    "هایتان",
    "هایشان",
    "هام",
    "هات",
    "هاش",
    "هاشان",
];

/// How many bytes the word takes that `text` starts with.
pub(crate) fn word_len(text: &str) -> usize {
    word_len_with(text, |_| {})
}

/// How many bytes the non-CJK word takes that `text` starts with, stopping before any CJK base
/// character in a single linear forward pass.
pub(crate) fn word_len_non_cjk(text: &str) -> usize {
    word_len_non_cjk_with(text, |_| {})
}

/// Checks progress even when a long text is a single word.
pub(crate) fn word_len_with(text: &str, check: impl FnMut(usize)) -> usize {
    word_len_inner::<false>(text, check)
}

/// Single-pass non-CJK word length that stops before any CJK base character without rescanning.
pub(crate) fn word_len_non_cjk_with(text: &str, check: impl FnMut(usize)) -> usize {
    word_len_inner::<true>(text, check)
}

fn word_len_inner<const STOP_AT_CJK: bool>(text: &str, mut check: impl FnMut(usize)) -> usize {
    let (mut rest, mut before) = (text, None);
    while let Some(c) = rest.chars().next() {
        check(text.len() - rest.len());
        if STOP_AT_CJK && crate::analyzer::is_cjk_start(c) {
            break;
        }
        let mut after = &rest[c.len_utf8()..];
        if c == HALF_SPACE {
            // A run counts as one, and is read only once.
            while let Some(more) = after.strip_prefix(HALF_SPACE) {
                check(text.len() - more.len());
                after = more;
            }
        }
        if !in_word(c) && !before.is_some_and(|before| joins::<STOP_AT_CJK>(before, c, after)) {
            break;
        }
        (rest, before) = (after, Some(c));
    }
    text.len() - rest.len()
}

/// Whether `c`, which is no letter, is inside a word that goes on with `after`.
#[cold]
fn joins<const STOP_AT_CJK: bool>(before: char, c: char, after: &str) -> bool {
    match c {
        // Persian has it between the words of a compound too, where many write a space.
        HALF_SPACE if matches!(before, '\u{600}'..='\u{6ff}') => {
            let end = after.find(|c| !in_word(c)).unwrap_or(after.len());
            PLURALS.contains(&&after[..end])
        }
        HALF_SPACE => after
            .starts_with(|ch| in_word(ch) && !(STOP_AT_CJK && crate::analyzer::is_cjk_start(ch))),
        // As in `col·lecció`, but not in `mmol·l` or `约翰·史密斯`.
        _ if is_middle_dot(c) => {
            let mut after = after.chars();
            matches!(before, 'l' | 'L')
                && matches!(after.next(), Some('l' | 'L'))
                && after.next().is_some_and(|ch| {
                    ch.is_alphabetic() && !(STOP_AT_CJK && crate::analyzer::is_cjk_start(ch))
                })
        }
        // As in `об'єкт`. Not before other letters, where it is a quote or stands behind `Д`.
        _ if is_apostrophe(c) => {
            is_cyrillic(before) && after.starts_with(['я', 'ю', 'є', 'ї', 'Я', 'Ю', 'Є', 'Ї'])
        }
        _ => false,
    }
}

/// The signs that people type for the dot of a Catalan double l.
fn is_middle_dot(c: char) -> bool {
    matches!(c, '\u{b7}' | '\u{2022}' | '\u{2027}' | '\u{2219}' | '\u{22c5}')
}

/// The signs that people type for an apostrophe. One of them counts as a letter in Unicode.
fn is_apostrophe(c: char) -> bool {
    matches!(c, '\'' | '`' | '\u{b4}' | '\u{2bc}' | '\u{2018}' | '\u{2019}' | '\u{2032}')
}

const fn is_cyrillic(c: char) -> bool {
    matches!(c, '\u{400}'..='\u{52f}')
}

/// Whether `text` starts with half-spaces and a word right behind them.
pub(crate) fn starts_with_joined_word(text: &str) -> bool {
    text.starts_with(HALF_SPACE) && text.trim_start_matches(HALF_SPACE).starts_with(in_word)
}

/// Keeps two letters from being written as one, and is not seen.
const HALF_SPACE: char = '\u{200c}';

/// Marks, and the two characters that say how to join or break a word and are not seen.
#[inline]
pub(crate) fn is_mark(c: char) -> bool {
    !c.is_ascii() && is_listed(c as u32)
}

/// Whether `c` is a Unicode combining mark (`Mn`, `Mc`, or `Me`).
#[inline]
pub fn is_combining_mark(c: char) -> bool {
    let code = c as u32;
    if code < 0x300 {
        return false;
    }
    let after = MARKS.partition_point(|&(_, last)| last < code);
    MARKS.get(after).is_some_and(|&(first, _)| first <= code)
}

#[cold]
#[inline(never)]
fn is_listed(c: u32) -> bool {
    if c < 0x300 {
        return c == 0xad;
    }
    let after = MARKS.partition_point(|&(_, last)| last < c);
    c == 0x200d || MARKS.get(after).is_some_and(|&(first, _)| first <= c)
}

/// Marks that go: accents, and the vowel signs of Hebrew, Arabic and Syriac.
fn is_dropped(c: char) -> bool {
    matches!(
        c as u32,
        0xad | 0x200c | 0x200d
            | 0x300..=0x36f
            | 0x483..=0x487
            | 0x591..=0x5bd
            | 0x5bf
            | 0x5c1..=0x5c2
            | 0x5c4..=0x5c5
            | 0x5c7
            | 0x610..=0x61a
            | 0x640
            | 0x64b..=0x65f
            | 0x670
            | 0x6d6..=0x6dc
            | 0x6df..=0x6e4
            | 0x6e7..=0x6e8
            | 0x6ea..=0x6ed
            | 0x730..=0x74a
            | 0x898..=0x89f
            | 0x8ca..=0x8e1
            | 0x8e3..=0x8ff
            | 0x1ab0..=0x1aff
            | 0x1dc0..=0x1dff
            | 0x20d0..=0x20ff
            | 0xfe00..=0xfe0f
            | 0xfe20..=0xfe2f
    )
}

/// The one character for `letter` with `mark`, if the letter keeps it.
fn joined(letter: char, mark: char) -> Option<char> {
    let (l, m) = (letter as u32, mark as u32);
    // Korean syllables are put together by their number.
    if (0x1100..0x1113).contains(&l) && (0x1161..0x1176).contains(&m) {
        return char::from_u32(0xac00 + ((l - 0x1100) * 21 + m - 0x1161) * 28);
    }
    if (0xac00..0xd7a4).contains(&l) && (l - 0xac00) % 28 == 0 && (0x11a8..0x11c3).contains(&m) {
        return char::from_u32(l + m - 0x11a7);
    }
    let at = PAIRS.binary_search_by(|p| (p.0, p.1).cmp(&(mark, letter))).ok()?;
    Some(PAIRS[at].2)
}

/// The letter `c`, which is in lower case, without its accent.
fn plain(c: char) -> char {
    let at = |table: &[u8], from: u32| table[(c as u32 - from) as usize];
    let latin = |l: u8| if l == b'.' { c } else { char::from(l) };
    let greek = |l: u8| match l {
        b'.' => c,
        _ => char::from_u32(u32::from(l - b'A') + 0x3b1).unwrap_or(c),
    };
    match c {
        'ǯ' => 'ʒ',
        // The two small forms of sigma become one, because which of them a capital stands for depends
        // on its place in the word.
        'ς' => 'σ',
        '\u{3d3}' | '\u{3d4}' => '\u{3d2}',
        '\u{1fbe}' => 'ι',
        'ѐ' | 'ё' => 'е',
        'آ' | 'أ' | 'إ' => 'ا',
        '\u{c0}'..'\u{240}' => latin(at(LATIN, 0xc0)),
        '\u{1e00}'..'\u{1f00}' => latin(at(LATIN_MORE, 0x1e00)),
        '\u{390}'..'\u{3d0}' => greek(at(GREEK, 0x390)),
        '\u{1f00}'..'\u{2000}' => greek(at(GREEK_MORE, 0x1f00)),
        '\u{fb1d}'..'\u{fb4f}' => HEBREW.iter().find(|p| p.0 == c).map_or(c, |p| p.1),
        _ => c,
    }
}

/// Whether `c` can be a mark on the letter before it. Letters of common scripts are not.
fn may_be_mark(c: char) -> bool {
    !matches!(c as u32, 0..=0xac | 0xae..=0x2ff | 0x370..0x483 | 0x5d0..0x5eb | 0x1e00..0x2000
        | 0x3400..0xa000 | 0xac00..0xd7a4)
}

/// Adds `c`, a character in lower case, to `out`.
pub(crate) fn push(out: &mut String, c: char) {
    // Inside a word, or it would not be here.
    if is_apostrophe(c) && out.ends_with(is_cyrillic) || is_middle_dot(c) && out.ends_with('l') {
        return;
    }
    if may_be_mark(c) {
        if let Some(whole) = out.chars().next_back().and_then(|last| joined(last, c)) {
            out.pop();
            out.push(whole);
            return;
        }
        if is_dropped(c) {
            return;
        }
    }
    match c {
        'ß' => out.push_str("ss"),
        'æ' | 'ǽ' | 'ǣ' => out.push_str("ae"),
        'œ' => out.push_str("oe"),
        'þ' => out.push_str("th"),
        'ĳ' => out.push_str("ij"),
        // It has the dot of a Catalan double l in it.
        'ŀ' => out.push('l'),
        _ => out.push(plain(c)),
    }
}

/// `word` in lower case with its accents, to be shown. A letter with marks of their own becomes one
/// character where there is one, so that both ways to write a word look the same to a program too.
pub(crate) fn shown(word: &str) -> String {
    let lower = as_typed(word);
    // Korean and Kirat Rai have letters that are put together from others.
    let is_part = |c| is_mark(c) || matches!(c, '\u{1161}'..='\u{11ff}' | '\u{16d67}');
    if !lower.contains(is_part) {
        return lower;
    }
    let mut parts = Vec::with_capacity(lower.len());
    let mut letters = lower.chars().peekable();
    while let Some(c) = letters.next() {
        // It can have some of its marks already, and one that follows can belong before them. A mark can
        // be made of two.
        if is_mark(c) || letters.peek().is_some_and(|&next| class(next) > 0) {
            parts.extend(apart(c));
        } else {
            parts.push(c);
        }
    }
    // Only the order of marks of one class says something.
    for marks in parts.split_mut(|&c| class(c) == 0) {
        crate::sort::stable_by(marks, |&a, &b| class(a).cmp(&class(b)));
    }
    // What Unicode calls NFC.
    let mut out: Vec<char> = Vec::with_capacity(parts.len());
    let mut letter = None;
    for c in parts {
        if let (Some(at), Some(&last)) = (letter, out.last()) {
            // Nothing stands between them, or only marks of a lower class.
            if at + 1 == out.len() || (1..class(c)).contains(&class(last)) {
                if let Some(whole) = together(out[at], c) {
                    out[at] = whole;
                    continue;
                }
            }
        }
        if class(c) == 0 {
            letter = Some(out.len());
        }
        out.push(c);
    }
    out.into_iter().collect()
}

/// Where a mark stands, as a number of Unicode, or 0 for what stays in its place.
fn class(c: char) -> u8 {
    if !may_be_mark(c) {
        return 0;
    }
    let after = CLASSES.partition_point(|&(_, last, _)| last < c as u32);
    CLASSES.get(after).filter(|row| row.0 <= c as u32).map_or(0, |row| row.2)
}

/// The letter `c`, which is in lower case, and its marks.
fn apart(c: char) -> Vec<char> {
    if c.is_ascii() {
        return vec![c];
    }
    if let Some(at) = WHOLE.find(&format!("={c} ")) {
        let start = WHOLE[..at].rfind(' ').map_or(0, |space| space + 1);
        return WHOLE[start..at].chars().collect();
    }
    let Some(&(mark, letter, _)) = PAIRS.iter().find(|pair| pair.2 == c) else { return vec![c] };
    let mut parts = apart(letter);
    parts.push(mark);
    parts
}

/// The one character for `letter`, which can have marks already, with `mark`.
fn together(letter: char, mark: char) -> Option<char> {
    if class(mark) == 0 {
        return joined(letter, mark);
    }
    joined(letter, mark).or_else(|| {
        let key = format!(" {}{mark}=", apart(letter).iter().collect::<String>());
        WHOLE[WHOLE.find(&key)? + key.len()..].chars().next()
    })
}

/// A Hindi `word` with one of the ways to write a nasal sound before a consonant, `हिंदी` for `हिन्दी`, and
/// without the dot that makes `ज़` of `ज`, which many leave out.
fn in_one_spelling(word: &str) -> Cow<'_, str> {
    let mut out = String::with_capacity(word.len());
    let mut rest = word.chars();
    while let Some(c) = rest.next() {
        let mut after = rest.clone();
        let is_nasal = matches!(c, 'ङ' | 'ञ' | 'ण' | 'न' | 'म')
            && after.next() == Some('\u{94d}')
            && after.next().is_some_and(|next| {
                matches!(next, 'क'..='म') && !matches!(next, 'न' | '\u{929}' | 'म')
            });
        match c {
            _ if is_nasal => {
                out.push('\u{902}');
                rest.next();
            }
            '\u{901}' => out.push('\u{902}'),
            '\u{93c}' => {}
            '\u{958}'..='\u{95f}' => {
                out.push(['क', 'ख', 'ग', 'ज', 'ड', 'ढ', 'फ', 'य'][c as usize - 0x958]);
            }
            _ => out.push(c),
        }
    }
    if out == word {
        Cow::Borrowed(word)
    } else {
        Cow::Owned(out)
    }
}

/// A Serbian `word` in Latin letters without accents, as one that was written in them comes here. The rules
/// for endings would write some with an accent, and then take another ending off.
fn in_latin(word: &str) -> Cow<'_, str> {
    // From а to ш, without й.
    const LETTERS: [&str; 25] = [
        "a", "b", "v", "g", "d", "e", "z", "z", "i", "", "k", "l", "m", "n", "o", "p", "r", "s",
        "t", "u", "f", "h", "c", "c", "s",
    ];
    if word.is_ascii() {
        return Cow::Borrowed(word);
    }
    let mut out = String::with_capacity(word.len());
    for c in word.chars() {
        let latin = match c {
            'а'..='ш' => LETTERS[c as usize - 'а' as usize],
            'ђ' => "d",
            'ј' => "j",
            'љ' => "lj",
            'њ' => "nj",
            'ћ' => "c",
            'џ' => "dz",
            _ => "",
        };
        if latin.is_empty() {
            out.push(c);
        } else {
            out.push_str(latin);
        }
    }
    Cow::Owned(out)
}

/// `word` with `a`, `o` and `u` for `ae`, `oe` and `ue`, which is how `ä`, `ö` and `ü` are written without
/// their dots. Not where the `u` is part of `au`, `eu` or `qu`, as in `bauen`, `neuer` and `quelle`. But
/// `ueb` is `üb` there too: `geuebt` and `kameraueberwachung` are common, and `treuebonus` is not.
fn umlauts(word: &str) -> Cow<'_, str> {
    if !["ae", "oe", "ue"].iter().any(|two| word.contains(two)) {
        return Cow::Borrowed(word);
    }
    let mut out = String::with_capacity(word.len());
    // Letters of `out`, so that `aeue` is `aue` as in `bauerin`, and `aee` is `a` as in `europaer`.
    let mut before = [' '; 2];
    let mut letters = word.chars().peekable();
    while let Some(c) = letters.next() {
        let is_dots = c == 'e'
            && match before {
                [_, 'a' | 'o'] => true,
                ['q', 'u'] => false,
                ['a' | 'e', 'u'] => letters.peek() == Some(&'b'),
                [_, last] => last == 'u',
            };
        if !is_dots {
            out.push(c);
            before = [before[1], c];
        }
    }
    Cow::Owned(out)
}

/// Endings that the rules for word endings look for with their accents, longer ones first. Only of the
/// languages where a trial showed that leaving the accents out costs results, and only those that at
/// least half of the words with such an ending have in ordinary texts.
const ROMANIAN: [&str; 36] = [
    "abilităţi",
    "ivităţi",
    "aţiune",
    "ătoare",
    "abilă",
    "aseră",
    "ativă",
    "ească",
    "ibilă",
    "icală",
    "ităţi",
    "itivă",
    "ându",
    "aţia",
    "aţie",
    "eaţi",
    "ează",
    "eşte",
    "eşti",
    "iaţi",
    "istă",
    "işti",
    "oasă",
    "seşi",
    "urăm",
    "ând",
    "ară",
    "aşi",
    "ată",
    "aţi",
    "eţi",
    "ică",
    "ită",
    "iţi",
    "uşi",
    "ăm",
];
const CZECH: [&str; 15] = [
    "atům", "ové", "ách", "ého", "ému", "ích", "ího", "ími", "ímu", "ých", "ými", "ám", "ím", "ým",
    "ům",
];
const POLISH: [&str; 52] = [
    "ieliście",
    "aliście",
    "ałyście",
    "iałyśmy",
    "ieliśmy",
    "iliście",
    "aliśmy",
    "ałyśmy",
    "byście",
    "iliśmy",
    "iłyśmy",
    "liście",
    "ająca",
    "ające",
    "byśmy",
    "iałam",
    "iałaś",
    "iałem",
    "iałeś",
    "liśmy",
    "szące",
    "szącą",
    "łyśmy",
    "ając",
    "ałam",
    "ałaś",
    "ałem",
    "ałeś",
    "iała",
    "iało",
    "iały",
    "iłam",
    "iłaś",
    "iłeś",
    "ają",
    "ała",
    "ało",
    "ały",
    "aść",
    "byś",
    "eść",
    "iał",
    "ieć",
    "iła",
    "iło",
    "iły",
    "szą",
    "ące",
    "ać",
    "ał",
    "ić",
    "ów",
];
const HUNGARIAN: [&str; 16] = [
    "ánként", "enként", "képpen", "ájuk", "ként", "képp", "ánk", "ból", "énk", "ért", "nál", "nél",
    "ról", "tól", "ük", "ül",
];
const TURKISH: [&str; 8] = ["ları", "dım", "miş", "muş", "tın", "tün", "nı", "tü"];

/// `word`, which has no accents, with those of its ending that the rules for word endings look for.
pub(crate) fn with_ending(word: &str, mode: StemmerMode) -> Cow<'_, str> {
    let endings: &[&str] = match mode {
        StemmerMode::German => return umlauts(word),
        StemmerMode::Serbian => return in_latin(word),
        StemmerMode::Hindi => return in_one_spelling(word),
        StemmerMode::Czech => &CZECH,
        StemmerMode::Polish => &POLISH,
        StemmerMode::Romanian => &ROMANIAN,
        StemmerMode::Hungarian => &HUNGARIAN,
        StemmerMode::Turkish => &TURKISH,
        _ => return Cow::Borrowed(word),
    };
    let found = endings.iter().find_map(|ending| {
        // Every letter of an ending stands for one byte of the word.
        let start = word.len().checked_sub(ending.chars().count()).filter(|&at| at > 1)?;
        let bare = ending.chars().map(plain);
        let fits = bare.eq(word.as_bytes()[start..].iter().map(|&b| char::from(b)));
        fits.then(|| [&word[..start], ending].concat())
    });
    found.map_or(Cow::Borrowed(word), Cow::Owned)
}

#[cfg(test)]
mod tests {
    use super::{in_word, is_dropped, shown, HALF_SPACE};
    use crate::analyzer::lowercase;
    use unicode_general_category::{get_general_category, GeneralCategory as G};
    use unicode_normalization::UnicodeNormalization;

    fn all() -> impl Iterator<Item = char> {
        (0..=0x10_ffff).filter_map(char::from_u32)
    }

    #[test]
    fn a_letter_is_the_same_in_one_character_or_several() {
        let differs = |c: &char| {
            let word = format!("x{c}");
            let folded = lowercase(&word);
            lowercase(&word.nfd().collect::<String>()) != folded
                || lowercase(&word.nfc().collect::<String>()) != folded
                || lowercase(&folded) != folded
        };
        // Second numbers for Chinese characters, from old character sets, stay apart.
        let is_second = |c: char| matches!(c as u32, 0x374 | 0xf900..0xfb00 | 0x2f800..0x2fa20);
        let letters = all().filter(|&c| c.is_alphanumeric() && !is_second(c));
        let wrong: String = letters.filter(differs).collect();
        assert_eq!(wrong, "");
    }

    #[test]
    fn a_letter_is_shown_in_one_character_if_there_is_one() {
        let is_small = |c: &char| c.is_alphanumeric() && c.to_lowercase().eq([*c]);
        for c in all().filter(is_small) {
            // Another number for the same letter, from old character sets, stays as it is, and so do the
            // points of Hebrew.
            let whole = format!("x{c}");
            let apart: String = whole.nfd().collect();
            let is_twin = whole.nfc().ne(whole.chars()) && whole.nfc().count() == 2;
            if !is_twin && !matches!(c, '\u{fb1d}'..='\u{fb4e}') {
                // A few vowels of Tibetan are never one character in what Unicode puts together.
                let want = if whole.nfc().count() > 2 { shown(&apart) } else { whole.clone() };
                assert_eq!(shown(&whole), want, "{c:?}");
                assert_eq!(shown(&apart), want, "{c:?} {apart:?}");
            }
        }
    }

    /// Every letter that is one character with a mark, and each of these with one or two marks more.
    #[test]
    fn a_letter_with_more_marks_is_shown_as_unicode_puts_it_together() {
        let marks = [
            '\u{300}', '\u{301}', '\u{304}', '\u{308}', '\u{323}', '\u{327}', '\u{345}', '\u{64e}',
            '\u{651}', '\u{654}', '\u{655}', '\u{93c}', '\u{94d}', '\u{3099}',
        ];
        let is_small = |c: &char| c.is_alphanumeric() && c.to_lowercase().eq([*c]);
        let letters = all().filter(|c| is_small(c) && c.nfc().eq([*c]) && c.nfd().count() > 1);
        for (n, c) in letters.chain("aoعاوي한कか".chars()).enumerate() {
            for (m, a) in marks.iter().enumerate() {
                let text = format!("x{c}{a}{}a", marks[(n + m) % marks.len()]);
                let (one, apart) = (shown(&text), text.nfd().collect::<String>());
                assert_eq!(one, shown(&apart), "{}", text.escape_unicode());
                // The same letters and marks in no more characters. Unicode never joins a few letters
                // of Hindi with their dot again, and this does.
                assert!(one.nfd().eq(apart.chars()), "{}", text.escape_unicode());
                assert!(one.chars().count() <= text.nfc().count(), "{}", text.escape_unicode());
            }
        }
        assert_eq!(shown("ا\u{654}\u{64e}مان"), "أ\u{64e}مان");
    }

    #[test]
    fn latin_and_greek_letters_lose_every_mark() {
        for c in all().filter(|c| c.is_alphanumeric()) {
            let mut parts = c.nfd();
            let first = parts.next().unwrap();
            if first.is_ascii() || ('α'..='ω').contains(&first) {
                let want = lowercase(&first.to_string());
                assert_eq!(lowercase(&c.to_string()), want, "{c:?}");
            }
        }
    }

    #[test]
    fn a_run_of_half_spaces_is_read_once_and_counts_as_one() {
        for count in [1, 2, 100_000] {
            let run = HALF_SPACE.to_string().repeat(count);
            let started = std::time::Instant::now();
            for (text, ends_at) in [
                (format!("a{run}b"), "a".len() + run.len() + 1),
                (format!("a{run} b"), 1),
                (format!("a{run}"), 1),
                (format!("کتاب{run}ها"), "کتابها".len() + run.len()),
                (format!("شده{run}است"), "شده".len()),
            ] {
                assert_eq!(super::word_len(&text), ends_at, "{count} in {:?}", text.chars().next());
            }
            assert!(started.elapsed().as_secs() < 5, "{count} took {:?}", started.elapsed());
        }
    }

    #[test]
    fn a_word_goes_on_with_every_mark() {
        for c in all().filter(|&c| c < '\u{e0000}') {
            let mark = matches!(
                get_general_category(c),
                G::NonspacingMark | G::SpacingMark | G::EnclosingMark
            );
            let hidden = matches!(c, '\u{ad}' | '\u{200d}');
            let unassigned = get_general_category(c) == G::Unassigned;
            assert!(unassigned || in_word(c) == (mark || hidden || c.is_alphanumeric()), "{c:?}");
            // `joins` says where a half-space goes on.
            let may_go = mark || hidden || matches!(c, '\u{640}' | HALF_SPACE);
            assert!(!is_dropped(c) || may_go || unassigned, "{c:?}");
        }
    }
}
