//! What a build from a file takes for each line must not add up in a file that is all short lines.

use serde_json::json;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use talonsearch_core::TalonEngine;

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

#[test]
fn short_lines_take_no_more_memory_the_more_there_are() {
    let dir = std::env::temp_dir().join(format!("talon_build_memory_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let schema = json!({ "fields": { "title": "title", "price": "number" } });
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
        let before = NOW.load(Relaxed);
        MOST.store(before, Relaxed);
        let index = dir.join(format!("{lines}-{}", line.len()));
        let schema = serde_json::from_value(schema.clone()).unwrap();
        let (engine, _) =
            TalonEngine::build_and_open_with_schema(&path, &index, schema, 4).unwrap();
        assert_eq!(engine.get_doc(1).unwrap().map(|doc| doc.id), Some(1));
        MOST.load(Relaxed) - before
    });
    std::fs::write(&path, format!("{single}\n{{\"id\":false}}")).unwrap();
    let before = NOW.load(Relaxed);
    MOST.store(before, Relaxed);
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
    let diagnostic = MOST.load(Relaxed) - before;
    assert!(diagnostic < 40 << 20, "{diagnostic} bytes");
    std::fs::remove_dir_all(&dir).unwrap();
    // They are all for the same document.
    assert!(one_list < 40 << 20, "{one_list} bytes");
    assert!(once < 40 << 20, "{once} bytes");
    assert!(twice < once * 5 / 4, "{once} bytes, and {twice} for twice the lines");
    assert!(in_lists < once * 5 / 4, "{once} bytes, and {in_lists} for lists");
}
