//! A prefix, part of a word, a typo or a word near a misspelled one must find the same documents, with the same scores and in the
//! same order, however those documents are spread over segments and memory.

use std::collections::{BTreeMap, BTreeSet};
use talonsearch_core::analyzer::{damerau_levenshtein_bounded, lowercase, Analyzer};
use talonsearch_core::parser::parse_query;
use talonsearch_core::segment::pack_status_key;
use talonsearch_core::{
    CompleteRequest, DocInput, FieldMask, FieldWeights, FilterSpec, IndexSchema,
    ParsedSearchRequest, QueryKind, SearchRequest, SearchResponse, SortBy, StemmerMode,
    TalonEngine,
};

/// Words that share a stem, some of which do not start with it.
const FAMILIES: [&[&str]; 15] = [
    &["leave", "leaving", "leaves"],
    &["nurse", "nurses", "nursing", "nursed"],
    &["run", "running", "runs"],
    &["policy", "policies"],
    &["happy", "happier", "happiness"],
    &["connect", "connected", "connection", "connecting"],
    &["sky", "skies"],
    &["die", "dying", "dies"],
    &["queen", "queens"],
    &["care", "caring", "cared", "cares"],
    // With its accent in one character, without it, and with the accent in a character of its own.
    &["zürich", "zürichs", "zurich", "zu\u{308}richs"],
    &["हिन्दी"],
    &["கல்லூரி"],
    &["schedule", "scheduling", "scheduled"],
    &["queue", "queues", "queued", "queuing"],
];

use crate::dir;
use dir::TempDir;

fn temp_dir(name: &str) -> TempDir {
    TempDir::of("layouts", name, false)
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963);
        (self.0 >> 33) as usize % n
    }

    fn pick<'a, T: ?Sized>(&mut self, of: &[&'a T]) -> &'a T {
        of[self.below(of.len())]
    }
}

/// Every title has 6 words, every code 3 and every body 40, which are also the lengths an empty
/// index assumes. Scores depend on the average length in a segment, so they can be compared to the
/// last bit only when all segments have the same.
fn corpus(rng: &mut Rng, docs: usize, filler: usize) -> Vec<DocInput> {
    let text = |rng: &mut Rng, words: usize, one_in: usize| {
        let word = |_| match rng.below(one_in) {
            0 => {
                let family = FAMILIES[rng.below(FAMILIES.len())];
                rng.pick(family).to_owned()
            }
            _ => format!("w{:x}k", rng.below(filler) * 40_503 % 65_536),
        };
        (0..words).map(word).collect::<Vec<_>>().join(" ")
    };
    (1..=docs as u64)
        .map(|id| DocInput {
            id,
            tenant_id: rng.below(3) as u32,
            category: rng.pick(&["memo", "form"]).to_owned(),
            status: rng.pick(&["active", "draft"]).to_owned(),
            year: 2020 + rng.below(4) as u32,
            title: text(rng, 6, 6),
            code: text(rng, 3, 6),
            body: text(rng, 40, 20),
            heading: text(rng, 8, 6),
            ..DocInput::default()
        })
        .collect()
}

/// `parts` go to segments of their own, and what is `live` stays in memory.
fn index(dir: &TempDir, parts: &[Vec<DocInput>], live: &[DocInput]) -> TalonEngine {
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    for part in parts {
        eng.ingest_segment_from_docs(part, 1).unwrap();
    }
    if !live.is_empty() {
        eng.upsert_batch_live(live.to_vec()).unwrap();
    }
    assert_eq!((eng.segment_count(), eng.l0_len()), (parts.len().max(1), live.len()));
    eng
}

fn split(rng: &mut Rng, docs: &[DocInput], parts: usize) -> Vec<Vec<DocInput>> {
    let mut out = vec![Vec::new(); parts];
    for (i, d) in docs.iter().enumerate() {
        let part = if i < parts { i } else { rng.below(parts) };
        out[part].push(d.clone());
    }
    out
}

/// One to four letters of a word, or most of it.
fn piece(rng: &mut Rng, prefix: bool) -> String {
    let family = FAMILIES[rng.below(FAMILIES.len())];
    let word: Vec<char> = rng.pick(family).chars().collect();
    let len = (if rng.below(2) == 0 { 2 + rng.below(3) } else { word.len() - 1 }).min(word.len());
    let start = if prefix { 0 } else { rng.below(word.len() - len + 1) };
    word[start..start + len].iter().collect()
}

fn typo(rng: &mut Rng, changes: u8) -> String {
    let family = FAMILIES[rng.below(FAMILIES.len())];
    let mut word: Vec<char> = rng.pick(family).chars().collect();
    for _ in 0..changes {
        let at = rng.below(word.len());
        match rng.below(3) {
            0 => word[at] = 'x',
            1 => word.insert(at, 'x'),
            _ => drop(word.remove(at)),
        }
    }
    word.into_iter().collect()
}

fn query(rng: &mut Rng, field_mask: FieldMask) -> QueryKind {
    let highlight = false;
    match rng.below(6) {
        0 | 1 => {
            let prefix = if rng.below(4) == 0 { "w".to_owned() } else { piece(rng, true) };
            QueryKind::Prefix { prefix, field_mask, highlight, prefer_exact: false }
        }
        2 => {
            // One letter finds nothing.
            let needle = if rng.below(10) == 0 { "e".to_owned() } else { piece(rng, false) };
            QueryKind::Infix { needle, field_mask, highlight }
        }
        3 => {
            let needles = (0..2 + rng.below(2)).map(|_| piece(rng, false)).collect();
            let require_all = rng.below(3) != 0;
            QueryKind::InfixTerms { needles, require_all, field_mask, highlight }
        }
        _ => {
            let max_dist = 1 + rng.below(2) as u8;
            QueryKind::Fuzzy { term: typo(rng, max_dist), max_dist, field_mask, highlight: false }
        }
    }
}

fn request(rng: &mut Rng) -> SearchRequest {
    let masks = [
        FieldMask::All,
        FieldMask::All,
        FieldMask::TitleAndCode,
        FieldMask::Title,
        FieldMask::Heading,
        FieldMask::Code,
        FieldMask::Body,
    ];
    let field_mask = masks[rng.below(masks.len())];
    let filter = match rng.below(6) {
        0 => {
            let mut s = FilterSpec::default();
            s.status = Some("active".into());
            s
        }
        1 => {
            let mut s = FilterSpec::default();
            s.tenant_id = Some(1);
            s.year_min = Some(2021);
            s
        }
        2 => {
            let mut s = FilterSpec::default();
            s.exclude_categories = Some(vec!["memo".into()]);
            s
        }
        _ => FilterSpec::default(),
    };
    let sorts =
        [SortBy::Relevance, SortBy::YearDesc, SortBy::YearAsc, SortBy::IdAsc, SortBy::IdDesc];
    SearchRequest {
        query: query(rng, field_mask),
        filter,
        exclude_terms: if rng.below(8) == 0 { vec!["running".into()] } else { Vec::new() },
        field_weights: (rng.below(5) == 0).then_some(FieldWeights {
            title: 3.0,
            code: 2.0,
            body: 0.5,
            heading: 2.5,
        }),
        sort_by: sorts[rng.below(8).saturating_sub(3)],
        limit: [3, 10, 1000][rng.below(3)],
        need_exact_total: rng.below(2) == 0,
        need_facets: rng.below(6) == 0,
        ..SearchRequest::default()
    }
}

/// A document, and the words of its title, code, body and heading, each with its stem.
type Read = (DocInput, [BTreeSet<(String, String)>; 4]);

fn read(docs: &[DocInput]) -> Vec<Read> {
    let analyzer = Analyzer::new(IndexSchema::default().language);
    let words = |text: &String| {
        let mut out = BTreeSet::new();
        analyzer.tokenize_for_each(text, |word, stem, _| {
            out.insert((word.to_owned(), stem.to_owned()));
        });
        out
    };
    docs.iter().map(|d| (d.clone(), [&d.title, &d.code, &d.body, &d.heading].map(words))).collect()
}

/// What `req` must find, from the texts alone: the documents with a stem of a matching word in the
/// fields searched, where a word matches if it is in any document's.
fn expected(docs: &[Read], req: &SearchRequest) -> BTreeSet<u64> {
    let analyzer = Analyzer::new(IndexSchema::default().language);
    let (QueryKind::Prefix { field_mask, .. }
    | QueryKind::Infix { field_mask, .. }
    | QueryKind::InfixTerms { field_mask, .. }
    | QueryKind::Fuzzy { field_mask, .. }) = &req.query
    else {
        unreachable!()
    };
    let words_in = |fields: &[usize]| -> BTreeSet<&(String, String)> {
        docs.iter().flat_map(|(_, words)| fields.iter().flat_map(|&f| &words[f])).collect()
    };
    let listed = match field_mask {
        FieldMask::All | FieldMask::Body => words_in(&[0, 1, 2, 3]),
        FieldMask::TitleAndCode | FieldMask::Title | FieldMask::Code => words_in(&[0, 1]),
        FieldMask::Heading => words_in(&[3]),
    };
    let stems = |matches: &dyn Fn(&str) -> bool| -> BTreeSet<String> {
        listed.iter().filter(|(w, _)| matches(w)).map(|(_, s)| s.clone()).collect()
    };
    let part = |p: &str| {
        let p = lowercase(p);
        if p.len() < 2 {
            BTreeSet::new()
        } else {
            stems(&|w| w.contains(&p))
        }
    };
    // A document needs a stem of each set.
    let wanted: Vec<BTreeSet<String>> = match &req.query {
        QueryKind::Prefix { prefix, .. } => vec![stems(&|w| w.starts_with(&lowercase(prefix)))],
        QueryKind::Infix { needle, .. } => vec![part(needle)],
        QueryKind::InfixTerms { needles, require_all: true, .. } => {
            needles.iter().map(|n| part(n)).collect()
        }
        QueryKind::InfixTerms { needles, .. } => {
            vec![needles.iter().flat_map(|n| part(n)).collect()]
        }
        QueryKind::Fuzzy { term, max_dist, .. } => {
            let mut s =
                stems(&|w| damerau_levenshtein_bounded(&lowercase(term), w, *max_dist).is_some());
            s.insert(analyzer.stem_owned(term));
            vec![s]
        }
        _ => unreachable!(),
    };
    let fields: &[usize] = match field_mask {
        FieldMask::All => &[0, 1, 2, 3],
        FieldMask::TitleAndCode => &[0, 1],
        FieldMask::Title => &[0],
        FieldMask::Code => &[1],
        FieldMask::Body => &[2],
        FieldMask::Heading => &[3],
    };
    let has =
        |words: &[BTreeSet<(String, String)>; 4], fields: &[usize], set: &BTreeSet<String>| {
            fields.iter().any(|&f| words[f].iter().any(|(_, stem)| set.contains(stem)))
        };
    let excluded = req.exclude_terms.iter().map(|t| analyzer.stem_owned(t)).collect();
    docs.iter()
        .filter(|(d, words)| req.filter.matches_doc(d) && !has(words, &[0, 1, 2, 3], &excluded))
        .filter(|(_, words)| wanted.iter().all(|set| has(words, fields, set)))
        .map(|(d, _)| d.id)
        .collect()
}

/// The same documents, spread in five ways, and read by a second program.
struct Layouts {
    engines: [(&'static str, TalonEngine); 6],
    _dirs: [TempDir; 5],
}

impl Layouts {
    fn of(rng: &mut Rng, seed: u64, docs: &[DocInput]) -> Self {
        let dirs = ["one", "several", "mixed", "memory", "merged"]
            .map(|name| temp_dir(&format!("{seed}_{name}")));
        let parts = 2 + rng.below(6);
        let several = split(rng, docs, parts);
        let (saved, live) = several.split_at(1 + rng.below(parts - 1));
        let mut reversed = docs.to_vec();
        reversed.reverse();
        let mixed = index(&dirs[2], saved, &live.concat());
        let reader = TalonEngine::open_read_only_live(&dirs[2].0).unwrap();
        let engines = [
            ("one segment", index(&dirs[0], &[docs.to_vec()], &[])),
            ("several segments", index(&dirs[1], &several, &[])),
            ("segments and memory", mixed),
            ("memory", index(&dirs[3], &[], &reversed)),
            ("merged", index(&dirs[4], saved, &live.concat())),
            ("a live reader", reader),
        ];
        engines[4].1.compact(1).unwrap();
        assert_eq!((engines[4].1.segment_count(), engines[4].1.l0_len()), (1, 0));
        Self { engines, _dirs: dirs }
    }
}

fn check(seed: u64, docs: usize, filler: usize, searches: usize) -> usize {
    let mut rng = Rng(seed);
    let docs = corpus(&mut rng, docs, filler);
    let layouts = Layouts::of(&mut rng, seed, &docs);

    let docs = read(&docs);
    let mut found_some = 0;
    for _ in 0..searches {
        let req = request(&mut rng);
        let want = expected(&docs, &req);
        found_some += usize::from(!want.is_empty());
        let run = |eng: &TalonEngine| {
            let found = eng.search(&req).unwrap();
            let hits: Vec<(u64, u32)> =
                found.hits.iter().map(|h| (h.id, h.score.to_bits())).collect();
            let facets = found.facets.map(|f| serde_json::to_value(f).unwrap());
            (hits, req.need_exact_total.then_some(found.total_hits), facets)
        };
        let first = run(&layouts.engines[0].1);
        for (place, eng) in &layouts.engines {
            let got = run(eng);
            let ids: BTreeSet<u64> = got.0.iter().map(|h| h.0).collect();
            let context = || format!("seed {seed}, {place}: {req:?}");
            assert_eq!(ids.len(), want.len().min(req.limit), "{}", context());
            assert!(ids.is_subset(&want), "{}", context());
            assert!(got.1.is_none_or(|n| n == want.len() as u64), "{:?} {}", got.1, context());
            assert_eq!(got, first, "{}", context());
        }
    }
    found_some
}

#[test]
fn few_words() {
    let found: usize = (0..60).map(|seed| check(seed, 12 + seed as usize, 300, 50)).sum();
    assert!(found > 2000, "only {found} of 3000 searches find anything");
}

/// Enough words for the lists of a segment to be searched by their letters, and for a prefix to
/// stand for more words than one search takes.
#[test]
fn many_words() {
    let found: usize = (100..106).map(|seed| check(seed, 500, 12_000, 60)).sum();
    assert!(found > 240, "only {found} of 360 searches find anything");
}

fn plain(terms: Vec<String>, filter: FilterSpec) -> SearchRequest {
    let (field_mask, highlight) = (FieldMask::All, false);
    SearchRequest {
        query: QueryKind::Terms { terms, require_all: false, field_mask, highlight },
        filter,
        need_exact_total: true,
        ..SearchRequest::default()
    }
}

/// The stems that `word` can be taken for, from the texts alone: those of the near words that are in
/// one document with another word of the search, if a document that the search may see has any.
fn near_ones(docs: &[Read], terms: &[String], word: &str, filter: &FilterSpec) -> BTreeSet<String> {
    let analyzer = Analyzer::new(IndexSchema::default().language);
    let all: BTreeSet<&(String, String)> = docs.iter().flat_map(|d| &d.1).flatten().collect();
    let known = |stem: &String| all.iter().any(|(_, s)| s == stem);
    let stems: Vec<String> = terms.iter().map(|t| analyzer.stem_owned(t)).filter(known).collect();
    let word = &lowercase(word);
    if !word.is_ascii() || word.len() < 6 || known(&analyzer.stem_owned(word)) {
        return BTreeSet::new();
    }
    let has = |d: &Read, stem: &String| d.1.iter().flatten().any(|(_, s)| s == stem);
    let visible: Vec<&Read> = docs.iter().filter(|d| filter.matches_doc(&d.0)).collect();
    let others: Vec<&String> =
        stems.iter().filter(|other| visible.iter().any(|d| has(d, other))).collect();
    let fits = |stem: &String| {
        !stems.contains(stem)
            && visible
                .iter()
                .filter(|d| has(d, stem))
                .any(|d| others.is_empty() || others.iter().any(|other| has(d, other)))
    };
    let near = |edits| -> BTreeSet<String> {
        let is_near = |w: &String| {
            w.as_bytes()[0] == word.as_bytes()[0]
                && damerau_levenshtein_bounded(word, w, edits).is_some()
        };
        let found = all.iter().filter(|(w, stem)| is_near(w) && fits(stem));
        found.map(|(_, stem)| stem.clone()).collect()
    };
    let one = near(1);
    if one.is_empty() && word.len() >= 8 {
        return near(2);
    }
    one
}

#[test]
fn a_misspelled_word_is_taken_for_the_same_one_everywhere() {
    let (mut corrected, mut searches) = (0, 0);
    for seed in 200..215 {
        let mut rng = Rng(seed);
        let count = 20 + 10 * (seed as usize % 7);
        let docs = corpus(&mut rng, count, 300);
        let layouts = Layouts::of(&mut rng, seed, &docs);
        let read = read(&docs);
        for _ in 0..40 {
            let word = |rng: &mut Rng| {
                let family = FAMILIES[rng.below(FAMILIES.len())];
                rng.pick(family).to_owned()
            };
            let mut terms = vec![typo(&mut rng, 1), word(&mut rng), word(&mut rng)];
            terms.truncate(2 + rng.below(2));
            let filter = match rng.below(3) {
                0 => {
                    let mut s = FilterSpec::default();
                    s.tenant_id = Some(1);
                    s
                }
                1 => {
                    let mut s = FilterSpec::default();
                    s.exclude_categories = Some(vec!["memo".into()]);
                    s
                }
                _ => FilterSpec::default(),
            };
            let req = plain(terms.clone(), filter.clone());
            let run = |eng: &TalonEngine, req: &SearchRequest| {
                let r = eng.search(req).unwrap();
                let hits: Vec<_> = r.hits.iter().map(|h| (h.id, h.score.to_bits())).collect();
                (hits, r.total_hits, r.did_you_mean)
            };
            let literal = run(&layouts.engines[0].1, &req);
            let asked = SearchRequest { suggest_spelling: true, ..req };
            let (hits, total, text) = run(&layouts.engines[0].1, &asked);
            assert_eq!((&hits, total, &None), (&literal.0, literal.1, &literal.2));
            for (place, eng) in &layouts.engines {
                let context = format!("seed {seed}, {place}: {terms:?} {filter:?}");
                assert_eq!(run(eng, &asked), (hits.clone(), total, text.clone()), "{context}");
            }
            searches += 1;
            corrected += usize::from(text.is_some());
            let text = text.unwrap_or_else(|| terms.join(" "));
            for (t, got) in terms.iter().zip(text.split(' ')) {
                let near = near_ones(&read, &terms, t, &filter);
                let got = Some(got).filter(|got| got != t);
                let context = || format!("seed {seed}: {terms:?} {filter:?} {got:?} {near:?}");
                assert_eq!(got.is_some(), !near.is_empty(), "{}", context());
                // A word of a document that the search may see.
                let seen = read.iter().filter(|d| filter.matches_doc(&d.0));
                let mut seen = seen.flat_map(|d| d.1.iter().flatten());
                assert!(
                    got.is_none_or(
                        |got| seen.any(|(w, stem)| *w == lowercase(got) && near.contains(stem))
                    ),
                    "{}",
                    context()
                );
            }
        }
    }
    assert!(corrected > searches / 8, "only {corrected} of {searches} searches");
}

/// The words that those of `query` are taken for.
fn taken_for(eng: &TalonEngine, query: &str, tenant_id: Option<u32>) -> Vec<String> {
    let Some(text) = suggested(eng, query, tenant_id) else { return Vec::new() };
    let words = text.split(' ').zip(query.split(' '));
    words.filter(|(new, typed)| new != typed).map(|(new, _)| new.to_owned()).collect()
}

/// Most documents with `castle` are ones that the search does not want.
#[test]
fn excluded_words_count_when_a_word_is_corrected() {
    let dir = temp_dir("excluded");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let doc = |id: u64| {
        let title = if id <= 90 { "horse castle storm" } else { "horse cattle" };
        DocInput { id, title: title.into(), tenant_id: 1 + (id % 2) as u32, ..DocInput::default() }
    };
    engine.upsert_batch_live((1..=100).map(doc).collect()).unwrap();
    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        for (query, want) in [
            ("caxtle", "castle"),
            ("caxtle -storm", "cattle"),
            ("horse caxtle -storm", "cattle"),
            ("horse caxtle -one -two -storm", "cattle"),
        ] {
            for tenant in [None, Some(1), Some(2)] {
                assert_eq!(taken_for(&engine, query, tenant), [want], "{query}, {tenant:?}");
            }
        }
    }
}

#[test]
fn the_other_words_choose_among_the_words_near_a_misspelled_one() {
    const NONE: [&str; 0] = [];
    let texts = [
        (1, "horse castle"),
        (1, "horse castle visits"),
        (1, "old cattle"),
        (1, "cattle"),
        (1, "cattle"),
        (2, "horse cattle"),
        (2, "horse cattle"),
        (2, "horse cattle"),
        (2, "storm"),
        (2, "call 5551234 today"),
    ];
    let doc = |(id, (tenant_id, title)): (u64, (u32, &str))| DocInput {
        id,
        tenant_id,
        title: title.into(),
        ..DocInput::default()
    };
    let docs: Vec<DocInput> = (1..).zip(texts).map(doc).collect();
    let dir = temp_dir("others");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    for flush in [false, true] {
        engine.upsert_batch_live(docs.clone()).unwrap();
        // A word that a document has is never corrected, and is again once no document has it.
        engine.upsert_live(doc((99, (1, "caxtle")))).unwrap();
        assert_eq!(taken_for(&engine, "horse caxtle", None), NONE);
        engine.delete_live(99).unwrap();
        if flush {
            engine.compact(1).unwrap();
        }
        // `cattle` is more common, also with `horse`, but not more than chance would give.
        assert_eq!(taken_for(&engine, "horse caxtle", None), ["castle"]);
        assert_eq!(taken_for(&engine, "horse caxtle visitts", None), ["castle", "visits"]);
        // Without another word, the most common.
        assert_eq!(taken_for(&engine, "caxtle", None), ["cattle"]);
        assert_eq!(taken_for(&engine, "caxtle visitts", None), ["cattle", "visits"]);
        // Only what the search may see decides.
        assert_eq!(taken_for(&engine, "horse caxtle", Some(2)), ["cattle"]);
        assert_eq!(taken_for(&engine, "horse caxtle -cattle", None), ["castle"]);
        assert_eq!(taken_for(&engine, "horse caxtle", Some(9)), NONE);
        for literal in [
            "paxtle",
            "storm caxtle",
            "\"horse caxtle\"",
            "@title \"horse caxtle\"",
            "horse -caxtle",
            "caxtle*",
            "*caxtle*",
            "caxtle~1",
            "horse 5551243",
            "horse castle5",
            "horse caxle",
            "@body horse caxtle",
        ] {
            assert_eq!(taken_for(&engine, literal, None), NONE, "{literal}");
        }

        let mut req =
            plain(["horse", "Caxtle", "visitts"].map(String::from).into(), FilterSpec::default());
        let QueryKind::Terms { require_all, highlight, .. } = &mut req.query else { panic!() };
        (*require_all, *highlight) = (true, true);
        req.allow_typos = true;
        req.exclude_terms = vec!["storm".into()];
        req.field_weights = Some(FieldWeights::default());
        let hits = engine.search(&req).unwrap().hits;
        assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), [2]);
        assert!(
            hits[0].highlighted_title.as_ref().unwrap().contains("<mark>castle</mark>"),
            "{hits:?}"
        );
        // No match in a field of weight 0 counts.
        req.field_weights = Some(FieldWeights { title: 0.0, ..FieldWeights::default() });
        assert!(engine.search(&req).unwrap().hits.is_empty());
    }
}

fn suggested(eng: &TalonEngine, query: &str, tenant_id: Option<u32>) -> Option<String> {
    let req = ParsedSearchRequest {
        query: query.into(),
        filter: {
            let mut s = FilterSpec::default();
            s.tenant_id = tenant_id;
            s
        },
        ..ParsedSearchRequest::default()
    };
    let read = |req: ParsedSearchRequest| req.into_search_request(eng.mapper()).unwrap();
    let typed = eng.search(&read(req.clone())).unwrap();
    let asked = eng.search(&read(ParsedSearchRequest { suggest_spelling: true, ..req })).unwrap();
    let found = |r: &SearchResponse| r.hits.iter().map(|h| h.id).collect::<Vec<_>>();
    assert_eq!(typed.did_you_mean, None, "only when asked");
    assert_eq!((found(&asked), asked.total_hits), (found(&typed), typed.total_hits));
    asked.did_you_mean
}

#[test]
fn a_suggestion_is_the_search_as_typed_with_the_words_replaced() {
    let texts = [
        (1, "horse castle visits"),
        (1, "travel policy"),
        (1, "purchase of a boat"),
        (2, "travel policies"),
        (2, "acquisition of a harbour"),
        (1, "recording"),
        (1, "old recordings of a harbour"),
    ];
    let doc = |(id, (tenant_id, title)): (u64, (u32, &str))| DocInput {
        id,
        tenant_id,
        title: title.into(),
        ..DocInput::default()
    };
    let docs: Vec<DocInput> = (1..).zip(texts).map(doc).collect();
    let dir = temp_dir("suggest");
    let synonyms = vec![vec!["purchase".to_owned(), "acquisition".to_owned()]];
    let schema = IndexSchema { synonyms: synonyms.into(), ..IndexSchema::default() };
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    for flush in [false, true] {
        engine.upsert_batch_live(docs.clone()).unwrap();
        if flush {
            engine.compact(1).unwrap();
        }
        for (typed, want) in [
            ("horse caxtle", "horse castle"),
            ("  Horse,  CAXTLE-visits! ", "  Horse,  castle-visits! "),
            ("caxtle OR caxtle | horse", "castle OR castle | horse"),
            ("horse AND caxtle AND visitts", "horse AND castle AND visits"),
            ("@title Caxtle -storm NOT caxtle", "@title castle -storm NOT caxtle"),
            ("@(title, code) caxtle Énorme \"horse\"", "@(title, code) castle Énorme \"horse\""),
        ] {
            assert_eq!(suggested(&engine, typed, None).as_deref(), Some(want), "{typed}");
        }
        for right in
            ["horse castle", "\"horse caxtle\"", "horse -caxtle", "caxtle*", "caxtle~1", "", "*"]
        {
            assert_eq!(suggested(&engine, right, None), None, "{right}");
        }

        // Each customer sees the word as their own documents write it, and none that is only in
        // those of others.
        for (typed, customer, want) in [
            ("polcies", 1, Some("policy")),
            ("polcies", 2, Some("policies")),
            // The nearest form, also when it is not in the first document.
            ("recordinngs", 1, Some("recordings")),
            ("caxtle", 2, None),
            // The document of customer 1 is found by the other word of the group, but does not have
            // this one.
            ("acquisitoin", 1, None),
            ("acquisitoin", 2, Some("acquisition")),
        ] {
            assert_eq!(suggested(&engine, typed, Some(customer)).as_deref(), want, "{typed}");
            assert_eq!(taken_for(&engine, typed, Some(customer)), Vec::from_iter(want), "{typed}");
        }

        // A structured search has no text of its own.
        let structured = |terms: &[&str], all, fields| {
            let mut req = plain(terms.iter().map(|t| (*t).into()).collect(), FilterSpec::default());
            let QueryKind::Terms { require_all, field_mask, .. } = &mut req.query else { panic!() };
            (*require_all, *field_mask) = (all, fields);
            req.suggest_spelling = true;
            engine.search(&req).unwrap().did_you_mean
        };
        for (all, fields, want) in [
            (false, FieldMask::All, "Horse castle"),
            (true, FieldMask::Title, "@title Horse AND castle"),
            (false, FieldMask::TitleAndCode, "@(title,code) Horse castle"),
        ] {
            assert_eq!(structured(&["Horse", "caxtle"], all, fields).unwrap(), want);
        }
        assert_eq!(structured(&["caxtle"], true, FieldMask::All).unwrap(), "castle");
        // No text stands for these.
        assert_eq!(structured(&["horse boat", "caxtle"], false, FieldMask::All), None);
        assert_eq!(structured(&["OR", "caxtle"], false, FieldMask::All), None);
    }
}

#[test]
fn a_prefix_finds_a_word_after_thousands_of_others() {
    let dir = temp_dir("prefix");
    let doc = |id, tenant_id, title: &str, body: String| DocInput {
        id,
        tenant_id,
        title: title.into(),
        body,
        ..DocInput::default()
    };
    let many: Vec<String> = (0..5000).map(|i| format!("pa{i:05}")).collect();
    let docs = [doc(1, 1, "pzzzz", String::new()), doc(2, 2, "other", many.join(" "))];
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    for (place, flush) in [("memory", false), ("disk", true)] {
        for d in &docs {
            engine.upsert_live(d.clone()).unwrap();
        }
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let mut req = SearchRequest {
            query: QueryKind::Prefix {
                prefix: "p".into(),
                field_mask: FieldMask::All,
                highlight: false,
                prefer_exact: false,
            },
            need_exact_total: true,
            ..SearchRequest::default()
        };
        assert_eq!(engine.search(&req).unwrap().total_hits, 2, "{place}");
        req.filter.tenant_id = Some(1);
        assert_eq!(engine.search(&req).unwrap().total_hits, 1, "{place}: another tenant's words");
    }
}

#[test]
fn words_sorted_by_id_score_one_everywhere() {
    let docs = corpus(&mut Rng(7), 40, 300);
    let dir = temp_dir("sorted");
    let (saved, live) = docs.split_at(20);
    let eng = index(&dir, &[saved.to_vec()], live);
    let req = SearchRequest {
        query: QueryKind::Terms {
            terms: vec!["nursing".into()],
            require_all: true,
            field_mask: FieldMask::All,
            highlight: false,
        },
        sort_by: SortBy::IdAsc,
        limit: 40,
        ..SearchRequest::default()
    };
    let hits = eng.search(&req).unwrap().hits;
    assert!(hits.iter().any(|h| h.id <= 20) && hits.iter().any(|h| h.id > 20));
    assert!(hits.iter().all(|h| h.score.to_bits() == 1f32.to_bits()));
}

/// Documents that all have the word `overtime`, with few different scores.
fn tied(rng: &mut Rng, id: u64, tenants: usize) -> DocInput {
    const STATUSES: [&str; 6] =
        ["", "active", "archived", "awaiting approval", "awaiting payment", "awaiting review"];
    let often = 1 + rng.below(2);
    DocInput {
        id,
        tenant_id: rng.below(tenants) as u32,
        status: rng.pick(&STATUSES).to_owned(),
        year: [0, 2020, 2021, u32::MAX][rng.below(4)],
        title: "one two three four five six".into(),
        code: "a b c".into(),
        body: ["overtime ".repeat(often), "word ".repeat(40 - often)].concat(),
        ..DocInput::default()
    }
}

/// Compares pages with an order made from the documents themselves. `every` is the step between the
/// sizes and offsets of the pages.
fn check_ties(seed: u64, docs: usize, tenants: usize, parts: usize, live: usize, every: usize) {
    let mut rng = Rng(seed);
    let docs: Vec<DocInput> = (1..=docs as u64).map(|id| tied(&mut rng, id, tenants)).collect();
    let dir = temp_dir(&format!("ties_{seed}_{parts}_{live}"));
    let (saved, in_memory) = docs.split_at(if parts == 0 { 0 } else { docs.len() - live });
    let parts = if parts == 0 { Vec::new() } else { split(&mut rng, saved, parts) };
    let eng = index(&dir, &parts, in_memory);
    let mut now: BTreeMap<u64, DocInput> = docs.iter().map(|d| (d.id, d.clone())).collect();
    for place in ["as added", "with changes in memory", "with changes on disk"] {
        match place {
            "as added" => {}
            "with changes in memory" => {
                for _ in 0..docs.len() / 5 {
                    let id = 1 + rng.below(docs.len()) as u64;
                    if rng.below(3) == 0 {
                        eng.delete_live(id).unwrap();
                        now.remove(&id);
                    } else {
                        let d = tied(&mut rng, id, tenants);
                        eng.upsert_live(d.clone()).unwrap();
                        now.insert(id, d);
                    }
                }
            }
            _ => drop(eng.flush_l0(1).unwrap()),
        }
        let page = |limit: usize, offset: usize| -> Vec<(u64, u32)> {
            let req = SearchRequest {
                query: QueryKind::Terms {
                    terms: vec!["overtime".into()],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                limit,
                offset,
                ..SearchRequest::default()
            };
            eng.search(&req).unwrap().hits.iter().map(|h| (h.id, h.score.to_bits())).collect()
        };
        // A page has at most 1,000.
        let mut want: Vec<_> =
            (0..=docs.len()).step_by(1000).flat_map(|from| page(1000, from)).collect();
        assert_eq!(want.len(), now.len());
        assert_eq!(want.iter().map(|h| h.1).collect::<BTreeSet<_>>().len(), 2);
        want.sort_by_key(|&(id, score)| {
            let d = &now[&id];
            let latest = std::cmp::Reverse(d.year);
            (std::cmp::Reverse(score), d.tenant_id, pack_status_key(&d.status), latest, id)
        });
        for limit in (1..=want.len() + 1).step_by(every) {
            for offset in (0..=want.len()).step_by(every) {
                let end = want.len().min(offset + limit.min(1000));
                let context = || format!("seed {seed}, {place}: {limit} from {offset}");
                assert_eq!(page(limit, offset), want[offset..end], "{}", context());
            }
        }
    }
}

#[test]
fn equal_scores_come_in_the_order_of_the_documents() {
    for seed in 0..2 {
        for (parts, live) in [(0, 0), (1, 0), (1, 9), (2, 0), (2, 9), (7, 0), (7, 9)] {
            check_ties(seed, 40, 3, parts, live, 1);
        }
    }
}

/// With nearly every document alone in its tenant, a segment has too many runs to list. With one tenant,
/// many documents that follow each other have the same status and year.
#[test]
fn equal_scores_of_many_tenants_and_of_one_come_in_the_order_of_the_documents() {
    check_ties(9, 4000, 100_000, 2, 100, 397);
    check_ties(10, 900, 1, 3, 100, 41);
}

fn complete(eng: &TalonEngine, q: &str, filter: &FilterSpec, limit: usize) -> Vec<String> {
    let req = CompleteRequest { filter: filter.clone(), limit, ..CompleteRequest::new(q) };
    eng.complete(&req).unwrap().completions
}

#[test]
fn completes_to_the_words_of_documents_that_count_everywhere() {
    let (mut completed, mut asked) = (0, 0);
    let analyzer = Analyzer::new(IndexSchema::default().language);
    for seed in 300..315 {
        let mut rng = Rng(seed);
        let count = 20 + 10 * (seed as usize % 7);
        let docs = corpus(&mut rng, count, 300);
        let layouts = Layouts::of(&mut rng, seed, &docs);
        let read = read(&docs);
        for _ in 0..60 {
            let filter = request(&mut rng).filter;
            let word = |rng: &mut Rng| {
                let family = FAMILIES[rng.below(FAMILIES.len())];
                rng.pick(family)
            };
            let typed = if rng.below(5) == 0 { "w1".to_owned() } else { piece(&mut rng, true) };
            let shown = typed.clone();
            let typed = lowercase(&typed);
            // The words before do not matter.
            let before = |_| [rng.pick(&["", "-"]), word(&mut rng), " "].concat();
            let kept: String = (0..2).map(before).collect();
            // In how many documents that count each stem is, and its words there.
            let mut want: BTreeMap<&String, (usize, BTreeSet<&String>)> = BTreeMap::new();
            for d in read.iter().filter(|d| filter.matches_doc(&d.0)) {
                let words: BTreeSet<_> = d.1.iter().flatten().collect();
                for stem in words.iter().map(|(_, s)| s).collect::<BTreeSet<_>>() {
                    want.entry(stem).or_default().0 += 1;
                }
                for (w, stem) in words {
                    if w.starts_with(&typed) && *w != typed {
                        want.entry(stem).or_default().1.insert(w);
                    }
                }
            }
            want.retain(|_, (_, words)| !words.is_empty());
            let mut want: Vec<_> = want.into_iter().map(|(s, (n, words))| (s, n, words)).collect();
            want.sort_by_key(|&(_, n, _)| std::cmp::Reverse(n));

            // The few documents that are read may have only `typed` itself, or another form of a
            // stem that starts otherwise.
            let is_sure = |stem: &String| {
                let words = read.iter().flat_map(|d| &d.1).flatten().filter(|(_, s)| s == stem);
                words.into_iter().all(|(w, _)| w.starts_with(&typed) && *w != typed)
            };

            let q = format!("{kept}{shown}");
            for (place, eng) in &layouts.engines {
                let got = complete(eng, &q, &filter, 20);
                let context = || format!("seed {seed}, {place}: {q:?} {filter:?} {got:?} {want:?}");
                let mut rest = want.iter();
                for word in &got {
                    let word = word.strip_prefix(&kept).expect("the words before");
                    let next = rest
                        .find(|(stem, _, _)| **stem == analyzer.stem_owned(word) || is_sure(stem));
                    let (stem, _, words) = next.unwrap_or_else(|| panic!("{}", context()));
                    assert_eq!(**stem, analyzer.stem_owned(word), "{}", context());
                    assert!(words.iter().any(|w| **w == lowercase(word)), "{}", context());
                }
                let missing = rest.find(|(stem, _, _)| got.len() < 20 && is_sure(stem));
                assert!(missing.is_none(), "{}", context());
                completed += usize::from(!got.is_empty());
                asked += 1;
            }
        }
    }
    assert!(completed > asked / 2, "only {completed} of {asked}");
}

#[test]
fn completions_show_nothing_that_only_others_have() {
    const NONE: [&str; 0] = [];
    let texts = [
        (1, "attendance policy"),
        (1, "attendance policy and attic"),
        (1, "attendance points"),
        (1, "Using the ATTIC"),
        (2, "attendance policies"),
        (2, "attendance polecat"),
        (2, "attendance polecat, attorney"),
        (2, "attendance polecat"),
        (3, "policing"),
    ];
    let doc = |(id, (tenant_id, title)): (u64, (u32, &str))| DocInput {
        id,
        tenant_id,
        title: title.into(),
        ..DocInput::default()
    };
    let docs: Vec<DocInput> = (1..).zip(texts).map(doc).collect();
    let dir = temp_dir("complete");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    for flush in [false, true] {
        engine.upsert_batch_live(docs.clone()).unwrap();
        engine.upsert_live(doc((99, (1, "attendance poltergeist")))).unwrap();
        if flush {
            engine.flush_l0(1).unwrap();
        }
        engine.delete_live(99).unwrap();
        let of = |tenant: Option<u32>, q: &str| {
            complete(
                &engine,
                q,
                &{
                    let mut s = FilterSpec::default();
                    s.tenant_id = tenant;
                    s
                },
                5,
            )
        };
        assert_eq!(of(Some(1), "attendance po"), ["attendance policy", "attendance points"]);
        assert_eq!(of(Some(2), "attendance po"), ["attendance polecat", "attendance policies"]);
        // The same stem, in a form that only others have.
        assert_eq!(of(Some(1), "polici"), NONE);
        assert_eq!(of(Some(2), "polici"), ["policies"]);
        assert_eq!(of(Some(1), "atto"), NONE);
        assert_eq!(of(Some(4), "at"), NONE);
        assert_eq!(of(None, "attendance pole"), ["attendance polecat"]);
        // As typed, but for the last word.
        assert_eq!(of(None, " \"Zebra,  ATTI"), [" \"Zebra,  attic"]);
        assert_eq!(
            of(None, "polecat -att"),
            ["polecat -attendance", "polecat -attic", "polecat -attorney"]
        );
        for q in ["", "a", "at ", "at-", "@title at", "at*", "*at*", "\"attendance policy\""] {
            assert_eq!(of(None, q), NONE, "{q}");
        }
        assert_eq!(complete(&engine, "at", &FilterSpec::default(), 1), ["attendance"]);
    }
}

/// Common words are not counted to the end, and still come in the right order.
#[test]
fn completes_in_a_large_segment() {
    let mut rng = Rng(7);
    let mut docs: Vec<DocInput> = (0..30_000)
        .map(|i| {
            let mut words = vec!["common".to_owned()];
            for (one_in, word) in [(3, "coffee"), (6, "cobalt"), (12, "cotton"), (200, "comet")] {
                if rng.below(one_in) == 0 {
                    words.push(word.into());
                }
            }
            words.extend((i == 17_777).then(|| "rare".to_owned()));
            words.extend((i % 100 == 77).then(|| "raven".to_owned()));
            words.push(format!("co{i:05}"));
            DocInput { id: i + 1, tenant_id: 1, title: words.join(" "), ..DocInput::default() }
        })
        .collect();
    // Right after and before the documents of the first customer, with words of their own.
    docs.extend((30_000..32_000).map(|i| DocInput {
        id: i + 1,
        tenant_id: if i % 2 == 0 { 0 } else { 2 },
        title: "common cobweb rarity".into(),
        ..DocInput::default()
    }));
    let dir = temp_dir("large");
    let engine = index(&dir, &[docs], &[]);
    let of = |q: &str, tenant| {
        complete(
            &engine,
            q,
            &{
                let mut s = FilterSpec::default();
                s.tenant_id = tenant;
                s
            },
            4,
        )
    };
    for tenant in [0, 2] {
        assert_eq!(of("co", Some(tenant)), ["cobweb", "common"]);
    }
    for q in ["cobw", "rarit"] {
        assert_eq!(of(q, None).len(), 1, "{q}");
        assert_eq!(of(q, Some(1)), [""; 0], "{q}");
    }
    assert_eq!(of("co", Some(1)), ["common", "coffee", "cobalt", "cotton"]);
    assert_eq!(of("ra", Some(1)), ["raven", "rare"]);
    assert_eq!(of("co17777", Some(1)), [""; 0]);
    assert_eq!(of("co1777", Some(1)).len(), 4);
}

#[test]
fn completes_to_a_form_that_only_new_documents_have() {
    let dir = temp_dir("forms");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let doc = |id, title: &str| DocInput { id, title: title.into(), ..DocInput::default() };
    engine.upsert_batch_live((1..9).map(|id| doc(id, "policy")).collect()).unwrap();
    engine.flush_l0(1).unwrap();
    engine.upsert_live(doc(9, "policies")).unwrap();
    assert_eq!(complete(&engine, "polici", &FilterSpec::default(), 5), ["policies"]);
}

#[test]
fn completes_until_a_word_is_typed_in_full() {
    let dir = temp_dir("until");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let words = "using making hoping caring writing studying copying running changing policies \
                 capability possibilities dying lying skies analyses antennae appendices bacteria calves children \
                 crises criteria curricula diagnoses elves emphases feet fungi geese halves \
                 hypotheses indices knives larvae loaves matrices men mice nuclei oases ova \
                 oxen parentheses people phenomena radii scarves selves shelves stimuli \
                 syllabi syntheses teeth theses thieves vertebrae vertices wives wolves women";
    for (id, word) in (1..).zip(words.split(' ')) {
        engine.upsert_live(DocInput { id, title: word.into(), ..DocInput::default() }).unwrap();
    }
    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        for word in words.split(' ') {
            for end in 2..word.len() {
                let got = complete(&engine, &word[..end], &FilterSpec::default(), 20);
                assert!(got.contains(&word.to_owned()), "{flush} {}: {got:?}", &word[..end]);
            }
        }
    }
}

/// `men` has the stem `man`, but no longer word that starts with `men` has one that starts with it.
#[test]
fn completes_past_an_irregular_plural() {
    let dir = temp_dir("past");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let common =
        "many manage manner manual manufacture mandate manifest manipulate mankind mansion \
                  person personnel";
    let titles = common.split_whitespace().flat_map(|w| [w, w]);
    let titles = titles.chain("mental mention menu mentor mend peoples".split(' ')).zip(1..);
    let docs = titles.map(|(t, id)| DocInput { id, title: t.into(), ..DocInput::default() });
    engine.upsert_batch_live(docs.collect()).unwrap();
    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let mut men = complete(&engine, "men", &FilterSpec::default(), 5);
        men.sort_unstable();
        assert_eq!(men, ["mend", "mental", "mention", "mentor", "menu"], "{flush}");
        assert_eq!(complete(&engine, "people", &FilterSpec::default(), 1), ["peoples"], "{flush}");
    }
}

/// `polici` is the stem of `policy` too, which does not start with it.
#[test]
fn counts_the_same_documents_in_memory_and_on_disk() {
    let dir = temp_dir("counts");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let mut ids = 1..;
    let mut add = |words: &[(usize, &str)]| {
        let titles = words.iter().flat_map(|&(n, word)| std::iter::repeat_n(word, n));
        let docs = ids.by_ref().zip(titles);
        let docs = docs.map(|(id, t)| DocInput { id, title: t.into(), ..DocInput::default() });
        engine.upsert_batch_live(docs.collect()).unwrap();
    };
    add(&[(1, "policies"), (10, "policing")]);
    engine.flush_l0(1).unwrap();
    add(&[(100, "policy"), (5, "policing")]);
    assert_eq!(complete(&engine, "polici", &FilterSpec::default(), 5), ["policies", "policing"]);
}

/// A common word is estimated from its first documents. Those of the filter can be anywhere in a
/// segment, here every other one of a customer who comes first or last in it.
#[test]
fn estimates_a_word_within_what_the_filter_allows() {
    let dir = temp_dir("spans");
    let segment = |word: &str, mine: u64, others: u32, first_id: u64| -> Vec<DocInput> {
        let doc = |i: u64| {
            let is_open = i < mine && i % 2 == 0;
            DocInput {
                id: first_id + i,
                tenant_id: if i < mine { 5 } else { others },
                category: if is_open { "open" } else { "done" }.into(),
                title: if is_open { word } else { "filler" }.into(),
                ..DocInput::default()
            }
        };
        (0..20_000).map(doc).collect()
    };
    let segments = [segment("cobalt", 800, 9, 1), segment("cotton", 2000, 1, 20_001)];
    let engine = index(&dir, &segments, &[]);
    let open = {
        let mut s = FilterSpec::default();
        s.tenant_id = Some(5);
        s.category = Some("open".into());
        s
    };
    assert_eq!(complete(&engine, "co", &open, 5), ["cotton", "cobalt"]);
}

/// A word that stands in the first documents of a segment only is not taken for one of all.
#[test]
fn estimates_no_word_above_what_there_is() {
    let dir = temp_dir("cluster");
    let doc = |i: u64| {
        let word = if i < 300 { "cobalt" } else { "filler" };
        let title = if i % 50 == 0 { format!("{word} cotton") } else { word.to_owned() };
        DocInput { id: i + 1, title, ..DocInput::default() }
    };
    let engine = index(&dir, &[(0..20_000).map(doc).collect()], &[]);
    assert_eq!(complete(&engine, "co", &FilterSpec::default(), 5), ["cotton", "cobalt"]);
}

/// Thousands of documents that do not count come first.
#[test]
fn completes_after_many_documents_that_do_not_count() {
    let dir = temp_dir("after");
    let doc = |i: u64| DocInput {
        id: i + 1,
        status: if i < 5000 { "archived".into() } else { "open".into() },
        title: "cobalt".into(),
        ..DocInput::default()
    };
    let engine = index(&dir, &[(0..10_000).map(doc).collect()], &[]);
    let open = {
        let mut s = FilterSpec::default();
        s.exclude_statuses = Some(vec!["archived".into()]);
        s
    };
    assert_eq!(complete(&engine, "co", &open, 5), ["cobalt"]);
    engine.delete_batch_live(&(1..=5000).collect::<Vec<u64>>()).unwrap();
    assert_eq!(complete(&engine, "co", &FilterSpec::default(), 5), ["cobalt"]);
}

#[test]
fn completes_no_word_of_absurd_length() {
    let dir = temp_dir("long");
    let word = |n: usize| format!("{}ing", "ab".repeat(n));
    let docs = [30, 200].map(|n| DocInput { id: n as u64, title: word(n), ..DocInput::default() });
    let engine = index(&dir, &[docs.to_vec()], &[]);
    let of = |typed: &str| complete(&engine, typed, &FilterSpec::default(), 5);
    assert_eq!(of(&"ab".repeat(30)).len(), 2);
    // Each start of a word is looked up, so a very long one would keep a core busy.
    for typed in ["ab".repeat(40), word(1_000_000)] {
        assert_eq!(of(&typed), [""; 0]);
    }
}

#[test]
fn completes_words_whose_stem_starts_otherwise() {
    let dir = temp_dir("german");
    let german = IndexSchema { language: StemmerMode::German, ..IndexSchema::default() };
    let engine = TalonEngine::create_empty(&dir.0, german).unwrap();
    let title = "Häuser und Gärten".to_owned();
    engine.upsert_live(DocInput { id: 1, title, ..DocInput::default() }).unwrap();
    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        for (typed, want) in [("Hä", "häuser"), ("häuse", "häuser"), ("gär", "gärten")] {
            assert_eq!(complete(&engine, typed, &FilterSpec::default(), 5), [want], "{flush}");
        }
    }
}

/// A prefix, a part or a typo stands for words, and these are what is marked and explained.
#[test]
fn a_pattern_marks_and_explains_the_words_it_stands_for() {
    let dir = temp_dir("marks");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let doc = |id: u64, title: &str, body: &str| DocInput {
        id,
        title: title.into(),
        body: body.into(),
        ..DocInput::default()
    };
    engine
        .upsert_batch_live(vec![
            doc(1, "Red backpack", "Two Backpacks, one BACKPACK and a rucksack."),
            doc(2, "Blue backpack", "For hiking."),
            doc(3, "Lamp", "Nothing else."),
        ])
        .unwrap();
    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        for q in ["backpak~1", "backpa*", "*ackpac*"] {
            for include_docs in [false, true] {
                let query = q.to_owned();
                let asked = ParsedSearchRequest {
                    query,
                    highlight: true,
                    explain: include_docs,
                    include_docs,
                    ..ParsedSearchRequest::default()
                };
                let found =
                    engine.search(&asked.into_search_request(engine.mapper()).unwrap()).unwrap();
                let snippet = |id: u64| {
                    let hit = found.hits.iter().find(|h| h.id == id).unwrap();
                    (hit.snippet.clone().unwrap(), hit.explanation.clone())
                };
                let (first, explained) = snippet(1);
                let marked =
                    "Two <mark>Backpacks</mark>, one <mark>BACKPACK</mark> and a rucksack.";
                assert_eq!(first, marked, "{q}, {flush}");
                assert_eq!(snippet(2).0, "For hiking.", "{q}, {flush}");
                let titles = [1, 2].map(|id| {
                    let hit = found.hits.iter().find(|h| h.id == id).unwrap();
                    hit.highlighted_title.clone().unwrap()
                });
                let marked = ["Red <mark>backpack</mark>", "Blue <mark>backpack</mark>"];
                assert_eq!(titles, marked, "{q}, {flush}");
                assert_eq!(found.hits.len(), 2);
                assert_eq!(explained.is_some(), include_docs);
                if let Some(why) = explained {
                    assert_eq!(why.matched_fields, ["title", "text"], "{q}");
                    let terms: Vec<_> = why
                        .terms
                        .iter()
                        .map(|t| (t.term.as_str(), t.tf_title, t.tf_body))
                        .collect();
                    assert_eq!(terms, [("backpack", 1, 2)], "{q}");
                    let near = (why.base_score - why.total_score).abs() < why.total_score * 0.02;
                    assert!(near, "{q}, {flush}: {} of {}", why.base_score, why.total_score);
                }
            }
        }
    }
}

/// The scores of the words explained add up to that of the hit.
#[test]
fn an_explanation_counts_what_the_search_counts() {
    let dir = temp_dir("adds_up");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let texts = [
        ("cat", "bat"),
        ("bat", "cat"),
        ("car", "nothing"),
        ("one", "health healthy care"),
        ("two", "healthcare"),
        ("red mug", "cup"),
        ("red", "mug"),
    ];
    let docs = texts.iter().zip(1..).map(|(&(title, body), id)| DocInput {
        id,
        title: title.into(),
        body: body.into(),
        ..DocInput::default()
    });
    engine.upsert_batch_live(docs.collect()).unwrap();
    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        for (q, fields) in [
            ("@body cat~1", vec!["text"]),
            ("@title cat~1", vec!["title"]),
            ("@body *at*", vec!["text"]),
            ("@title ca*", vec!["title"]),
            ("*health* *care*", vec!["text"]),
            ("*health*|*care*", vec!["text"]),
            ("@title red | mug", vec!["title"]),
        ] {
            let query = q.to_owned();
            let asked = ParsedSearchRequest {
                query,
                explain: true,
                highlight: true,
                enable_proximity_boost: false,
                ..ParsedSearchRequest::default()
            };
            let found =
                engine.search(&asked.into_search_request(engine.mapper()).unwrap()).unwrap();
            assert!(found.hits.len() >= 2, "{q}");
            for hit in found.hits {
                let why = hit.explanation.unwrap();
                let off = (why.base_score - why.total_score).abs() / why.total_score;
                assert!(off < 0.02, "{q}, document {}, {flush}: {why:?}", hit.id);
                assert_eq!(why.matched_fields, fields, "{q}");
                if q == "@title cat~1" && hit.id == 2 {
                    assert_eq!(hit.highlighted_title.unwrap(), "<mark>bat</mark>");
                }
            }
        }
    }
}

#[test]
fn an_irregular_plural_finds_its_singular_and_the_other_way() {
    let dir = temp_dir("plurals");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let titles = ["The child sleeps", "Two children sleep", "Childish"];
    let docs = titles.iter().zip(1..).map(|(t, id)| DocInput {
        id,
        title: (*t).into(),
        ..DocInput::default()
    });
    engine.upsert_batch_live(docs.collect()).unwrap();
    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        for q in ["child", "Children", "\"child sleeps\"", "\"children sleep\""] {
            let query = q.to_owned();
            let asked = ParsedSearchRequest {
                query,
                highlight: true,
                sort_by: SortBy::IdAsc,
                ..ParsedSearchRequest::default()
            };
            let found =
                engine.search(&asked.into_search_request(engine.mapper()).unwrap()).unwrap();
            let ids: Vec<u64> = found.hits.iter().map(|h| h.id).collect();
            assert_eq!(ids, [1, 2], "{q}, {flush}");
            assert!(
                found.hits.iter().all(|h| h.highlighted_title.as_ref().unwrap().contains("<mark>")),
                "{q}"
            );
        }
    }
}

/// How rare a word is counts the documents of the customer alone, so what others have changes no
/// score, wherever the documents are and after some of them are deleted or replaced.
#[test]
fn a_customer_gets_the_scores_of_an_index_of_their_own() {
    let mut rng = Rng(91);
    let docs = corpus(&mut rng, 900, 12);
    let layouts = Layouts::of(&mut rng, 91, &docs);
    let (deleted, moved) = ([3, 4, 5, 6], [7, 8, 9, 10, 11]);
    let after: Vec<DocInput> = docs
        .iter()
        .filter(|d| !deleted.contains(&d.id))
        .map(|d| {
            let to = if moved.contains(&d.id) { (d.tenant_id + 1) % 3 } else { d.tenant_id };
            DocInput { tenant_id: to, ..d.clone() }
        })
        .collect();
    let theirs = |docs: &[DocInput], customer: u32| -> Vec<DocInput> {
        docs.iter().filter(|d| d.tenant_id == customer).cloned().collect()
    };
    let own = |name: &str, docs: &[DocInput]| {
        [0, 1, 2].map(|c| {
            let dir = temp_dir(&format!("own_{name}_{c}"));
            let eng = index(&dir, &[theirs(docs, c)], &[]);
            (eng, dir)
        })
    };
    let typed = ["queue", "leaving nurses", "leave AND policy", "\"run queue\"", "\"care die\"~4"];
    let mut compare = |places: &[(&str, &TalonEngine)], own: &[(TalonEngine, TempDir); 3]| {
        for i in 0..240 {
            let customer = rng.below(3) as u32;
            let mut req = request(&mut rng);
            if i % 2 == 0 {
                req.query = parse_query(typed[i / 2 % typed.len()], 1).query;
            }
            (req.sort_by, req.exclude_terms) = (SortBy::Relevance, Vec::new());
            req.filter = {
                let mut s = FilterSpec::default();
                s.year_min = [None, Some(2021)][i % 2];
                s
            };
            let run = |eng: &TalonEngine, req: &SearchRequest| -> Vec<(u64, u32)> {
                eng.search(req).unwrap().hits.iter().map(|h| (h.id, h.score.to_bits())).collect()
            };
            let want = run(&own[customer as usize].0, &req);
            if i % 4 < 2 {
                req.filter.tenant_id = Some(customer);
            } else {
                req.filter.tenant_ids = Some(vec![customer; 1 + i % 2]);
            }
            for (place, eng) in places {
                assert_eq!(run(eng, &req), want, "{place}: {req:?}");
            }
            req.explain = true;
            for h in places[0].1.search(&req).unwrap().hits {
                let why = h.explanation.unwrap();
                assert!((why.total_score - h.score).abs() < 1e-3, "{why:?}");
            }
        }
    };
    let places = layouts.engines.each_ref().map(|(name, eng)| (*name, eng));
    compare(&places, &own("before", &docs));

    // Segments count deleted documents until they are merged, memory never does.
    for (_, eng) in &places[3..5] {
        eng.delete_batch_live(&deleted).unwrap();
        eng.upsert_batch_live(after.iter().filter(|d| moved.contains(&d.id)).cloned().collect())
            .unwrap();
    }
    places[4].1.compact(1).unwrap();
    compare(&places[3..5], &own("after", &after));
}

/// A sync deletes exactly the documents that its scope allows and that it did not get, wherever
/// they are, and none that were replaced by one outside its scope.
#[test]
fn a_sync_deletes_only_in_its_scope() {
    let texts = |list: &[&str]| Some(list.iter().map(|&s| s.to_owned()).collect::<Vec<_>>());
    let all = FilterSpec::default;
    let scopes = [
        all(),
        {
            let mut s = all();
            s.tenant_id = Some(1);
            s
        },
        {
            let mut s = all();
            s.tenant_id = Some(9);
            s
        },
        {
            let mut s = all();
            s.tenant_ids = Some(vec![0, 2]);
            s
        },
        {
            let mut s = all();
            s.tenant_ids = Some(Vec::new());
            s
        },
        {
            let mut s = all();
            s.status = Some("draft".into());
            s
        },
        {
            let mut s = all();
            s.statuses = texts(&["active", "none"]);
            s.year_max = Some(2022);
            s
        },
        {
            let mut s = all();
            s.exclude_statuses = texts(&["active"]);
            s
        },
        {
            let mut s = all();
            s.exclude_statuses = texts(&["active", "draft"]);
            s
        },
        {
            let mut s = all();
            s.exclude_categories = texts(&["none"]);
            s
        },
        {
            let mut s = all();
            s.tenant_id = Some(2);
            s.exclude_categories = texts(&["memo"]);
            s
        },
        {
            let mut s = all();
            s.category = Some("form".into());
            s.year_min = Some(2021);
            s
        },
    ];
    for (n, scope) in scopes.iter().enumerate() {
        let mut rng = Rng(300 + n as u64);
        let docs = corpus(&mut rng, 240, 12);
        let (saved, live) = docs.split_at(180);
        let dir = temp_dir(&format!("sync_scope_{n}"));
        let eng = index(&dir, &split(&mut rng, saved, 3), live);
        // 1 to 30 are replaced, most by one elsewhere; 31 to 40 and 200 to 204 are deleted.
        let moved = corpus(&mut rng, 30, 12);
        eng.upsert_batch_live(moved.clone()).unwrap();
        let gone = |id: u64| (31..=40).contains(&id) || (200..=204).contains(&id);
        eng.delete_batch_live(&(1..=240).filter(|&id| gone(id)).collect::<Vec<_>>()).unwrap();
        let mut left: BTreeMap<u64, DocInput> =
            docs.into_iter().filter(|d| !gone(d.id)).map(|d| (d.id, d)).collect();
        left.extend(moved.into_iter().map(|d| (d.id, d)));

        let sent = |d: &DocInput| scope.matches_doc(d) && d.id % 3 == 0;
        let token = eng.sync_begin(scope.clone()).unwrap();
        eng.sync_put(&token, left.values().filter(|d| sent(d)).cloned().collect()).unwrap();
        let report = eng.sync_commit(&token, true).unwrap();
        let before = left.len();
        left.retain(|_, d| !scope.matches_doc(d) || sent(d));
        assert_eq!(report.deleted, before - left.len(), "{scope:?}");
        for id in 1..=240 {
            assert_eq!(
                eng.get_doc(id).unwrap().is_some(),
                left.contains_key(&id),
                "{id} {scope:?}"
            );
        }
    }
}

/// Opening an index reads its log on several cores. What was written, replaced and deleted must
/// still take effect in the order it was written.
#[test]
fn the_log_is_read_in_the_order_it_was_written() {
    let mut rng = Rng(23);
    let dir = temp_dir("log_order");
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let mut left: BTreeMap<u64, DocInput> = BTreeMap::new();
    // 5,000 changes of 700 documents, so that most are changed several times within one part.
    for doc in corpus(&mut rng, 5_000, 40) {
        let id = 1 + doc.id * 7_919 % 700;
        if rng.below(4) == 0 {
            eng.delete_batch_live(&[id]).unwrap();
            left.remove(&id);
        } else {
            let doc = DocInput { id, ..doc };
            eng.upsert_batch_live(vec![doc.clone()]).unwrap();
            left.insert(id, doc);
        }
    }
    let answers = |eng: &TalonEngine| -> Vec<Vec<(u64, u32)>> {
        let of = |q: &str| {
            let found = eng.search(&parse_query(q, 1_000)).unwrap().hits;
            found.iter().map(|h| (h.id, h.score.to_bits())).collect()
        };
        ["queue", "leaving nurses", "\"run queue\"", "polic*"].map(of).to_vec()
    };
    let before = answers(&eng);
    assert!(before.iter().any(|hits| hits.len() > 50));
    drop(eng);

    let eng = TalonEngine::open(&dir.0).unwrap();
    assert_eq!(eng.l0_len(), left.len());
    for id in 1..=700 {
        assert_eq!(
            eng.get_doc(id).unwrap().map(|d| d.body),
            left.get(&id).map(|d| d.body.clone()),
            "{id}"
        );
    }
    assert_eq!(answers(&eng), before);
}

/// A merge reads each document from its old place when it writes the new one. Every text must end
/// up with its own document, also where the order takes from several segments by turns.
#[test]
fn a_merge_keeps_every_document_whole() {
    let mut rng = Rng(61);
    let mut docs = corpus(&mut rng, 3_000, 40);
    for d in &mut docs {
        d.title = format!("{} n{}", d.title, d.id);
        d.key = format!("key {}", d.id);
        d.extra = format!("{{\"n\":{}}}", d.id);
    }
    let dir = temp_dir("merge_whole");
    let eng = index(&dir, &split(&mut rng, &docs, 5), &[]);
    let mut left: BTreeMap<u64, DocInput> = docs.iter().map(|d| (d.id, d.clone())).collect();
    // Newer copies, some of another customer, in memory and in a segment of their own.
    for flush in [true, false] {
        let newer: Vec<DocInput> = corpus(&mut rng, 400, 40)
            .into_iter()
            .map(|d| DocInput { id: 1 + rng.below(3_000) as u64, ..d })
            .map(|d| (d.id, d))
            .collect::<BTreeMap<_, _>>()
            .into_values()
            .collect();
        left.extend(newer.iter().map(|d| (d.id, d.clone())));
        eng.upsert_batch_live(newer).unwrap();
        if flush {
            eng.flush_l0(1).unwrap();
        }
    }
    let gone: Vec<u64> = (1..=3_000).filter(|id| id % 11 == 0).collect();
    eng.delete_batch_live(&gone).unwrap();
    left.retain(|id, _| id % 11 != 0);

    for threads in [1, 7] {
        eng.compact(threads).unwrap();
        assert_eq!((eng.segment_count(), eng.l0_len()), (1, 0));
        for id in 1..=3_000 {
            let (got, want) = (eng.get_doc(id).unwrap(), left.get(&id));
            assert_eq!(serde_json::to_value(&got).unwrap(), serde_json::to_value(want).unwrap());
            let unseen = |d: &DocInput| (d.key.clone(), d.extra.clone());
            assert_eq!(got.as_ref().map(unseen), want.map(unseen), "{id}");
        }
        // Merged again from what the first merge wrote, with one document more.
        let one = DocInput {
            id: 5_000 + threads as u64,
            title: "one more".into(),
            ..DocInput::default()
        };
        eng.upsert_batch_live(vec![one]).unwrap();
    }
}

/// Words that nearly every document has are read another way than rare ones, and so are all documents.
#[test]
fn counts_and_orders_of_common_words_come_from_the_documents() {
    // How many of 1,000 documents have each word.
    const WORDS: [(&str, usize); 6] =
        [("every", 1_000), ("most", 975), ("half", 500), ("tenth", 100), ("rare", 5), ("none", 0)];
    let mut rng = Rng(11);
    let doc = |rng: &mut Rng, id: u64| DocInput {
        id,
        tenant_id: [rng.below(3), rng.below(900)][rng.below(2)] as u32,
        category: rng.pick(&["", "memo", "form"]).to_owned(),
        status: rng.pick(&["", "active", "draft"]).to_owned(),
        year: [0, 2020, 2021, 2022][rng.below(4)],
        body: WORDS
            .iter()
            .map(|(word, share)| match rng.below(1_000) {
                n if n < *share => format!("{word} ").repeat(1 + n % 3),
                _ => String::new(),
            })
            .collect(),
        ..DocInput::default()
    };
    // In one segment IDs are in the order of the documents, in the others not.
    let docs: Vec<DocInput> = (1..=2_000).map(|id| doc(&mut rng, id)).collect();
    let same = |d: &DocInput| DocInput { tenant_id: 1, status: "active".into(), ..d.clone() };
    for (name, docs, parts, live) in [
        ("common_rising", docs.iter().map(same).collect(), 1, 0),
        ("common_one", docs.clone(), 1, 0),
        ("common_several", docs.clone(), 5, 700),
        ("common_memory", docs.clone(), 1, 1_990),
    ] {
        let dir = temp_dir(name);
        let (saved, in_memory) = docs.split_at(docs.len() - live);
        let eng = index(&dir, &split(&mut rng, saved, parts), in_memory);
        let mut now: BTreeMap<u64, DocInput> = docs.iter().map(|d| (d.id, d.clone())).collect();
        for change in ["none", "some", "on disk"] {
            match change {
                "none" => {}
                "some" => {
                    for _ in 0..300 {
                        let id = 1 + rng.below(docs.len()) as u64;
                        if rng.below(2) == 0 {
                            eng.delete_live(id).unwrap();
                            now.remove(&id);
                        } else {
                            let d = doc(&mut rng, id);
                            eng.upsert_live(d.clone()).unwrap();
                            now.insert(id, d);
                        }
                    }
                }
                _ => drop(eng.flush_l0(1).unwrap()),
            }
            for _ in 0..100 {
                let mut words: Vec<String> =
                    (0..rng.below(4)).map(|_| WORDS[rng.below(6)].0.to_owned()).collect();
                words.dedup();
                let without = (rng.below(4) == 0).then(|| WORDS[2 + rng.below(4)].0.to_owned());
                let filter = match rng.below(6) {
                    0 => {
                        let mut s = FilterSpec::default();
                        s.tenant_id = Some(1);
                        s
                    }
                    1 => {
                        let mut s = FilterSpec::default();
                        s.status = Some("active".into());
                        s
                    }
                    2 => {
                        let mut s = FilterSpec::default();
                        s.exclude_categories = Some(vec!["memo".into()]);
                        s.year_min = Some(2020);
                        s
                    }
                    _ => FilterSpec::default(),
                };
                let query = if words.is_empty() {
                    QueryKind::MatchAll
                } else {
                    let (field_mask, highlight) = (FieldMask::All, false);
                    let terms = words.clone();
                    QueryKind::Terms { terms, require_all: false, field_mask, highlight }
                };
                let sort_by = [SortBy::YearDesc, SortBy::YearAsc, SortBy::IdAsc, SortBy::IdDesc]
                    [rng.below(4)];
                let req = SearchRequest {
                    query,
                    filter,
                    sort_by,
                    exclude_terms: without.iter().cloned().collect(),
                    limit: [1, 10, 1_000][rng.below(3)],
                    need_facets: true,
                    ..SearchRequest::default()
                };
                let has = |d: &DocInput, word: &String| d.body.contains(word.as_str());
                let mut want: Vec<&DocInput> = now
                    .values()
                    .filter(|d| words.is_empty() || words.iter().any(|w| has(d, w)))
                    .filter(|d| !without.iter().any(|w| has(d, w)) && req.filter.matches_doc(d))
                    .collect();
                let what = format!("{name} {change}: {req:?}");
                let found = eng.search(&req).unwrap();
                assert_eq!(found.total_hits, want.len() as u64, "{what}");
                let facets = found.facets.as_ref().unwrap();
                let counts = |of: fn(&DocInput) -> String| {
                    let mut n = BTreeMap::<String, u64>::new();
                    for d in &want {
                        *n.entry(of(d)).or_default() += 1;
                    }
                    n.remove("");
                    n.remove("0");
                    n
                };
                let text =
                    |of: &[(u32, u64)]| of.iter().map(|(k, n)| (k.to_string(), *n)).collect();
                assert_eq!(counts(|d| d.tenant_id.to_string()), text(&facets.tenants), "{what}");
                assert_eq!(counts(|d| d.year.to_string()), text(&facets.years), "{what}");
                assert_eq!(
                    counts(|d| d.status.clone()).into_iter().collect::<Vec<_>>(),
                    facets.statuses
                );
                assert_eq!(
                    counts(|d| d.category.clone()).into_iter().collect::<Vec<_>>(),
                    facets.categories
                );
                assert!(facets.tenants.is_sorted_by_key(|t| t.0), "{what}");
                match sort_by {
                    SortBy::YearDesc => want.sort_by_key(|d| std::cmp::Reverse(d.year)),
                    SortBy::YearAsc => want.sort_by_key(|d| d.year),
                    SortBy::IdDesc => want.reverse(),
                    _ => {}
                }
                let ids = |found: &SearchResponse| -> Vec<(u64, u32)> {
                    found.hits.iter().map(|h| (h.id, h.score.to_bits())).collect()
                };
                let want: Vec<_> =
                    want.iter().take(req.limit).map(|d| (d.id, 1f32.to_bits())).collect();
                assert_eq!(ids(&found), want, "{what}");
                // By score, the page is the same with and without the counts.
                let ranked = SearchRequest { sort_by: SortBy::Relevance, ..req };
                let page = SearchRequest { need_facets: false, ..ranked.clone() };
                assert_eq!(
                    ids(&eng.search(&ranked).unwrap()),
                    ids(&eng.search(&page).unwrap()),
                    "{what}"
                );
            }
        }
    }
}
