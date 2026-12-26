//! Takes a word that no document has for one with the same first letter that is one or two edits
//! away. The other words of the search say which: the one that shares more documents with them than
//! chance would give.

use super::combined::left_out;
use super::expand::prefix_within_osa;
use super::filter::{build_excluded_bitmap, resolve_filter_cached};
use super::{execute_search_multi_inner, search_parts, Part, PARALLEL_SEG_THRESHOLD};
use crate::analyzer::{damerau_levenshtein_bounded, lowercase, with_lower, words, Analyzer};
use crate::combined::{plain_words, Lists};
use crate::doc::{Correction, FieldMask, FilterSpec, QueryKind, SearchRequest};
use crate::fold::shown;
use crate::schema::IndexSchema;
use crate::segment::{CachedFilter, MmapSegment, SegmentTombstones};
use rayon::prelude::*;
use rustc_hash::FxHashSet;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

/// Only the first misspelled words of a search are corrected. A person's search has one or two.
const MAX_CORRECTED: usize = 3;
/// Bytes of a word, as someone typed or wrote it, that can be corrected or shown. With enough accents on a
/// letter, a word of six letters can have any length, and an answer has both words.
const MAX_WORD_BYTES: usize = 256;
/// Of the other words, the rarest this many decide.
const MAX_OTHERS: usize = 3;
/// How many searches count documents for one search, at most, however many words it has. Each has
/// one or two words. So a search runs 101 at most, itself included, and an `msearch` of 128 runs
/// 12,928. A word stays as typed when choosing for it could take more counts than are left. With a
/// filter, each corrected word takes one or two searches more, which `DOCUMENTS_READ` limits.
const MAX_COUNTS: usize = 100;

/// Which documents are read, at most, to see how the caller's own documents write a word: the first
/// and how many. The first few nearly always tell.
const DOCUMENTS_READ: [(usize, usize); 2] = [(0, 3), (3, 27)];

/// A word, the fields that it is looked for in, and what the groups that it stands in leave out.
#[derive(Clone)]
struct Word<'a> {
    text: String,
    /// As typed, it has at most `MAX_WORD_BYTES`.
    is_short: bool,
    fields: FieldMask,
    none: Vec<&'a QueryKind>,
}

/// Most short words are one edit from another, and so are codes and numbers. So a word needs six
/// letters and nothing but letters. Edits are counted in bytes, so the letters are those of ASCII. An
/// accent does not matter, because `word` has none.
fn can_be_typo(word: &str) -> bool {
    word.len() >= 6 && word.bytes().all(|b| b.is_ascii_lowercase())
}

/// Whether `typed` is a word that `c` corrects. A long one with the same letters stays as typed.
pub(super) fn is_of(c: &Correction, typed: &str) -> bool {
    typed.len() <= MAX_WORD_BYTES && lowercase(typed) == lowercase(&c.word)
}

/// The corrections for the words of a plain search. All counts are those of searches with the filter
/// and the exclusions of `req`, so only documents that the search may find decide, and each word
/// is one that they have.
pub(super) fn corrections(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    req: &SearchRequest,
) -> io::Result<Vec<Correction>> {
    let analyzer = Analyzer::new(schema.stemmer);
    // The stems that no word is taken for, because the search has or excludes them.
    let excluded: Vec<String> = req.exclude_terms.iter().map(|t| analyzer.stem_owned(t)).collect();
    let mut taken: FxHashSet<String> = excluded.iter().cloned().collect();
    // What the whole search leaves out is found once, and what a group leaves out with each count.
    let outermost: &[QueryKind] =
        if let QueryKind::Combined { none, .. } = &req.query { none } else { &[] };
    let mut searched: Vec<Word<'_>> = Vec::new();
    let mut typed: Vec<&String> = Vec::new();
    plain_words(&req.query, false, &mut Vec::new(), &mut |words, fields, is_excluded, none| {
        if is_excluded {
            taken.extend(words.iter().map(|w| analyzer.stem_owned(w)));
        } else {
            let none = none[outermost.len()..].to_vec();
            let of = |w: &String| Word {
                text: lowercase(w),
                is_short: w.len() <= MAX_WORD_BYTES,
                fields,
                none: none.clone(),
            };
            typed.extend(words);
            searched.extend(words.iter().map(of));
        }
    });
    let in_groups: FxHashSet<&QueryKind> = searched.iter().flat_map(|w| &w.none).copied().collect();
    let cost = 1 + in_groups.len();
    // The rarest words that some document has, and the words to correct.
    let (mut others, mut unknown): (Vec<(u32, Word<'_>)>, Vec<Word<'_>>) = (Vec::new(), Vec::new());
    for word in searched {
        let stem = analyzer.stem_owned(&word.text);
        let in_segments =
            parts.iter().flat_map(|p| p.segments).filter_map(|s| s.dict().lookup_term(&stem));
        let in_memory = parts.iter().map(|p| p.l0.term_df(&stem));
        let docs = in_segments.map(|(_, m)| m.df).chain(in_memory).fold(0, u32::saturating_add);
        if docs > 0 {
            if taken.insert(stem) {
                others.push((docs, word));
                others.sort_unstable_by(|(n, a), (m, b)| (n, &a.text).cmp(&(m, &b.text)));
                others.truncate(MAX_OTHERS);
            }
        } else if unknown.len() < MAX_CORRECTED
            && word.is_short
            && can_be_typo(&word.text)
            && !unknown.iter().any(|w| w.text == word.text)
            && schema.expand_synonyms(&word.text).len() == 1
        {
            unknown.push(word);
        }
    }
    if unknown.is_empty() {
        return Ok(Vec::new());
    }

    // Found once here, not again for each count.
    let without_excluded: Vec<_> = parts
        .iter()
        .map(|p| {
            let mut slots = p.l0.slots_with_any(&excluded);
            let mut tombstones = without(*p, &req.filter, &excluded);
            if !outermost.is_empty() {
                let (in_segments, in_memory) = left_out(*p, schema, outermost);

                slots.extend(in_memory);
                let before = tombstones.as_deref().unwrap_or(p.tombstones);
                let both = before.iter().zip(&in_segments).map(|(t, bm)| t.with_union_bitmap(bm));
                tombstones = Some(both.collect());
            }
            (slots, tombstones)
        })
        .collect();
    let parts: Vec<Part<'_>> = parts
        .iter()
        .zip(&without_excluded)
        .map(|(p, (slots, tombstones))| Part {
            tombstones: tombstones.as_deref().unwrap_or(p.tombstones),
            l0_excluded: Some(slots),
            ..*p
        })
        .collect();

    // One count is for all documents, and one for each of the others. What groups leave out is looked
    // for in each count, and so uses up more of them.
    let mut counts_left = (MAX_COUNTS - 1).saturating_sub(others.len() * cost);
    let documents_with = |words: &[&Word<'_>]| {
        #[cfg(test)]
        COUNTS.set(COUNTS.get() + 1);
        let of = |words: &[&Word<'_>], field_mask| QueryKind::Terms {
            terms: words.iter().map(|w| w.text.clone()).collect(),
            require_all: true,
            field_mask,
            highlight: false,
        };
        let mut seen = FxHashSet::default();
        let none = words.iter().flat_map(|w| &w.none).filter(|q| seen.insert(**q));
        let none: Vec<QueryKind> = none.map(|q| (*q).clone()).collect();
        let query = match words {
            [] => QueryKind::MatchAll,
            [first, rest @ ..]
                if none.is_empty() && rest.iter().all(|w| w.fields == first.fields) =>
            {
                of(words, first.fields)
            }
            _ => {
                let all = words.iter().map(|w| of(&[*w], w.fields)).collect();
                Lists { all, none, ..Lists::default() }.into_query(false)
            }
        };
        let all = SearchRequest {
            query,
            filter: req.filter.clone(),
            field_weights: req.field_weights,
            need_exact_total: true,
            enable_proximity_boost: false,
            limit: 1,
            ..SearchRequest::default()
        };
        // Cannot fail, as it reads no document.
        let count = |p| {
            execute_search_multi_inner(p, schema, &all, false, false).map_or(0, |r| r.total_hits)
        };
        parts.iter().map(|p| count(*p)).sum::<u64>()
    };
    let documents = documents_with(&[]) as f64;
    let others: Vec<(u64, &Word<'_>)> =
        others.iter().map(|(_, w)| (documents_with(&[w]), w)).filter(|o| o.0 > 0).collect();
    // How much more often than by chance, how often at all, and how common the word is.
    let score = |word: &Word<'_>| {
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
    let mut correct = |asked: &Word<'_>| {
        let word = &asked.text;
        let most_edits = if word.len() >= 8 { 2 } else { 1 };
        let taken_for = (1..=most_edits).find_map(|edits| {
            // One word for each stem, because a search for either finds the same.
            let mut near = BTreeMap::new();
            for w in near_words(&parts, word, edits) {
                near.entry(analyzer.stem_owned(&w)).or_insert(w);
            }
            near.retain(|stem, _| !taken.contains(stem));
            counts_left = counts_left.checked_sub(near.len() * (1 + others.len()) * cost)?;
            let scored =
                near.into_values().map(|w| (score(&Word { text: w.clone(), ..asked.clone() }), w));
            let fits = scored.filter(|((_, shared, having), _)| {
                *shared > 0 || (others.is_empty() && *having > 0)
            });
            let best = fits.max_by(|(a, x), (b, y)| {
                a.0.total_cmp(&b.0).then((a.1, a.2).cmp(&(b.1, b.2))).then(y.cmp(x))
            });
            best.map(|(_, w)| w)
        })?;
        Some(Correction { word: word.clone(), taken_for })
    };
    let mut corrected = Vec::new();
    for mut c in unknown.iter().filter_map(&mut correct) {
        let none = unknown.iter().find(|w| w.text == c.word).map_or(&[][..], |w| &w.none);
        let seen = as_documents_write_it(&parts, schema, &req.filter, none, &c)?;
        // Without a filter, the word is one that every search may show.
        if seen.map(|w| c.taken_for = w).is_some() || req.filter.is_empty() {
            corrected.push(c);
        }
    }
    for c in &mut corrected {
        let word = typed.iter().find(|t| is_of(c, t));
        c.word = word.map_or_else(String::new, |t| t.to_lowercase());
    }
    Ok(corrected)
}

/// The tombstones with the documents that have any of the `excluded` stems added, of those that
/// `filter` lets through. `None` when there is nothing to add.
fn without(
    part: Part<'_>,
    filter: &FilterSpec,
    excluded: &[String],
) -> Option<Vec<SegmentTombstones>> {
    if excluded.is_empty() {
        return None;
    }
    let Part { segments, tombstones, .. } = part;
    let one = |(seg, deleted): (&Arc<MmapSegment>, &SegmentTombstones)| {
        let allowed = resolve_filter_cached(seg, filter);
        let (bitmap, range) = match &allowed {
            Some(CachedFilter::Empty) => return deleted.clone(),
            Some(CachedFilter::Bitmap(bm)) => (Some(bm.as_ref()), None),
            Some(CachedFilter::Range(lo, hi)) => (None, Some((*lo, *hi))),
            Some(CachedFilter::Exclude(_)) | None => (None, None),
        };
        deleted.with_union_bitmap(&build_excluded_bitmap(seg, excluded, bitmap, range))
    };
    Some(if segments.len() >= PARALLEL_SEG_THRESHOLD {
        segments.par_iter().zip(tombstones).map(one).collect()
    } else {
        segments.iter().zip(tombstones).map(one).collect()
    })
}

/// The form of the word `c` was taken for that is in a document that `filter` lets through, the
/// nearest to what was typed, with the accents that it mostly has there. The index knows which
/// documents have a word in any of its forms, but not in which, so `c` can name one that only other
/// documents have, and it knows no accents.
fn as_documents_write_it(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    filter: &FilterSpec,
    none: &[&QueryKind],
    c: &Correction,
) -> io::Result<Option<String>> {
    // A document that only has a synonym does not have the word.
    let schema = IndexSchema { synonyms: Vec::new(), ..schema.clone() };
    let mut query = QueryKind::Terms {
        terms: vec![c.taken_for.clone()],
        require_all: false,
        field_mask: FieldMask::All,
        highlight: false,
    };
    if !none.is_empty() {
        let none = none.iter().map(|q| (*q).clone()).collect();
        query = Lists { all: vec![query], none, ..Lists::default() }.into_query(false);
    }
    let mut req = SearchRequest {
        query,
        filter: filter.clone(),
        include_docs: true,
        ..SearchRequest::default()
    };
    let analyzer = Analyzer::new(schema.stemmer);
    let stem = analyzer.stem_owned(&c.taken_for);
    let letter = c.word.as_bytes()[0];
    let edits_to = |w: &str| damerau_levenshtein_bounded(&c.word, w, 2).unwrap_or(u8::MAX);
    let near = edits_to(&c.taken_for);
    // Of each form how many edits away it is, and how often it was read.
    let mut forms: BTreeMap<String, (u8, Reverse<u32>)> = BTreeMap::new();
    for (offset, limit) in DOCUMENTS_READ {
        (req.offset, req.limit) = (offset, limit);
        let found = search_parts(parts, &schema, &req, false, false)?.hits;
        for doc in found.into_iter().filter_map(|h| h.doc) {
            for text in [&doc.title, &doc.code, &doc.body] {
                for written in words(text).filter(|w| w.len() <= MAX_WORD_BYTES) {
                    with_lower(written, |w| {
                        if w.as_bytes()[0] == letter && analyzer.with_stem_lower(w, |s| s == stem) {
                            let known = forms.entry(shown(written));
                            known.or_insert_with(|| (edits_to(w), Reverse(0))).1 .0 += 1;
                        }
                    });
                }
            }
        }
        if forms.values().any(|(edits, _)| *edits <= near) {
            break;
        }
    }
    Ok(forms.into_iter().min_by_key(|(_, rank)| *rank).map(|(form, _)| form))
}

/// The words at most `edits` from `word` that start with the same letter, in order.
fn near_words(parts: &[Part<'_>], word: &str, edits: u8) -> Vec<String> {
    let letter = word.as_bytes()[0];
    let is_near = |w: &str| {
        w.as_bytes().first() == Some(&letter)
            && damerau_levenshtein_bounded(word, w, edits).is_some()
    };
    let mut out: Vec<String> = parts.iter().flat_map(|p| p.l0.words(is_near)).collect();
    let most = usize::from(edits);
    let lengths = (word.len() - most, word.len() + most);
    for infix in parts.iter().flat_map(|p| p.segments).map(|s| s.infix()) {
        for block in infix.blocks_with_prefix(&[letter]) {
            let (start, len) = infix.common_start(block);
            if infix.has_length(block, lengths.0, lengths.1)
                && prefix_within_osa(&start[..len], word.as_bytes(), most)
            {
                infix.for_each_in_block(block, lengths.0..lengths.1 + 1, |w, _| {
                    if let Some(w) = std::str::from_utf8(w).ok().filter(|w| is_near(w)) {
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

#[cfg(test)]
thread_local! {
    static COUNTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::{COUNTS, MAX_CORRECTED, MAX_COUNTS};
    use crate::schema::StemmerMode;
    use crate::{DocInput, IndexSchema, QueryKind, SearchRequest, TalonEngine};

    /// A word of eight letters for each number. Two of them differ in three letters or more.
    fn word(n: usize) -> String {
        let letter = |n: usize| char::from(b'a' + (n % 26) as u8);
        let (a, b) = (letter(n), letter(n / 26));
        format!("m{a}{b}{a}{b}{a}{b}m")
    }

    #[test]
    fn a_long_search_counts_as_seldom_as_a_short_one() {
        let dir = std::env::temp_dir().join(format!("talon_counts_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema = IndexSchema { stemmer: StemmerMode::None, ..IndexSchema::default() };
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();

        // The last word has 78 words near it, all known.
        let near = |i: u8| {
            let mut w = *b"zzzzzzz";
            w[1 + usize::from(i) % 6] = b'a' + i / 6;
            String::from_utf8(w.to_vec()).unwrap()
        };
        let mut words: Vec<String> = (0..600).map(word).collect();
        words.extend((0..78).map(near));
        let doc = DocInput { id: 1, body: words.join(" "), ..DocInput::default() };
        engine.upsert_live(doc).unwrap();
        let run = |terms: Vec<String>| {
            COUNTS.set(0);
            let query = QueryKind::Terms {
                terms,
                require_all: false,
                field_mask: crate::FieldMask::All,
                highlight: false,
            };
            let req = SearchRequest { query, correct_typos: true, ..SearchRequest::default() };
            let corrected = engine.search(&req).unwrap().corrected.len();
            assert_eq!(engine.search_unclamped(&req).unwrap().corrected.len(), corrected);
            (corrected, COUNTS.get() / 2)
        };
        // `x` for the last letter.
        let wrong = |n: usize| format!("{}x", &word(n)[..7]);
        let misspelled: Vec<String> = (0..1024).map(|n| wrong(n % 600)).collect();
        assert_eq!(run(misspelled), (MAX_CORRECTED, 1 + MAX_CORRECTED));
        let mut one: Vec<String> = (1..1024).map(|n| word(1 + n % 599)).collect();
        one.push(wrong(0));
        assert_eq!(run(one), (1, 1 + 3 + 4));
        const { assert!(1 + 78 < MAX_COUNTS && 2 + 78 * 2 > MAX_COUNTS) };
        assert_eq!(run(vec!["zzzzzzz".into()]), (1, 79));
        assert_eq!(run(vec!["zzzzzzz".into(), word(1)]), (0, 2));
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A word of more than 256 bytes stays as typed, also beside a short one with the same letters.
    #[test]
    fn only_the_short_one_of_two_equal_mistakes_is_corrected() {
        let dir = std::env::temp_dir().join(format!("talon_long_typo_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let doc = |id, body: &str| DocInput { id, body: body.into(), ..DocInput::default() };
        engine.upsert_batch_live(vec![doc(1, "attendance"), doc(2, "attendance list")]).unwrap();
        let long = format!("a{}tendance", "\u{301}".repeat(125));
        for terms in [["atendance", &long], [&long, "atendance"]] {
            let query = QueryKind::Terms {
                terms: terms.map(str::to_owned).to_vec(),
                require_all: true,
                field_mask: crate::FieldMask::All,
                highlight: false,
            };
            let req = SearchRequest { query, ..SearchRequest::default() };
            let found =
                engine.search(&SearchRequest { correct_typos: true, ..req.clone() }).unwrap();
            assert_eq!((found.corrected.len(), found.hits.len()), (1, 0));
            let found = engine.search(&SearchRequest { suggest_spelling: true, ..req }).unwrap();
            let want = terms.join(" AND ").replace("atendance", "attendance");
            assert_eq!(found.did_you_mean, Some(want));
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
