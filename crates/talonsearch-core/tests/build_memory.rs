//! What a build from a file takes must not add up, neither for many short lines nor for a few long ones.

use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use talonsearch_core::{DocInput, IndexSchema, TalonEngine};

#[path = "support/memory.rs"]
mod memory;
/// The tests count what the whole process takes.
static ONE: Mutex<()> = Mutex::new(());

/// The most memory that a build of `path` takes.
fn build(path: &Path, fields: &Value) -> usize {
    let index = path.with_extension("index");
    let _ = std::fs::remove_dir_all(&index);
    let schema = serde_json::from_value(json!({ "fields": fields })).unwrap();
    let (most, (engine, _)) =
        memory::most(|| TalonEngine::build_and_open_with_schema(path, &index, schema, 4).unwrap());
    assert_eq!(engine.get_doc(1).unwrap().map(|doc| doc.id), Some(1));
    most
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("talon_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn short_lines_take_no_more_memory_the_more_there_are() {
    let _one = ONE.lock();
    let dir = folder("short_lines");
    let path = dir.join("in.jsonl");
    // Also when a line has many of them.
    let list = format!(" [{}]\n", ["{\"id\":1}"; 10].join(","));
    let single = format!("[{}]", vec![r#"{"id":1}"#; 400_000].join(","));
    let peaks = [
        (&single[..], 1),
        ("{\"id\":1}\n", 4_000_000),
        ("{\"id\":1}\n", 8_000_000),
        (&list, 1_600_000),
    ];
    let [one_list, once, twice, in_lists] = peaks.map(|(line, lines)| {
        std::fs::write(&path, line.repeat(lines)).unwrap();
        build(&path, &json!({ "title": "title", "price": "number" }))
    });
    std::fs::write(&path, format!("{single}\n{{\"id\":false}}")).unwrap();
    let (diagnostic, ()) = memory::most(|| {
        let err = TalonEngine::build_and_open_with_schema(
            &path,
            &dir.join("bad"),
            serde_json::from_value(json!({ "fields": { "title": "title", "price": "number" } }))
                .unwrap(),
            4,
        )
        .err()
        .unwrap();
        assert!(err.to_string().starts_with("line 2:"), "{err}");
    });
    assert!(diagnostic < 40 << 20, "{diagnostic} bytes");
    std::fs::remove_dir_all(&dir).unwrap();
    // They are all for the same document. Under `[profile.test] opt-level = 2`, `once` drops to
    // ~10.8 MiB while 16M docs in 10-element arrays (`in_lists`) peaks at ~15.7 MiB (still constant
    // in document count vs ~43 MiB if linear), so keep a 4 MiB constant margin over `once * 5/4`.
    assert!(one_list < 40 << 20, "{one_list} bytes");
    assert!(once < 40 << 20, "{once} bytes");
    assert!(twice < once * 5 / 4 + (4 << 20), "{once} bytes, and {twice} for twice the lines");
    assert!(in_lists < once * 5 / 4 + (4 << 20), "{once} bytes, and {in_lists} for lists");
}

/// Also when it is built from documents in memory, which stay there.
#[test]
fn long_values_of_documents_in_memory_are_not_copied_all_at_once() {
    const SIZE: usize = 4 << 20;
    const COUNT: usize = 40;
    let _one = ONE.lock();
    let dir = folder("long_in_memory");
    let schema = json!({ "fields": { "brand": "filter", "more": "keep", "title": "title" } });
    let schema: IndexSchema = serde_json::from_value(schema).unwrap();
    let docs: Vec<DocInput> = (0..COUNT)
        .map(|at| DocInput {
            id: at as u64,
            title: "mug".into(),
            extra: format!(r#"{{"brand":"Acme","more":"{at}{}"}}"#, "x".repeat(SIZE)),
            ..DocInput::default()
        })
        .collect();
    let (most, index) = memory::most(|| {
        let index = dir.join("index");
        TalonEngine::build_from_docs_with_schema(&docs, &index, schema, 2).unwrap();
        index
    });
    let engine = TalonEngine::open(&index).unwrap();
    for doc in &docs {
        assert_eq!(engine.get_doc(doc.id).unwrap().unwrap().extra, doc.extra);
    }
    drop(engine);
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(most < COUNT / 2 * SIZE, "{} MiB", most >> 20);
}

#[test]
fn long_values_are_not_kept_beside_the_documents() {
    const SIZE: usize = 8 << 20;
    let _one = ONE.lock();
    let dir = folder("long_values");
    let path = dir.join("in.jsonl");
    let mut file = std::fs::File::create(&path).unwrap();
    for id in 1..=8 {
        writeln!(file, "{{\"id\":{id},\"more\":\"{}\"}}", "x".repeat(SIZE)).unwrap();
    }
    let most = build(&path, &json!({ "title": "title", "more": "keep" }));
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(most < 25 * SIZE, "{} MiB", most >> 20);
}
