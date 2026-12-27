//! A stored document that cannot be read is an error, and never looks as if it were not there.

use serde_json::json;
use std::path::{Path, PathBuf};
use talonsearch_core::{
    CompleteRequest, DocInput, DocRef, FilterSpec, IdsRequest, IndexSchema, ParsedSearchRequest,
    SearchRequest, SeveralIndexes, TalonEngine,
};

/// Two blocks of eight documents. Those of the first have `mug`, those of the second `cup`, and all `all`.
fn docs(engine: &TalonEngine, texts: bool) -> Vec<DocInput> {
    let doc = |n: u64| {
        let id = if texts { json!(format!("k{n:02}")) } else { json!(n) };
        // Stored in the order of the tenants.
        let word = if n <= 8 { "mug" } else { "cup" };
        json!({ "id": id, "tenant_id": n, "title": format!("{word} {n}"), "body": "all saucers" })
    };
    let all: Vec<_> = (1..=16).map(doc).collect();
    engine.mapper().parse_docs(json!(all).to_string().as_bytes()).unwrap()
}

fn damage_first_block(root: &Path) {
    let segment = std::fs::read_dir(root).unwrap().map(|e| e.unwrap().path());
    let segment = segment.filter(|p| p.join("docstore.bin").exists()).last().unwrap();
    let index = std::fs::read(segment.join("docstore.idx")).unwrap();
    let start = |n: usize| u32::from_le_bytes(index[8 + 4 * n..][..4].try_into().unwrap()) as usize;
    assert_eq!(index[4], 2, "blocks");
    let mut stored = std::fs::read(segment.join("docstore.bin")).unwrap();
    stored[start(0) + 8..start(1)].fill(0xff);
    std::fs::write(segment.join("docstore.bin"), stored).unwrap();
}

/// An index whose first block is damaged, and its documents.
fn damaged(name: &str, texts: bool) -> (PathBuf, TalonEngine, Vec<DocInput>) {
    let root = std::env::temp_dir().join(format!("talon_damaged_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let kind = if texts { "string" } else { "integer" };
    let schema: IndexSchema = serde_json::from_value(json!({ "id_type": kind })).unwrap();
    let engine = TalonEngine::create_empty(&root, schema).unwrap();
    let docs = docs(&engine, texts);
    engine.upsert(docs.clone()).unwrap();
    engine.flush_l0(1).unwrap();
    drop(engine);
    damage_first_block(&root);
    let engine = TalonEngine::open(&root).unwrap();
    (root, engine, docs)
}

fn ask(engine: &TalonEngine, mut req: serde_json::Value) -> SearchRequest {
    req["limit"] = json!(50);
    let req: ParsedSearchRequest = serde_json::from_value(req).unwrap();
    req.into_search_request(engine.mapper()).unwrap()
}

fn assert_unreadable<T: std::fmt::Debug>(got: std::io::Result<T>, what: &str) {
    let e = got.map(|_| "an answer").expect_err(what);
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{what}: {e}");
    assert!(e.to_string().contains("cannot be read: block 0 of seg_"), "{what}: {e}");
}

#[test]
fn everything_that_needs_a_damaged_document_fails() {
    for texts in [false, true] {
        let (root, engine, docs) = damaged(if texts { "texts" } else { "numbers" }, texts);
        let refs = |ids: std::ops::Range<usize>| -> Vec<DocRef> {
            docs[ids].iter().map(|d| DocRef { id: d.id, key: d.key.clone() }).collect()
        };
        assert_unreadable(engine.get_doc(docs[2].id), "get_doc");
        assert_unreadable(engine.get_refs(&refs(6..10)), "get_refs");
        assert_unreadable(engine.write_refs(&refs(6..10), 1 << 20, &mut Vec::new()), "write_refs");
        assert_eq!(engine.get_docs(&[docs[9].id, 77]).unwrap(), [Some(docs[9].clone()), None]);

        for (more, reads) in [
            (json!({}), texts),
            (json!({ "include_docs": true }), true),
            (json!({ "highlight": true }), true),
            (json!({ "explain": true }), true),
        ] {
            let req = |q: &str| {
                let mut req = more.clone();
                req["q"] = json!(q);
                ask(&engine, req)
            };
            for q in ["mug", "all", "*"] {
                let (got, what) = (engine.search(&req(q)), format!("{q} {more}"));
                // Without words, there is nothing to mark.
                if reads && (texts || q != "*" || more.get("highlight").is_none()) {
                    assert_unreadable(got, &what);
                } else {
                    assert_eq!(got.unwrap().hits.len(), if q == "mug" { 8 } else { 16 }, "{what}");
                }
            }
            // The others are not affected.
            assert_eq!(engine.search(&req("cup")).unwrap().hits.len(), 8, "{more}");
            let several = SeveralIndexes::new(vec![("a", &engine), ("b", &engine)]);
            if let Ok(several) = several {
                assert_eq!(several.search(&req("mug")).is_err(), reads, "{more}");
            }
        }
        let typo = json!({ "q": "saucerz", "correct_typos": true });
        assert_unreadable(engine.search(&ask(&engine, typo)), "correct_typos");
        assert_unreadable(engine.complete(&CompleteRequest::new("sauc")), "complete");

        let ids = |q: &str| {
            let asked = IdsRequest { q: Some(q.to_owned()), ..IdsRequest::default() };
            let (req, limit) = asked.into_search(engine.mapper()).unwrap();
            engine.search_ids(&req, limit).unwrap().into_packed()
        };
        if texts {
            assert_unreadable(ids("all"), "ids");
        } else {
            // Sixteen numbers, after what comes before them.
            assert!(ids("all").unwrap().len() > 16);
        }
        ids("cup").unwrap();

        let patch = json!([{ "id": docs[0].id, "title": "new" }]);
        if !texts {
            let patches = engine.mapper().parse_patches(patch.to_string().as_bytes()).unwrap();
            assert_unreadable(engine.update(&patches), "update");
        }
        engine.upsert(docs[15..].to_vec()).unwrap();
        assert_unreadable(engine.compact(1), "compact");
        drop(engine);
        std::fs::remove_dir_all(&root).unwrap();
    }
}

/// Without the bitmaps, a filter on a customer would find nothing, and one that leaves out drafts would
/// show them.
#[test]
fn no_filter_is_applied_with_damaged_bitmaps() {
    let root = std::env::temp_dir().join(format!("talon_bitmaps_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let engine = TalonEngine::create_empty(&root, IndexSchema::default()).unwrap();
    engine.upsert(docs(&engine, false)).unwrap();
    engine.flush_l0(1).unwrap();
    drop(engine);
    let segments = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().path().join("roaring.bin"));
    let file = segments.into_iter().find(|p| p.exists()).unwrap();
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[12..].fill(0xff);
    std::fs::write(&file, bytes).unwrap();
    let engine = TalonEngine::open(&root).unwrap();
    let filter = json!({ "tenant_id": 3 });
    let refused = |got: Option<std::io::Error>, what: &str| {
        let e = got.unwrap_or_else(|| panic!("{what} has an answer"));
        assert!(e.to_string().contains("roaring.bin is damaged"), "{what}: {e}");
    };
    for more in [
        json!({ "filter": filter }),
        json!({ "filter": { "exclude_statuses": ["draft"] } }),
        json!({ "need_facets": true }),
        json!({ "sort_by": "year_desc" }),
    ] {
        let mut req = more.clone();
        req["q"] = json!("all");
        let req = ask(&engine, req);
        refused(engine.search(&req).err(), &more.to_string());
        refused(engine.first_hits(req, None).err(), &more.to_string());
    }
    let filter: FilterSpec = serde_json::from_value(filter).unwrap();
    let asked = IdsRequest { q: Some("all".into()), filter: filter.clone(), ..Default::default() };
    let (req, limit) = asked.into_search(engine.mapper()).unwrap();
    refused(engine.search_ids(&req, limit).err(), "ids");
    let typed = CompleteRequest { filter: filter.clone(), ..CompleteRequest::new("sauc") };
    refused(engine.complete(&typed).err(), "complete");
    // It would delete nothing of what the source no longer has.
    let sync = engine.sync_begin(filter).unwrap();
    refused(engine.sync_commit(&sync, true).err(), "sync");
    assert_eq!(engine.search(&ask(&engine, json!({ "q": "all" }))).unwrap().hits.len(), 16);
    drop(engine);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn writing_the_documents_again_makes_the_index_whole() {
    for texts in [false, true] {
        for way in ["upsert", "sync", "delete"] {
            let (root, engine, docs) = damaged(&format!("{way}_{texts}"), texts);
            let mut left = &docs[..];
            match way {
                "upsert" => assert_eq!(engine.upsert(docs[..8].to_vec()).unwrap(), 8),
                "sync" => {
                    // It compares with what is stored. Of someone else's documents it cannot tell.
                    let scope = FilterSpec { tenant_id: Some(1), ..FilterSpec::default() };
                    let sync = engine.sync_begin(scope).unwrap();
                    assert_unreadable(engine.sync_put(&sync, docs[..1].to_vec()), "sync_put");
                    let sync = engine.sync_begin(FilterSpec::default()).unwrap();
                    let report = engine.sync_put(&sync, docs.clone()).unwrap();
                    assert_eq!((report.written, report.unchanged), (8, 8));
                    engine.sync_commit(&sync, false).unwrap();
                }
                _ => {
                    let refs = docs[..8].iter().map(|d| DocRef { id: d.id, key: d.key.clone() });
                    assert_eq!(engine.delete_refs(&refs.collect::<Vec<_>>()).unwrap(), 8);
                    left = &docs[8..];
                }
            }
            engine.compact(1).unwrap();
            let ids: Vec<u64> = left.iter().map(|d| d.id).collect();
            assert!(engine.get_docs(&ids).unwrap().into_iter().flatten().eq(left.iter().cloned()));
            let all = ask(&engine, json!({ "q": "all", "include_docs": true, "highlight": true }));
            assert_eq!(engine.search(&all).unwrap().hits.len(), left.len());
            drop(engine);
            std::fs::remove_dir_all(&root).unwrap();
        }
    }
}

/// Why a search finds nothing is told by counts, which need no text.
#[test]
fn the_reason_for_no_hits_needs_no_document() {
    for texts in [false, true] {
        let (root, engine, docs) = damaged(&format!("reason_{texts}"), texts);
        let prefix = json!({
            "query": { "kind": "prefix", "prefix": "mu", "highlight": true },
            "exclude_terms": ["mug"], "explain": true,
        });
        let mut asked: Vec<SearchRequest> = ["nonexistent", "mug AND nonexistent", "mug -mug"]
            .map(|q| ask(&engine, json!({ "q": q, "explain": true, "highlight": true })))
            .into();
        asked.push(serde_json::from_value(prefix).unwrap());
        let reasons = || -> Vec<serde_json::Value> {
            let why = |req| engine.search(req).unwrap().no_hits.unwrap();
            asked.iter().map(|req| serde_json::to_value(why(req)).unwrap()).collect()
        };
        let damaged = reasons();
        for why in &damaged {
            assert_eq!(why["documents"], 16, "{why}");
        }
        assert_eq!(damaged[1]["words"][0]["documents"], 8, "{}", damaged[1]);
        for why in &damaged[2..] {
            assert_eq!(why["without_excluded"], 8, "{why}");
        }
        // The same as from an index that is whole.
        engine.upsert(docs[..8].to_vec()).unwrap();
        engine.flush_l0(1).unwrap();
        assert_eq!(reasons(), damaged);
        drop(engine);
        std::fs::remove_dir_all(&root).unwrap();
    }
}

/// A block says in one byte how many documents it has. A wrong number must not lose some in a merge, nor
/// read those of the next block.
#[test]
fn a_large_block_with_a_wrong_number_of_documents_is_refused() {
    let root = std::env::temp_dir().join(format!("talon_number_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let engine = TalonEngine::create_empty(&root, IndexSchema::default()).unwrap();
    let doc = |id: u64| {
        let body = if id == 3 || id == 10 { "- ".repeat(800_000) } else { "small".to_owned() };
        DocInput { id, title: "mug".into(), body, ..DocInput::default() }
    };
    // The second block ends the segment with four documents.
    engine.upsert((1..=12).map(doc).collect()).unwrap();
    engine.flush_l0(1).unwrap();
    drop(engine);
    let segment = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().path());
    let segment = segment.filter(|p| p.join("docstore.bin").exists()).last().unwrap();
    let index = std::fs::read(segment.join("docstore.idx")).unwrap();
    let start = |n: usize| u32::from_le_bytes(index[8 + 4 * n..][..4].try_into().unwrap()) as usize;
    let right = std::fs::read(segment.join("docstore.bin")).unwrap();
    for (block, first, slots) in [(0, 1, 8), (1, 9, 4)] {
        assert_eq!(right[start(block) + 4], slots);
        for number in [0, 1, slots - 1, slots + 1, 136, 255] {
            let mut wrong = right.clone();
            wrong[start(block) + 4] = number;
            std::fs::write(segment.join("docstore.bin"), wrong).unwrap();
            let engine = TalonEngine::open(&root).unwrap();
            let refused = |got: std::io::Error| {
                assert!(got.to_string().contains(&format!("block {block} of ")), "{number}: {got}");
            };
            refused(engine.get_doc(first).unwrap_err());
            // Something to merge with.
            engine.upsert(vec![doc(13)]).unwrap();
            refused(engine.compact(1).unwrap_err());
            assert_eq!(engine.sizes().documents, 13, "{number}");
            drop(engine);
        }
    }
    std::fs::write(segment.join("docstore.bin"), right).unwrap();
    let engine = TalonEngine::open(&root).unwrap();
    engine.compact(1).unwrap();
    assert_eq!(engine.get_docs(&[1, 3, 10, 12]).unwrap(), [1, 3, 10, 12].map(|id| Some(doc(id))));
    drop(engine);
    std::fs::remove_dir_all(&root).unwrap();
}
