use crate::clock::{Ticks, LONG};
use crate::fold::{self, in_word};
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
/// add one of the old number with the change.
pub(crate) const WORD_RULES: u32 = 5;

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
        StemmerMode::Arabic => Some(Algorithm::Arabic),
        StemmerMode::Danish => Some(Algorithm::Danish),
        StemmerMode::Dutch => Some(Algorithm::Dutch),
        StemmerMode::Finnish => Some(Algorithm::Finnish),
        StemmerMode::French => Some(Algorithm::French),
        StemmerMode::German => Some(Algorithm::German),
        StemmerMode::Greek => Some(Algorithm::Greek),
        StemmerMode::Hungarian => Some(Algorithm::Hungarian),
        StemmerMode::Italian => Some(Algorithm::Italian),
        StemmerMode::Norwegian => Some(Algorithm::Norwegian),
        StemmerMode::Portuguese => Some(Algorithm::Portuguese),
        StemmerMode::Romanian => Some(Algorithm::Romanian),
        StemmerMode::Russian => Some(Algorithm::Russian),
        StemmerMode::Spanish => Some(Algorithm::Spanish),
        StemmerMode::Swedish => Some(Algorithm::Swedish),
        StemmerMode::Tamil => Some(Algorithm::Tamil),
        StemmerMode::Turkish => Some(Algorithm::Turkish),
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
    if c.is_ascii() {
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

/// Whether the first character of `text` belongs to the word before it.
#[cold]
fn word_goes_on(text: &str) -> bool {
    text.starts_with(in_word)
}

/// The word that `text` starts with.
fn first_word(text: &str) -> &str {
    text.split(|c: char| !in_word(c)).next().unwrap_or(text)
}

/// The words of `text` as written.
pub fn words(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let bytes = rest.as_bytes();
        let start = bytes.iter().position(|b| b.is_ascii_alphanumeric() || !b.is_ascii())?;
        let len = bytes[start..].iter().position(|b| !b.is_ascii_alphanumeric());
        let end = len.map_or(bytes.len(), |len| start + len);
        let word = if bytes.get(end).is_none_or(u8::is_ascii) {
            &rest[start..end]
        } else {
            // No word starts with a mark.
            first_word(rest[start..].trim_start_matches(|c: char| !c.is_alphanumeric()))
        };
        rest = &rest[word.as_ptr().addr() - rest.as_ptr().addr() + word.len()..];
        (!word.is_empty()).then_some(word)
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

    #[inline]
    pub fn with_stem_lower<R>(&self, lower: &str, f: impl FnOnce(&str) -> R) -> R {
        if lower.len() < 3 || self.mode == StemmerMode::None {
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
        EXTRA_STEMMER.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.as_ref().is_none_or(|(m, _)| *m != self.mode) {
                *slot = Some((self.mode, Stemmer::create(alg)));
            }
            let word = fold::with_ending(lower, self.mode);
            let stemmed = slot.as_ref().unwrap().1.stem(&word);
            if stemmed.is_ascii() {
                f(stemmed.as_ref())
            } else {
                f(&lowercase(&stemmed))
            }
        })
    }

    #[inline]
    pub fn stem_lower<'a>(&self, lower: &'a str) -> Cow<'a, str> {
        if lower.len() < 3 || self.mode == StemmerMode::None {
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

    /// Zero-allocation single-pass ASCII fast-path tokenizer yielding lowercased surface tokens
    /// and positions without invoking the stemmer (only words with bytes >= 0x80 take longer, and come with
    /// how they are written).
    #[inline]
    pub fn tokenize_raw_lower<F>(text: &str, mut cb: F)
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
                if c >= 0x80 && word_goes_on(&text[i..]) {
                    let word = first_word(&text[start..]);
                    cb(&lowercase(word), pos, Some(word));
                    pos += 1;
                    i = start + word.len();
                    continue 'words;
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
            pos += 1;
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
    let mut tok_idx = 0usize;
    let mut next = LONG;
    if text.is_ascii() {
        // Eight bytes at a time: where a word starts or ends, a letter or digit has another sign beside it.
        let (eights, rest) = text.as_bytes().as_chunks::<8>();
        let mut last = [0; 8];
        last[..rest.len()].copy_from_slice(rest);
        let (mut start, mut in_tok, mut before) = (0, false, 0);
        for (n, eight) in eights.iter().chain([&last]).enumerate() {
            let inside = alphanumeric(u64::from_le_bytes(*eight));
            let mut turns = inside ^ (inside << 8 | before);
            before = inside >> 56;
            while turns != 0 {
                let at = n * 8 + turns.trailing_zeros() as usize / 8;
                turns &= turns - 1;
                if in_tok {
                    if at >= next {
                        next = at + LONG;
                        ticks.look();
                    }
                    if !cb(tok_idx, start, at) {
                        return;
                    }
                    tok_idx += 1;
                }
                start = at;
                in_tok = !in_tok;
            }
        }
    } else {
        let mut in_tok = false;
        let mut s = 0usize;
        for (bi, ch) in text.char_indices() {
            // All of a long text can be one word.
            if bi >= next {
                next = bi + LONG;
                ticks.look();
            }
            if ch.is_alphanumeric() || (in_tok && in_word(ch)) {
                if !in_tok {
                    s = bi;
                    in_tok = true;
                }
            } else if in_tok {
                if !cb(tok_idx, s, bi) {
                    return;
                }
                tok_idx += 1;
                in_tok = false;
            }
        }
        if in_tok {
            let _ = cb(tok_idx, s, text.len());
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

    /// Every order of three pieces, so each stands first, last, beside a letter and beside a space.
    #[test]
    fn other_words_or_stems_get_a_new_number() {
        let text = "Children's running shoes, children RAN; ran-in 24h 3.5 e-mail o'clock état \
                    Équipées naïve straße STRASSE Ελλάδα 東京都 mice geese criteria indices leaves \
                    policies policy's universities relational x2 a_b foo.bar trabajadores niños";
        let mut hasher = crc32fast::Hasher::new();
        for mode in [StemmerMode::English, StemmerMode::None, StemmerMode::Spanish] {
            let analyzer = Analyzer::new(mode);
            Analyzer::tokenize_raw_lower(text, |word, at, _| {
                hasher.update(word.as_bytes());
                hasher.update(&at.to_le_bytes());
                analyzer.with_stem_lower(word, |stem| hasher.update(stem.as_bytes()));
            });
        }
        // Words with endings of every language, and those that `fold` changes for the rules of one.
        for (mode, text) in [
            (StemmerMode::Arabic, "المدينة الكتب كِتَاب أحمد والعالم"),
            (StemmerMode::Danish, "hænderne størrelser venlighed"),
            (StemmerMode::Dutch, "mogelijkheden goede geïnteresseerd"),
            (StemmerMode::Finnish, "taloissamme järvellä kysymyksiä"),
            (StemmerMode::French, "élèves généralement chevaux nationalité"),
            (
                StemmerMode::German,
                "ausgeuebt Baeuerin Europaeer Mueller Häuser neuer Quelle treuebonus",
            ),
            (StemmerMode::Greek, "ανθρώπους θάλασσες καλύτερος"),
            (StemmerMode::Hungarian, "könyvként házból emberekért asztalánál"),
            (StemmerMode::Italian, "città velocemente nazionali"),
            (StemmerMode::Norwegian, "bøkene hyggelige størrelser"),
            (StemmerMode::Portuguese, "informações rapidamente cidadãos"),
            (StemmerMode::Romanian, "posibilităţi lucrează română frumoşi"),
            (StemmerMode::Russian, "ёлками книгами красивейший"),
            (StemmerMode::Swedish, "möjligheter flickorna vänlighet"),
            (StemmerMode::Tamil, "புத்தகங்கள் வீடுகளில்"),
            (StemmerMode::Turkish, "kitapları gelmiş evlerimizden aldım"),
        ] {
            let analyzer = Analyzer::new(mode);
            words(text).for_each(|word| hasher.update(analyzer.stem_owned(word).as_bytes()));
        }
        // When this fails, raise `WORD_RULES` and put the new pair here.
        assert_eq!((WORD_RULES, hasher.finalize()), (5, 371_405_739));
    }

    #[test]
    fn words_beside_other_scripts_are_those_of_a_plain_unicode_split() {
        let long = "Ab9".repeat(30);
        let scripts = "|,|-|Plain|7|É|é|İstanbul|ıI|ΟΔΟΣ|Σ|ς|e\u{301}|\u{301}|naïve|x²|٣|漢字|かな|。|🙂|👩‍⚕️|’|—|\u{a0}|ß|\u{fb01}";
        let pieces: Vec<&str> = scripts.split('|').chain([" ", &long]).collect();
        for a in &pieces {
            for b in &pieces {
                for c in &pieces {
                    let text = format!("{a}{b}{c}");
                    let want: Vec<String> = text
                        .split(|c: char| !in_word(c))
                        .map(|w| w.trim_start_matches(|c: char| !c.is_alphanumeric()))
                        .filter(|w| !w.is_empty())
                        .map(lowercase)
                        .collect();
                    let mut got = Vec::new();
                    Analyzer::tokenize_raw_lower(&text, |word, pos, _| {
                        assert_eq!(pos as usize, got.len(), "{text:?}");
                        got.push(word.to_owned());
                    });
                    assert_eq!(got, want, "{text:?}");
                }
            }
        }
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
                found.push((n, from, to));
                found.len() < stop
            });
            assert_eq!(found, want[..stop.min(want.len())], "{text:?} {stop}");
        }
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
}
