//! In a process of its own: when it fails, every thread of the shared pool waits for good.

use rayon::prelude::*;
use std::sync::mpsc;
use std::time::Duration;
use talonsearch_core::{DocInput, IndexSchema, TalonEngine};

/// Many searches on the threads of the shared pool, as in a batch, find that there is much to take up.
/// One of them does it, and the others wait for that.
#[test]
fn a_batch_of_searches_does_not_stop_a_reader_that_is_behind() {
    let dir = std::env::temp_dir().join(format!("talon_live_reader_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let writer = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    writer.upsert_live(DocInput { id: 1, title: "mug".into(), ..DocInput::default() }).unwrap();
    let reader = TalonEngine::open_read_only_live(&dir).unwrap();
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        for round in 0..60u32 {
            let doc = |id| DocInput { id, title: format!("mug {round}"), ..DocInput::default() };
            writer.upsert_batch_live((1..=1500).map(doc).collect()).unwrap();
            // Also the whole log again, as after a merge or a flush.
            if round % 5 == 0 {
                writer.ingest_segment_from_docs(&[doc(9999)], 1).unwrap();
            }
            let searches =
                (0..200).into_par_iter().map(|_| reader.search_parsed("mug", 5).unwrap());
            let least = searches.map(|r| r.total_hits).min();
            assert!(least >= Some(1500), "{least:?}");
        }
        done.send(()).unwrap();
    });
    let ended = wait.recv_timeout(Duration::from_secs(60));
    let _ = std::fs::remove_dir_all(&dir);
    ended.expect("the searches wait for each other");
}
