use serde_json::json;
use std::fmt::Write;
use std::fs;
use talonsearch_core::parser::parse_query;
use talonsearch_core::TalonEngine;

#[test]
fn a_list_can_span_segments() {
    let dir = std::env::temp_dir().join(format!("talon_lists_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("in.jsonl");
    for n in [399_999, 400_000, 400_001] {
        let mut list = String::from("[");
        for id in 1..=n {
            write!(list, r#"{{"id":{id}}},"#).unwrap();
        }
        list.pop();
        list.push(']');
        for packed in [false, true] {
            let index = dir.join(format!("{n}-{packed}"));
            let schema =
                serde_json::from_value(json!({"fields":{"title":"title","price":"number"}}))
                    .unwrap();
            if packed {
                fs::write(&path, zstd::encode_all(list.as_bytes(), 1).unwrap()).unwrap();
            } else {
                fs::write(&path, &list).unwrap();
            }
            let (engine, meta) =
                TalonEngine::build_and_open_with_schema(&path, &index, schema, 4).unwrap();
            assert_eq!(meta.doc_count, n);
            assert_eq!(engine.segment_count(), if n > 400_000 { 2 } else { 1 });
            let mut found = engine.search_ids(&parse_query("*", 1), None).unwrap();
            let mut ids = Vec::new();
            while found.left() > 0 {
                found.read_numbers(&mut ids);
            }
            assert!(ids.into_iter().eq(1..=u64::from(n)));
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_later_part_replaces_the_earlier_document_and_keeps_line_numbers() {
    let dir = std::env::temp_dir().join(format!("talon_list_order_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("in.jsonl");
    let prefix = format!("\n[{} ", r#"{"id":1},"#.repeat(399_999));
    let schema = || serde_json::from_value(json!({"fields":{"title":"title"}})).unwrap();
    for packed in [false, true] {
        let write = |tail: &str| {
            let text = format!("{prefix}{tail}");
            if packed {
                fs::write(&path, zstd::encode_all(text.as_bytes(), 1).unwrap()).unwrap();
            } else {
                fs::write(&path, text).unwrap();
            }
        };
        write(r#"{"id":1,"title":"last, {one}"}]"#);
        let index = dir.join(format!("order-{packed}"));
        let (engine, meta) =
            TalonEngine::build_and_open_with_schema(&path, &index, schema(), 4).unwrap();
        assert_eq!(meta.doc_count, 1);
        assert_eq!(engine.get_doc(1).unwrap().unwrap().title, "last, {one}");
        write(r#"{"id":1,"title":{}}]"#);
        let index = dir.join(format!("wrong-{packed}"));
        let err =
            TalonEngine::build_and_open_with_schema(&path, &index, schema(), 4).err().unwrap();
        assert!(err.to_string().starts_with("line 2:"), "{err}");
    }
    fs::remove_dir_all(dir).unwrap();
}
