//! Field mapping, string IDs, stored fields, partial updates and sync through the public API.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::sync::Arc;
use talonsearch_core::mapping::xxh64;
use talonsearch_core::{
    DocInput, FilterSpec, IndexSchema, Mapped, SearchBody, SearchResponse, TalonEngine,
};

use crate::dir;
use dir::TempDir;

fn temp_dir(name: &str) -> TempDir {
    TempDir::of("ingest", name, true)
}

fn products() -> IndexSchema {
    serde_json::from_value(json!({
        "fields": {
            "sku_id": "text_id",
            "name": "title",
            "summary": "text",
            "description": "text",
            "account_id": "customer",
            "state": "filter",
            "created_at": "date",
            "price": "keep",
            "tags": "keep"
        }
    }))
    .unwrap()
}

fn upsert(eng: &TalonEngine, docs: &Value) -> Result<usize, String> {
    let parsed = eng.mapper().parse_docs(docs.to_string().as_bytes())?;
    eng.upsert(parsed).map_err(|e| e.to_string())
}

fn update(eng: &TalonEngine, docs: &Value) -> Result<(usize, Vec<usize>), String> {
    let patches = eng.mapper().parse_patches(docs.to_string().as_bytes())?;
    eng.update(&patches).map(|r| (r.updated, r.missing)).map_err(|e| e.to_string())
}

fn search(eng: &TalonEngine, req: Value) -> Result<Value, String> {
    let asked: SearchBody = serde_json::from_value(req).map_err(|e| e.to_string())?;
    let resp: SearchResponse = eng.search(&asked.into_search_request(eng.mapper())?).unwrap();
    Ok(serde_json::to_value(Mapped { mapper: Arc::clone(eng.mapper()), inner: resp }).unwrap())
}

fn id_of(eng: &TalonEngine, id: &str) -> u64 {
    eng.mapper().parse_id(&id.into()).unwrap().0
}

fn get(eng: &TalonEngine, id: &str) -> Value {
    let doc = eng.get_doc(id_of(eng, id)).unwrap();
    doc.map_or(Value::Null, |d| {
        serde_json::to_value(Mapped { mapper: Arc::clone(eng.mapper()), inner: d }).unwrap()
    })
}

const UUID: &str = "0198c7a2-7e5b-7c31-9f64-2f1c0a9b7d11";

fn mug() -> Value {
    json!({
        "sku_id": UUID, "name": "Enamel Mug", "summary": "Camping mug", "description": "Holds 350 ml",
        "account_id": "7", "state": "active", "created_at": "2026-03-01T09:00:00Z",
        "price": 12.5, "tags": ["camp", "steel"]
    })
}

#[test]
fn a_stored_number_comes_back_with_all_its_digits() {
    let dir = temp_dir("digits");
    let schema = serde_json::from_value(json!({ "fields": { "n": "keep" } })).unwrap();
    let eng = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = r#"[{ "id": 1, "n": 920525.4452405323 }, { "id": 2, "n": 0.1234567890123456 }]"#;
    eng.upsert(eng.mapper().parse_docs(docs.as_bytes()).unwrap()).unwrap();
    let found: Vec<String> =
        [1, 2].map(|id| eng.get_doc(id).unwrap().unwrap().extra).into_iter().collect();
    assert_eq!(found, [r#"{"n":920525.4452405323}"#, r#"{"n":0.1234567890123456}"#]);
}

#[test]
fn xxh64_matches_reference_vectors() {
    assert_eq!(xxh64(b""), 0xEF46_DB37_51D8_E999);
    assert_eq!(xxh64(b"a"), 0xD24E_C4F1_A98C_6E5B);
    assert_eq!(xxh64(b"abc"), 0x44BC_2CF5_AD77_0999);
    assert_eq!(xxh64(b"Nobody inspects the spammish repetition"), 0xFBCE_A83C_8A37_8BF1);
}

#[test]
fn mapped_documents_round_trip_through_wal_segments_and_compaction() {
    let dir = temp_dir("roundtrip");
    let eng = TalonEngine::open_or_create(&dir.0, products()).unwrap();
    upsert(&eng, &mug()).unwrap();
    assert_eq!(get(&eng, UUID), mug());

    // WAL replay after reopening, then a flushed segment, then compaction with another document.
    drop(eng);
    let eng = TalonEngine::open(&dir.0).unwrap();
    assert_eq!(get(&eng, UUID), mug());
    eng.flush_l0(1).unwrap();
    assert_eq!(get(&eng, UUID), mug());
    upsert(&eng, &json!({"sku_id": "b-2", "name": "Tin Plate"})).unwrap();
    eng.compact(2).unwrap();
    assert_eq!(get(&eng, UUID), mug());

    let r =
        search(&eng, json!({"q": "@name mug", "include_docs": true, "filter": {"account_id": 7}}))
            .unwrap();
    assert_eq!(r["hits"][0]["id"], UUID);
    assert_eq!(r["hits"][0]["doc"]["price"], 12.5);
    let r = search(&eng, json!({"q": "plate"})).unwrap();
    assert_eq!(r["hits"][0]["id"], "b-2");
    let r = search(&eng, json!({"q": "@name enamle  mug", "suggest_spelling": true})).unwrap();
    assert_eq!(r["did_you_mean"], "@name enamel  mug");

    let reader = TalonEngine::open_read_only_live(&dir.0).unwrap();
    upsert(&eng, &json!({"sku_id": "c-3", "name": "Live Ladle", "price": 3})).unwrap();
    assert_eq!(get(&reader, "c-3")["price"], 3);
}

#[test]
fn string_ids_belong_to_their_hits_wherever_documents_are() {
    let dir = temp_dir("hit_keys");
    let eng = TalonEngine::open_or_create(&dir.0, products()).unwrap();
    let row = |i: u32, version: u32| json!({"sku_id": format!("sku-{i}"), "name": format!("Mug v{version} n{i}"), "summary": format!("text {i}")});
    // Two segments and memory. Each part replaces a third of the one before.
    for part in 0..3u32 {
        let rows: Vec<Value> = (part * 60..part * 60 + 90).map(|i| row(i, part)).collect();
        upsert(&eng, &json!(rows)).unwrap();
        if part < 2 {
            eng.flush_l0(1).unwrap();
        }
    }
    eng.delete_live(id_of(&eng, "sku-5")).unwrap();
    for sort in [json!(null), json!(["-sku_id"])] {
        for extra in [
            json!({}),
            json!({"highlight": true}),
            json!({"include_docs": true}),
            json!({"explain": true}),
        ] {
            let mut seen = std::collections::BTreeSet::new();
            for offset in [0, 100, 200] {
                let mut req = json!({"q": "mug", "limit": 100, "offset": offset, "sort": sort, "need_exact_total": true});
                req.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                let r = search(&eng, req).unwrap();
                assert_eq!(r["total_hits"], 209);
                for h in r["hits"].as_array().unwrap() {
                    let id = h["id"].as_str().unwrap();
                    assert!(seen.insert(id.to_owned()), "{id} twice");
                    if let Some(d) = h.get("doc").filter(|d| !d.is_null()) {
                        assert_eq!(d["sku_id"], id);
                    }
                }
            }
            assert_eq!(seen.len(), 209);
            assert!(!seen.contains("sku-5"));
        }
    }
    let each_finds_its_own = || {
        for i in [0, 59, 60, 89, 90, 149, 150, 209] {
            let r = search(&eng, json!({"q": format!("n{i}")})).unwrap();
            assert_eq!(r["hits"][0]["id"], format!("sku-{i}"));
            assert_eq!(r["hits"].as_array().unwrap().len(), 1);
        }
    };
    each_finds_its_own();
    eng.flush_l0(1).unwrap();
    eng.compact(1).unwrap();
    assert_eq!(eng.segment_count(), 1);
    each_finds_its_own();
}

#[test]
fn a_large_batch_replaces_every_older_copy_wherever_it_is() {
    for id_word in ["id", "text_id"] {
        // IDs in a row, with gaps, and (as strings, by their hash) in no order.
        for step in [1u64, 3] {
            let dir = temp_dir(&format!("replace_{id_word}_{step}"));
            let fields = json!({ "id": id_word, "title": "title" });
            let schema = serde_json::from_value(json!({ "fields": fields })).unwrap();
            let eng = TalonEngine::open_or_create(&dir.0, schema).unwrap();
            let rows = |ids: std::ops::Range<u64>, word: &str| -> Value {
                let id =
                    |i: u64| if id_word == "text_id" { json!(format!("d{i}")) } else { json!(i) };
                ids.map(|i| json!({"id": id(i * step), "title": word})).collect()
            };
            upsert(&eng, &rows(0..5_000, "old")).unwrap();
            upsert(&eng, &rows(5_000..10_000, "old")).unwrap();
            upsert(&eng, &rows(10_000..10_300, "old")).unwrap();
            // Most of one segment, a few of the other, and one of those in memory.
            upsert(&eng, &rows(600..5_020, "new")).unwrap();
            upsert(&eng, &rows(10_299..14_400, "new")).unwrap();
            let total = |q: &str| {
                let r = search(&eng, json!({"q": q, "need_exact_total": true, "limit": 1}));
                r.unwrap()["total_hits"].as_u64().unwrap()
            };
            assert_eq!((total("old"), total("new")), (5_879, 8_521), "{id_word} {step}");
        }
    }
}

#[test]
fn many_documents_come_back_in_the_order_asked_for_wherever_they_are() {
    let dir = temp_dir("get_docs");
    let eng = TalonEngine::create_empty(&dir.0.join("index"), IndexSchema::default()).unwrap();
    let write = |ids: std::ops::Range<u64>, round: &str| {
        // Tenants take turns, so that IDs in order are not in the order of the stored blocks.
        let docs = ids.map(|id| doc(id, (id % 7) as u32, &format!("{round} {id}"))).collect();
        eng.upsert(docs).unwrap();
    };
    write(0..1000, "first");
    eng.flush_l0(1).unwrap();
    write(500..700, "second");
    eng.flush_l0(1).unwrap();
    write(650..750, "third");
    eng.delete_batch_live(&[3, 510, 660]).unwrap();
    assert_eq!(eng.segment_count(), 2);

    // Every ID below 1100 twice, in no order.
    let ids: Vec<u64> = (0..2200).map(|i| i * 7919 % 1100).collect();
    let want: Vec<Option<DocInput>> = ids
        .iter()
        .map(|&id| {
            let round = match id {
                3 | 510 | 660 | 1000.. => return None,
                650..750 => "third",
                500..650 => "second",
                _ => "first",
            };
            Some(doc(id, (id % 7) as u32, &format!("{round} {id}")))
        })
        .collect();
    assert_eq!(eng.get_docs(&ids).unwrap(), want);
    assert_eq!(ids.iter().map(|&id| eng.get_doc(id).unwrap()).collect::<Vec<_>>(), want);
    assert_eq!(eng.get_docs(&[]).unwrap(), []);
}

#[test]
fn update_changes_only_the_fields_sent() {
    let dir = temp_dir("update");
    let eng = TalonEngine::open_or_create(&dir.0, products()).unwrap();
    upsert(&eng, &mug()).unwrap();
    eng.flush_l0(1).unwrap();
    let n = update(
        &eng,
        &json!([
            {"sku_id": UUID, "state": "sold"},
            {"sku_id": UUID, "price": 9, "summary": "Trail mug"},
            {"sku_id": "nope", "state": "sold"}
        ]),
    )
    .unwrap();
    assert_eq!(n, (2, vec![2]));
    let got = get(&eng, UUID);
    assert_eq!(got["state"], "sold");
    assert_eq!(got["price"], 9);
    assert_eq!(got["name"], "Enamel Mug");
    assert_eq!(got["created_at"], "2026-03-01T09:00:00Z");
    // `summary` was re-joined with the stored `description`.
    assert_eq!(search(&eng, json!({"q": "trail"})).unwrap()["total_hits"], 1);
    assert_eq!(search(&eng, json!({"q": "350"})).unwrap()["total_hits"], 1);
    assert_eq!(search(&eng, json!({"q": "camping"})).unwrap()["total_hits"], 0);
}

#[test]
fn an_update_of_one_field_keeps_the_others_of_its_group() {
    let dir = temp_dir("joined");
    let schema = r#"{"fields": {"summary": "text", "notes": "text"}}"#;
    let schema: IndexSchema = serde_json::from_str(schema).unwrap();
    let eng = TalonEngine::open_or_create(&dir.0, schema).unwrap();
    upsert(&eng, &json!({"id": 1, "summary": "a", "notes": "b"})).unwrap();
    update(&eng, &json!({"id": 1, "summary": "c"})).unwrap();
    assert_eq!(eng.get_doc(1).unwrap().unwrap().body, "c\nb");
    assert_eq!(get(&eng, "1"), json!({"id": 1, "summary": "c", "notes": "b"}));
}

#[test]
fn a_customer_comes_back_as_it_was_sent_and_never_unasked() {
    let dir = temp_dir("customers");
    let eng = TalonEngine::open_or_create(&dir.0, products()).unwrap();
    for text in ["\u{a0}7", "7\u{2002}", "\u{a0}", "+7", "7.0"] {
        assert!(upsert(&eng, &json!({"sku_id":"a","account_id":text})).is_err(), "{text}");
        assert!(eng.mapper().read_filter(json!({"account_id":text})).is_err(), "{text}");
    }
    for customer in [json!(0), json!(7), json!("7"), json!("\u{b}7\r"), json!(null)] {
        upsert(&eng, &json!({"sku_id": "a", "name": "Mug", "account_id": customer})).unwrap();
        assert_eq!(get(&eng, "a")["account_id"], customer);
    }
    upsert(&eng, &json!({"sku_id": "a", "name": "Mug"})).unwrap();
    assert_eq!(get(&eng, "a").get("account_id"), None);
}

fn batch(name: &str) -> (TempDir, TalonEngine, Vec<Value>) {
    let dir = temp_dir(name);
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let docs: Vec<_> = (1..=100).map(|id| json!({"id": id, "title": "old"})).collect();
    upsert(&eng, &Value::Array(docs)).unwrap();
    eng.flush_l0(1).unwrap();
    let patches = (1..=100).rev().map(|id| json!({"id": id, "title": "new"})).collect();
    (dir, eng, patches)
}

#[test]
fn repeated_updates_see_the_previous_patch() {
    let (_dir, eng, mut patches) = batch("repeat");
    patches.push(json!({"id": 81, "body": "added"}));
    patches.push(json!({"id": 81, "title": "last"}));
    assert_eq!(update(&eng, &Value::Array(patches)).unwrap(), (102, vec![]));
    assert_eq!(get(&eng, "81"), json!({"id": 81, "body": "added", "title": "last"}));
}

#[test]
fn missing_updates_keep_their_places() {
    let (_dir, eng, mut patches) = batch("missing");
    for at in [2, 94] {
        patches[at] = json!({"id": 101, "title": "missing"});
    }
    assert_eq!(update(&eng, &Value::Array(patches)).unwrap(), (98, vec![2, 94]));
    assert_eq!(get(&eng, "98")["title"], "old");
    assert_eq!(get(&eng, "99")["title"], "new");
}

#[test]
fn a_refused_update_reports_the_first_error_and_writes_nothing() {
    let (_dir, eng, mut patches) = batch("refused");
    patches[5] = json!({"id": 95, "title": {"bad": true}});
    patches[90] = json!({"id": 10, "title": {"bad": true}});
    let expected = update(&eng, &json!(&patches[..6])).unwrap_err();
    assert!(expected.contains("document 6"), "{expected}");
    assert_eq!(update(&eng, &Value::Array(patches)).unwrap_err(), expected);
    for id in 1..=100 {
        assert_eq!(eng.get_doc(id).unwrap().unwrap().title, "old");
    }
}

#[test]
fn update_works_on_plain_indexes() {
    let dir = temp_dir("plain_update");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    upsert(&eng, &json!({"id": 1, "title": "Leave", "body": "long"})).unwrap();
    update(&eng, &json!({"id": 1, "body": "short"})).unwrap();
    assert_eq!(get(&eng, "1"), json!({"id": 1, "title": "Leave", "body": "short"}));
}

#[test]
fn sync_deletes_only_what_is_missing_and_skips_unchanged() {
    let dir = temp_dir("sync");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let doc = |id: u64, tenant_id: u32, title: &str| DocInput {
        id,
        tenant_id,
        title: title.into(),
        ..DocInput::default()
    };
    eng.upsert((1..=6).map(|i| doc(i, (i % 2) as u32, "old")).collect()).unwrap();
    eng.flush_l0(1).unwrap();

    let t = eng.sync_begin(FilterSpec::default()).unwrap();
    eng.sync_put(&t, vec![doc(1, 1, "old"), doc(2, 0, "new")]).unwrap();
    // A write by someone else during the sync survives it.
    eng.upsert(vec![doc(100, 0, "other writer")]).unwrap();
    eng.sync_put(&t, vec![doc(3, 1, "old"), doc(3, 1, "newer")]).unwrap();
    let r = eng.sync_commit(&t, false).unwrap();
    assert_eq!((r.written, r.unchanged, r.deleted), (2, 1, 3));
    assert_eq!(eng.get_doc(3).unwrap().unwrap().title, "newer");
    assert!(eng.get_doc(4).unwrap().is_none() && eng.get_doc(100).unwrap().is_some());

    // Scoped sync leaves the other tenant alone and rejects documents outside the scope.
    let scope = {
        let mut s = FilterSpec::default();
        s.tenant_id = Some(1);
        s
    };
    let t = eng.sync_begin(scope).unwrap();
    assert!(eng.sync_put(&t, vec![doc(9, 0, "x")]).is_err());
    eng.sync_put(&t, vec![doc(1, 1, "old")]).unwrap();
    assert_eq!(eng.sync_commit(&t, false).unwrap().deleted, 1);
    assert!(eng.get_doc(3).unwrap().is_none() && eng.get_doc(2).unwrap().is_some());

    // An empty sync is refused, stays open, and can be allowed explicitly.
    let t = eng.sync_begin(FilterSpec::default()).unwrap();
    assert!(eng.sync_commit(&t, false).unwrap_err().to_string().contains("allow_empty"));
    assert_eq!(eng.sync_commit(&t, true).unwrap().deleted, 3);

    // Aborted and replaced syncs delete nothing.
    eng.upsert(vec![doc(1, 1, "a")]).unwrap();
    let old = eng.sync_begin(FilterSpec::default()).unwrap();
    let new = eng.sync_begin(FilterSpec::default()).unwrap();
    assert!(eng.sync_put(&old, vec![doc(5, 1, "z")]).is_err());
    eng.sync_abort(&new).unwrap();
    assert!(eng.sync_commit(&new, true).is_err());
    assert!(eng.get_doc(1).unwrap().is_some());
}

#[test]
fn large_upserts_build_segments_and_stay_bounded() {
    let dir = temp_dir("bulk");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    for b in 0..20u64 {
        let docs = (0..4_096u64)
            .map(|i| DocInput {
                id: b * 4_096 + i,
                title: format!("doc {i}"),
                body: format!("batch {b}"),
                ..DocInput::default()
            })
            .collect();
        eng.upsert(docs).unwrap();
    }
    eng.wait_for_maintenance();
    assert_eq!(eng.meta().doc_count, 81_920);
    assert!(eng.segment_count() < 12, "{} segments", eng.segment_count());
    assert_eq!(eng.l0_len(), 0);
}

#[test]
fn errors_name_the_document_and_the_likely_field() {
    let dir = temp_dir("errors");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let e =
        upsert(&eng, &json!([{"id": 4, "title": "ok"}, {"id": 5, "titel": "bad"}])).unwrap_err();
    assert_eq!(e, "document 2 (id 5): unknown field `titel`; did you mean `title`?");
    assert!(eng.get_doc(4).unwrap().is_none(), "a rejected batch writes nothing");
    let e = eng.mapper().parse_docs(b"{\"id\":1}\n{\"id\":-2}\n").unwrap_err();
    assert!(e.starts_with("line 2 (id -2): `id` must be"), "{e}");
    let e = upsert(&eng, &json!({"id": UUID})).unwrap_err();
    assert!(
        e.contains(r#"write "id": "text_id", "title": "title", "body": "text" in `fields`"#),
        "{e}"
    );
    let e = upsert(&eng, &json!({"id": 1, "price": 3})).unwrap_err();
    assert!(e.contains("`fields` of the index has id, title, body. Add it there"), "{e}");
    let e = upsert(&eng, &json!({"id": 1, "tenant_id": 3})).unwrap_err();
    assert!(e.contains("unknown field `tenant_id`"), "{e}");
    // Database drivers return integers as strings.
    upsert(&eng, &json!({"id": "12"})).unwrap();
    assert!(eng.get_doc(12).unwrap().is_some());
}

#[test]
fn filters_have_the_names_of_the_fields_and_refuse_to_widen() {
    let dir = temp_dir("filters");
    let eng = TalonEngine::open_or_create(&dir.0, products()).unwrap();
    for (id, acct, state, year) in [
        ("a", 1, "active", "2024-01-01"),
        ("b", 1, "sold", "2025-01-01"),
        ("c", 2, "active", "2026-01-01"),
    ] {
        upsert(&eng, &json!({"sku_id": id, "name": "mug", "account_id": acct, "state": state, "created_at": year}))
            .unwrap();
    }
    let n = |f: Value| {
        search(&eng, json!({"q": "", "filter": f, "need_exact_total": true}))
            .map(|r| r["total_hits"].as_u64().unwrap())
    };
    assert_eq!(n(json!({"account_id": 1})).unwrap(), 2);
    assert_eq!(n(json!({"account_id": [1, 2], "state": "active"})).unwrap(), 2);
    assert_eq!(n(json!({"state": {"not": "sold"}})).unwrap(), 2);
    assert_eq!(n(json!({"created_at": {"min": "2025"}})).unwrap(), 2);
    assert_eq!(n(json!({"created_at": "2026"})).unwrap(), 1);
    // The engine's own names are no fields of this index.
    for (name, value) in
        [("tenant_id", json!(2)), ("tenant_ids", json!([2])), ("status", json!("x"))]
    {
        assert!(n(json!({ name: value })).unwrap_err().contains("unknown filter field"), "{name}");
    }
    assert!(n(json!({"account_id": {"not": 1}})).is_err());
    assert!(n(json!({"name": "mug"})).unwrap_err().contains("cannot filter by `name`"));
    assert!(n(json!({"acount_id": 1})).unwrap_err().contains("did you mean `account_id`"));
    assert_eq!(n(json!({"state": []})).unwrap(), 0);
}

#[test]
fn changed_and_invalid_fields_are_refused() {
    let dir = temp_dir("schema");
    drop(TalonEngine::open_or_create(&dir.0, products()).unwrap());
    let other: IndexSchema = serde_json::from_value(json!({"fields": {"name": "title"}})).unwrap();
    assert!(TalonEngine::open_or_create(&dir.0, other)
        .unwrap_err()
        .to_string()
        .contains("rebuild"));
    // The list of an index without settings is another one too, when it is written out.
    for (fields, opens) in [
        (json!({"fields": {"id": "id", "title": "title", "body": "text"}}), false),
        (json!({"fields": {"id": "id"}}), false),
        (json!({"language": "english"}), true),
        (json!({}), true),
    ] {
        let schema = serde_json::from_value(fields.clone()).unwrap();
        assert_eq!(TalonEngine::open_or_create(&dir.0, schema).is_ok(), opens, "{fields}");
    }
    drop(TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap());

    let bad = json!({"fields": {"a": "customer", "b": "customer"}});
    let e = serde_json::from_value::<IndexSchema>(bad).unwrap_err().to_string();
    assert!(e.contains("two of `customer`: `a` and `b`"), "{e}");
}

#[test]
fn an_html_field_is_searched_as_it_is_seen_and_returned_as_it_came() {
    let schema = |v: Value| serde_json::from_value::<IndexSchema>(v).unwrap();
    let dir = temp_dir("html");
    let shape = schema(json!({
        "fields": {"name": "title html", "notes": "html", "size": "text", "state": "filter"}
    }));
    let doc = json!({
        "id": 1,
        "name": "Tom &amp; Co",
        "notes": ["<p class=\"lead\">cost</p>5&period;50 <b>bo", "</b>ld</p><script>x()</script>"],
        "size": "5 < 6 &amp; <b>",
        "state": "<b>"
    });
    // Once written, once from a file.
    let eng = TalonEngine::open_or_create(&dir.0.join("a"), shape.clone()).unwrap();
    upsert(&eng, &doc).unwrap();
    let file = dir.0.join("in.jsonl");
    std::fs::write(&file, doc.to_string()).unwrap();
    let (built, _) =
        TalonEngine::build_and_open_with_schema(&file, &dir.0.join("b"), shape, 1).unwrap();
    for e in [&eng, &built] {
        let kept = e.get_doc(1).unwrap().unwrap();
        assert_eq!(kept.title, "Tom & Co");
        assert_eq!(kept.body, "cost 5.50 bo ld\n5 < 6 &amp; <b>");
        assert_eq!(get(e, "1"), doc);
        let hit = |q: &str| search(e, json!({"q": q, "highlight": true})).unwrap();
        assert_eq!(hit("lead")["total_hits"], 0);
        assert_eq!(hit("period")["total_hits"], 0);
        assert!(hit("cost")["hits"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("<mark>cost</mark> 5.50"));
    }
    // The same document again is no change, and an update reads HTML too.
    let token = eng.sync_begin(FilterSpec::default()).unwrap();
    let docs = eng.mapper().parse_docs(doc.to_string().as_bytes()).unwrap();
    assert_eq!(eng.sync_put(&token, docs).unwrap().unchanged, 1);
    eng.sync_commit(&token, false).unwrap();
    update(&eng, &json!({"id": 1, "notes": "<i>n</i>ew", "size": "<b>"})).unwrap();
    update(&eng, &json!({"id": 1, "name": "<i>n</i>ew"})).unwrap();
    let kept = eng.get_doc(1).unwrap().unwrap();
    assert_eq!((kept.title.as_str(), kept.body.as_str()), ("new", "new\n<b>"));

    let shape = |fields: Value| schema(json!({ "fields": fields }));
    let own = shape(json!({"title": "title", "body": "html"}));
    let own = TalonEngine::open_or_create(&dir.0.join("c"), own).unwrap();
    upsert(&own, &json!([{"id": 1, "title": "<b>", "body": "<b>x</b>"}])).unwrap();
    let kept = own.get_doc(1).unwrap().unwrap();
    assert_eq!((kept.title.as_str(), kept.body.as_str()), ("<b>", "x"));
    drop(own);
    let other = shape(json!({"title": "title html", "body": "text"}));
    let other = TalonEngine::open_or_create(&dir.0.join("c"), other);
    assert!(other.unwrap_err().to_string().contains("rebuild"));
}

#[test]
fn mapped_jsonl_build_matches_live_writes() {
    let dir = temp_dir("jsonl");
    let path = dir.0.join("in.jsonl");
    let mut text = String::new();
    for i in 0..5_000 {
        text.push_str(
            &json!({"sku_id": format!("p-{i}"), "name": format!("Item {i}"), "price": i})
                .to_string(),
        );
        text.push('\n');
    }
    std::fs::write(&path, &text).unwrap();
    let (eng, meta) =
        TalonEngine::build_and_open_with_schema(&path, &dir.0.join("idx"), products(), 2).unwrap();
    assert_eq!(meta.doc_count, 5_000);
    assert_eq!(get(&eng, "p-4321")["price"], 4321);
    std::fs::write(&path, "{\"sku_id\":\"x\"}\n{\"sku\":1}\n").unwrap();
    let e = TalonEngine::build_and_open_with_schema(&path, &dir.0.join("idx2"), products(), 2)
        .unwrap_err();
    assert!(e.to_string().starts_with("line 2: "), "{e}");
}

#[test]
fn a_build_with_the_usual_fields_written_out_reads_what_a_write_does() {
    let dir = temp_dir("usual_fields");
    let docs = [
        json!({"id": 1, "title": ["Red", "Mug"], "body": "camping"}),
        json!({"id": "2", "title": "Blue mug", "body": null}),
    ];
    let file = dir.0.join("in.jsonl");
    std::fs::write(&file, docs.each_ref().map(ToString::to_string).join("\n")).unwrap();
    let schema: IndexSchema =
        serde_json::from_value(json!({"fields": {"id": "id", "title": "title", "body": "text"}}))
            .unwrap();
    let (built, _) =
        TalonEngine::build_and_open_with_schema(&file, &dir.0.join("a"), schema.clone(), 2)
            .unwrap();
    let written = TalonEngine::create_empty(&dir.0.join("b"), schema).unwrap();
    written.upsert_batch_live(written.mapper().docs_from_value(docs.into()).unwrap()).unwrap();
    for q in ["mug", "red mug", "camping"] {
        let [a, b] = [&built, &written].map(|e| {
            let hits = e.search(&talonsearch_core::parser::parse_query(q, 10)).unwrap().hits;
            hits.into_iter().map(|h| h.id).collect::<Vec<_>>()
        });
        assert!(!a.is_empty(), "{q}");
        assert_eq!(a, b, "{q}");
    }
}

#[test]
fn a_mapped_build_reads_every_kind_of_line() {
    let dir = temp_dir("lines");
    let path = dir.0.join("in.jsonl");
    // Enough text to be read in several parts, with a last copy of `big` far from its first.
    let long = "é".repeat(150_000);
    let mut text = String::from("\n \t\r\n{\"sku_id\":\"crlf\",\"name\":\"Größe 茶\"}\r\n");
    text.push_str("[{\"sku_id\":\"a1\"},{\"sku_id\":\"a2\",\"price\":2}]\n[]\n\u{3000}\n");
    text.push_str("  {\"sku_id\":\"big\",\"price\":\"first\"}\n");
    for i in 0..70 {
        text.push_str(&json!({"sku_id": format!("n-{i}"), "price": long}).to_string());
        text.push_str("\n\n");
    }
    text.push_str(
        "{\"sku_id\":\"big\",\"price\":\"last\"}\n{\"sku_id\":\"end\",\"name\":\"no newline\"}",
    );
    std::fs::write(&path, &text).unwrap();
    let (eng, meta) =
        TalonEngine::build_and_open_with_schema(&path, &dir.0.join("idx"), products(), 2).unwrap();
    assert_eq!(meta.doc_count, 75);
    assert_eq!(get(&eng, "crlf")["name"], "Größe 茶");
    assert_eq!(get(&eng, "a2")["price"], 2);
    assert_eq!(get(&eng, "n-69")["price"], long);
    assert_eq!(get(&eng, "big")["price"], "last");
    assert_eq!(get(&eng, "end")["name"], "no newline");
}

/// The order on disk is decided before the documents are read, so both ways have to agree on it.
#[test]
fn a_build_from_a_file_has_the_same_files_as_one_from_documents() {
    let dir = temp_dir("same_files");
    for (at, fields) in [
        json!({"sku": "text_id", "shop": "customer", "name": "title", "kind": "text filter", "at": "date", "price": "number", "more": "keep"}),
        json!({"id": "id", "name": "title", "price": "number", "kind": "filter", "at": "date"}),
        json!({"id": "id", "shop": "customer", "name": "title", "more": "text"}),
    ]
    .into_iter()
    .enumerate()
    {
        let schema: IndexSchema = serde_json::from_value(json!({ "fields": fields })).unwrap();
        let has = |name: &str| fields.get(name).is_some();
        let mut seed = 11u64;
        let mut dice = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (seed >> 33) % n
        };
        let mut text = String::new();
        let mut list: Vec<String> = Vec::new();
        for _ in 0..3_000 {
            let id = dice(2_500);
            let mut doc = json!({ "name": format!("mug {}", dice(50)) });
            if has("sku") {
                doc["sku"] = format!("s {id}").into();
            } else {
                doc["id"] = id.into();
            }
            let kinds = [json!("b"), json!("Ä \"q\""), json!(["c", "a"]), json!(null), json!(7)];
            // Those from 1e8 on are looked at twice.
            let prices = [json!(5), json!("2.50"), json!(-1.5), json!(1.5e18), json!([3, 123_456_789.25])];
            let dates = [json!("2026-01-01"), json!(1_700_000_000), json!(1_704_067_199.999), json!("")];
            for (name, value) in [
                ("shop", json!(dice(3))),
                ("kind", kinds[dice(5) as usize].clone()),
                ("price", prices[dice(5) as usize].clone()),
                ("at", dates[dice(4) as usize].clone()),
                ("more", json!([{ "a": "},{" }, dice(9)])),
            ] {
                if has(name) && dice(6) > 0 && (name != "more" || has("sku")) {
                    doc[name] = value;
                }
            }
            list.push(doc.to_string());
            if dice(4) > 0 {
                // One document on a line, or an array of the last few.
                let line = if list.len() == 1 { list[0].clone() } else { format!("[{}]", list.join(" , ")) };
                let (before, after) = (["", " "][dice(2) as usize], ["", "\r"][dice(2) as usize]);
                text.extend([before, &line, after, "\n"]);
                list.clear();
            }
        }
        let path = dir.0.join(format!("{at}.jsonl"));
        std::fs::write(&path, &text).unwrap();
        let (from_file, meta) =
            TalonEngine::build_and_open_with_schema(&path, &dir.0.join(format!("{at}-file")), schema.clone(), 3).unwrap();
        let mapper = from_file.mapper();
        let docs: Vec<DocInput> = text.lines().flat_map(|line| mapper.parse_docs(line.as_bytes()).unwrap()).collect();
        // With the same numbers for text IDs.
        let [file, own] = ["file", "docs"].map(|way| dir.0.join(format!("{at}-{way}")));
        let from_docs = TalonEngine::create_successor(&own, schema, &file).unwrap();
        from_docs.ingest_segment_from_docs(&docs, 2).unwrap();
        assert!(meta.doc_count > 1_500 && (meta.doc_count as usize) < docs.len());
        let ids: Vec<u64> = docs.iter().map(|doc| doc.id).collect();
        assert_eq!(from_file.get_docs(&ids).unwrap(), from_docs.get_docs(&ids).unwrap());
        assert!(own.join("seg_2/docids.bin").exists());
        for file in ["docids.bin", "fields.bin", "roaring.bin", "postings.bin", "title_postings.bin"] {
            let read = |of: &str| std::fs::read(dir.0.join(format!("{at}-{of}/{file}"))).ok();
            assert!(read("file/seg_1") == read("docs/seg_2"), "{file} of {fields}");
        }
    }
}

/// While it is read, much stored text waits in files.
#[test]
fn a_build_from_a_large_file_is_the_same_with_more_threads() {
    let dir = temp_dir("large_file");
    let path = dir.0.join("in.jsonl");
    let mut seed = 5u64;
    let mut noise = || {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
        format!("{:08x}", seed >> 32)
    };
    // Independent builds assign different numbers to text IDs. Compare files with numeric IDs.
    let docs: Vec<Value> = (0..900)
        .map(|at| json!({ "sku_id": at + 1, "name": "mug", "more": (0..1_000).map(|_| noise()).collect::<String>() }))
        .collect();
    let lines: Vec<String> = docs.iter().map(Value::to_string).collect();
    let schema: IndexSchema = serde_json::from_value(
        json!({ "fields": { "sku_id": "id", "name": "title", "at": "date", "more": "keep" } }),
    )
    .unwrap();
    // An import that fails leaves such files, and another one can take its place.
    let bad = json!({ "sku_id": 901, "name": "mug", "at": "never" });
    std::fs::write(&path, format!("{}\n{bad}", lines.join("\n"))).unwrap();
    let to = dir.0.join("2");
    TalonEngine::build_and_open_with_schema(&path, &to, schema.clone(), 2).unwrap_err();
    let left = std::fs::read_dir(to.join("seg_1")).unwrap();
    let left: Vec<_> = left.map(|file| file.unwrap().file_name()).collect();
    assert!(left.iter().any(|name| name != "docstore.dict"), "{left:?}");
    assert_eq!(talonsearch_core::foreign_file(&to, true).unwrap(), None);
    std::fs::write(&path, lines.join("\n")).unwrap();
    let files = |threads: usize| {
        let to = dir.0.join(threads.to_string());
        let (index, _) =
            TalonEngine::build_and_open_with_schema(&path, &to, schema.clone(), threads).unwrap();
        for at in [0, 450, 899] {
            let inner = index.get_doc(at as u64 + 1).unwrap().unwrap();
            let doc = Mapped { mapper: Arc::clone(index.mapper()), inner };
            assert_eq!(serde_json::to_value(doc).unwrap()["more"], docs[at]["more"]);
        }
        let read = |entry: std::io::Result<std::fs::DirEntry>| {
            let path = entry.unwrap().path();
            (path.file_name().unwrap().to_owned(), std::fs::read(path).unwrap())
        };
        std::fs::read_dir(to.join("seg_1")).unwrap().map(read).collect::<BTreeMap<_, _>>()
    };
    let one = files(1);
    assert!(one[OsStr::new("docstore.bin")].len() > 3 << 20);
    let of_docstore = one.keys().filter(|name| name.to_string_lossy().starts_with("docstore."));
    assert_eq!(of_docstore.count(), 3);
    assert!(one == files(2), "the files differ");
}

#[test]
fn a_mapped_build_names_the_bad_line() {
    let dir = temp_dir("bad_lines");
    let path = dir.0.join("in.jsonl");
    let fails = |text: &[u8]| {
        std::fs::write(&path, text).unwrap();
        TalonEngine::build_and_open_with_schema(&path, &dir.0.join("idx"), products(), 2)
            .unwrap_err()
            .to_string()
    };
    for (bad, message) in [
        ("{\"sku_id\":\r", "invalid JSON document: EOF while parsing a value at line 1 column 10"),
        ("{\"sku_id\":\"b\"} x", "invalid JSON document: trailing characters at line 1 column 16"),
        ("7", "document: expected an object, got a number"),
        ("{\"name\":\"x\"}", "document: missing required field `sku_id`"),
        (
            "{\"sku_id\":\"b\",\"nme\":1}",
            "document (id \"b\"): unknown field `nme`; did you mean `name`?",
        ),
        (
            "[{\"sku_id\":\"b\"},{\"sku_id\":\"c\",\"name\":{}}]",
            "document 2 (id \"c\"): `name` must be text, not an object",
        ),
        ("[{\"sku_id\":\"b\"},3]", "document 2: expected an object, got a number"),
        ("[[{\"sku_id\":\"b\"}]]", "document 1: expected an object, got an array"),
        (
            "[{\"sku_id\":\"b\"},[{\"sku_id\":\"c\"}]]",
            "document 2: expected an object, got an array",
        ),
    ] {
        let text = format!("\r\n{{\"sku_id\":\"a\"}}\n\n{bad}\n{{\"sku_id\":\"z\"}}\n");
        assert_eq!(fails(text.as_bytes()), format!("line 4: {message}"));
    }
    let why = fails(b"{\"sku_id\":\"a\"}\n{\"sku_id\":\"\xff\"}\n");
    assert!(why.starts_with("line 2: invalid utf-8 sequence"), "{why}");
    // Also when a later line replaces it.
    for (bad, message) in [
        (
            "{\"sku_id\":\"a\",\"name\":{}}",
            "document (id \"a\"): `name` must be text, not an object",
        ),
        (
            "{\"sku_id\":\"a\",\"price\":1,\"price\":2}",
            "invalid JSON document: duplicate field `price`",
        ),
        ("{\"sku_id\":\"a\",\"created_at\":\"soon\"}", "document (id \"a\"): `created_at` must be"),
        ("{\"sku_id\":\"a\",\"nme\":1}", "document (id \"a\"): unknown field `nme`"),
        ("[[{\"sku_id\":\"a\"}]]", "document 1: expected an object, got an array"),
    ] {
        let why = fails(format!("{{\"sku_id\":\"z\"}}\n{bad}\n{{\"sku_id\":\"a\"}}\n").as_bytes());
        assert!(why.starts_with(&format!("line 2: {message}")), "{why}");
    }
    // The first of several, whichever thread sees it first.
    let mut text = "{\"sku_id\":\"a\"}\n".repeat(20_000);
    text.push_str(&"{\"sku_id\":}\n".repeat(20_000));
    assert!(fails(text.as_bytes()).starts_with("line 20001: "));
}

fn doc(id: u64, tenant_id: u32, title: &str) -> DocInput {
    DocInput { id, tenant_id, title: title.into(), ..DocInput::default() }
}

#[test]
fn a_sync_never_overwrites_someone_elses_newer_write() {
    let dir = temp_dir("touched");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert(vec![doc(1, 1, "v1"), doc(2, 1, "v1"), doc(3, 1, "v1")]).unwrap();
    for held in [false, true] {
        let begin = |e: &TalonEngine, scope| {
            if held {
                e.sync_begin_held(scope)
            } else {
                e.sync_begin(scope)
            }
        };
        let t = begin(&eng, FilterSpec::default()).unwrap();
        eng.upsert(vec![doc(1, 1, "newer")]).unwrap();
        eng.delete_batch_live(&[2]).unwrap();
        eng.sync_put(&t, vec![doc(1, 1, "stale"), doc(2, 1, "stale"), doc(3, 1, "v2")]).unwrap();
        eng.upsert(vec![doc(3, 1, "newest")]).unwrap();
        eng.sync_commit(&t, false).unwrap();
        assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "newer");
        assert!(eng.get_doc(2).unwrap().is_none());
        assert_eq!(eng.get_doc(3).unwrap().unwrap().title, "newest");
    }
}

#[test]
fn a_sync_leaves_documents_that_were_read_later_and_found_unchanged() {
    let dir = temp_dir("newer");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert(vec![doc(1, 1, "now"), doc(2, 1, "now"), doc(3, 1, "old")]).unwrap();
    let t = eng.sync_begin_held(FilterSpec::default()).unwrap();
    // It reads 1 while that is another text, 2 while that is away, and 4 before it is deleted.
    eng.sync_put(&t, vec![doc(1, 1, "between"), doc(3, 1, "new"), doc(4, 1, "gone")]).unwrap();
    eng.newer_than_sync([1, 2, 4]);
    eng.sync_commit(&t, false).unwrap();
    let title = |id| eng.get_doc(id).unwrap().map(|d| d.title);
    assert_eq!(title(1).as_deref(), Some("now"));
    assert_eq!(title(2).as_deref(), Some("now"));
    assert_eq!(title(3).as_deref(), Some("new"));
    assert_eq!(title(4), None);
}

#[test]
fn a_held_sync_changes_nothing_until_commit() {
    let dir = temp_dir("held");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert(vec![doc(1, 1, "old"), doc(2, 1, "old")]).unwrap();
    let t = eng.sync_begin_held(FilterSpec::default()).unwrap();
    eng.sync_put(&t, vec![doc(1, 1, "new"), doc(3, 1, "new")]).unwrap();
    assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "old");
    eng.sync_abort(&t).unwrap();
    assert!(eng.get_doc(3).unwrap().is_none());

    let t = eng.sync_begin_held(FilterSpec::default()).unwrap();
    eng.sync_put(&t, vec![doc(1, 1, "new"), doc(3, 1, "new")]).unwrap();
    let r = eng.sync_commit(&t, false).unwrap();
    assert_eq!((r.written, r.deleted), (2, 1));
    assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "new");
    assert!(eng.get_doc(2).unwrap().is_none() && eng.get_doc(3).unwrap().is_some());
}

/// The files below a folder with what is in them, without those that name a time or a process.
fn files(dir: &std::path::Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path.file_name().is_none_or(|n| n != "writer.lock") {
                let bytes = std::fs::read(&path).unwrap();
                found.insert(path.strip_prefix(dir).unwrap().to_path_buf(), bytes);
            }
        }
    }
    found
}

#[test]
fn the_same_documents_make_the_same_files() {
    let write = |name: &str| {
        let dir = temp_dir(name);
        let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
        let docs = |ids: std::ops::Range<u64>, word: &str| -> Vec<DocInput> {
            let title = |id: u64| format!("{word}{} running {word} number{}", id % 7, id * 31 % 97);
            ids.map(|id| doc(id, id as u32 % 3, &title(id))).collect()
        };
        eng.upsert(docs(0..200, "first")).unwrap();
        eng.flush_l0(2).unwrap();
        let t = eng.sync_begin_held(FilterSpec::default()).unwrap();
        eng.sync_put(&t, docs(50..300, "second")).unwrap();
        eng.sync_commit(&t, false).unwrap();
        let log = std::fs::read(dir.0.join("l0.wal")).unwrap();
        eng.flush_l0(2).unwrap();
        let apart = files(&dir.0);
        eng.compact(2).unwrap();
        (log, apart, files(&dir.0))
    };
    let (one, other) = (write("same_files_one"), write("same_files_other"));
    assert!(one.0 == other.0, "the logs differ");
    for (one, other) in [(one.1, other.1), (one.2, other.2)] {
        assert!(one.keys().eq(other.keys()));
        let differ: Vec<_> = one.iter().filter(|(path, bytes)| other[*path] != **bytes).collect();
        let differ: Vec<_> = differ.into_iter().map(|(path, _)| path).collect();
        assert!(differ.is_empty(), "{differ:?}");
    }
}

#[test]
fn a_scoped_sync_cannot_take_another_tenants_document() {
    let dir = temp_dir("takeover");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert(vec![doc(3, 8, "theirs")]).unwrap();
    let t = eng
        .sync_begin({
            let mut s = FilterSpec::default();
            s.tenant_id = Some(7);
            s
        })
        .unwrap();
    let e = eng.sync_put(&t, vec![doc(4, 7, "mine"), doc(3, 7, "mine")]).unwrap_err();
    assert!(e.to_string().contains("outside this sync's scope"), "{e}");
    assert_eq!(eng.get_doc(3).unwrap().unwrap().title, "theirs");
    assert!(eng.get_doc(4).unwrap().is_none(), "a refused batch writes nothing");
}

#[test]
fn a_held_sync_keeps_only_the_last_copy_of_a_repeated_id() {
    let dir = temp_dir("repeat");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert(vec![doc(1, 1, "original"), doc(2, 1, "x")]).unwrap();
    let t = eng.sync_begin_held(FilterSpec::default()).unwrap();
    eng.sync_put(&t, vec![doc(1, 1, "changed"), doc(2, 1, "y")]).unwrap();
    eng.sync_put(&t, vec![doc(1, 1, "original"), doc(2, 1, "z")]).unwrap();
    let r = eng.sync_commit(&t, false).unwrap();
    assert_eq!(r.written, 1);
    assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "original");
    assert_eq!(eng.get_doc(2).unwrap().unwrap().title, "z");
}

#[test]
fn a_blank_customer_is_refused_instead_of_meaning_customer_zero() {
    let m = talonsearch_core::DocMapper::new(&products());
    for blank in [json!(null), json!(""), json!(" "), json!([null]), json!([1, ""])] {
        let e = m.read_filter(json!({ "account_id": blank })).unwrap_err();
        assert!(e.contains("filter `account_id` has no value"), "{blank}: {e}");
    }
    assert!(m.read_filter(json!({"state": null})).is_err());
    assert_eq!(m.read_filter(json!({"account_id": []})).unwrap().tenant_ids, Some(vec![]));
    let refused = |name: &str| m.refuse_unset_filters(&[name.to_owned()]).err();
    assert!(refused("account_id").unwrap().contains("has no value"));
    assert!(refused("acount_id").unwrap().contains("did you mean `account_id`"));
    assert_eq!(refused("state"), None);
}

/// Its documents would be others when they are read again from what they give back.
#[test]
fn an_id_is_searched_as_it_comes_back() {
    let dir = temp_dir("id_text");
    for (i, (word, sent, wanted)) in [
        ("id", "7.0", "7"),
        ("id", r#""7""#, "7"),
        ("id", "7", "7"),
        ("text_id", r#""7.0""#, "7.0"),
    ]
    .into_iter()
    .enumerate()
    {
        let schema = json!({ "fields": { "id": format!("{word} code") } });
        let eng = TalonEngine::create_empty(
            &dir.0.join(format!("{word}_{i}")),
            serde_json::from_value(schema).unwrap(),
        )
        .unwrap();
        let docs = eng.mapper().parse_docs(format!(r#"[{{"id":{sent}}}]"#).as_bytes()).unwrap();
        assert_eq!(docs[0].code, wanted, "{word} {sent}");
        eng.upsert(docs.clone()).unwrap();
        assert_eq!(eng.get_doc(docs[0].id).unwrap().unwrap(), docs[0]);
    }
}

#[test]
fn an_index_with_settings_of_an_older_version_does_not_open() {
    let dir = temp_dir("older");
    drop(TalonEngine::open_or_create(&dir.0, products()).unwrap());
    let p = dir.0.join("schema.json");
    let mut on_disk: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    on_disk["stored"] = json!(["price"]);
    std::fs::write(&p, on_disk.to_string()).unwrap();
    let e = TalonEngine::open(&dir.0).err().unwrap();
    assert!(e.to_string().contains("unknown setting `stored`"), "{e}");
}

#[test]
fn only_the_engines_own_files_count_as_index_files() {
    let dir = temp_dir("own_files");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    for title in ["a", "b"] {
        eng.upsert((0..5_000).map(|i| doc(i, 1, title)).collect()).unwrap();
    }
    let names: Vec<String> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(names.iter().any(|n| n.starts_with("tomb_")), "{names:?}");
    for n in &names {
        assert!(talonsearch_core::is_index_file(n), "{n}");
    }
    for n in ["manifest.json.tmp", "schema.json.tmp", "l0.wal.tmp", "l0.wal.locked.tmp"] {
        assert!(talonsearch_core::is_index_file(n), "{n}");
    }
    for n in ["seg_backup", "seg_", "notes.tmp", "seg_1.tmp", "tomb_1_x.roar", "letters.txt"] {
        assert!(!talonsearch_core::is_index_file(n), "{n}");
    }
}

const STEMS: [&str; 9] =
    ["oven", "over", "cover", "clover", "rover", "novel", "queen", "mcqueen", "leave"];

/// Six segments of docs made of a few words, with some docs deleted.
fn wordy_engine(dir: &TempDir) -> TalonEngine {
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let mut seed = 7u64;
    let mut pick = |n: usize| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) as usize % n
    };
    for part in 0..6u64 {
        let docs = (0..4_200u64).map(|i| {
            let mut words = |n: usize| -> String {
                (0..n).map(|_| STEMS[pick(STEMS.len())]).collect::<Vec<_>>().join(" ")
            };
            let (title, body) = (words(2), words(6));
            let id = (part * 4_200 + i) * 7_919 % 1_000_003;
            let status = if i % 3 == 0 { "active" } else { "draft" };
            let year = 2020 + (i % 5) as u32;
            DocInput { id, title, body, year, status: status.into(), ..DocInput::default() }
        });
        eng.upsert(docs.collect()).unwrap();
    }
    assert!(eng.segment_count() >= 4, "the parallel path needs several segments");
    eng.delete_batch_live(&(0..300).map(|i| i * 7_919 % 1_000_003).collect::<Vec<_>>()).unwrap();
    eng
}

/// Every shortcut must return what a full scan returns. `need_exact_total` scans every match, so
/// comparing with and without it checks skipping, and repeats catch a race between segments.
#[test]
fn skipping_never_changes_the_results() {
    use talonsearch_core::{parser::parse_query, SortBy};
    let dir = temp_dir("skipping");
    let eng = wordy_engine(&dir);
    let queries = [
        "*ov*",
        "*ueen*",
        "@(title,code) *ov*",
        "@title rover",
        "@body queen",
        "@title *ee*",
        "@(title,code) leave",
        "ov*",
        "queen -rover",
        "queen | clover | novel",
        "queen AND leave",
    ];
    for q in queries {
        for status in [None, Some("active")] {
            for sort_by in [SortBy::Relevance, SortBy::IdAsc, SortBy::IdDesc, SortBy::YearDesc] {
                let run = |exact: bool| {
                    let mut req = parse_query(q, 25);
                    req.need_exact_total = exact;
                    req.sort_by = sort_by;
                    req.enable_proximity_boost = false;
                    req.filter.status = status.map(str::to_owned);
                    let hits = eng.search(&req).unwrap().hits;
                    hits.into_iter().map(|h| (h.id, h.score.to_bits())).collect::<Vec<_>>()
                };
                let want = run(true);
                for _ in 0..20 {
                    assert_eq!(run(false), want, "{q} {status:?} {sort_by:?}");
                }
            }
        }
    }
}

/// Scores of many words together must equal the sum of what each word scores alone, and an AND of
/// substrings must match the docs that each substring matches.
#[test]
fn many_words_score_as_the_sum_of_each() {
    use std::collections::BTreeMap;
    use talonsearch_core::parser::parse_query;
    let dir = temp_dir("windows");
    let eng = wordy_engine(&dir);
    for status in [None, Some("active")] {
        let run = |q: &str| {
            let mut req = parse_query(q, 1);
            req.limit = 100_000;
            req.need_exact_total = true;
            req.enable_proximity_boost = false;
            req.filter.status = status.map(str::to_owned);
            let found = eng.search_unclamped(&req).unwrap();
            assert_eq!(found.total_hits as usize, found.hits.len(), "{q}");
            found.hits.into_iter().map(|h| (h.id, h.score)).collect::<BTreeMap<_, _>>()
        };
        for field in ["", "@title ", "@body ", "@(title,code) "] {
            let mut want: BTreeMap<u64, f32> = BTreeMap::new();
            for (n, word) in STEMS.iter().enumerate() {
                for (id, score) in run(&format!("{field}{word}")) {
                    *want.entry(id).or_default() += score;
                }
                let got = run(&format!("{field}{}", STEMS[..=n].join(" | ")));
                assert!(got.keys().eq(want.keys()), "{field}{n} {status:?}");
                for (id, score) in &got {
                    assert!((score - want[id]).abs() < 1e-3, "{field}{n} {id}: {score}");
                }
            }
            let (a, b) = (run(&format!("{field}*over*")), run(&format!("{field}*ueen*")));
            let both = run(&format!("{field}*over* AND *ueen*"));
            assert!(both.keys().eq(a.keys().filter(|id| b.contains_key(id))), "{field} {status:?}");
            assert!(!both.is_empty() && both.len() < a.len());
        }
    }
}

/// Docs whose words sit side by side must come first, even behind hundreds that score higher before
/// the bonus for that is added, and asking for a count, facets or weights must not change it.
#[test]
fn close_words_win_behind_many_better_plain_scores() {
    use talonsearch_core::{doc::FieldWeights, parser::parse_query};
    let dir = temp_dir("closeness");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let gap = "lorem ipsum dolor amet ".repeat(8);
    let docs = (1..=6_000u64).map(|id| {
        let (title, body) = match id {
            1..=500 => ("apple", format!("apple {gap} pear {gap} plum")),
            501..=520 => ("fruit", format!("apple pear plum {gap} {gap}")),
            _ => ("other", gap.clone()),
        };
        DocInput { id, title: title.into(), body, ..DocInput::default() }
    });
    eng.upsert(docs.collect()).unwrap();
    let weights = FieldWeights { title: 2.0, code: 1.0, body: 1.0, heading: 1.5 };
    for q in [
        "apple | pear",
        "apple AND pear",
        "apple | pear | plum",
        "apple AND pear AND plum",
        "@body apple | pear",
    ] {
        for field_weights in [None, Some(weights)] {
            for (exact, facets) in [(false, false), (true, false), (false, true)] {
                let mut req = parse_query(q, 20);
                req.need_exact_total = exact;
                req.need_facets = facets;
                req.field_weights = field_weights;
                let found = eng.search(&req).unwrap();
                let mut ids: Vec<u64> = found.hits.iter().map(|h| h.id).collect();
                ids.sort_unstable();
                let what = format!("{q} weights:{} {exact} {facets}", field_weights.is_some());
                assert_eq!(ids, (501..=520).collect::<Vec<_>>(), "{what}");
                assert!(!(exact || facets) || found.total_hits == 520, "{what}");
            }
        }
    }
}

/// Runs `q` on every segment layout of the same docs. Whatever the layout, and whether or not a
/// count or facets are wanted, the page must be `want`.
fn assert_page(
    layouts: &[&[&[DocInput]]],
    q: &str,
    limit: usize,
    tenant: Option<u32>,
    want: &[u64],
) {
    use talonsearch_core::parser::parse_query;
    for (l, layout) in layouts.iter().enumerate() {
        let dir = TempDir::of("ingest", &format!("layout_{:?}", std::thread::current().id()), true);
        let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
        for docs in *layout {
            eng.upsert(docs.to_vec()).unwrap();
            eng.flush_l0(2).unwrap();
        }
        for (exact, facets) in [(false, false), (true, false), (false, true)] {
            let mut req = parse_query(q, limit);
            req.need_exact_total = exact;
            req.need_facets = facets;
            req.filter.tenant_id = tenant;
            let found = eng.search(&req).unwrap();
            let ids: Vec<u64> = found.hits.iter().map(|h| h.id).collect();
            assert_eq!(ids, want, "{q} layout {l} exact {exact} facets {facets}");
            assert!(found.total_hits >= ids.len() as u64, "{q}: {} hits", found.total_hits);
        }
    }
}

fn row(id: u64, tenant_id: u32, title: &str, code: &str, body: &str) -> DocInput {
    let (title, code, body) = (title.into(), code.into(), body.into());
    DocInput { id, tenant_id, title, code, body, ..DocInput::default() }
}

#[test]
fn a_full_page_of_close_words_counts_itself() {
    let docs: Vec<DocInput> = (1..=5_000)
        .map(|i| row(i, 1, if i <= 20 { "apple pear plum" } else { "other" }, "", "filler"))
        .collect();
    assert_page(&[&[&docs]], "apple | pear | plum", 20, None, &(1..=20).collect::<Vec<_>>());
}

/// The first segment sets a high bar with close words in a body. In the second, the filter jumps
/// over a block of body matches into one with a better match in a code.
#[test]
fn a_block_without_code_matches_does_not_hide_one_with_them() {
    let strong = vec![row(1, 2, "x", "", "apple pear apple pear apple pear")];
    let mut docs: Vec<DocInput> =
        (11..=138).map(|i| row(i, 1, "x", "", "apple and one pear")).collect();
    docs.push(row(201, 2, "x", "", "apple one pear"));
    docs.push(row(202, 2, "x", "apple pear", "y"));
    for q in ["apple AND pear", "apple | pear"] {
        assert_page(&[&[&strong, &docs], &[&docs, &strong]], q, 1, Some(2), &[202]);
    }
}

#[test]
fn equal_scores_rank_the_same_in_any_segment_layout() {
    for q in ["apple", "apple AND pear", "apple | pear | plum", "apple AND pear AND plum"] {
        let (a, b) = (row(1, 2, "apple pear plum", "", "x"), row(2, 1, "apple pear plum", "", "x"));
        let (one, two) = (vec![a.clone()], vec![b.clone()]);
        assert_page(&[&[&one, &two], &[&two, &one], &[&[a, b]]], q, 1, None, &[2]);
    }
}

#[test]
fn a_word_that_a_segment_lacks_earns_no_bonus_there() {
    let gap = "lorem ipsum dolor amet ".repeat(8);
    let mut docs: Vec<DocInput> = (1..=100)
        .map(|i| row(i, 1, "apple", "", &format!("apple {gap} pear {gap} plum")))
        .collect();
    let close = format!("apple pear plum {gap} {gap}");
    docs.extend((501..=520).map(|i| row(i, 1, "fruit", "", &close)));
    docs.extend((1_001..=4_000).map(|i| row(i, 1, "other", "", &gap)));
    let mut with_kiwi = docs.clone();
    with_kiwi.push(row(9_999, 1, "other", "", "nothing"));
    let want: Vec<u64> = (1..=20).collect();
    assert_page(&[&[&docs], &[&with_kiwi]], "apple | pear | plum | kiwi", 20, None, &want);
}

#[test]
fn scores_do_not_depend_on_which_word_is_rarest_in_a_segment() {
    use talonsearch_core::parser::parse_query;
    let dir = temp_dir("order");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let mut id = 0;
    for counts in [[3, 5, 4], [5, 4, 6]] {
        let mut docs = Vec::new();
        for (word, n) in ["apple", "pear", "plum"].iter().zip(counts) {
            for _ in 1..n {
                id += 1;
                docs.push(row(id, 1, "x", "", &format!("{word} one two")));
            }
        }
        id += 1;
        docs.push(row(id, 1, "x", "", "apple pear plum"));
        // 12,000 docs in all, for which the three contributions add up differently by order.
        let first = 100_000 * id;
        docs.extend((docs.len()..6_000).map(|i| row(first + i as u64, 1, "x", "", "a b c")));
        eng.upsert(docs).unwrap();
        eng.flush_l0(2).unwrap();
    }
    for q in ["apple | pear | plum", "apple AND pear AND plum", "@body apple | pear | plum"] {
        for bonus in [true, false] {
            let mut req = parse_query(q, 2);
            req.enable_proximity_boost = bonus;
            let hits = eng.search(&req).unwrap().hits;
            assert_eq!(hits[0].score.to_bits(), hits[1].score.to_bits(), "{q} {bonus}");
            assert!(hits[0].id < hits[1].id, "{q} {bonus}");
        }
    }
}

/// Random small corpora, queries, filters and layouts: each short page must be the top of the whole
/// list, down to the last bit of the scores, with and without a count, facets and weights.
#[test]
fn random_pages_are_the_top_of_the_whole_list() {
    use talonsearch_core::{doc::FieldWeights, doc::SearchRequest, parser::parse_query};
    let words = ["apple", "pear", "plum", "kiwi", "fig", "x", "y", "z"];
    let seed = std::cell::Cell::new(0u64);
    let pick = |n: usize| {
        let next = seed.get().wrapping_mul(6_364_136_223_846_793_005);
        seed.set(next.wrapping_add(1_442_695_040_888_963_407));
        (seed.get() >> 33) as usize % n
    };
    for round in 0..12 {
        seed.set(round as u64);
        let dir = temp_dir("random");
        let synonyms = if round % 2 == 0 {
            vec![vec!["apple".to_owned(), "plum".to_owned()], vec!["fig".into(), "x".into()]]
        } else {
            Vec::new()
        };
        let schema = IndexSchema { synonyms: synonyms.into(), ..IndexSchema::default() };
        let eng = TalonEngine::open_or_create(&dir.0, schema).unwrap();
        let parts = round % 4;
        for part in 0..=parts {
            let docs = (0..700).map(|i| {
                let text = |most: usize, rare: usize| -> String {
                    let n = if pick(rare) == 0 { 1 + pick(most) } else { 0 };
                    (0..n).map(|_| words[pick(words.len())]).collect::<Vec<_>>().join(" ")
                };
                // Whole tenants without titles or codes give blocks that differ in their fields.
                let (title, code, body) = match i / 175 {
                    0 => (String::new(), String::new(), text(6, 1)),
                    1 => (String::new(), text(4, 1), text(6, 2)),
                    2 => (text(4, 1), text(3, 3), text(6, 2)),
                    _ => (text(3, 9), text(3, 5), text(8, 1)),
                };
                let id = (part * 700 + i) as u64 + 1;
                DocInput { tenant_id: (i / 175) as u32, ..row(id, 0, &title, &code, &body) }
            });
            let docs: Vec<DocInput> = docs.collect();
            if part < parts || round % 3 == 0 {
                eng.upsert(docs).unwrap();
                eng.flush_l0(2).unwrap();
            } else {
                docs.chunks(50).for_each(|few| {
                    eng.upsert(few.to_vec()).unwrap();
                });
                assert!(eng.l0_len() > 0, "some docs must still be live");
            }
        }
        let mut before = Vec::new();
        for _ in 0..150 {
            let n = 2 + pick(3);
            let joiner = [" | ", " AND "][pick(2)];
            let field = ["", "", "@(title,code) ", "@body ", "@title "][pick(5)];
            let chosen: Vec<&str> = (0..n).map(|_| words[pick(words.len())]).collect();
            let part = |w: &str| if w.len() > 1 { format!("*{}*", &w[1..3]) } else { "*p*".into() };
            let q = match pick(14) {
                0 => format!("\"{} {}\"", chosen[0], chosen[1]),
                1 => format!("{field}{} AND {}", part(chosen[0]), part(chosen[1])),
                2 => format!("{field}{}", part(chosen[0])),
                3 => format!("\"{}\"~{}", chosen.join(" "), pick(4)),
                4 => format!("\"{}\"", chosen.join(" ")),
                5 => format!("{field}{}*", &chosen[0][..1]),
                6 => format!("{}~{}", ["appel", "plun", "kivi", "paer"][pick(4)], 1 + pick(2)),
                _ => format!("{field}{}", chosen.join(joiner)),
            };
            let mut req = parse_query(&q, 1);
            req.filter.tenant_id = [None, Some(pick(4) as u32)][pick(2)];
            req.enable_proximity_boost = pick(5) != 0;
            req.field_weights = [
                None,
                None,
                None,
                Some((2.0, 3.0, 1.0)),
                Some((1.0, 1e-7, 1e-14)),
                Some((2e38, 1.0, 0.0)),
            ][pick(6)]
            .map(|(title, code, body)| FieldWeights { title, code, body, heading: 1.0 });
            let run = |req: &mut SearchRequest, limit: usize, exact: bool, facets: bool| {
                (req.limit, req.need_exact_total, req.need_facets) = (limit, exact, facets);
                let found = eng.search_unclamped(req).unwrap();
                let hits = found.hits.iter().map(|h| (h.id, h.score.to_bits())).collect::<Vec<_>>();
                (hits, found.total_hits as usize)
            };
            let (all, total) = run(&mut req, 100_000, true, false);
            assert_eq!(all.len(), total, "{q}");
            for limit in [1, 3, 20] {
                for (exact, facets) in [(false, false), (true, false), (false, true)] {
                    let (page, count) = run(&mut req, limit, exact, facets);
                    let what = format!("round {round} {q} limit {limit} {exact} {facets}");
                    assert_eq!(page, all[..limit.min(total)], "{what}");
                    assert!(count >= page.len() && count <= total, "{what}: {count} of {total}");
                    assert!(!(exact || facets) || count == total, "{what}: {count} of {total}");
                }
            }
            before.push((q, req, all));
        }
        eng.flush_l0(2).unwrap();
        for (q, mut req, all) in before {
            (req.limit, req.need_exact_total, req.need_facets) = (100_000, true, false);
            // Scores move a little, since each segment has its own average length, but not the docs.
            let ids = |hits: Vec<u64>| hits.into_iter().collect::<std::collections::BTreeSet<_>>();
            let after =
                ids(eng.search_unclamped(&req).unwrap().hits.iter().map(|h| h.id).collect());
            assert_eq!(after, ids(all.iter().map(|h| h.0).collect()), "round {round} {q} written");
        }
    }
}

/// A bound that adds the words up in another order can round to just under the score it covers.
#[test]
fn rounding_does_not_hide_a_better_doc() {
    use talonsearch_core::parser::parse_query;
    let dir = temp_dir("rounding");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let docs = (1..=5_008).map(|id| {
        let body = match id {
            1..=128 => "apple apple pear plum",
            129 => "apple pear pear plum",
            130 => "plum filler filler filler",
            _ => "one two three four",
        };
        row(id, 0, "", "", body)
    });
    eng.upsert(docs.collect()).unwrap();
    eng.flush_l0(2).unwrap();
    for q in ["apple AND plum AND pear", "@body apple AND plum AND pear"] {
        for exact in [true, false] {
            let mut req = parse_query(q, 1);
            req.enable_proximity_boost = false;
            req.need_exact_total = exact;
            assert_eq!(eng.search(&req).unwrap().hits[0].id, 129, "{q} {exact}");
        }
    }
}

/// Docs of one length, so that nothing about them changes when they move into a segment.
#[test]
fn live_docs_rank_as_they_will_once_written() {
    use talonsearch_core::{doc::FieldWeights, parser::parse_query};
    let dir = temp_dir("live");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let texts = ["apple x pear", "apple pear x", "pear x apple", "x pear apple", "plum pear apple"];
    let docs = (0..60u64).map(|i| {
        let pick = |n: u64| texts[(i * n) as usize % texts.len()];
        row(100 - i, (i % 3) as u32, pick(1), pick(3), pick(7))
    });
    eng.upsert(docs.collect()).unwrap();
    assert_eq!(eng.l0_len(), 60);
    let weights = FieldWeights { title: 2.0, code: 3.0, body: 1.0, heading: 2.5 };
    let mut before = Vec::new();
    for terms in [
        "apple | pear",
        "apple AND pear",
        "apple | pear | plum",
        "*ppl* AND *ea*",
        "\"pear apple\"",
    ] {
        for field in ["", "@title ", "@body ", "@code ", "@(title,code) "] {
            for field_weights in [None, Some(weights)] {
                if terms.starts_with('"') && !field.is_empty() {
                    continue;
                }
                let mut req = parse_query(&format!("{field}{terms}"), 1);
                (req.limit, req.field_weights) = (100, field_weights);
                let run = |req: &_| -> Vec<(u64, u32)> {
                    eng.search(req)
                        .unwrap()
                        .hits
                        .iter()
                        .map(|h| (h.id, h.score.to_bits()))
                        .collect()
                };
                let all = run(&req);
                for page in 0..all.len() {
                    (req.offset, req.limit) = (page, 1);
                    assert_eq!(run(&req), all[page..=page], "{field}{terms} page {page}");
                }
                (req.offset, req.limit) = (0, 100);
                before.push((req, all));
            }
        }
    }
    eng.flush_l0(2).unwrap();
    assert_eq!(eng.l0_len(), 0);
    for (req, all) in before {
        let after: Vec<u64> = eng.search(&req).unwrap().hits.iter().map(|h| h.id).collect();
        let all: Vec<u64> = all.iter().map(|h| h.0).collect();
        assert_eq!(after, all, "{:?} weights {}", req.query, req.field_weights.is_some());
    }
}

/// Two words are scored title matches first, so a later doc can hold the place of an equal one that
/// comes before it.
#[test]
fn a_title_match_does_not_displace_an_equal_earlier_doc() {
    let title = "apple pear f1 f2 f3 f4 f5 f6 f7 f8 f9";
    let docs: Vec<DocInput> = (1..=89)
        .map(|id| match id {
            1 => row(id, 0, "", "apple pear pear", ""),
            2 => row(id, 0, title, "one two three", ""),
            3..=78 => row(id, 0, "", "pear one two", ""),
            _ => row(id, 0, "", "one two three", ""),
        })
        .collect();
    for q in ["apple AND pear", "apple | pear"] {
        assert_page(&[&[&docs]], q, 1, None, &[1]);
        assert_page(&[&[&docs]], q, 2, None, &[1, 2]);
    }
}

/// The same with 160 words, where the rounding of a long sum adds up.
#[test]
fn rounding_does_not_hide_a_better_doc_in_a_long_query() {
    use talonsearch_core::parser::parse_query;
    let dir = temp_dir("rounding_long");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let common: Vec<String> = (0..150).map(|i| format!("c{i}")).collect();
    let rare: Vec<String> = (0..10).map(|i| format!("r{i}")).collect();
    let common = common.join(" ");
    let docs = (1..=7_084).map(|id| {
        let end = match id {
            1..=128 => format!("{} pad", rare.join(" ")),
            129 => format!("{} c0", rare.join(" ")),
            _ => (0..11).map(|i| format!("p{i}")).collect::<Vec<_>>().join(" "),
        };
        row(id, 0, "", "", &format!("{common} {end}"))
    });
    eng.upsert(docs.collect()).unwrap();
    eng.flush_l0(2).unwrap();
    let words = format!("{common} {}", rare.join(" ")).replace(' ', " AND ");
    for field in ["", "@body "] {
        for exact in [true, false] {
            let mut req = parse_query(&format!("{field}{words}"), 1);
            req.enable_proximity_boost = false;
            req.need_exact_total = exact;
            assert_eq!(eng.search(&req).unwrap().hits[0].id, 129, "{field} {exact}");
        }
    }
}

/// Naming one substring many times over costs nothing more than naming it once.
#[test]
fn repeated_substrings_are_looked_up_once() {
    use talonsearch_core::doc::{FieldMask, QueryKind};
    use talonsearch_core::parser::parse_query;
    let dir = temp_dir("many_substrings");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let letters = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];
    let word = letters.join("");
    eng.upsert((1..=100).map(|id| row(id, 0, &word, "", "")).collect()).unwrap();
    eng.flush_l0(2).unwrap();
    let mut req = parse_query("*ab* AND *cd*", 5);
    let mut needles = vec!["ABC".to_owned(); 100_000];
    needles.extend((0..8).map(|i| word[i..i + 2].to_owned()));
    req.query = QueryKind::InfixTerms {
        needles,
        require_all: true,
        field_mask: FieldMask::All,
        highlight: false,
    };
    let started = std::time::Instant::now();
    assert_eq!(eng.search(&req).unwrap().total_hits, 100);
    assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
}

#[test]
fn a_phrase_keeps_the_better_doc_when_its_bound_rounds() {
    let docs = vec![
        row(1, 0, "alpha alpha alpha alpha alpha bravo charlie charlie", "", ""),
        row(2, 0, "alpha alpha bravo charlie charlie charlie charlie charlie", "", ""),
    ];
    assert_page(&[&[&docs]], "\"alpha bravo charlie\"", 1, None, &[2]);
}

/// IDs of the whole result, with docs 1 and 3 in a segment and 2 and 4 live, then all written, then
/// merged.
fn ids_as_docs_move(docs: [DocInput; 4], req: &talonsearch_core::SearchRequest) -> [Vec<u64>; 3] {
    let dir = TempDir::of("ingest", &format!("move_{:?}", std::thread::current().id()), true);
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let [a, b, c, d] = docs;
    let ids = || eng.search(req).unwrap().hits.iter().map(|h| h.id).collect::<Vec<_>>();
    eng.upsert(vec![a, c]).unwrap();
    eng.flush_l0(2).unwrap();
    eng.upsert(vec![b, d]).unwrap();
    let live = ids();
    eng.flush_l0(2).unwrap();
    let written = ids();
    eng.compact(2).unwrap();
    [live, written, ids()]
}

#[test]
fn substring_scores_do_not_depend_on_where_docs_are() {
    use talonsearch_core::doc::{FieldMask, FieldWeights, QueryKind};
    use talonsearch_core::parser::parse_query;
    let mut req = parse_query("*cha* *del* *alp* *bra*", 2);
    req.field_weights = Some(FieldWeights { title: 0.2, code: 0.8, body: 2.7e-17, heading: 0.5 });
    let docs = [
        row(1, 0, "alpha", "bravo", "charlie delta"),
        row(2, 0, "alpha", "bravo", "charlie delta"),
        row(3, 0, "", "", "charlie delta"),
        row(4, 0, "alpha", "bravo", ""),
    ];
    for ids in ids_as_docs_move(docs, &req) {
        assert_eq!(ids, [1, 2]);
    }

    let same = |id| row(id, 0, "zzalpha", "zzbravo", "zzcharlie");
    let other = |id| row(id, 0, "other", "", "");
    for needles in [vec!["zz"], vec!["zz", "ZZ"]] {
        req.field_weights = Some(FieldWeights { title: 2.0, code: 2.0, body: 1.0, heading: 1.5 });
        req.query = QueryKind::InfixTerms {
            needles: needles.into_iter().map(str::to_owned).collect(),
            require_all: true,
            field_mask: FieldMask::All,
            highlight: false,
        };
        // The order in which live words were added up changed from run to run.
        for _ in 0..20 {
            for ids in ids_as_docs_move([same(1), same(2), other(3), other(4)], &req) {
                assert_eq!(ids, [1, 2]);
            }
        }
    }
}

#[test]
fn a_huge_field_weight_does_not_hide_better_docs() {
    use talonsearch_core::{doc::FieldWeights, parser::parse_query};
    let dir = temp_dir("huge_weight");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert(vec![
        row(1, 0, "", "", "alpha bravo"),
        row(2, 0, "", "", "alpha alpha bravo bravo"),
        row(3, 0, "alpha alpha bravo bravo", "", ""),
    ])
    .unwrap();
    eng.flush_l0(2).unwrap();
    for exact in [true, false] {
        let mut req = parse_query("alpha AND bravo", 1);
        req.enable_proximity_boost = false;
        req.need_exact_total = exact;
        req.field_weights = Some(FieldWeights { title: 2e38, code: 1.0, body: 1.0, heading: 1.0 });
        let hits = eng.search(&req).unwrap().hits;
        assert_eq!(hits[0].id, 3, "{exact}");
        assert!(hits[0].score.is_finite());
    }
}

#[test]
fn a_phrase_in_a_title_does_not_displace_an_equal_earlier_doc() {
    let pad = |text: &str| {
        let words = text.split(' ').filter(|w| !w.is_empty()).count();
        format!("{text}{}", " z".repeat(18 - words))
    };
    let docs: Vec<DocInput> = (1..=42)
        .map(|id| match id {
            1 => row(id, 0, "", "", &format!("{}{}", "alpha ".repeat(7), "bravo ".repeat(11))),
            2 => row(id, 0, "alpha bravo z z z z z z", "", &pad("")),
            3..=14 => row(id, 0, "", "", &pad("bravo alpha")),
            15..=40 => row(id, 0, "", "", &pad("bravo")),
            _ => row(id, 0, "", "", &pad("")),
        })
        .collect();
    for limit in [1, 2] {
        assert_page(&[&[&docs]], "\"alpha bravo\"", limit, None, &[1, 2][..limit]);
    }
}

/// Scores of required substrings and synonyms at the ends of what field weights allow.
#[test]
fn extreme_weights_keep_the_order_of_required_groups() {
    use talonsearch_core::{
        doc::{FieldWeights, QueryKind},
        parser::parse_query,
        SearchRequest,
    };
    let dir = temp_dir("extreme");
    let schema = IndexSchema {
        synonyms: vec![vec!["apex".into(), "alias".into()]].into(),
        ..IndexSchema::default()
    };
    let eng = TalonEngine::open_or_create(&dir.0, schema).unwrap();
    let mut docs = vec![
        row(1, 0, "", "", "alpha bravo"),
        row(2, 0, "", "", "alpha alpha bravo bravo"),
        row(3, 0, "apex", "", ""),
        row(4, 0, "", "", "apex"),
    ];
    docs.extend((10..2_000).map(|id| row(id, 0, "", "", "z")));
    eng.upsert(docs).unwrap();
    // More words than the text of a search can have.
    let mut many = parse_query("apex AND apex", 2);
    if let QueryKind::Terms { terms, .. } = &mut many.query {
        terms.resize(400_001, "apex".to_owned());
    }
    let ids = |mut req: SearchRequest, title: f32, body: f32| -> Vec<u64> {
        req.field_weights = Some(FieldWeights { title, code: 1.0, body, heading: 1.0 });
        req.search_timeout_ms = Some(0);
        let hits = eng.search(&req).unwrap().hits;
        assert!(hits.iter().all(|h| h.score > 0.0 && h.score.is_finite()), "{hits:?}");
        hits.iter().map(|h| h.id).collect()
    };
    for _ in 0..2 {
        assert_eq!(ids(parse_query("*alp* AND *bra*", 2), 1.0, 1e-14), [2, 1]);
        assert_eq!(ids(many.clone(), 1e6, 1.0), [3, 4]);
        eng.flush_l0(2).unwrap();
    }
}

#[test]
fn a_higher_count_never_scores_less() {
    use talonsearch_core::doc::FieldWeights;
    use talonsearch_core::memtable::bm25f_weighted_score;
    for fw in [
        FieldWeights {
            title: 1.000_904_1,
            code: 1.032_415_26e-7,
            body: 2.220_446e-16,
            heading: 0.0,
        },
        FieldWeights { title: 1.0, code: 1e-7, body: 1e-9, heading: 0.0 },
        FieldWeights { title: 2e38, code: 1.0, body: 3e-8, heading: 0.0 },
    ] {
        for (title, code) in [(0, 0), (0, 1), (1, 0), (1, 1), (2, 3)] {
            let scores: Vec<f32> = (0..2_000)
                .map(|body| bm25f_weighted_score(1.0, title, code, body, 0, fw))
                .collect();
            assert!(scores.windows(2).all(|w| w[0] <= w[1]), "{fw:?} {title} {code}");
        }
    }
}

/// Substrings that match hundreds of words, each in a few docs, are read one list at a time. Scores
/// must be what the words score on their own: added up for one substring, and the best word of each
/// for several.
#[test]
fn wide_substrings_score_as_their_words_do() {
    use std::collections::BTreeMap;
    use talonsearch_core::{doc::FieldWeights, parser::parse_query, SortBy};
    let dir = temp_dir("wide");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let docs = (0..600u64).map(|i| {
        let title = if i % 3 == 0 { format!("ab{i}q") } else { "x".to_owned() };
        let body = format!("ab{}q ab{i}q cd{}w cd{}w", i % 200, i % 150, (i * 7) % 500);
        row(i + 1, (i % 4) as u32 + 1, &title, if i % 5 == 0 { "cd9w" } else { "" }, &body)
    });
    eng.upsert(docs.collect()).unwrap();
    eng.flush_l0(2).unwrap();
    eng.delete_batch_live(&[5, 6, 7, 300]).unwrap();
    for tenant in [None, Some(2)] {
        for field in ["", "@title ", "@body ", "@(title,code) "] {
            for weights in
                [None, Some(FieldWeights { title: 2.0, code: 3.0, body: 1.0, heading: 2.5 })]
            {
                let run = |q: &str, sort_by: SortBy| {
                    let mut req = parse_query(&format!("{field}{q}"), 1);
                    (req.limit, req.need_exact_total, req.need_facets) = (1_000, true, true);
                    (req.filter.tenant_id, req.field_weights, req.sort_by) =
                        (tenant, weights, sort_by);
                    let found = eng.search_unclamped(&req).unwrap();
                    let in_tenants: u64 = found.facets.unwrap().tenants.iter().map(|t| t.1).sum();
                    assert_eq!(found.total_hits as usize, found.hits.len(), "{field}{q}");
                    assert_eq!(found.total_hits, in_tenants, "{field}{q}");
                    found.hits.into_iter().map(|h| (h.id, h.score)).collect::<BTreeMap<_, _>>()
                };
                let (mut sums, mut best) = (BTreeMap::new(), [BTreeMap::new(), BTreeMap::new()]);
                for i in 0..600 {
                    for (g, word) in [format!("ab{i}q"), format!("cd{i}w")].iter().enumerate() {
                        for (id, score) in run(word, SortBy::Relevance) {
                            if g == 0 {
                                *sums.entry(id).or_insert(0.0f32) += score;
                            }
                            let top = best[g].entry(id).or_insert(0.0f32);
                            *top = top.max(score);
                        }
                    }
                }
                let both: BTreeMap<u64, f32> = best[0]
                    .iter()
                    .filter_map(|(id, a)| Some((*id, a + best[1].get(id)?)))
                    .collect();
                for (q, want) in [("*ab*", &sums), ("*ab* AND *cd*", &both)] {
                    let got = run(q, SortBy::Relevance);
                    assert!(got.keys().eq(want.keys()), "{tenant:?} {field}{q}");
                    for (id, score) in got {
                        // One word alone still counts deleted docs in its weight, so not to the last digit.
                        assert!(
                            (score - want[&id]).abs() < score * 0.02,
                            "{field}{q} {id}: {score}"
                        );
                    }
                    assert!(run(q, SortBy::YearDesc).keys().eq(want.keys()), "{field}{q} sorted");
                }
            }
        }
    }
}

/// Changes that were only in the WAL when the index was reopened must outlast the flush after it.
#[test]
fn changes_replayed_after_a_restart_still_replace_older_copies() {
    let dir = temp_dir("restart");
    let open = || TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let eng = open();
    eng.upsert((0..10).map(|i| doc(i, 1, "old")).collect()).unwrap();
    eng.flush_l0(1).unwrap();
    eng.upsert(vec![doc(1, 1, "new")]).unwrap();
    eng.flush_l0(1).unwrap();
    eng.upsert(vec![doc(2, 1, "new")]).unwrap();
    eng.delete_live(3).unwrap();
    drop(eng);
    let eng = open();
    eng.flush_l0(1).unwrap();
    drop(eng);
    let eng = open();
    assert!(eng.get_doc(3).unwrap().is_none());
    let ids = |q: &str| {
        let mut v: Vec<u64> = eng.search_parsed(q, 20).unwrap().hits.iter().map(|h| h.id).collect();
        v.sort_unstable();
        v
    };
    assert_eq!(ids("new"), [1, 2]);
    assert_eq!(ids("old"), [0, 4, 5, 6, 7, 8, 9]);
}

/// A document that moves to another tenant while a search runs must not be returned to the tenant
/// whose search matched the version before.
#[test]
fn a_hit_is_the_version_that_matched_the_filter() {
    let dir = temp_dir("matched");
    let eng = {
        let fields = json!({"title": "title", "customer": "customer"});
        let schema = serde_json::from_value(json!({ "fields": fields })).unwrap();
        TalonEngine::open_or_create(&dir.0, schema).unwrap()
    };
    let batch = |tenant: u32| -> Vec<DocInput> {
        (0..40).map(|i| doc(i, tenant, &format!("leave tenant{tenant}"))).collect()
    };
    eng.upsert(batch(1)).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|sc| {
        let (e, st) = (&eng, &stop);
        for query in [json!("leave"), json!("\"leave tenant1\""), json!("*eave*"), json!("*")] {
            sc.spawn(move || {
                while !st.load(std::sync::atomic::Ordering::Relaxed) {
                    let r = search(
                        e,
                        json!({"q": query, "filter": {"customer": 1}, "limit": 40, "include_docs": true, "highlight": true}),
                    )
                    .unwrap();
                    for h in r["hits"].as_array().unwrap() {
                        assert_eq!(h["doc"]["customer"], 1, "{h}");
                        assert_eq!(h["doc"]["title"], "leave tenant1", "{h}");
                    }
                }
            });
        }
        for i in 0..1_500u32 {
            e.upsert(batch(1 + i % 2)).unwrap();
        }
        st.store(true, std::sync::atomic::Ordering::Relaxed);
    });
}

#[test]
fn building_over_an_existing_index_leaves_it_as_it_was() {
    let dir = temp_dir("occupied");
    let index = dir.0.join("index");
    let eng = TalonEngine::open_or_create(&index, IndexSchema::default()).unwrap();
    eng.upsert(vec![doc(1, 1, "flushed")]).unwrap();
    eng.flush_l0(1).unwrap();
    eng.upsert(vec![doc(2, 1, "only in the log")]).unwrap();
    drop(eng);
    let good = dir.0.join("good.jsonl");
    std::fs::write(&good, "{\"id\":9,\"title\":\"new\"}\n").unwrap();
    for input in [good, dir.0.join("missing.jsonl")] {
        for schema in [IndexSchema::default(), products()] {
            let e = TalonEngine::build_and_open_with_schema(&input, &index, schema, 1).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists, "{e}");
        }
    }
    let docs = [doc(9, 1, "new")];
    assert!(
        TalonEngine::build_from_docs_with_schema(&docs, &index, IndexSchema::default(), 1).is_err()
    );
    let eng = TalonEngine::open(&index).unwrap();
    assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "flushed");
    assert_eq!(eng.get_doc(2).unwrap().unwrap().title, "only in the log");
    assert!(eng.get_doc(9).unwrap().is_none());
}

/// Not a list of the values of its fields either.
#[test]
fn a_document_is_an_object_in_an_index_without_settings_too() {
    let dir = temp_dir("object");
    let eng = TalonEngine::create_empty(&dir.0.join("live"), IndexSchema::default()).unwrap();
    for wrong in ["[[7]]", r#"[[7,"mug","tea"]]"#, r#"[{"id":1},[7,"mug"]]"#] {
        let why = eng.mapper().parse_docs(wrong.as_bytes()).unwrap_err();
        assert!(why.contains("expected an object, got an array"), "{wrong}: {why}");
        let file = dir.0.join("docs.jsonl");
        std::fs::write(&file, &wrong[1..wrong.len() - 1]).unwrap();
        let built = TalonEngine::build_and_open_with_schema(
            &file,
            &dir.0.join("built"),
            IndexSchema::default(),
            1,
        );
        assert!(built.is_err(), "{wrong}");
    }
}

/// Of two lines with one ID the last counts, but both must be readable.
#[test]
fn a_build_refuses_a_malformed_line_that_a_later_one_replaces() {
    let dir = temp_dir("replaced");
    let file = dir.0.join("docs.jsonl");
    for (n, first, ok) in
        [(0, r#"{"id":1,"title":"old"}"#, true), (1, r#"{"id":1,"title":5}"#, false)]
    {
        std::fs::write(&file, format!("{first}\n{{\"id\":1,\"title\":\"new\"}}\n")).unwrap();
        let index = dir.0.join(format!("index_{n}"));
        let built =
            TalonEngine::build_and_open_with_schema(&file, &index, IndexSchema::default(), 1);
        assert_eq!(built.is_ok(), ok, "{first}");
        if let Ok((eng, _)) = built {
            assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "new");
        }
    }
}

#[test]
fn a_failed_build_can_be_tried_again_in_the_same_directory() {
    let dir = temp_dir("retry");
    let line = |n: usize| format!("{{\"sku_id\":\"sku-{n}\",\"name\":\"Mug\"}}\n");
    let good = dir.0.join("good.jsonl");
    std::fs::write(&good, line(1) + &line(2)).unwrap();
    let malformed = dir.0.join("malformed.jsonl");
    std::fs::write(&malformed, line(3) + "{\"sku_id\":").unwrap();
    // Long enough that the first documents are already in a segment when the bad line is read.
    let late = dir.0.join("late.jsonl");
    std::fs::write(&late, (10..200_020).map(line).collect::<String>() + "{\"sku_id\":").unwrap();
    for (n, bad) in [dir.0.join("missing.jsonl"), malformed, late].iter().enumerate() {
        let index = dir.0.join(format!("index_{n}"));
        let e = TalonEngine::build_and_open_with_schema(bad, &index, products(), 1).unwrap_err();
        assert_ne!(e.kind(), std::io::ErrorKind::AlreadyExists, "{e}");
        if bad.ends_with("late.jsonl") {
            assert!(e.to_string().starts_with("line 200011: "), "{e}");
        }
        assert!(!index.join("manifest.json").exists(), "{}", bad.display());
        let (eng, meta) =
            TalonEngine::build_and_open_with_schema(&good, &index, products(), 1).unwrap();
        assert_eq!(meta.doc_count, 2, "{}", bad.display());
        assert_eq!(get(&eng, "sku-1")["name"], "Mug");
        drop(eng);
        assert_eq!(TalonEngine::open(&index).unwrap().meta().doc_count, 2);
    }
}

#[test]
fn a_profile_adds_up_and_changes_no_result() {
    let dir = temp_dir("profile");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    for part in 0..3 {
        let docs = (0..700).map(|i| doc(part * 1000 + i, 1, &format!("common word{} text", i % 7)));
        eng.upsert(docs.collect()).unwrap();
        if part < 2 {
            eng.flush_l0(1).unwrap();
        }
    }
    for q in [
        "common",
        "word1 text",
        "\"common word2\"",
        "wor*",
        "*ord3*",
        "*ord* *ext*",
        "comon~1",
        "*",
    ] {
        for sort in [json!(null), json!(["-id"])] {
            let run = |profile: bool| {
                let req = json!({ "q": q, "sort": sort, "profile": profile,
                                      "need_exact_total": true });
                let req: SearchBody = serde_json::from_value(req).unwrap();
                eng.search(&req.into_search_request(eng.mapper()).unwrap()).unwrap()
            };
            let (mut with, without) = (run(true), run(false));
            assert!(without.profile.is_none());
            let p = with.profile.take().unwrap();
            assert_eq!(json!(with), json!(without), "{q}");
            let stages = p.prepare_ms + p.segments_ms + p.memory_ms + p.finish_ms;
            assert!((stages - p.total_ms).abs() < 1e-6, "{q}: {p:?}");
            assert_eq!((p.segments.len(), p.memory_docs), (2, 700), "{q}: {p:?}");
            assert!(p.segments.iter().all(|s| s.docs == 700 && s.matched > 0), "{q}: {p:?}");
            let blocks: u64 = p.segments.iter().map(|s| s.doc_blocks).sum();
            assert_eq!(blocks > 0, q != "*", "{q}: {p:?}");
            if q.starts_with('"') {
                assert!(p.segments.iter().all(|s| s.position_blocks > 0), "{q}: {p:?}");
            }
        }
    }
}

/// The places of a word in a long document take much memory, so a phrase reads those of a word that it
/// repeats once. It finds the same documents as in memory.
#[test]
fn a_phrase_reads_a_word_that_it_repeats_once() {
    let dir = temp_dir("repeated_words");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    let texts = ["row row row your boat", "row your row row boat", "your boat row row row row row"];
    let docs = (0..90).map(|i| doc(i, 1, &format!("{} {}", texts[i as usize % 3], "x ".repeat(3))));
    let seas = |n: usize| format!("{}deep {}", "sea ".repeat(n), "sea ".repeat(n));
    let docs = docs.chain([doc(90, 1, &seas(17)), doc(91, 1, &seas(9)), doc(92, 1, &seas(10))]);
    eng.upsert(docs.collect()).unwrap();
    let long = format!("\"{}your boat\"~20", "row ".repeat(20));
    // More words than there is room for without a list of their places on the heap.
    let more = format!("\"{}\"", seas(10).trim());
    let asked = [
        ("\"row row row\"", 60, 1),
        ("\"row row row your boat\"", 30, 3),
        ("\"row your row row boat\"", 30, 3),
        ("\"boat row row row row row\"", 30, 2),
        ("\"row row your boat\"~2", 30, 3),
        (&long, 0, 3),
        (&more, 2, 2),
    ];
    let run = |q: &str, more: &Value| {
        let mut req = json!({ "q": q, "profile": true, "need_exact_total": true, "limit": 90 });
        req.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let req: SearchBody = serde_json::from_value(req).unwrap();
        let mut found = eng.search(&req.into_search_request(eng.mapper()).unwrap()).unwrap();
        let profile = found.profile.take().unwrap();
        (found.total_hits, found.hits.iter().map(|hit| hit.id).collect::<Vec<_>>(), profile)
    };
    let ways = [json!({}), json!({ "weights": { "title": 2.0, "body": 1.0 } })];
    let all = || asked.iter().flat_map(|a| ways.iter().map(move |way| (a, way)));
    let in_memory: Vec<_> = all().map(|((q, ..), way)| run(q, way).1).collect();
    eng.flush_l0(1).unwrap();
    for (((q, total, words), way), before) in all().zip(in_memory) {
        let (found, ids, profile) = run(q, way);
        assert_eq!((found, &ids), (*total, &before), "{q} {way}");
        assert_eq!(profile.segments[0].position_blocks, *words, "{q} {way}");
    }
}

#[test]
fn searches_that_run_together_keep_their_own_counts() {
    let dir = temp_dir("profile_parallel");
    let eng = TalonEngine::open_or_create(&dir.0, IndexSchema::default()).unwrap();
    for part in 0..4 {
        let docs = (0..5_000).map(|i| {
            let rare = if i % 9 == 0 { "rare" } else { "other" };
            doc(part * 10_000 + i, 1, &format!("common {rare} text"))
        });
        eng.ingest_segment_from_docs(&docs.collect::<Vec<_>>(), 1).unwrap();
    }
    assert_eq!(eng.segment_count(), 4);
    let counts = |q: &str| {
        let req = json!({ "q": q, "profile": true, "need_exact_total": true });
        let req: SearchBody = serde_json::from_value(req).unwrap();
        let p =
            eng.search(&req.into_search_request(eng.mapper()).unwrap()).unwrap().profile.unwrap();
        (
            p.parallel,
            p.segments.iter().map(|s| (s.doc_blocks, s.position_blocks)).collect::<Vec<_>>(),
        )
    };
    let queries = ["common", "\"rare text\"", "common rare"];
    let alone = queries.map(counts);
    // Every match of one word scores the same here, so the first block fills the page.
    assert_eq!(alone[0].1, [(1, 0); 4]);
    // With two words and an exact count, all 5,000 documents are read, in blocks of 128.
    assert!(alone[2].1.iter().all(|s| s.0 >= 40), "{alone:?}");
    assert!(alone[1].0 && alone[1].1.iter().all(|s| s.0 > 0 && s.1 > 0), "{alone:?}");
    std::thread::scope(|s| {
        for t in 0..6 {
            let (counts, alone) = (&counts, &alone);
            s.spawn(move || {
                for i in 0..60 {
                    let q = (t + i) % queries.len();
                    assert_eq!(counts(queries[q]), alone[q], "{}", queries[q]);
                }
            });
        }
    });
}

#[test]
fn a_complete_index_stays_so_through_merges_and_in_its_files() {
    let dir = temp_dir("complete");
    let open = || TalonEngine::open(&dir.0).unwrap();
    let doc = |id| DocInput { id, title: "word".into(), ..DocInput::default() };
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert(vec![doc(1)]).unwrap();
    eng.compact(1).unwrap();
    drop(eng);
    let eng = open();
    assert!(!eng.is_complete("table"));
    eng.upsert(vec![doc(2)]).unwrap();
    eng.mark_complete("table").unwrap();
    assert!(TalonEngine::open_read_only_live(&dir.0).unwrap().is_complete("table"));
    drop(eng);
    let eng = open();
    assert!(eng.is_complete("table"));
    eng.write_from("table");
    eng.upsert(vec![doc(3)]).unwrap();
    eng.compact(1).unwrap();
    drop(eng);
    let eng = open();
    assert!(eng.is_complete("table"));
    assert!(!eng.is_complete("another table"));
    // Only a write that comes from elsewhere ends that, and every kind of it does.
    let many = || (0..5_000).map(doc).collect::<Vec<_>>();
    let writes: [&dyn Fn(&TalonEngine); 5] = [
        &|e| {
            e.upsert(vec![doc(4)]).unwrap();
        },
        &|e| {
            e.upsert(many()).unwrap();
        },
        &|e| {
            e.delete_batch_live(&[4]).unwrap();
        },
        &|e| {
            e.ingest_segment_from_docs(&many(), 1).unwrap();
        },
        &|e| {
            e.clear().unwrap();
        },
    ];
    for write in writes {
        eng.mark_complete("table").unwrap();
        write(&eng);
        assert!(!eng.is_complete("table"));
        assert!(!TalonEngine::open_read_only_live(&dir.0).unwrap().is_complete("table"));
    }
    eng.upsert(vec![doc(1)]).unwrap();
    eng.compact(1).unwrap();
    eng.mark_complete("table").unwrap();
    // A large write that fails on the way to disk has changed nothing.
    let manifest = std::fs::read(dir.0.join("manifest.json")).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
    let next = manifest["generation"].as_u64().unwrap() + 1;
    let segment = manifest["segments"][0]["name"].as_str().unwrap();
    let blocked = dir.0.join(format!("tomb_{next}_{segment}.roar"));
    std::fs::create_dir(&blocked).unwrap();
    eng.upsert(many()).unwrap_err();
    std::fs::remove_dir(&blocked).unwrap();
    assert!(eng.is_complete("table"));
    assert!(TalonEngine::open_read_only_live(&dir.0).unwrap().is_complete("table"));
    eng.write_from("another table");
    eng.upsert(Vec::new()).unwrap();
    assert!(eng.is_complete("table"));
    eng.upsert(vec![doc(2)]).unwrap();
    assert!(!eng.is_complete("table"));
}
