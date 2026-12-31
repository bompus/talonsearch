//! A stored document that cannot be read is an error, and never looks as if it were not there.

use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use talonsearch_core::{
    CompleteRequest, DocInput, DocRef, FilterSpec, IdsRequest, IndexSchema, SearchBody,
    SearchRequest, SeveralIndexes, SortBy, TalonEngine,
};

/// Two blocks of eight documents. Those of the first have `mug`, those of the second `cup`, and all `all`.
fn docs(engine: &TalonEngine, texts: bool) -> Vec<DocInput> {
    let doc = |n: u64| {
        let id = if texts { json!(format!("k{n:02}")) } else { json!(n) };
        // Stored in the order of the tenants.
        let word = if n <= 8 { "mug" } else { "cup" };
        // Text that does not pack well, so that no part of the file has documents of both blocks.
        let mut seed = n;
        let mut next = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            format!("x{:x}", seed >> 16)
        };
        let filler = (0..200).map(|_| next()).collect::<Vec<_>>().join(" ");
        let body = format!("all saucers brulée {filler}");
        json!({ "id": id, "customer": n, "title": format!("{word} {n}"), "body": body })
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

fn schema(texts: bool) -> IndexSchema {
    serde_json::from_value(json!({
        "fields": {
            "id": if texts { "text_id" } else { "id" }, "title": "title", "body": "text", "customer": "customer",
        },
        "typed_words_first": texts,
    }))
    .unwrap()
}

/// An index whose first block is damaged, and its documents.
fn damaged(name: &str, texts: bool) -> (PathBuf, TalonEngine, Vec<DocInput>) {
    let root = std::env::temp_dir().join(format!("talon_damaged_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let engine = TalonEngine::create_empty(&root, schema(texts)).unwrap();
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
    let req: SearchBody = serde_json::from_value(req).unwrap();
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
        let typo = |q: &str| engine.search(&ask(&engine, json!({ "q": q, "allow_typos": true })));
        assert_unreadable(typo("brulle"), "allow_typos");
        // A similar word without accents is shown without a document.
        let plain = typo("saucerz");
        if texts {
            assert_unreadable(plain, "allow_typos");
        } else {
            let got = plain.unwrap();
            assert_eq!((got.hits.len(), &*got.similar_words[0].similar[0]), (16, "saucers"));
        }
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
    let engine = TalonEngine::create_empty(&root, schema(false)).unwrap();
    engine.upsert(docs(&engine, false)).unwrap();
    engine.flush_l0(1).unwrap();
    drop(engine);
    let segments = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().path().join("roaring.bin"));
    let file = segments.into_iter().find(|p| p.exists()).unwrap();
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[12..].fill(0xff);
    std::fs::write(&file, bytes).unwrap();
    let engine = TalonEngine::open(&root).unwrap();
    let refused = |got: Option<std::io::Error>, what: &str| {
        let e = got.unwrap_or_else(|| panic!("{what} has an answer"));
        assert!(e.to_string().contains("roaring.bin is damaged"), "{what}: {e}");
    };
    let filter = {
        let mut s = FilterSpec::default();
        s.tenant_id = Some(3);
        s
    };
    let drafts = Some(vec!["draft".into()]);
    let drafts = {
        let mut s = FilterSpec::default();
        s.exclude_statuses = drafts;
        s
    };
    let all = || ask(&engine, json!({ "q": "all" }));
    for (what, req) in [
        ("customer", SearchRequest { filter: filter.clone(), ..all() }),
        ("drafts", SearchRequest { filter: drafts, ..all() }),
        ("facets", SearchRequest { need_facets: true, ..all() }),
        ("years", SearchRequest { sort_by: SortBy::YearDesc, ..all() }),
    ] {
        refused(engine.search(&req).err(), what);
        refused(engine.first_hits(req, None).err(), what);
    }
    let asked = IdsRequest { q: Some("all".into()), ..Default::default() };
    let (req, limit) = asked.into_search(engine.mapper()).unwrap();
    let req = SearchRequest { filter: filter.clone(), ..req };
    refused(engine.search_ids(&req, limit).err(), "ids");
    let typed = CompleteRequest { filter: filter.clone(), ..CompleteRequest::new("sauc") };
    refused(engine.complete(&typed).err(), "complete");
    // It would delete nothing of what the source no longer has.
    let sync = engine.sync_begin(filter).unwrap();
    refused(engine.sync_commit(&sync, true).err(), "sync");
    assert_eq!(engine.search(&all()).unwrap().hits.len(), 16);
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
                    let scope = {
                        let mut s = FilterSpec::default();
                        s.tenant_id = Some(1);
                        s
                    };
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
        asked.push(ask(&engine, prefix));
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
    let engine = TalonEngine::create_empty(&root, schema(false)).unwrap();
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

fn copy_all(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().map(Result::unwrap) {
        if entry.path().is_dir() {
            copy_all(&entry.path(), &to.join(entry.file_name()));
        } else {
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

/// Two segments with deleted documents, and some more in memory.
fn busy_index(root: &Path, texts: bool) {
    let _ = std::fs::remove_dir_all(root);
    let schema = json!({ "fields": {
        "id": if texts { "text_id" } else { "id" }, "title": "title", "body": "text", "customer": "customer",
        "status": "filter", "year": "number", "category": "filter", "price": "keep",
    }, "typed_words_first": texts });
    let engine = TalonEngine::create_empty(root, serde_json::from_value(schema).unwrap()).unwrap();
    let doc = |n: u64, version: u64| {
        let words = ["mug", "cup", "saucer", "teapot", "kettle", "sugar", "spoon"];
        let word = |at: u64| words[(at % 7) as usize];
        let (id, status) = (n * 977 % 1009, ["new", "old", "draft"][(n % 3) as usize]);
        json!({
            "id": if texts { json!(format!("k{id}")) } else { json!(id) },
            "customer": n % 4, "year": 2000 + n % 9, "status": status,
            "category": format!("c{}", n % 5), "title": format!("{} {}", word(n), word(n / 7)),
            "body": format!("a {} and a {} of version {version} with number{n}", word(n / 2), word(n / 3)),
            "price": n,
        })
    };
    let write = |from: u64, to: u64, version: u64| {
        let docs: Vec<_> = (from..to).map(|n| doc(n, version)).collect();
        let docs = engine.mapper().parse_docs(json!(docs).to_string().as_bytes()).unwrap();
        engine.upsert(docs).unwrap();
    };
    write(0, 500, 1);
    engine.flush_l0(1).unwrap();
    write(450, 800, 2);
    engine.flush_l0(1).unwrap();
    // Replaces some of both, which the flush after it saves as deleted.
    write(440, 460, 3);
    write(790, 795, 3);
    engine.flush_l0(1).unwrap();
    write(100, 104, 4);
}

/// A request, and its answer or error.
type Answer = (String, Result<String, String>);

/// The answers to requests of all kinds.
fn answers(engine: &TalonEngine) -> Vec<Answer> {
    let mut out = Vec::new();
    let mut add = |what: String, got: std::io::Result<String>| {
        let got = got.map_err(|e| {
            assert!(talonsearch_core::is_damaged(&e), "{what}: {e}");
            e.to_string()
        });
        out.push((what, got));
    };
    let json = |v: serde_json::Result<String>| v.unwrap();
    for req in [
        json!({ "q": "mug" }),
        json!({ "q": "mug saucer", "need_exact_total": true, "offset": 7 }),
        json!({ "q": "\"mug and a\"" }),
        json!({ "q": "@title teapot kettle" }),
        json!({ "q": "sauc*", "highlight": true }),
        json!({ "q": "*umbe*" }),
        json!({ "q": "kettel~1" }),
        json!({ "q": "kettel spoon", "allow_typos": true }),
        json!({ "q": "*", "sort": ["-id"], "include_docs": true }),
        json!({ "q": "version", "sort": ["year"], "facets": ["category"] }),
        json!({ "q": "cup", "filter": { "customer": 2, "status": { "not": "draft" } } }),
        json!({ "q": "spoon", "exclude_terms": ["mug"], "weights": { "title": 3, "body": 1 } }),
        json!({ "q": "number123", "explain": true, "include_docs": true }),
        json!({ "q": "nothingatall" }),
        // Several parts, and phrases with cut ends.
        json!({ "q": "\"mug and a\" OR sauc* OR kettel~1", "need_exact_total": true }),
        json!({ "q": "(teapot OR *umbe*) AND version -(\"a cup\" sugar)", "highlight": true }),
        json!({ "q": "@title (spoon AND ke*) @body \"a sugar\"~2", "sort": ["-year"] }),
        json!({ "q": "\"*ettle and a sau*\"", "highlight": true, "explain": true }),
        json!({ "q": "\"*ar and\" AND NOT te*", "filter": { "customer": 1 }, "facets": ["status"] }),
        json!({ "q": "(kettel AND cup) OR \"nothing at all\"", "allow_typos": true }),
        json!({ "q": "kettles mugs" }),
        json!({ "q": "kettel spoons", "allow_typos": true }),
    ] {
        let mut asked = req.clone();
        asked["limit"] = json!(30);
        let found = engine.search(&ask_as(engine, asked));
        add(req.to_string(), found.map(|r| json(serde_json::to_string(&r))));
    }
    for query in [
        json!({ "kind": "combined",
            "all": [{ "kind": "phrase", "terms": ["mug", "and", "a"] }],
            "any": [{ "kind": "prefix", "prefix": "su" }, { "kind": "infix", "needle": "ettl" }],
            "none": [{ "kind": "combined",
                "all": [{ "kind": "terms", "terms": ["cup"], "field_mask": "title" }],
                "none": [{ "kind": "fuzzy", "term": "spon", "max_dist": 1 }] }],
            "prefer": [{ "kind": "terms", "terms": ["version", "3"], "require_all": true }],
            "highlight": true }),
        json!({ "kind": "phrase", "terms": ["up", "and", "a", "s"], "open_start": true, "open_end": true,
            "field_mask": "text" }),
    ] {
        let req = json!({ "query": query, "limit": 30, "explain": true });
        let found = engine.search(&ask_as(engine, req));
        add(query.to_string(), found.map(|r| json(serde_json::to_string(&r))));
    }
    let typed = |q: &str| engine.complete(&CompleteRequest::new(q));
    for q in ["sp", "number1", "version t"] {
        add(format!("complete {q}"), typed(q).map(|r| json(serde_json::to_string(&r))));
    }
    for q in
        ["and", "mug", "\"a cup\"", "nu*", "\"*up and\"", "(mug OR te*) AND \"a sugar\" -spoon"]
    {
        let asked = IdsRequest { q: Some(q.into()), ..IdsRequest::default() };
        let (req, limit) = asked.into_search(engine.mapper()).unwrap();
        let found = engine.search_ids(&req, limit).and_then(|found| {
            let mut out = Vec::new();
            let mut found = found;
            while found.write_json(&mut out, 1 << 20)? {}
            // Text IDs come in no order that means anything.
            let mut answer: serde_json::Value = serde_json::from_slice(&out)?;
            answer["ids"].as_array_mut().unwrap().sort_by_key(ToString::to_string);
            Ok(answer.to_string())
        });
        add(format!("ids {q}"), found);
    }
    for n in [0u64, 7, 440, 455, 500, 793, 799, 5000] {
        let id = n * 977 % 1009;
        let id = if engine.mapper().has_string_ids() { json!(format!("k{id}")) } else { json!(id) };
        let id = engine.mapper().parse_ref(&id).unwrap();
        add(format!("document {n}"), engine.get_refs(&[id]).map(|d| format!("{d:?}")));
    }
    out
}

fn ask_as(engine: &TalonEngine, req: serde_json::Value) -> SearchRequest {
    let req: SearchBody = serde_json::from_value(req).unwrap();
    req.into_search_request(engine.mapper()).unwrap()
}

/// A closed index of two blocks of documents, and the directory of its segment.
fn undamaged(name: &str) -> (PathBuf, PathBuf, Vec<DocInput>) {
    let root = std::env::temp_dir().join(format!("talon_damaged_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let engine = TalonEngine::create_empty(&root, schema(false)).unwrap();
    let docs = docs(&engine, false);
    engine.upsert(docs.clone()).unwrap();
    engine.flush_l0(1).unwrap();
    drop(engine);
    let segment = newest_segment(&root);
    (root, segment, docs)
}

fn newest_segment(root: &Path) -> PathBuf {
    let all = std::fs::read_dir(root).unwrap().map(|e| e.unwrap().path());
    all.filter(|p| p.join("meta.json").exists()).max().unwrap()
}

fn damage<T: std::fmt::Debug>(got: std::io::Result<T>, what: &str) -> String {
    let e = got.map(|_| "an answer").expect_err(what);
    assert!(talonsearch_core::is_damaged(&e), "{what}: {e}");
    e.to_string()
}

/// One wrong byte anywhere in a file never gives a wrong answer: a request has the answer of the right
/// index, or an error that names the file. The same is true after a merge.
#[test]
fn a_wrong_byte_in_any_file_gives_an_error_or_changes_nothing() {
    for texts in [false, true] {
        let base = std::env::temp_dir().join(format!("talon_bytes_{texts}_{}", std::process::id()));
        let right = base.join("right");
        busy_index(&right, texts);
        let of = |engine: &TalonEngine| {
            let all = answers(engine);
            assert!(all.iter().all(|(_, answer)| answer.is_ok()));
            all
        };
        copy_all(&right, &base.join("merged"));
        let engine = TalonEngine::open(&base.join("merged")).unwrap();
        let expected = of(&engine);
        // A merge changes the average length of a document, and so the scores.
        engine.compact(1).unwrap();
        let merged = of(&engine);
        drop(engine);

        let mut files = Vec::new();
        for entry in std::fs::read_dir(&right).unwrap().map(|e| e.unwrap().path()) {
            if entry.is_dir() {
                files.extend(std::fs::read_dir(&entry).unwrap().map(|e| e.unwrap().path()));
            } else if entry.file_name().unwrap().to_str().unwrap().starts_with("tomb_") {
                files.push(entry);
            }
        }
        files.sort();
        assert!(files.iter().any(|f| f.to_str().unwrap().contains("tomb_")), "{files:?}");
        // Each thread damages files of an index of its own.
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for thread in 0..8 {
                let (base, right, files) = (&base, &right, &files);
                let (next, expected, merged) = (&next, &expected, &merged);
                s.spawn(move || {
                    let root = base.join(format!("index{thread}"));
                    while let Some(file) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                        copy_all(right, &root);
                        let name = file.strip_prefix(right).unwrap();
                        damage_everywhere(name, right, &root, expected, merged);
                        std::fs::remove_dir_all(&root).unwrap();
                    }
                });
            }
        });
        std::fs::remove_dir_all(&base).unwrap();
    }
}

/// `file` with one other bit in many places, then too short, empty or too long.
fn wrong_versions(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let step = bytes.len() / 9 + 1;
    let flipped = (bytes.len() % step..bytes.len()).step_by(step).chain(0..bytes.len().min(1));
    let mut wrong: Vec<(String, Vec<u8>)> = flipped
        .map(|at| {
            let mut bytes = bytes.to_vec();
            bytes[at] ^= 1 << (at % 8);
            (format!("byte {at}"), bytes)
        })
        .collect();
    if !bytes.is_empty() {
        wrong.push(("without its end".into(), bytes[..bytes.len() - 1].to_vec()));
        wrong.push(("without anything".into(), Vec::new()));
    }
    wrong.push(("with more".into(), [bytes, b"x"].concat()));
    wrong
}

fn damage_everywhere(
    file: &Path,
    right: &Path,
    root: &Path,
    expected: &[Answer],
    merged: &[Answer],
) {
    let bytes = std::fs::read(right.join(file)).unwrap();
    let mut noticed = 0;
    for (at, (what, wrong)) in wrong_versions(&bytes).into_iter().enumerate() {
        let what = format!("{} {what}", file.display());
        std::fs::write(root.join(file), wrong).unwrap();
        let engine = match TalonEngine::open(root) {
            Ok(engine) => engine,
            Err(e) => {
                // A flipped format digit can also refuse the index as a later version.
                assert!(
                    talonsearch_core::is_damaged(&e) || e.to_string().contains("later version"),
                    "{what}: {e}"
                );
                noticed += 1;
                continue;
            }
        };
        let errors = |right: &[Answer]| {
            let mut errors = 0;
            for ((asked, right), (_, got)) in right.iter().zip(answers(&engine)) {
                match got {
                    Ok(got) => assert_eq!(&Ok(got), right, "{what}: {asked}"),
                    Err(_) => errors += 1,
                }
            }
            errors
        };
        noticed += usize::from(errors(expected) > 0);
        if at % 4 == 0 {
            // It has the same documents, or says why not.
            match engine.compact(1) {
                Ok(_) => assert_eq!(errors(merged), 0, "{what}, merged"),
                Err(e) => assert!(
                    talonsearch_core::is_damaged(&e) || e.to_string().contains("later version"),
                    "{what}: {e}"
                ),
            }
            drop(engine);
            std::fs::remove_dir_all(root).unwrap();
            copy_all(right, root);
        }
    }
    assert!(noticed > 0, "{}", file.display());
}

/// The documents before the cut can be read, and those after it written again.
#[test]
fn a_cut_file_of_documents_takes_only_its_last_block_along() {
    let (root, segment, docs) = undamaged("cut");
    let file = std::fs::OpenOptions::new().write(true).open(segment.join("docstore.bin")).unwrap();
    file.set_len(file.metadata().unwrap().len() - 1).unwrap();
    let engine = TalonEngine::open(&root).unwrap();
    assert_eq!(engine.get_doc(3).unwrap().unwrap().title, "mug 3");
    assert_eq!(engine.search(&ask(&engine, json!({ "q": "cup" }))).unwrap().total_hits, 8);
    damage(engine.get_doc(12), "a document of the last block");
    engine.upsert(docs[8..].to_vec()).unwrap();
    engine.compact(1).unwrap();
    drop(engine);
    let engine = TalonEngine::open(&root).unwrap();
    for doc in docs {
        assert_eq!(engine.get_doc(doc.id).unwrap().unwrap().title, doc.title);
    }
    drop(engine);
    std::fs::remove_dir_all(&root).unwrap();
}

/// Without its checksums, nothing would notice a wrong byte in the other files.
#[test]
fn a_segment_that_lost_its_checksums_is_damaged_and_an_older_one_is_not() {
    let (root, segment, _) = undamaged("sums");
    std::fs::remove_file(segment.join("sums.bin")).unwrap();
    let said = damage(TalonEngine::open(&root), "without sums.bin");
    assert!(said.contains("sums.bin is damaged (it is missing)"), "{said}");
    // Segments of earlier versions have none, and do not say that they should.
    let meta = segment.join("meta.json");
    let mut old: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
    assert_eq!(old.as_object_mut().unwrap().remove("has_sums"), Some(json!(true)));
    std::fs::write(&meta, old.to_string()).unwrap();
    let engine = TalonEngine::open(&root).unwrap();
    assert_eq!(engine.search(&ask(&engine, json!({ "q": "cup" }))).unwrap().total_hits, 8);
    engine.compact(1).unwrap();
    assert!(newest_segment(&root).join("sums.bin").exists());
    drop(engine);
    std::fs::remove_dir_all(&root).unwrap();
}

/// A search asks only for what it needs, so all others go on.
#[test]
fn a_missing_file_ends_no_search_that_does_not_need_it() {
    // Words and phrases need no table of all words, and no search in the body needs the lists of titles.
    let words = [
        "mug",
        "mug AND saucers",
        "\"all saucers\"",
        "\"mug 3\" OR (cup -saucers)",
        "(mug OR cup) AND \"all saucers\" -(cup saucers)",
        "saucers -mug",
        "*",
    ];
    let in_body = ["saucers", "sauc* AND all", "\"*ll sauc*\" OR zz*", "@body saucers -(*zz* mug)"];
    // Nor does a part that has to be there and is not need the lists of the others.
    let unneeded = [
        "*",
        "zz* OR nothing",
        "zz* AND saucers",
        "\"nothing mug\" AND saucers",
        "\"*zz saucers\" AND saucers",
        "nothing AND (saucers OR mug)",
        "zz* OR (nothing AND mug*) OR (saucers AND \"nothing mug\")",
        "zz* AND @body saucers AND @body (saucers mug*)",
    ];
    for (name, asked) in [
        ("infix.zst", &words[..]),
        ("title_positions.bin", &in_body[..]),
        ("title_postings.bin", &in_body[..]),
        ("positions.bin", &["mug", "mug AND saucers", "sauc* AND (mug OR zz*)", "*"][..]),
        ("postings.bin", &unneeded[..]),
    ] {
        let (root, segment, _) = undamaged("others");
        let ask_all = |engine: &TalonEngine| -> Vec<Vec<(u64, f32)>> {
            let ask_one = |q: &&str| {
                let asked = json!({ "q": q, "limit": 30, "enable_proximity_boost": false });
                let found = engine.search(&ask(engine, asked));
                let hits = found.unwrap_or_else(|e| panic!("{name}, {q}: {e}")).hits;
                hits.iter().map(|hit| (hit.id, hit.score)).collect()
            };
            asked.iter().map(ask_one).collect()
        };
        let right = ask_all(&TalonEngine::open(&root).unwrap());
        assert!(right.iter().flatten().count() > 0, "{name}");
        std::fs::remove_file(segment.join(name)).unwrap();
        assert_eq!(ask_all(&TalonEngine::open(&root).unwrap()), right, "{name}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn a_missing_file_is_damage_and_a_merge_makes_it_again() {
    // Each with a search that needs it.
    for (name, q, hits) in [
        ("dict.zst", "mug", 8),
        ("infix.zst", "*auce*", 16),
        ("postings.bin", "saucers", 16),
        ("title_positions.bin", "\"mug 3\"", 1),
        ("roaring.bin", "tenants", 1),
    ] {
        let (root, segment, docs) = undamaged("missing");
        std::fs::remove_file(segment.join(name)).unwrap();
        let engine = TalonEngine::open(&root).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(engine.get_doc(3).unwrap().unwrap().title, "mug 3", "{name}");
        let asked = match q {
            "tenants" => json!({ "q": "*", "filter": { "customer": 3 } }),
            _ => json!({ "q": q }),
        };
        let said = damage(engine.search(&ask(&engine, asked.clone())), name);
        assert!(said.contains(name) && said.contains("compact the index"), "{said}");
        engine.compact(1).unwrap();
        assert_eq!(engine.search(&ask(&engine, asked)).unwrap().total_hits, hits, "{name}");
        assert_eq!(engine.get_doc(16).unwrap().unwrap().title, docs[15].title);
        drop(engine);
        std::fs::remove_dir_all(&root).unwrap();
    }
    for name in ["meta.json", "docids.bin", "docstore.idx", "docstore.dict", "deleted"] {
        let (root, segment, docs) = undamaged("missing");
        let mut file = segment.join(name);
        if name == "deleted" {
            let engine = TalonEngine::open(&root).unwrap();
            engine.upsert(docs[..1].to_vec()).unwrap();
            engine.flush_l0(1).unwrap();
            let all = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().path());
            let is_it = |p: &PathBuf| p.file_name().unwrap().to_str().unwrap().starts_with("tomb_");
            file = all.into_iter().find(is_it).unwrap();
        }
        if name != "docstore.dict" || file.exists() {
            std::fs::remove_file(&file).unwrap();
            let said = damage(TalonEngine::open(&root), name);
            assert!(said.contains("it is missing"), "{said}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn a_list_of_ids_fails_only_when_it_needs_damaged_ids() {
    let root = std::env::temp_dir().join(format!("talon_damaged_ids_{}", std::process::id()));
    many_ids_of_which_some_are_damaged(&root);
    let engine = TalonEngine::open(&root).unwrap();
    let list = |q: &str, limit: Option<u64>| {
        let asked = IdsRequest { q: Some(q.into()), limit, ..IdsRequest::default() };
        let (req, limit) = asked.into_search(engine.mapper()).unwrap();
        let mut found = engine.search_ids(&req, limit)?;
        let (total, mut ids) = (found.total(), Vec::new());
        while found.left() > 0 {
            found.read_numbers(&mut ids);
        }
        std::io::Result::Ok((total, ids))
    };
    assert_eq!(list("mug", Some(0)).unwrap(), (6000, vec![]));
    assert_eq!(list("cup", None).unwrap(), (2, vec![1, 5]));
    damage(list("mug", None), "all IDs");
    damage(list("mug", Some(1)), "the first ID");
    drop(engine);
    std::fs::remove_dir_all(&root).unwrap();
}

/// Searches and writes check a part of a file once. A merge would give a new checksum to a wrong byte.
#[cfg(unix)]
#[test]
fn a_merge_checks_again_what_was_right_before() {
    use std::os::unix::fs::FileExt;
    let doc = |id, title: &str| DocInput { id, title: title.into(), ..DocInput::default() };
    for (name, at) in [("docids.bin", 60), ("docstore.bin", 40), ("postings.bin", 40)] {
        let root = std::env::temp_dir().join(format!("talon_merge_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let engine = TalonEngine::create_empty(&root, IndexSchema::default()).unwrap();
        let odd = |n: u64| if n.is_multiple_of(3) { "mug red" } else { "mug" };
        engine.upsert((1..=900).map(|n| doc(n * 7, odd(n))).collect()).unwrap();
        engine.flush_l0(1).unwrap();
        let file = newest_segment(&root).join(name);
        let search = |q: &str| engine.search(&ask(&engine, json!({ "q": q }))).unwrap().total_hits;
        assert_eq!((search("mug"), search("red")), (900, 300));
        for n in 1..=900 {
            assert!(engine.get_doc(n * 7).unwrap().is_some());
        }
        engine.upsert(vec![doc(1, "cup")]).unwrap();
        engine.flush_l0(1).unwrap();

        let file = std::fs::File::options().read(true).write(true).open(file).unwrap();
        let mut byte = [0];
        file.read_exact_at(&mut byte, at).unwrap();
        file.write_all_at(&[byte[0] ^ 1], at).unwrap();
        let before = std::fs::read(root.join("manifest.json")).unwrap();
        let merged = engine.compact(1);
        if name == "postings.bin" {
            // Made again from the documents, also when there is only one segment left.
            merged.unwrap();
            assert_eq!((search("mug"), search("red")), (900, 300));
            engine.compact(1).unwrap();
            let file = newest_segment(&root).join(name);
            let file = std::fs::File::options().read(true).write(true).open(file).unwrap();
            file.read_exact_at(&mut byte, at).unwrap();
            file.write_all_at(&[byte[0] ^ 1], at).unwrap();
            engine.compact(1).unwrap();
            let copy = root.with_extension("copy");
            let _ = std::fs::remove_dir_all(&copy);
            talonsearch_core::freeze::freeze(&root, &copy).unwrap();
            let again = TalonEngine::open(&copy).unwrap();
            for (q, hits) in [("mug", 900), ("red", 300)] {
                let found = again.search(&ask(&again, json!({ "q": q }))).unwrap();
                assert_eq!(found.total_hits, hits, "{q}");
            }
            drop(again);
            std::fs::remove_dir_all(&copy).unwrap();
        } else {
            damage(merged, name);
            assert_eq!(std::fs::read(root.join("manifest.json")).unwrap(), before, "{name}");
        }
        drop(engine);
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn a_log_that_needs_no_damaged_id_is_read() {
    use std::os::unix::fs::FileExt;
    let root = std::env::temp_dir().join(format!("talon_damaged_log_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let writer = TalonEngine::create_empty(&root, IndexSchema::default()).unwrap();
    let doc = |id| DocInput { id, title: "mug".into(), ..DocInput::default() };
    writer.upsert((1..=6000).map(|n| doc(n * 1000)).collect()).unwrap();
    writer.flush_l0(1).unwrap();
    // With this, the writer has checked all IDs. It would refuse to write later.
    writer.upsert(vec![doc(7_000_000), doc(1000)]).unwrap();
    let ids = newest_segment(&root).join("docids.bin");
    let ids = std::fs::File::options().read(true).write(true).open(ids).unwrap();
    let (last, mut byte) = (ids.metadata().unwrap().len() - 1, [0]);
    ids.read_exact_at(&mut byte, last).unwrap();
    ids.write_all_at(&[byte[0] ^ 1], last).unwrap();

    let reader = TalonEngine::open_read_only_live(&root).unwrap();
    assert_eq!(reader.get_doc(7_000_000).unwrap(), Some(doc(7_000_000)));
    writer.upsert(vec![doc(7_000_001)]).unwrap();
    assert_eq!(reader.get_doc(7_000_001).unwrap(), Some(doc(7_000_001)));
    writer.upsert(vec![doc(6_000_000)]).unwrap();
    for _ in 0..2 {
        damage(reader.get_doc(7_000_000), "a reader that needs a damaged ID");
    }
    drop((reader, writer));
    damage(TalonEngine::open(&root), "a log that needs a damaged ID");
    std::fs::remove_dir_all(&root).unwrap();
}

/// 6,000 documents with `mug` in a segment whose last IDs are damaged, and two with `cup` in another.
fn many_ids_of_which_some_are_damaged(root: &Path) {
    let _ = std::fs::remove_dir_all(root);
    let engine = TalonEngine::create_empty(root, IndexSchema::default()).unwrap();
    let doc = |id, title: &str| DocInput { id, title: title.into(), ..DocInput::default() };
    engine.upsert((1..=6000).map(|n| doc(n * 1000, "mug")).collect()).unwrap();
    engine.flush_l0(1).unwrap();
    let path = newest_segment(root).join("docids.bin");
    engine.upsert(vec![doc(1, "cup"), doc(5, "cup")]).unwrap();
    engine.flush_l0(1).unwrap();
    drop(engine);
    let mut bytes = std::fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&path, bytes).unwrap();
}

#[test]
fn a_live_reader_does_not_count_what_was_there_before_damaged_files() {
    let (root, before, docs) = undamaged("stats");
    let live = TalonEngine::open_read_only_live(&root).unwrap();
    assert_eq!(live.stats().unwrap().1.documents, 16);
    let writer = TalonEngine::open(&root).unwrap();
    writer.upsert(vec![DocInput { id: 99, ..docs[0].clone() }]).unwrap();
    writer.flush_l0(1).unwrap();
    let segment = newest_segment(&root);
    assert_ne!(segment, before);
    let mut meta = std::fs::read(segment.join("meta.json")).unwrap();
    meta[20] ^= 1;
    std::fs::write(segment.join("meta.json"), meta).unwrap();
    for _ in 0..2 {
        damage(live.stats(), "the numbers of new files that cannot be read");
    }
    drop((live, writer));
    std::fs::remove_dir_all(&root).unwrap();
}

/// It would have the damage too, and nobody would know until it is needed.
#[test]
fn an_index_with_a_file_that_is_cut_or_missing_is_not_copied_for_a_backup() {
    let (root, segment, _) = undamaged("copied");
    let to = root.with_extension("copy");
    let copy = || talonsearch_core::freeze::freeze(&root, &to);
    assert_eq!(copy().unwrap().documents, 16);
    std::fs::remove_dir_all(&to).unwrap();
    for name in ["docstore.bin", "dict.zst", "positions.bin"] {
        let path = segment.join(name);
        let right = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(damage(copy(), name).contains(name));
        std::fs::write(&path, &right[..right.len() - 1]).unwrap();
        assert!(damage(copy(), name).contains(name));
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, right).unwrap();
    }
    assert_eq!(copy().unwrap().documents, 16);
    std::fs::remove_dir_all(&to).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// The same size, so only its checksum tells. Every file is one that a first backup would take for right.
#[test]
fn a_file_with_a_wrong_byte_is_told_from_the_one_that_was_written() {
    let (root, segment, _) = undamaged("one_byte");
    let to = root.with_extension("copy");
    let frozen = talonsearch_core::freeze::freeze(&root, &to).unwrap();
    let check = || {
        let check = |file: &PathBuf| talonsearch_core::freeze::check_file(&to, file);
        frozen.files.iter().try_for_each(check)
    };
    check().unwrap();
    let mut checked = 0;
    for name in std::fs::read_dir(&segment).unwrap().map(|e| e.unwrap().file_name()) {
        // The copy has the same file, by a link where the system has them.
        let path = to.join(segment.file_name().unwrap()).join(&name);
        let right = std::fs::read(&path).unwrap();
        if right.is_empty() {
            continue;
        }
        for at in [0, right.len() / 2, right.len() - 1] {
            let mut wrong = right.clone();
            wrong[at] ^= 1;
            std::fs::write(&path, wrong).unwrap();
            let what = format!("{name:?}, byte {at}");
            assert!(damage(check(), &what).contains(name.to_str().unwrap()), "{what}");
        }
        std::fs::write(&path, right).unwrap();
        checked += 1;
    }
    assert!(checked > 8, "{checked}");
    check().unwrap();
    std::fs::remove_dir_all(&to).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// Without an engine around them, which gives the same errors.
#[test]
fn public_functions_return_the_error_of_a_damaged_file() {
    use std::sync::{atomic::AtomicBool, atomic::AtomicU64, Arc};
    use talonsearch_core::memtable::L0Memtable;
    use talonsearch_core::query::{execute_search_multi, execute_search_multi_unclamped};
    use talonsearch_core::segment::{compact_segments_into_waves, MmapSegment, SegmentTombstones};

    let (root, segment, _) = undamaged("public");
    let path = segment.join("dict.zst");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.fill(0xff);
    std::fs::write(&path, bytes).unwrap();
    let (schema, none) = (IndexSchema::default(), [SegmentTombstones::empty()]);
    let req = talonsearch_core::parser::parse_query("mug", 10);
    let (l0, ..) = L0Memtable::open_with_mode(None, false, 0, &schema, [1.0; 4]).unwrap();
    let segments = [Arc::new(MmapSegment::open(&segment).unwrap())];
    damage(execute_search_multi(&segments, &none, &l0, &schema, &req, false), "search");
    let all = execute_search_multi_unclamped(&segments, &none, &l0, &schema, &req, false);
    damage(all, "search without a limit");
    std::fs::remove_dir_all(&root).unwrap();

    many_ids_of_which_some_are_damaged(&root);
    let dirs = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().path());
    let dirs = dirs.filter(|dir| dir.join("docids.bin").exists());
    let segments: Vec<_> = dirs.map(|dir| Arc::new(MmapSegment::open(&dir).unwrap())).collect();
    let large = segments.iter().find(|segment| segment.meta.doc_count == 6000).unwrap();
    assert_eq!(large.get_doc_by_internal_id(0).unwrap().id, 1000);
    damage(large.get_doc_by_internal_id(5999), "a document");
    let (next, stop) = (AtomicU64::new(50), AtomicBool::new(false));
    let merged = compact_segments_into_waves(&segments, &[], &root, &next, &schema, 1, None, &stop);
    damage(merged, "a merge");
    std::fs::remove_dir_all(&root).unwrap();
}
