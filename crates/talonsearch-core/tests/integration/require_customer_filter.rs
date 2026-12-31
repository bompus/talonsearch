use crate::dir::TempDir;
use serde_json::{json, Value};
use std::io::ErrorKind;
use talonsearch_core::{
    command, CompleteRequest, FieldList, FieldMask, FilterSpec, IndexSchema, QueryKind,
    SearchRequest, SeveralIndexes, TalonEngine,
};

fn strict_schema() -> IndexSchema {
    serde_json::from_value(json!({
        "fields": {
            "title": "title",
            "brand": "filter",
            "notes": "private",
            "shop": "customer"
        },
        "require_customer_filter": true
    }))
    .unwrap()
}

fn open_schema() -> IndexSchema {
    serde_json::from_value(json!({
        "fields": {
            "title": "title",
            "brand": "filter",
            "notes": "private",
            "shop": "customer"
        }
    }))
    .unwrap()
}

fn assert_required_err(label: &str, err: std::io::Error) {
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "{label}: {err}");
    let msg = err.to_string();
    assert!(
        msg.contains("filter `shop` is required by this index's `require_customer_filter` setting"),
        "{label}: {msg}"
    );
}

#[test]
fn schema_validation_and_serialization_for_require_customer_filter() {
    // Refused via JSON deserialization without a customer field.
    let err = serde_json::from_value::<IndexSchema>(json!({
        "fields": { "title": "title" },
        "require_customer_filter": true
    }))
    .unwrap_err()
    .to_string();
    assert!(err.contains("`require_customer_filter` requires a `customer` field"), "{err}");

    // Refused with default fields (no customer field).
    let err = serde_json::from_value::<IndexSchema>(json!({
        "require_customer_filter": true
    }))
    .unwrap_err()
    .to_string();
    assert!(err.contains("`require_customer_filter` requires a `customer` field"), "{err}");

    // Valid with a customer field; serialized when true, omitted when false.
    let strict = strict_schema();
    assert!(strict.require_customer_filter);
    let strict_json: Value = serde_json::to_value(&strict).unwrap();
    assert_eq!(strict_json["require_customer_filter"], true);

    let open = open_schema();
    assert!(!open.require_customer_filter);
    let open_json: Value = serde_json::to_value(&open).unwrap();
    assert!(open_json.get("require_customer_filter").is_none());

    // Direct Rust struct construction without customer field is refused on index creation.
    let dir = TempDir::of("req_cust", "invalid", false);
    let invalid = IndexSchema { require_customer_filter: true, ..IndexSchema::default() };
    let err = TalonEngine::create_empty(&dir.0.join("empty"), invalid.clone()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(!dir.0.join("empty").join("manifest.json").exists());

    let err =
        TalonEngine::open_or_create(&dir.0.join("open_or_create"), invalid.clone()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    let err =
        TalonEngine::build_from_docs_with_schema(&[], &dir.0.join("docs"), invalid, 1).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    // differs_in reports require_customer_filter even when typed_words_first also differs.
    let mut both_diff = strict.clone();
    both_diff.typed_words_first = true;
    assert_eq!(open.differs_in(&strict), Some("require_customer_filter"));
    assert_eq!(open.differs_in(&both_diff), Some("require_customer_filter"));
    assert_eq!(strict.differs_in(&strict), None);
}

#[test]
fn open_or_create_preserves_and_enforces_require_customer_filter() {
    let dir = TempDir::of("req_cust", "reopen", false);
    let open_path = dir.0.join("open");
    drop(TalonEngine::create_empty(&open_path, open_schema()).unwrap());

    // Trying to open an existing non-strict index with require_customer_filter: true fails.
    let err = TalonEngine::open_or_create(&open_path, strict_schema()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(err.to_string().contains("without `require_customer_filter`"), "{err}");

    // Reopening a strict index with default schema keeps require_customer_filter active.
    let strict_path = dir.0.join("strict");
    drop(TalonEngine::create_empty(&strict_path, strict_schema()).unwrap());
    let reopened = TalonEngine::open_or_create(&strict_path, IndexSchema::default()).unwrap();
    assert!(reopened.schema().require_customer_filter);
    assert_required_err("reopened search_parsed", reopened.search_parsed("mug", 10).unwrap_err());
}

#[test]
fn engine_reads_enforce_customer_filter_while_full_sync_stays_allowed() {
    let dir = TempDir::of("req_cust", "reads", false);
    let eng = TalonEngine::create_empty(&dir.0.join("idx"), strict_schema()).unwrap();

    // Full-index sync (empty FilterSpec) must still work for DB / talonsearch serve ingestion.
    let sync_id = eng.sync_begin(FilterSpec::default()).unwrap();
    let docs = eng
        .mapper()
        .parse_docs(
            br#"[
                {"id": 1, "title": "enamel mug", "brand": "Acme", "notes": "vip secret", "shop": 7},
                {"id": 2, "title": "ceramic mug", "brand": "Acme", "notes": "other secret", "shop": 8}
            ]"#,
        )
        .unwrap();
    eng.sync_put(&sync_id, docs).unwrap();
    let report = eng.sync_commit(&sync_id, false).unwrap();
    assert_eq!(report.written, 2);

    // Also verify sync_begin_held with empty filter works.
    let held_id = eng.sync_begin_held(FilterSpec::default()).unwrap();
    eng.sync_abort(&held_id).unwrap();

    let empty_req = SearchRequest {
        query: QueryKind::Terms {
            terms: vec!["mug".into()],
            require_all: false,
            field_mask: FieldMask::default(),
            highlight: false,
        },
        ..SearchRequest::default()
    };
    let priv_empty_req = SearchRequest {
        query: QueryKind::Terms {
            terms: vec!["secret".into()],
            require_all: false,
            field_mask: FieldMask::default(),
            highlight: false,
        },
        include_private: true,
        ..SearchRequest::default()
    };

    // All direct EngineCore read methods refuse missing customer filter (public & private).
    for (label, req) in [("public", &empty_req), ("private", &priv_empty_req)] {
        assert_required_err(&format!("search {label}"), eng.search(req).unwrap_err());
        assert_required_err(
            &format!("search_unclamped {label}"),
            eng.search_unclamped(req).unwrap_err(),
        );
        let search_now = eng.search_now().unwrap();
        assert_required_err(&format!("search_now {label}"), search_now(req).unwrap_err());
        assert_required_err(&format!("search_ids {label}"), eng.search_ids(req, None).unwrap_err());
        assert_required_err(
            &format!("search_ids_scored {label}"),
            eng.search_ids_scored(req, None).unwrap_err(),
        );
        assert_required_err(
            &format!("first_hits {label}"),
            eng.first_hits(req.clone(), Some(10)).unwrap_err(),
        );
        assert_required_err(
            &format!("first_hits limit 0 {label}"),
            eng.first_hits(req.clone(), Some(0)).unwrap_err(),
        );
        let state = eng.state().unwrap();
        assert_required_err(
            &format!("first_hits_in {label}"),
            eng.first_hits_in(state.clone(), req.clone(), Some(10)).unwrap_err(),
        );
        assert_required_err(
            &format!("first_hits_by {label}"),
            eng.first_hits_by(state, req.clone(), &|h| h.id.to_string(), false).unwrap_err(),
        );
    }
    assert_required_err("search_parsed", eng.search_parsed("mug", 10).unwrap_err());
    assert_required_err("complete", eng.complete(&CompleteRequest::new("enam")).unwrap_err());
    assert_required_err(
        "complete private",
        eng.complete(&CompleteRequest { include_private: true, ..CompleteRequest::new("secr") })
            .unwrap_err(),
    );

    // Valid single customer filter works across every read entrypoint.
    let single_filter = {
        let mut s = FilterSpec::default();
        s.tenant_id = Some(7);
        s
    };
    let single_req = SearchRequest { filter: single_filter.clone(), ..empty_req.clone() };
    assert_eq!(eng.search(&single_req).unwrap().hits.len(), 1);
    assert_eq!(eng.search_unclamped(&single_req).unwrap().hits.len(), 1);
    assert_eq!(eng.search_now().unwrap()(&single_req).unwrap().hits.len(), 1);
    assert_eq!(eng.search_ids(&single_req, None).unwrap().total(), 1);
    assert_eq!(eng.first_hits(single_req.clone(), Some(10)).unwrap().0.len(), 1);
    assert_eq!(
        eng.first_hits_by(eng.state().unwrap(), single_req.clone(), &|h| h.id.to_string(), false)
            .unwrap()
            .0
            .len(),
        1
    );
    assert_eq!(
        eng.complete(&CompleteRequest {
            filter: single_filter.clone(),
            ..CompleteRequest::new("enam")
        })
        .unwrap()
        .completions,
        vec!["enamel"]
    );
    let priv_req = SearchRequest { filter: single_filter, ..priv_empty_req };
    assert_eq!(eng.search(&priv_req).unwrap().hits.len(), 1);
    assert_eq!(eng.search(&priv_req).unwrap().hits[0].id, 1);

    // Valid customer array (multi-tenant) and empty array (zero hits, no leak) both work.
    let multi_req = SearchRequest {
        filter: {
            let mut s = FilterSpec::default();
            s.tenant_ids = Some(vec![7, 8]);
            s
        },
        ..empty_req.clone()
    };
    assert_eq!(eng.search(&multi_req).unwrap().hits.len(), 2);
    assert_eq!(eng.search_ids(&multi_req, None).unwrap().total(), 2);

    let zero_req = SearchRequest {
        filter: {
            let mut s = FilterSpec::default();
            s.tenant_ids = Some(vec![]);
            s
        },
        ..empty_req
    };
    assert_eq!(eng.search(&zero_req).unwrap().hits.len(), 0);

    // Null/empty/unset customer errors do not suggest omitting the key when required.
    let null_err = eng.mapper().read_filter(json!({ "shop": null })).unwrap_err();
    assert!(null_err.contains("require_customer_filter"), "{null_err}");
    assert!(!null_err.contains("leave the key out"), "{null_err}");
    let unset_err = eng.mapper().refuse_unset_filters(&["shop".to_owned()]).unwrap_err();
    assert!(unset_err.contains("require_customer_filter"), "{unset_err}");
    assert!(!unset_err.contains("leave the key out"), "{unset_err}");
}

#[test]
fn several_indexes_and_command_layer_enforce_require_customer_filter() {
    let dir = TempDir::of("req_cust", "several", false);
    let a = TalonEngine::create_empty(&dir.0.join("a"), strict_schema()).unwrap();
    let b = TalonEngine::create_empty(&dir.0.join("b"), strict_schema()).unwrap();
    let open = TalonEngine::create_empty(&dir.0.join("open"), open_schema()).unwrap();
    let mut strict_typed = strict_schema();
    strict_typed.typed_words_first = true;
    let typed = TalonEngine::create_empty(&dir.0.join("typed"), strict_typed).unwrap();

    // Mixed require_customer_filter is refused in SeveralIndexes::new, even when typed_words_first differs too.
    let err = SeveralIndexes::new(vec![("a", &a), ("open", &open)]).unwrap_err();
    assert!(err.contains("require_customer_filter"), "{err}");
    let err = SeveralIndexes::new(vec![("open", &open), ("typed", &typed)]).unwrap_err();
    assert!(err.contains("require_customer_filter"), "{err}");

    let seed = |eng: &TalonEngine, raw: &[u8]| {
        let docs = eng.mapper().parse_docs(raw).unwrap();
        eng.upsert(docs).unwrap();
    };
    seed(&a, br#"[{"id":1,"title":"enamel mug","brand":"Acme","shop":7},{"id":2,"title":"cup","brand":"Acme","shop":8}]"#);
    seed(&b, br#"[{"id":3,"title":"travel mug","brand":"Bolt","shop":7},{"id":4,"title":"mug","brand":"Bolt","shop":9}]"#);

    let several = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
    let empty_req = SearchRequest {
        query: QueryKind::Terms {
            terms: vec!["mug".into()],
            require_all: false,
            field_mask: FieldMask::default(),
            highlight: false,
        },
        ..SearchRequest::default()
    };
    assert_required_err("SeveralIndexes::search", several.search(&empty_req).unwrap_err());
    assert_required_err(
        "SeveralIndexes::complete",
        several.complete(&CompleteRequest::new("trav")).unwrap_err(),
    );

    let scoped = SearchRequest {
        filter: {
            let mut s = FilterSpec::default();
            s.tenant_id = Some(7);
            s
        },
        ..empty_req
    };
    assert_eq!(several.search(&scoped).unwrap().hits.len(), 2);
    assert_eq!(
        several
            .complete(&CompleteRequest {
                filter: {
                    let mut s = FilterSpec::default();
                    s.tenant_id = Some(7);
                    s
                },
                ..CompleteRequest::new("trav")
            })
            .unwrap()
            .completions,
        vec!["travel"]
    );

    // Command JSON layer (FFI / WASM / N-API) rejects omitted filter and allows valid customer + sync_begin.
    let run = |cmd: &str| -> Value {
        serde_json::from_slice(&command::run(&a, a.mapper(), cmd)).unwrap()
    };
    let denied = run(r#"{"op":"search","q":"mug"}"#);
    assert_eq!(denied["ok"], false);
    assert_eq!(denied["code"], "invalid_request");
    assert!(denied["error"].as_str().unwrap().contains("require_customer_filter"), "{denied}");

    let allowed = run(r#"{"op":"search","q":"mug","filter":{"shop":7}}"#);
    assert_eq!(allowed["ok"], true, "{allowed}");
    assert_eq!(allowed["search"]["hits"].as_array().unwrap().len(), 1);

    let sync_cmd = run(r#"{"op":"sync_begin"}"#);
    assert_eq!(sync_cmd["ok"], true, "{sync_cmd}");
    let sync_id = sync_cmd["sync_id"].as_str().unwrap();
    let abort = run(&format!(r#"{{"op":"sync_abort","sync_id":"{sync_id}"}}"#));
    assert_eq!(abort["ok"], true, "{abort}");

    // Fast path: omitted customer fails, FLAG_HAS_CUSTOMER + extra filter succeeds.
    let mut ids = [0u64; 10];
    let mut scores = [0f32; 10];
    let mut total = 0u64;
    let fast_err = command::run_search_fast(
        &a,
        |m| m,
        "mug",
        10,
        0,
        0,
        Some(r#"{"brand":"Acme"}"#),
        &mut ids,
        &mut scores,
        &mut total,
    )
    .unwrap_err();
    assert!(fast_err.contains("require_customer_filter"), "{fast_err}");

    let flag_has_customer: u32 = 4;
    let n = command::run_search_fast(
        &a,
        |m| m,
        "mug",
        10,
        flag_has_customer,
        7,
        Some(r#"{"brand":"Acme"}"#),
        &mut ids,
        &mut scores,
        &mut total,
    )
    .unwrap();
    assert_eq!(n, 1);
    assert_eq!(ids[0], 1);

    // Unused import guard for FieldList: verify direct FieldList construction with customer passes validate.
    let fields = FieldList::new([("title", "title"), ("shop", "customer")]).unwrap();
    let direct = IndexSchema { fields, require_customer_filter: true, ..IndexSchema::default() };
    assert!(direct.validate().is_ok());
}

#[test]
fn public_execute_search_multi_enforces_require_customer_filter() {
    use std::sync::Arc;
    use talonsearch_core::memtable::L0Memtable;
    use talonsearch_core::query::{execute_search_multi, execute_search_multi_unclamped};
    use talonsearch_core::segment::{MmapSegment, SegmentTombstones};

    let dir = TempDir::of("req_cust", "exec_multi", false);
    let schema = strict_schema();
    let docs = talonsearch_core::DocMapper::new(&schema)
        .parse_docs(
            br#"[
                {"id": 1, "title": "enamel mug", "brand": "Acme", "shop": 7},
                {"id": 2, "title": "ceramic mug", "brand": "Acme", "shop": 8}
            ]"#,
        )
        .unwrap();
    let idx_dir = dir.0.join("idx");
    let (eng, _) =
        TalonEngine::build_from_docs_with_schema(&docs, &idx_dir, schema.clone(), 1).unwrap();
    drop(eng);
    let seg = Arc::new(MmapSegment::open(&idx_dir.join("seg_1")).unwrap());
    let (l0, _, _) =
        L0Memtable::open_with_mode(None, true, 0, &schema, [6.0, 6.0, 3.0, 40.0]).unwrap();
    let tombstones = [SegmentTombstones::empty()];

    let unscoped = SearchRequest {
        query: QueryKind::Terms {
            terms: vec!["mug".into()],
            require_all: false,
            field_mask: FieldMask::default(),
            highlight: false,
        },
        ..SearchRequest::default()
    };
    assert_required_err(
        "execute_search_multi",
        execute_search_multi(&[Arc::clone(&seg)], &tombstones, &l0, &schema, &unscoped, false)
            .unwrap_err(),
    );
    assert_required_err(
        "execute_search_multi_unclamped",
        execute_search_multi_unclamped(
            &[Arc::clone(&seg)],
            &tombstones,
            &l0,
            &schema,
            &unscoped,
            false,
        )
        .unwrap_err(),
    );

    let scoped = SearchRequest {
        filter: {
            let mut s = FilterSpec::default();
            s.tenant_id = Some(7);
            s
        },
        ..unscoped
    };
    let r1 = execute_search_multi(&[Arc::clone(&seg)], &tombstones, &l0, &schema, &scoped, false)
        .unwrap();
    assert_eq!(r1.hits.len(), 1);
    assert_eq!(r1.hits[0].id, 1);

    let r2 =
        execute_search_multi_unclamped(&[seg], &tombstones, &l0, &schema, &scoped, false).unwrap();
    assert_eq!(r2.hits.len(), 1);
    assert_eq!(r2.hits[0].id, 1);
}

#[test]
fn strict_customer_filter_accepts_fully_scoped_disjunctions_and_refuses_unscoped_branches() {
    let dir = TempDir::of("req_cust", "or_filters", false);
    let eng = TalonEngine::create_empty(&dir.0.join("idx"), strict_schema()).unwrap();
    let docs = eng
        .mapper()
        .parse_docs(
            br#"[
                {"id": 1, "title": "enamel mug", "brand": "Acme", "shop": 1},
                {"id": 2, "title": "ceramic mug", "brand": "Beta", "shop": 2},
                {"id": 3, "title": "steel mug", "brand": "Acme", "shop": 3}
            ]"#,
        )
        .unwrap();
    eng.upsert_batch_live(docs).unwrap();

    let make_req = |filter: FilterSpec| SearchRequest {
        query: QueryKind::Terms {
            terms: vec!["mug".into()],
            require_all: false,
            field_mask: FieldMask::default(),
            highlight: false,
        },
        filter,
        ..SearchRequest::default()
    };

    // 1. Disjunction where every branch sets `shop` passes search, IDs, and completion.
    let both_shops =
        eng.mapper().read_filter(json!({ "any": [{ "shop": 1 }, { "shop": 2 }] })).unwrap();
    let hits = eng.search(&make_req(both_shops.clone())).unwrap();
    assert_eq!(hits.total_hits, 2);
    let mut ids: Vec<u64> = hits.hits.iter().map(|h| h.id).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2]);
    assert_eq!(eng.search_ids(&make_req(both_shops.clone()), None).unwrap().total(), 2);
    let completions = eng
        .complete(&CompleteRequest { filter: both_shops, ..CompleteRequest::new("enam") })
        .unwrap();
    assert_eq!(completions.completions, vec!["enamel"]);

    // 2. Mixed per-branch ACLs (`any: [{shop: 1, brand: "Acme"}, {shop: 2, brand: "Beta"}]`)
    //    and nested conjunctions (`all: [{brand: "Acme"}, {any: [{shop: 1}, {shop: 2}]}]`) pass.
    let mixed_acl = eng
        .mapper()
        .read_filter(json!({
            "any": [
                { "shop": 1, "brand": "Acme" },
                { "shop": 2, "brand": "Beta" }
            ]
        }))
        .unwrap();
    assert_eq!(eng.search(&make_req(mixed_acl.clone())).unwrap().total_hits, 2);
    assert_eq!(eng.search_ids(&make_req(mixed_acl.clone()), None).unwrap().total(), 2);
    assert_eq!(
        eng.complete(&CompleteRequest { filter: mixed_acl, ..CompleteRequest::new("ceram") })
            .unwrap()
            .completions,
        vec!["ceramic"]
    );

    let nested_all = eng
        .mapper()
        .read_filter(json!({
            "all": [
                { "brand": "Acme" },
                { "any": [{ "shop": 1 }, { "shop": 2 }] }
            ]
        }))
        .unwrap();
    assert_eq!(eng.search_ids(&make_req(nested_all), None).unwrap().total(), 1);

    // 3. Disjunction with an unscoped branch (`{brand: "Acme"}` without `shop`) is refused
    //    across search, IDs, and completion.
    let partially_unscoped =
        eng.mapper().read_filter(json!({ "any": [{ "shop": 1 }, { "brand": "Acme" }] })).unwrap();
    assert_required_err(
        "partial search",
        eng.search(&make_req(partially_unscoped.clone())).unwrap_err(),
    );
    assert_required_err(
        "partial search_ids",
        eng.search_ids(&make_req(partially_unscoped.clone()), None).unwrap_err(),
    );
    assert_required_err(
        "partial complete",
        eng.complete(&CompleteRequest {
            filter: partially_unscoped,
            ..CompleteRequest::new("enam")
        })
        .unwrap_err(),
    );

    // 4. Empty Rust disjunction (`push_any_group(vec![])`) with no customer scope is refused.
    let mut empty_group = FilterSpec::default();
    empty_group.push_any_group(Vec::new());
    assert_required_err(
        "empty group search",
        eng.search(&make_req(empty_group.clone())).unwrap_err(),
    );
    assert_required_err(
        "empty group search_ids",
        eng.search_ids(&make_req(empty_group.clone()), None).unwrap_err(),
    );
    assert_required_err(
        "empty group complete",
        eng.complete(&CompleteRequest { filter: empty_group, ..CompleteRequest::new("enam") })
            .unwrap_err(),
    );
}
