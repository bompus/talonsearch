//! A manifest from someone else's folder can have a name of any length, and checking its hash makes no copy of it.

#[path = "support/dir.rs"]
mod dir;
#[path = "support/memory.rs"]
mod memory;
use dir::TempDir;

use serde_json::Value;
use std::fs;
use talonsearch_core::{IndexSchema, TalonEngine};

#[test]
fn a_manifest_that_fails_its_hash_check_is_in_memory_only_as_read() {
    const NAME: usize = 32 << 20;
    let root = TempDir::of("manifest_memory", "index", false);
    drop(TalonEngine::create_empty(&root.0, IndexSchema::default()).unwrap());
    let path = root.0.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(manifest["hash"].is_u64());
    manifest["complete"] = "x".repeat(NAME).into();
    fs::write(&path, manifest.to_string()).unwrap();
    drop(manifest);

    let (took, opened) = memory::most(|| TalonEngine::open(&root.0).map(drop));
    let error = opened.unwrap_err().to_string();
    assert!(error.contains("failed its manifest hash check"), "{error}");
    // The file, and the name as parsed.
    assert!(took < NAME * 5 / 2, "{} MiB", took >> 20);
}
