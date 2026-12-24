//! Takes a word that no document has for one with the same first letter that is one or two edits
//! away. The other words of the search say which: the one that shares more documents with them than
//! chance would give.

use super::execute_search_multi_inner;
use super::expand::prefix_within_osa;
use crate::analyzer::{damerau_levenshtein_bounded, lowercase, Analyzer};
use crate::doc::{Correction, QueryKind, SearchRequest};
use crate::memtable::L0Memtable;
use crate::schema::IndexSchema;
use crate::segment::{MmapSegment, SegmentTombstones};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Of the other words, the rarest this many decide.
const MAX_OTHERS: usize = 3;
/// Of more candidates, only the first in the alphabet are counted.
const MAX_CANDIDATES: usize = 64;

/// Most short words are one edit from another, and so are codes and numbers. So a word needs six
/// letters and nothing but letters. Edits are counted in bytes, so the letters are those of ASCII.
fn can_be_typo(word: &str) -> bool {
    word.len() >= 6 && word.bytes().all(|b| b.is_ascii_lowercase())
}

/// The corrections for the words of a plain search. All counts are those of searches with the filter
/// of `req`, so only documents that the search may see decide.
pub(super) fn corrections(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    schema: &IndexSchema,
    req: &SearchRequest,
) -> Vec<Correction> {
    let QueryKind::Terms { terms, field_mask, .. } = &req.query else {
        return Vec::new();
    };
    let analyzer = Analyzer::new(schema.stemmer);
    // The words that some document has, by their stems, and those to correct.
    let (mut known, mut unknown) = (BTreeMap::new(), Vec::new());
    for word in terms.iter().map(|t| lowercase(t)) {
        let stem = analyzer.stem_owned(&word);
        if segments.iter().any(|s| s.dict.lookup_term(&stem).is_some()) || l0.term_df(&stem) > 0 {
            known.insert(stem, word);
        } else if can_be_typo(&word)
            && !unknown.contains(&word)
            && schema.expand_synonyms(&word).len() == 1
        {
            unknown.push(word);
        }
    }
    if unknown.is_empty() {
        return Vec::new();
    }

    let documents_with = |words: &[&String]| {
        let query = QueryKind::Terms {
            terms: words.iter().map(|w| (*w).clone()).collect(),
            require_all: true,
            field_mask: *field_mask,
            highlight_body: false,
        };
        let all = SearchRequest {
            query: if words.is_empty() { QueryKind::MatchAll } else { query },
            filter: req.filter.clone(),
            exclude_terms: req.exclude_terms.clone(),
            field_weights: req.field_weights,
            need_exact_total: true,
            enable_proximity_boost: false,
            limit: 1,
            ..SearchRequest::default()
        };
        execute_search_multi_inner(segments, tombstones, l0, schema, &all, false, false).total_hits
    };
    let documents = documents_with(&[]) as f64;
    let mut others: Vec<(u64, &String)> =
        known.values().map(|w| (documents_with(&[w]), w)).filter(|o| o.0 > 0).collect();
    others.sort_unstable();
    others.truncate(MAX_OTHERS);
    // How much more often than by chance, how often at all, and how common the word is.
    let score = |word: &String| {
        let having = documents_with(&[word]);
        let (mut more, mut shared) = (0.0, 0);
        for &(other, w) in others.iter().filter(|_| having > 0) {
            let both = documents_with(&[word, w]);
            shared += both;
            if both > 0 {
                let chance = having as f64 * other as f64 / documents;
                more += (both as f64 * (both as f64 / chance).ln()).max(0.0);
            }
        }
        (more, shared, having)
    };
    let correct = |word: String| {
        let most_edits = if word.len() >= 8 { 2 } else { 1 };
        let taken_for = (1..=most_edits).find_map(|edits| {
            // One word for each stem, because a search for either finds the same.
            let mut near = BTreeMap::new();
            for w in near_words(segments, l0, &word, edits) {
                near.entry(analyzer.stem_owned(&w)).or_insert(w);
            }
            near.retain(|stem, _| !known.contains_key(stem));
            let scored = near.into_values().take(MAX_CANDIDATES).map(|w| (score(&w), w));
            let fits = scored.filter(|((_, shared, having), _)| {
                *shared > 0 || (others.is_empty() && *having > 0)
            });
            let best = fits.max_by(|(a, x), (b, y)| {
                a.0.total_cmp(&b.0).then((a.1, a.2).cmp(&(b.1, b.2))).then(y.cmp(x))
            });
            best.map(|(_, w)| w)
        })?;
        Some(Correction { word, taken_for })
    };
    unknown.into_iter().filter_map(correct).collect()
}

/// The words at most `edits` from `word` that start with the same letter, in order.
fn near_words(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    word: &str,
    edits: u8,
) -> Vec<String> {
    let letter = word.as_bytes()[0];
    let is_near = |w: &str| {
        w.as_bytes().first() == Some(&letter)
            && damerau_levenshtein_bounded(word, w, edits).is_some()
    };
    let mut out = l0.words(is_near);
    let most = usize::from(edits);
    let lengths = (word.len() - most, word.len() + most);
    for list in segments.iter().map(|s| s.words_from(letter)) {
        for block in 0..list.block_count() {
            let (start, len) = list.block_common_prefix_fast(block);
            if prefix_within_osa(&start[..len], word.as_bytes(), most) {
                list.for_each_in_blocks(block, block + 1, lengths.0, lengths.1, |_, w| {
                    if is_near(w) {
                        out.push(w.to_owned());
                    }
                });
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}
