use crate::schema::StemmerMode;
use rust_stemmers::{Algorithm, Stemmer};
use std::borrow::Cow;
use std::cell::RefCell;

thread_local! {
    static EN_STEMMER: RefCell<Stemmer> = RefCell::new(Stemmer::create(Algorithm::English));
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
        match self.mode {
            StemmerMode::English if lower.len() >= 3 => EN_STEMMER.with(|cell| {
                let st = cell.borrow();
                let stemmed = st.stem(lower);
                f(stemmed.as_ref())
            }),
            _ => f(lower),
        }
    }

    #[inline]
    pub fn stem_lower<'a>(&self, lower: &'a str) -> Cow<'a, str> {
        match self.mode {
            StemmerMode::English if lower.len() >= 3 => EN_STEMMER.with(|cell| {
                let st = cell.borrow();
                match st.stem(lower) {
                    Cow::Borrowed(s) if s.len() == lower.len() => Cow::Borrowed(lower),
                    Cow::Borrowed(s) => Cow::Owned(s.to_owned()),
                    Cow::Owned(o) => Cow::Owned(o),
                }
            }),
            _ => Cow::Borrowed(lower),
        }
    }

    #[inline]
    pub fn stem_owned(&self, raw: &str) -> String {
        let lower = raw.to_ascii_lowercase();
        self.stem_lower(&lower).into_owned()
    }

    /// Zero-allocation single-pass ASCII fast-path tokenizer yielding lowercased surface tokens
    /// and positions without invoking the stemmer (falls back to Unicode only on bytes >= 0x80).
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

        while i < len {
            let mut b = bytes[i];
            while !b.is_ascii_alphanumeric() {
                if b >= 0x80 {
                    Self::tokenize_unicode_tail(&text[i..], pos, &mut cb);
                    return;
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
                    Self::tokenize_unicode_tail(&text[start..], pos, &mut cb);
                    return;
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

    #[cold]
    fn tokenize_unicode_tail<F>(tail: &str, mut pos: u32, cb: &mut F)
    where
        F: FnMut(&str, u32),
    {
        let mut lower = String::new();
        for tok in tail.split(|c: char| !c.is_alphanumeric()) {
            if tok.is_empty() {
                continue;
            }
            lower.clear();
            for ch in tok.chars() {
                for lc in ch.to_lowercase() {
                    lower.push(lc);
                }
            }
            cb(&lower, pos);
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
    let ab = a.as_bytes();
    let bb = b.as_bytes();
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

fn format_window(body: &str, ms: usize, me: usize) -> String {
    let mut win_start = ms.saturating_sub(60);
    while win_start > 0 && !body.is_char_boundary(win_start) {
        win_start -= 1;
    }
    let mut win_end = (me + 100).min(body.len());
    while win_end < body.len() && !body.is_char_boundary(win_end) {
        win_end += 1;
    }
    let mut out = String::with_capacity(win_end - win_start + 24);
    if win_start > 0 {
        out.push_str("...");
    }
    out.push_str(&body[win_start..ms]);
    out.push_str("<mark>");
    out.push_str(&body[ms..me]);
    out.push_str("</mark>");
    out.push_str(&body[me..win_end]);
    if win_end < body.len() {
        out.push_str("...");
    }
    out
}

/// Zero-stemming, zero-allocation direct snippet highlighter when the exact body token position
/// is already known from positional phrase matching.
pub fn highlight_snippet_at_pos(
    body: &str,
    start_tok_pos: u32,
    phrase_len: usize,
) -> Option<String> {
    if body.is_empty() || phrase_len == 0 {
        return None;
    }
    let target_start = start_tok_pos as usize;
    let target_end = target_start + phrase_len - 1;
    let mut ms = None;
    let mut me = None;

    if body.is_ascii() {
        let bytes = body.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut tok_idx = 0usize;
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
            if tok_idx == target_start {
                ms = Some(s);
            }
            if tok_idx == target_end {
                me = Some(i);
                break;
            }
            tok_idx += 1;
        }
    } else {
        let mut tok_idx = 0usize;
        let mut in_tok = false;
        let mut s = 0usize;
        for (bi, ch) in body.char_indices() {
            if ch.is_alphanumeric() {
                if !in_tok {
                    s = bi;
                    in_tok = true;
                }
            } else if in_tok {
                if tok_idx == target_start {
                    ms = Some(s);
                }
                if tok_idx == target_end {
                    me = Some(bi);
                    break;
                }
                tok_idx += 1;
                in_tok = false;
            }
        }
        if in_tok && me.is_none() {
            if tok_idx == target_start {
                ms = Some(s);
            }
            if tok_idx == target_end {
                me = Some(body.len());
            }
        }
    }

    match (ms, me) {
        (Some(s), Some(e)) => Some(format_window(body, s, e)),
        _ => None,
    }
}

/// Streaming fallback highlighter (reuses thread-local stemmer, zero whole-doc `String` Vec).
pub fn highlight_snippet(
    body: &str,
    query_stems: &[String],
    is_phrase: bool,
    mode: StemmerMode,
) -> String {
    if body.is_empty() || query_stems.is_empty() {
        return body.chars().take(180).collect();
    }
    let analyzer = Analyzer::new(mode);
    let qlen = query_stems.len();
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut buf = [0u8; 64];
    let mut first_single: Option<(usize, usize)> = None;
    let mut phrase_start_byte = 0usize;
    let mut matched_prefix = 0usize;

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
        let tok_len = i - s;
        let check_stem = |stem: &str,
                          first_single: &mut Option<(usize, usize)>,
                          phrase_start: &mut usize,
                          matched_prefix: &mut usize|
         -> Option<(usize, usize)> {
            if first_single.is_none() && query_stems.iter().any(|q| q == stem) {
                *first_single = Some((s, i));
                if !is_phrase || qlen < 2 {
                    return Some((s, i));
                }
            }
            if is_phrase && qlen >= 2 {
                if stem == query_stems[*matched_prefix] {
                    if *matched_prefix == 0 {
                        *phrase_start = s;
                    }
                    *matched_prefix += 1;
                    if *matched_prefix == qlen {
                        return Some((*phrase_start, i));
                    }
                } else if stem == query_stems[0] {
                    *phrase_start = s;
                    *matched_prefix = 1;
                } else {
                    *matched_prefix = 0;
                }
            }
            None
        };

        let found = if tok_len <= buf.len() {
            for (dst, &src) in buf[..tok_len].iter_mut().zip(&bytes[s..i]) {
                *dst = src.to_ascii_lowercase();
            }
            #[expect(
                unsafe_code,
                reason = "ASCII alphanumeric token lowercased into stack buffer is valid UTF-8"
            )]
            let lower = unsafe { std::str::from_utf8_unchecked(&buf[..tok_len]) };
            analyzer.with_stem_lower(lower, |st| {
                check_stem(st, &mut first_single, &mut phrase_start_byte, &mut matched_prefix)
            })
        } else {
            let lower = body[s..i].to_ascii_lowercase();
            analyzer.with_stem_lower(&lower, |st| {
                check_stem(st, &mut first_single, &mut phrase_start_byte, &mut matched_prefix)
            })
        };

        if let Some((ms, me)) = found {
            return format_window(body, ms, me);
        }
    }

    match first_single {
        Some((ms, me)) => format_window(body, ms, me),
        None => body.chars().take(180).collect(),
    }
}
