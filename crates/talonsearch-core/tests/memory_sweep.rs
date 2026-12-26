//! In a test program of its own, because the sweep counts for the whole process.

use std::sync::atomic::{AtomicUsize, Ordering};
use talonsearch_core::{set_memory_sweep, DocInput, IndexSchema, TalonEngine};

static SWEEPS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn sweep() {
    SWEEPS.fetch_add(1, Ordering::Relaxed);
}

#[test]
fn threads_give_memory_back_after_a_flush() {
    set_memory_sweep(sweep);
    let dir = std::env::temp_dir().join(format!("talon_sweep_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let eng = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    let doc = |id| DocInput { id, title: "policy".into(), ..DocInput::default() };
    eng.upsert_batch_live((0..1_000).map(doc).collect()).unwrap();
    assert_eq!(SWEEPS.load(Ordering::Relaxed), 0);
    eng.flush_l0(1).unwrap();
    // The one that flushed. Those of the pool may come later.
    assert!(SWEEPS.load(Ordering::Relaxed) >= 1);
    drop(eng);
    std::fs::remove_dir_all(&dir).unwrap();
}
