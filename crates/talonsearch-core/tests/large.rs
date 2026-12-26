//! Documents of many MiB, through everything that reads them again.

use serde_json::json;
use std::path::PathBuf;
use talonsearch_core::freeze::freeze;
use talonsearch_core::{
    DocInput, FilterSpec, IndexSchema, ParsedSearchRequest, SearchHit, TalonEngine,
};

const MIB: usize = 1 << 20;

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("talon_large_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A document with this many MiB in the text that is searched, and in a field that is only stored.
fn doc(id: u64, searched: usize, stored: usize) -> DocInput {
    let extra = json!({ "price": id, "notes": "n".repeat(stored * MIB) }).to_string();
    DocInput {
        id,
        title: format!("mug {id}"),
        body: format!("begins{id} {} finale{id}", "- ".repeat(searched * MIB / 2)),
        extra,
        ..DocInput::default()
    }
}

fn search(engine: &TalonEngine, query: &str, docs: bool) -> Vec<SearchHit> {
    let asked = json!({ "q": query, "limit": 50, "sort_by": "id_asc", "include_docs": docs, "highlight": true });
    let asked: ParsedSearchRequest = serde_json::from_value(asked).unwrap();
    engine.search(&asked.into_search_request(engine.mapper()).unwrap()).unwrap().hits
}

fn check(engine: &TalonEngine, docs: &[DocInput], when: &str) {
    let ids: Vec<u64> = docs.iter().map(|d| d.id).collect();
    let got = engine.get_docs(&ids).unwrap();
    for (doc, got) in docs.iter().zip(got) {
        // Not `assert_eq`, which would print all of it.
        assert!(got.as_ref() == Some(doc), "{when}: document {} came back changed", doc.id);
        assert!(engine.get_doc(doc.id).unwrap().as_ref() == Some(doc), "{when}: {}", doc.id);
        let hits = search(engine, &format!("finale{}", doc.id), false);
        let snippet = hits[0].snippet.as_deref().unwrap_or_default();
        assert!(snippet.contains(&format!("<mark>finale{}</mark>", doc.id)), "{when}: {snippet}");
    }
    let hits = search(engine, "mug", true);
    assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), ids, "{when}");
    for (hit, doc) in hits.iter().zip(docs) {
        assert!(hit.doc.as_ref() == Some(doc), "{when}: hit {}", doc.id);
        assert!(hit.highlighted_title.is_some(), "{when}: hit {}", doc.id);
    }
}

#[test]
fn documents_of_many_mib_come_back_from_everywhere() {
    let schema: IndexSchema =
        serde_json::from_value(json!({ "stored": ["price", "notes"] })).unwrap();
    for (name, mut docs) in [
        ("one", vec![doc(1, 17, 0)]),
        ("one_stored", vec![doc(1, 0, 70)]),
        ("eight", (1..=8).map(|id| doc(id, 2, 1)).collect::<Vec<_>>()),
        // Two blocks: in the first, one is large, and in the second, none.
        ("mixed", (1..=16).map(|id| doc(id, usize::from(id == 3) * 17, 0)).collect()),
    ] {
        let dir = folder(name);
        let root = dir.join("index");
        let engine = TalonEngine::create_empty(&root, schema.clone()).unwrap();
        let reader = TalonEngine::open_read_only_live(&root).unwrap();
        engine.upsert(docs.clone()).unwrap();
        check(&engine, &docs, "in memory");
        check(&reader, &docs, "a reader of the log");
        engine.flush_l0(2).unwrap();
        check(&engine, &docs, "flushed");
        check(&reader, &docs, "a reader of the files");

        let sync = engine.sync_begin(FilterSpec::default()).unwrap();
        let report = engine.sync_put(&sync, docs.clone()).unwrap();
        assert_eq!((report.unchanged, report.written), (docs.len(), 0), "{name}");
        engine.sync_commit(&sync, false).unwrap();

        // Only one field changes.
        let last = docs.last_mut().unwrap();
        let patch = json!([{ "id": last.id, "title": "mug again" }]).to_string();
        let patches = engine.mapper().parse_patches(patch.as_bytes()).unwrap();
        let report = engine.update(&patches).unwrap();
        assert_eq!((report.updated, report.missing.len()), (1, 0), "{name}");
        last.title = "mug again".into();
        check(&engine, &docs, "updated");
        engine.compact(2).unwrap();
        check(&engine, &docs, "compacted");
        check(&reader, &docs, "a reader after the merge");

        freeze(&root, &dir.join("copy")).unwrap();
        check(&TalonEngine::open(&dir.join("copy")).unwrap(), &docs, "a backup");
        drop((engine, reader));
        check(&TalonEngine::open(&root).unwrap(), &docs, "opened again");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
