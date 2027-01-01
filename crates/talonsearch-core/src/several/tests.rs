//! Several indexes must answer as one with the same documents. In this build, what the steps of such a
//! search pass on goes through JSON, as it would between servers.

use super::{SeveralIndexes, MAX_INDEXES};
use crate::analyzer::Analyzer;
use crate::clock::Clock;
use crate::doc::{
    CompleteRequest, Completions, DocInput, FieldMask, FieldWeights, FilterSpec, QueryKind,
    SearchRequest, SearchResponse, SortBy, MAX_COMPLETIONS,
};
use crate::memtable::L0Memtable;
use crate::parser::parse_query;
use crate::query::{execute_spelled, Part};
use crate::{FieldList, IndexSchema, StemmerMode, Synonyms, TalonEngine};
use serde_json::{json, Value};

/// Some share a stem, and some of these do not start with it.
const WORDS: [&str; 26] = [
    "leave",
    "leaving",
    "leaves",
    "nurse",
    "nurses",
    "nursing",
    "running",
    "runs",
    "policy",
    "policies",
    "happier",
    "happiness",
    "connect",
    "connected",
    "connection",
    "skies",
    "dying",
    "queen",
    "caring",
    "cares",
    "zürich",
    "schedule",
    "scheduled",
    "queuing",
    "overtime",
    "manual",
];
const NAMES: [&str; 6] = ["a", "b", "c", "d", "e", "f"];

use crate::test_dir::TempDir;

impl TempDir {
    fn create(&self, name: &str, schema: &IndexSchema) -> TalonEngine {
        TalonEngine::create_empty(&self.0.join(name), schema.clone()).unwrap()
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963);
        (self.0 >> 33) as usize % n
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn word(&mut self) -> String {
        WORDS[self.below(WORDS.len())].to_owned()
    }

    /// A part of a word, which it starts with if asked for.
    fn piece(&mut self, start: bool) -> String {
        let word: Vec<char> = self.word().chars().collect();
        let len = 2 + self.below(word.len() - 2);
        let from = if start { 0 } else { self.below(word.len() - len + 1) };
        word[from..from + len].iter().collect()
    }

    fn typo(&mut self) -> String {
        let mut word: Vec<char> = self.word().chars().collect();
        let at = 1 + self.below(word.len() - 1);
        match self.below(3) {
            0 => word[at] = 'x',
            1 => word.insert(at, 'x'),
            _ => drop(word.remove(at)),
        }
        word.into_iter().collect()
    }

    /// With `even`, every title has 6 words, every code 3 and every body 40, which an empty index
    /// assumes. How long fields are on average is counted for each segment, so only then does a score
    /// not depend on which documents share one.
    fn doc(&mut self, id: u64, even: bool) -> DocInput {
        let mut text = |words: usize, known: usize| {
            let words = if even { words } else { 1 + self.below(words * 2) };
            let one = |_| match self.below(known) {
                0 => self.word(),
                _ => format!("w{:x}k", self.below(300) * 40_503 % 65_536),
            };
            (0..words).map(one).collect::<Vec<_>>().join(" ")
        };
        let (title, code, body) = (text(6, 5), text(3, 6), text(40, 9));
        DocInput {
            id,
            tenant_id: self.below(3) as u32,
            category: ["memo", "form"][self.below(2)].to_owned(),
            status: ["active", "draft", ""][self.below(3)].to_owned(),
            year: 2020 + self.below(4) as u32,
            title,
            code,
            body,
            ..DocInput::default()
        }
    }

    /// One kind of search, a phrase with cut ends, or some of these together.
    fn query(&mut self) -> QueryKind {
        if !self.one_in(4) {
            return self.simple_query();
        }
        let mut query = self.tree(0);
        query.set_highlight(self.one_in(3));
        query
    }

    fn tree(&mut self, depth: usize) -> QueryKind {
        if depth > 3 || (depth > 0 && !self.one_in(4)) {
            let mut query = self.simple_query();
            query.set_highlight(false);
            return query;
        }
        let mut list = |min: usize, most: usize| -> Vec<QueryKind> {
            (0..min + self.below(most)).map(|_| self.tree(depth + 1)).collect()
        };
        let (all, any, none, prefer) = (list(0, 2), list(1, 3), list(0, 2), list(0, 3));
        QueryKind::Combined { all, any, none, prefer, highlight: false }
    }

    fn simple_query(&mut self) -> QueryKind {
        use FieldMask::{All, Body, Code, Title, TitleAndCode};
        let field_mask = [All, All, All, TitleAndCode, Title, Code, Body][self.below(7)];
        let highlight = self.one_in(4);
        match self.below(13) {
            0..=3 => {
                let mut word = |_| if self.one_in(5) { self.typo() } else { self.word() };
                let terms = (0..4).map(&mut word).collect::<Vec<_>>();
                let terms = terms[..=self.below(4)].to_vec();
                let require_all = self.one_in(3);
                QueryKind::Terms { terms, require_all, field_mask, highlight }
            }
            4 | 5 => QueryKind::Phrase {
                terms: (0..=self.below(2)).map(|_| self.word()).collect(),
                slop: self.below(4) as u32 * 3,
                cjk_cont: Vec::new(),
                open_start: false,
                open_end: false,
                field_mask,
                highlight,
            },
            6 | 7 => {
                let prefix = if self.one_in(5) { "w".to_owned() } else { self.piece(true) };
                QueryKind::Prefix { prefix, field_mask, highlight, prefer_exact: false }
            }
            8 => QueryKind::Infix { needle: self.piece(false), field_mask, highlight },
            9 => QueryKind::InfixTerms {
                needles: (0..2 + self.below(2)).map(|_| self.piece(false)).collect(),
                require_all: !self.one_in(3),
                field_mask,
                highlight,
            },
            10 => {
                let max_dist = 1 + self.below(2) as u8;
                QueryKind::Fuzzy { term: self.typo(), max_dist, field_mask, highlight }
            }
            11 => {
                let end: Vec<char> = self.word().chars().rev().take(1 + self.below(4)).collect();
                let (first, last) = (end.into_iter().rev().collect(), self.piece(true));
                let mut terms = vec![first, last];
                if self.one_in(3) {
                    terms.insert(1, self.word());
                }
                QueryKind::Phrase {
                    terms,
                    slop: self.below(3) as u32 * 3,
                    cjk_cont: Vec::new(),
                    open_start: true,
                    open_end: !self.one_in(4),
                    field_mask,
                    highlight,
                }
            }
            _ => QueryKind::MatchAll,
        }
    }

    fn filter(&mut self) -> FilterSpec {
        let none = FilterSpec::default;
        match self.below(9) {
            0 => FilterSpec { tenant_id: Some(1), ..none() },
            1 => FilterSpec { tenant_id: Some(2), year_min: Some(2021), ..none() },
            2 => FilterSpec { tenant_ids: Some(vec![0, 2]), ..none() },
            3 => FilterSpec { status: Some("active".into()), year_max: Some(2022), ..none() },
            4 => FilterSpec { exclude_categories: Some(vec!["memo".into()]), ..none() },
            // A customer that nobody has.
            5 if self.one_in(4) => FilterSpec { tenant_id: Some(9), ..none() },
            _ => none(),
        }
    }

    fn request(&mut self) -> SearchRequest {
        let sorts =
            [SortBy::YearDesc, SortBy::YearAsc, SortBy::IdAsc, SortBy::IdDesc, SortBy::Relevance];
        let weights = FieldWeights { title: 3.0, code: 0.0, body: 0.5, heading: 1.0 };
        let spelling = self.below(6);
        SearchRequest {
            query: self.query(),
            filter: self.filter(),
            exclude_terms: if self.one_in(6) { vec![self.word()] } else { Vec::new() },
            field_weights: self.one_in(5).then_some(weights),
            sort_by: sorts[self.below(12).min(4)],
            limit: [1, 3, 10, 1000][self.below(4)],
            offset: [0, 0, 1, 7, 40][self.below(5)],
            need_exact_total: self.one_in(2),
            need_facets: self.one_in(5),
            enable_proximity_boost: !self.one_in(4),
            include_docs: self.one_in(6),
            explain: self.one_in(6),
            allow_typos: spelling < 2,
            suggest_spelling: spelling == 1,
            ..SearchRequest::default()
        }
    }
}

/// All that a search says, without the names of the indexes. Without `need_exact_total`, how many
/// documents were counted depends on how they are spread, also in one index.
fn answer(req: &SearchRequest, mut found: SearchResponse) -> Value {
    if !req.need_exact_total && !req.need_facets {
        found.total_hits = 0;
    }
    if found.hits.iter_mut().filter_map(|hit| hit.index.take()).count() > 0 {
        // One index has no number in `next`.
        found.next.as_mut().and_then(Vec::pop);
    }
    let bits: Vec<u32> = found.hits.iter().map(|h| h.score.to_bits()).collect();
    json!([found, bits])
}

/// One index and several with the same documents in the same state.
struct Same {
    one: TalonEngine,
    several: Vec<TalonEngine>,
}

impl Same {
    fn place(&self, id: u64) -> usize {
        // Some indexes get few documents.
        (id as usize * 7 % 11) * 5 % self.several.len()
    }

    fn all(&self) -> SeveralIndexes<'_> {
        SeveralIndexes::new(NAMES.into_iter().zip(&self.several).collect()).unwrap()
    }

    /// Whether the documents have own fields.
    fn has_own(&self) -> bool {
        !self.one.schema().fields.own.is_empty()
    }

    fn write(&self, docs: &[DocInput], save: bool) {
        let own = |doc: &DocInput| {
            let n = doc.body.len() + doc.title.len();
            let colors = [json!(null), json!("red"), json!(["blue", "red"]), json!("green")];
            let extra = json!({ "color": colors[n % 4], "price": (n % 7) as f64 / 4.0 });
            DocInput { extra: extra.to_string(), ..doc.clone() }
        };
        let docs = &if self.has_own() { docs.iter().map(own).collect() } else { docs.to_vec() };
        let write = |engine: &TalonEngine, docs: Vec<DocInput>| {
            if save {
                engine.ingest_segment_from_docs(&docs, 1).unwrap();
            } else {
                engine.upsert_batch_live(docs).unwrap();
            }
        };
        write(&self.one, docs.clone());
        for (i, engine) in self.several.iter().enumerate() {
            let theirs: Vec<_> = docs.iter().filter(|d| self.place(d.id) == i).cloned().collect();
            if !theirs.is_empty() {
                write(engine, theirs);
            }
        }
    }

    fn delete(&self, id: u64) {
        self.one.delete_live(id).unwrap();
        self.several[self.place(id)].delete_live(id).unwrap();
    }

    fn compact(&self) {
        for engine in self.several.iter().chain([&self.one]) {
            engine.compact(1).unwrap();
        }
    }

    /// Runs random searches in both. Returns how many found something, and how many words were
    /// corrected.
    fn compare(&self, rng: &mut Rng, searches: usize, state: &str) -> (usize, usize) {
        let all = self.all();
        let large = self.one.sizes().documents > 5000;
        let (mut found, mut corrected, mut completed, mut missed) = (0, 0, 0, 0);
        for _ in 0..searches {
            let mut req = rng.request();
            if large {
                req.offset *= 90;
            }
            let own = [
                json!({ "color": "red" }),
                json!({ "color": { "not": ["blue"] }, "price": { "min": 0.5 } }),
                json!({ "price": { "max": 1 } }),
                json!({}),
            ];
            let with_own = |rng: &mut Rng, filter: &mut FilterSpec| {
                if self.has_own() {
                    let read = all.mapper().read_filter(own[rng.below(4)].clone());
                    filter.own = read.unwrap().own;
                }
            };
            with_own(rng, &mut req.filter);
            if self.has_own() && rng.one_in(2) {
                let sorts = [
                    json!({ "sort": ["price"] }),
                    json!({ "sort": ["-color", "price"] }),
                    json!({ "sort": ["color", "-id"] }),
                    json!({ "sort": ["price", "-id"], "after": [0.5, 40] }),
                    json!({ "sort": ["-color", "id"], "after": ["Green", 40] }),
                ];
                let asked = all.mapper().read_search(sorts[rng.below(5)].clone());
                if !asked.after.is_empty() {
                    req.offset = 0;
                }
                (req.sort, req.after) = (asked.sort, asked.after);
                req.sort_by = SortBy::Relevance;
            }
            if self.has_own() && rng.one_in(2) {
                let facets = [
                    json!(["color"]),
                    json!([{ "field": "color", "limit": 1 }, { "field": "price", "limit": 2 }]),
                    json!([{ "field": "price", "buckets": [0.5, 1] }]),
                ];
                req.facets =
                    all.mapper().read_search(json!({ "facets": facets[rng.below(3)] })).facets;
            }
            req.search_timeout_ms = Some(0);
            let context = || format!("{state}: {req:?}");
            // A cursor over several indexes says which one the hit is from.
            let mut of_all = req.clone();
            if !of_all.after.is_empty() {
                of_all.after.extend([crate::own::After::Index(self.place(40))]);
            }
            let got = all.search(&of_all).unwrap();
            for hit in &got.hits {
                assert_eq!(hit.index.as_deref(), Some(NAMES[self.place(hit.id)]), "{}", context());
                let doc = self.one.get_doc(hit.id).unwrap().unwrap();
                assert!(req.filter.matches_doc(&doc), "{}", context());
            }
            found += usize::from(!got.hits.is_empty());
            corrected += got.similar_words.len() + usize::from(got.did_you_mean.is_some());
            let want = answer(&req, self.one.search(&req).unwrap());
            assert_eq!(answer(&req, got), want, "{}", context());

            let mut filter = rng.filter();
            with_own(rng, &mut filter);
            let limit = MAX_COMPLETIONS;
            let typed = CompleteRequest { filter, limit, ..CompleteRequest::new(&rng.piece(true)) };
            let stems = |c: Completions| -> Vec<String> {
                assert!(c.completions.iter().all(|w| w.starts_with(&typed.q)));
                let analyzer = Analyzer::new(self.one.schema().language);
                c.completions.iter().map(|w| analyzer.stem_owned(w)).collect()
            };
            // Which form of a word is shown, and at times whether, depends on the few documents that
            // are read for it, also in one index.
            let (mut got, mut want) =
                (stems(all.complete(&typed).unwrap()), stems(self.one.complete(&typed).unwrap()));
            let missing = |a: &[String], b: &[String]| a.iter().filter(|w| !b.contains(w)).count();
            missed += missing(&got, &want) + missing(&want, &got);
            completed += got.len();
            let both: Vec<String> = got.iter().filter(|w| want.contains(w)).cloned().collect();
            got.retain(|w| both.contains(w));
            want.retain(|w| both.contains(w));
            if large {
                // A common word is only counted in its first 256 documents of a segment.
                got.sort_unstable();
                want.sort_unstable();
            }
            assert_eq!(got, want, "{state}: {typed:?}");
        }
        assert!(missed * 10 <= completed, "{state}: {missed} of {completed} completions");
        (found, corrected)
    }
}

/// Compares one index with one to six in the states that writes leave them in. Returns how many
/// searches ran, how many found something, and how many words had near ones.
fn check(seed: u64) -> [usize; 3] {
    let mut rng = Rng(seed);
    let dir = TempDir::of("several", &format!("same_{seed}"), false);
    let synonyms = [["leave", "overtime"], ["nurse", "queen"]].map(|g| g.map(Into::into).to_vec());
    let schema = IndexSchema {
        synonyms: if seed % 3 == 0 { synonyms.to_vec().into() } else { Synonyms::default() },
        language: if seed % 5 == 4 { StemmerMode::None } else { StemmerMode::English },
        fields: if seed % 2 == 0 {
            FieldList::new([("price", "number"), ("color", "filter")]).unwrap()
        } else {
            FieldList::default()
        },
        typed_words_first: seed % 4 < 2,
        require_customer_filter: false,
    };
    let count = 1 + seed as usize % NAMES.len();
    let same = Same {
        one: dir.create("one", &schema),
        several: NAMES[..count].iter().map(|n| dir.create(n, &schema)).collect(),
    };
    let mut sums = [0; 3];
    let mut compare = |rng: &mut Rng, searches: usize, state: &str| {
        let state = format!("seed {seed}, {count} indexes, {state}");
        let (found, corrected) = same.compare(rng, searches, &state);
        sums.iter_mut().zip([searches, found, corrected]).for_each(|(sum, n)| *sum += n);
    };
    let docs: Vec<_> = (1..=60 + seed * 6).map(|id| rng.doc(id, true)).collect();
    let (saved, live) = docs.split_at(docs.len() * 3 / 4);
    compare(&mut rng, 5, "empty");
    same.write(live, false);
    compare(&mut rng, 40, "in memory");
    let (first, second) = saved.split_at(saved.len() / 2);
    same.write(first, true);
    same.write(second, true);
    compare(&mut rng, 40, "in segments");
    same.write(&[rng.doc(5000, true)], false);
    for _ in 0..docs.len() / 5 {
        let id = 1 + rng.below(docs.len()) as u64;
        if rng.one_in(2) {
            same.delete(id);
        } else {
            same.write(&[rng.doc(id, true)], false);
        }
    }
    compare(&mut rng, 40, "changed");
    same.compact();
    compare(&mut rng, 40, "merged");
    sums
}

#[test]
fn several_indexes_answer_as_one_does() {
    let threads: Vec<_> = (0..6)
        .map(|t| std::thread::spawn(move || (0..4).map(|n| check(t + 6 * n)).collect::<Vec<_>>()))
        .collect();
    let sums: Vec<_> = threads.into_iter().flat_map(|t| t.join().unwrap()).collect();
    let [searches, found, corrected] = [0, 1, 2].map(|i| sums.iter().map(|s| s[i]).sum::<usize>());
    assert!(found * 5 > searches * 2, "only {found} of {searches} searches find anything");
    assert!(corrected > 50, "only {corrected} of {searches} searches had a word corrected");
}

/// Common words in more documents than one window of scores holds, which are counted in other ways than
/// few, in memory and in segments, and pages far behind the first.
#[test]
fn several_large_indexes_answer_as_one_does() {
    let mut rng = Rng(77);
    let dir = TempDir::of("several", "large", false);
    let schema = IndexSchema::default();
    let several = NAMES[..2].iter().map(|n| dir.create(n, &schema)).collect();
    let same = Same { one: dir.create("one", &schema), several };
    let docs: Vec<_> = (1..=22_000).map(|id| rng.doc(id, true)).collect();
    let (saved, live) = docs.split_at(11_000);
    let mut found = 0;
    same.write(live, false);
    assert!(same.several.iter().all(|e| e.l0_len() > 4096));
    found += same.compare(&mut rng, 120, "large, in memory").0;
    same.write(saved, true);
    found += same.compare(&mut rng, 120, "large, in segments and memory").0;
    for id in (1..=22_000).step_by(9) {
        same.delete(id);
    }
    found += same.compare(&mut rng, 120, "large, with deletions").0;
    assert!(found > 220, "only {found} of 360 searches find anything");
}

/// With texts of any length, a score depends on which documents share a segment. So this compares with
/// one index that has the very same segments.
#[test]
fn several_indexes_answer_as_one_with_their_segments() {
    let mut found = 0;
    for seed in 100..112 {
        let mut rng = Rng(seed);
        let dir = TempDir::of("several", &format!("segments_{seed}"), false);
        let schema = IndexSchema::default();
        let several: Vec<_> = NAMES[..4].iter().map(|n| dir.create(n, &schema)).collect();
        for (i, engine) in several.iter().enumerate() {
            let first = 1000 * i as u64;
            for part in 0..=i as u64 % 3 {
                let ids = first + 100 * part..first + 100 * part + 40;
                let docs: Vec<_> = ids.map(|id| rng.doc(id, false)).collect();
                engine.ingest_segment_from_docs(&docs, 1).unwrap();
            }
        }
        // Only the last has some in memory, as documents there cannot be put together afterwards.
        let live = (3010..3060).map(|id| rng.doc(id, false)).collect();
        several[3].upsert_batch_live(live).unwrap();

        let all = SeveralIndexes::new(NAMES.into_iter().zip(&several).collect()).unwrap();
        let clock = Clock::new(Some(0), None);
        let (now, _) = all.now(false, &clock).unwrap();
        let segments: Vec<_> = now.iter().flat_map(|s| &s.segments).cloned().collect();
        let tombstones: Vec<_> = now.iter().flat_map(|s| &s.tombstones).cloned().collect();
        let l0: &L0Memtable = &now[3].l0;
        let one = [Part::new(None, &segments, &tombstones, l0, &clock)];
        for _ in 0..150 {
            let req = rng.request();
            let got = all.search(&req).unwrap();
            found += usize::from(!got.hits.is_empty());
            let want = execute_spelled(&one, &schema, &req, false, false).unwrap();
            let context = || format!("seed {seed}: {req:?}");
            assert_eq!(answer(&req, got), answer(&req, want), "{}", context());
        }
    }
    assert!(found > 900, "only {found} of 1800 searches find anything");
}

fn first_word(all: &SeveralIndexes<'_>, limit: usize) -> Vec<String> {
    all.complete(&CompleteRequest { limit, ..CompleteRequest::new("pr") }).unwrap().completions
}

#[test]
fn completes_to_a_word_that_is_common_everywhere_but_first_nowhere() {
    let dir = TempDir::of("several", "everywhere", false);
    let schema = IndexSchema { language: StemmerMode::None, ..IndexSchema::default() };
    let [a, b, one] = ["a", "b", "one"].map(|n| dir.create(n, &schema));
    for (part, words) in [(&a, ["prawn", "press"]), (&b, ["proof", "prune"])] {
        let first = if words[0] == "prawn" { 1 } else { 101 };
        let docs: Vec<_> = (0..5)
            .map(|i| DocInput {
                id: first + i,
                title: [words[0], words[1], if i < 4 { "printer" } else { "" }].join(" "),
                ..DocInput::default()
            })
            .collect();
        part.ingest_segment_from_docs(&docs, 1).unwrap();
        one.ingest_segment_from_docs(&docs, 1).unwrap();
    }
    for engines in [vec![("a", &a), ("b", &b)], vec![("b", &b), ("a", &a)], vec![("one", &one)]] {
        assert_eq!(first_word(&SeveralIndexes::new(engines).unwrap(), 1), ["printer"]);
    }
}

/// Codes that are each in one document are equally good, so a completion must not compare them all.
/// `complete` checks in this build that it keeps to its limits.
#[test]
fn completes_among_very_many_codes_within_its_limits() {
    let dir = TempDir::of("several", "codes", false);
    let schema = IndexSchema { language: StemmerMode::None, ..IndexSchema::default() };
    let mut id = 0;
    let mut codes = |count: usize, common: usize| -> Vec<DocInput> {
        let doc = |i| {
            id += 1;
            let common = if i < common { "abroad" } else { "" };
            DocInput { id, title: format!("ab{id}x {common}"), ..DocInput::default() }
        };
        (0..count).map(doc).collect()
    };
    let names: Vec<String> = (0..MAX_INDEXES).map(|i| format!("i{i}")).collect();
    let engines: Vec<_> = names.iter().map(|n| dir.create(n, &schema)).collect();
    for engine in &engines {
        for _ in 0..4 {
            engine.ingest_segment_from_docs(&codes(45, 2), 1).unwrap();
        }
    }
    let many = SeveralIndexes::new(names.iter().map(String::as_str).zip(&engines).collect());
    // Four segments, and far more different codes in memory than are counted.
    let one = dir.create("one", &schema);
    for _ in 0..4 {
        one.ingest_segment_from_docs(&codes(600, 2), 1).unwrap();
    }
    one.upsert_batch_live(codes(6_000, 1)).unwrap();
    let one = SeveralIndexes::new(vec![("one", &one)]);
    for (place, indexes) in [("many", many.unwrap()), ("one", one.unwrap())] {
        for limit in [1, 5, 15, 20] {
            let req = CompleteRequest { limit, ..CompleteRequest::new("ab") };
            let found = indexes.complete(&req).unwrap().completions;
            assert_eq!((found.len(), found[0].as_str()), (limit, "abroad"), "{place}, {limit}");
        }
    }
}

/// Every segment and index has words of its own that are common only there. The words that are found
/// must be in as many documents as the most common ones of a full count.
#[test]
fn completes_to_the_most_common_words_of_a_full_count() {
    let schema = IndexSchema { language: StemmerMode::None, ..IndexSchema::default() };
    let mut hidden = 0;
    for seed in 0..12 {
        let mut rng = Rng(900 + seed);
        let dir = TempDir::of("several", &format!("full_{seed}"), false);
        let count = 2 + seed as usize % 4;
        let engines: Vec<_> = NAMES[..count].iter().map(|n| dir.create(n, &schema)).collect();
        let one = dir.create("one", &schema);
        let (mut docs, words) = (Vec::new(), 30 + rng.below(200));
        for part in 0..count * 3 {
            let favorite = rng.below(words);
            let title = |rng: &mut Rng| {
                let word = |_| match rng.below(3) {
                    0 => rng.below(words),
                    1 => (favorite + rng.below(6)) % words,
                    // These are in every part, and seldom among its first.
                    _ => rng.below(words / 4),
                };
                let text = (0..4).map(word).map(|w| {
                    format!(
                        "pr{}",
                        char::from(b'a' + (w % 26) as u8).to_string().repeat(1 + w / 26)
                    )
                });
                text.collect::<Vec<_>>().join(" ")
            };
            let new: Vec<_> = (0..20 + rng.below(60) as u64)
                .map(|i| DocInput {
                    id: part as u64 * 1000 + i,
                    tenant_id: rng.below(3) as u32,
                    title: title(&mut rng),
                    ..DocInput::default()
                })
                .collect();
            let engine = &engines[part % count];
            if part >= count * 2 {
                engine.upsert_batch_live(new.clone()).unwrap();
                one.upsert_batch_live(new.clone()).unwrap();
            } else {
                engine.ingest_segment_from_docs(&new, 1).unwrap();
                one.ingest_segment_from_docs(&new, 1).unwrap();
            }
            docs.push(new);
        }
        let mut named: Vec<_> = NAMES.into_iter().zip(&engines).collect();
        for turn in 0..3 {
            named.rotate_left(turn);
            let several = SeveralIndexes::new(named.clone()).unwrap();
            for tenant_id in [None, Some(1)] {
                let filter = FilterSpec { tenant_id, ..FilterSpec::default() };
                let with = |docs: &[DocInput], word: &str| {
                    let docs = docs.iter().filter(|d| filter.matches_doc(d));
                    docs.filter(|d| d.title.split(' ').any(|w| w == word)).count()
                };
                let mut all: Vec<&str> =
                    docs.iter().flatten().flat_map(|d| d.title.split(' ')).collect();
                all.sort_unstable();
                all.dedup();
                let total = |word: &str| docs.iter().map(|part| with(part, word)).sum::<usize>();
                let mut most: Vec<(usize, &str)> = all.iter().map(|w| (total(w), *w)).collect();
                most.sort_unstable_by(|a, b| b.cmp(a));
                // Whether the first word is among the first two of no part.
                let is_first = |part: &Vec<DocInput>| {
                    let here = with(part, most[0].1);
                    all.iter().filter(|w| with(part, w) > here).count() < 2
                };
                hidden += usize::from(!docs.iter().any(is_first));
                for limit in [1, 2, 5, 20] {
                    let req = CompleteRequest {
                        limit,
                        filter: filter.clone(),
                        ..CompleteRequest::new("pr")
                    };
                    let want: Vec<usize> =
                        most.iter().take(limit).map(|m| m.0).filter(|n| *n > 0).collect();
                    for (place, found) in [
                        ("one", one.complete(&req).unwrap()),
                        ("several", several.complete(&req).unwrap()),
                    ] {
                        let got: Vec<usize> = found.completions.iter().map(|w| total(w)).collect();
                        assert_eq!(
                            got, want,
                            "seed {seed}, {place}, {limit}, {tenant_id:?}: {found:?}"
                        );
                    }
                }
            }
        }
    }
    assert!(hidden > 0, "no search had its word hidden");
}

#[test]
fn an_id_in_two_indexes_is_two_documents() {
    let dir = TempDir::of("several", "ids", false);
    let fields = json!({ "id": "text_id", "title": "title" });
    let schema: IndexSchema = serde_json::from_value(json!({ "fields": fields })).unwrap();
    // With one key, so that both have the same number too.
    let key = Some(crate::id_key::IdKey::BY_LENGTH);
    let [a, b] = ["a", "b"]
        .map(|n| TalonEngine::create_with_key(&dir.0.join(n), schema.clone(), key).unwrap());
    for (engine, title) in [(&a, "red mug"), (&b, "blue mug")] {
        let docs = json!([{ "id": "x-1", "title": title }]).to_string();
        engine.upsert_batch_live(engine.mapper().parse_docs(docs.as_bytes()).unwrap()).unwrap();
    }
    for flushed in [false, true] {
        if flushed {
            a.flush_l0(1).unwrap();
            b.flush_l0(1).unwrap();
        }
        for (names, first) in [([("a", &a), ("b", &b)], "red"), ([("b", &b), ("a", &a)], "blue")] {
            let all = SeveralIndexes::new(names.to_vec()).unwrap();
            let req = SearchRequest {
                include_docs: true,
                need_exact_total: true,
                profile: true,
                ..crate::parser::parse_query("mug", 10)
            };
            let found = all.search(&req).unwrap();
            assert_eq!(found.total_hits, 2);
            let profile = found.profile.unwrap();
            assert_eq!(profile.memory_docs, if flushed { 0 } else { 2 });
            assert_eq!(found.hits[0].score.to_bits(), found.hits[1].score.to_bits());
            for (hit, (name, engine)) in found.hits.iter().zip(names) {
                assert_eq!((hit.index.as_deref(), hit.key.as_deref()), (Some(name), Some("x-1")));
                assert_eq!(hit.doc, engine.get_doc(hit.id).unwrap());
            }
            assert!(found.hits[0].doc.as_ref().unwrap().title.starts_with(first));
            for query in ["mug", "\"mug\"", "mu*", "*mug*", "mugg~1"] {
                let mut req = crate::parser::parse_query(query, 10);
                match &mut req.query {
                    QueryKind::Terms { highlight, .. }
                    | QueryKind::Phrase { highlight, .. }
                    | QueryKind::Prefix { highlight, .. }
                    | QueryKind::Infix { highlight, .. }
                    | QueryKind::Fuzzy { highlight, .. } => *highlight = true,
                    other => panic!("{other:?}"),
                }
                let hits = all.search(&req).unwrap().hits;
                let titles: Vec<_> = hits.iter().map(|h| h.highlighted_title.as_deref()).collect();
                let second = if first == "red" { "blue" } else { "red" };
                let want = [first, second].map(|color| format!("{color} <mark>mug</mark>"));
                assert_eq!(titles, want.each_ref().map(|t| Some(t.as_str())), "{query}");
            }
        }
    }
}

/// Each index has numbers of its own for text IDs, and they decide the order of equal documents.
#[test]
fn pages_over_several_indexes_have_each_text_id_once() {
    let dir = TempDir::of("several", "text_pages", false);
    let fields = json!({ "id": "text_id", "title": "title", "price": "number" });
    let schema: IndexSchema = serde_json::from_value(json!({ "fields": fields })).unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|n| dir.create(n, &schema));
    for engine in [&a, &b, &c] {
        let doc = |n| json!({ "id": format!("x-{n}"), "title": "x", "price": n % 2 });
        let docs = Value::from((0..20).map(doc).collect::<Vec<_>>()).to_string();
        engine.upsert(engine.mapper().parse_docs(docs.as_bytes()).unwrap()).unwrap();
        // The others stay in memory.
        if std::ptr::eq(engine, &raw const a) {
            engine.flush_l0(1).unwrap();
        }
    }
    let all = SeveralIndexes::new(vec![("a", &a), ("b", &b), ("c", &c)]).unwrap();
    for sort in [json!(["price", "id"]), json!(["-id"])] {
        let (mut seen, mut after) = (Vec::new(), Value::Null);
        loop {
            let asked = json!({ "sort": sort, "after": after, "limit": 7 });
            let found = all.search(&all.mapper().read_search(asked)).unwrap();
            seen.extend(found.hits.iter().map(|hit| (hit.index.clone(), hit.key.clone())));
            let Some(next) = found.next else { break };
            after = json!(next);
            assert!(seen.len() <= 60, "{sort}");
        }
        assert_eq!(seen.len(), 60, "{sort}");
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 60, "{sort}");
    }
}

/// Sets a flag on drop, including while unwinding from a failed assertion, so scoped writer
/// threads and paused hooks always stop and the test reports its original failure promptly.
struct SetOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A move made of two separate writes is seen between them, in both orders; while such moves
/// run concurrently, capture only ever returns one published state across the indexes: never
/// both indexes for a delete-first move, and never a score from a state that did not exist.
#[test]
fn a_two_write_move_is_seen_between_its_writes_and_never_torn() {
    let dir = TempDir::of("several", "move_between_writes", false);
    let schema = IndexSchema::default();
    let (a, b) = (dir.create("a", &schema), dir.create("b", &schema));
    let doc = |id: u64, title: &str| DocInput {
        id,
        title: title.to_owned(),
        body: "common filler words here".to_owned(),
        ..DocInput::default()
    };
    let moving = doc(7, "quixotic lantern");
    a.upsert_batch_live(vec![moving.clone(), doc(1, "common one"), doc(2, "common two")]).unwrap();
    b.upsert_batch_live(vec![doc(10, "common ten"), doc(11, "common eleven")]).unwrap();
    let several = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
    let req = parse_query("quixotic", 10);
    let score_in_a = several.search(&req).unwrap().hits[0].score.to_bits();

    // Delete first, then insert: between the writes the document is in neither index.
    a.delete_live(7).unwrap();
    assert_eq!(several.search(&req).unwrap().total_hits, 0);
    b.upsert_batch_live(vec![moving.clone()]).unwrap();
    let in_b = several.search(&req).unwrap();
    assert_eq!(in_b.total_hits, 1);
    assert_eq!(in_b.hits[0].index.as_deref(), Some("b"));
    let score_in_b = in_b.hits[0].score.to_bits();

    // Insert first, then delete: between the writes it is in both, counting as two documents.
    a.upsert_batch_live(vec![moving.clone()]).unwrap();
    assert_eq!(several.search(&req).unwrap().total_hits, 2);
    b.delete_live(7).unwrap();
    assert_eq!(several.search(&req).unwrap().total_hits, 1);

    // Concurrent delete-first moves in both directions: each answer is one published state.
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    std::thread::scope(|threads| {
        let _finished = SetOnDrop(std::sync::Arc::clone(&done));
        threads.spawn(|| {
            // Guarded on this side too: a writer panic still releases the search loop.
            let _finished = SetOnDrop(std::sync::Arc::clone(&done));
            for _ in 0..40 {
                if done.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                a.delete_live(7).unwrap();
                b.upsert_batch_live(vec![moving.clone()]).unwrap();
                b.delete_live(7).unwrap();
                a.upsert_batch_live(vec![moving.clone()]).unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        while !done.load(std::sync::atomic::Ordering::Relaxed) {
            let found = several.search(&req).unwrap();
            assert!(found.total_hits <= 1, "{found:?}");
            if found.total_hits == 1 {
                let hit = &found.hits[0];
                let want = match hit.index.as_deref() {
                    Some("a") => score_in_a,
                    Some("b") => score_in_b,
                    other => panic!("unexpected index {other:?}"),
                };
                assert_eq!(hit.score.to_bits(), want, "{found:?}");
            }
        }
    });
}

/// Delete the only match immediately after its snapshot is pinned. An explicit private
/// request keeps that snapshot even on a public-only schema. Ordinary requests retry.
#[test]
fn explicit_private_capture_on_public_indexes_takes_one_pass() {
    let dir = TempDir::of("several", "public_one_pass", false);
    let schema = IndexSchema::default();
    assert!(!schema.fields.has_private());
    let (a, b) = (dir.create("a", &schema), dir.create("b", &schema));
    let several = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
    let prepare = || {
        a.upsert_batch_live(vec![DocInput {
            id: 7,
            title: "quixotic".to_owned(),
            ..DocInput::default()
        }])
        .unwrap();
        *a.crash_test.lock() = Some(std::sync::Arc::new(|core, at, _| {
            if at == "after pinning an index" {
                *core.crash_test.lock() = None;
                core.delete_live(7).unwrap();
            }
        }));
    };
    for include_private in [false, true] {
        prepare();
        let mut search = parse_query("quixotic", 10);
        search.include_private = include_private;
        let hits = several.search(&search).unwrap().total_hits;
        assert!(a.crash_test.lock().is_none());
        prepare();
        let mut complete = CompleteRequest::new("quix");
        complete.include_private = include_private;
        let words = several.complete(&complete).unwrap().completions;
        assert!(a.crash_test.lock().is_none());
        assert_eq!(
            (hits, words),
            if include_private { (1, vec!["quixotic".to_owned()]) } else { (0, vec![]) }
        );
    }
}

/// Delete the only match immediately after its snapshot is pinned. A request naming one
/// index keeps that snapshot on the ordinary path too: one pin already is the whole
/// collection, so no validation retry spends the search budget. (The two-index ordinary
/// case above still retries to zero hits.)
#[test]
fn ordinary_capture_on_one_index_takes_one_pass() {
    let dir = TempDir::of("several", "one_index_one_pass", false);
    let schema = IndexSchema::default();
    let a = dir.create("a", &schema);
    let several = SeveralIndexes::new(vec![("a", &a)]).unwrap();
    let prepare = || {
        a.upsert_batch_live(vec![DocInput {
            id: 7,
            title: "quixotic".to_owned(),
            ..DocInput::default()
        }])
        .unwrap();
        *a.crash_test.lock() = Some(std::sync::Arc::new(|core, at, _| {
            if at == "after pinning an index" {
                *core.crash_test.lock() = None;
                core.delete_live(7).unwrap();
            }
        }));
    };
    prepare();
    let hits = several.search(&parse_query("quixotic", 10)).unwrap().total_hits;
    assert!(a.crash_test.lock().is_none());
    prepare();
    let words = several.complete(&CompleteRequest::new("quix")).unwrap().completions;
    assert!(a.crash_test.lock().is_none());
    assert_eq!((hits, words), (1, vec!["quixotic".to_owned()]));
}

/// Capture never waits for a writer: beside a writer paused mid-ingest under its write lock,
/// search and complete answer from the pre-write snapshots promptly, even with a 20 ms limit.
#[test]
fn capture_does_not_wait_for_a_blocked_writer() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = TempDir::of("several", "capture_blocked_writer", false);
    let schema = IndexSchema::default();
    let (a, b) = (dir.create("a", &schema), dir.create("b", &schema));
    let doc =
        |id: u64, title: &str| DocInput { id, title: title.to_owned(), ..DocInput::default() };
    a.upsert_batch_live(vec![doc(7, "quixotic lantern")]).unwrap();
    b.upsert_batch_live(vec![doc(8, "common filler")]).unwrap();
    let several = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();

    let paused = std::sync::Arc::new(AtomicBool::new(false));
    let release = std::sync::Arc::new(AtomicBool::new(false));
    let hook: crate::maintenance::Hook = {
        let (paused, release) = (std::sync::Arc::clone(&paused), std::sync::Arc::clone(&release));
        std::sync::Arc::new(move |core, at, _| {
            if at == "before the manifest"
                && !core.root_dir.ends_with("private")
                && !paused.swap(true, Ordering::Relaxed)
            {
                while !release.load(Ordering::Relaxed) {
                    std::thread::yield_now();
                }
            }
        })
    };
    *a.crash_test.lock() = Some(hook);

    let mut req = parse_query("quixotic", 10);
    // The wait for its answer below has a limit, which a slow machine keeps too.
    req.search_timeout_ms = Some(0);
    let (search_tx, search_rx) = std::sync::mpsc::channel();
    let (complete_tx, complete_rx) = std::sync::mpsc::channel();
    std::thread::scope(|threads| {
        let _released = SetOnDrop(std::sync::Arc::clone(&release));
        threads.spawn(|| {
            a.ingest_segment_from_docs(&[doc(9, "later quixotic")], 1).unwrap();
        });
        for _ in 0..5000 {
            if paused.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(paused.load(Ordering::Relaxed), "writer never reached the pause");

        let (tx, req, several) = (&search_tx, &req, &several);
        threads.spawn(move || {
            let _ = tx.send(several.search(req));
        });
        match search_rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok(found)) => {
                assert_eq!(found.total_hits, 1, "{found:?}");
                assert_eq!(found.hits[0].index.as_deref(), Some("a"));
            }
            Ok(Err(e)) => panic!("search beside a blocked writer failed: {e}"),
            Err(_) => {
                release.store(true, Ordering::Relaxed);
                panic!("search waited for the blocked writer");
            }
        }

        let tx = &complete_tx;
        threads.spawn(move || {
            let _ = tx.send(several.complete(&CompleteRequest::new("quix")));
        });
        match complete_rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok(done)) => assert!(done.completions.iter().any(|w| w == "quixotic"), "{done:?}"),
            Ok(Err(e)) => panic!("complete beside a blocked writer failed: {e}"),
            Err(_) => {
                release.store(true, Ordering::Relaxed);
                panic!("complete waited for the blocked writer");
            }
        }
        release.store(true, Ordering::Relaxed);
    });
    *a.crash_test.lock() = None;
}

/// A writer holds the lock before submitting batch preparation to Rayon. A search already
/// on the only worker must be able to finish while the writer still holds that lock.
#[test]
fn a_search_leaves_the_only_worker_free_for_a_locked_batch() {
    let dir = TempDir::of("several", "one_worker", false);
    let engine = dir.create("a", &IndexSchema::default());
    let batch: Vec<_> =
        (0..100).map(|id| DocInput { id, title: "mug".into(), ..DocInput::default() }).collect();
    engine.upsert(batch.clone()).unwrap();
    let twice = SeveralIndexes::new(vec![("a", &engine), ("b", &engine)]).unwrap();
    let mut req = parse_query("mug", 10);
    req.search_timeout_ms = Some(0);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|threads| {
        // On timeout, unlock before the scope joins the blocked search.
        let _writer = engine.write_lock.lock();
        threads.spawn(|| {
            let _ = tx.send(pool.install(|| twice.search(&req)));
        });
        let found = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the only worker waited for the writer")
            .unwrap();
        assert_eq!(found.hits.len(), req.limit);
        let written = pool.install(|| engine.upsert_batch_locked(batch)).unwrap();
        assert_eq!(written, 100);
    });
}

/// Under continuous writes, a private search with documents ends promptly even with no time limit, as it
/// tries only a few times. It finds what one write left, or asks to be tried again, and never gives a
/// document of another write than the text that matched.
#[test]
fn private_capture_returns_promptly_under_churn() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = TempDir::of("several", "private_churn", false);
    let schema: IndexSchema =
        serde_json::from_value(json!({ "fields": { "title": "title", "notes": "private" } }))
            .unwrap();
    let eng = dir.create("a", &schema);
    let docs = |title: &str, notes: &str| {
        eng.mapper()
            .parse_docs(format!(r#"[{{"id":1,"title":"{title}","notes":"{notes}"}}]"#).as_bytes())
            .unwrap()
    };
    eng.upsert_batch_live(docs("First Title", "oldterm")).unwrap();
    let several = SeveralIndexes::new(vec![("a", &eng)]).unwrap();
    let mut req = parse_query("oldterm", 10);
    req.include_private = true;
    req.include_docs = true;
    req.search_timeout_ms = Some(0);
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|threads| {
        let _finished = SetOnDrop(std::sync::Arc::clone(&stop));
        threads.spawn(|| {
            let _finished = SetOnDrop(std::sync::Arc::clone(&stop));
            let mut flip = false;
            while !stop.load(Ordering::Relaxed) {
                flip = !flip;
                let next = if flip {
                    docs("Second Title", "newterm")
                } else {
                    docs("First Title", "oldterm")
                };
                eng.upsert_batch_live(next).unwrap();
            }
        });
        let (tx, req, several) = (&tx, &req, &several);
        threads.spawn(move || {
            for _ in 0..300 {
                match several.search(req) {
                    Ok(answer) => {
                        assert!(answer.total_hits <= 1, "{answer:?}");
                        for hit in &answer.hits {
                            assert_eq!(hit.doc.as_ref().unwrap().title, "First Title");
                        }
                    }
                    Err(e) => assert!(e.to_string().contains("retry the search"), "{e}"),
                }
            }
            let _ = tx.send(());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(()) => {}
            Err(e) => panic!("private searches under churn did not finish promptly: {e}"),
        }
        stop.store(true, Ordering::Relaxed);
    });
}

fn refused(indexes: Vec<(&str, &TalonEngine)>) -> String {
    SeveralIndexes::new(indexes).unwrap_err()
}

#[test]
fn refuses_indexes_that_cannot_be_searched_together() {
    let (dir, plain) = (TempDir::of("several", "refused", false), IndexSchema::default());
    let a = dir.create("a", &plain);
    let dir = TempDir::of("several", "refused", false);
    assert!(refused(Vec::new()).contains("names 0"));
    assert!(refused(vec![("a", &a); MAX_INDEXES + 1]).contains("1 to 64 indexes"));
    assert_eq!(refused(vec![("a", &a), ("a", &a)]), "index 'a' is named twice");
    for (setting, value) in [
        ("language", json!("german")),
        ("synonyms", json!([["leave", "holiday"]])),
        ("fields", json!({ "title": "title", "body": "html" })),
    ] {
        let schema = serde_json::from_value(json!({ setting: value })).unwrap();
        let b = dir.create(setting, &schema);
        assert_eq!(
            refused(vec![("a", &a), ("b", &b)]),
            format!("indexes 'a' and 'b' cannot be searched together: their `{setting}` differs")
        );
    }
    // Turned off, they answer as two without the setting.
    let b = dir.create("typed", &IndexSchema { typed_words_first: true, ..plain.clone() });
    let c = dir.create("plain", &plain);
    let doc = |id, title: &str| DocInput { id, title: title.into(), ..DocInput::default() };
    a.upsert_batch_live(vec![doc(1, "jumps"), doc(2, "jumping")]).unwrap();
    for engine in [&b, &c] {
        engine.upsert_batch_live(vec![doc(3, "jumps high"), doc(4, "jumping high")]).unwrap();
    }
    let mixed = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
    let same = SeveralIndexes::new(vec![("a", &a), ("b", &c)]).unwrap();
    for typed_words_first in [None, Some(true)] {
        let req = SearchRequest { typed_words_first, ..parse_query("jumping", 9) };
        let why = mixed.search(&req).unwrap_err();
        assert_eq!(why.kind(), std::io::ErrorKind::InvalidInput);
        assert!(why.to_string().contains("indexes 'a' and 'b' differ"), "{why}");
        assert_eq!(same.search(&req).is_ok(), typed_words_first.is_none());
    }
    let off = SearchRequest {
        typed_words_first: Some(false),
        explain: true,
        ..parse_query("jumping", 9)
    };
    let hits = |found: std::io::Result<SearchResponse>| format!("{:?}", found.unwrap().hits);
    assert_eq!(hits(mixed.search(&off)), hits(same.search(&off)));
    assert_eq!(hits(b.search(&off)), hits(c.search(&off)));
    assert_ne!(
        hits(b.search(&parse_query("jumping", 9))),
        hits(c.search(&parse_query("jumping", 9)))
    );
    let ask = CompleteRequest::new("jum");
    assert_eq!(mixed.complete(&ask).unwrap(), same.complete(&ask).unwrap());
    let fields = |fields: [(&str, &str); 2]| IndexSchema {
        fields: FieldList::new(fields).unwrap(),
        ..plain.clone()
    };
    let by_size = dir.create("by_size", &fields([("size", "number"), ("made", "date")]));
    let by_date = dir.create("by_date", &fields([("made", "date"), ("size", "number")]));
    // Equal hits come in the order of the first number or date, and of the first filter.
    let differs = "indexes 'a' and 'b' cannot be searched together: their `fields` differs";
    assert_eq!(refused(vec![("a", &by_size), ("b", &by_date)]), differs);
    let tag = dir.create("tag", &fields([("tag", "filter"), ("state", "filter")]));
    let state = dir.create("state", &fields([("state", "filter"), ("tag", "filter")]));
    assert_eq!(refused(vec![("a", &tag), ("b", &state)]), differs);
    let a = dir.create("a1", &fields([("size", "number"), ("tag", "filter")]));
    let b = dir.create("b1", &fields([("tag", "filter"), ("size", "number")]));
    assert!(SeveralIndexes::new(vec![("a", &a), ("b", &b)]).is_ok());
}

/// `leavin*` stands for every form of `leaving`, which only one index has.
#[test]
fn what_is_left_out_in_all_indexes_corrects_no_word_in_one() {
    let dir = TempDir::of("several", "left_out", false);
    let schema = IndexSchema::default();
    let doc = |id, body: &str| DocInput { id, body: body.into(), ..DocInput::default() };
    let docs = [doc(1, "leaving"), doc(2, "attendance leave"), doc(3, "manager")];
    for flush in [false, true] {
        let make = |name: &str, docs: &[DocInput]| {
            let engine = dir.create(&format!("{name}{flush}"), &schema);
            engine.upsert_batch_live(docs.to_vec()).unwrap();
            if flush {
                engine.flush_l0(1).unwrap();
            }
            engine
        };
        let (a, b, one) = (make("a", &docs[..1]), make("b", &docs[1..]), make("one", &docs));
        let several = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
        for (query, corrected) in [
            ("atendance -leavin*", false),
            ("zz OR (atendance -leavin*)", false),
            ("atendance -leavinx*", true),
            ("manadger -leavin*", true),
            ("zz OR (manadger -leavin*)", true),
        ] {
            let typed = Some(query.to_owned());
            let req = SearchRequest { suggest_spelling: true, typed, ..parse_query(query, 10) };
            for found in [several.search(&req).unwrap(), one.search(&req).unwrap()] {
                assert_eq!(found.did_you_mean.is_some(), corrected, "{query}");
            }
        }
    }
}

/// A write stands between the primary and the companion of one of two indexes. A private search with
/// documents does not wait for it, and gives no document of one write for a text of another.
#[test]
fn private_hits_and_their_documents_come_from_one_write() {
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;
    let dir = TempDir::of("several", "private_pairs", false);
    let schema: IndexSchema =
        serde_json::from_value(json!({ "fields": { "title": "title", "notes": "private" } }))
            .unwrap();
    let (a, b) = (dir.create("a", &schema), dir.create("b", &schema));
    let doc = |id: u64, title: &str, notes: &str| {
        a.mapper().docs_from_value(json!([{ "id": id, "title": title, "notes": notes }])).unwrap()
    };
    a.ingest_segment_from_docs(&doc(1, "Kept", "oldterm"), 1).unwrap();
    b.ingest_segment_from_docs(&doc(2, "Before", "oldterm"), 1).unwrap();
    let several = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
    let mut req = parse_query("oldterm", 10);
    req.include_private = true;
    req.include_docs = true;
    let titles = |req: &SearchRequest| {
        let found = several.search(req)?;
        let mut titles: Vec<String> =
            found.hits.into_iter().map(|hit| hit.doc.unwrap().title).collect();
        titles.sort_unstable();
        std::io::Result::Ok(titles)
    };
    assert_eq!(titles(&req).unwrap(), ["Before", "Kept"]);
    let late = crate::Deadline::after(1);
    std::thread::sleep(Duration::from_millis(5));
    let error = titles(&SearchRequest { deadline: Some(late), ..req.clone() }).unwrap_err();
    assert!(crate::is_search_timeout(&error), "{error}");

    let (paused, started) = mpsc::channel();
    let (release, resume) = mpsc::channel::<()>();
    let resume = Mutex::new(resume);
    *b.crash_test.lock() = Some(Arc::new(move |_, at, _| {
        if at == "after the log" {
            let _ = paused.send(());
            let _ = resume.lock().unwrap().recv_timeout(Duration::from_secs(10));
        }
    }));
    let during = std::thread::scope(|threads| {
        let write = threads.spawn(|| b.ingest_segment_from_docs(&doc(2, "After", "newterm"), 1));
        started.recv_timeout(Duration::from_secs(5)).expect("the writer never paused");
        let (tx, rx) = mpsc::channel();
        let (titles, req) = (&titles, &req);
        threads.spawn(move || {
            let _ = tx.send(titles(req));
        });
        let during = rx.recv_timeout(Duration::from_secs(2));
        drop(release);
        write.join().unwrap().unwrap();
        during.expect("the search waited for the writer")
    });
    *b.crash_test.lock() = None;
    assert!(during.unwrap_err().to_string().contains("retry the search"));
    assert_eq!(titles(&req).unwrap(), ["Kept"]);
    let newer =
        SearchRequest { include_private: true, include_docs: true, ..parse_query("newterm", 10) };
    assert_eq!(titles(&newer).unwrap(), ["After"]);
}

/// A reader that has to open the companion of its first index again spends the time of the search on it, also
/// when it finds nothing there.
#[cfg(unix)]
#[test]
fn the_time_of_a_private_search_includes_opening_a_companion_again() {
    use std::time::Duration;
    let dir = TempDir::of("several", "private_reopen", false);
    let schema: IndexSchema =
        serde_json::from_value(json!({ "fields": { "title": "title", "notes": "private" } }))
            .unwrap();
    let all = json!([{ "id": 1, "title": "Mug", "notes": "old" }]);
    for (name, docs, include_docs) in [
        ("a", all.clone(), true),
        ("b", all, false),
        ("c", json!([]), true),
        ("d", json!([]), false),
    ] {
        let writer = dir.create(name, &schema);
        let docs = writer.mapper().docs_from_value(docs).unwrap();
        writer.upsert_batch_live(docs).unwrap();
        let reader = TalonEngine::open_read_only_live(&writer.root_dir).unwrap();
        let several = SeveralIndexes::new(vec![("a", &reader)]).unwrap();
        let mut req = parse_query("old", 10);
        req.include_private = true;
        req.include_docs = include_docs;
        req.search_timeout_ms = Some(20);
        let alone: [&(dyn Fn() -> std::io::Result<crate::SearchResponse> + Sync); 2] =
            [&|| reader.search(&req), &|| reader.search_unclamped(&req)];
        let together: &(dyn Fn() -> std::io::Result<crate::SearchResponse> + Sync) =
            &|| several.search(&req);
        let companion = writer.root_dir.join("private");
        // Several indexes count that time only when they read documents.
        for search in alone.into_iter().chain(include_docs.then_some(together)) {
            // Another file in its place makes the reader open the companion again.
            let (shm, copy) = (companion.join("state.shm"), companion.join("copy"));
            std::fs::copy(&shm, &copy).unwrap();
            std::fs::rename(&copy, &shm).unwrap();
            let opening = reader.write_lock.lock();
            let answer = std::thread::scope(|threads| {
                let search = threads.spawn(search);
                std::thread::sleep(Duration::from_millis(200));
                drop(opening);
                search.join().unwrap()
            });
            let error = answer.map(|found| found.hits.len()).expect_err(name);
            assert!(crate::is_search_timeout(&error), "{name}: {error}");
        }
    }
}
