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

/// Which rules made the words of a segment. A merge takes over the word lists of segments with the
/// same number, and splits the texts of others again. Raise it with every change of the words or stems
/// that a text gives.
pub(crate) const WORD_RULES: u32 = 1;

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

/// The form of a word that is indexed and searched. The two small forms of the Greek sigma become
/// one, because which of them a capital stands for depends on its place in the word.
pub fn lowercase(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.chars().flat_map(char::to_lowercase).map(|c| if c == 'ς' { 'σ' } else { c }).collect()
}

/// How many bytes the first character of `text` takes, or 0 when it belongs to a word.
#[cold]
fn non_word_len(text: &str) -> usize {
    text.chars().next().filter(|c| !c.is_alphanumeric()).map_or(0, char::len_utf8)
}

/// The word that `text` starts with.
fn first_word(text: &str) -> &str {
    text.split(|c: char| !c.is_alphanumeric()).next().unwrap_or(text)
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
            let stemmed = slot.as_ref().unwrap().1.stem(lower);
            f(stemmed.as_ref())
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
        let Some(alg) = snowball_algorithm(self.mode) else {
            return Cow::Borrowed(lower);
        };
        EXTRA_STEMMER.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.as_ref().is_none_or(|(m, _)| *m != self.mode) {
                *slot = Some((self.mode, Stemmer::create(alg)));
            }
            match slot.as_ref().unwrap().1.stem(lower) {
                Cow::Borrowed(s) if s.len() == lower.len() => Cow::Borrowed(lower),
                Cow::Borrowed(s) => Cow::Owned(s.to_owned()),
                Cow::Owned(o) => Cow::Owned(o),
            }
        })
    }

    #[inline]
    pub fn stem_owned(&self, raw: &str) -> String {
        self.stem_lower(&lowercase(raw)).into_owned()
    }

    /// Zero-allocation single-pass ASCII fast-path tokenizer yielding lowercased surface tokens
    /// and positions without invoking the stemmer (only words with bytes >= 0x80 take longer).
    #[inline]
    pub fn tokenize_raw_lower<F>(text: &str, mut cb: F)
    where
        F: FnMut(&str, u32),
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
                if c >= 0x80 && non_word_len(&text[i..]) == 0 {
                    let word = first_word(&text[start..]);
                    cb(&lowercase(word), pos);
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
                cb(lower, pos);
            } else {
                long_buf.clear();
                for &src in &bytes[start..i] {
                    long_buf.push(src.to_ascii_lowercase() as char);
                }
                cb(&long_buf, pos);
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
        Self::tokenize_raw_lower(text, |lower, pos| {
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

/// Customizable snippet tag and window sizing options.
#[derive(Debug, Clone, Copy)]
pub struct SnippetOpts<'a> {
    pub pre: &'a str,
    pub post: &'a str,
    pub max_chars: usize,
}

impl Default for SnippetOpts<'static> {
    fn default() -> Self {
        Self { pre: "<mark>", post: "</mark>", max_chars: 180 }
    }
}

fn format_window_opts(body: &str, ms: usize, me: usize, opts: SnippetOpts<'_>) -> String {
    let max_c = opts.max_chars.clamp(24, 4096);
    let pre_ctx = (max_c / 3).min(256);
    let post_ctx = max_c.saturating_sub(pre_ctx);
    let mut win_start = ms.saturating_sub(pre_ctx);
    while win_start > 0 && !body.is_char_boundary(win_start) {
        win_start -= 1;
    }
    let mut win_end = (me + post_ctx).min(body.len());
    while win_end < body.len() && !body.is_char_boundary(win_end) {
        win_end += 1;
    }
    let mut out = String::with_capacity(win_end - win_start + opts.pre.len() + opts.post.len() + 8);
    if win_start > 0 {
        out.push_str("...");
    }
    out.push_str(&body[win_start..ms]);
    out.push_str(opts.pre);
    out.push_str(&body[ms..me]);
    out.push_str(opts.post);
    out.push_str(&body[me..win_end]);
    if win_end < body.len() {
        out.push_str("...");
    }
    out
}

/// Walks alphanumeric token byte spans `(tok_idx, start_byte, end_byte)` in `text` (fast ASCII
/// path + Unicode fallback), stopping early if `cb` returns `false`.
#[inline]
fn for_each_token_span(text: &str, mut cb: impl FnMut(usize, usize, usize) -> bool) {
    let mut tok_idx = 0usize;
    if text.is_ascii() {
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        while i < len {
            while i < len && !bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            if i >= len {
                break;
            }
            let s = i;
            while i < len && bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            if !cb(tok_idx, s, i) {
                return;
            }
            tok_idx += 1;
        }
    } else {
        let mut in_tok = false;
        let mut s = 0usize;
        for (bi, ch) in text.char_indices() {
            if ch.is_alphanumeric() {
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

/// Zero-stemming, zero-allocation direct snippet highlighter when the exact body token position
/// is already known from positional phrase matching.
pub fn highlight_snippet_at_pos_opts(
    body: &str,
    start_tok_pos: u32,
    phrase_len: usize,
    opts: SnippetOpts<'_>,
) -> Option<String> {
    if body.is_empty() || phrase_len == 0 {
        return None;
    }
    let target_start = start_tok_pos as usize;
    let target_end = target_start + phrase_len - 1;
    let mut ms = None;
    let mut me = None;
    for_each_token_span(body, |tok_idx, s, e| {
        if tok_idx == target_start {
            ms = Some(s);
        }
        if tok_idx == target_end {
            me = Some(e);
            return false;
        }
        true
    });
    match (ms, me) {
        (Some(s), Some(e)) => Some(format_window_opts(body, s, e, opts)),
        _ => None,
    }
}

fn format_window_multi_opts(
    body: &str,
    matches: &[(usize, usize, usize)],
    num_terms: usize,
    opts: SnippetOpts<'_>,
) -> String {
    let max_c = opts.max_chars.clamp(24, 4096);
    if matches.len() == 1 {
        let (ms, me, _) = matches[0];
        return format_window_opts(body, ms, me, opts);
    }
    // Sliding window over matched spans maximizing (distinct_terms, total_matches, -span).
    let mut term_counts = vec![0u32; num_terms.max(1)];
    let mut distinct = 0usize;
    let mut best_l = 0usize;
    let mut best_r = 0usize;
    let mut best_distinct = 0usize;
    let mut best_count = 0usize;
    let mut best_span = usize::MAX;
    let mut l = 0usize;
    for r in 0..matches.len() {
        let ti = matches[r].2.min(term_counts.len() - 1);
        if term_counts[ti] == 0 {
            distinct += 1;
        }
        term_counts[ti] += 1;
        while l < r && matches[r].1.saturating_sub(matches[l].0) > max_c {
            let lti = matches[l].2.min(term_counts.len() - 1);
            term_counts[lti] -= 1;
            if term_counts[lti] == 0 {
                distinct -= 1;
            }
            l += 1;
        }
        let count = r - l + 1;
        let span = matches[r].1.saturating_sub(matches[l].0);
        if distinct > best_distinct
            || (distinct == best_distinct && count > best_count)
            || (distinct == best_distinct && count == best_count && span < best_span)
        {
            best_distinct = distinct;
            best_count = count;
            best_span = span;
            best_l = l;
            best_r = r;
        }
    }

    let cluster_s = matches[best_l].0;
    let cluster_e = matches[best_r].1;
    let pad = max_c.saturating_sub(cluster_e.saturating_sub(cluster_s));
    let pre_ctx = (pad / 3).min(256);
    let mut win_start = cluster_s.saturating_sub(pre_ctx);
    while win_start > 0 && !body.is_char_boundary(win_start) {
        win_start -= 1;
    }
    let mut win_end = (win_start + max_c).max(cluster_e).min(body.len());
    while win_end < body.len() && !body.is_char_boundary(win_end) {
        win_end += 1;
    }

    let mut out = String::with_capacity(
        (win_end - win_start) + best_count * (opts.pre.len() + opts.post.len()) + 8,
    );
    if win_start > 0 {
        out.push_str("...");
    }
    let mut cursor = win_start;
    for &(ms, me, _) in matches {
        if me <= win_start {
            continue;
        }
        if ms >= win_end {
            break;
        }
        if ms < cursor || me > win_end {
            continue;
        }
        out.push_str(&body[cursor..ms]);
        out.push_str(opts.pre);
        out.push_str(&body[ms..me]);
        out.push_str(opts.post);
        cursor = me;
    }
    out.push_str(&body[cursor..win_end]);
    if win_end < body.len() {
        out.push_str("...");
    }
    out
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

    /// Takes the word's stem, and returns where the phrase starts once it is complete. Stop then.
    #[inline]
    fn push(&mut self, stem: &str) -> Option<usize> {
        if !self.keep_while_next(|want| want == stem) {
            return None;
        }
        self.matched += 1;
        (self.matched == self.phrase.len()).then(|| self.starts[self.words % self.phrase.len()])
    }
}

/// Calls `f` with `token` in lower case. A short ASCII token needs no allocation.
#[inline]
fn with_lower<R>(token: &str, f: impl FnOnce(&str) -> R) -> R {
    let mut buf = [0u8; 64];
    match buf.get_mut(..token.len()) {
        Some(buf) if token.is_ascii() => {
            buf.copy_from_slice(token.as_bytes());
            buf.make_ascii_lowercase();
            #[expect(unsafe_code, reason = "an ASCII token in lower case is valid UTF-8")]
            f(unsafe { std::str::from_utf8_unchecked(buf) })
        }
        _ => f(&lowercase(token)),
    }
}

/// Streaming highlighter returning `Some(window)` when at least one query stem or phrase matches
/// `text`, or `None` when `text` contains no match (allowing callers to fall back to `title`/`code`).
/// For multi-term queries (`!is_phrase`), centers on the densest cluster of distinct query terms
/// and highlights every matched token inside the window.
pub fn highlight_snippet_opts(
    text: &str,
    query_stems: &[String],
    is_phrase: bool,
    mode: StemmerMode,
    opts: SnippetOpts<'_>,
) -> Option<String> {
    if text.is_empty() || query_stems.is_empty() {
        return None;
    }
    let analyzer = Analyzer::new(mode);
    let qlen = query_stems.len();
    let mut matches: Vec<(usize, usize, usize)> = Vec::new();
    let mut phrase = PhraseFinder::new(query_stems);
    let mut found_phrase: Option<(usize, usize)> = None;

    for_each_token_span(text, |_tok_idx, s, i| {
        let tok_slice = &text[s..i];
        let mut check_stem = |stem: &str| -> Option<(usize, usize)> {
            if let Some(ti) = query_stems.iter().position(|q| q == stem) {
                matches.push((s, i, ti));
            }
            if is_phrase && qlen >= 2 {
                phrase.word_at(s);
                return phrase.push(stem).map(|from| (from, i));
            }
            None
        };

        let hit = with_lower(tok_slice, |lower| analyzer.with_stem_lower(lower, &mut check_stem));
        if let Some(m) = hit {
            found_phrase = Some(m);
            return false;
        }
        true
    });

    if let Some((ms, me)) = found_phrase {
        return Some(format_window_opts(text, ms, me, opts));
    }
    if matches.is_empty() {
        return None;
    }
    Some(format_window_multi_opts(text, &matches, qlen, opts))
}

/// Prefix snippet highlighter: highlights every token whose lowercased surface starts with
/// `prefix_lower`, centered on the densest window.
pub fn highlight_prefix_snippet_opts(
    text: &str,
    prefix_lower: &str,
    opts: SnippetOpts<'_>,
) -> Option<String> {
    if text.is_empty() || prefix_lower.is_empty() {
        return None;
    }
    let mut matches: Vec<(usize, usize, usize)> = Vec::new();
    let pfx_bytes = prefix_lower.as_bytes();
    let pfx_ascii = prefix_lower.is_ascii();
    for_each_token_span(text, |_tok_idx, s, i| {
        let tok_slice = &text[s..i];
        let matched = if pfx_ascii && tok_slice.is_ascii() {
            tok_slice.len() >= pfx_bytes.len()
                && tok_slice.as_bytes()[..pfx_bytes.len()].eq_ignore_ascii_case(pfx_bytes)
        } else {
            !tok_slice.is_ascii() && lowercase(tok_slice).starts_with(prefix_lower)
        };
        if matched {
            matches.push((s, i, 0));
        }
        true
    });
    if matches.is_empty() {
        return None;
    }
    Some(format_window_multi_opts(text, &matches, 1, opts))
}

/// Infix snippet highlighter: highlights every token whose lowercased surface contains any
/// needle in `needles_lower`, centered on the densest multi-needle window.
pub fn highlight_infix_snippet_opts(
    text: &str,
    needles_lower: &[String],
    opts: SnippetOpts<'_>,
) -> Option<String> {
    if text.is_empty() || needles_lower.is_empty() {
        return None;
    }
    let mut matches: Vec<(usize, usize, usize)> = Vec::new();
    for_each_token_span(text, |_tok_idx, s, i| {
        let tok_slice = &text[s..i];
        let matched_idx = with_lower(tok_slice, |lower| {
            needles_lower.iter().position(|n| !n.is_empty() && lower.contains(n.as_str()))
        });
        if let Some(ni) = matched_idx {
            matches.push((s, i, ni));
        }
        true
    });
    if matches.is_empty() {
        return None;
    }
    Some(format_window_multi_opts(text, &matches, needles_lower.len(), opts))
}

/// Highlights every token whose stem is one of `sorted_stems`.
pub fn highlight_any_stem_opts(
    text: &str,
    sorted_stems: &[String],
    mode: StemmerMode,
    opts: SnippetOpts<'_>,
) -> Option<String> {
    let analyzer = Analyzer::new(mode);
    let is_one = |stem: &str| sorted_stems.binary_search_by(|s| s.as_str().cmp(stem)).is_ok();
    let mut matches: Vec<(usize, usize, usize)> = Vec::new();
    for_each_token_span(text, |_, start, end| {
        if with_lower(&text[start..end], |lower| analyzer.with_stem_lower(lower, is_one)) {
            matches.push((start, end, 0));
        }
        true
    });
    (!matches.is_empty()).then(|| format_window_multi_opts(text, &matches, 1, opts))
}

/// Fast exact-phrase-only highlighter with first-byte ASCII pre-filtering (skips ~95% of tokens
/// without lowercasing or stemming). Returns `None` when the exact phrase does not occur in `text`.
pub fn highlight_phrase_exact_opts(
    text: &str,
    query_stems: &[String],
    mode: StemmerMode,
    opts: SnippetOpts<'_>,
) -> Option<String> {
    if text.is_empty() || query_stems.is_empty() {
        return None;
    }
    let ascii_fast = text.is_ascii()
        && matches!(mode, StemmerMode::English | StemmerMode::None)
        && query_stems.iter().all(|s| !s.is_empty() && s.is_ascii());
    let analyzer = Analyzer::new(mode);
    let mut phrase = PhraseFinder::new(query_stems);
    let mut found_match: Option<(usize, usize)> = None;

    for_each_token_span(text, |_tok_idx, s, i| {
        let tok_slice = &text[s..i];
        phrase.word_at(s);
        if ascii_fast {
            let b0 = tok_slice.as_bytes()[0].to_ascii_lowercase();
            if !phrase.keep_while_next(|want| want.as_bytes()[0] == b0) {
                return true;
            }
        }
        let mut check_stem =
            |stem: &str| -> Option<(usize, usize)> { phrase.push(stem).map(|from| (from, i)) };

        let hit = with_lower(tok_slice, |lower| analyzer.with_stem_lower(lower, &mut check_stem));
        if let Some(m) = hit {
            found_match = Some(m);
            return false;
        }
        true
    });

    found_match.map(|(ms, me)| format_window_opts(text, ms, me, opts))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every order of three pieces, so each stands first, last, beside a letter and beside a space.
    #[test]
    fn other_words_or_stems_get_a_new_number() {
        let text = "Children's running shoes, children RAN; ran-in 24h 3.5 e-mail o'clock état \
                    Équipées naïve straße STRASSE Ελλάδα 東京都 mice geese criteria indices leaves \
                    policies policy's universities relational x2 a_b foo.bar trabajadores niños";
        let mut hasher = crc32fast::Hasher::new();
        for mode in [StemmerMode::English, StemmerMode::None, StemmerMode::Spanish] {
            let analyzer = Analyzer::new(mode);
            Analyzer::tokenize_raw_lower(text, |word, at| {
                hasher.update(word.as_bytes());
                hasher.update(&at.to_le_bytes());
                analyzer.with_stem_lower(word, |stem| hasher.update(stem.as_bytes()));
            });
        }
        // When this fails, raise `WORD_RULES` and put the new pair here.
        assert_eq!((WORD_RULES, hasher.finalize()), (1, 2_297_221_400));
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
                        .split(|c: char| !c.is_alphanumeric())
                        .filter(|w| !w.is_empty())
                        .map(lowercase)
                        .collect();
                    let mut got = Vec::new();
                    Analyzer::tokenize_raw_lower(&text, |word, pos| {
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
}
