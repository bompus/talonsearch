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
    upgrade_goes_on_there(&root);
    empty_source_path_bundle_exports_are_refused(&root);
    std::env::set_current_dir(std::env::temp_dir()).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// Passing an empty source path (`Path::new("")`) when the working directory is a cold
/// companion or cold public index must be refused by both stream and file bundle exports.
fn empty_source_path_bundle_exports_are_refused(root: &Path) {
    use std::io::ErrorKind;
    use talonsearch_core::bundle::{write_bundle_file_from_dir, write_bundle_from_dir};

    // 1. Cold private companion index as current working directory.
    let priv_root = root.join("with_private");
    let priv_schema: IndexSchema =
        serde_json::from_str(r#"{"fields": {"title": "title", "secret": "private"}}"#).unwrap();
    let priv_eng = TalonEngine::create_empty(&priv_root, priv_schema).unwrap();
    let docs = priv_eng
        .mapper()
        .parse_docs(br#"[{"id":1,"title":"Public","secret":"classified_cwd_token"}]"#)
        .unwrap();
    priv_eng.upsert_batch_live(docs).unwrap();
    priv_eng.compact(1).unwrap();
    drop(priv_eng);

    let companion_dir = priv_root.join("private");
    let _ = std::fs::remove_file(companion_dir.join("state.shm"));
    std::env::set_current_dir(&companion_dir).unwrap();

    let err = write_bundle_from_dir(Path::new(""), &mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    let outside_comp = root.join("comp_from_empty.tsb");
    let err = write_bundle_file_from_dir(Path::new(""), &outside_comp).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(!outside_comp.exists());
    let err = write_bundle_file_from_dir(Path::new(""), Path::new("inside.tsb")).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(!companion_dir.join("inside.tsb").exists());

    // 2. Cold public index as current working directory.
    let pub_root = root.join("public_cold");
    let pub_eng = TalonEngine::create_empty(&pub_root, IndexSchema::default()).unwrap();
    pub_eng
        .upsert_live(DocInput { id: 1, title: "Cold public".into(), ..DocInput::default() })
        .unwrap();
    pub_eng.compact(1).unwrap();
    drop(pub_eng);

    let _ = std::fs::remove_file(pub_root.join("state.shm"));
    std::env::set_current_dir(&pub_root).unwrap();

    let err = write_bundle_from_dir(Path::new(""), &mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    let outside_pub = root.join("pub_from_empty.tsb");
    let err = write_bundle_file_from_dir(Path::new(""), &outside_pub).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(!outside_pub.exists());
    let err = write_bundle_file_from_dir(Path::new(""), Path::new("inside.tsb")).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(!pub_root.join("inside.tsb").exists());

    // Explicit `.` still enforces the inside-source guard while allowing export outside.
    let err = write_bundle_file_from_dir(Path::new("."), Path::new("inside.tsb")).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(!pub_root.join("inside.tsb").exists());

    let outside_dot = root.join("pub_from_dot.tsb");
    let stats = write_bundle_file_from_dir(Path::new("."), &outside_dot).unwrap();
    assert_eq!(stats.documents, 1);
    assert!(outside_dot.is_file());
}

/// The caller of an upgrade can go elsewhere before it begins.
fn upgrade_goes_on_there(root: &Path) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/formats/3/index");
    for dir in ["old/index", "old/index/seg_2"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        for file in std::fs::read_dir(
            from.join(dir.trim_start_matches("old/index").trim_start_matches('/')),
        )
        .unwrap()
        {
            let file = file.unwrap();
            if file.path().is_file() {
                std::fs::copy(file.path(), root.join(dir).join(file.file_name())).unwrap();
            }
        }
    }
    let other = root.join("b/index");
    // Looks like what an upgrade of the first index has left.
    let segments = |dir: &Path| {
        let names = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name());
        let mut names: Vec<_> = names.filter(|n| n.to_string_lossy().starts_with("seg_")).collect();
        names.sort_unstable();
        names
    };
    std::fs::rename(other.join(&segments(&other)[0]), other.join("seg_77")).unwrap();
    let manifest = std::fs::read(other.join("manifest.json")).unwrap();
    let before = segments(&other);
    std::env::set_current_dir(root.join("old")).unwrap();
    let b = root.join("b");
    let upgraded = TalonEngine::open_upgraded(Path::new("index"), |_| {
        std::env::set_current_dir(b).unwrap();
    });
    assert_eq!(upgraded.unwrap().1.documents, 70);
    assert_eq!(segments(&other), before);
    assert_eq!(std::fs::read(other.join("manifest.json")).unwrap(), manifest);
    assert!(!TalonEngine::is_outdated(&root.join("old/index")).unwrap());
}
