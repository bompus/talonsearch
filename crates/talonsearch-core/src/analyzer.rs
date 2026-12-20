use crate::schema::StemmerMode;
use rust_stemmers::{Algorithm, Stemmer};
use std::borrow::Cow;
use std::fmt;

pub struct Analyzer {
    mode: StemmerMode,
    stemmer: Option<Stemmer>,
}

impl fmt::Debug for Analyzer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Analyzer").field("mode", &self.mode).finish_non_exhaustive()
    }
}

impl Default for Analyzer {
    fn default() -> Self {
        Self::new(StemmerMode::English)
    }
}

impl Analyzer {
    pub fn new(mode: StemmerMode) -> Self {
        let stemmer = match mode {
            StemmerMode::English => Some(Stemmer::create(Algorithm::English)),
            StemmerMode::None => None,
        };
        Self { mode, stemmer }
    }

    #[inline]
    pub fn stem_lower<'a>(&self, lower: &'a str) -> Cow<'a, str> {
        match &self.stemmer {
            Some(st) if lower.len() >= 3 => st.stem(lower),
            _ => Cow::Borrowed(lower),
        }
    }

    #[inline]
    pub fn stem_owned(&self, raw: &str) -> String {
        let lower = raw.to_ascii_lowercase();
        self.stem_lower(&lower).into_owned()
    }

    /// Zero-allocation ASCII fast-path tokenizer; falls back to Unicode `char::is_alphanumeric`.
    #[inline]
    pub fn tokenize_for_each<F>(&self, text: &str, mut cb: F)
    where
        F: FnMut(&str, &str, u32),
    {
        if text.is_ascii() {
            let bytes = text.as_bytes();
            let len = bytes.len();
            let mut i = 0usize;
            let mut pos = 0u32;
            let mut buf = [0u8; 64];
            let mut long_buf = String::new();

            while i < len {
                while i < len && !bytes[i].is_ascii_alphanumeric() {
                    i += 1;
                }
                if i >= len {
                    break;
                }
                let start = i;
                while i < len && bytes[i].is_ascii_alphanumeric() {
                    i += 1;
                }
                let tok_len = i - start;
                if tok_len <= buf.len() {
                    for (dst, &src) in buf[..tok_len].iter_mut().zip(&bytes[start..i]) {
                        *dst = src.to_ascii_lowercase();
                    }
                    #[expect(
                        unsafe_code,
                        reason = "input slice verified ASCII so lowercased bytes are valid UTF-8"
                    )]
                    let lower = unsafe { std::str::from_utf8_unchecked(&buf[..tok_len]) };
                    let stemmed = self.stem_lower(lower);
                    cb(lower, stemmed.as_ref(), pos);
                } else {
                    long_buf.clear();
                    for &src in &bytes[start..i] {
                        long_buf.push(src.to_ascii_lowercase() as char);
                    }
                    let stemmed = self.stem_lower(&long_buf);
                    cb(&long_buf, stemmed.as_ref(), pos);
                }
                pos += 1;
            }
            return;
        }

        let mut pos = 0u32;
        let mut lower = String::new();
        for tok in text.split(|c: char| !c.is_alphanumeric()) {
            if tok.is_empty() {
                continue;
            }
            lower.clear();
            for ch in tok.chars() {
                for lc in ch.to_lowercase() {
                    lower.push(lc);
                }
            }
            let stemmed = self.stem_lower(&lower);
            cb(&lower, stemmed.as_ref(), pos);
            pos += 1;
        }
    }
}

/// Bounded Optimal String Alignment (Damerau-Levenshtein) distance with early exit.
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
    if alen > 63 || blen > 63 {
        return None;
    }

    let mut prev2 = [0u8; 64];
    let mut prev1 = [0u8; 64];
    let mut curr = [0u8; 64];
    for (j, slot) in prev1.iter_mut().enumerate().take(blen + 1) {
        *slot = j as u8;
    }
    for i in 1..=alen {
        curr[0] = i as u8;
        let mut row_min = curr[0];
        for j in 1..=blen {
            let cost = u8::from(ab[i - 1] != bb[j - 1]);
            let mut val = (prev1[j] + 1).min(curr[j - 1] + 1).min(prev1[j - 1] + cost);
            if i > 1 && j > 1 && ab[i - 1] == bb[j - 2] && ab[i - 2] == bb[j - 1] {
                val = val.min(prev2[j - 2] + 1);
            }
            curr[j] = val;
            if val < row_min {
                row_min = val;
            }
        }
        if (row_min as usize) > md {
            return None;
        }
        prev2[..=blen].copy_from_slice(&prev1[..=blen]);
        prev1[..=blen].copy_from_slice(&curr[..=blen]);
    }
    let d = prev1[blen];
    if d <= max_dist {
        Some(d)
    } else {
        None
    }
}

/// Highlight matched phrase or terms in a ~180-char window with `<mark>...</mark>`.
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
    let mut spans: Vec<(usize, usize, String)> = Vec::new();
    let bytes = body.as_bytes();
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
        let stem = analyzer.stem_owned(&body[s..i]);
        spans.push((s, i, stem));
    }

    let mut match_byte_range: Option<(usize, usize)> = None;
    if is_phrase && query_stems.len() >= 2 && spans.len() >= query_stems.len() {
        let qlen = query_stems.len();
        for idx in 0..=spans.len() - qlen {
            let mut ok = true;
            for k in 0..qlen {
                if spans[idx + k].2 != query_stems[k] {
                    ok = false;
                    break;
                }
            }
            if ok {
                match_byte_range = Some((spans[idx].0, spans[idx + qlen - 1].1));
                break;
            }
        }
    }
    if match_byte_range.is_none() {
        for &(s, e, ref st) in &spans {
            if query_stems.iter().any(|q| q == st) {
                match_byte_range = Some((s, e));
                break;
            }
        }
    }

    let Some((ms, me)) = match_byte_range else {
        return body.chars().take(180).collect();
    };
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
