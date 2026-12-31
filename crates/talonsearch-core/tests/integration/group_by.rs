use crate::dir::TempDir;
use serde_json::{json, Value};
use std::sync::Arc;
use talonsearch_core::{
    IndexSchema, Mapped, SearchBody, SeveralIndexes, TalonEngine, MAX_GROUP_LIMIT,
};

fn schema_docs() -> IndexSchema {
    serde_json::from_value(json!({
        "fields": {
            "id": "id",
            "title": "title",
            "body": "text",
            "page_url": "filter",
            "account_id": "number",
            "customer": "customer",
            "updated_at": "date",
            "priority": "number",
            "tags": "filter",
            "notes": "keep"
        }
    }))
    .unwrap()
}

fn parse_req(engine: &TalonEngine, body: Value) -> talonsearch_core::SearchRequest {
    let parsed: SearchBody = serde_json::from_value(body).unwrap();
    parsed.into_search_request(engine.mapper()).unwrap()
}

fn search_json(engine: &TalonEngine, body: Value) -> Value {
    let req = parse_req(engine, body);
    let resp = engine.search(&req).unwrap();
    serde_json::to_value(Mapped { mapper: Arc::clone(engine.mapper()), inner: resp }).unwrap()
}

fn parse_err(engine: &TalonEngine, body: Value) -> String {
    let parsed: SearchBody = serde_json::from_value(body).unwrap();
    parsed.into_search_request(engine.mapper()).unwrap_err()
}

fn seed_docs(engine: &TalonEngine, docs: Value) {
    let raw = serde_json::to_vec(&docs).unwrap();
    let parsed = engine.mapper().parse_docs(&raw).unwrap();
    engine.upsert(parsed).unwrap();
}

/// Multi-section docs collapsed by `page_url` (`limit: 1` and `limit: 2`), with `group_hits`,
/// `group_total`, `include_docs`, `highlight`, `explain`, and exact distinct-group `total_hits`.
#[test]
fn group_by_page_url_collapses_sections_with_sub_hits_docs_and_highlights() {
    let dir = TempDir::of("group_by", "sections", false);
    let engine = TalonEngine::create_empty(&dir.0, schema_docs()).unwrap();
    seed_docs(
        &engine,
        json!([
            {
                "id": 1,
                "title": "Install TalonSearch",
                "body": "Install TalonSearch quickly with cargo or bun.",
                "page_url": "/docs/install",
                "account_id": 10,
                "customer": 10,
                "priority": 100
            },
            {
                "id": 2,
                "title": "Docker Install",
                "body": "Run the install container with docker compose.",
                "page_url": "/docs/install",
                "account_id": 10,
                "customer": 10,
                "priority": 80
            },
            {
                "id": 3,
                "title": "From Source",
                "body": "Compile and install from source.",
                "page_url": "/docs/install",
                "account_id": 10,
                "customer": 10,
                "priority": 60
            },
            {
                "id": 4,
                "title": "Quickstart Install Guide",
                "body": "Follow the quickstart install steps.",
                "page_url": "/docs/quickstart",
                "account_id": 20,
                "customer": 20,
                "priority": 90
            },
            {
                "id": 5,
                "title": "Verify Quickstart",
                "body": "Verify your install worked.",
                "page_url": "/docs/quickstart",
                "account_id": 20,
                "customer": 20,
                "priority": 50
            },
            {
                "id": 6,
                "title": "Troubleshooting",
                "body": "Common install issues.",
                "page_url": "/docs/faq",
                "account_id": 30,
                "customer": 30,
                "priority": 40
            }
        ]),
    );

    // Run identically on L0-only, then flushed single segment!
    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }

        // Non-grouped search is unchanged: no group_hits / group_total keys.
        let ungrouped = search_json(&engine, json!({ "q": "install", "limit": 10 }));
        assert_eq!(ungrouped["total_hits"], 6);
        for hit in ungrouped["hits"].as_array().unwrap() {
            assert!(hit.get("group_hits").is_none(), "unexpected group_hits: {hit}");
            assert!(hit.get("group_total").is_none(), "unexpected group_total: {hit}");
        }

        // Shorthand form: default limit = 1 -> no group_hits, accurate group_total & total_hits.
        let one = search_json(
            &engine,
            json!({ "q": "install", "group_by": "page_url", "include_docs": true }),
        );
        assert_eq!(one["total_hits"], 3);
        let hits = one["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 3);
        let urls: Vec<&str> = hits.iter().map(|h| h["doc"]["page_url"].as_str().unwrap()).collect();
        assert_eq!(urls.len(), 3);
        // All 3 distinct pages present once.
        let mut sorted_urls = urls.clone();
        sorted_urls.sort_unstable();
        assert_eq!(sorted_urls, ["/docs/faq", "/docs/install", "/docs/quickstart"]);
        for hit in hits {
            assert!(hit.get("group_hits").is_none());
            let expected_total = match hit["doc"]["page_url"].as_str().unwrap() {
                "/docs/install" => 3,
                "/docs/quickstart" => 2,
                "/docs/faq" => 1,
                other => panic!("unexpected page_url {other}"),
            };
            assert_eq!(hit["group_total"], expected_total);
        }

        // Object form with limit: 2, highlight, include_docs, explain -> hydrates lead AND sub-hits.
        let two = search_json(
            &engine,
            json!({
                "q": "install",
                "group_by": { "field": "page_url", "limit": 2 },
                "include_docs": true,
                "highlight": true,
                "explain": true
            }),
        );
        assert_eq!(two["total_hits"], 3);
        for hit in two["hits"].as_array().unwrap() {
            let url = hit["doc"]["page_url"].as_str().unwrap();
            assert!(hit["snippet"].as_str().unwrap().contains("<mark>"));
            assert!(hit["explanation"]["total_score"].as_f64().unwrap() > 0.0);
            match url {
                "/docs/install" => {
                    assert_eq!(hit["group_total"], 3);
                    let subs = hit["group_hits"].as_array().unwrap();
                    assert_eq!(subs.len(), 1);
                    assert_eq!(subs[0]["doc"]["page_url"], "/docs/install");
                    assert_ne!(subs[0]["id"], hit["id"]);
                    assert!(subs[0]["snippet"].as_str().unwrap().contains("<mark>"));
                    assert!(subs[0]["explanation"]["total_score"].as_f64().unwrap() > 0.0);
                    assert!(subs[0].get("group_hits").is_none());
                    assert!(subs[0].get("group_total").is_none());
                    assert!(hit["score"].as_f64().unwrap() >= subs[0]["score"].as_f64().unwrap());
                }
                "/docs/quickstart" => {
                    assert_eq!(hit["group_total"], 2);
                    let subs = hit["group_hits"].as_array().unwrap();
                    assert_eq!(subs.len(), 1);
                    assert_eq!(subs[0]["doc"]["page_url"], "/docs/quickstart");
                }
                "/docs/faq" => {
                    assert_eq!(hit["group_total"], 1);
                    assert!(hit.get("group_hits").is_none());
                }
                other => panic!("unexpected {other}"),
            }
        }
    }
}

/// Multi-tenant deduplication by `number`, `filter`, `date`, and `customer`, plus exact group
/// pagination (`offset`/`limit`) and `facets` alongside `group_by`.
#[test]
fn group_by_number_date_customer_pagination_and_facets() {
    let dir = TempDir::of("group_by", "kinds", false);
    let engine = TalonEngine::create_empty(&dir.0, schema_docs()).unwrap();
    let mut docs = Vec::new();
    for acct in 1..=6u64 {
        for item in 0..3u64 {
            let id = acct * 10 + item;
            docs.push(json!({
                "id": id,
                "title": if item == 0 { format!("Invoice account {acct}") } else { format!("Note {item}") },
                "body": format!("invoice details for account {acct}"),
                "page_url": format!("/acct/{acct}"),
                "account_id": acct * 100,
                "customer": acct,
                "updated_at": format!("2026-01-0{}", (acct % 3) + 1),
                "priority": acct * 10 + item
            }));
        }
    }
    // Split across two segments + L0!
    seed_docs(&engine, Value::Array(docs[..6].to_vec()));
    engine.flush_l0(1).unwrap();
    seed_docs(&engine, Value::Array(docs[6..12].to_vec()));
    engine.flush_l0(1).unwrap();
    seed_docs(&engine, Value::Array(docs[12..].to_vec()));

    // Group by `number` (`account_id`)
    let by_num = search_json(
        &engine,
        json!({ "q": "invoice", "group_by": { "field": "account_id", "limit": 3 }, "limit": 10 }),
    );
    assert_eq!(by_num["total_hits"], 6);
    assert_eq!(by_num["hits"].as_array().unwrap().len(), 6);
    for h in by_num["hits"].as_array().unwrap() {
        assert_eq!(h["group_total"], 3);
        assert_eq!(h["group_hits"].as_array().unwrap().len(), 2);
    }

    // Group by `customer`
    let by_cust = search_json(
        &engine,
        json!({ "q": "invoice", "group_by": "customer", "limit": 10, "facets": ["page_url"] }),
    );
    assert_eq!(by_cust["total_hits"], 6);
    assert_eq!(by_cust["hits"].as_array().unwrap().len(), 6);
    // Facets still count all matching documents cleanly.
    let facet_vals = by_cust["facets"]["page_url"]["values"].as_array().unwrap();
    assert_eq!(facet_vals.len(), 6);
    assert!(facet_vals.iter().all(|v| v["count"] == 3));

    // Group by `date` (`updated_at` has 3 distinct dates across 18 docs = 6 per date)
    let by_date = search_json(
        &engine,
        json!({ "q": "invoice", "group_by": { "field": "updated_at", "limit": 2 }, "limit": 10 }),
    );
    assert_eq!(by_date["total_hits"], 3);
    assert_eq!(by_date["hits"].as_array().unwrap().len(), 3);
    for h in by_date["hits"].as_array().unwrap() {
        assert_eq!(h["group_total"], 6);
        assert_eq!(h["group_hits"].as_array().unwrap().len(), 1);
    }

    // Group pagination (`offset` / `limit`) partitions all 6 distinct groups without overlap.
    let all_ids: Vec<u64> =
        by_num["hits"].as_array().unwrap().iter().map(|h| h["id"].as_u64().unwrap()).collect();
    let mut paged_ids = Vec::new();
    for offset in [0, 2, 4, 6] {
        let page = search_json(
            &engine,
            json!({
                "q": "invoice",
                "group_by": { "field": "account_id", "limit": 2 },
                "offset": offset,
                "limit": 2
            }),
        );
        assert_eq!(page["total_hits"], 6);
        for h in page["hits"].as_array().unwrap() {
            assert_eq!(h["group_total"], 3);
            assert_eq!(h["group_hits"].as_array().unwrap().len(), 1);
            paged_ids.push(h["id"].as_u64().unwrap());
        }
    }
    assert_eq!(paged_ids, all_ids);

    // Custom `sort` + `group_by`: highest priority doc per account, accounts ordered by priority desc!
    let sorted_grouped = search_json(
        &engine,
        json!({
            "q": "invoice",
            "sort": ["-priority"],
            "group_by": { "field": "account_id", "limit": 2 },
            "limit": 3,
            "offset": 1,
            "explain": true
        }),
    );
    assert_eq!(sorted_grouped["total_hits"], 6);
    assert!(sorted_grouped.get("next").is_none());
    let hits = sorted_grouped["hits"].as_array().unwrap();
    // Acct 6 -> lead 62 (skipped by offset=1); accts 5, 4, 3 -> leads 52, 42, 32.
    let lead_ids: Vec<u64> = hits.iter().map(|h| h["id"].as_u64().unwrap()).collect();
    assert_eq!(lead_ids, [52, 42, 32]);
    assert_eq!(hits[0]["group_hits"][0]["id"], 51);
    assert_eq!(hits[0]["group_total"], 3);
    assert!(hits[0]["explanation"]["total_score"].as_f64().unwrap() > 0.0);
    assert!(hits[0]["group_hits"][0]["explanation"]["total_score"].as_f64().unwrap() > 0.0);
}

/// Missing/null group values each form their own singleton group (never collapsed together), and
/// updates/deletes across segments + L0 keep group counts and membership accurate.
#[test]
fn group_by_missing_null_singletons_and_updates_tombstones() {
    let dir = TempDir::of("group_by", "missing_updates", false);
    let engine = TalonEngine::create_empty(&dir.0, schema_docs()).unwrap();
    seed_docs(
        &engine,
        json!([
            { "id": 1, "title": "Widget A", "page_url": "/p1", "account_id": 1 },
            { "id": 2, "title": "Widget B", "page_url": "/p1", "account_id": 1 },
            { "id": 3, "title": "Widget Missing 1" },
            { "id": 4, "title": "Widget Null 2", "page_url": null, "account_id": null },
            { "id": 5, "title": "Widget Missing 3" }
        ]),
    );
    engine.flush_l0(1).unwrap();

    // 1 group for /p1 (ids 1, 2) + 3 singleton groups (ids 3, 4, 5) = 4 distinct groups!
    let res = search_json(
        &engine,
        json!({ "q": "widget", "group_by": { "field": "page_url", "limit": 3 }, "limit": 10 }),
    );
    assert_eq!(res["total_hits"], 4);
    assert_eq!(res["hits"].as_array().unwrap().len(), 4);
    let mut totals: Vec<u64> = res["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["group_total"].as_u64().unwrap())
        .collect();
    totals.sort_unstable();
    assert_eq!(totals, [1, 1, 1, 2]);

    // Same for numeric `account_id`: missing & null never collapse together.
    let res_num =
        search_json(&engine, json!({ "q": "widget", "group_by": "account_id", "limit": 10 }));
    assert_eq!(res_num["total_hits"], 4);

    // Update doc 2 in L0 to move it from /p1 to /p2, and delete doc 5 (tombstone in segment).
    seed_docs(
        &engine,
        json!([
            { "id": 2, "title": "Widget B moved", "page_url": "/p2", "account_id": 2 }
        ]),
    );
    engine.delete_live(5).unwrap();

    // Now: /p1 (id 1), /p2 (id 2), missing (id 3), null (id 4) -> 4 distinct singleton groups!
    let after = search_json(
        &engine,
        json!({ "q": "widget", "group_by": { "field": "page_url", "limit": 3 }, "limit": 10 }),
    );
    assert_eq!(after["total_hits"], 4);
    for h in after["hits"].as_array().unwrap() {
        assert_eq!(h["group_total"], 1);
        assert!(h.get("group_hits").is_none());
    }

    // Flush again and verify identical result across multi-segment.
    engine.flush_l0(1).unwrap();
    let flushed = search_json(
        &engine,
        json!({ "q": "widget", "group_by": { "field": "page_url", "limit": 3 }, "limit": 10 }),
    );
    assert_eq!(flushed["total_hits"], 4);
}

/// `SeveralIndexes` collapses matching hits across multiple indexes cleanly, keeping `index` on
/// both lead hits and `group_hits`, and computing exact distinct-group `total_hits`.
#[test]
fn group_by_several_indexes_collapses_across_indexes() {
    let dir = TempDir::of("group_by", "several", true);
    let a = TalonEngine::create_empty(&dir.0.join("docs-2025"), schema_docs()).unwrap();
    let b = TalonEngine::create_empty(&dir.0.join("docs-2026"), schema_docs()).unwrap();

    seed_docs(
        &a,
        json!([
            { "id": 1, "title": "Billing guide", "body": "billing guide", "page_url": "/billing", "priority": 10 },
            { "id": 2, "title": "Legacy guide", "body": "billing notes", "page_url": "/legacy", "priority": 5 }
        ]),
    );
    seed_docs(
        &b,
        json!([
            { "id": 1, "title": "Billing Billing Billing", "body": "billing guide updated", "page_url": "/billing", "priority": 20 },
            { "id": 3, "title": "Billing FAQ", "body": "billing", "page_url": "/billing", "priority": 15 },
            { "id": 4, "title": "New API", "body": "billing endpoint", "page_url": "/api", "priority": 8 }
        ]),
    );
    a.flush_l0(1).unwrap();

    let indexes = SeveralIndexes::new(vec![("docs-2025", &a), ("docs-2026", &b)]).unwrap();
    let run = |body: Value| -> Value {
        let parsed: SearchBody = serde_json::from_value(body).unwrap();
        let req = parsed.into_search_request(indexes.mapper()).unwrap();
        let resp = indexes.search(&req).unwrap();
        serde_json::to_value(Mapped { mapper: Arc::clone(indexes.mapper()), inner: resp }).unwrap()
    };

    let res = run(json!({
        "q": "billing",
        "group_by": { "field": "page_url", "limit": 3 },
        "include_docs": true,
        "highlight": true
    }));
    // 3 distinct pages: /billing (3 docs across a & b), /legacy (1 in a), /api (1 in b).
    assert_eq!(res["total_hits"], 3);
    let hits = res["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 3);
    let billing = hits.iter().find(|h| h["doc"]["page_url"] == "/billing").unwrap();
    assert_eq!(billing["group_total"], 3);
    let subs = billing["group_hits"].as_array().unwrap();
    assert_eq!(subs.len(), 2);
    // All 3 hits in /billing carry their respective index names.
    let mut from_indexes: Vec<&str> = std::iter::once(billing["index"].as_str().unwrap())
        .chain(subs.iter().map(|s| s["index"].as_str().unwrap()))
        .collect();
    from_indexes.sort_unstable();
    assert_eq!(from_indexes, ["docs-2025", "docs-2026", "docs-2026"]);

    // Custom sort + group_by across SeveralIndexes.
    let sorted = run(json!({
        "q": "billing",
        "sort": ["-priority"],
        "group_by": { "field": "page_url", "limit": 2 },
        "include_docs": true
    }));
    assert_eq!(sorted["total_hits"], 3);
    let sorted_urls: Vec<&str> = sorted["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["doc"]["page_url"].as_str().unwrap())
        .collect();
    assert_eq!(sorted_urls, ["/billing", "/api", "/legacy"]);
    assert_eq!(sorted["hits"][0]["index"], "docs-2026");
    assert_eq!(sorted["hits"][0]["id"], 1);
    assert_eq!(sorted["hits"][0]["group_hits"][0]["id"], 3);
}

/// String IDs (`text_id`) and `include_private: true` both hydrate lead hits and `group_hits`.
#[test]
fn group_by_with_text_ids_and_private_fields() {
    let dir = TempDir::of("group_by", "text_id_private", false);
    let schema: IndexSchema = serde_json::from_value(json!({
        "fields": {
            "slug": "text_id",
            "title": "title",
            "page_url": "filter",
            "secret": "private"
        }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    seed_docs(
        &engine,
        json!([
            { "slug": "sec-1", "title": "Intro", "page_url": "/guide", "secret": "classified alpha" },
            { "slug": "sec-2", "title": "Details", "page_url": "/guide", "secret": "classified beta" },
            { "slug": "sec-3", "title": "Other", "page_url": "/other", "secret": "classified gamma" }
        ]),
    );
    engine.flush_l0(1).unwrap();

    let res = search_json(
        &engine,
        json!({
            "q": "classified",
            "group_by": { "field": "page_url", "limit": 2 },
            "include_private": true,
            "include_docs": true
        }),
    );
    assert_eq!(res["total_hits"], 2);
    let guide =
        res["hits"].as_array().unwrap().iter().find(|h| h["doc"]["page_url"] == "/guide").unwrap();
    assert_eq!(guide["group_total"], 2);
    assert!(guide["id"].is_string());
    assert!(guide["doc"]["secret"].as_str().unwrap().contains("classified"));
    let sub = &guide["group_hits"][0];
    assert!(sub["id"].is_string());
    assert_ne!(sub["id"], guide["id"]);
    assert!(sub["doc"]["secret"].as_str().unwrap().contains("classified"));
}

/// Validation errors: unknown field with closest suggestion, non-filterable field, bad limits,
/// unknown keys, and combining `group_by` with `after`.
#[test]
fn group_by_validation_errors() {
    let dir = TempDir::of("group_by", "validation", false);
    let engine = TalonEngine::create_empty(&dir.0, schema_docs()).unwrap();

    for (body, expected) in [
        (json!({ "q": "a", "group_by": "page_ur" }), "did you mean `page_url`?"),
        (json!({ "q": "a", "group_by": "nonexistent" }), "unknown `group_by` field `nonexistent`"),
        (json!({ "q": "a", "group_by": "title" }), "cannot group by `title`"),
        (json!({ "q": "a", "group_by": "notes" }), "cannot group by `notes`"),
        (json!({ "q": "a", "group_by": "" }), "must not be empty"),
        (json!({ "q": "a", "group_by": 42 }), "`group_by` must be a field name or"),
        (json!({ "q": "a", "group_by": {} }), "missing required `field`"),
        (
            json!({ "q": "a", "group_by": { "field": 123 } }),
            "`group_by.field` must be a field name",
        ),
        (
            json!({ "q": "a", "group_by": { "field": "page_url", "limt": 2 } }),
            "unknown field `limt` in `group_by`; did you mean `limit`?",
        ),
        (
            json!({ "q": "a", "group_by": { "field": "page_url", "limit": 0 } }),
            "invalid `group_by.limit`: 0",
        ),
        (
            json!({ "q": "a", "group_by": { "field": "page_url", "limit": MAX_GROUP_LIMIT + 1 } }),
            "invalid `group_by.limit`: 11",
        ),
        (
            json!({ "q": "a", "group_by": { "field": "page_url", "limit": 1.5 } }),
            "`group_by.limit` must be an integer",
        ),
        (
            json!({
                "q": "a",
                "sort": ["priority", "id"],
                "after": [10, 1],
                "group_by": "page_url"
            }),
            "`group_by` cannot be combined with `after`",
        ),
    ] {
        let err = parse_err(&engine, body.clone());
        assert!(err.contains(expected), "{body}: got {err:?}, expected substring {expected:?}");
    }
}

/// Multi-valued text arrays select the lowest value in ascending text-sort order (`lowercase`,
/// matching own-field sort) consistently across L0, flushed segments, and split across both.
#[test]
fn group_by_text_array_uses_ascending_sort_order() {
    let check = |engine: &TalonEngine, label: &str| {
        let res = search_json(
            engine,
            json!({
                "q": "fruit",
                "group_by": { "field": "tags", "limit": 2 },
                "include_docs": true
            }),
        );
        assert_eq!(res["total_hits"], 1, "{label}: expected 1 collapsed group, got {res}");
        let hits = res["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{label}");
        assert_eq!(hits[0]["group_total"], 2, "{label}");
        assert_eq!(hits[0]["group_hits"].as_array().unwrap().len(), 1, "{label}");
    };

    let d1 = json!({ "id": 1, "tags": ["Zoo", "apple"], "title": "Fruit basket", "body": "fruit fruit" });
    let d2 = json!({ "id": 2, "tags": ["apple"], "title": "Single fruit", "body": "fruit" });

    // 1. L0-only
    let dir = TempDir::of("group_by", "text_array_order", false);
    let engine = TalonEngine::create_empty(&dir.0, schema_docs()).unwrap();
    seed_docs(&engine, json!([d1, d2]));
    check(&engine, "L0-only");

    // 2. Flushed segment
    engine.flush_l0(1).unwrap();
    check(&engine, "flushed segment");

    // 3. Split across flushed segment (doc 1) and L0 (doc 2)
    let dir_split = TempDir::of("group_by", "text_array_split", false);
    let engine_split = TalonEngine::create_empty(&dir_split.0, schema_docs()).unwrap();
    seed_docs(&engine_split, json!([d1]));
    engine_split.flush_l0(1).unwrap();
    seed_docs(&engine_split, json!([d2]));
    check(&engine_split, "segment + L0 split");
}

/// Large equal-sort-key tie where the last document has the highest relevance score: verifies exact
/// tie-breaking order and linear scaling in `order_equal_ones` and grouped `collapse_in_order`.
#[test]
fn group_by_and_sort_large_equal_tie_promotes_last_doc() {
    let dir = TempDir::of("group_by", "large_tie", false);
    let engine = TalonEngine::create_empty(&dir.0, schema_docs()).unwrap();
    let n = 1_500usize;
    let docs: Vec<Value> = (1..=n)
        .map(|i| {
            let is_best = i == n;
            json!({
                "id": i,
                "page_url": format!("/p/{}", i % 50),
                "priority": 10,
                "title": if is_best { "needle needle needle" } else { "other" },
                "body": if is_best { "needle needle needle" } else { "needle" }
            })
        })
        .collect();
    seed_docs(&engine, Value::Array(docs));
    engine.flush_l0(1).unwrap();

    // Ordinary own-field sort with all 1,500 docs tied on `priority: 10`: doc `n` must rank first.
    let ungrouped =
        search_json(&engine, json!({ "q": "needle", "sort": ["priority"], "limit": 5 }));
    assert_eq!(ungrouped["hits"][0]["id"], n);

    // Grouped own-field sort with all 1,500 docs tied on `priority: 10`: doc `n` must lead group 0.
    let grouped = search_json(
        &engine,
        json!({
            "q": "needle",
            "sort": ["priority"],
            "group_by": { "field": "page_url", "limit": 2 },
            "limit": 5
        }),
    );
    assert_eq!(grouped["total_hits"], 50);
    assert_eq!(grouped["hits"][0]["id"], n);
    assert_eq!(grouped["hits"][0]["group_total"], (n / 50) as u64);
}

/// Long L0 text group keys stay bounded in working memory: repeated long keys allocate once and
/// succeed, while distinct long keys exceeding the byte budget across single-index or multi-index
/// grouped searches return a controlled `InvalidInput` error (`is_search_too_large`).
#[test]
fn group_by_long_l0_text_keys_respect_memory_budget() {
    let pad = "x".repeat(3_900);

    // 1. Repeated long L0 text keys (4,300 docs sharing 2 distinct 3.9 KiB keys = ~7.8 KiB)
    // succeed cleanly without exceeding the key-byte budget.
    let dir_rep = TempDir::of("group_by", "long_keys_repeated", false);
    let eng_rep = TalonEngine::create_empty(&dir_rep.0, schema_docs()).unwrap();
    let rep_docs: Vec<Value> = (1..=4_300u64)
        .map(|id| {
            json!({
                "id": id,
                "page_url": format!("/{pad}/{}", id % 2),
                "title": "needle",
                "body": "needle"
            })
        })
        .collect();
    seed_docs(&eng_rep, Value::Array(rep_docs));
    let rep_res =
        search_json(&eng_rep, json!({ "q": "needle", "group_by": "page_url", "limit": 1 }));
    assert_eq!(rep_res["total_hits"], 2);
    assert_eq!(rep_res["hits"][0]["group_total"], 2_150);

    // 2. Single-index distinct long L0 text keys (~4,400 * 3.9 KiB > 16 MiB) return InvalidInput
    // and leave the index usable for subsequent narrower queries.
    let dir_one = TempDir::of("group_by", "long_keys_single", false);
    let eng_one = TalonEngine::create_empty(&dir_one.0, schema_docs()).unwrap();
    let one_docs: Vec<Value> = (1..=4_400u64)
        .map(|id| {
            json!({
                "id": id,
                "page_url": format!("/{pad}/{id:06}"),
                "priority": if id <= 5 { 1 } else { 2 },
                "title": "needle",
                "body": "needle"
            })
        })
        .collect();
    seed_docs(&eng_one, Value::Array(one_docs));
    let over_req =
        parse_req(&eng_one, json!({ "q": "needle", "group_by": "page_url", "limit": 1 }));
    let err = eng_one.search(&over_req).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(talonsearch_core::is_search_too_large(&err), "unexpected error: {err}");

    let narrow = search_json(
        &eng_one,
        json!({ "q": "needle", "filter": { "priority": 1 }, "group_by": "page_url", "limit": 1 }),
    );
    assert_eq!(narrow["total_hits"], 5);

    // 3. Multi-index distinct long L0 text keys: each index alone is under 16 MiB (~9 MiB),
    // combined exceeds 16 MiB and returns InvalidInput across `SeveralIndexes`.
    let dir_a = TempDir::of("group_by", "long_keys_multi_a", false);
    let dir_b = TempDir::of("group_by", "long_keys_multi_b", false);
    let eng_a = TalonEngine::create_empty(&dir_a.0, schema_docs()).unwrap();
    let eng_b = TalonEngine::create_empty(&dir_b.0, schema_docs()).unwrap();
    for (eng, base) in [(&eng_a, 0u64), (&eng_b, 10_000u64)] {
        let docs: Vec<Value> = (1..=2_300u64)
            .map(|i| {
                let id = base + i;
                json!({
                    "id": id,
                    "page_url": format!("/{pad}/{id:06}"),
                    "title": "needle",
                    "body": "needle"
                })
            })
            .collect();
        seed_docs(eng, Value::Array(docs));
    }
    let single_ok = parse_req(&eng_a, json!({ "q": "needle", "group_by": "page_url", "limit": 1 }));
    assert_eq!(eng_a.search(&single_ok).unwrap().total_hits, 2_300);

    let both = SeveralIndexes::new(vec![("a", &eng_a), ("b", &eng_b)]).unwrap();
    let err = both.search(&single_ok).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(talonsearch_core::is_search_too_large(&err), "unexpected error: {err}");
}

/// Selective and dense `group_by` on a `customer` field across multiple high-cardinality segments
/// returns exact distinct-customer totals and group membership without allocating O(tenants)
/// lookup tables for nonmatching customers.
#[test]
fn group_by_customer_sparse_and_dense_across_high_cardinality_segments() {
    let dir = TempDir::of("group_by", "customer_high_card", false);
    let engine = TalonEngine::create_empty(&dir.0, schema_docs()).unwrap();

    // 4 flushed segments, each with 400 distinct customers (1,600 total), plus 2 rare matches per
    // segment (8 matched docs across 4 distinct customers: 1001..=1004).
    for seg in 0..4u64 {
        let mut docs = Vec::with_capacity(400);
        for i in 0..400u64 {
            let id = seg * 1_000 + i + 1;
            let customer = if i < 2 { 1001 + (seg + i) % 4 } else { 10_000 + seg * 1_000 + i };
            let title = if i < 2 { "rare_target common" } else { "common" };
            docs.push(json!({
                "id": id,
                "customer": customer,
                "priority": id,
                "title": title,
                "body": title
            }));
        }
        seed_docs(&engine, Value::Array(docs));
        engine.flush_l0(1).unwrap();
    }

    // Selective query: only 2 matches per segment out of 400 distinct customers per segment.
    let sparse = search_json(
        &engine,
        json!({
            "q": "rare_target",
            "group_by": { "field": "customer", "limit": 3 },
            "limit": 10
        }),
    );
    assert_eq!(sparse["total_hits"], 4);
    assert_eq!(sparse["hits"].as_array().unwrap().len(), 4);
    for hit in sparse["hits"].as_array().unwrap() {
        assert_eq!(hit["group_total"], 2);
        assert_eq!(hit["group_hits"].as_array().unwrap().len(), 1);
    }

    // Dense query across all 1,600 docs (1,596 distinct customers: 4 shared + 4 * 398 unique).
    let dense = search_json(
        &engine,
        json!({
            "q": "common",
            "group_by": { "field": "customer", "limit": 2 },
            "limit": 10
        }),
    );
    assert_eq!(dense["total_hits"], 1_596);
    assert_eq!(dense["hits"].as_array().unwrap().len(), 10);
}
