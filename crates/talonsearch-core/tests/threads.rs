//! However many threads a caller asks for, work has no more than there are processors.
#![cfg(target_os = "linux")]

#[path = "support/dir.rs"]
mod dir;
use dir::TempDir;

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use talonsearch_core::{DocInput, IndexSchema, TalonEngine};

/// The threads of this process.
fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").unwrap().count()
}

#[test]
fn many_threads_asked_for_are_no_more_than_the_processors() {
    let dir = TempDir::of("threads", "index", false);
    let processors = std::thread::available_parallelism().unwrap().get();
    // One thread for 512 documents would be three times the processors.
    let docs = (1..=processors as u64 * 3 * 512).map(|id| DocInput {
        id,
        title: "mug".into(),
        body: format!("tea {id}"),
        ..Default::default()
    });
    let docs: Vec<DocInput> = docs.collect();
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    // Two segments, so that there is something to join.
    for half in docs.chunks(docs.len() / 2) {
        engine.upsert_batch_live(half.to_vec()).unwrap();
        engine.flush_l0(1).unwrap();
    }
    // The threads that work on batches stay.
    rayon::broadcast(|_| ());
    let (before, done) = (threads(), AtomicBool::new(false));
    let most = std::thread::scope(|s| {
        let look = s.spawn(|| {
            let mut most = 0;
            while !done.load(Relaxed) {
                most = most.max(threads());
            }
            most
        });
        let written = engine.compact(usize::MAX);
        done.store(true, Relaxed);
        written.unwrap();
        look.join().unwrap()
    });
    // And the one that looks.
    assert!(most > before && most <= before + 1 + processors, "{before} threads, then {most}");
    drop(engine);
}
