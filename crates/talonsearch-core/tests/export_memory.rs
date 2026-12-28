//! How much memory an export takes, in a process of its own, as it reads the memory of all of it.

#![cfg(target_os = "linux")]

use std::io::Write;
use talonsearch_core::{DocInput, FieldList, IndexSchema, StoredDocs, TalonEngine};

/// The process's own memory now, in MiB.
fn own_memory() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with("RssAnon:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse::<usize>().unwrap() / 1024
}

/// Counts lines, and looks at the memory while it does.
struct Counter {
    lines: usize,
    most: usize,
}

impl Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.lines += bytes.split(|&b| b == b'\n').count() - 1;
        self.most = self.most.max(own_memory());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 800 MiB of texts that take almost no room in the index, small ones and one block of large ones.
#[test]
fn texts_that_pack_well_are_not_all_unpacked_at_once() {
    let dir = std::env::temp_dir().join(format!("talon_export_memory_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let schema = IndexSchema {
        fields: FieldList::new([("title", "title"), ("log", "keep")]).unwrap(),
        ..IndexSchema::default()
    };
    let eng = TalonEngine::create_empty(&dir, schema).unwrap();
    let doc = |id: u64, kib: usize| DocInput {
        id,
        extra: format!("{{\"log\":\"{}\"}}", "=".repeat(kib * 1024)),
        ..DocInput::default()
    };
    for from in (0..4800).step_by(400) {
        eng.upsert((from..from + 400).map(|id| doc(id, 128)).collect()).unwrap();
        eng.flush_l0(2).unwrap();
    }
    eng.upsert((5000..5008).map(|id| doc(id, 25 * 1024)).collect()).unwrap();
    eng.flush_l0(2).unwrap();
    drop(eng);

    let stored = StoredDocs::open(&dir).unwrap();
    let before = own_memory();
    let mut counter = Counter { lines: 0, most: 0 };
    let written = stored.write_jsonl(&mut counter, |e| panic!("{e}")).unwrap();
    assert_eq!((written, counter.lines), (4808, 4808));
    let added = counter.most.saturating_sub(before);
    assert!(added < 250, "{added} MiB");
    drop(stored);
    std::fs::remove_dir_all(&dir).unwrap();
}
