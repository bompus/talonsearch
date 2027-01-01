//! Searches and writes never wait for each other for ever. In a file of its own, because a failure blocks the
//! threads that all tests of a program share.

use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use talonsearch_core::{SearchBody, SeveralIndexes, TalonEngine};

/// Counts, filters and orders of many values in memory, beside writes, while every thread of the pool searches too. One that
/// waits for the pool while it holds the table stops all of them: the writer waits for it, and the pool for
/// the writer.
#[test]
fn searches_in_memory_go_on_beside_writes_and_other_searches() {
    let dir = std::env::temp_dir().join(format!("talon_waits_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let schema =
        serde_json::from_value(json!({ "fields": { "title": "title", "tags": "filter" } }))
            .unwrap();
    let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
    let docs = |ids: std::ops::Range<usize>| {
        let tags = |id: usize| (0..25).map(|n| (id * 7 + n * 131) % 4_000).collect::<Vec<_>>();
        let doc = |id| json!({ "id": id, "title": "mug", "tags": tags(id) });
        let docs = serde_json::Value::from_iter(ids.map(doc));
        engine.mapper().docs_from_value(docs).unwrap()
    };
    engine.upsert(docs(0..3_000)).unwrap();
    // No time limit: a search that waits for the pool can take on another of the loops below, which ends with the test.
    let asked = json!({
        "query": "mug", "facets": ["tags"], "sort": ["-tags"], "filter": { "tags": { "not": 1 } },
        "search_timeout_ms": 0,
    });
    let asked: SearchBody = serde_json::from_value(asked).unwrap();
    let asked = asked.into_search_request(engine.mapper()).unwrap();
    let searches = {
        let engine = Arc::clone(&engine);
        move || {
            let tags = &engine.search(&asked).unwrap().counts.unwrap()["tags"];
            assert_eq!(tags.without_value, 0);
            // An index under two names would lock its memory twice.
            let twice = SeveralIndexes::new(vec![("a", &engine), ("b", &engine)]).unwrap();
            assert_eq!(twice.search(&asked).unwrap().hits.len(), asked.limit);
        }
    };

    let over = Arc::new(AtomicBool::new(false));
    let (done, all_done) = mpsc::channel();
    let start = |work: Box<dyn Fn() + Send>, in_pool: bool| {
        let (over, done) = (Arc::clone(&over), done.clone());
        let run = move || {
            while !over.load(Ordering::Relaxed) {
                work();
            }
            drop(done);
        };
        if in_pool {
            rayon::spawn(run);
        } else {
            std::thread::spawn(run);
        }
    };
    for _ in 0..rayon::current_num_threads() {
        start(Box::new(searches.clone()), true);
    }
    start(Box::new(searches), false);
    // At least 64 documents: a batch that large is prepared in parallel under the write lock.
    let (writer, few) = (Arc::clone(&engine), docs(0..100));
    start(Box::new(move || assert_eq!(writer.upsert(few.clone()).unwrap(), 100)), false);
    drop(done);
    std::thread::sleep(Duration::from_secs(3));
    over.store(true, Ordering::Relaxed);
    let end: Result<(), _> = all_done.recv_timeout(Duration::from_secs(60));
    assert_eq!(end, Err(mpsc::RecvTimeoutError::Disconnected), "they wait for each other");
    drop(engine);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The same beside a writer preparing batches of at least 64 documents, with every search on a
/// pool of one worker: capture must never make that worker wait for the writer's parallel work.
#[test]
fn searches_on_a_one_worker_pool_complete_beside_a_large_batch_writer() {
    let dir = std::env::temp_dir().join(format!("talon_waits_one_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let schema =
        serde_json::from_value(json!({ "fields": { "title": "title", "tags": "filter" } }))
            .unwrap();
    let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
    let docs = |ids: std::ops::Range<usize>| {
        let docs = serde_json::Value::from_iter(
            ids.map(|id| json!({ "id": id, "title": "mug", "tags": [id % 4] })),
        );
        engine.mapper().docs_from_value(docs).unwrap()
    };
    engine.upsert(docs(0..500)).unwrap();
    let asked = json!({ "query": "mug", "search_timeout_ms": 0 });
    let asked: SearchBody = serde_json::from_value(asked).unwrap();
    let asked = asked.into_search_request(engine.mapper()).unwrap();
    let batch = docs(0..100);

    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    let over = Arc::new(AtomicBool::new(false));
    let (done, all_done) = mpsc::channel();
    {
        let (engine, over, done) = (Arc::clone(&engine), Arc::clone(&over), done.clone());
        pool.spawn(move || {
            while !over.load(Ordering::Relaxed) {
                assert_eq!(engine.upsert(batch.clone()).unwrap(), 100);
            }
            drop(done);
        });
    }
    let searcher = {
        let (engine, asked, over, done) =
            (Arc::clone(&engine), asked.clone(), Arc::clone(&over), done.clone());
        std::thread::spawn(move || {
            loop {
                let twice = SeveralIndexes::new(vec![("a", &engine), ("b", &engine)]).unwrap();
                assert_eq!(twice.search(&asked).unwrap().hits.len(), asked.limit);
                if over.load(Ordering::Relaxed) {
                    break;
                }
            }
            drop(done);
        })
    };
    for _ in 0..20 {
        let (engine, asked, done) = (Arc::clone(&engine), asked.clone(), done.clone());
        pool.spawn(move || {
            let twice = SeveralIndexes::new(vec![("a", &engine), ("b", &engine)]).unwrap();
            assert_eq!(twice.search(&asked).unwrap().hits.len(), asked.limit);
            drop(done);
        });
    }
    drop(done);
    std::thread::sleep(Duration::from_secs(3));
    over.store(true, Ordering::Relaxed);
    let end: Result<(), _> = all_done.recv_timeout(Duration::from_secs(60));
    assert_eq!(end, Err(mpsc::RecvTimeoutError::Disconnected), "they wait for each other");
    searcher.join().unwrap();
    drop(engine);
    std::fs::remove_dir_all(&dir).unwrap();
}
