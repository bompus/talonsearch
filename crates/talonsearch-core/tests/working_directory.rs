//! In a file of its own, as the working directory is that of the whole process.

use std::path::Path;
use talonsearch_core::{DocInput, IndexSchema, TalonEngine};

#[test]
fn an_index_opened_by_a_relative_path_stays_the_same_when_the_program_goes_elsewhere() {
    let root = std::env::temp_dir().join(format!("talon_relative_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let doc = |id, title: &str| DocInput { id, title: title.into(), ..DocInput::default() };
    for (dir, title) in [("a", "first"), ("b", "other")] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::env::set_current_dir(root.join(dir)).unwrap();
        let engine = TalonEngine::create_empty(Path::new("index"), IndexSchema::default()).unwrap();
        engine.upsert_live(doc(1, title)).unwrap();
        if dir == "b" {
            engine.upsert_live(doc(2, title)).unwrap();
        }
    }
    std::env::set_current_dir(root.join("a")).unwrap();
    let engine = TalonEngine::open(Path::new("index")).unwrap();
    let reader = TalonEngine::open_read_only_live(Path::new("index")).unwrap();
    std::env::set_current_dir(root.join("b")).unwrap();
    // The first save of an index with a log writes it to a new file.
    engine.sync_wal().unwrap();
    engine.upsert_live(doc(3, "after")).unwrap();
    engine.flush_l0(1).unwrap();
    engine.upsert_live(doc(4, "last")).unwrap();
    engine.sync_wal().unwrap();
    assert_eq!(reader.get_doc(4).unwrap().unwrap().title, "last");
    drop((engine, reader));
    for (dir, all) in [
        ("a", [Some("first"), None, Some("after"), Some("last")]),
        ("b", [Some("other"), Some("other"), None, None]),
    ] {
        let engine = TalonEngine::open(&root.join(dir).join("index")).unwrap();
        for (id, title) in (1..).zip(all) {
            let found = engine.get_doc(id).unwrap();
            assert_eq!(found.as_ref().map(|d| d.title.as_str()), title, "{dir} {id}");
        }
    }
    std::env::set_current_dir(std::env::temp_dir()).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}
