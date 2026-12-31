//! End-to-end tests for the 4th searchable field tier (`heading`).

use serde_json::json;
use std::fs;
use std::path::Path;
use talonsearch_core::doc::{
    CompleteRequest, DocInput, FieldMask, FieldWeights, ParsedSearchRequest, QueryKind,
    SearchRequest,
};
use talonsearch_core::parser::parse_query;
use talonsearch_core::{DocMapper, IndexSchema, SeveralIndexes, StoredDocs, TalonEngine};

use crate::dir::TempDir;

fn temp_dir(name: &str) -> TempDir {
    TempDir::of("heading", name, true)
}

fn schema_with(fields: serde_json::Value) -> IndexSchema {
    serde_json::from_value(json!({ "fields": fields })).unwrap()
}

fn req_for(mapper: &DocMapper, q: &str, limit: usize) -> SearchRequest {
    ParsedSearchRequest { query: q.to_owned(), limit, ..ParsedSearchRequest::default() }
        .into_search_request(mapper)
        .unwrap()
}

fn all_ids(eng: &TalonEngine, req: &SearchRequest) -> Vec<u64> {
    let mut matching = eng.search_ids(req, None).unwrap();
    let mut out = Vec::new();
    while matching.left() > 0 {
        matching.read_numbers(&mut out);
    }
    out
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dst = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &dst);
        } else {
            fs::copy(entry.path(), dst).unwrap();
        }
    }
}

#[test]
fn default_ranking_order_title_heading_code_text_and_explain() {
    let dir = temp_dir("ranking_order");
    let schema = schema_with(json!({
        "id": "id",
        "title": "title",
        "heading": "heading",
        "code": "code",
        "body": "text"
    }));
    let eng = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let mapper = eng.mapper().clone();

    // Give every doc the natural average field lengths (6 title, 8 heading, 3 code, 40 body)
    // so dl == avgdl in both L0 (which starts with default avgdls) and flushed/compacted segments.
    let pad = |n: usize| (0..n).map(|i| format!("p{i}")).collect::<Vec<_>>().join(" ");
    let with_match = |n: usize| format!("alpha beta {}", pad(n - 2));
    let mut raw_docs = vec![
        json!({ "id": 1, "title": with_match(6), "heading": pad(8), "code": pad(3), "body": pad(40) }),
        json!({ "id": 2, "title": pad(6), "heading": with_match(8), "code": pad(3), "body": pad(40) }),
        json!({ "id": 3, "title": pad(6), "heading": pad(8), "code": with_match(3), "body": pad(40) }),
        json!({ "id": 4, "title": pad(6), "heading": pad(8), "code": pad(3), "body": with_match(40) }),
    ];
    for id in 5..=40 {
        raw_docs.push(json!({
            "id": id,
            "title": pad(6),
            "heading": pad(8),
            "code": pad(3),
            "body": pad(40)
        }));
    }
    let docs: Vec<DocInput> = mapper.docs_from_value(serde_json::Value::Array(raw_docs)).unwrap();
    eng.upsert_batch_live(docs).unwrap();

    for stage in ["l0", "flushed", "compacted"] {
        for q in ["alpha", "alpha beta"] {
            let mut req = parse_query(q, 10);
            req.explain = true;
            let resp = eng.search(&req).unwrap();
            let ids: Vec<u64> = resp.hits.iter().map(|h| h.id).collect();
            assert_eq!(ids, vec![1, 2, 3, 4], "stage={stage} q={q:?} hits={:?}", resp.hits);

            // Strictly descending scores: title > heading > code > text.
            for pair in resp.hits.windows(2) {
                assert!(
                    pair[0].score > pair[1].score,
                    "stage={stage} q={q:?}: expected {} ({}) > {} ({})",
                    pair[0].id,
                    pair[0].score,
                    pair[1].id,
                    pair[1].score
                );
            }

            // Heading-only hit (id=2) explains tf_heading > 0 and matched_fields == ["heading"].
            let h2 = resp.hits[1].explanation.as_ref().unwrap();
            assert_eq!(h2.matched_fields, vec!["heading"], "stage={stage} q={q:?}");
            assert!(h2.terms.iter().all(|t| {
                t.tf_title == 0 && t.tf_code == 0 && t.tf_body == 0 && t.tf_heading > 0
            }));
        }

        if stage == "l0" {
            eng.flush_l0(1).unwrap();
        } else if stage == "flushed" {
            eng.compact(1).unwrap();
        }
    }
}

#[test]
fn heading_field_scoping_across_query_kinds_segments_and_several_indexes() {
    let dir = temp_dir("scoping");
    let schema = schema_with(json!({
        "id": "id",
        "name": "title",
        "section": "heading",
        "sku": "code",
        "details": "text"
    }));
    let eng = TalonEngine::create_empty(&dir.0.join("idx1"), schema.clone()).unwrap();
    let mapper = eng.mapper().clone();

    let batch1 = json!([
        { "id": 1, "name": "quantum mechanics", "section": "overview", "sku": "QM-1", "details": "intro text" },
        { "id": 2, "name": "guide", "section": "quantum entanglement draft", "sku": "G-2", "details": "attendance handbook" },
        { "id": 3, "name": "manual", "section": "entanglement quantum", "sku": "M-3", "details": "quantum details" }
    ]);
    let batch2 = json!([
        { "id": 4, "name": "notes", "section": "quantum gap entanglement", "sku": "N-4", "details": "beta details" },
        { "id": 5, "name": "report", "section": "attendance policy", "sku": "R-5", "details": "ordinary words" }
    ]);
    let batch3_l0 = json!([
        { "id": 6, "name": "live doc", "section": "quantum entanglement", "sku": "L-6", "details": "beta details" },
        { "id": 7, "name": "extra", "section": "uniqueheadword", "sku": "E-7", "details": "nothing special" }
    ]);
    // Add filler docs with "attendance" in heading so allow_typos / suggest_spelling have enough DF.
    let fillers = serde_json::Value::Array(
        (100..135)
            .map(|id| {
                json!({
                    "id": id,
                    "name": "doc",
                    "section": "attendance rules",
                    "sku": format!("F-{id}"),
                    "details": "general text"
                })
            })
            .collect(),
    );

    eng.upsert_batch_live(mapper.docs_from_value(batch1).unwrap()).unwrap();
    eng.flush_l0(1).unwrap();
    eng.upsert_batch_live(mapper.docs_from_value(batch2).unwrap()).unwrap();
    eng.upsert_batch_live(mapper.docs_from_value(fillers).unwrap()).unwrap();
    eng.flush_l0(1).unwrap();
    eng.upsert_batch_live(mapper.docs_from_value(batch3_l0).unwrap()).unwrap();

    for stage in ["multi_seg_plus_l0", "compacted"] {
        let search_ids_of = |q: &str| -> Vec<u64> {
            let req = req_for(&mapper, q, 100);
            let resp = eng.search(&req).unwrap();
            let mut ids: Vec<u64> = resp.hits.iter().map(|h| h.id).collect();
            ids.sort_unstable();
            let mut from_ids = all_ids(&eng, &req);
            from_ids.sort_unstable();
            assert_eq!(ids, from_ids, "search_ids parity failed for {q:?} in {stage}");
            ids
        };

        // Terms via both @heading and custom field name @section (excludes id=1 title-only).
        assert_eq!(search_ids_of("@heading quantum"), vec![2, 3, 4, 6], "{stage}");
        assert_eq!(search_ids_of("@section quantum"), vec![2, 3, 4, 6], "{stage}");

        // Exact phrase & slop phrase scoped to heading.
        assert_eq!(search_ids_of(r#"@heading "quantum entanglement""#), vec![2, 6], "{stage}");
        assert_eq!(search_ids_of(r#"@section "quantum entanglement"~1"#), vec![2, 4, 6], "{stage}");

        // Cut phrase scoped to heading.
        assert_eq!(search_ids_of(r#"@heading "*ntum entang*""#), vec![2, 6], "{stage}");

        // Prefix, infix, fuzzy scoped to heading.
        assert_eq!(search_ids_of("@heading quant*"), vec![2, 3, 4, 6], "{stage}");
        assert_eq!(search_ids_of("@section *ntangle*"), vec![2, 3, 4, 6], "{stage}");
        assert_eq!(search_ids_of("@heading qantum~1"), vec![2, 3, 4, 6], "{stage}");

        // Combined queries with @heading and exclusions.
        assert_eq!(search_ids_of("@heading quantum AND @details beta"), vec![4, 6], "{stage}");
        assert_eq!(search_ids_of("@heading quantum -(@heading draft)"), vec![3, 4, 6], "{stage}");

        // Structured FieldMask::Heading.
        let structured = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["quantum".into()],
                require_all: true,
                field_mask: FieldMask::Heading,
                highlight: false,
            },
            limit: 20,
            ..SearchRequest::default()
        };
        let mut s_ids: Vec<u64> =
            eng.search(&structured).unwrap().hits.into_iter().map(|h| h.id).collect();
        s_ids.sort_unstable();
        assert_eq!(s_ids, vec![2, 3, 4, 6], "{stage}");

        // allow_typos and suggest_spelling scoped to @heading.
        let mut typo_req = req_for(&mapper, "@heading atendance", 50);
        typo_req.allow_typos = true;
        typo_req.suggest_spelling = true;
        let typo_resp = eng.search(&typo_req).unwrap();
        assert!(typo_resp.hits.iter().any(|h| h.id == 5), "{stage}: {:?}", typo_resp.hits);
        assert_eq!(
            typo_resp.did_you_mean.as_deref(),
            Some("@heading attendance"),
            "{stage}: {:?}",
            typo_resp.did_you_mean
        );

        // Autocomplete finds words present only in heading.
        let comp = eng.complete(&CompleteRequest::new("uniquehead")).unwrap();
        assert_eq!(comp.completions, vec!["uniqueheadword"], "{stage}");

        // strict_syntax rejects @(name,sku,details) when the index has a heading field,
        // and accepts @(name,section,sku,details).
        let partial = ParsedSearchRequest {
            query: "@(name,sku,details) quantum".into(),
            strict_syntax: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(&mapper);
        assert!(partial.is_err(), "{stage}: expected strict_syntax error");
        let full = ParsedSearchRequest {
            query: "@(name,section,sku,details) quantum".into(),
            strict_syntax: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(&mapper);
        assert!(full.is_ok(), "{stage}: {full:?}");

        if stage == "multi_seg_plus_l0" {
            eng.compact(1).unwrap();
        }
    }

    // SeveralIndexes parity with @heading.
    let eng2 = TalonEngine::create_empty(&dir.0.join("idx2"), schema).unwrap();
    let doc99 = mapper
        .docs_from_value(json!({
            "id": 99,
            "name": "other",
            "section": "quantum leap",
            "sku": "X-99",
            "details": "other"
        }))
        .unwrap();
    eng2.upsert_batch_live(doc99).unwrap();
    let both = SeveralIndexes::new(vec![("a", &eng), ("b", &eng2)]).unwrap();
    let req = req_for(&mapper, "@section quantum", 50);
    let res = both.search(&req).unwrap();
    let mut got: Vec<(&str, u64)> =
        res.hits.iter().map(|h| (h.index.as_deref().unwrap_or(""), h.id)).collect();
    got.sort_unstable();
    assert_eq!(got, vec![("a", 2), ("a", 3), ("a", 4), ("a", 6), ("b", 99)]);
}

#[test]
fn custom_and_schema_heading_weights() {
    let dir = temp_dir("weights");
    let schema = schema_with(json!({
        "id": "id",
        "name": "title",
        "section": { "is": "heading", "weight": 8.0 },
        "body": "text"
    }));
    let eng = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let mapper = eng.mapper().clone();

    let docs = json!([
        { "id": 1, "name": "orchid", "section": "plain", "body": "plain" },
        { "id": 2, "name": "plain", "section": "orchid", "body": "plain" },
        { "id": 3, "name": "plain", "section": "plain", "body": "orchid" }
    ]);
    eng.upsert_batch_live(mapper.docs_from_value(docs).unwrap()).unwrap();

    for stage in ["l0", "flushed"] {
        // Schema weight 8.0 for heading makes id=2 outrank title id=1 by default.
        let default_ids: Vec<u64> = eng
            .search(&req_for(&mapper, "orchid", 10))
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(default_ids, vec![2, 1, 3], "{stage}");

        // Query-time weights by custom field name ("section") and role word ("heading").
        for weights_json in [json!({ "section": 0.0 }), json!({ "heading": 0.0 })] {
            let mut req = req_for(&mapper, "orchid", 10);
            req.field_weights = Some(mapper.read_weights(&weights_json).unwrap());
            let mut ids: Vec<u64> =
                eng.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
            ids.sort_unstable();
            assert_eq!(ids, vec![1, 3], "{stage} {weights_json}");
            let mut id_list = all_ids(&eng, &req);
            id_list.sort_unstable();
            assert_eq!(id_list, vec![1, 3], "{stage} search_ids {weights_json}");
        }

        // Boosting title above heading flips order back to [1, 2, 3].
        let mut req = req_for(&mapper, "orchid", 10);
        req.field_weights =
            Some(mapper.read_weights(&json!({ "name": 20.0, "section": 2.0 })).unwrap());
        let flipped: Vec<u64> = eng.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(flipped, vec![1, 2, 3], "{stage}");

        if stage == "l0" {
            eng.flush_l0(1).unwrap();
        }
    }
}

#[test]
fn heading_html_strips_tags_and_highlights_heading_snippets() {
    let dir = temp_dir("html_highlight");
    let schema = schema_with(json!({
        "id": "id",
        "title": "title",
        "sections": "heading html",
        "body": "text"
    }));
    let eng = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let mapper = eng.mapper().clone();

    let raw_html = r#"<h2>Fish &amp; Chips</h2><p class="lead">Crispy Guide</p>"#;
    let docs = mapper
        .docs_from_value(json!({
            "id": 1,
            "title": "Menu",
            "sections": raw_html,
            "body": "Plain text without seafood"
        }))
        .unwrap();
    eng.upsert_batch_live(docs).unwrap();

    for stage in ["l0", "flushed"] {
        // HTML tags and attribute values are not indexed.
        for noise in ["h2", "lead", "amp"] {
            let req = req_for(&mapper, noise, 10);
            assert_eq!(eng.search(&req).unwrap().total_hits, 0, "{stage} {noise}");
        }

        // Visible text in heading html is searchable, highlighted in snippet, and raw HTML is kept in doc.
        let mut req = ParsedSearchRequest {
            query: "@sections fish".into(),
            limit: 10,
            highlight: true,
            include_docs: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(&mapper)
        .unwrap();
        req.include_docs = true;
        let resp = eng.search(&req).unwrap();
        assert_eq!(resp.hits.len(), 1, "{stage}");
        let hit = &resp.hits[0];
        assert_eq!(hit.highlighted_title.as_deref(), Some("Menu"), "{stage}");
        let snip = hit.snippet.as_deref().unwrap();
        assert!(snip.contains("<mark>Fish</mark>"), "{stage} snip={snip:?}");
        assert!(!snip.contains("<h2>"), "{stage} snip={snip:?}");
        assert_eq!(mapper.value_of(hit.doc.as_ref().unwrap(), "sections"), raw_html, "{stage}");

        // When weights set heading=0, heading is excluded and not marked.
        let mut req_zero = ParsedSearchRequest {
            query: "menu fish".into(),
            limit: 10,
            highlight: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(&mapper)
        .unwrap();
        req_zero.field_weights =
            Some(FieldWeights { title: 3.0, code: 1.0, body: 1.0, heading: 0.0 });
        let resp_zero = eng.search(&req_zero).unwrap();
        assert_eq!(resp_zero.hits.len(), 1, "{stage}");
        assert_eq!(resp_zero.hits[0].highlighted_title.as_deref(), Some("<mark>Menu</mark>"));
        let snip_zero = resp_zero.hits[0].snippet.as_deref().unwrap();
        assert!(!snip_zero.contains("<mark>"), "{stage} snip_zero={snip_zero:?}");

        if stage == "l0" {
            eng.flush_l0(1).unwrap();
        }
    }
}

#[test]
fn wal_replay_flush_compact_export_and_upgrade_preserve_heading() {
    let dir = temp_dir("durability");
    let schema = schema_with(json!({
        "id": "id",
        "title": "title",
        "heading": "heading",
        "code": "code",
        "body": "text"
    }));
    let idx_path = dir.0.join("idx");
    let mapper = {
        let eng = TalonEngine::create_empty(&idx_path, schema.clone()).unwrap();
        let mapper = eng.mapper().clone();

        // > 256 docs so full 128-doc PFor blocks exercise both heading-present and heading-absent blocks.
        let raw_docs: Vec<_> = (1..=300u64)
            .map(|id| {
                let heading =
                    if id <= 200 { format!("section{id} commonheading") } else { String::new() };
                json!({
                    "id": id,
                    "title": format!("title{id}"),
                    "heading": heading,
                    "code": format!("C-{id}"),
                    "body": format!("body{id} commonbody")
                })
            })
            .collect();
        let docs = mapper.docs_from_value(serde_json::Value::Array(raw_docs)).unwrap();
        eng.upsert_batch_live(docs).unwrap();
        eng.sync_wal().unwrap();
        mapper
    };

    // 1. Reopen without flushing -> WAL replay preserves heading.
    let eng = TalonEngine::open_or_create(&idx_path, schema.clone()).unwrap();
    let check_all = |eng: &TalonEngine, label: &str| {
        let req = req_for(&mapper, "@heading commonheading", 1000);
        let resp = eng.search(&req).unwrap();
        assert_eq!(resp.total_hits, 200, "{label}: expected 200 heading hits");
        let doc1 = eng.get_doc(1).unwrap().unwrap();
        assert_eq!(doc1.heading, "section1 commonheading", "{label}");
        let doc250 = eng.get_doc(250).unwrap().unwrap();
        assert!(doc250.heading.is_empty(), "{label}");
        let pfx = req_for(&mapper, "@heading section19*", 100);
        assert_eq!(eng.search(&pfx).unwrap().total_hits, 11, "{label}"); // 19, 190..=199
    };
    check_all(&eng, "wal_replay");

    // 2. Flush into a segment, add another segment in L0 -> flush -> compact -> reopen.
    eng.flush_l0(1).unwrap();
    let doc301 = mapper
        .docs_from_value(json!({
            "id": 301,
            "title": "extra",
            "heading": "secondsegheading",
            "code": "C-301",
            "body": "extra"
        }))
        .unwrap();
    eng.upsert_batch_live(doc301).unwrap();
    eng.flush_l0(1).unwrap();
    eng.compact(1).unwrap();
    drop(eng);

    let reopened = TalonEngine::open_or_create(&idx_path, schema).unwrap();
    check_all(&reopened, "reopened_compacted");
    assert_eq!(
        reopened.search(&req_for(&mapper, "@heading secondsegheading", 10)).unwrap().total_hits,
        1
    );

    // 3. Export via StoredDocs preserves heading fields identically.
    let stored = StoredDocs::open(&idx_path).unwrap();
    let mut exported = Vec::new();
    stored
        .each(|doc| {
            exported.push(doc.unwrap());
            Ok(())
        })
        .unwrap();
    assert_eq!(exported.len(), 301);
    let d1 = exported.iter().find(|d| d.id == 1).unwrap();
    assert_eq!(d1.heading, "section1 commonheading");
    let d301 = exported.iter().find(|d| d.id == 301).unwrap();
    assert_eq!(d301.heading, "secondsegheading");
    drop(reopened);

    // 4. Upgrade an existing earlier-format index (tests/formats/7) cleanly to the new format.
    let old_fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/formats/7/index");
    let upgraded_dir = dir.0.join("upgraded_from_7");
    copy_dir(&old_fixture, &upgraded_dir);
    TalonEngine::upgrade(&upgraded_dir).unwrap();
    let upgraded = TalonEngine::open_read_only_live(&upgraded_dir).unwrap();
    let all = upgraded.search(&parse_query("*", 10)).unwrap();
    assert!(all.total_hits > 50);
    assert!(!all.hits.is_empty());
}

#[test]
fn heading_prefix_last_term_and_typo_fallback() {
    use talonsearch_core::FilterSpec;

    let dir = temp_dir("heading_prefix_last_term");
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    eng.upsert_batch_live(vec![
        // Heading-only term `monograph` in two docs (exercises non-pulsed posting lists too).
        DocInput {
            id: 1,
            tenant_id: 1,
            title: "Guide One".into(),
            heading: "Monograph Overview".into(),
            body: "plain body words".into(),
            ..DocInput::default()
        },
        DocInput {
            id: 2,
            tenant_id: 2,
            title: "Guide Two".into(),
            heading: "Monograph Details".into(),
            body: "more body words".into(),
            ..DocInput::default()
        },
        // Term `monogram` exists only in body, never in heading.
        DocInput {
            id: 3,
            tenant_id: 1,
            title: "Design Reference".into(),
            heading: "Appendix".into(),
            body: "monogram layout reference".into(),
            ..DocInput::default()
        },
    ])
    .unwrap();

    for stage in ["l0", "flushed"] {
        if stage == "flushed" {
            eng.flush_l0(1).unwrap();
        }
        let ask = |q: &str, filter: FilterSpec| {
            let req = ParsedSearchRequest {
                query: q.into(),
                prefix_last_term: true,
                allow_typos: true,
                filter,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(eng.mapper())
            .unwrap();
            eng.search(&req).unwrap()
        };
        let tenant_1 = {
            let mut s = FilterSpec::default();
            s.tenant_id = Some(1);
            s
        };

        // `@heading monograp` matches both heading docs via prefix expansion.
        let heading_prefix = ask("@heading monograp", FilterSpec::default());
        let mut ids: Vec<u64> = heading_prefix.hits.iter().map(|h| h.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2], "stage={stage}");

        // Filtered `@heading` exercises the cursor loop in `has_live_term_in_seg` and
        // `has_live_in_field` on non-pulsed lists.
        let filtered_ids: Vec<u64> =
            ask("@heading monograp", tenant_1.clone()).hits.iter().map(|h| h.id).collect();
        assert_eq!(filtered_ids, vec![1], "stage={stage}");

        // `@heading monogrph` (edit distance 1 from `monograph`) has no heading prefix match,
        // so typo fallback finds both heading docs.
        let heading_typo = ask("@heading monogrph", FilterSpec::default());
        let mut typo_ids: Vec<u64> = heading_typo.hits.iter().map(|h| h.id).collect();
        typo_ids.sort_unstable();
        assert_eq!(typo_ids, vec![1, 2], "stage={stage}");

        // `@text monograp` is a prefix of heading-only `monograph` (no body prefix match), while
        // `monogram` in body is edit distance 1 from `monograp`. `FieldMask::Body` must not treat
        // heading-only postings as body matches and must fall back to find `monogram` in body.
        let body_ids: Vec<u64> =
            ask("@text monograp", FilterSpec::default()).hits.iter().map(|h| h.id).collect();
        assert_eq!(body_ids, vec![3], "stage={stage}");

        // Same check with a customer filter to exercise the filtered cursor branch on `Body`.
        let filtered_body_ids: Vec<u64> =
            ask("@text monograp", tenant_1).hits.iter().map(|h| h.id).collect();
        assert_eq!(filtered_body_ids, vec![3], "stage={stage}");
    }
}
