//! Hash-chained manifest generations: each published generation names the hash of the one
//! before it, and a manifest whose fields no longer hash to the stored value is refused.

use serde_json::Value;
use std::io::ErrorKind;
use talonsearch_core::{DocInput, IndexSchema, TalonEngine};

use crate::dir::TempDir;

fn manifest(root: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(root.join("manifest.json")).unwrap()).unwrap()
}

fn docs(ids: std::ops::RangeInclusive<u64>) -> Vec<DocInput> {
    ids.map(|id| DocInput { id, title: format!("chain document {id}"), ..DocInput::default() })
        .collect()
}

#[test]
fn each_generation_chains_to_the_hash_of_the_one_before_it() {
    let dir = TempDir::of("chain", "links", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let first = manifest(&dir.0);
    assert_eq!(first["generation"], 1);
    assert!(first.get("prev_hash").is_none(), "generation 1 has no predecessor: {first}");
    let first_hash = first["hash"].as_u64().expect("generation 1 is sealed");
    assert_ne!(first_hash, 0);

    eng.upsert(docs(1..=3)).unwrap();
    eng.flush_l0(1).unwrap();
    let second = manifest(&dir.0);
    assert_eq!(second["generation"], 2);
    assert_eq!(second["prev_hash"], first_hash, "generation 2 chains to generation 1");
    let second_hash = second["hash"].as_u64().unwrap();
    assert_ne!(second_hash, first_hash);

    eng.upsert(docs(4..=6)).unwrap();
    eng.compact(1).unwrap();
    // Compacting flushes the log first, so it publishes more than one generation; the next
    // single publish must chain to whatever head it leaves.
    let head = manifest(&dir.0);
    assert!(head["generation"].as_u64().unwrap() > second["generation"].as_u64().unwrap());
    eng.upsert(docs(7..=9)).unwrap();
    eng.flush_l0(1).unwrap();
    let third = manifest(&dir.0);
    assert_eq!(third["generation"].as_u64().unwrap(), head["generation"].as_u64().unwrap() + 1);
    assert_eq!(third["prev_hash"], head["hash"], "the next generation chains to the head");
    drop(eng);

    // The head of the chain opens and searches as before.
    let eng = TalonEngine::open(&dir.0).unwrap();
    assert_eq!(eng.search_parsed("chain", 10).unwrap().total_hits, 9);
}

#[test]
fn a_manifest_whose_fields_were_edited_is_refused_naming_its_generation() {
    let dir = TempDir::of("chain", "edited", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert(docs(1..=3)).unwrap();
    eng.flush_l0(1).unwrap();
    drop(eng);

    // One digit of `next_seg_id` changes: the JSON still parses, the segment names are still
    // plausible, and only the hash says this manifest is not the one that was published.
    let mut edited = manifest(&dir.0);
    let generation = edited["generation"].as_u64().unwrap();
    let next = edited["next_seg_id"].as_u64().unwrap();
    edited["next_seg_id"] = Value::from(next + 1);
    std::fs::write(dir.0.join("manifest.json"), serde_json::to_vec_pretty(&edited).unwrap())
        .unwrap();

    for open in [
        TalonEngine::open(&dir.0).map(|_| ()),
        TalonEngine::open_read_only_live(&dir.0).map(|_| ()),
    ] {
        let error = open.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{error}");
        let error = error.to_string();
        assert!(error.contains(&format!("generation {generation}")), "{error}");
        assert!(error.contains("hash"), "{error}");
        // The way out it names must be one that exists: `upgrade` and export read this same
        // manifest first, so neither can rebuild a hash-damaged index. A verified backup, or
        // the original source documents, are the repairs that remain.
        assert!(error.contains("verified backup"), "{error}");
        assert!(error.contains("original source"), "{error}");
        assert!(!error.contains("upgrade"), "{error}");
    }
}

/// A head manifest damaged while the engine is open must stop the next publication before
/// anything is renamed over it: the failed flush leaves the damaged bytes exactly as they are,
/// and once a valid head is restored the retry chains onto it.
#[test]
fn a_damaged_head_blocks_publication_until_a_valid_head_is_restored() {
    let dir = TempDir::of("chain", "damaged_head", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert(docs(1..=3)).unwrap();
    eng.flush_l0(1).unwrap();
    let valid_bytes = std::fs::read(dir.0.join("manifest.json")).unwrap();
    let valid = manifest(&dir.0);
    let generation = valid["generation"].as_u64().unwrap();
    let head_hash = valid["hash"].as_u64().unwrap();

    eng.upsert(docs(4..=6)).unwrap();
    let mut damaged: Value = serde_json::from_slice(&valid_bytes).unwrap();
    damaged["next_seg_id"] = Value::from(damaged["next_seg_id"].as_u64().unwrap() + 1);
    let damaged_bytes = serde_json::to_vec_pretty(&damaged).unwrap();
    std::fs::write(dir.0.join("manifest.json"), &damaged_bytes).unwrap();

    let error = eng.flush_l0(1).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData, "{error}");
    let error = error.to_string();
    assert!(error.contains(&format!("generation {generation}")), "{error}");
    assert!(error.contains("hash"), "{error}");
    assert_eq!(
        std::fs::read(dir.0.join("manifest.json")).unwrap(),
        damaged_bytes,
        "a refused publication must not overwrite the damaged head or chain from 0 over it",
    );

    std::fs::write(dir.0.join("manifest.json"), &valid_bytes).unwrap();
    eng.flush_l0(1).unwrap();
    let retried = manifest(&dir.0);
    assert_eq!(retried["generation"].as_u64().unwrap(), generation + 1);
    assert_eq!(retried["prev_hash"], head_hash, "the retry chains onto the restored head");
    drop(eng);
    let eng = TalonEngine::open(&dir.0).unwrap();
    assert_eq!(eng.search_parsed("chain", 10).unwrap().total_hits, 6);
}

/// A live reader opened before a flush must report a damaged head as a damaged-index
/// error on its next search, never silently serve its stale snapshot.
#[test]
fn a_live_reader_reports_a_damaged_head_instead_of_serving_stale_results() {
    let dir = TempDir::of("chain", "live_damaged", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert(docs(1..=3)).unwrap();
    eng.flush_l0(1).unwrap();
    let reader = TalonEngine::open_read_only_live(&dir.0).unwrap();
    assert_eq!(reader.search_parsed("chain", 10).unwrap().total_hits, 3, "prime the reader");

    eng.upsert(docs(4..=6)).unwrap();
    eng.flush_l0(1).unwrap();
    let mut edited = manifest(&dir.0);
    edited["next_seg_id"] = Value::from(edited["next_seg_id"].as_u64().unwrap() + 1);
    std::fs::write(dir.0.join("manifest.json"), serde_json::to_vec_pretty(&edited).unwrap())
        .unwrap();

    let error = reader.search_parsed("chain", 10).unwrap_err();
    assert!(
        talonsearch_core::is_damaged(&error),
        "live reader must surface the damaged head, got: {error}"
    );

    // A damaged head whose edit also breaks a segment name still surfaces as damage
    // (the seal verifies before structural validation), naming its generation.
    let mut seg_head = manifest(&dir.0);
    let seg_generation = seg_head["generation"].as_u64().unwrap();
    assert!(seg_head["segments"].as_array().is_some_and(|segs| !segs.is_empty()));
    seg_head["segments"][0]["name"] = Value::from("seg_x");
    std::fs::write(dir.0.join("manifest.json"), serde_json::to_vec_pretty(&seg_head).unwrap())
        .unwrap();
    let error = reader.search_parsed("chain", 10).unwrap_err();
    assert!(
        talonsearch_core::is_damaged(&error),
        "segment-name damage must surface as damaged, got: {error}"
    );
    assert!(error.to_string().contains(&format!("generation {seg_generation}")), "{error}");
    drop((reader, eng));
}

#[test]
fn a_reformatted_manifest_still_verifies() {
    let dir = TempDir::of("chain", "reformatted", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert(docs(1..=3)).unwrap();
    eng.flush_l0(1).unwrap();
    drop(eng);

    // Whitespace and key order are not part of what was sealed; the fields are.
    let compact = manifest(&dir.0).to_string();
    std::fs::write(dir.0.join("manifest.json"), compact).unwrap();
    let eng = TalonEngine::open(&dir.0).unwrap();
    assert_eq!(eng.search_parsed("chain", 10).unwrap().total_hits, 3);
}
