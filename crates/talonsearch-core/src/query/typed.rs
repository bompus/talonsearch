//! Documents that have a word just as it was typed come before those with another form of it. A word adds
//! `TYPED_GAIN` of its weight to the score of such a document.

use super::effective_sort;
use crate::analyzer::{lowercase, with_lower, words, Analyzer};
use crate::doc::{QueryKind, SearchRequest, SimilarWords, SortBy};
use crate::forms::{Numbers, MOST_ASKED};
use crate::invalid_input;
use crate::schema::IndexSchema;
use crate::segment::MmapSegment;
use std::io;

/// The words of a search as they were typed, and the near ones that it also takes, by their stems.
pub(crate) struct TypedWords {
    stems: Vec<(String, Vec<String>)>,
    /// A bit for each length that they have.
    lengths: u64,
}

/// More different stems than this gain nothing.
const MOST_STEMS: usize = 64;

/// Whether a search ranks documents by the forms of its words.
pub(super) fn is_on(schema: &IndexSchema, req: &SearchRequest) -> bool {
    schema.typed_words_first && req.typed_words_first != Some(false)
}

/// Refuses to rank by what the index does not know.
pub(super) fn check(schema: &IndexSchema, req: &SearchRequest) -> io::Result<()> {
    if schema.typed_words_first || req.typed_words_first != Some(true) {
        return Ok(());
    }
    Err(invalid_input("invalid search: `typed_words_first` needs an index with that setting, and this one was made without it, so it does not know the forms of its words; make the index again with `\"typed_words_first\": true` in its schema, or leave the option out"))
}

impl TypedWords {
    /// `None` when the order of the search does not depend on them.
    pub(super) fn new(
        schema: &IndexSchema,
        req: &SearchRequest,
        near: &[SimilarWords],
    ) -> Option<Self> {
        let QueryKind::Terms { terms, .. } = &req.query else { return None };
        if !is_on(schema, req) || effective_sort(req) != SortBy::Relevance {
            return None;
        }
        let analyzer = Analyzer::new(schema.language);
        let mut found = Self { stems: Vec::new(), lengths: 0 };
        for word in terms.iter().chain(near.iter().flat_map(|n| &n.similar)) {
            found.add(&lowercase(word), analyzer);
        }
        Some(found)
    }

    fn add(&mut self, word: &str, analyzer: Analyzer) {
        let at = analyzer.with_stem_lower(word, |stem| {
            self.place(stem).unwrap_or_else(|| {
                self.stems.push((stem.to_owned(), Vec::new()));
                self.stems.len() - 1
            })
        });
        if at == MOST_STEMS {
            self.stems.pop();
            return;
        }
        let words = &mut self.stems[at].1;
        if words.len() < MOST_ASKED && words.iter().all(|w| w != word) {
            words.push(word.to_owned());
            self.lengths |= length_bit(word);
        }
    }

    /// Where a stem is in what `found` gives.
    pub(crate) fn place(&self, stem: &str) -> Option<usize> {
        self.stems.iter().position(|(known, _)| known == stem)
    }

    /// The numbers that the words with a stem have in a segment.
    pub(super) fn numbers(&self, seg: &MmapSegment, stem: &str) -> Numbers {
        self.place(stem).map_or(Numbers::NONE, |at| numbers(seg, &self.stems[at].1))
    }

    /// A bit for each stem of which a document has a word as typed.
    pub(crate) fn found(&self, texts: [&str; 3]) -> u64 {
        let all = u64::MAX >> (MOST_STEMS - self.stems.len().clamp(1, MOST_STEMS));
        let mut found = 0u64;
        for text in texts {
            for written in words(text) {
                if written.is_ascii() && self.lengths & length_bit(written) == 0 {
                    continue;
                }
                with_lower(written, |word| {
                    for (at, (_, words)) in self.stems.iter().enumerate() {
                        if found >> at & 1 == 0 && words.iter().any(|w| w == word) {
                            found |= 1 << at;
                        }
                    }
                });
                if found == all {
                    return found;
                }
            }
        }
        found
    }
}

/// The numbers that words with one stem have in a segment.
pub(super) fn numbers(seg: &MmapSegment, words: &[impl AsRef<str>]) -> Numbers {
    let mut numbers = Numbers::NONE;
    for word in words {
        if let Some((_, number)) = seg.infix().form(word.as_ref().as_bytes()) {
            numbers.add(number);
        }
    }
    numbers
}

fn length_bit(word: &str) -> u64 {
    1 << word.len().min(63)
}

#[cfg(test)]
mod tests {
    use crate::doc::FilterSpec;
    use crate::{DocInput, FieldMask, IndexSchema, QueryKind, SearchRequest, TalonEngine};

    /// The lists skip what cannot reach the page, which a page of all documents cannot. What each word adds
    /// is as the text of the document says.
    #[test]
    fn the_index_ranks_spellings_as_the_texts_do() {
        const WORDS: [&str; 16] = [
            "connect", "walk", "jump", "paint", "report", "filter", "order", "print", "start",
            "point", "form", "load", "return", "record", "test", "market",
        ];
        const ENDS: [&str; 4] = ["", "s", "ed", "ing"];
        let mut seed = 5u64;
        let mut below = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (seed >> 33) % n
        };
        let mut words = |count: u64| {
            let mut word = || {
                let word = WORDS[(below(16) * below(16) / 16) as usize];
                format!("{word}{}", ENDS[(below(4) * below(4) / 4) as usize])
            };
            (0..count).map(|_| word()).collect::<Vec<_>>().join(" ")
        };
        let schema = IndexSchema { typed_words_first: true, ..IndexSchema::default() };
        let dir = crate::test_dir::TempDir::of("typed", "forms", false);
        let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
        let plain =
            TalonEngine::create_empty(&dir.0.join("plain"), IndexSchema::default()).unwrap();
        for part in 0..4u64 {
            let count = if part == 3 { 300 } else { 5000 };
            let doc = |id: u64| DocInput {
                id,
                year: 2020 + (id % 7) as u32,
                title: words(id % 3),
                body: format!("{} rest{}", words(1 + id / 100 % 12), id % 900),
                ..DocInput::default()
            };
            let docs: Vec<_> = (part * 5000..part * 5000 + count).map(doc).collect();
            for engine in [&engine, &plain] {
                engine.upsert_batch_live(docs.clone()).unwrap();
                if part < 3 {
                    engine.flush_l0(2).unwrap();
                }
            }
        }
        for id in (1..15_000).step_by(17) {
            engine.delete_live(id).unwrap();
            plain.delete_live(id).unwrap();
        }
        let is_near = |a: f32, b: f32| (a - b).abs() <= a * 1e-5;
        for merged in [false, true] {
            for at in 0..150 {
                let mut terms = Vec::new();
                for i in 0..=at % 4 {
                    // Some misspelled.
                    let word = words(1);
                    terms.push(if (at + i) % 5 == 0 { word.replacen('t', "tt", 1) } else { word });
                }
                let query = QueryKind::Terms {
                    terms: terms.clone(),
                    require_all: at % 3 == 0,
                    field_mask: if at % 11 == 0 { FieldMask::TitleAndCode } else { FieldMask::All },
                    highlight: false,
                };
                let req = SearchRequest {
                    query,
                    filter: FilterSpec {
                        year_min: (at % 4 == 0).then_some(2023),
                        ..FilterSpec::default()
                    },
                    limit: 1 + at % 10,
                    offset: at / 10 % 3 * 5,
                    allow_typos: at % 2 == 0,
                    enable_proximity_boost: at % 5 != 0,
                    need_exact_total: at % 7 == 0,
                    ..SearchRequest::default()
                };
                let off = SearchRequest { typed_words_first: Some(false), ..req.clone() };
                let [off, without] =
                    [(&engine, &off), (&plain, &req)].map(|(e, r)| e.search(r).unwrap());
                assert_eq!(format!("{off:?}"), format!("{without:?}"), "{at} {merged} {req:?}");
                let hits = |req: &SearchRequest| engine.search_unclamped(req).unwrap().hits;
                let found = hits(&req);
                let all = SearchRequest {
                    need_exact_total: true,
                    limit: 100_000,
                    offset: 0,
                    explain: at % 5 == 0,
                    ..req.clone()
                };
                let all = hits(&all);
                let want = &all[req.offset.min(all.len())..(req.offset + req.limit).min(all.len())];
                // The scorers add up the words in different orders.
                let same = found.iter().zip(want).all(|(a, b)| {
                    is_near(a.score, b.score)
                        && (a.id == b.id
                            || all.iter().any(|w| w.id != b.id && is_near(w.score, b.score)))
                });
                assert!(
                    same && found.len() == want.len(),
                    "{at} {merged} {found:?} {want:?} {req:?}"
                );
                for hit in &all {
                    let Some(explained) = &hit.explanation else { continue };
                    // It does not know that near words count less.
                    assert!(
                        req.allow_typos || is_near(hit.score, explained.base_score),
                        "{at} {merged} {hit:?} {req:?}"
                    );
                }
            }
            engine.compact(2).unwrap();
            plain.compact(2).unwrap();
        }
        // Both have the stem, in fields of one length.
        let docs = ["the jumps", "the jumping"].into_iter().zip(1..).map(|(title, id)| DocInput {
            id,
            title: title.into(),
            ..DocInput::default()
        });
        engine.clear().unwrap();
        engine.upsert_batch_live(docs.collect()).unwrap();
        for in_memory in [true, false] {
            for (word, first) in [("jumps", 1), ("Jumping", 2)] {
                let query = QueryKind::Terms {
                    terms: vec![word.into()],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: false,
                };
                let req = SearchRequest { query, ..SearchRequest::default() };
                assert_eq!(engine.search(&req).unwrap().hits[0].id, first, "{word} {in_memory}");
            }
            // A combined query that simplifies to Terms must keep identical hits and scores with or without explain.
            let combined = QueryKind::Combined {
                all: Vec::new(),
                any: vec![QueryKind::Terms {
                    terms: vec!["jumping".into()],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: false,
                }],
                none: Vec::new(),
                prefer: Vec::new(),
                highlight: false,
            };
            let plain_req = SearchRequest { query: combined.clone(), ..SearchRequest::default() };
            let explain_req = SearchRequest { explain: true, ..plain_req.clone() };
            let plain_hits: Vec<_> = engine
                .search(&plain_req)
                .unwrap()
                .hits
                .iter()
                .map(|h| (h.id, h.score.to_bits()))
                .collect();
            let explain_hits: Vec<_> = engine
                .search(&explain_req)
                .unwrap()
                .hits
                .iter()
                .map(|h| (h.id, h.score.to_bits()))
                .collect();
            assert_eq!(plain_hits, explain_hits, "combined explain mismatch {in_memory}");
            engine.flush_l0(1).unwrap();
        }
    }
}
