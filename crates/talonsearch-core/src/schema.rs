use serde::{Deserialize, Serialize};

/// Per-index stemming configuration (18 Snowball languages + `none`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StemmerMode {
    #[default]
    English,
    None,
    Arabic,
    Danish,
    Dutch,
    Finnish,
    French,
    German,
    Greek,
    Hungarian,
    Italian,
    Norwegian,
    Portuguese,
    Romanian,
    Russian,
    Spanish,
    Swedish,
    Tamil,
    Turkish,
}

/// Per-index schema controlling tokenization, stemming, infix grams, field weights, and synonyms.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexSchema {
    #[serde(default)]
    pub stemmer: StemmerMode,
    /// Minimum infix substring length (e.g. `Some(2)` enables dictionary-side 2/3-gram infix).
    /// Set to `None` on pure content indexes to skip infix gram storage.
    #[serde(default = "default_infix_len")]
    pub min_infix_len: Option<u8>,
    #[serde(default = "default_w_title")]
    pub weight_title: f32,
    #[serde(default = "default_w_code")]
    pub weight_code: f32,
    #[serde(default = "default_w_body")]
    pub weight_body: f32,
    /// Number of documents compressed together per docstore Zstd block (`4`, `8`, or `16`; default `8`).
    /// Smaller blocks cut snippet/`getDoc` decode latency (`8` is 2.3x faster than `16` at +~2% disk).
    #[serde(default = "default_docstore_block_size")]
    pub docstore_block_size: u16,
    /// Optional bidirectional synonym groups expanded at query time (e.g. `[["writeup", "warning", "disciplinary"]]`).
    #[serde(default)]
    pub synonyms: Vec<Vec<String>>,
}

#[expect(clippy::unnecessary_wraps, reason = "serde default fn for Option<u8>")]
const fn default_infix_len() -> Option<u8> {
    Some(2)
}
const fn default_w_title() -> f32 {
    3.0
}
const fn default_w_code() -> f32 {
    2.5
}
const fn default_w_body() -> f32 {
    1.0
}
const fn default_docstore_block_size() -> u16 {
    8
}

impl Default for IndexSchema {
    fn default() -> Self {
        Self {
            stemmer: StemmerMode::English,
            min_infix_len: Some(2),
            weight_title: 3.0,
            weight_code: 2.5,
            weight_body: 1.0,
            docstore_block_size: 8,
            synonyms: Vec::new(),
        }
    }
}

impl IndexSchema {
    /// Returns the normalized docstore Zstd block size (`4`, `8`, or `16`; defaults to `8`).
    #[inline]
    pub const fn normalized_docstore_block_size(&self) -> usize {
        match self.docstore_block_size {
            4 => 4,
            16 => 16,
            _ => 8,
        }
    }

    /// Preset for admin / identifier / exact-match indexes (no stemming, `min_infix_len = 2`).
    pub fn exact_infix() -> Self {
        Self { stemmer: StemmerMode::None, min_infix_len: Some(2), ..Self::default() }
    }

    /// Expand a query token with configured single-word synonyms (lowercased).
    pub fn expand_synonyms(&self, token_lower: &str) -> Vec<String> {
        let mut out = vec![token_lower.to_owned()];
        for group in &self.synonyms {
            if group.iter().any(|s| s.eq_ignore_ascii_case(token_lower)) {
                for s in group {
                    let low = s.to_ascii_lowercase();
                    if !out.contains(&low) {
                        out.push(low);
                    }
                }
            }
        }
        out
    }
}
