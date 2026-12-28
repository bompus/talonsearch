//! The engine in a web page, with an index in memory. Everything goes in and out as JSON:
//!
//! 1. `room(bytes)` gives a place for the question. Write it there as UTF-8.
//! 2. `open()` takes `{"schema": {...}, "docs": [...]}` and puts these documents in place of all others.
//!    `search()` takes the body of `POST /indexes/:name/search`.
//! 3. Both give the place of the answer, and `answer_bytes()` its length. It is
//!    `{"ok": true, ...}` or `{"ok": false, "error": "..."}`, and stays until the next call.
//!
//! It has one index. A page with several examples makes an instance of the module for each.
#![cfg(any(target_family = "wasm", test))]

use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::json;
use std::cell::{Cell, RefCell};
use talonsearch_core::{
    read_json, spelling_hint, write_answer, IndexSchema, SearchBody, TalonEngine,
};

thread_local! {
    static QUESTION: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static ANSWER: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
    static INDEX: RefCell<Option<TalonEngine>> = const { RefCell::new(None) };
}

#[cfg_attr(target_family = "wasm", no_mangle)]
#[cfg_attr(target_family = "wasm", expect(unsafe_code, reason = "a function for the page"))]
pub extern "C" fn room(bytes: usize) -> *mut u8 {
    QUESTION.with_borrow_mut(|question| {
        question.clear();
        question.resize(bytes, 0);
        question.as_mut_ptr()
    })
}

#[cfg_attr(target_family = "wasm", no_mangle)]
#[cfg_attr(target_family = "wasm", expect(unsafe_code, reason = "a function for the page"))]
pub extern "C" fn open() -> *const u8 {
    answer(|question| {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wanted {
            #[serde(default)]
            schema: IndexSchema,
            #[serde(rename = "docs")]
            _docs: IgnoredAny,
        }
        let mut read = read_json(question).map_err(|e| e.to_string())?;
        // From the text, as the value has no order of the fields.
        let Wanted { schema, .. } = serde_json::from_slice(question).map_err(|e| why(&e))?;
        let docs = read["docs"].take();
        let index = new_index(schema).map_err(|e| e.to_string())?;
        let docs = index.mapper().for_javascript().docs_from_value(docs)?;
        let count = index.upsert_batch_live(docs).map_err(|e| e.to_string())?;
        INDEX.set(Some(index));
        Ok(json!({ "ok": true, "count": count }).to_string().into_bytes())
    })
}

#[cfg_attr(target_family = "wasm", no_mangle)]
#[cfg_attr(target_family = "wasm", expect(unsafe_code, reason = "a function for the page"))]
pub extern "C" fn search() -> *const u8 {
    answer(|question| {
        INDEX.with_borrow(|index| {
            let index = index.as_ref().ok_or("there is no index yet")?;
            let mapper = index.mapper().for_javascript();
            let mut wanted = read_json(question).map_err(|e| e.to_string())?;
            mapper.rewrite_search(&mut wanted)?;
            let wanted: SearchBody = serde_json::from_value(wanted).map_err(|e| why(&e))?;
            let found = index.search(&wanted.into_search_request(mapper)?);
            let mut out = br#"{"ok":true,"search":"#.to_vec();
            write_answer(&mut out, &found.map_err(|e| e.to_string())?, mapper);
            out.push(b'}');
            Ok(out)
        })
    })
}

#[cfg_attr(target_family = "wasm", no_mangle)]
#[cfg_attr(target_family = "wasm", expect(unsafe_code, reason = "a function for the page"))]
pub extern "C" fn answer_bytes() -> usize {
    let answer = ANSWER.take();
    let bytes = answer.len();
    ANSWER.set(answer);
    bytes
}

#[cfg(target_family = "wasm")]
fn new_index(schema: IndexSchema) -> std::io::Result<TalonEngine> {
    TalonEngine::in_memory(schema)
}

/// Only a web page has one in memory.
#[cfg(not(target_family = "wasm"))]
fn new_index(schema: IndexSchema) -> std::io::Result<TalonEngine> {
    let dir = std::env::temp_dir().join(format!("talon_live_example_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    TalonEngine::create_empty(&dir, schema)
}

fn why(error: &serde_json::Error) -> String {
    let error = error.to_string();
    spelling_hint(&error).unwrap_or(error)
}

fn answer(work: impl FnOnce(&[u8]) -> Result<Vec<u8>, String>) -> *const u8 {
    let answer = QUESTION
        .with_borrow(|question| work(question))
        .unwrap_or_else(|error| json!({ "ok": false, "error": error }).to_string().into_bytes());
    let place = answer.as_ptr();
    ANSWER.set(answer);
    place
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[expect(unsafe_code, reason = "as the page does")]
    fn ask(asked: extern "C" fn() -> *const u8, question: &str) -> Value {
        let place = room(question.len());
        // SAFETY: `room` has made this many bytes, and the answer stays until the next call.
        let answer = unsafe {
            std::ptr::copy_nonoverlapping(question.as_ptr(), place, question.len());
            let answer = asked();
            std::slice::from_raw_parts(answer, answer_bytes())
        };
        serde_json::from_slice(answer).unwrap()
    }

    /// With what `body` in `docs/live/code.ts` makes of the example of the documentation.
    #[test]
    fn the_live_example_filters_sorts_and_counts() {
        let page = include_str!("../../../docs/live/example.ts");
        let part = |name: &str| -> Value {
            let text = page.split_once(&format!("{name}: `")).unwrap().1;
            serde_json::from_str(text.split_once('`').unwrap().0).unwrap()
        };
        let given = json!({ "schema": part("schema"), "docs": part("docs") });
        assert_eq!(ask(open, &given.to_string()), json!({ "ok": true, "count": 5 }));
        let find = |asked: Value| {
            let mut all = json!({ "highlight": true, "include_docs": true });
            all.as_object_mut().unwrap().extend(asked.as_object().unwrap().clone());
            ask(search, &all.to_string())
        };
        let ids = |asked: Value| {
            let found = find(asked);
            let hits = found["search"]["hits"].as_array().unwrap_or_else(|| panic!("{found}"));
            hits.iter().map(|hit| hit["id"].as_u64().unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(ids(json!({ "q": "mugs", "sort": "price" })), [4, 1, 2, 5]);
        assert_eq!(ids(json!({ "q": "mugs", "sort": "-price" })), [5, 2, 1, 4]);
        let of_kitchen = json!({ "kind": "kitchen" });
        assert_eq!(ids(json!({ "q": "mugs", "filter": of_kitchen, "sort": "price" })), [1, 5]);
        let cheap = json!({ "kind": "outdoor", "price": { "max": 50 } });
        assert_eq!(ids(json!({ "q": "mugs", "filter": cheap, "sort": "price" })), [4, 2]);
        assert_eq!(ids(json!({ "q": "blankte", "correct_typos": true })), [3]);
        assert_eq!(
            ids(json!({ "q": "camping", "weights": { "name": 9, "description": 0.1 } })),
            [2, 1]
        );
        assert_eq!(
            ids(json!({ "q": "camping", "weights": { "name": 0.1, "description": 9 } })),
            [1, 2]
        );
        let counts = find(json!({ "q": "mugs", "facets": ["kind"] }));
        assert!(counts["search"]["facets"]["kind"].to_string().contains("outdoor"), "{counts}");
        let wrong = find(json!({ "q": "mugs", "filter": { "knid": "kitchen" } }));
        assert!(wrong["error"].as_str().unwrap().contains("did you mean `kind`"), "{wrong}");
        // In the order in which they were written, not that of the alphabet.
        let two = r#"{"schema":{"fields":{"z":"title","a":"title"}},"docs":[{"id":1,"z":"red","a":"mug"}]}"#;
        assert_eq!(ask(open, two), json!({ "ok": true, "count": 1 }));
        for (words, count) in [("red mug", 1), ("mug red", 0)] {
            let question = json!({ "q": format!("\"{words}\""), "highlight": true }).to_string();
            let found = ask(search, &question);
            assert_eq!(found["search"]["total_hits"], count, "{found}");
            if count == 1 {
                let title = &found["search"]["hits"][0]["highlighted_title"];
                assert!(title.as_str().unwrap().starts_with("<mark>red"), "{found}");
            }
        }
        INDEX.set(None);
        let dir = std::env::temp_dir().join(format!("talon_live_example_{}", std::process::id()));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
