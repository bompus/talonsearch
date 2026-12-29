//! The memory that a search in the order of a text field takes must not grow with the texts of the documents
//! before its page.

use serde_json::json;
use talonsearch_core::{SearchBody, SearchRequest, SeveralIndexes, TalonEngine};

#[path = "support/memory.rs"]
mod memory;

const MB: usize = 1 << 20;
const DOCS: u64 = 6_000;
const TEXT_BYTES: usize = 4_096;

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
            let asked = json!({ "query": query, "sort": sort, "offset": offset, "limit": 1, "search_timeout_ms": 0 });
            let asked: SearchBody = serde_json::from_value(asked).unwrap();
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
            let (bytes, found) = memory::most(|| several.search(&req).unwrap());
            assert_eq!(found.hits.len(), 1);
            assert!(bytes < allowed, "{query}, {sort:?}, same: {is_same}: {bytes} bytes");

            let req = asked(query, sort, 0);
            let (bytes, read) = memory::most(|| {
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
