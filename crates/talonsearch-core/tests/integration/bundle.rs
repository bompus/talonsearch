use crate::dir::TempDir;
use serde_json::{json, Value};
use std::io::ErrorKind;
use talonsearch_core::bundle::{write_bundle_from_dir, BUNDLE_MAGIC, BUNDLE_VERSION};
use talonsearch_core::command;
use talonsearch_core::parser::parse_query_for;
use talonsearch_core::{CompleteRequest, DocInput, DocRef, FilterSpec, IndexSchema, TalonEngine};

fn rich_schema() -> IndexSchema {
    serde_json::from_value(json!({
        "fields": {
            "name": "title",
            "sku": "code",
            "text": "html",
            "shop": "customer",
            "brand": "text filter",
            "price": "number",
            "made": "date",
            "image": "keep"
        },
        "typed_words_first": true,
        "synonyms": [["mug", "cup"]]
    }))
    .unwrap()
}

fn rich_docs(eng: &TalonEngine) -> Vec<DocInput> {
    let rows: Vec<Value> = (0..120)
        .map(|i| {
            let name = match i % 4 {
                0 => format!("Enamel mug {}", i % 7),
                1 => format!("Steel mug {}", i % 7),
                2 => format!("Camping stove {}", i % 7),
                _ => format!("Wool blanket {}", i % 7),
            };
            let brand = if i % 5 == 0 { json!(["Acme", "Ünited"]) } else { json!("Acme") };
            json!({
                "id": i + 1,
                "name": name,
                "sku": format!("AB-{}", 1000 + i),
                "text": format!("<p>Light and <b>hard</b> to break, running number {i}; keeps coffee hot</p>"),
                "shop": i % 3,
                "brand": brand,
                "price": f64::from(i) / 4.0,
                "made": format!("2026-{:02}-{:02}", (i % 12) + 1, (i % 28) + 1),
                "image": format!("/img/{i}.png")
            })
        })
        .collect();
    eng.mapper().parse_docs(json!(rows).to_string().as_bytes()).unwrap()
}

fn run_cmd(eng: &TalonEngine, body: Value) -> Value {
    let raw = command::run(eng, eng.mapper(), &body.to_string());
    serde_json::from_slice(&raw).unwrap()
}

#[test]
fn bundle_round_trip_matches_native_search_facets_sort_typos_and_complete() {
    let dir = TempDir::of("bundle", "rich", false);
    let eng = TalonEngine::create_empty(&dir.0, rich_schema()).unwrap();
    let docs = rich_docs(&eng);
    // Split across two segments + tombstones + uncommitted L0 to test bundling without mutating source.
    eng.upsert_batch_live(docs[..60].to_vec()).unwrap();
    eng.flush_l0(1).unwrap();
    eng.upsert_batch_live(docs[60..100].to_vec()).unwrap();
    eng.flush_l0(1).unwrap();
    eng.upsert_batch_live(docs[100..].to_vec()).unwrap();
    // Overwrite one doc and delete two docs in L0.
    let updated = eng
        .mapper()
        .parse_docs(
            json!([{
                "id": 1,
                "name": "Copper enamel mug deluxe",
                "sku": "AB-9999",
                "text": "<p>Handcrafted kettle for camping</p>",
                "shop": 1,
                "brand": "Acme",
                "price": 42.5,
                "made": "2026-06-15",
                "image": "/img/copper.png"
            }])
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    eng.upsert_batch_live(updated).unwrap();
    eng.delete_batch_live(&[3, 4]).unwrap();

    // Write bundle from a live read-only handle (proves non-mutating export works while serving).
    let live_ro = TalonEngine::open_read_only_live(&dir.0).unwrap();
    let mut bundle_bytes = Vec::new();
    let stats = live_ro.write_bundle(&mut bundle_bytes).unwrap();
    assert_eq!(stats.documents, 118);
    assert_eq!(stats.bytes as usize, bundle_bytes.len());
    assert_eq!(&bundle_bytes[0..8], &BUNDLE_MAGIC);
    assert_eq!(u32::from_le_bytes(bundle_bytes[8..12].try_into().unwrap()), BUNDLE_VERSION);

    // Compact source to one clean segment too so single-segment scores/stats match identically.
    eng.compact(1).unwrap();
    let bundle = TalonEngine::from_bundle(bundle_bytes).unwrap();
    assert!(bundle.is_read_only());
    assert_eq!(bundle.sizes().documents, 118);
    assert_eq!(bundle.sizes().memory_documents, 0);
    assert_eq!(bundle.sizes().segments, 1);
    assert_eq!(bundle.schema().differs_in(eng.schema()), None);

    // Direct bundle export from already-compacted single segment (fast path without re-indexing).
    let mut fast_bytes = Vec::new();
    let fast_stats = eng.write_bundle(&mut fast_bytes).unwrap();
    assert_eq!(fast_stats.documents, 118);
    let fast_bundle = TalonEngine::from_bundle(fast_bytes).unwrap();
    assert_eq!(fast_bundle.sizes().documents, 118);

    // Parity across rich query modes via JSON command interface.
    let queries = vec![
        json!({"op": "search", "q": "mug", "limit": 10, "need_exact_total": true}),
        json!({"op": "search", "q": "steel cup", "typed_words_first": false, "limit": 5, "highlight": true, "include_docs": true}),
        json!({"op": "search", "q": "\"keeps coffee\" -stove", "limit": 20}),
        json!({"op": "search", "q": "ab-10*", "limit": 10}),
        json!({"op": "search", "q": "*mel*", "limit": 10}),
        json!({"op": "search", "q": "blankte", "allow_typos": true, "limit": 10}),
        json!({"op": "search", "q": "blanekt", "suggest_spelling": true, "explain": true}),
        json!({"op": "search", "q": "camping stov", "prefix_last_term": true, "default_operator": "and", "limit": 10}),
        json!({"op": "search", "q": "enamel kettle", "default_operator": "and", "limit": 10}),
        json!({"op": "search", "q": "*", "filter": {"shop": 1, "price": {"min": 3, "max": 20}}, "sort": ["-price", "id"], "limit": 10}),
        json!({"op": "search", "q": "hard", "facets": ["brand", {"field": "made", "every": "quarter"}], "need_exact_total": true}),
        json!({"op": "complete", "q": "hot en", "filter": {"shop": 1}}),
        json!({"op": "get_doc", "id": 1}),
        json!({"op": "get_doc", "id": 3}),
        json!({"op": "get_docs", "ids": [1, 2, 3, 120]}),
    ];

    for q in queries {
        let expected = run_cmd(&eng, q.clone());
        let actual = run_cmd(&bundle, q.clone());
        assert_eq!(actual, expected, "mismatch for command {q}");
        let fast_actual = run_cmd(&fast_bundle, q.clone());
        assert_eq!(fast_actual, expected, "mismatch for fast-path bundle on {q}");
    }

    // Also verify Rust API calls (`search_parsed`, `search_ids`, `complete`, `get_doc`, `stats`).
    let res = bundle.search_parsed("copper kettle", 10).unwrap();
    assert_eq!(res.hits[0].id, 1);

    let mut id_req = parse_query_for("stove", 100, bundle.mapper());
    id_req.filter.tenant_ids = Some(vec![0, 2]);
    let mut expected_ids = Vec::new();
    eng.search_ids(&id_req, None).unwrap().read_numbers(&mut expected_ids);
    let mut actual_ids = Vec::new();
    bundle.search_ids(&id_req, None).unwrap().read_numbers(&mut actual_ids);
    assert_eq!(actual_ids, expected_ids);
    assert_ne!(actual_ids, [] as [u64; 0]);

    let mut comp_req = CompleteRequest::new("cop");
    comp_req.limit = 5;
    let comp = bundle.complete(&comp_req).unwrap();
    assert_eq!(comp.completions, vec!["copper"]);

    let doc1 = bundle.get_doc(1).unwrap().unwrap();
    assert_eq!(doc1.title, "Copper enamel mug deluxe");
    assert!(bundle.get_doc(3).unwrap().is_none());

    let (meta, sizes) = bundle.stats().unwrap();
    assert_eq!(meta.doc_count, 118);
    assert_eq!(sizes.documents, 118);
}

#[test]
fn bundle_preserves_text_ids_and_id_key() {
    let dir = TempDir::of("bundle", "text_ids", false);
    let schema: IndexSchema = serde_json::from_value(json!({
        "fields": { "slug": "text_id", "name": "title", "body": "text" }
    }))
    .unwrap();
    let eng = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = eng
        .mapper()
        .parse_docs(
            json!([
                {"slug": "docs/getting-started", "name": "Getting Started", "body": "Install TalonSearch"},
                {"slug": "docs/browser-ü", "name": "Browser Bundle", "body": "Instant offline search"}
            ])
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    eng.upsert_batch_live(docs).unwrap();

    let mut bytes = Vec::new();
    let stats = eng.write_bundle(&mut bytes).unwrap();
    assert_eq!(stats.documents, 2);

    let bundle = TalonEngine::from_bundle(bytes).unwrap();
    let got = run_cmd(&bundle, json!({"op": "get_doc", "id": "docs/browser-ü"}));
    assert_eq!(got["ok"], json!(true));
    assert_eq!(got["doc"]["slug"], json!("docs/browser-ü"));
    assert_eq!(got["doc"]["name"], json!("Browser Bundle"));

    let found = run_cmd(&bundle, json!({"op": "search", "q": "offline", "include_docs": true}));
    assert_eq!(found["search"]["total_hits"], json!(1));
    assert_eq!(found["search"]["hits"][0]["id"], json!("docs/browser-ü"));

    let req = parse_query_for("browser", 10, bundle.mapper());
    let mut keys = Vec::new();
    bundle.search_ids(&req, None).unwrap().read_texts(&mut keys).unwrap();
    assert_eq!(keys, vec!["docs/browser-ü"]);
}

#[test]
fn bundle_handles_empty_index_and_cold_dir_without_shm() {
    let dir = TempDir::of("bundle", "empty_and_cold", true);
    let empty_dir = dir.0.join("empty");
    let eng = TalonEngine::create_empty(&empty_dir, IndexSchema::default()).unwrap();
    let mut bytes = Vec::new();
    let stats = eng.write_bundle(&mut bytes).unwrap();
    assert_eq!(stats.documents, 0);
    let bundle = TalonEngine::from_bundle(bytes).unwrap();
    assert_eq!(bundle.sizes().documents, 0);
    assert_eq!(bundle.search_parsed("anything", 10).unwrap().total_hits, 0);

    // Cold directory with docs and no `state.shm`.
    let cold_dir = dir.0.join("cold");
    {
        let cold = TalonEngine::create_empty(&cold_dir, IndexSchema::default()).unwrap();
        cold.upsert_live(DocInput {
            id: 7,
            title: "Cold Archive".into(),
            body: "No shm file present".into(),
            ..DocInput::default()
        })
        .unwrap();
    }
    std::fs::remove_file(cold_dir.join("state.shm")).unwrap();
    let mut cold_bytes = Vec::new();
    let cold_stats = write_bundle_from_dir(&cold_dir, &mut cold_bytes).unwrap();
    assert_eq!(cold_stats.documents, 1);
    let cold_bundle = TalonEngine::from_bundle(cold_bytes).unwrap();
    assert_eq!(cold_bundle.search_parsed("archive", 10).unwrap().hits[0].id, 7);
}

#[test]
fn bundle_rejects_all_writes_and_private_schemas() {
    let dir = TempDir::of("bundle", "ro", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert_live(DocInput { id: 1, title: "Read only".into(), ..DocInput::default() }).unwrap();
    let mut bytes = Vec::new();
    eng.write_bundle(&mut bytes).unwrap();
    let bundle = TalonEngine::from_bundle(bytes).unwrap();

    let doc = DocInput { id: 2, title: "New".into(), ..DocInput::default() };
    for err in [
        bundle.upsert(vec![doc.clone()]).unwrap_err(),
        bundle.upsert_live(doc.clone()).unwrap_err(),
        bundle.upsert_batch_live(vec![doc]).unwrap_err(),
        bundle.delete_live(1).unwrap_err(),
        bundle.delete_batch_live(&[1]).unwrap_err(),
        bundle.delete_refs(&[DocRef { id: 1, key: String::new() }]).unwrap_err(),
        bundle.sync_begin(FilterSpec::default()).unwrap_err(),
        bundle.sync_abort("nonexistent").unwrap_err(),
        bundle.flush_l0(1).unwrap_err(),
        bundle.compact(1).unwrap_err(),
        bundle.sync_wal().unwrap_err(),
    ] {
        assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{err}");
        assert!(err.to_string().contains("read-only"), "{err}");
    }

    // JSON command interface returns `code: "read_only"`.
    for cmd in [
        json!({"op": "upsert", "doc": {"id": 2, "title": "Nope"}}),
        json!({"op": "update", "id": 1, "changes": {"title": "Nope"}}),
        json!({"op": "delete", "id": 1}),
        json!({"op": "sync_begin"}),
        json!({"op": "flush_l0"}),
        json!({"op": "compact"}),
        json!({"op": "persist"}),
    ] {
        let resp = run_cmd(&bundle, cmd.clone());
        assert_eq!(resp["ok"], json!(false), "{cmd}: {resp}");
        assert_eq!(resp["code"], json!("read_only"), "{cmd}: {resp}");
    }

    // Private fields cannot be bundled.
    let priv_dir = TempDir::of("bundle", "private", false);
    let priv_schema: IndexSchema = serde_json::from_value(json!({
        "fields": { "title": "title", "secret": "private" }
    }))
    .unwrap();
    let priv_eng = TalonEngine::create_empty(&priv_dir.0, priv_schema).unwrap();
    let err = priv_eng.write_bundle(&mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(err.to_string().contains("private"), "{err}");
}

#[test]
fn bundle_rejects_corrupted_truncated_or_incompatible_inputs() {
    let dir = TempDir::of("bundle", "corrupt", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert_live(DocInput {
        id: 1,
        title: "Integrity check".into(),
        body: "Every byte is verified".into(),
        ..DocInput::default()
    })
    .unwrap();
    let mut valid = Vec::new();
    eng.write_bundle(&mut valid).unwrap();

    // Truncated header / body.
    for len in [0, 7, 23, 24, 40, valid.len() - 1] {
        let err = TalonEngine::from_bundle(valid[..len].to_vec()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData, "truncation at {len}: {err}");
    }

    // Bad magic.
    let mut bad_magic = valid.clone();
    bad_magic[0] ^= 0xff;
    assert_eq!(TalonEngine::from_bundle(bad_magic).unwrap_err().kind(), ErrorKind::InvalidData);

    // Unsupported version.
    let mut bad_ver = valid.clone();
    bad_ver[8..12].copy_from_slice(&99u32.to_le_bytes());
    let err = TalonEngine::from_bundle(bad_ver).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert!(err.to_string().contains("version 99"), "{err}");

    // Unsupported flags.
    let mut bad_flags = valid.clone();
    bad_flags[12..16].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(TalonEngine::from_bundle(bad_flags).unwrap_err().kind(), ErrorKind::InvalidData);

    // Corrupted TOC byte.
    let mut bad_toc = valid.clone();
    bad_toc[25] ^= 0x01;
    let err = TalonEngine::from_bundle(bad_toc).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert!(err.to_string().contains("checksum"), "{err}");

    // Corrupted payload byte.
    let mut bad_payload = valid.clone();
    let last = bad_payload.len() - 1;
    bad_payload[last] ^= 0x01;
    let err = TalonEngine::from_bundle(bad_payload).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert!(err.to_string().contains("checksum"), "{err}");

    // Trailing garbage.
    let mut trailing = valid.clone();
    trailing.push(0);
    let err = TalonEngine::from_bundle(trailing).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert!(err.to_string().contains("trailing"), "{err}");
}

fn bundle_toc_json(bundle_bytes: &[u8]) -> Value {
    let toc_len = u32::from_le_bytes(bundle_bytes[16..20].try_into().unwrap()) as usize;
    serde_json::from_slice(&bundle_bytes[24..24 + toc_len]).unwrap()
}

/// A page reads `cjk` before it loads an engine: one without these languages is smaller, and refuses the bundle.
#[test]
fn a_bundle_says_whether_it_has_chinese_japanese_or_korean_words() {
    let other = "Ὅμηρος მთავრული ﬁn 𝒜 ﾞ ・ 😀 ɐ";
    for (title, body, cjk) in [
        ("Enamel mug", other, false),
        ("Enamel mug", "東京タワー", true),
        ("서울특별시", other, true),
        ("v2ｶﾞ", other, true),
    ] {
        let dir = TempDir::of("bundle", "says_cjk", true);
        let eng = TalonEngine::create_empty(&dir.0.join("src"), IndexSchema::default()).unwrap();
        let docs = json!([{"id": 1, "title": title, "body": body}]).to_string();
        eng.upsert_batch_live(eng.mapper().parse_docs(docs.as_bytes()).unwrap()).unwrap();
        // Made from the documents, and then from the files of the index as they are.
        for compacted in [false, true] {
            if compacted {
                eng.compact(1).unwrap();
            }
            let mut bytes = Vec::new();
            eng.write_bundle(&mut bytes).unwrap();
            assert_eq!(bundle_toc_json(&bytes)["cjk"], json!(cjk), "{title} {body} {compacted}");
            TalonEngine::from_bundle(bytes).unwrap();
        }
    }

    let dir = TempDir::of("bundle", "synonyms_cjk", true);
    let schema = serde_json::from_value(json!({ "synonyms": [["tokyo", "東京"]] })).unwrap();
    let eng = TalonEngine::create_empty(&dir.0.join("src"), schema).unwrap();
    let mut bytes = Vec::new();
    eng.write_bundle(&mut bytes).unwrap();
    assert_eq!(bundle_toc_json(&bytes)["cjk"], json!(true));
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn bundle_uses_fresh_id_key_for_clean_unflushed_and_cold_text_id_indexes() {
    let dir = TempDir::of("bundle", "fresh_id_key", true);
    let schema: IndexSchema = serde_json::from_value(json!({
        "fields": { "slug": "text_id", "name": "title", "body": "text" }
    }))
    .unwrap();
    let idx_dir = dir.0.join("src");
    let eng = TalonEngine::create_empty(&idx_dir, schema).unwrap();
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(idx_dir.join("manifest.json")).unwrap()).unwrap();
    let source_key = manifest["id_key"].as_str().unwrap().to_owned();
    assert_eq!(source_key.len(), 32);

    let docs = eng
        .mapper()
        .parse_docs(
            json!([
                {"slug": "guides/alpha", "name": "Alpha Guide", "body": "First text id doc"},
                {"slug": "guides/beta", "name": "Beta Guide", "body": "Second text id doc"}
            ])
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    eng.upsert_batch_live(docs).unwrap();

    // 1. Unflushed (L0-only) text_id index.
    let mut unflushed_bytes = Vec::new();
    eng.write_bundle(&mut unflushed_bytes).unwrap();

    // 2. Clean single-segment compacted text_id index.
    eng.compact(1).unwrap();
    let mut clean_bytes = Vec::new();
    eng.write_bundle(&mut clean_bytes).unwrap();
    drop(eng);

    // 3. Cold directory without state.shm.
    std::fs::remove_file(idx_dir.join("state.shm")).unwrap();
    let mut cold_bytes = Vec::new();
    write_bundle_from_dir(&idx_dir, &mut cold_bytes).unwrap();

    for (label, bytes) in
        [("unflushed", unflushed_bytes), ("clean", clean_bytes), ("cold", cold_bytes)]
    {
        let toc = bundle_toc_json(&bytes);
        let bundle_key = toc["id_key"].as_str().expect("text_id bundle must have id_key");
        assert_eq!(bundle_key.len(), 32, "{label}: bad bundle id_key length");
        assert_ne!(bundle_key, source_key, "{label}: source id_key leaked into bundle TOC");
        assert!(
            !contains_subslice(&bytes, source_key.as_bytes()),
            "{label}: source id_key bytes appeared in bundle"
        );

        let bundle = TalonEngine::from_bundle(bytes).unwrap();
        let doc = run_cmd(&bundle, json!({"op": "get_doc", "id": "guides/beta"}));
        assert_eq!(doc["ok"], json!(true), "{label}: {doc}");
        assert_eq!(doc["doc"]["slug"], json!("guides/beta"), "{label}: {doc}");
        assert_eq!(doc["doc"]["name"], json!("Beta Guide"), "{label}: {doc}");

        let found = run_cmd(&bundle, json!({"op": "search", "q": "alpha"}));
        assert_eq!(found["search"]["total_hits"], json!(1), "{label}: {found}");
        assert_eq!(found["search"]["hits"][0]["id"], json!("guides/alpha"), "{label}: {found}");
    }
}

#[test]
fn bundle_does_not_leak_deleted_docs_from_retained_docstore_dict() {
    let dir = TempDir::of("bundle", "dict_provenance", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let marker = "DELETED_SECRET_MARKER_ZSTD_DICT_91827364";

    // Write enough documents containing the marker so docstore zstd dictionary training runs and
    // captures the marker inside `docstore.dict`.
    let training_docs: Vec<DocInput> = (1..=300)
        .map(|id| DocInput {
            id,
            title: format!("Confidential draft {id}"),
            body: format!(
                "{marker} internal memo section {id} with repeated phrasing {marker} and footer {marker}"
            ),
            ..DocInput::default()
        })
        .collect();
    eng.upsert_batch_live(training_docs).unwrap();
    eng.compact(1).unwrap();

    // Add surviving public docs and delete every training doc, then compact.
    eng.upsert_batch_live(vec![
        DocInput {
            id: 10_001,
            title: "Public handbook".into(),
            body: "Safe content for static browser search".into(),
            ..DocInput::default()
        },
        DocInput {
            id: 10_002,
            title: "Public changelog".into(),
            body: "Release notes without secrets".into(),
            ..DocInput::default()
        },
    ])
    .unwrap();
    let to_delete: Vec<u64> = (1..=300).collect();
    eng.delete_batch_live(&to_delete).unwrap();
    eng.compact(1).unwrap();

    // Confirm the fixture actually retained an old `docstore.dict` containing the deleted marker.
    let mut retained_dict_has_marker = false;
    for entry in std::fs::read_dir(&dir.0).unwrap() {
        let p = entry.unwrap().path().join("docstore.dict");
        if p.is_file() {
            let dict_bytes = std::fs::read(&p).unwrap();
            if contains_subslice(&dict_bytes, marker.as_bytes()) {
                retained_dict_has_marker = true;
            }
        }
    }
    assert!(
        retained_dict_has_marker,
        "fixture must retain a trained docstore.dict containing the deleted marker"
    );

    // Exported bundle must contain zero bytes of the deleted marker while surviving docs decode.
    let mut bundle_bytes = Vec::new();
    let stats = eng.write_bundle(&mut bundle_bytes).unwrap();
    assert_eq!(stats.documents, 2);
    assert!(
        !contains_subslice(&bundle_bytes, marker.as_bytes()),
        "bundle leaked deleted document bytes via retained docstore.dict"
    );

    let bundle = TalonEngine::from_bundle(bundle_bytes).unwrap();
    assert_eq!(bundle.sizes().documents, 2);
    assert_eq!(bundle.get_doc(10_001).unwrap().unwrap().title, "Public handbook");
    assert_eq!(bundle.get_doc(10_002).unwrap().unwrap().title, "Public changelog");
    assert_eq!(bundle.search_parsed("handbook", 10).unwrap().total_hits, 1);
}

#[test]
fn bundle_rejects_private_companion_directory_and_preserves_existing_file_on_error() {
    let dir = TempDir::of("bundle", "private_companion", true);
    let priv_root = dir.0.join("with_private");
    let priv_schema: IndexSchema = serde_json::from_value(json!({
        "fields": { "title": "title", "secret": "private" }
    }))
    .unwrap();
    let priv_eng = TalonEngine::create_empty(&priv_root, priv_schema).unwrap();
    let docs = priv_eng
        .mapper()
        .parse_docs(br#"[{"id":1,"title":"Public title","secret":"top secret"}]"#)
        .unwrap();
    priv_eng.upsert_batch_live(docs).unwrap();
    priv_eng.compact(1).unwrap();

    let companion_dir = priv_root.join("private");
    assert!(companion_dir.join("manifest.json").exists());
    assert!(companion_dir.join("primary.sync").exists());

    // Companion directory export via `write_bundle_from_dir` must be refused.
    let err = write_bundle_from_dir(&companion_dir, &mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("private"), "{err}");

    // Live read-only handle opened directly on `private/` must also be refused.
    let companion_ro = TalonEngine::open_read_only_live(&companion_dir).unwrap();
    let err = companion_ro.write_bundle(&mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("private"), "{err}");
    drop(companion_ro);

    // Prepare a valid existing bundle file on disk to verify atomic preservation on refused export.
    let public_dir = dir.0.join("public");
    let public_eng = TalonEngine::create_empty(&public_dir, IndexSchema::default()).unwrap();
    public_eng
        .upsert_live(DocInput { id: 42, title: "Standalone public".into(), ..DocInput::default() })
        .unwrap();
    let out_file = dir.0.join("existing.tsb");
    public_eng.write_bundle_file(&out_file).unwrap();
    let original_bytes = std::fs::read(&out_file).unwrap();

    // Refused export over `existing.tsb` must fail AND leave `existing.tsb` byte-for-byte intact.
    let err = priv_eng.write_bundle_file(&out_file).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert_eq!(std::fs::read(&out_file).unwrap(), original_bytes);

    // Drop primary writer so we can also open `private/` read-write directly and check both
    // `write_bundle` and `write_bundle_file`.
    drop(priv_eng);
    let companion_rw = TalonEngine::open(&companion_dir).unwrap();
    let err = companion_rw.write_bundle(&mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    let err = companion_rw.write_bundle_file(&out_file).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert_eq!(std::fs::read(&out_file).unwrap(), original_bytes);
    drop(companion_rw);

    // Even if `private/` is copied to an unrelated directory name, `primary.sync` still blocks it.
    let copied = dir.0.join("copied_companion");
    std::fs::create_dir_all(&copied).unwrap();
    std::fs::copy(companion_dir.join("primary.sync"), copied.join("primary.sync")).unwrap();
    let err = write_bundle_from_dir(&copied, &mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");

    // Meanwhile a standalone public index exports cleanly (even in a folder literally named `private`
    // whose parent is not a private index).
    let named_private = dir.0.join("standalone").join("private");
    let standalone_eng = TalonEngine::create_empty(&named_private, IndexSchema::default()).unwrap();
    standalone_eng
        .upsert_live(DocInput { id: 7, title: "Ordinary public".into(), ..DocInput::default() })
        .unwrap();
    let mut ok_bytes = Vec::new();
    assert_eq!(standalone_eng.write_bundle(&mut ok_bytes).unwrap().documents, 1);
    assert_eq!(TalonEngine::from_bundle(ok_bytes).unwrap().sizes().documents, 1);
}

#[test]
fn fast_export_verifies_full_bytes_including_one_by_one_payloads_and_cached_pieces() {
    use std::io::{Seek, SeekFrom, Write};

    // 1. Corrupt a payload byte inside a OneByOne (`TDS2`) docstore block.
    let dir = TempDir::of("bundle", "corrupt_one_by_one", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let huge_body = "enamel kettle ".repeat(90_000); // > 1 MiB forces OneByOne (`TDS2`) block
    eng.upsert_batch_live(vec![
        DocInput { id: 1, title: "Huge doc".into(), body: huge_body, ..DocInput::default() },
        DocInput { id: 2, title: "Small doc".into(), body: "tiny".into(), ..DocInput::default() },
    ])
    .unwrap();
    eng.compact(1).unwrap();

    // Prime block-header checksum cache by reading doc 2.
    assert_eq!(eng.get_doc(2).unwrap().unwrap().title, "Small doc");

    let seg_dir = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.join("docstore.bin").is_file())
        .unwrap();
    let docstore_path = seg_dir.join("docstore.bin");
    let raw = std::fs::read(&docstore_path).unwrap();
    assert_eq!(&raw[..4], b"TDS2", "fixture must use OneByOne TDS2 docstore block");
    // Flip the very last payload byte in place so the existing mmap observes the corruption while
    // the TDS2 header checksum stays unchanged.
    {
        let mut f =
            std::fs::OpenOptions::new().read(true).write(true).open(&docstore_path).unwrap();
        let last = raw.len() as u64 - 1;
        f.seek(SeekFrom::Start(last)).unwrap();
        f.write_all(&[raw[raw.len() - 1] ^ 0x01]).unwrap();
        f.sync_all().unwrap();
    }
    let err = eng.write_bundle(&mut Vec::new()).unwrap_err();
    assert!(talonsearch_core::is_damaged(&err), "expected damaged error, got: {err}");
    drop(eng);

    // 2. Corrupt a previously-read posting piece in place (after its piece-cache bit is set).
    let dir2 = TempDir::of("bundle", "corrupt_cached_piece", false);
    let eng2 = TalonEngine::create_empty(&dir2.0, IndexSchema::default()).unwrap();
    eng2.upsert_batch_live(vec![
        DocInput {
            id: 1,
            title: "Enamel mug".into(),
            body: "camping gear".into(),
            ..DocInput::default()
        },
        DocInput {
            id: 2,
            title: "Steel mug".into(),
            body: "hiking gear".into(),
            ..DocInput::default()
        },
    ])
    .unwrap();
    eng2.compact(1).unwrap();

    // Execute a search so piece 0 of `postings.bin` is checked and cached as valid.
    assert_eq!(eng2.search_parsed("camping", 10).unwrap().total_hits, 1);

    let seg_dir2 = std::fs::read_dir(&dir2.0)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.join("postings.bin").is_file())
        .unwrap();
    let postings_path = seg_dir2.join("postings.bin");
    let postings = std::fs::read(&postings_path).unwrap();
    assert_ne!(postings, [] as [u8; 0]);
    {
        let mut f =
            std::fs::OpenOptions::new().read(true).write(true).open(&postings_path).unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(&[postings[0] ^ 0x01]).unwrap();
        f.sync_all().unwrap();
    }
    let err = eng2.write_bundle(&mut Vec::new()).unwrap_err();
    assert!(talonsearch_core::is_damaged(&err), "expected damaged error, got: {err}");
}

#[test]
fn multi_segment_damaged_docids_returns_damaged_error_without_unwinding() {
    let dir = TempDir::of("bundle", "damaged_multi_seg", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    // Two separate segments with non-consecutive IDs (> 16 KiB docids.bin each so piece 0 passes
    // open() and piece 1 is hit lazily during `write_bundle`'s `collect_live_docs`). The packed
    // offsets take 24 bits at this span, so 10,000 docs per segment keep the file past 16 KiB.
    let batch1: Vec<DocInput> = (1..=10_000)
        .map(|i| DocInput {
            id: i * 1000,
            title: format!("First batch {i}"),
            ..DocInput::default()
        })
        .collect();
    let batch2: Vec<DocInput> = (10_001..=20_000)
        .map(|i| DocInput {
            id: i * 1000,
            title: format!("Second batch {i}"),
            ..DocInput::default()
        })
        .collect();
    eng.upsert_batch_live(batch1).unwrap();
    eng.flush_l0(1).unwrap();
    eng.upsert_batch_live(batch2).unwrap();
    eng.flush_l0(1).unwrap();
    drop(eng);

    let mut seg_docids: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().path().join("docids.bin"))
        .filter(|p| p.is_file())
        .collect();
    seg_docids.sort();
    assert!(seg_docids.len() >= 2, "expected multiple segments");
    let target = seg_docids.last().unwrap();
    let mut bytes = std::fs::read(target).unwrap();
    *bytes.last_mut().unwrap() ^= 0x01;
    std::fs::write(target, bytes).unwrap();

    let eng = TalonEngine::open(&dir.0).unwrap();
    let err = eng.write_bundle(&mut Vec::new()).unwrap_err();
    assert!(talonsearch_core::is_damaged(&err), "expected damaged error, got: {err}");
}

#[test]
fn frozen_private_companion_cannot_be_exported_while_parent_freeze_and_restore_work() {
    let dir = TempDir::of("bundle", "frozen_companion", true);
    let priv_root = dir.0.join("with_private");
    let priv_schema: IndexSchema = serde_json::from_value(json!({
        "fields": { "title": "title", "secret": "private" }
    }))
    .unwrap();
    let priv_eng = TalonEngine::create_empty(&priv_root, priv_schema).unwrap();
    let docs = priv_eng
        .mapper()
        .parse_docs(br#"[{"id":1,"title":"Public title","secret":"classified_token_xyz"}]"#)
        .unwrap();
    priv_eng.upsert_batch_live(docs).unwrap();
    priv_eng.compact(1).unwrap();

    // 1. Freezing the private companion directly to an unrelated directory must preserve
    // companion provenance so neither directory nor handle export can publish it.
    let companion_dir = priv_root.join("private");
    let frozen_companion = dir.0.join("unrelated_copy");
    talonsearch_core::freeze::freeze(&companion_dir, &frozen_companion).unwrap();
    assert!(frozen_companion.join("primary.sync").is_file());

    let err = write_bundle_from_dir(&frozen_companion, &mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("private"), "{err}");

    let opened_frozen = TalonEngine::open(&frozen_companion).unwrap();
    let err = opened_frozen.write_bundle(&mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    drop(opened_frozen);

    // Even if `primary.sync` is removed and the frozen companion is compacted, manifest
    // `private_companion: true` still blocks both directory and handle export.
    std::fs::remove_file(frozen_companion.join("primary.sync")).unwrap();
    let opened_again = TalonEngine::open(&frozen_companion).unwrap();
    opened_again.compact(1).unwrap();
    let err = opened_again.write_bundle(&mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    drop(opened_again);
    let err = write_bundle_from_dir(&frozen_companion, &mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");

    // 2. Legacy companion (no `private_companion` flag in manifest, only `primary.sync`) also
    // preserves `primary.sync` across direct freeze and cannot be exported.
    let legacy_src = dir.0.join("legacy_companion");
    talonsearch_core::freeze::freeze(&companion_dir, &legacy_src).unwrap();
    let mut legacy_manifest: Value =
        serde_json::from_slice(&std::fs::read(legacy_src.join("manifest.json")).unwrap()).unwrap();
    // A manifest of that age also had no chain hash, so it cannot be opened as a tampered
    // current one; both fields go with the flag.
    let legacy_object = legacy_manifest.as_object_mut().unwrap();
    legacy_object.remove("private_companion");
    legacy_object.remove("prev_hash");
    legacy_object.remove("hash");
    std::fs::write(
        legacy_src.join("manifest.json"),
        serde_json::to_vec_pretty(&legacy_manifest).unwrap(),
    )
    .unwrap();
    let frozen_legacy = dir.0.join("frozen_legacy_unrelated");
    talonsearch_core::freeze::freeze(&legacy_src, &frozen_legacy).unwrap();
    assert!(frozen_legacy.join("primary.sync").is_file());
    let err = write_bundle_from_dir(&frozen_legacy, &mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    let legacy_eng = TalonEngine::open(&frozen_legacy).unwrap();
    let err = legacy_eng.write_bundle(&mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    drop(legacy_eng);

    // 3. Freezing and restoring the parent index with `private/` continues to work cleanly.
    let frozen_parent = dir.0.join("frozen_parent");
    let frozen = talonsearch_core::freeze::freeze(&priv_root, &frozen_parent).unwrap();
    assert_eq!(frozen.documents, 1);
    let inspected = talonsearch_core::freeze::inspect(&frozen_parent).unwrap();
    assert_eq!(inspected.documents, 1);
    let restored = TalonEngine::open(&frozen_parent).unwrap();
    let pub_res = run_cmd(&restored, json!({"op": "search", "q": "classified_token_xyz"}));
    assert_eq!(pub_res["search"]["total_hits"], json!(0), "{pub_res}");
    let priv_res = run_cmd(
        &restored,
        json!({"op": "search", "q": "classified_token_xyz", "include_private": true}),
    );
    assert_eq!(priv_res["search"]["total_hits"], json!(1), "{priv_res}");
}

#[test]
fn bundle_file_export_is_create_only_and_refuses_existing_files_dirs_and_symlinks() {
    let dir = TempDir::of("bundle", "create_only", true);
    let idx_dir = dir.0.join("idx");
    let eng = TalonEngine::create_empty(&idx_dir, IndexSchema::default()).unwrap();
    eng.upsert_live(DocInput { id: 1, title: "Create only bundle".into(), ..DocInput::default() })
        .unwrap();

    // Writing to a brand-new path succeeds.
    let fresh = dir.0.join("fresh.tsb");
    eng.write_bundle_file(&fresh).unwrap();
    let fresh_bytes = std::fs::read(&fresh).unwrap();
    assert_eq!(TalonEngine::from_bundle(fresh_bytes.clone()).unwrap().sizes().documents, 1);

    // Refuses overwriting an existing regular file and leaves its bytes untouched.
    let err = eng.write_bundle_file(&fresh).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");
    assert_eq!(std::fs::read(&fresh).unwrap(), fresh_bytes);

    let err = talonsearch_core::bundle::write_bundle_file_from_dir(&idx_dir, &fresh).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");
    assert_eq!(std::fs::read(&fresh).unwrap(), fresh_bytes);

    // Refuses an existing directory.
    let sub_dir = dir.0.join("existing_dir");
    std::fs::create_dir(&sub_dir).unwrap();
    let err = eng.write_bundle_file(&sub_dir).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        // Symlink in a shared dir pointing to a file inside a 0700 dir is refused untouched.
        let private_dir = dir.0.join("private_0700");
        std::fs::create_dir(&private_dir).unwrap();
        std::fs::set_permissions(&private_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let target = private_dir.join("secret.tsb");
        std::fs::write(&target, b"keep-me").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();

        let shared_dir = dir.0.join("shared_0755");
        std::fs::create_dir(&shared_dir).unwrap();
        std::fs::set_permissions(&shared_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = shared_dir.join("link.tsb");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = eng.write_bundle_file(&link).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep-me");
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o600);

        // Dangling symlink is also refused untouched.
        let dangling = shared_dir.join("dangling.tsb");
        std::os::unix::fs::symlink(private_dir.join("missing.tsb"), &dangling).unwrap();
        let err = eng.write_bundle_file(&dangling).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");
        assert!(std::fs::symlink_metadata(&dangling).unwrap().file_type().is_symlink());
        assert!(!private_dir.join("missing.tsb").exists());
    }
}

#[test]
fn bundle_file_export_refuses_paths_inside_source_index_directory() {
    let dir = TempDir::of("bundle", "source_dir_guard", true);
    let idx_dir = dir.0.join("src_idx");
    let eng = TalonEngine::create_empty(&idx_dir, IndexSchema::default()).unwrap();
    eng.upsert_live(DocInput { id: 1, title: "Keep source intact".into(), ..DocInput::default() })
        .unwrap();
    eng.flush_l0(1).unwrap();

    let seg_dir = std::fs::read_dir(&idx_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.join("meta.json").is_file())
        .unwrap();

    let wal_before = std::fs::read(idx_dir.join("l0.wal")).unwrap();
    let manifest_before = std::fs::read(idx_dir.join("manifest.json")).unwrap();

    for bad in [
        idx_dir.join("l0.wal"),
        idx_dir.join("manifest.json"),
        idx_dir.join("new.tsb"),
        seg_dir.join("nested.tsb"),
    ] {
        let err = eng.write_bundle_file(&bad).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "handle {bad:?}: {err}");
        let err = talonsearch_core::bundle::write_bundle_file_from_dir(&idx_dir, &bad).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "dir {bad:?}: {err}");
    }

    #[cfg(unix)]
    {
        // Symlinked directory pointing at the source index (or a segment inside it) is refused.
        let dir_link = dir.0.join("alias_to_idx");
        std::os::unix::fs::symlink(&idx_dir, &dir_link).unwrap();
        for bad in [dir_link.join("l0.wal"), dir_link.join("new.tsb")] {
            let err = eng.write_bundle_file(&bad).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "symlink dir handle {bad:?}: {err}");
            let err =
                talonsearch_core::bundle::write_bundle_file_from_dir(&idx_dir, &bad).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "symlink dir {bad:?}: {err}");
        }

        // Symlink file pointing at `src_idx/l0.wal` is refused before touching `l0.wal`.
        let wal_link = dir.0.join("wal_link.tsb");
        std::os::unix::fs::symlink(idx_dir.join("l0.wal"), &wal_link).unwrap();
        let err = eng.write_bundle_file(&wal_link).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
        assert!(std::fs::symlink_metadata(&wal_link).unwrap().file_type().is_symlink());
    }

    // Source index files and contents remain completely intact.
    assert_eq!(std::fs::read(idx_dir.join("l0.wal")).unwrap(), wal_before);
    assert_eq!(std::fs::read(idx_dir.join("manifest.json")).unwrap(), manifest_before);
    assert!(!idx_dir.join("new.tsb").exists());
    assert_eq!(eng.search_parsed("intact", 5).unwrap().hits[0].id, 1);

    // Sibling path outside the source directory still succeeds.
    let outside = dir.0.join("outside.tsb");
    eng.write_bundle_file(&outside).unwrap();
    assert_eq!(
        TalonEngine::from_bundle(std::fs::read(&outside).unwrap()).unwrap().sizes().documents,
        1
    );
}

#[test]
fn re_exporting_valid_numeric_bundle_succeeds_repeatedly_without_damage() {
    let dir = TempDir::of("bundle", "reexport_numeric", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert_live(DocInput {
        id: 1,
        title: "Single doc bundle".into(),
        body: "Re-exportable without false damage".into(),
        ..DocInput::default()
    })
    .unwrap();
    eng.compact(1).unwrap();

    let mut bytes1 = Vec::new();
    let stats1 = eng.write_bundle(&mut bytes1).unwrap();
    assert_eq!(stats1.documents, 1);

    let bundle1 = TalonEngine::from_bundle(bytes1).unwrap();

    let mut bytes2 = Vec::new();
    let stats2 = bundle1.write_bundle(&mut bytes2).unwrap();
    assert_eq!(stats2.documents, 1);

    let bundle2 = TalonEngine::from_bundle(bytes2).unwrap();
    let doc = bundle2.get_doc(1).unwrap().unwrap();
    assert_eq!(doc.title, "Single doc bundle");
    assert_eq!(bundle2.search_parsed("re-exportable", 10).unwrap().hits[0].id, 1);

    // Exporting again from both handles must also succeed with zero damage errors.
    let mut bytes3 = Vec::new();
    assert_eq!(bundle1.write_bundle(&mut bytes3).unwrap().documents, 1);
    assert_eq!(TalonEngine::from_bundle(bytes3).unwrap().get_doc(1).unwrap().unwrap().id, 1);

    let mut bytes4 = Vec::new();
    assert_eq!(bundle2.write_bundle(&mut bytes4).unwrap().documents, 1);
    assert_eq!(TalonEngine::from_bundle(bytes4).unwrap().get_doc(1).unwrap().unwrap().id, 1);
}

#[test]
fn has_numeric_id_above_ignores_deleted_max_and_refreshes_live_reader() {
    const MAX_JS: u64 = (1 << 53) - 1;
    let dir = TempDir::of("bundle", "max_id_live", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert_batch_live(vec![
        DocInput { id: 10, title: "Small".into(), ..DocInput::default() },
        DocInput { id: MAX_JS + 1, title: "Above JS max".into(), ..DocInput::default() },
    ])
    .unwrap();
    eng.flush_l0(1).unwrap();
    assert!(eng.has_numeric_id_above(MAX_JS).unwrap());

    // Delete the maximum ID (tombstoned in segment, not compacted); live max is now 10.
    eng.delete_live(MAX_JS + 1).unwrap();
    assert!(!eng.has_numeric_id_above(MAX_JS).unwrap());

    // Open a live reader while max live ID is 10, then commit a new max on the writer.
    let live_ro = TalonEngine::open_read_only_live(&dir.0).unwrap();
    assert!(!live_ro.has_numeric_id_above(MAX_JS).unwrap());

    eng.upsert_live(DocInput {
        id: MAX_JS + 2,
        title: "New high in L0".into(),
        ..DocInput::default()
    })
    .unwrap();
    assert!(live_ro.has_numeric_id_above(MAX_JS).unwrap());

    eng.flush_l0(1).unwrap();
    assert!(live_ro.has_numeric_id_above(MAX_JS).unwrap());

    eng.delete_live(MAX_JS + 2).unwrap();
    assert!(!live_ro.has_numeric_id_above(MAX_JS).unwrap());
}

#[test]
fn bundle_preserves_heading_field_tier_and_scoping() {
    let dir = TempDir::of("bundle", "heading_tier", false);
    let schema: IndexSchema = serde_json::from_value(json!({
        "fields": { "title": "title", "section": "heading", "body": "text" }
    }))
    .unwrap();
    let eng = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = eng
        .mapper()
        .parse_docs(
            json!([
                {"id": 1, "title": "Manual", "section": "Camping Stoves", "body": "Overview"},
                {"id": 2, "title": "Manual", "section": "Overview", "body": "Camping Stoves"}
            ])
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    eng.upsert_batch_live(docs).unwrap();
    eng.compact(1).unwrap();

    let mut bytes = Vec::new();
    eng.write_bundle(&mut bytes).unwrap();
    let bundle = TalonEngine::from_bundle(bytes).unwrap();

    let expected = run_cmd(&eng, json!({"op": "search", "q": "stoves", "explain": true}));
    let actual = run_cmd(&bundle, json!({"op": "search", "q": "stoves", "explain": true}));
    assert_eq!(actual, expected);
    assert_eq!(actual["search"]["hits"][0]["id"], json!(1));

    let scoped = run_cmd(&bundle, json!({"op": "search", "q": "@section stoves"}));
    assert_eq!(scoped["search"]["total_hits"], json!(1));
    assert_eq!(scoped["search"]["hits"][0]["id"], json!(1));
}

#[test]
fn pre_pr_frozen_private_companion_without_provenance_cannot_be_exported() {
    let dir = TempDir::of("bundle", "pre_pr_frozen_companion", true);
    let priv_root = dir.0.join("with_private");
    let priv_schema: IndexSchema = serde_json::from_value(json!({
        "fields": { "title": "title", "secret": "private" }
    }))
    .unwrap();
    let priv_eng = TalonEngine::create_empty(&priv_root, priv_schema).unwrap();
    let docs = priv_eng
        .mapper()
        .parse_docs(br#"[{"id":1,"title":"Public title","secret":"classified_pre_pr_token"}]"#)
        .unwrap();
    priv_eng.upsert_batch_live(docs).unwrap();
    priv_eng.compact(1).unwrap();

    // Simulate a private companion frozen by a pre-PR version: unrelated directory name,
    // `schema.json` has `secret` flattened to ordinary text, `manifest.json` lacks
    // `private_companion`, and `primary.sync` is absent.
    let pre_pr = dir.0.join("pre_pr_snapshot");
    talonsearch_core::freeze::freeze(&priv_root.join("private"), &pre_pr).unwrap();
    std::fs::remove_file(pre_pr.join("primary.sync")).unwrap();
    let _ = std::fs::remove_file(pre_pr.join("state.shm"));
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(pre_pr.join("manifest.json")).unwrap()).unwrap();
    // As above, a manifest of that age had no chain hash either.
    let manifest_object = manifest.as_object_mut().unwrap();
    manifest_object.remove("private_companion");
    manifest_object.remove("prev_hash");
    manifest_object.remove("hash");
    std::fs::write(pre_pr.join("manifest.json"), serde_json::to_vec_pretty(&manifest).unwrap())
        .unwrap();

    // Cold directory export (without `state.shm`) refuses unknown provenance.
    let err = write_bundle_from_dir(&pre_pr, &mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    let out_file = dir.0.join("must_not_exist.tsb");
    let err = talonsearch_core::bundle::write_bundle_file_from_dir(&pre_pr, &out_file).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(!out_file.exists());

    // Ordinary open, search, and compaction remain backward-compatible, while keeping
    // provenance unknown (`None`) so neither handle nor live directory export can publish it.
    let opened = TalonEngine::open(&pre_pr).unwrap();
    assert_eq!(opened.search_parsed("classified_pre_pr_token", 5).unwrap().total_hits, 1);
    let err = opened.write_bundle(&mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    opened.compact(1).unwrap();
    let after_compact: Value =
        serde_json::from_slice(&std::fs::read(pre_pr.join("manifest.json")).unwrap()).unwrap();
    assert!(after_compact.get("private_companion").is_none(), "{after_compact}");
    let err = opened.write_bundle(&mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    let err = write_bundle_from_dir(&pre_pr, &mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    drop(opened);

    // An explicitly public index built by this version records `private_companion: false`
    // and exports cleanly via both handle and directory.
    let pub_dir = dir.0.join("explicit_public");
    let pub_eng = TalonEngine::create_empty(&pub_dir, IndexSchema::default()).unwrap();
    pub_eng
        .upsert_live(DocInput { id: 1, title: "Explicit public".into(), ..DocInput::default() })
        .unwrap();
    let pub_manifest: Value =
        serde_json::from_slice(&std::fs::read(pub_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(pub_manifest.get("private_companion"), Some(&json!(false)));
    let mut bytes = Vec::new();
    assert_eq!(pub_eng.write_bundle(&mut bytes).unwrap().documents, 1);
    let mut dir_bytes = Vec::new();
    assert_eq!(write_bundle_from_dir(&pub_dir, &mut dir_bytes).unwrap().documents, 1);
}

#[test]
fn has_numeric_id_above_does_not_wrap_on_tombstoned_consecutive_segment() {
    let dir = TempDir::of("bundle", "tombstoned_consecutive_wrap", false);
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert_batch_live(vec![
        DocInput { id: 1, title: "One".into(), ..DocInput::default() },
        DocInput { id: 2, title: "Two".into(), ..DocInput::default() },
        DocInput { id: 3, title: "Three".into(), ..DocInput::default() },
    ])
    .unwrap();
    eng.flush_l0(1).unwrap();
    eng.delete_live(3).unwrap();

    // Distances around `1 << 32` must not truncate `u64 -> u32` and report a false positive.
    for limit in [(1_u64 << 32) - 1, 1_u64 << 32, (1_u64 << 32) + 1, 2] {
        assert!(!eng.has_numeric_id_above(limit).unwrap(), "limit {limit} should be false");
    }
    // Live ID 2 is above 1 and 0.
    for limit in [0_u64, 1] {
        assert!(eng.has_numeric_id_above(limit).unwrap(), "limit {limit} should be true");
    }
}

#[test]
fn empty_source_path_is_rejected_by_directory_bundle_exports() {
    let dir = TempDir::of("bundle", "empty_source_path", true);
    let err = write_bundle_from_dir(std::path::Path::new(""), &mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    let out = dir.0.join("never.tsb");
    let err = talonsearch_core::bundle::write_bundle_file_from_dir(std::path::Path::new(""), &out)
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{err}");
    assert!(!out.exists());
}

#[test]
fn bundle_refuses_truncated_published_wal_but_allows_incomplete_unpublished_tail() {
    let dir = TempDir::of("bundle", "published_wal_truncation", true);
    let idx_dir = dir.0.join("live_idx");
    let eng = TalonEngine::create_empty(&idx_dir, IndexSchema::default()).unwrap();
    eng.upsert_batch_live(vec![
        DocInput { id: 1, title: "Kept document".into(), ..DocInput::default() },
        DocInput { id: 2, title: "Deleted document".into(), ..DocInput::default() },
    ])
    .unwrap();
    eng.flush_l0(1).unwrap();
    // Publish a deletion and replacement into `l0.wal` + `state.shm`.
    eng.delete_live(2).unwrap();
    eng.upsert_live(DocInput { id: 3, title: "Added in WAL".into(), ..DocInput::default() })
        .unwrap();
    eng.sync_wal().unwrap();
    drop(eng);

    assert!(idx_dir.join("state.shm").is_file());
    let wal_path = idx_dir.join("l0.wal");
    let good_wal = std::fs::read(&wal_path).unwrap();
    assert!(good_wal.len() > 20, "expected published WAL frames");

    // 1. An incomplete UNPUBLISHED tail past the published offset must still export cleanly
    // (mirroring `export.rs`'s incomplete-tail check) and include the published deletion/upsert.
    let mut with_tail = good_wal.clone();
    with_tail.extend_from_slice(&[200, 0, 0, 0, 1, 2, 3, 4, 1, b'{']);
    std::fs::write(&wal_path, &with_tail).unwrap();

    let ok_dir_out = dir.0.join("ok_dir.tsb");
    let stats =
        talonsearch_core::bundle::write_bundle_file_from_dir(&idx_dir, &ok_dir_out).unwrap();
    assert_eq!(stats.documents, 2);
    let loaded = TalonEngine::from_bundle(std::fs::read(&ok_dir_out).unwrap()).unwrap();
    assert!(loaded.get_doc(1).unwrap().is_some());
    assert!(loaded.get_doc(2).unwrap().is_none(), "deleted doc must not reappear");
    assert!(loaded.get_doc(3).unwrap().is_some());

    let live_ro = TalonEngine::open_read_only_live(&idx_dir).unwrap();
    let ok_handle_out = dir.0.join("ok_handle.tsb");
    assert_eq!(live_ro.write_bundle_file(&ok_handle_out).unwrap().documents, 2);
    drop(live_ro);

    // 2. Truncating the PUBLISHED WAL prefix below `state.shm`'s published offset must cause
    // BOTH directory and live-reader bundle exports to fail cleanly with `InvalidData` and
    // create no output file.
    let truncated = &good_wal[..good_wal.len() / 2];
    std::fs::write(&wal_path, truncated).unwrap();

    let bad_dir_out = dir.0.join("must_not_exist_dir.tsb");
    let err =
        talonsearch_core::bundle::write_bundle_file_from_dir(&idx_dir, &bad_dir_out).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
    assert!(!bad_dir_out.exists());

    let err = write_bundle_from_dir(&idx_dir, &mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");

    let damaged_ro = TalonEngine::open_read_only_live(&idx_dir).unwrap();
    let err = damaged_ro.write_bundle(&mut Vec::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");

    let bad_handle_out = dir.0.join("must_not_exist_handle.tsb");
    let err = damaged_ro.write_bundle_file(&bad_handle_out).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
    assert!(!bad_handle_out.exists());
}

#[cfg(unix)]
#[test]
fn long_lived_reader_refuses_bundle_when_published_wal_becomes_unreadable() {
    use std::os::unix::fs::PermissionsExt;

    struct RestorePerms(std::path::PathBuf, u32);
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
        }
    }

    let dir = TempDir::of("bundle", "unreadable_wal_refresh", true);
    let idx_dir = dir.0.join("idx");
    let writer = TalonEngine::create_empty(&idx_dir, IndexSchema::default()).unwrap();
    writer
        .upsert_batch_live(vec![
            DocInput { id: 1, title: "Public doc".into(), ..DocInput::default() },
            DocInput { id: 2, title: "Soon deleted doc".into(), ..DocInput::default() },
        ])
        .unwrap();
    writer.compact(1).unwrap();

    // Open a long-lived reader BEFORE the deletion is published.
    let reader = TalonEngine::open_read_only_live(&idx_dir).unwrap();
    assert!(reader.get_doc(2).unwrap().is_some());

    // Writer publishes a deletion into `l0.wal` + `state.shm`.
    writer.delete_live(2).unwrap();
    writer.sync_wal().unwrap();

    // Make `l0.wal` unreadable so the reader cannot refresh the published deletion.
    let wal_path = idx_dir.join("l0.wal");
    let orig_mode = std::fs::metadata(&wal_path).unwrap().permissions().mode() & 0o777;
    let guard = RestorePerms(wal_path.clone(), orig_mode);
    std::fs::set_permissions(&wal_path, std::fs::Permissions::from_mode(0o000)).unwrap();

    // Skip assertion if running as root where mode 000 is still readable.
    if std::fs::File::open(&wal_path).is_err() {
        let blocked_out = dir.0.join("must_not_export_stale.tsb");
        assert!(reader.write_bundle(&mut Vec::new()).is_err());
        assert!(reader.write_bundle_file(&blocked_out).is_err());
        assert!(!blocked_out.exists());
    }

    // Restore readability and verify export now succeeds with doc 2 deleted.
    drop(guard);
    let ok_out = dir.0.join("refreshed.tsb");
    let stats = reader.write_bundle_file(&ok_out).unwrap();
    assert_eq!(stats.documents, 1);
    let loaded = TalonEngine::from_bundle(std::fs::read(&ok_out).unwrap()).unwrap();
    assert!(loaded.get_doc(1).unwrap().is_some());
    assert!(loaded.get_doc(2).unwrap().is_none());
}

#[test]
fn cjk_complete_and_fuzzy_work_from_read_only_bundle() {
    use talonsearch_core::{CompleteRequest, ParsedSearchRequest, QueryKind, SearchRequest};

    let dir = TempDir::of("bundle", "cjk_complete_and_fuzzy", true);
    let src = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    src.upsert_batch_live(vec![
        DocInput {
            id: 1,
            title: "東京駅".into(),
            body: "東京駅 ガイド".into(),
            ..DocInput::default()
        },
        DocInput {
            id: 2,
            title: "東x京".into(),
            body: "東x京 ガイド".into(),
            ..DocInput::default()
        },
        DocInput {
            id: 3,
            title: "東 x 京".into(),
            body: "東 x 京 ガイド".into(),
            ..DocInput::default()
        },
        DocInput {
            id: 4, title: "大阪".into(), body: "大阪 ガイド".into(), ..DocInput::default()
        },
    ])
    .unwrap();

    let mut bytes = Vec::new();
    src.write_bundle(&mut bytes).unwrap();
    let bundle = TalonEngine::from_bundle(bytes).unwrap();

    // CJK completion reads compacted segments in the bundle.
    let completions = bundle.complete(&CompleteRequest::new("東京")).unwrap().completions;
    assert_eq!(completions, ["東京駅"]);

    // 2-character CJK fuzzy query (`東京~1`) finds both exact `東京駅` and 1-byte insertion `東x京`
    // while excluding spaced `東 x 京`, across ranked and ID searches.
    let req_d1 =
        ParsedSearchRequest {
            query: "東京~1".into(), limit: 10, ..ParsedSearchRequest::default()
        }
        .into_search_request(bundle.mapper())
        .unwrap();
    let mut ranked: Vec<u64> =
        bundle.search(&req_d1).unwrap().hits.into_iter().map(|h| h.id).collect();
    ranked.sort_unstable();
    assert_eq!(ranked, [1, 2]);

    let mut ids = Vec::new();
    let mut reader = bundle.search_ids(&req_d1, None).unwrap();
    while reader.left() > 0 {
        reader.read_numbers(&mut ids);
    }
    ids.sort_unstable();
    assert_eq!(ids, [1, 2]);

    // Distance 0 excludes `東x京`.
    let req_d0 = SearchRequest {
        query: QueryKind::Fuzzy {
            term: "東京".into(),
            max_dist: 0,
            field_mask: talonsearch_core::FieldMask::All,
            highlight: false,
        },
        limit: 10,
        ..SearchRequest::default()
    };
    let mut ranked0: Vec<u64> =
        bundle.search(&req_d0).unwrap().hits.into_iter().map(|h| h.id).collect();
    ranked0.sort_unstable();
    assert_eq!(ranked0, [1]);
}
