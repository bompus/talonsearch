//! An answer that gets too large ends before the documents of all its hits are in memory.

#[path = "support/dir.rs"]
mod dir;
use dir::TempDir;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use talonsearch_core::{
    is_answer_too_large, Deadline, DocInput, IndexSchema, ParsedSearchRequest, SearchRequest,
    TalonEngine,
};

static NOW: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

struct Counted;

#[expect(unsafe_code, reason = "every call goes to the system's allocator as it is")]
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        MOST.fetch_max(NOW.fetch_add(layout.size(), Relaxed) + layout.size(), Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        NOW.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTED: Counted = Counted;

const MIB: usize = 1 << 20;

fn answer_ends_where_it_gets_too_large() {
    let dir = TempDir::of("answer_size", "index", false);
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let doc = |id| DocInput {
        id,
        title: "mug".into(),
        body: format!("{id} {}", "tea ".repeat(MIB / 4)),
        ..Default::default()
    };
    engine.upsert_batch_live((1..=64).map(doc).collect()).unwrap();
    engine.flush_l0(1).unwrap();
    let ask = |limit: usize, deadline: &Deadline| {
        let req = ParsedSearchRequest {
            query: "mug".into(),
            include_docs: true,
            limit,
            ..ParsedSearchRequest::default()
        };
        let req = req.into_search_request(engine.mapper()).unwrap();
        let req = SearchRequest { deadline: Some(deadline.clone()), ..req };
        let before = NOW.load(Relaxed);
        MOST.store(before, Relaxed);
        let found = engine.search(&req);
        (found, MOST.load(Relaxed) - before)
    };
    let room = |most| Deadline::after(0).with_most_bytes(most);
    // Warm, so that what the engine keeps for later is not counted.
    drop(ask(64, &Deadline::after(0)));

    let (found, took) = ask(64, &room(8 * MIB));
    let error = found.unwrap_err();
    assert!(is_answer_too_large(&error), "{error}");
    assert!(error.to_string().contains("more than 8 MiB"), "{error}");
    assert!(took < 16 * MIB, "{} MiB", took / MIB);

    // One document can have more, and searches of one request share the room.
    let small = room(MIB / 2);
    assert_eq!(ask(1, &small).0.unwrap().hits.len(), 1);
    assert!(is_answer_too_large(&ask(1, &small).0.unwrap_err()));
    assert_eq!(ask(7, &room(8 * MIB)).0.unwrap().hits.len(), 7);
    let (found, took) = ask(64, &Deadline::after(0));
    assert_eq!(found.unwrap().hits.len(), 64);
    assert!(took >= 64 * MIB, "{} MiB", took / MIB);
    drop(engine);
}

fn does_not_hydrate_a_second_large_document_after_budget_is_exhausted() {
    let dir = TempDir::of("answer_size", "two_large", false);
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let doc = |id| DocInput {
        id,
        title: "mug".into(),
        body: format!("{id} {}", "tea ".repeat(10 * MIB / 4)),
        ..Default::default()
    };
    engine.upsert_batch_live((1..=2).map(doc).collect()).unwrap();
    engine.flush_l0(1).unwrap();
    let req = ParsedSearchRequest {
        query: "mug".into(),
        include_docs: true,
        limit: 2,
        ..ParsedSearchRequest::default()
    }
    .into_search_request(engine.mapper())
    .unwrap();
    // Warm and measure hydrating both 10 MiB documents without a byte limit.
    drop(
        engine
            .search(&SearchRequest { deadline: Some(Deadline::after(0)), ..req.clone() })
            .unwrap(),
    );
    let both_before = NOW.load(Relaxed);
    MOST.store(both_before, Relaxed);
    let both = engine
        .search(&SearchRequest { deadline: Some(Deadline::after(0)), ..req.clone() })
        .unwrap();
    let both_took = MOST.load(Relaxed) - both_before;
    assert_eq!(both.hits.len(), 2);
    drop(both);

    let before = NOW.load(Relaxed);
    MOST.store(before, Relaxed);
    let err = engine
        .search(&SearchRequest {
            deadline: Some(Deadline::after(0).with_most_bytes(4 * MIB)),
            ..req
        })
        .unwrap_err();
    let took = MOST.load(Relaxed) - before;
    assert!(is_answer_too_large(&err), "{err}");
    assert!(
        took + 5 * MIB < both_took,
        "hydrated second doc: limited took {} MiB vs both {} MiB",
        took / MIB,
        both_took / MIB
    );
    drop(engine);
}

fn combined_explain_bounds_memory_before_materializing_all_hits() {
    let dir = TempDir::of("answer_size", "combined_explain", false);
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let docs: Vec<_> = (1..=1000)
        .map(|id| DocInput { id, title: "mug cup".into(), ..Default::default() })
        .collect();
    engine.upsert_batch_live(docs).unwrap();
    engine.flush_l0(1).unwrap();
    let big_part = format!("mug {}", "a".repeat(200 * 1024));
    let req = ParsedSearchRequest {
        query: format!("({big_part}) AND cup"),
        explain: true,
        limit: 1000,
        ..ParsedSearchRequest::default()
    }
    .into_search_request(engine.mapper())
    .unwrap();
    let before = NOW.load(Relaxed);
    MOST.store(before, Relaxed);
    let err = engine
        .search(&SearchRequest {
            deadline: Some(Deadline::after(0).with_most_bytes(8 * MIB)),
            ..req
        })
        .unwrap_err();
    let took = MOST.load(Relaxed) - before;
    assert!(is_answer_too_large(&err), "{err}");
    assert!(took < 64 * MIB, "{} MiB", took / MIB);
    drop(engine);
}

/// One after another, because memory is counted for the whole program.
#[test]
fn an_answer_ends_where_it_gets_too_large() {
    answer_ends_where_it_gets_too_large();
    does_not_hydrate_a_second_large_document_after_budget_is_exhausted();
    combined_explain_bounds_memory_before_materializing_all_hits();
}
