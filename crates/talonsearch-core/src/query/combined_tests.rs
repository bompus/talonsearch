//! Combined searches against a plain evaluation: which documents match is read from their texts, one
//! by one, and a score is the sum of those that each part has as a search of its own.

use crate::analyzer::{damerau_levenshtein_bounded, lowercase, Analyzer};
use crate::codec::{from_whole_score, whole_score};
use crate::combined::simplified;
use crate::doc::{
    CompleteRequest, DocInput, FieldMask, FieldWeights, FilterSpec, ParsedSearchRequest, QueryKind,
    SearchRequest, SearchResponse, SortBy,
};
use crate::memtable::canonical_key;
use crate::schema::{IndexSchema, StemmerMode};
use crate::TalonEngine;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;

const WORDS: [&str; 24] = [
    "red", "mug", "mugs", "policy", "policies", "paid", "leave", "leaving", "health", "healthy",
    "care", "careful", "nurse", "nursing", "union", "draft", "ab", "abc", "bcd", "handbook",
    "handbok", "über", "lamp", "lantern",
];

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 8) as usize % n
    }

    fn one<T: Clone>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())].clone()
    }

    /// A word, the first ones far more often.
    fn word(&mut self) -> String {
        let n = self.below(WORDS.len()).min(self.below(WORDS.len()));
        WORDS[(n * 7) % WORDS.len()].to_owned()
    }

    fn words(&mut self, most: usize) -> Vec<String> {
        (0..=self.below(most)).map(|_| self.word()).collect()
    }

    fn doc(&mut self, id: u64) -> DocInput {
        DocInput {
            id,
            tenant_id: self.below(3) as u32,
            status: self.one(&["", "live", "old"]).to_owned(),
            category: self.one(&["", "a", "b"]).to_owned(),
            year: 2020 + self.below(4) as u32,
            title: self.words(3).join(" "),
            code: if self.below(3) == 0 { self.word() } else { String::new() },
            body: self.words(12).join(" "),
            ..DocInput::default()
        }
    }

    fn part(&mut self) -> QueryKind {
        let field_mask = self.one(&[
            FieldMask::All,
            FieldMask::All,
            FieldMask::All,
            FieldMask::TitleAndCode,
            FieldMask::Title,
            FieldMask::Code,
            FieldMask::Body,
        ]);
        let highlight = false;
        match self.below(10) {
            0..=2 => {
                let require_all = self.below(3) == 0;
                QueryKind::Terms { terms: self.words(3), require_all, field_mask, highlight }
            }
            3 => QueryKind::Terms {
                terms: vec![self.word()],
                require_all: false,
                field_mask,
                highlight,
            },
            4 | 5 => {
                let slop = self.one(&[0, 0, 1, 3]);
                QueryKind::Phrase { terms: self.words(3), slop, field_mask, highlight }
            }
            6 => {
                let prefix = self.one(&["mu", "polic", "he", "h", "nurs", "ü", "zz"]).to_owned();
                QueryKind::Prefix { prefix, field_mask, highlight }
            }
            7 => {
                let needle = self.one(&["ea", "ab", "ic", "nd", "zz", "b", "e"]).to_owned();
                QueryKind::Infix { needle, field_mask, highlight }
            }
            8 => {
                let needles = (0..=self.below(3))
                    .map(|_| self.one(&["ea", "AB", "ab", "ic", "nd", "zz"]).to_owned());
                QueryKind::InfixTerms {
                    needles: needles.collect(),
                    require_all: self.below(2) == 0,
                    field_mask,
                    highlight,
                }
            }
            _ => {
                let term = self.one(&["handbok", "polici", "mug", "healty"]).to_owned();
                let max_dist = self.one(&[1, 2]);
                QueryKind::Fuzzy { term, max_dist, field_mask, highlight }
            }
        }
    }

    fn tree(&mut self, depth: usize) -> QueryKind {
        if depth > 0 && self.below(5) > 0 {
            return if self.below(20) == 0 { QueryKind::MatchAll } else { self.part() };
        }
        loop {
            let mut list = |most| -> Vec<QueryKind> {
                (0..self.below(most)).map(|_| self.tree(depth + 1)).collect()
            };
            let (all, any, none, prefer) = (list(3), list(4), list(2), list(3));
            if [&all, &any, &none, &prefer].iter().any(|l| !l.is_empty()) {
                return QueryKind::Combined { all, any, none, prefer, highlight: false };
            }
        }
    }
}

struct World {
    dir: std::path::PathBuf,
    engine: TalonEngine,
    docs: BTreeMap<u64, DocInput>,
    synonyms: bool,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl World {
    /// `segments` and then some documents in memory, a few of which replace others.
    fn new(seed: u64, stemmer: StemmerMode, segments: usize, each: u64, in_memory: u64) -> Self {
        let random = &mut Random(seed);
        let dir =
            std::env::temp_dir().join(format!("talon_combined_{seed}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let synonyms = seed % 2 == 0;
        let mut schema = IndexSchema { stemmer, ..IndexSchema::default() };
        if synonyms {
            schema.synonyms = vec![vec!["lamp".into(), "lantern".into()]];
        }
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        let mut docs = BTreeMap::new();
        let mut write = |new: Vec<DocInput>| {
            engine.upsert_batch_live(new.clone()).unwrap();
            docs.extend(new.into_iter().map(|d| (d.id, d)));
        };
        // A pattern finds a stem in every document once a word of it is in one. This one has all.
        let all = WORDS.join(" ");
        let every = |id| DocInput {
            id,
            title: all.clone(),
            code: all.clone(),
            body: all.clone(),
            ..DocInput::default()
        };
        write(vec![every(0)]);
        for n in 0..segments as u64 {
            write((1..each).map(|i| random.doc((i * 7 + n) * segments as u64 + n + 1)).collect());
            engine.flush_l0(1).unwrap();
        }
        if in_memory > 0 {
            write((0..in_memory).map(|i| random.doc(i * 5 + 1)).collect());
            let gone: Vec<u64> = (0..each / 5).map(|i| i * 9 + 1).collect();
            engine.delete_batch_live(&gone).unwrap();
            docs.retain(|id, _| !gone.contains(id));
        }
        Self { dir, engine, docs, synonyms }
    }

    fn analyzer(&self) -> Analyzer {
        Analyzer::new(self.engine.schema().stemmer)
    }

    /// The stems that one word of a search stands for.
    fn stems(&self, word: &str, positive: bool) -> FxHashSet<String> {
        let mut words = vec![word];
        if self.synonyms && positive && ["lamp", "lantern"].contains(&word) {
            words = vec!["lamp", "lantern"];
        }
        words.into_iter().map(|w| self.analyzer().stem_owned(w)).collect()
    }

    fn pattern(&self, wanted: impl Fn(&str) -> bool) -> FxHashSet<String> {
        WORDS.iter().filter(|w| wanted(w)).map(|w| self.analyzer().stem_owned(w)).collect()
    }

    /// The lists of stems of which a document must have one each, for all but phrases.
    fn groups(&self, part: &QueryKind, positive: bool) -> (Vec<FxHashSet<String>>, bool) {
        let infix = |needle: &String| {
            let needle = lowercase(needle);
            self.pattern(|w| needle.len() >= 2 && w.contains(&needle))
        };
        match part {
            QueryKind::Terms { terms, require_all, .. } => {
                (terms.iter().map(|t| self.stems(t, positive)).collect(), *require_all)
            }
            QueryKind::Prefix { prefix, .. } => {
                (vec![self.pattern(|w| w.starts_with(prefix.as_str()))], true)
            }
            QueryKind::Infix { needle, .. } => (vec![infix(needle)], true),
            QueryKind::InfixTerms { needles, require_all, .. } => {
                (needles.iter().map(infix).collect(), *require_all)
            }
            QueryKind::Fuzzy { term, max_dist, .. } => {
                let near = |w: &str| damerau_levenshtein_bounded(term, w, *max_dist).is_some();
                let mut stems = self.pattern(near);
                stems.insert(self.analyzer().stem_owned(term));
                (vec![stems], true)
            }
            _ => unreachable!("{part:?}"),
        }
    }

    fn matches(
        &self,
        query: &QueryKind,
        doc: &DocInput,
        weights: Option<FieldWeights>,
        positive: bool,
    ) -> bool {
        let is = |q: &QueryKind| self.matches(q, doc, weights, positive);
        let weights = weights.filter(|_| positive).map(|w| [w.title, w.code, w.body]);
        let fields = [&doc.title, &doc.code, &doc.body].map(|text| {
            text.split_whitespace().map(|w| self.analyzer().stem_owned(w)).collect::<Vec<_>>()
        });
        let counts = |field: usize| weights.is_none_or(|w| w[field] > 0.0);
        match query {
            QueryKind::MatchAll => true,
            QueryKind::Combined { all, any, none, .. } => {
                all.iter().all(is)
                    && (any.is_empty() || any.iter().any(is))
                    && !none.iter().any(|q| self.matches(q, doc, None, false))
            }
            QueryKind::Phrase { terms, slop, field_mask, .. } => {
                let stems: Vec<_> = terms.iter().map(|t| self.analyzer().stem_owned(t)).collect();
                (0..3).filter(|&f| field_mask.has(f as u32) && counts(f)).any(|f| {
                    let text = &fields[f];
                    (0..text.len()).filter(|&at| text[at] == stems[0]).any(|first| {
                        let last = first + stems.len() - 1 + *slop as usize;
                        let mut at = Some(first);
                        for stem in &stems[1..] {
                            let from = at.map_or(text.len(), |at| at + 1);
                            at = (from..text.len()).find(|&i| text[i] == *stem);
                        }
                        at.is_some_and(|at| at <= last)
                    })
                })
            }
            part => {
                let mask = part.field_mask();
                let (groups, each) = self.groups(part, positive);
                let has = |stems: &FxHashSet<String>| {
                    stems.iter().any(|stem| {
                        let at = |f: &usize| fields[*f].contains(stem);
                        (0..3).filter(|&f| mask.has(f as u32)).any(|f| at(&f))
                            && (0..3).filter(at).any(counts)
                    })
                };
                !groups.is_empty()
                    && if each { groups.iter().all(has) } else { groups.iter().any(has) }
            }
        }
    }

    /// What each document has for a search of today.
    fn ask(&self, query: QueryKind, req: &SearchRequest) -> FxHashMap<u64, f32> {
        let alone = SearchRequest {
            query,
            filter: req.filter.clone(),
            field_weights: req.field_weights,
            need_exact_total: true,
            enable_proximity_boost: req.enable_proximity_boost,
            limit: 1 << 20,
            ..SearchRequest::default()
        };
        let hits = self.engine.search_unclamped(&alone).unwrap().hits;
        hits.into_iter().map(|h| (h.id, h.score)).collect()
    }

    /// The sum of what the parts of `query` give to each document. Those that do not match can have one.
    fn scores(&self, query: &QueryKind, req: &SearchRequest) -> FxHashMap<u64, u128> {
        let mut sums: FxHashMap<u64, u128> = FxHashMap::default();
        let mut add = |scores: FxHashMap<u64, f32>| {
            for (id, score) in scores {
                *sums.entry(id).or_default() += whole_score(score);
            }
        };
        match query {
            QueryKind::MatchAll => {}
            QueryKind::Terms { .. } | QueryKind::Phrase { .. } => add(self.ask(query.clone(), req)),
            QueryKind::Combined { all, any, prefer, .. } => {
                for part in all.iter().chain(any).chain(prefer) {
                    for (id, sum) in self.scores(part, req) {
                        let doc = &self.docs[&id];
                        if self.matches(part, doc, req.field_weights, true) {
                            *sums.entry(id).or_default() += sum;
                        }
                    }
                }
            }
            part => {
                let (mut groups, _) = self.groups(part, true);
                if let QueryKind::InfixTerms { needles, .. } = part {
                    let mut seen = FxHashSet::default();
                    let mut new = needles.iter().map(|n| seen.insert(lowercase(n)));
                    groups.retain(|_| new.next() == Some(true));
                }
                for stems in groups {
                    let mut best: FxHashMap<u64, f32> = FxHashMap::default();
                    for stem in stems {
                        let known = |w: &&&str| self.analyzer().stem_owned(w) == stem;
                        let Some(word) = WORDS.iter().find(known) else { continue };
                        let one = QueryKind::Terms {
                            terms: vec![(*word).to_owned()],
                            require_all: false,
                            field_mask: part.field_mask(),
                            highlight: false,
                        };
                        for (id, score) in self.ask(one, req) {
                            let best = best.entry(id).or_default();
                            *best = best.max(score);
                        }
                    }
                    add(best);
                }
            }
        }
        sums
    }

    fn check(&self, req: &SearchRequest) -> usize {
        let query = &req.query;
        let allowed = |d: &&DocInput| {
            req.filter.matches_doc(d)
                && !req.exclude_terms.iter().any(|t| {
                    let one = QueryKind::Terms {
                        terms: vec![t.clone()],
                        require_all: false,
                        field_mask: FieldMask::All,
                        highlight: false,
                    };
                    self.matches(&one, d, None, false)
                })
                && self.matches(query, d, req.field_weights, true)
        };
        let matched: Vec<&DocInput> = self.docs.values().filter(allowed).collect();
        let simpler = simplified(req).unwrap();
        let (sums, scored) = if matches!(simpler.query, QueryKind::Combined { .. }) {
            (self.scores(&simpler.query, req), super::plan::has_score(&simpler.query))
        } else {
            let whole = |(id, score)| (id, whole_score(score));
            let is_all = matches!(simpler.query, QueryKind::MatchAll);
            (self.ask(simpler.query, req).into_iter().map(whole).collect(), !is_all)
        };
        let score = |d: &DocInput| {
            if scored {
                sums.get(&d.id).map_or(0.0, |s| from_whole_score(*s))
            } else {
                1.0
            }
        };
        let mut want: Vec<(&DocInput, f32)> = matched.iter().map(|d| (*d, score(d))).collect();
        want.sort_by(|(a, x), (b, y)| {
            let by_id = a.id.cmp(&b.id);
            match req.sort_by {
                SortBy::Relevance if !scored => by_id,
                SortBy::Relevance => {
                    y.total_cmp(x).then_with(|| canonical_key(a).cmp(&canonical_key(b)))
                }
                SortBy::YearDesc => b.year.cmp(&a.year).then(by_id),
                SortBy::YearAsc => a.year.cmp(&b.year).then(by_id),
                SortBy::IdAsc => by_id,
                SortBy::IdDesc => by_id.reverse(),
            }
        });
        let page: Vec<_> = want.iter().skip(req.offset).take(req.limit).collect();
        for (exact, facets) in [(true, false), (false, false), (false, true)] {
            let asked =
                SearchRequest { need_exact_total: exact, need_facets: facets, ..req.clone() };
            let found = self.engine.search(&asked).unwrap();
            let hits: Vec<_> = found.hits.iter().map(|h| (h.id, h.score)).collect();
            let text = || serde_json::to_string(&asked).unwrap();
            assert_eq!(
                hits.iter().map(|h| h.0).collect::<Vec<_>>(),
                page.iter().map(|h| h.0.id).collect::<Vec<_>>(),
                "{}\nfound {hits:?}\nwant {:?}",
                text(),
                page.iter().map(|h| (h.0.id, h.1)).collect::<Vec<_>>()
            );
            if req.sort_by == SortBy::Relevance {
                for (hit, want) in hits.iter().zip(&page) {
                    // A part that requires words with synonyms has a sum of its own, rounded once more.
                    let off = hit.1.to_bits().abs_diff(want.1.to_bits());
                    let most = u32::from(self.synonyms);
                    assert!(off <= most, "{hit:?} {want:?} {}", text());
                }
            }
            if exact || facets {
                assert_eq!(found.total_hits, want.len() as u64, "{}", text());
            }
            if let Some(facets) = found.facets {
                let mut years: BTreeMap<u32, u64> = BTreeMap::new();
                let mut statuses: BTreeMap<String, u64> = BTreeMap::new();
                for (d, _) in &want {
                    *years.entry(d.year).or_default() += 1;
                    *statuses.entry(d.status.clone()).or_default() += 1;
                }
                years.remove(&0);
                statuses.remove("");
                assert_eq!(facets.years, years.into_iter().collect::<Vec<_>>(), "{}", text());
                assert_eq!(facets.statuses, statuses.into_iter().collect::<Vec<_>>(), "{}", text());
            }
        }
        want.len()
    }
}

/// `trees` random searches of an index.
fn compare(world: &World, seed: u64, trees: usize) {
    let trees = trees * std::env::var("MORE").map_or(1, |m| m.parse().unwrap());
    let seed = seed + std::env::var("SEED").map_or(0, |m| m.parse::<u64>().unwrap());
    let random = &mut Random(seed * 31 + 7);
    let mut with_hits = 0;
    for _ in 0..trees {
        let filter = match random.below(8) {
            0 => FilterSpec { tenant_id: Some(1), ..FilterSpec::default() },
            1 => FilterSpec { exclude_statuses: Some(vec!["old".into()]), ..FilterSpec::default() },
            2 => FilterSpec {
                statuses: Some(vec!["live".into()]),
                year_min: Some(2021),
                ..FilterSpec::default()
            },
            3 => FilterSpec { tenant_ids: Some(vec![0, 2]), ..FilterSpec::default() },
            _ => FilterSpec::default(),
        };
        let weights = [
            FieldWeights { title: 1.0, code: 0.0, body: 2.0 },
            FieldWeights { title: 5.0, code: 1.0, body: 0.0 },
            FieldWeights { title: 0.0, code: 0.0, body: 1.0 },
        ];
        let sorts = [SortBy::YearDesc, SortBy::YearAsc, SortBy::IdAsc, SortBy::IdDesc];
        let req = SearchRequest {
            query: random.tree(0),
            filter,
            exclude_terms: if random.below(6) == 0 { vec![random.word()] } else { Vec::new() },
            field_weights: (random.below(4) == 0).then(|| random.one(&weights)),
            sort_by: if random.below(5) == 0 { random.one(&sorts) } else { SortBy::Relevance },
            offset: random.one(&[0, 0, 0, 3]),
            limit: random.one(&[1, 5, 20, 1000]),
            enable_proximity_boost: random.below(3) > 0,
            ..SearchRequest::default()
        };
        if req.check_size().is_ok() {
            with_hits += usize::from(world.check(&req) > 1);
        }
    }
    assert!(with_hits > trees / 4, "{with_hits} of {trees}");
}

#[test]
fn a_segment_is_as_the_plain_evaluation() {
    compare(&World::new(1, StemmerMode::None, 1, 150, 0), 1, 400);
    compare(&World::new(2, StemmerMode::English, 1, 150, 0), 2, 400);
}

#[test]
fn many_segments_and_memory_are_as_the_plain_evaluation() {
    compare(&World::new(3, StemmerMode::None, 5, 40, 60), 3, 400);
    compare(&World::new(4, StemmerMode::English, 2, 60, 90), 4, 400);
}

#[test]
fn many_windows_are_as_the_plain_evaluation() {
    compare(&World::new(5, StemmerMode::English, 1, 18_000, 5_000), 5, 25);
}

fn terms(words: &[&str], require_all: bool, field_mask: FieldMask) -> QueryKind {
    let terms = words.iter().map(|w| (*w).to_owned()).collect();
    QueryKind::Terms { terms, require_all, field_mask, highlight: false }
}

fn phrase(words: &[&str], slop: u32) -> QueryKind {
    let terms = words.iter().map(|w| (*w).to_owned()).collect();
    QueryKind::Phrase { terms, slop, field_mask: FieldMask::All, highlight: false }
}

fn combined([all, any, none, prefer]: [Vec<QueryKind>; 4]) -> SearchRequest {
    let query = QueryKind::Combined { all, any, none, prefer, highlight: true };
    SearchRequest { query, ..SearchRequest::default() }
}

fn engine_with(name: &str, docs: &[DocInput], flush: bool) -> (std::path::PathBuf, TalonEngine) {
    let dir = std::env::temp_dir().join(format!("talon_{name}_{flush}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    engine.upsert_batch_live(docs.to_vec()).unwrap();
    if flush {
        engine.flush_l0(1).unwrap();
    }
    (dir, engine)
}

#[test]
fn a_snippet_and_the_title_mark_every_part_that_is_found() {
    let far = "word ".repeat(60);
    let doc = |id, title: &str, body: &str| DocInput {
        id,
        title: title.to_owned(),
        body: body.to_owned(),
        ..DocInput::default()
    };
    let docs = [
        doc(
            1,
            "Leave",
            &format!("A paid note. {far}The Paid Leave of nurses in overtime, paid by drafts."),
        ),
        doc(2, "Paid leave for nurses", "Nothing here."),
        doc(3, "", "paid and very long leave, mugs, a handbok"),
        doc(4, "東京の休暇規定", "これは休暇規定の説明です"),
    ];
    let start =
        QueryKind::Prefix { prefix: "over".into(), field_mask: FieldMask::All, highlight: false };
    let title = |word| terms(&[word], false, FieldMask::Title);
    let typo = QueryKind::Fuzzy {
        term: "handbook".into(),
        max_dist: 1,
        field_mask: FieldMask::All,
        highlight: false,
    };
    for flush in [false, true] {
        let part = QueryKind::Infix {
            needle: "暇規".into(),
            field_mask: FieldMask::All,
            highlight: false,
        };
        let start_of_title = QueryKind::Prefix {
            prefix: "東京".into(),
            field_mask: FieldMask::Title,
            highlight: false,
        };
        let (dir, engine) = engine_with("combined_marks", &docs, flush);
        for (req, id, title, snippet) in [
            (
                // The words of the phrase are not marked elsewhere, and the piece has most parts.
                combined([
                    vec![phrase(&["paid", "leave"], 0)],
                    vec![],
                    vec![],
                    vec![terms(&["nurse"], false, FieldMask::All), start.clone()],
                ]),
                1,
                Some("Leave"),
                "The <mark>Paid Leave</mark> of <mark>nurses</mark> in <mark>overtime</mark>, paid by drafts.",
            ),
            (
                combined([
                    vec![phrase(&["paid", "leave"], 0)],
                    vec![],
                    vec![],
                    vec![terms(&["nurse"], false, FieldMask::All)],
                ]),
                2,
                Some("<mark>Paid leave</mark> for <mark>nurses</mark>"),
                "Nothing here.",
            ),
            (
                combined([
                    vec![phrase(&["paid", "leave"], 4), typo.clone()],
                    vec![title("mug"), terms(&["mug", "zebra"], false, FieldMask::Body)],
                    vec![start.clone()],
                    vec![],
                ]),
                3,
                None,
                "<mark>paid and very long leave</mark>, <mark>mugs</mark>, a <mark>handbok</mark>",
            ),
            (
                // A part marks in its own fields only.
                combined([vec![title("leave"), terms(&["draft"], false, FieldMask::All)], vec![], vec![], vec![]]),
                1,
                Some("<mark>Leave</mark>"),
                "by <mark>drafts</mark>.",
            ),
            (
                // Without spaces, only the letters of a part are marked.
                combined([vec![part, start_of_title], vec![], vec![], vec![]]),
                4,
                Some("<mark>東京</mark>の休<mark>暇規</mark>定"),
                "これは休<mark>暇規</mark>定の説明です",
            ),
        ] {
            for explain in [false, true] {
                let found = engine.search(&SearchRequest { explain, ..req.clone() }).unwrap();
                let hit = found.hits.iter().find(|h| h.id == id).unwrap();
                assert_eq!(hit.highlighted_title.as_deref(), title);
                let text = hit.snippet.as_deref().unwrap();
                assert!(text.ends_with(snippet), "{text}");
                let marks = text.matches("<mark>").count();
                assert_eq!(marks, snippet.matches("<mark>").count(), "{text}");
            }
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn an_explanation_says_what_each_part_added() {
    for (seed, segments, in_memory) in [(11, 1, 0), (12, 3, 80)] {
        let world = World::new(seed, StemmerMode::English, segments, 60, in_memory);
        let random = &mut Random(seed);
        let mut seen = 0;
        for _ in 0..300 {
            let query = random.tree(0);
            let weights = FieldWeights { title: 5.0, code: 1.0, body: 0.5 };
            let req = SearchRequest {
                query,
                explain: true,
                field_weights: (random.below(4) == 0).then_some(weights),
                limit: 50,
                enable_proximity_boost: false,
                ..SearchRequest::default()
            };
            if req.check_size().is_err() {
                continue;
            }
            let simpler = simplified(&req).unwrap().query;
            for hit in world.engine.search(&req).unwrap().hits {
                let explained = hit.explanation.unwrap();
                assert_eq!(explained.total_score.to_bits(), hit.score.to_bits());
                if !matches!(simpler, QueryKind::Combined { .. }) {
                    assert_eq!(explained.parts, []);
                    continue;
                }
                if super::plan::has_score(&simpler) {
                    let sum = explained.parts.iter().map(|p| whole_score(p.score)).sum();
                    let off = from_whole_score(sum).to_bits().abs_diff(hit.score.to_bits());
                    assert!(off <= 1, "{explained:?} {req:?}");
                }
                assert!(explained.parts.iter().all(|p| p.matched || p.score == 0.0));
                seen += 1;
            }
        }
        assert!(seen > 1_000, "{seen}");
    }
    let docs = [DocInput {
        id: 1,
        title: "Paid leave".into(),
        body: "for nurses".into(),
        ..DocInput::default()
    }];
    let (dir, engine) = engine_with("combined_parts", &docs, true);
    let part = |n| QueryKind::Prefix { prefix: n, field_mask: FieldMask::Title, highlight: false };
    let group = combined([
        vec![terms(&["nurse"], false, FieldMask::All), phrase(&["zz"], 0)],
        vec![],
        vec![],
        vec![],
    ])
    .query;
    let QueryKind::Combined { all, any, none, prefer, .. } = group else { unreachable!() };
    let group = QueryKind::Combined { all, any, none, prefer, highlight: false };
    let req = combined([
        vec![phrase(&["paid", "leave"], 0)],
        vec![],
        vec![],
        vec![part("no".into()), group],
    ]);
    let found = engine.search(&SearchRequest { explain: true, ..req }).unwrap();
    let parts = &found.hits[0].explanation.as_ref().unwrap().parts;
    let shown: Vec<_> = parts.iter().map(|p| (p.part.as_str(), p.matched, p.score > 0.0)).collect();
    assert_eq!(
        shown,
        [
            ("\"paid leave\"", true, true),
            ("@title no*", false, false),
            ("nurse", true, false),
            ("\"zz\"", false, false),
        ]
    );
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plain_words_anywhere_in_the_tree_are_corrected() {
    let doc = |id, title: &str, body: &str| DocInput {
        id,
        title: title.to_owned(),
        body: body.to_owned(),
        ..DocInput::default()
    };
    let docs = [
        doc(1, "attendance policy", "paid leave"),
        doc(2, "attendance rules", "paid leave and handbook"),
        doc(3, "other", "attendant"),
    ];
    let (dir, engine) = engine_with("combined_typos", &docs, true);
    let inner = QueryKind::Combined {
        all: vec![],
        any: vec![terms(&["atendance"], false, FieldMask::Title), phrase(&["zz", "zz"], 0)],
        none: vec![],
        prefer: vec![],
        highlight: false,
    };
    let req = combined([
        vec![phrase(&["paid", "leave"], 0), inner],
        vec![],
        vec![terms(&["handbok"], false, FieldMask::Title), phrase(&["handbok"], 0)],
        vec![],
    ]);
    let found = engine.search(&SearchRequest { correct_typos: true, ..req.clone() }).unwrap();
    let corrected: Vec<_> =
        found.corrected.iter().map(|c| (c.word.as_str(), c.taken_for.as_str())).collect();
    assert_eq!(corrected, [("atendance", "attendance")]);
    assert_eq!(found.hits.iter().map(|h| h.id).collect::<Vec<_>>(), [1, 2]);
    assert!(engine.search(&req).unwrap().hits.is_empty());
    let suggested = engine.search(&SearchRequest { suggest_spelling: true, ..req }).unwrap();
    assert_eq!((suggested.hits.len(), suggested.did_you_mean), (0, None));
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn typed_groups_are_corrected_suggested_and_completed() {
    let docs = [
        DocInput {
            id: 1,
            title: "attendance policy".into(),
            body: "paid leave".into(),
            ..DocInput::default()
        },
        DocInput { id: 2, title: "attendance rules".into(), ..DocInput::default() },
    ];
    let (dir, engine) = engine_with("combined_typed", &docs, true);
    let ask = |query: &str, correct_typos, suggest_spelling| {
        let query = query.to_owned();
        let typed = ParsedSearchRequest {
            query,
            correct_typos,
            suggest_spelling,
            ..ParsedSearchRequest::default()
        };
        engine.search(&typed.into_search_request(engine.mapper()).unwrap()).unwrap()
    };
    let ids = |found: &SearchResponse| found.hits.iter().map(|h| h.id).collect::<Vec<_>>();
    let text = "\"paid leave\" AND (atendance~1 OR @title Atendance) -(atendance AND x*)";
    let found = ask(text, true, false);
    assert_eq!(ids(&found), [1]);
    assert_eq!(found.corrected[0].taken_for, "attendance");
    let suggested = ask(text, false, true).did_you_mean.unwrap();
    assert_eq!(suggested, text.replace("Atendance", "attendance"));
    // Nothing else is touched, and only letters that were searched are looked at.
    assert_eq!(ask("é \"atendance\" AND attendance", false, true).did_you_mean, None);
    let complete = |q: &str| engine.complete(&CompleteRequest::new(q)).unwrap().completions;
    assert_eq!(complete("\"paid leave\" AND (pol"), ["\"paid leave\" AND (policy"]);
    assert_eq!(complete("(@title mug) pol"), ["(@title mug) policy"]);
    for none in ["@title pol", "mug @title pol", "mug AND (red OR @code pol", "@body mug -pol"] {
        assert_eq!(complete(none), [""; 0], "{none}");
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Whatever people type, a search with any option ends in an answer.
#[test]
fn any_typed_text_can_be_searched() {
    let world = World::new(21, StemmerMode::English, 2, 40, 50);
    let random = &mut Random(5);
    let signs = [
        "(",
        ")",
        "\"",
        "-",
        "~",
        "*",
        "|",
        " AND ",
        " OR ",
        " NOT ",
        " ",
        " ",
        "@title ",
        "@(",
        "~2",
        "é",
        "\0",
        "日",
        ":",
        "@nope ",
        "\"red mug\"",
        "mu*",
        "*ea*",
    ];
    for _ in 0..3_000 {
        let mut query = String::new();
        for _ in 0..random.below(16) {
            query.push_str(random.one(&signs));
            if random.below(2) == 0 {
                query.push_str(&random.word());
            }
        }
        let (corrects, suggests) = (random.below(4) == 0, random.below(4) == 0);
        let typed = ParsedSearchRequest {
            query: query.clone(),
            highlight: random.below(2) == 0,
            explain: random.below(3) == 0,
            need_facets: random.below(5) == 0,
            correct_typos: corrects,
            suggest_spelling: suggests && !corrects,
            sort_by: random.one(&[SortBy::Relevance, SortBy::Relevance, SortBy::YearDesc]),
            ..ParsedSearchRequest::default()
        };
        let req = typed.into_search_request(world.engine.mapper());
        let found = world.engine.search(&req.unwrap_or_else(|e| panic!("{query:?}: {e}"))).unwrap();
        assert!(found.total_hits >= found.hits.len() as u64, "{query:?}");
        world.engine.complete(&CompleteRequest::new(&query)).unwrap();
    }
}
