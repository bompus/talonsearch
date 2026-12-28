//! The memory that a search in the order of a text field takes must not grow with the texts of the documents
//! before its page.

use serde_json::json;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use talonsearch_core::{ParsedSearchRequest, SearchRequest, SeveralIndexes, TalonEngine};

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

const MB: usize = 1 << 20;
const DOCS: u64 = 6_000;
const TEXT_BYTES: usize = 4_096;

/// The most memory that `run` takes, and what it gives.
fn most<T>(run: impl FnOnce() -> T) -> (usize, T) {
    let before = NOW.load(Relaxed);
    MOST.store(before, Relaxed);
    let out = run();
    (MOST.load(Relaxed) - before, out)
}

#[test]
fn a_long_way_into_an_order_takes_little_memory() {
    let dir = std::env::temp_dir().join(format!("talon_order_memory_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for is_same in [true, false] {
        let engines: Vec<TalonEngine> = (0..4)
            .map(|index| {
                let schema = serde_json::from_value(
                    json!({ "fields": { "title": "title", "brand": "filter" } }),
                );
                let path = dir.join(format!("{is_same}-{index}"));
                let engine = TalonEngine::create_empty(&path, schema.unwrap()).unwrap();
                let brand = |id: u64| {
                    let start = if is_same { String::new() } else { format!("{id:05}") };
                    format!("{start:X<TEXT_BYTES$}")
                };
                for ids in (1..=DOCS).collect::<Vec<_>>().chunks(500) {
                    let docs = ids
                        .iter()
                        .map(|&id| json!({ "id": id, "title": "mug", "brand": brand(id) }));
                    engine
                        .upsert(engine.mapper().docs_from_value(docs.collect()).unwrap())
                        .unwrap();
                }
                engine
            })
            .collect();
        let asked = |query: &str, sort: &[&str], offset: u64| -> SearchRequest {
            let mut asked = json!({ "query": query, "sort": sort, "offset": offset, "limit": 1, "search_timeout_ms": 0 });
            engines[0].mapper().rewrite_search(&mut asked).unwrap();
            let asked: ParsedSearchRequest = serde_json::from_value(asked).unwrap();
            asked.into_search_request(engines[0].mapper()).unwrap()
        };
        // To put different texts in order, those of one table are in memory once more.
        let texts = if is_same { 0 } else { DOCS as usize * TEXT_BYTES };
        let allowed = 8 * MB + texts * 3 / 2;
        for (query, sort) in
            [("*", &["brand", "id"][..]), ("mug", &["-brand"]), ("mug", &["brand"])]
        {
            let names = ["a", "b", "c", "d"];
            let several = SeveralIndexes::new(names.into_iter().zip(&engines).collect()).unwrap();
            let req = asked(query, sort, DOCS - 1);
            let (bytes, found) = most(|| several.search(&req).unwrap());
            assert_eq!(found.hits.len(), 1);
            assert!(bytes < allowed, "{query}, {sort:?}, same: {is_same}: {bytes} bytes");

            let req = asked(query, sort, 0);
            let (bytes, read) = most(|| {
                let (hits, mut pages) = engines[0].first_hits(req.clone(), None).unwrap();
                let mut read = hits.len();
                while let Some(next) = pages {
                    let (hits, rest) = engines[0].next_hits(next).unwrap();
                    (read, pages) = (read + hits.len(), rest);
                }
                read
            });
            assert_eq!(read as u64, DOCS);
            // Up to 1,024 hits are on a page, each with its text.
            assert!(bytes < allowed + 12 * MB, "{query}, {sort:?}, same: {is_same}: {bytes} bytes");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
