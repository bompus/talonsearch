//! Tests that a search sees an index as it was at one moment, whatever is written while it runs.

use crate::clock::Clock;
use crate::doc::{CompleteRequest, DocInput, FilterSpec, SortBy};
use crate::parser::parse_query;
use crate::query::{complete, execute_search_multi, Part};
use crate::{
    DocMapper, EngineCore, EngineSnapshot, FieldKind, IndexSchema, SearchRequest, TalonEngine,
};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// With own fields, which have to be read as of the same moment.
fn schema() -> IndexSchema {
    let filters = [("color", FieldKind::Text), ("price", FieldKind::Number)].into();
    IndexSchema { filters, disk_order: vec!["color".into()], ..IndexSchema::default() }
}

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn index(name: &str) -> (TalonEngine, Dir) {
    let dir = std::env::temp_dir().join(format!("talon_views_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    (TalonEngine::create_empty(&dir, schema()).unwrap(), Dir(dir))
}

/// Of each round every document has words that no other round has, and all have some in common.
fn docs(ids: std::ops::Range<u64>, round: u32) -> Vec<DocInput> {
    let word = ["kettle", "saucer", "ladle", "teapot", "goblet"][round as usize % 5];
    ids.map(|id| DocInput {
        id,
        tenant_id: (id % 2) as u32 + round % 2,
        status: format!("status{round}"),
        category: format!("category{}", id % 3),
        year: 2000 + round,
        code: "EVERY".into(),
        title: format!("{word}s round{round}"),
        // New colors with each round, and ones that come back.
        extra: format!(
            r#"{{"color": ["c{}", "r{round}"], "price": {}}}"#,
            id % 3,
            u64::from(round) + id
        ),
        body: format!("some {word} text {}", "again ".repeat((id % 4) as usize)),
        ..DocInput::default()
    })
    .collect()
}

/// What each kind of search finds, with documents, scores, counts and completions.
fn everything(s: &EngineSnapshot) -> Vec<String> {
    let schema = schema();
    let own = |filter| DocMapper::new(&schema).read_filter(filter).unwrap();
    let one = FilterSpec { tenant_id: Some(1), ..FilterSpec::default() };
    let typed = ["every", "kettle", "saucer", "kett*", "sauc*", "*ettl*", "*auce*", "round*"];
    let more = [
        "kettel~1",
        "saucre~1",
        "\"some kettle text\"",
        "\"some saucer text\"",
        "every -kettle",
        "kettle AND round0",
        "saucer AND round1",
        "*ettl* AND *ound*",
        "",
    ];
    let asked = json!({ "sort": ["-color", "price"], "facets": ["color", { "field": "price", "buckets": [5, 20] }] });
    let asked = DocMapper::new(&schema).read_search(asked);
    let (facets, sort) = (asked.facets, asked.sort);
    let mut out = Vec::new();
    for q in typed.iter().chain(&more) {
        for (filter, sort_by) in [
            (FilterSpec::default(), SortBy::Relevance),
            (FilterSpec::default(), SortBy::YearDesc),
            (one.clone(), SortBy::Relevance),
            (own(json!({ "color": ["r1", "c2"], "price": { "min": 3 } })), SortBy::Relevance),
            (own(json!({ "color": { "not": "c1" } })), SortBy::IdDesc),
        ] {
            let req = SearchRequest {
                filter,
                sort_by,
                need_exact_total: true,
                need_facets: true,
                facets: facets.clone(),
                include_docs: true,
                correct_typos: true,
                suggest_spelling: true,
                ..parse_query(q, 50)
            };
            let sorted = SearchRequest { sort: sort.clone(), ..req.clone() };
            let r =
                execute_search_multi(&s.segments, &s.tombstones, &s.l0, &schema, &sorted, false);
            out.push(format!("{q} sorted {:?} {r:?}", req.filter));
            let r = execute_search_multi(&s.segments, &s.tombstones, &s.l0, &schema, &req, false);
            out.push(format!("{q} {:?} {r:?}", req.filter));
        }
    }
    for q in ["kett", "sauc", "rou", "some ke", "some sa"] {
        let found = complete(
            &[Part::new(None, &s.segments, &s.tombstones, &s.l0, &Clock::new(Some(0), None))],
            &schema,
            &CompleteRequest::new(q).q,
            &FilterSpec::default(),
            9,
        );
        out.push(format!("{q} {found:?}"));
    }
    let held: Vec<_> = (0..40).map(|id| EngineCore::get_doc_in_snap(s, id)).collect();
    out.push(format!("{held:?} {}", s.l0.len() + s.meta.doc_count as usize));
    out
}

fn assert_same(s: &EngineSnapshot, before: &[String], when: &str) {
    for (now, before) in everything(s).iter().zip(before) {
        assert_eq!(now, before, "{when}");
    }
}

/// The steps of a search can be far apart. Each of them has to find what the first one did.
#[test]
fn a_search_that_began_does_not_see_later_writes() {
    let (eng, _dir) = index("began");
    // Some in a segment, some only in memory, some in both.
    eng.ingest_segment_from_docs(&docs(0..20, 0), 1).unwrap();
    eng.upsert_batch_live(docs(10..30, 0)).unwrap();
    let mut kept: Vec<(Arc<EngineSnapshot>, Vec<String>, String)> = Vec::new();
    let mut keep = |eng: &TalonEngine, step: &str| {
        let s = eng.snap.load_full();
        for (old, before, began) in &kept {
            assert_same(old, before, &format!("began {began}, now {step}"));
        }
        let now = everything(&s);
        kept.push((s, now, step.to_owned()));
    };
    keep(&eng, "at the start");
    eng.upsert_batch_live(docs(0..30, 1)).unwrap();
    keep(&eng, "after all were replaced");
    eng.delete_batch_live(&(5..15).collect::<Vec<_>>()).unwrap();
    keep(&eng, "after some were deleted");
    // A flush, with writes before, during and after it.
    eng.split_l0().unwrap();
    keep(&eng, "after the tables were split");
    eng.upsert_batch_live(docs(0..25, 2)).unwrap();
    keep(&eng, "after a write during the flush");
    eng.delete_batch_live(&[1, 2, 26, 27]).unwrap();
    keep(&eng, "after a deletion during the flush");
    eng.flush_l0(1).unwrap();
    keep(&eng, "after the flush");
    eng.upsert_batch_live(docs(0..35, 3)).unwrap();
    keep(&eng, "after a write that follows the flush");
    eng.compact(1).unwrap();
    keep(&eng, "after a merge");
    eng.upsert_batch_live(docs(3..4, 4)).unwrap();
    keep(&eng, "at the end");
}

/// A reader that has fallen behind takes up many writes in several steps.
#[test]
fn a_live_reader_shows_whole_writes_only() {
    let (eng, dir) = index("behind");
    eng.upsert_batch_live(docs(0..100, 0)).unwrap();
    let reader = Arc::new(TalonEngine::open_read_only_live(&dir.0).unwrap());
    for round in 1..=60 {
        eng.upsert_batch_live(docs(0..100, round)).unwrap();
    }
    // Searches that have begun, and go on between the steps.
    let (snap, steps) = (reader.snap.load_full(), Arc::new(AtomicU32::new(0)));
    let before = everything(&snap);
    let (at_step, counted) = (Arc::clone(&snap), Arc::clone(&steps));
    let was = before.clone();
    crate::memtable::between_steps(Some(Box::new(move || {
        counted.fetch_add(1, Ordering::Relaxed);
        assert_same(&at_step, &was, "between two steps");
    })));
    let found = reader.search(&parse_query("every", 200)).unwrap();
    crate::memtable::between_steps(None);
    assert!(steps.load(Ordering::Relaxed) >= 5);
    assert_same(&snap, &before, "after the last step");
    assert_eq!(found.hits.len(), 100);
    let titles = found.hits.iter().map(|h| reader.get_doc(h.id).unwrap().unwrap().year);
    assert!(titles.into_iter().all(|year| year == 2060));
}
