//! The engine in a web page, with an index in memory. Everything goes in and out as JSON:
//!
//! 1. `room(bytes)` gives a place for the question. Write it there as UTF-8.
//! 2. `open()` takes `{"schema": {...}, "docs": [...]}` and puts these documents in place of all others.
//!    `search()` takes the body of `POST /indexes/:name/search`.
//! 3. Both give the place of the answer, and `answer_bytes()` its length. It is
//!    `{"ok": true, ...}` or `{"ok": false, "error": "..."}`, and stays until the next call.
//!
//! It has one index. A page with several examples makes an instance of the module for each.
#![cfg(target_family = "wasm")]

use serde::Deserialize;
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use talonsearch_core::{
    read_json, spelling_hint, write_answer, IndexSchema, SearchBody, TalonEngine,
};

thread_local! {
    static QUESTION: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static ANSWER: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
    static INDEX: RefCell<Option<TalonEngine>> = const { RefCell::new(None) };
}

#[no_mangle]
#[expect(unsafe_code, reason = "a function for the page")]
pub extern "C" fn room(bytes: usize) -> *mut u8 {
    QUESTION.with_borrow_mut(|question| {
        question.clear();
        question.resize(bytes, 0);
        question.as_mut_ptr()
    })
}

#[no_mangle]
#[expect(unsafe_code, reason = "a function for the page")]
pub extern "C" fn open() -> *const u8 {
    answer(|question| {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wanted {
            #[serde(default)]
            schema: IndexSchema,
            docs: Value,
        }
        let wanted = read_json(question).map_err(|e| e.to_string())?;
        let Wanted { schema, docs } = serde_json::from_value(wanted).map_err(|e| why(&e))?;
        let index = TalonEngine::in_memory(schema).map_err(|e| e.to_string())?;
        let docs = index.mapper().for_javascript().docs_from_value(docs)?;
        let count = index.upsert_batch_live(docs).map_err(|e| e.to_string())?;
        INDEX.set(Some(index));
        Ok(json!({ "ok": true, "count": count }).to_string().into_bytes())
    })
}

#[no_mangle]
#[expect(unsafe_code, reason = "a function for the page")]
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

#[no_mangle]
#[expect(unsafe_code, reason = "a function for the page")]
pub extern "C" fn answer_bytes() -> usize {
    let answer = ANSWER.take();
    let bytes = answer.len();
    ANSWER.set(answer);
    bytes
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
