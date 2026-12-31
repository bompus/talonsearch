//! Ends searches at every look at the clock once. A stopped search says why and leaves nothing behind.

use super::combined_tests::{Random, World};
use super::many::StemList;
use super::HitPages;
use crate::clock::{is_search_timeout, is_search_too_large, Clock};
use crate::doc::{
    CompleteRequest, DocInput, FieldWeights, FilterSpec, SearchHit, SearchRequest, SearchResponse,
    SortBy,
};
use crate::memtable::COUNTED;
use crate::parser::parse_query;
use crate::schema::{IndexSchema, StemmerMode};
use crate::several::SeveralIndexes;
use crate::{is_damaged, Deadline, SearchBody, TalonEngine};
use serde_json::{json, Value};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;

/// Unless it is asked for exactly, threads that skip documents count more or fewer each time.
fn answer(req: &SearchRequest, mut found: SearchResponse) -> io::Result<String> {
    if !req.need_exact_total {
        found.total_hits = found.total_hits.min(1);
    }
    Ok(serde_json::to_string(&found)?)
}

type Way<'a> = Box<dyn Fn(Deadline) -> io::Result<String> + 'a>;

fn all_pages(
    engine: &TalonEngine,
    (mut hits, mut more): (Vec<SearchHit>, Option<HitPages>),
) -> io::Result<String> {
    while let Some(rest) = more {
        let (page, after) = engine.next_hits(rest)?;
        hits.extend(page);
        more = after;
    }
    Ok(serde_json::to_string(&hits)?)
}

/// Every way to ask for `req`. The answer is a text that has all of it.
fn ways<'a>(engine: &'a TalonEngine, req: &SearchRequest) -> Vec<Way<'a>> {
    let timed = {
        let req = req.clone();
        move |deadline| SearchRequest { deadline: Some(deadline), ..req.clone() }
    };
    let with = |ask: fn(&TalonEngine, SearchRequest) -> io::Result<String>| {
        let timed = timed.clone();
        Box::new(move |deadline| ask(engine, timed(deadline))) as Box<dyn Fn(_) -> _>
    };
    vec![
        with(|engine, req| answer(&req, engine.search(&req)?)),
        with(|engine, req| {
            let mut found = engine.search_ids(&req, None)?;
            let mut out = Vec::new();
            while found.write_json(&mut out, usize::MAX)? {}
            Ok(String::from_utf8_lossy(&out).into_owned())
        }),
        with(|engine, req| Ok(serde_json::to_string(&engine.first_hits(req, None)?.0)?)),
        with(|engine, req| {
            let both = SeveralIndexes::new(vec![("a", engine), ("b", engine)]).unwrap();
            answer(&req, both.search(&req)?)
        }),
        // Page by page, with the scores of hits in another order, and in the order of a key.
        with(|engine, req| {
            let req = SearchRequest { need_scores: true, ..req };
            all_pages(engine, engine.first_hits(req, None)?)
        }),
        with(|engine, req| {
            let key = |hit: &SearchHit| format!("{:03}", hit.id % 1_000);
            all_pages(engine, engine.first_hits_by(engine.state()?, req, &key, true)?)
        }),
    ]
}

fn asked() -> Vec<SearchRequest> {
    let mut out: Vec<SearchRequest> = [
        "mug",
        "mug policy leave",
        "mug AND policy",
        "\"paid leave\"",
        "\"paid leave\"~3 -mug",
        "@title mug policy",
        "@(title,code) mug policy",
        "po*",
        "*ea*",
        "*ea* *le*",
        "*ea* OR *ab*",
        "policx~1",
        "policxx~2",
        "mug | policy | leave | paid",
        "\"*ave lea*\"",
        "(mug OR po*) AND leave -(red \"paid leave\")",
        "*",
        "policx leave",
        "nothing absent",
    ]
    .iter()
    .map(|q| parse_query(q, 10))
    .collect();
    let random = &mut Random(31);
    out.extend((0..30).map(|_| random.request()));
    let sorts = [SortBy::Relevance, SortBy::YearDesc, SortBy::IdAsc];
    for (n, req) in out.iter_mut().enumerate() {
        req.query.set_highlight(n % 2 == 0);
        req.explain = n % 3 == 0;
        req.need_facets = n % 4 == 1;
        req.need_exact_total = n % 3 == 1;
        req.sort_by = sorts[n % 7 % 3];
        req.include_docs = n % 5 == 0;
        req.allow_typos = n % 4 == 3;
        req.suggest_spelling = n % 4 == 0;
    }
    out.retain(|req| req.check_size().is_ok());
    out
}

/// Ends each of the searches at many looks, one after another, in every way to ask for it. The answers after that
/// are those of `fresh`, where none was ended. Gives how often one was ended, and the most looks of one.
fn stop_at_looks(engine: &TalonEngine, fresh: &TalonEngine, asked: &[SearchRequest]) -> (u64, u64) {
    let more = std::env::var("MORE").map_or(1, |m| m.parse().unwrap());
    let (mut stops, mut most) = (0, 0);
    for req in asked {
        let text = || format!("{req:?}");
        let mut answered = 0;
        for (n, (way, of_fresh)) in ways(engine, req).iter().zip(ways(fresh, req)).enumerate() {
            // One index and several take another `after`.
            let want = of_fresh(Deadline::default());
            let Ok(want) = want.inspect_err(|e| assert!(!req.after.is_empty(), "{e} {}", text()))
            else {
                continue;
            };
            answered += 1;
            let (never, looks) = Deadline::at_look(u64::MAX);
            assert_eq!(way(never).unwrap(), want, "way {n} {}", text());
            let count = looks.count.load(Relaxed);
            most = most.max(count);
            // The first and the last ones, and some of the others.
            let step = (count / (12 * more)).max(1) as usize;
            for at in (0..count).step_by(step).chain(count.saturating_sub(3)..count) {
                let (deadline, looks) = Deadline::at_look(at);
                match way(deadline) {
                    Err(e) => assert!(is_search_timeout(&e), "way {n} look {at}: {e} {}", text()),
                    // Threads that search at the same time can save each other some looks.
                    Ok(found) => {
                        assert!(looks.count.load(Relaxed) <= at, "way {n} look {at} {}", text());
                        assert_eq!(found, want);
                    }
                }
                stops += 1;
                let again = way(Deadline::default()).unwrap();
                assert_eq!(again, want, "way {n} after {at} {}", text());
            }
        }
        assert!(answered > 0, "{}", text());
    }
    (stops, most)
}

#[test]
fn a_search_stopped_at_any_look_leaves_nothing_behind() {
    let make = || World::new(6, StemmerMode::English, 5, 60, 80);
    let (world, fresh) = (make(), make());
    let (stops, most) = stop_at_looks(&world.engine, &fresh.engine, &asked());
    assert!(stops > 1_500 && most > 100, "{stops} {most}");
    // No lock is held, and what is written now is found.
    for world in [&world, &fresh] {
        let doc = DocInput { id: 9_999, body: "mug later".into(), ..DocInput::default() };
        world.engine.upsert_batch_live(vec![doc]).unwrap();
        world.engine.flush_l0(1).unwrap();
    }
    for req in asked() {
        for (way, of_fresh) in ways(&world.engine, &req).iter().zip(ways(&fresh.engine, &req)) {
            assert_eq!(way(Deadline::default()).unwrap(), of_fresh(Deadline::default()).unwrap());
        }
    }
}

/// An index whose documents have own fields of every kind, with few and with many values.
struct Own {
    dir: PathBuf,
    engine: TalonEngine,
}

impl Drop for Own {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Own {
    /// `segments` of `each` documents, and as many in memory.
    fn new(name: &str, segments: u64, each: u64) -> Self {
        let dir = std::env::temp_dir().join(format!("talon_stop_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema = json!({
            "fields": {
                "id": "id", "title": "title", "body": "text", "code": "code", "color": "filter",
                "name": "filter", "tags": "filter", "price": "number", "sizes": "number", "made": "date"
            }
        });
        let engine =
            TalonEngine::create_empty(&dir, serde_json::from_value(schema).unwrap()).unwrap();
        let count = (segments + 1) * each;
        let doc = |n: u64| {
            let capital = if n % 2 == 0 { "N" } else { "n" };
            let mut doc = json!({
                // No order of the documents is that of the IDs.
                "id": 1 + n * 7 % count,
                "title": "mug",
                "body": (["policy leave", "paid leave", ""][n as usize % 3]),
                "code": format!("kode{n}"),
                "color": (["red", "Blue", "blue", "green"][n as usize % 4]),
                "name": format!("{capital}ame {}", n % (each * 2)),
                "tags": [format!("tag {}", n % 90), format!("Tag {}", n % 71)],
                "sizes": [n % 50, 50 + n % 40],
                "made": format!("{}-0{}-11T0{}:00:00Z", 1900 + n % 120, 1 + n % 9, n % 10),
            });
            // Prices of which no table is made, and some without one.
            if n % 9 > 0 {
                doc["price"] = json!((n * 7919 % 100_003) as f64 * 1e6 + 0.25);
            }
            doc
        };
        for part in 0..=segments {
            if part > 0 {
                engine.flush_l0(1).unwrap();
            }
            let docs: Vec<Value> = (part * each..(part + 1) * each).map(doc).collect();
            engine.upsert(engine.mapper().docs_from_value(docs.into()).unwrap()).unwrap();
        }
        Self { dir, engine }
    }

    fn request(&self, typed: &str, more: &Value) -> SearchRequest {
        let mut asked = more.clone();
        asked["q"] = typed.into();
        let asked: SearchBody = serde_json::from_value(asked).unwrap();
        asked.into_search_request(self.engine.mapper()).unwrap()
    }
}

#[test]
fn a_search_of_own_fields_stopped_at_any_look_leaves_nothing_behind() {
    // Below four, one thread goes through the segments of an index.
    for segments in [2, 4] {
        let make = |name| Own::new(&format!("{name}{segments}"), segments, 40);
        let (own, fresh) = (make("own"), make("fresh"));
        let mut asked = Vec::new();
        for (n, more) in [
            json!({ "filter": { "color": "blue", "tags": { "not": "tag 5" } } }),
            json!({ "filter": { "name": ["Name 4", "name 7", "Name 90"], "price": { "min": 5 } } }),
            json!({ "filter": { "tags": { "all": ["tag 7", "Tag 7"] }, "sizes": [1, 3, 5, 7, 9, 60] } }),
            json!({ "filter": { "color": { "not": ["red", "blue"] } }, "sort": "-id" }),
            json!({ "filter": { "color": "blue", "any": [{ "tags": "tag 1" }, { "price": { "min": 5e9 } }, { "tags": { "not": "tag 5" } }] } }),
            json!({ "facets": ["color", "name", "tags", "price", "sizes"] }),
            json!({ "facets": ["color", { "field": "made", "every": "month" }], "filter": { "color": "red" } }),
            json!({ "facets": [{ "field": "price", "buckets": [10, 1e9] }, { "field": "sizes", "limit": 2 }] }),
            json!({ "sort": ["color", "name", "id"], "limit": 7 }),
            json!({ "sort": ["-name"], "limit": 30, "explain": true }),
            json!({ "sort": ["-tags", "price"], "limit": 90, "facets": ["tags"] }),
            json!({ "sort": ["color"], "offset": 5, "limit": 4 }),
            json!({ "sort": ["-price", "-id"], "after": [5e9, 40], "limit": 20 }),
            json!({ "sort": ["name", "id"], "after": ["name 31", 12, 1], "limit": 20 }),
            json!({ "sort": ["-id"], "after": [70], "limit": 20 }),
        ]
        .iter()
        .enumerate()
        {
            asked.push(own.request(["mug", "*", "mug -policy"][n % 3], more));
        }
        asked.extend(
            ["kode12x~2", "mug | leave | paid | kode3"].map(|q| own.request(q, &json!({}))),
        );
        let (stops, most) = stop_at_looks(&own.engine, &fresh.engine, &asked);
        assert!(stops > 500 && most > 100, "{stops} {most}");
        // No lock is held, and what is written now is found.
        for own in [&own, &fresh] {
            let new = json!([{ "id": 9_999, "title": "mug", "color": "blue", "tags": "tag 1" }]);
            own.engine.upsert(own.engine.mapper().docs_from_value(new).unwrap()).unwrap();
            own.engine.flush_l0(1).unwrap();
        }
        for req in &asked {
            for (way, of_fresh) in ways(&own.engine, req).iter().zip(ways(&fresh.engine, req)) {
                let ask = |way: &Way<'_>| way(Deadline::default()).map_err(|e| e.to_string());
                assert_eq!(ask(way), ask(&of_fresh));
            }
        }
    }
}

/// Counts, orders and filters look at every document or at every value.
#[test]
fn own_fields_of_many_documents_have_looks_in_them() {
    const DOCS: u64 = 3_000;
    let names: Vec<String> = (0..DOCS).map(|n| format!("Name {n}")).collect();
    let numbers: Vec<u64> = (0..DOCS).map(|n| n * 3).collect();
    let asked = [
        ("filter on many texts", json!({ "filter": { "name": names } })),
        ("filter on many numbers", json!({ "filter": { "price": numbers } })),
        ("all of several", json!({ "filter": { "tags": { "all": ["tag 7", "Tag 7"] } } })),
        ("filter on a range", json!({ "filter": { "price": { "min": 7 } } })),
        ("not a color", json!({ "filter": { "color": { "not": "red" } } })),
        ("count of few texts", json!({ "facets": ["color"] })),
        ("count of many texts", json!({ "facets": ["name"] })),
        ("count of several texts", json!({ "facets": ["tags"] })),
        ("count of many numbers", json!({ "facets": ["price"] })),
        ("count of several numbers", json!({ "facets": ["sizes"] })),
        ("count of buckets", json!({ "facets": [{ "field": "price", "buckets": [5, 1e9] }] })),
        ("count of months", json!({ "facets": [{ "field": "made", "every": "month" }] })),
        ("order of few texts", json!({ "sort": ["color"] })),
        ("order of many texts", json!({ "sort": ["name"] })),
        ("order of several texts", json!({ "sort": ["-tags"] })),
        ("order of numbers", json!({ "sort": ["-price"] })),
        ("order of IDs", json!({ "sort": ["id"] })),
        ("a next page of texts", json!({ "sort": ["name", "id"], "after": ["Name 1", 5] })),
        ("a next page of numbers", json!({ "sort": ["price", "id"], "after": [9e9, 5] })),
        ("a next page of IDs", json!({ "sort": ["-id"], "after": [1_500] })),
    ];
    for (place, segments) in [("memory", 0), ("a segment", 1)] {
        let own = Own::new(&format!("looks{segments}"), segments, DOCS);
        for (name, more) in &asked {
            // A filter that was read is remembered, so each search is asked once.
            let n = looks(&own.engine, &own.request("mug", more), 0);
            assert!(n > DOCS / 5, "{place} {name} {n}");
        }
        for typed in ["kode12x~2", "kode1x~1"] {
            let n = looks(&own.engine, &own.request(typed, &json!({})), 0);
            assert!(n > DOCS / 5, "{place} {typed} {n}");
        }
    }
}

#[test]
fn a_completion_is_stopped_too() {
    let world = World::new(6, StemmerMode::English, 5, 60, 80);
    let ask = |q: &str, deadline| {
        let req = CompleteRequest { deadline: Some(deadline), ..CompleteRequest::new(q) };
        world.engine.complete(&req)
    };
    for q in ["po", "red le", "nur"] {
        let (never, looks) = Deadline::at_look(u64::MAX);
        let want = ask(q, never).unwrap();
        assert_ne!(want.completions, [""; 0]);
        for at in 0..looks.count.load(Relaxed) {
            assert!(is_search_timeout(&ask(q, Deadline::at_look(at).0).unwrap_err()), "{q} {at}");
            assert_eq!(ask(q, Deadline::default()).unwrap(), want);
        }
    }
}

/// A request can have many searches that are each too small for a look.
#[test]
fn a_small_search_is_stopped_too_when_the_time_of_the_request_is_up() {
    let world = World::new(1, StemmerMode::English, 1, 8, 8);
    let deadline = Deadline::after(1);
    std::thread::sleep(std::time::Duration::from_millis(2));
    for q in ["mug", "mug policy", "\"paid leave\"", "po*", "mug OR (paid leave)", "*"] {
        for way in ways(&world.engine, &parse_query(q, 10)) {
            assert!(is_search_timeout(&way(deadline.clone()).unwrap_err()), "{q}");
        }
    }
}

/// The looks that an answer to `req` takes.
fn looks(engine: &TalonEngine, req: &SearchRequest, way: usize) -> u64 {
    let (never, looks) = Deadline::at_look(u64::MAX);
    ways(engine, req)[way](never).unwrap();
    looks.count.load(Relaxed)
}

/// One word can have as many letters as a request.
#[test]
fn a_long_word_has_looks_in_it() {
    let dir = std::env::temp_dir().join(format!("talon_stop_word_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    // The part is over the end of a piece of the word too.
    let docs =
        [(1, "e".repeat(6_400) + "zent"), (2, "e".repeat(6_430) + "zent"), (3, "e".repeat(6_400))];
    let doc = |(id, body)| DocInput { id, body, ..DocInput::default() };
    engine.upsert_batch_live(docs.map(doc).to_vec()).unwrap();
    engine.flush_l0(1).unwrap();
    let req = parse_query("*zent*", 10);
    let mut ids: Vec<_> = engine.search(&req).unwrap().hits.iter().map(|hit| hit.id).collect();
    ids.sort_unstable();
    assert_eq!(ids, [1, 2]);
    let n = looks(&engine, &req, 0);
    assert!(n >= 600, "{n} looks");
    // A long part is compared once with each piece, and not at each letter.
    for (part, ids) in [(6_000, 2), (6_430, 1), (6_431, 0)] {
        let req = parse_query(&format!("*{}zen*", "e".repeat(part)), 10);
        assert_eq!(engine.search(&req).unwrap().total_hits, ids, "{part}");
    }
    drop(engine);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Many words have the same letters, and a part can have them thousands of times.
#[test]
fn a_part_with_the_same_letters_again_and_again_reads_their_words_once() {
    let dir = std::env::temp_dir().join(format!("talon_stop_again_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    let body = (0..2_000).map(|n| format!("abcabcabc{n}")).collect::<Vec<_>>().join(" ");
    engine.upsert_batch_live(vec![DocInput { id: 1, body, ..DocInput::default() }]).unwrap();
    engine.flush_l0(1).unwrap();
    let found = |part: &str| engine.search(&parse_query(part, 10)).unwrap().total_hits;
    assert_eq!((found("*cabc19*"), found("*abc2000*"), found("*abcabcabcabc*")), (1, 0, 0));
    let n = looks(&engine, &parse_query(&format!("*{}*", "abc".repeat(700)), 10), 0);
    assert!((90..200).contains(&n), "{n} looks");
    drop(engine);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// One word can be in all documents, also in those that a filter leaves out.
#[test]
fn a_long_list_has_looks_in_it() {
    const DOCS: u64 = 3_000;
    let dir = std::env::temp_dir().join(format!("talon_stop_list_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    // Few of the documents have one of many words, whose lists are added up in turn then.
    let doc = |n: u64| DocInput {
        id: n + 1,
        category: ["red", "blue"][n as usize % 2].into(),
        body: format!("mug tea leaf{} {}", n % 200, ["cup", "jug"][n as usize % 2]),
        ..DocInput::default()
    };
    engine.upsert_batch_live((0..DOCS).map(doc).collect()).unwrap();
    engine.upsert_batch_live(vec![DocInput { id: DOCS + 1, ..DocInput::default() }]).unwrap();
    engine.flush_l0(1).unwrap();
    let blue = FilterSpec { category: Some("blue".into()), ..FilterSpec::default() };
    for (typed, filter, way, total, least) in [
        ("mug", None, 1, DOCS, 20),
        ("cup", Some(&blue), 1, 0, 10),
        ("@body cup", Some(&blue), 1, 0, 20),
        ("mug -tea", None, 0, 0, 20),
        ("*ea*", None, 0, DOCS, 260),
        ("*ea* *mu*", None, 0, DOCS, 270),
    ] {
        let filter = filter.cloned().unwrap_or_default();
        let req = SearchRequest { filter, ..parse_query(typed, 10) };
        assert_eq!(engine.search(&req).unwrap().total_hits, total, "{typed}");
        let n = looks(&engine, &req, way);
        assert!(n >= least, "{typed}: {n} looks");
    }
    drop(engine);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With weights, a phrase of one word 255 times would take 255 times as long.
#[test]
fn the_places_of_a_word_that_a_phrase_repeats_are_counted_once() {
    let dir = std::env::temp_dir().join(format!("talon_stop_count_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    let body = "mug tea ".repeat(1_000);
    engine.upsert_batch_live(vec![DocInput { id: 1, body, ..DocInput::default() }]).unwrap();
    let weights = Some(FieldWeights { title: 1.0, code: 2.0, body: 3.0, heading: 2.5 });
    for place in ["memory", "a segment"] {
        let count = |typed: &str| {
            let before = COUNTED.get();
            let req = SearchRequest { field_weights: weights, ..parse_query(typed, 10) };
            let found = engine.search(&req).unwrap();
            assert_eq!(found.total_hits, 1, "{typed} in {place}");
            (COUNTED.get() - before, found.hits[0].score)
        };
        let (once, one) = count("\"mug tea\"");
        assert!(once >= 2_000, "{once} in {place}");
        let (again, five) = count("\"mug tea mug tea mug tea mug tea mug tea\"");
        assert_eq!(again, once, "in {place}");
        assert!((five - 5.0 * one).abs() < 1e-3 * five, "{five}, {one} in {place}");
        engine.flush_l0(1).unwrap();
    }
    drop(engine);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Those of other fields are most of the words of a table.
#[test]
fn words_in_memory_that_are_in_no_field_of_the_search_have_looks_too() {
    let dir = std::env::temp_dir().join(format!("talon_stop_fields_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    let body = (0..2_000).map(|n| format!("tea{n}")).collect::<Vec<_>>().join(" ");
    engine.upsert_batch_live(vec![DocInput { id: 1, body, ..DocInput::default() }]).unwrap();
    for typed in ["@title te*", "@title *ea*", "@title \"*9\""] {
        let req = parse_query(typed, 10);
        assert_eq!(engine.search(&req).unwrap().total_hits, 0, "{typed}");
        let n = looks(&engine, &req, 0);
        assert!((500..600).contains(&n), "{typed}: {n} looks");
    }
    drop(engine);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A search in one document can take as long as in millions of them.
#[test]
fn a_long_document_has_looks_in_it() {
    let dir = std::env::temp_dir().join(format!("talon_stop_long_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    let doc = DocInput {
        id: 1,
        code: "mug tea cup".into(),
        body: "mug cup tea ".repeat(4_000) + "pad far pea cub",
        ..DocInput::default()
    };
    engine.upsert_batch_live(vec![doc]).unwrap();
    for place in ["memory", "a segment"] {
        // IDs of plain words need no places.
        for (typed, weigh, ids) in [
            ("\"mug mug\"", false, true),
            ("\"tea cup\"~2", false, true),
            ("\"tea cup mug tea\"~3", false, true),
            ("\"*ea mug cu*\"", false, true),
            ("\"*ug cup te*\"", false, true),
            ("(\"mug mug\" OR \"tea cup\") AND mug", false, true),
            ("mug tea far", false, false),
            ("(mug tea far) AND mug", false, false),
            ("mug", true, true),
            ("mug tea", true, true),
            ("(mug OR tea) AND cup", true, true),
            ("@body mug", false, true),
        ] {
            let mut req = parse_query(typed, 10);
            if weigh {
                req.field_weights =
                    Some(FieldWeights { title: 1.0, code: 2.0, body: 3.0, heading: 2.5 });
            }
            for way in 0..=usize::from(ids) {
                // Places are read faster than they are compared, and memory has them as they are.
                let least = match (weigh || typed.starts_with('@'), place) {
                    // A cut phrase with several words in a slot puts their places in order first.
                    _ if typed == "\"*ea mug cu*\"" => 12_000,
                    (true, "memory") => 2,
                    (true, _) => 30,
                    _ => 500,
                };
                let n = looks(&engine, &req, way);
                assert!(n >= least, "{typed} in {place}, way {way}: {n} looks");
            }
        }
        engine.flush_l0(1).unwrap();
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What is done for each document, each value and each word of a text has looks in it, not only the reading
/// of lists.
#[test]
fn many_documents_and_long_texts_have_looks_in_them() {
    const DOCS: u64 = 3_000;
    let dir = std::env::temp_dir().join(format!("talon_stop_many_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    let doc = |n: u64| DocInput {
        // No order of the documents is that of the IDs.
        id: 1 + n * 7 % DOCS,
        tenant_id: n as u32 + 1,
        category: format!("c{n}"),
        year: n as u32 + 1,
        title: "mug".into(),
        ..DocInput::default()
    };
    engine.upsert_batch_live((0..DOCS).map(doc).collect()).unwrap();
    let long = DocInput {
        id: DOCS + 1,
        tenant_id: DOCS as u32 + 1,
        body: "zebras policing ".repeat(2_000),
        ..DocInput::default()
    };
    engine.upsert_batch_live(vec![long]).unwrap();
    let every_year =
        FilterSpec { year_min: Some(1), year_max: Some(9_999), ..FilterSpec::default() };
    let categories = (0..DOCS).map(|n| format!("c{n}")).collect::<Vec<_>>();
    let mug = || parse_query("mug", 10);
    let marked = |typed| {
        let mut req = parse_query(typed, 10);
        req.query.set_highlight(true);
        req
    };
    let asked = [
        ("by ID", SearchRequest { sort_by: SortBy::IdDesc, limit: DOCS as usize, ..mug() }),
        ("by year", SearchRequest { sort_by: SortBy::YearDesc, ..mug() }),
        ("all by year", SearchRequest { sort_by: SortBy::YearDesc, ..parse_query("*", 10) }),
        ("facets", SearchRequest { need_facets: true, ..mug() }),
        ("years", SearchRequest { filter: every_year, ..mug() }),
        (
            "categories",
            SearchRequest {
                filter: FilterSpec {
                    categories: Some(categories.clone()),
                    ..FilterSpec::default()
                },
                ..mug()
            },
        ),
        (
            "other categories",
            SearchRequest {
                filter: FilterSpec {
                    exclude_categories: Some(categories),
                    ..FilterSpec::default()
                },
                ..mug()
            },
        ),
        ("marked words", marked("zebra")),
        ("marked starts", marked("zeb*")),
        ("marked parts", marked("*ebr*")),
        ("a marked phrase", marked("\"policing zebras\"")),
        ("a loose marked phrase", marked("\"policing zebras\"~2")),
        ("marked in a combined search", marked("zebra AND (polic* OR absent)")),
        ("explained", SearchRequest { explain: true, ..parse_query("zebra", 10) }),
        ("suggested", SearchRequest { suggest_spelling: true, ..parse_query("zebrax", 10) }),
        ("marked similar words", SearchRequest { allow_typos: true, ..marked("zebrax") }),
    ];
    for place in ["memory", "a segment"] {
        for (name, req) in &asked {
            // A filter that was read is remembered, so each search is asked once.
            let n = looks(&engine, req, 0);
            // Memory holds few documents, and nothing in it has to be read or unpacked.
            let is_quick = place == "memory" && ["by ID", "by year", "years"].contains(name);
            let least = if is_quick { 4 } else { 200 };
            assert!(n >= least, "{name} in {place}: {n} looks");
        }
        let (deadline, looks) = Deadline::at_look(u64::MAX);
        let req = CompleteRequest { deadline: Some(deadline), ..CompleteRequest::new("zeb") };
        assert_eq!(engine.complete(&req).unwrap().completions, ["zebras"]);
        let n = looks.count.load(Relaxed);
        assert!(n >= 200, "completed in {place}: {n} looks");
        engine.flush_l0(1).unwrap();
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

/// One text in memory can have more words that start with the typed letters than all documents of a usual index.
#[test]
fn a_completion_of_very_many_words_has_looks_in_it() {
    const WORDS: u64 = 80_000;
    let dir = std::env::temp_dir().join(format!("talon_stop_completion_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    let words: Vec<_> = (0..WORDS).map(|n| format!("aa{n}")).collect();
    let docs = [(1, words.join(" ") + " aabest"), (2, "aabest".into())];
    let doc = |(id, body)| DocInput { id, body, ..DocInput::default() };
    engine.upsert_batch_live(docs.map(doc).to_vec()).unwrap();
    let (deadline, looks) = Deadline::at_look(u64::MAX);
    let req = CompleteRequest { deadline: Some(deadline), ..CompleteRequest::new("aa") };
    assert_eq!(engine.complete(&req).unwrap().completions[0], "aabest");
    let n = looks.count.load(Relaxed);
    // The count is not a constant: the combining selects run over a hash map with a
    // per-process random seed (keyed.rs), so their comparison totals vary by a few
    // percent between runs (observed 748k-809k), whatever the thread count. What is
    // guaranteed is the serial work over the 80,001 distinct words: the L0 surface
    // scan (80,001), the in-memory loop and its per-posting checks (about 160,000),
    // the caller's tick per kept stem (65,536), the combining loop's turns (16,384),
    // and at least one full partition pass in each of the two ticked selects (about
    // 145,000) — over 460,000 looks before any optional comparisons.
    assert!(n >= 400_000, "{n} looks");
    drop(engine);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Signs that are not indexed make a word no longer, and there can be millions of them after a letter.
#[test]
fn signs_that_are_not_indexed_have_looks_between_them_in_a_marked_word() {
    let dir = std::env::temp_dir().join(format!("talon_stop_signs_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    for (id, sign) in [(1, "\u{301}"), (2, "\u{640}")] {
        const SIGNS: u64 = 40_000;
        let body = format!("mug{}", sign.repeat(SIGNS as usize));
        engine.upsert_batch_live(vec![DocInput { id, body, ..DocInput::default() }]).unwrap();
        for typed in ["mu*", "*ug*"] {
            let mut req = parse_query(typed, 10);
            req.query.set_highlight(true);
            let n = looks(&engine, &req, 0);
            // Other loops over the text have half a look for each sign.
            assert!(n >= id * SIGNS * 5 / 8, "{typed} in {id} documents: {n} looks");
        }
    }
    drop(engine);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The words of several indexes come one list after another.
#[test]
fn putting_very_many_words_in_order_has_looks_in_it() {
    let words: Vec<String> = (1_000..2_000).map(|n| n.to_string()).collect();
    let (deadline, looks) = Deadline::at_look(u64::MAX);
    let clock = Clock::new(None, Some(&deadline));
    let twice = words.iter().chain(&words).map(String::as_str).collect();
    let list = StemList::of(twice, &clock);
    assert!(list.iter().eq(&words));
    let n = looks.count.load(Relaxed);
    assert!(n >= 2_000, "{n} looks");
}

/// All patterns of a search share the limit, in all segments, in memory and in several indexes.
#[test]
fn patterns_that_stand_for_too_many_words_are_refused() {
    let dir = std::env::temp_dir().join(format!("talon_stop_words_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let make = |name: &str, segments: u64, in_memory: bool| {
        let engine = TalonEngine::create_empty(&dir.join(name), IndexSchema::default()).unwrap();
        // Each has the same 4,000 words that start with `co`, and 4,000 with `da`.
        let words = |start: &str| {
            (10_000..14_000).map(|i| format!("{start}{i}")).collect::<Vec<_>>().join(" ")
        };
        let doc =
            |id| DocInput { id, title: words("co"), body: words("da"), ..DocInput::default() };
        for segment in 0..segments {
            engine.ingest_segment_from_docs(&[doc(segment + 1)], 1).unwrap();
        }
        if in_memory {
            engine.upsert_batch_live(vec![doc(99)]).unwrap();
        }
        engine
    };
    let (three, four, six) = (make("a", 3, false), make("b", 3, true), make("c", 6, false));
    let too_many = |found: io::Result<SearchResponse>| {
        let error = found.err()?;
        assert!(is_search_too_large(&error), "{error}");
        Some(error.to_string())
    };
    // Whether it is refused with 3, 4 and 6 of these segments, and with 7 in two indexes.
    for (typed, refused) in [
        ("co*", [false, false, true, true]),
        ("*o1*", [false, false, true, true]),
        ("co11500~2", [false; 4]),
        ("co* OR nothing*", [false, false, true, true]),
        ("co* OR co11500~2", [false, false, true, true]),
        ("co* OR *a1*", [true; 4]),
        ("*o1* *a1*", [true; 4]),
        ("\"*000 da*\" OR *o1*", [true; 4]),
    ] {
        let req = parse_query(typed, 10);
        for (engine, refused) in [&three, &four, &six].into_iter().zip(refused) {
            assert_eq!(too_many(engine.search(&req)).is_some(), refused, "{typed}");
            let ids = engine.search_ids(&req, None).err();
            assert_eq!(ids.is_some_and(|e| is_search_too_large(&e)), refused, "{typed}, IDs");
        }
        let both = SeveralIndexes::new(vec![("a", &three), ("b", &four)]).unwrap();
        assert_eq!(too_many(both.search(&req)).is_some(), refused[3], "{typed}, both");
    }
    let why = too_many(three.search(&parse_query("co* OR *a1*", 10))).unwrap();
    assert!(
        why.contains("more than 20000 words, up to `") && why.contains("more letters"),
        "{why}"
    );
    drop((three, four, six));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The segments of an index in which a damaged file was found, which a merge would write again.
fn found_damaged(engine: &TalonEngine) -> usize {
    engine.snap.load().segments.iter().filter(|seg| seg.check_found().is_err()).count()
}

/// Files are checked when they are first read, so each search is stopped in an index that was just opened.
#[test]
fn a_search_stopped_while_it_checks_files_says_nothing_about_them() {
    let files = [
        "dict.zst",
        "infix.zst",
        "postings.bin",
        "positions.bin",
        "title_postings.bin",
        "roaring.bin",
        "docstore.bin",
    ];
    let asked: Vec<_> = asked().into_iter().step_by(4).collect();
    let (mut before, mut after, mut unneeded) = (0, 0, 0);
    // Below four, one thread goes through the segments of an index.
    for segments in [3, 5] {
        let world = World::new(7, StemmerMode::English, segments, 40, 0);
        let last = world.engine.snap.load().segments.last().unwrap().name().to_owned();
        let World { dir, engine, .. } = &world;
        engine.flush_l0(1).unwrap();
        let copy = dir.with_extension("copy");
        for damaged in std::iter::once(None).chain(files.map(Some)) {
            let _ = std::fs::remove_dir_all(&copy);
            crate::freeze::freeze(dir, &copy).unwrap();
            if let Some(name) = damaged {
                let path = copy.join(&last).join(name);
                let mut bytes = std::fs::read(&path).unwrap();
                let middle = bytes.len() / 2;
                bytes[middle] ^= 1;
                // The copy has the files of the index itself.
                std::fs::remove_file(&path).unwrap();
                std::fs::write(&path, bytes).unwrap();
            }
            for req in &asked {
                for n in 0..ways(engine, req).len() {
                    let what = || format!("{damaged:?} way {n} {req:?}");
                    let ask = |engine: &TalonEngine, deadline| {
                        ways(engine, req)[n](deadline).map_err(|e| (is_damaged(&e), e.to_string()))
                    };
                    let (never, looks) = Deadline::at_look(u64::MAX);
                    let whole = TalonEngine::open(&copy).unwrap();
                    let want = ask(&whole, never);
                    let marked = found_damaged(&whole);
                    drop(whole);
                    assert!(damaged.is_some() || want.is_ok(), "{want:?} {}", what());
                    let count = looks.count.load(Relaxed);
                    for at in (0..count).step_by((count / 6).max(1) as usize) {
                        let engine = TalonEngine::open(&copy).unwrap();
                        // A damaged list of words is found then.
                        let known = found_damaged(&engine);
                        match ask(&engine, Deadline::at_look(at).0) {
                            Err((true, why)) => {
                                assert_eq!(Err((true, why)), want, "look {at} {}", what());
                                after += 1;
                            }
                            Err((false, why)) => {
                                assert!(why.contains("search_timeout_ms"), "{why} {}", what());
                                if damaged.is_none() || (segments < 4 && n < 3) {
                                    assert_eq!(
                                        found_damaged(&engine),
                                        known,
                                        "look {at} {}",
                                        what()
                                    );
                                }
                                before += 1;
                            }
                            // Threads can save each other some looks.
                            Ok(found) => assert_eq!(Ok(found), want, "look {at} {}", what()),
                        }
                        // What was not checked to its end is checked now.
                        let next = ask(&engine, Deadline::default());
                        assert_eq!(next, want, "after look {at} {}", what());
                        assert_eq!(found_damaged(&engine), marked, "{}", what());
                        unneeded += usize::from(damaged.is_some() && want.is_ok());
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&copy);
    }
    assert!(before > 1_000 && after > 20 && unneeded > 100, "{before} {after} {unneeded}");
}
