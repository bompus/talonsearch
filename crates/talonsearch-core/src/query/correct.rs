//! Takes a word that no document has for one with the same first letter that is one or two edits
//! away. The other words of the search say which: the one that shares more documents with them than
//! chance would give.

use super::combined::left_out;
use super::filter::{build_excluded_bitmap, resolve_filter_cached};
use super::many::Weights;
use super::{execute_search_multi_inner, has_work_for_threads, search_parts, Part};
use crate::analyzer::{
    damerau_levenshtein_bounded, for_each_token_span, lowercase, with_lower, Analyzer,
};
use crate::clock::Ticks;
use crate::combined::{plain_words, Lists};
use crate::doc::{FieldMask, FilterSpec, QueryKind, SearchRequest, SearchResponse};
use crate::fold::shown;
use crate::keyed::{KeyedMap, KeyedSet};
use crate::schema::IndexSchema;
use crate::segment::{CachedFilter, MmapSegment, SegmentTombstones};
use crate::synonyms::Synonyms;
use rayon::prelude::*;
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

/// Only the first misspelled words of a search are corrected. A person's search has one or two.
const MAX_CORRECTED: usize = 3;
/// Bytes of a word, as someone typed or wrote it, that can be corrected or shown. With enough accents on a
/// letter, a word of six letters can have any length, and an answer has both words.
pub(super) const MAX_WORD_BYTES: usize = 256;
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

/// A word of the search, and the one that it is taken for.
pub(super) struct Correction {
    pub(super) word: String,
    pub(super) taken_for: String,
}

/// Fields that a word is looked for in, and what the groups that it stands in leave out.
type Scope<'a> = (FieldMask, Vec<&'a QueryKind>);

/// A word, and each place in the search that has it.
#[derive(Clone)]
struct Word<'a> {
    text: String,
    /// As typed in one place at least, it has at most `MAX_WORD_BYTES`.
    is_short: bool,
    scopes: Vec<Scope<'a>>,
}

impl<'a> Word<'a> {
    fn add(&mut self, scopes: Vec<Scope<'a>>) {
        for scope in scopes {
            if !self.scopes.contains(&scope) {
                self.scopes.push(scope);
            }
        }
    }

    /// The search for it in any of its places.
    fn query(&self) -> QueryKind {
        let of = |(fields, none): &Scope<'_>| {
            let word = all_of_words(vec![self.text.clone()], *fields);
            if none.is_empty() {
                return word;
            }
            let none = none.iter().map(|q| (*q).clone()).collect();
            Lists { all: vec![word], none, ..Lists::default() }.into_query(false)
        };
        if let [scope] = &self.scopes[..] {
            return of(scope);
        }
        Lists { any: self.scopes.iter().map(of).collect(), ..Lists::default() }.into_query(false)
    }
}

const fn all_of_words(terms: Vec<String>, field_mask: FieldMask) -> QueryKind {
    QueryKind::Terms { terms, require_all: true, field_mask, highlight: false }
}

/// Most short words are one edit from another, and so are codes and numbers. So a word needs some letters,
/// `shortest` at least, and nothing else. Edits are counted in bytes, so the letters are those of ASCII. An
/// accent does not matter, because `word` has none.
pub(super) fn can_be_typo(word: &str, shortest: usize) -> bool {
    word.len() >= shortest && word.bytes().all(|b| b.is_ascii_lowercase())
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
    let analyzer = Analyzer::new(schema.language);
    // The stems that no word is taken for, because the search has or excludes them.
    let excluded: Vec<String> = req.exclude_terms.iter().map(|t| analyzer.stem_owned(t)).collect();
    let mut taken: KeyedSet<String> = excluded.iter().cloned().collect();
    // What the whole search leaves out is found once, and what a group leaves out with each count.
    let outermost: &[QueryKind] =
        if let QueryKind::Combined { none, .. } = &req.query { none } else { &[] };
    let mut searched: Vec<Word<'_>> = Vec::new();
    let mut places: KeyedMap<String, usize> = KeyedMap::default();
    let mut typed: Vec<Cow<'_, str>> = Vec::new();
    plain_words(&req.query, false, &mut Vec::new(), &mut |words, fields, is_excluded, none| {
        // An exclusion in some fields or in one group forbids no word elsewhere: the documents it leaves out
        // do not count.
        if !is_excluded {
            typed.extend(words.iter().map(|w| Cow::Borrowed(w.as_str())));
            for word in words {
                let (text, scope) = (lowercase(word), (fields, none[outermost.len()..].to_vec()));
                let at = *places.entry(text.clone()).or_insert(searched.len());
                if at == searched.len() {
                    searched.push(Word { text, is_short: false, scopes: Vec::new() });
                }
                searched[at].is_short |= word.len() <= MAX_WORD_BYTES;
                searched[at].add(vec![scope]);
            }
        }
    });
    super::near::dead_compound_prefix_tokens(
        &req.query,
        parts,
        schema,
        &req.filter,
        &mut Vec::new(),
        &mut |words, fields, none| {
            typed.extend(words.iter().cloned().map(Cow::Owned));
            for word in words {
                let (text, scope) = (lowercase(word), (fields, none[outermost.len()..].to_vec()));
                let at = *places.entry(text.clone()).or_insert(searched.len());
                if at == searched.len() {
                    searched.push(Word { text, is_short: false, scopes: Vec::new() });
                }
                searched[at].is_short |= word.len() <= MAX_WORD_BYTES;
                searched[at].add(vec![scope]);
            }
        },
    );
    let scopes = searched.iter().flat_map(|w| &w.scopes);
    let in_groups: KeyedSet<&QueryKind> = scopes.flat_map(|(_, none)| none).copied().collect();
    let cost = searched.iter().map(|w| w.scopes.len()).max().unwrap_or(1) + in_groups.len();
    // The rarest words that some document has, and the words to correct.
    let (mut others, mut unknown): (Vec<(u32, String, Word<'_>)>, Vec<Word<'_>>) =
        (Vec::new(), Vec::new());
    for word in searched {
        let stem = analyzer.stem_owned(&word.text);
        let in_memory = parts.iter().map(|p| p.l0.term_df(&stem));
        let docs = {
            let in_segments =
                parts.iter().flat_map(|p| p.segments).filter_map(|s| s.dict().lookup_term(&stem));
            in_segments.map(|(_, m)| m.df).chain(in_memory).fold(0, u32::saturating_add)
        };
        if docs > 0 {
            if taken.insert(stem.clone()) {
                others.push((docs, stem, word));
                crate::sort::unstable_by(&mut others, |(n, _, a), (m, _, b)| {
                    (n, &a.text).cmp(&(m, &b.text))
                });
                others.truncate(MAX_OTHERS);
            } else if let Some((.., known)) = others.iter_mut().find(|(_, s, _)| *s == stem) {
                known.add(word.scopes);
            }
        } else if unknown.len() < MAX_CORRECTED
            && word.is_short
            && can_be_typo(&word.text, 6)
            && !schema.synonyms.has(&word.text)
        {
            unknown.push(word);
        }
    }
    if unknown.is_empty() {
        return Ok(Vec::new());
    }

    // A pattern stands for the words of all indexes together, also where it says what is left out.
    let left = Lists { none: outermost.to_vec(), ..Lists::default() }.into_query(false);
    let is_one = parts.len() == 1;
    let counted = (!outermost.is_empty() && !is_one).then(|| Weights::alike(parts, schema, &left));
    // Found once here, not again for each count.
    let without_excluded: Vec<_> = parts
        .iter()
        .map(|p| {
            let mut slots = p.l0.slots_with_any(&excluded);
            let mut tombstones = without(*p, &req.filter, &excluded);
            if !outermost.is_empty() {
                let (in_segments, in_memory) = left_out(*p, schema, &left, counted.as_ref());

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
        // Words in the same fields and in no group are one list.
        let fields = |w: &Word<'_>| match &w.scopes[..] {
            [(fields, none)] if none.is_empty() => Some(*fields),
            _ => None,
        };
        let same = words.first().and_then(|w| fields(w));
        let query = match (words, same) {
            ([], _) => QueryKind::MatchAll,
            (_, Some(same)) if words.iter().all(|w| fields(w) == Some(same)) => {
                all_of_words(words.iter().map(|w| w.text.clone()).collect(), same)
            }
            ([word], _) => word.query(),
            _ => {
                let all = words.iter().map(|w| w.query()).collect();
                Lists { all, ..Lists::default() }.into_query(false)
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
        let total = |found: io::Result<SearchResponse>| found.map_or(0, |found| found.total_hits);
        if !is_one && matches!(all.query, QueryKind::Combined { .. }) {
            return total(search_parts(&parts, schema, &all, false, false));
        }
        let count = |p: Part<'_>| {
            let part_req = p.request_for(&all);
            total(execute_search_multi_inner(p, schema, &part_req, false, false))
        };
        parts.iter().map(|p| count(*p)).sum::<u64>()
    };
    let documents = documents_with(&[]) as f64;
    let others: Vec<(u64, &Word<'_>)> =
        others.iter().map(|(.., w)| (documents_with(&[w]), w)).filter(|o| o.0 > 0).collect();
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
        let scopes = unknown.iter().find(|w| w.text == c.word).map(|w| &w.scopes[..]);
        let query = in_any_field(&c.taken_for, scopes.unwrap_or_default());
        let seen = as_documents_write_it(&parts, schema, req, query, &c, false)?;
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
    let Part { segments, tombstones, clock, .. } = part;
    let filter = part.filter_for(filter);
    let one = |(seg, deleted): (&Arc<MmapSegment>, &SegmentTombstones)| {
        let allowed = resolve_filter_cached(seg, &filter, &Ticks::new(clock));
        let (bitmap, range) = match &allowed {
            Some(CachedFilter::Empty) => return deleted.clone(),
            Some(CachedFilter::Bitmap(bm)) => (Some(bm.as_ref()), None),
            Some(CachedFilter::Range(lo, hi)) => (None, Some((*lo, *hi))),
            Some(CachedFilter::Exclude(_)) | None => (None, None),
        };
        deleted.with_union_bitmap(&build_excluded_bitmap(
            seg,
            excluded,
            bitmap,
            range,
            &Ticks::new(clock),
        ))
    };
    #[cfg(target_family = "wasm")]
    {
        Some(segments.iter().zip(tombstones).map(one).collect())
    }
    #[cfg(not(target_family = "wasm"))]
    Some(if has_work_for_threads(segments) {
        segments.par_iter().zip(tombstones).map(|x| clock.thread(|| one(x))).collect()
    } else {
        segments.iter().zip(tombstones).map(one).collect()
    })
}

/// The search for a word in any field, of documents that a place in the search with these `scopes` allows.
fn in_any_field(word: &str, scopes: &[Scope<'_>]) -> QueryKind {
    let mut anywhere = Word { text: word.to_owned(), is_short: true, scopes: Vec::new() };
    if scopes.iter().all(|(_, none)| !none.is_empty()) {
        anywhere.add(scopes.iter().map(|(_, none)| (FieldMask::All, none.clone())).collect());
    }
    if anywhere.scopes.is_empty() {
        anywhere.scopes.push((FieldMask::All, Vec::new()));
    }
    anywhere.query()
}

/// The form of the word `c` was taken for that is in a document of `query` that the filter lets through, the
/// nearest to what was typed, with the accents that it mostly has there. The index knows which
/// documents have a word in any of its forms, but not in which, so `c` can name one that only other
/// documents have, and it knows no accents. With `soon`, one document decides, and the first place in it
/// with the form that `c` names, or with one as near.
pub(super) fn as_documents_write_it(
    parts: &[Part<'_>],
    schema: &IndexSchema,
    asked: &SearchRequest,
    query: QueryKind,
    c: &Correction,
    soon: bool,
) -> io::Result<Option<String>> {
    // A document that only has a synonym does not have the word.
    let schema = IndexSchema { synonyms: Synonyms::default(), ..schema.clone() };
    let mut req = SearchRequest {
        query,
        filter: asked.filter.clone(),
        include_docs: true,
        typed_words_first: asked.typed_words_first,
        ..SearchRequest::default()
    };
    let Some(ticks) = parts.first().map(|p| Ticks::new(p.clock)) else { return Ok(None) };
    let analyzer = Analyzer::new(schema.language);
    let stem = analyzer.stem_owned(&c.taken_for);
    let letter = c.word.as_bytes()[0];
    let edits_to = |w: &str| damerau_levenshtein_bounded(&c.word, w, 2).unwrap_or(u8::MAX);
    let near = edits_to(&c.taken_for);
    // Of each form how many edits away it is, and how often it was read.
    let mut forms: BTreeMap<String, (u8, Reverse<u32>)> = BTreeMap::new();
    let mut is_done = false;
    for &(offset, limit) in if soon { &[(0, 1)][..] } else { &DOCUMENTS_READ } {
        (req.offset, req.limit) = (offset, limit);
        let found = search_parts(parts, &schema, &req, false, false)?.hits;
        for doc in found.into_iter().filter_map(|h| h.doc) {
            ticks.look();
            for text in [&doc.title, &doc.heading, &doc.code, &doc.body] {
                if is_done {
                    break;
                }
                for_each_token_span(text, &ticks, |_, start, end| {
                    let written = &text[start..end];
                    let first = written.as_bytes()[0];
                    if written.len() > MAX_WORD_BYTES
                        || first.is_ascii() && first.to_ascii_lowercase() != letter
                    {
                        return true;
                    }
                    with_lower(written, |w| {
                        if w.as_bytes()[0] == letter && analyzer.with_stem_lower(w, |s| s == stem) {
                            let known = forms.entry(shown(written));
                            let known = known.or_insert_with(|| (edits_to(w), Reverse(0)));
                            known.1 .0 += 1;
                            is_done = soon && known.0 <= near;
                        }
                    });
                    !is_done
                });
            }
        }
        if forms.values().any(|(edits, _)| *edits <= near) {
            break;
        }
    }
    Ok(forms.into_iter().min_by_key(|(_, rank)| *rank).map(|(form, _)| form))
}

/// The words at most `edits` from `word` that start with the same letter, in order.
pub(super) fn near_words(parts: &[Part<'_>], word: &str, edits: u8) -> Vec<String> {
    let letter = word.as_bytes()[0];
    let is_near = |w: &str| {
        w.as_bytes().first() == Some(&letter)
            && damerau_levenshtein_bounded(word, w, edits).is_some()
    };
    let mut out: Vec<String> = parts.iter().flat_map(|p| p.l0.words(p.clock, is_near)).collect();
    {
        let segments = parts.iter().flat_map(|p| p.segments.iter().map(|s| (s, p.clock)));
        for (infix, clock) in segments.map(|(s, clock)| (s.infix(), clock)) {
            let blocks = infix.blocks_with_prefix(&[letter]);
            infix.for_each_near(
                blocks,
                word.as_bytes(),
                edits,
                &Ticks::new(clock),
                &mut |near, _| {
                    let near = std::str::from_utf8(near).ok();
                    out.extend(near.filter(|w| w.as_bytes()[0] == letter).map(str::to_owned));
                },
            );
        }
    }
    crate::sort::unstable(&mut out);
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
    use std::collections::BTreeSet;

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
        let schema = IndexSchema { language: StemmerMode::None, ..IndexSchema::default() };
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
            let typed = terms.clone();
            let query = QueryKind::Terms {
                terms,
                require_all: false,
                field_mask: crate::FieldMask::All,
                highlight: false,
            };
            let req = SearchRequest { query, suggest_spelling: true, ..SearchRequest::default() };
            let text = engine.search(&req).unwrap().did_you_mean;
            assert_eq!(engine.search_unclamped(&req).unwrap().did_you_mean, text);
            let text = text.unwrap_or_else(|| typed.join(" "));
            let changed: BTreeSet<_> =
                text.split(' ').zip(&typed).filter(|(a, b)| a != b).collect();
            (changed.len(), COUNTS.get() / 2)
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
            let req = SearchRequest { query, suggest_spelling: true, ..SearchRequest::default() };
            let found = engine.search(&req).unwrap();
            let want = terms.join(" AND ").replace("atendance", "attendance");
            assert_eq!(found.did_you_mean, Some(want));
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
