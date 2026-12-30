//! The engine in a browser, with an index in memory. `packages/talonsearch/src/browser/wasm-engine.ts` calls it:
//!
//! 1. `room(bytes)` gives a place for the question. Write it there as UTF-8.
//! 2. `open()` takes the settings of an index, or nothing for one without settings, and puts an empty index
//!    in place of the one before. `run()` takes a command of `talonsearch_core::command`, and `search_ids()`
//!    a request for IDs.
//! 3. Each gives the place of the answer, and `answer_bytes()` its length. It stays until the next call.
//!
//! Nothing here can store anything. So the page gets what a write has changed, to store it: `note()` before
//! the write, and `changes()` after it until it answers nothing. Each answer is a command that makes these
//! changes in another index.
//!
//! It has one index. A page makes an instance of the module for each.
#![cfg(any(target_family = "wasm", test))]

#[cfg(target_family = "wasm")]
use rustc_hash::FxHashSet;
use serde_json::json;
use std::cell::{Cell, RefCell};
#[cfg(target_family = "wasm")]
use std::sync::Arc;
use talonsearch_core::{command, spelling_hint, IndexSchema, TalonEngine};
#[cfg(target_family = "wasm")]
use talonsearch_core::{DocInput, Mapped};

/// About how much text of documents a command of `changes` has.
#[cfg(target_family = "wasm")]
const CHANGES_BYTES: usize = 1 << 20;
/// A larger question gives its memory back.
const KEPT_BYTES: usize = 1 << 20;

#[cfg(target_family = "wasm")]
type Docs = Vec<Arc<DocInput>>;

/// What the index had before a write.
#[cfg(target_family = "wasm")]
#[derive(Default)]
struct Noted {
    slots: usize,
    docs: Docs,
}

/// What a write changed and `changes` has not given yet.
#[cfg(target_family = "wasm")]
struct Changed {
    docs: Docs,
    deleted: Docs,
}

thread_local! {
    static QUESTION: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static ANSWER: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
    static INDEX: RefCell<Option<TalonEngine>> = const { RefCell::new(None) };
    #[cfg(target_family = "wasm")]
    static NOTED: Cell<Option<Noted>> = const { Cell::new(None) };
    #[cfg(target_family = "wasm")]
    static CHANGED: RefCell<Option<Changed>> = const { RefCell::new(None) };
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
    answer(|schema| {
        let schema = if schema.is_empty() {
            Ok(IndexSchema::default())
        } else {
            serde_json::from_str(schema).map_err(|e| e.to_string())
        };
        let index = schema.and_then(|s| new_index(s).map_err(|e| e.to_string()));
        match index {
            Ok(index) => {
                INDEX.set(Some(index));
                #[cfg(target_family = "wasm")]
                NOTED.set(None);
                #[cfg(target_family = "wasm")]
                CHANGED.set(None);
                br#"{"ok":true}"#.to_vec()
            }
            Err(e) => {
                let error = spelling_hint(&e).unwrap_or(e);
                let answer = json!({ "ok": false, "code": "invalid_request", "error": error });
                answer.to_string().into_bytes()
            }
        }
    })
}

#[cfg_attr(target_family = "wasm", no_mangle)]
#[cfg_attr(target_family = "wasm", expect(unsafe_code, reason = "a function for the page"))]
pub extern "C" fn run() -> *const u8 {
    answer(|question| {
        with_index(|index| command::run(index, index.mapper().for_javascript(), question))
            .unwrap_or_else(|| command::failed("there is no index yet"))
    })
}

/// The answer is what [`command::search_ids`] packs, low byte first.
#[cfg_attr(target_family = "wasm", no_mangle)]
#[cfg_attr(target_family = "wasm", expect(unsafe_code, reason = "a function for the page"))]
pub extern "C" fn search_ids() -> *const u8 {
    answer(|question| {
        let ids = with_index(|index| {
            command::search_ids(index, index.mapper().for_javascript(), question)
        });
        ids.unwrap_or_default().into_iter().flat_map(u64::to_le_bytes).collect()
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

/// How many documents can be found.
#[cfg_attr(target_family = "wasm", no_mangle)]
#[cfg_attr(target_family = "wasm", expect(unsafe_code, reason = "a function for the page"))]
pub extern "C" fn documents() -> usize {
    with_index(|index| index.sizes().documents).unwrap_or(0)
}

/// How many documents take memory, with those that were replaced or deleted.
#[cfg(target_family = "wasm")]
#[cfg_attr(target_family = "wasm", no_mangle)]
#[cfg_attr(target_family = "wasm", expect(unsafe_code, reason = "a function for the page"))]
pub extern "C" fn slots() -> usize {
    with_index(TalonEngine::memory_slots).unwrap_or(0)
}

/// Notes what the index has now. With `deleted`, `changes` tells the deleted documents too, which takes a
/// moment for each document of the index.
#[cfg(target_family = "wasm")]
#[cfg_attr(target_family = "wasm", no_mangle)]
#[cfg_attr(target_family = "wasm", expect(unsafe_code, reason = "a function for the page"))]
pub extern "C" fn note(deleted: bool) {
    CHANGED.set(None);
    NOTED.set(with_index(|index| Noted {
        slots: index.memory_slots(),
        docs: if deleted { index.memory_docs(0) } else { Vec::new() },
    }));
}

/// Clears any pending `note` or in-progress `changes` stream so the next `changes` starts from slot 0.
#[cfg(target_family = "wasm")]
#[cfg_attr(target_family = "wasm", no_mangle)]
#[cfg_attr(target_family = "wasm", expect(unsafe_code, reason = "a function for the page"))]
pub extern "C" fn clear_changes() {
    NOTED.set(None);
    CHANGED.set(None);
}

/// Without a `note()` before, the changes are all documents of the index. An empty answer ends them.
#[cfg(target_family = "wasm")]
#[cfg_attr(target_family = "wasm", no_mangle)]
#[cfg_attr(target_family = "wasm", expect(unsafe_code, reason = "a function for the page"))]
pub extern "C" fn changes() -> *const u8 {
    answer(|_| {
        with_index(|index| {
            CHANGED.with_borrow_mut(|changed| {
                let left = changed.get_or_insert_with(|| {
                    let before = NOTED.take().unwrap_or_default();
                    let docs = index.memory_docs(before.slots);
                    let mut deleted = before.docs;
                    if !deleted.is_empty() {
                        let live = index.memory_docs(0);
                        let live: FxHashSet<u64> = live.iter().map(|d| d.id).collect();
                        deleted.retain(|d| !live.contains(&d.id));
                    }
                    Changed { docs, deleted }
                });
                let next = next_changes(index, left);
                if next.is_empty() {
                    *changed = None;
                }
                next
            })
        })
        .unwrap_or_default()
    })
}

/// A command with the next of these documents, which it takes from `left`.
#[cfg(target_family = "wasm")]
fn next_changes(index: &TalonEngine, left: &mut Changed) -> Vec<u8> {
    if !left.deleted.is_empty() {
        let id = |d: Arc<DocInput>| if d.key.is_empty() { json!(d.id) } else { json!(d.key) };
        let ids: Vec<_> = left.deleted.drain(..).map(id).collect();
        return json!({ "op": "delete", "ids": ids }).to_string().into_bytes();
    }
    let mut out = br#"{"op":"upsert","docs":["#.to_vec();
    let start = out.len();
    let mut taken = 0;
    for doc in &left.docs {
        if out.len() >= CHANGES_BYTES {
            break;
        }
        let doc = Mapped { mapper: Arc::clone(index.mapper()), inner: &**doc };
        // Into memory, and the engine has read these values from JSON.
        let _ = serde_json::to_writer(&mut out, &doc);
        out.push(b',');
        taken += 1;
    }
    left.docs.drain(..taken);
    if out.len() == start {
        return Vec::new();
    }
    out.pop();
    out.extend_from_slice(b"]}");
    out
}

fn with_index<T>(read: impl FnOnce(&TalonEngine) -> T) -> Option<T> {
    INDEX.with_borrow(|index| index.as_ref().map(read))
}

fn answer(work: impl FnOnce(&str) -> Vec<u8>) -> *const u8 {
    // The answer before this one is not needed any more, and can be large.
    ANSWER.set(Vec::new());
    let answer = QUESTION.with_borrow_mut(|question| {
        let answer = match std::str::from_utf8(question) {
            Ok(question) => work(question),
            Err(e) => command::failed(e),
        };
        if question.capacity() > KEPT_BYTES {
            *question = Vec::new();
        }
        answer
    });
    let place = answer.as_ptr();
    ANSWER.set(answer);
    place
}

#[cfg(target_family = "wasm")]
fn new_index(schema: IndexSchema) -> std::io::Result<TalonEngine> {
    TalonEngine::in_memory(schema)
}

/// Only a web page has one in memory.
#[cfg(not(target_family = "wasm"))]
fn new_index(schema: IndexSchema) -> std::io::Result<TalonEngine> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("talon_live_example_{}_{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    TalonEngine::create_empty(&dir, schema)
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
        assert_eq!(ask(open, &part("schema").to_string()), json!({ "ok": true }));
        let given = json!({ "op": "upsert", "docs": part("docs") });
        assert_eq!(ask(run, &given.to_string()), json!({ "ok": true, "count": 5 }));
        let find = |asked: Value| {
            let mut all = json!({ "op": "search", "highlight": true, "include_docs": true });
            all.as_object_mut().unwrap().extend(asked.as_object().unwrap().clone());
            ask(run, &all.to_string())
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
        assert_eq!(ids(json!({ "q": "blankte", "allow_typos": true })), [3]);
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
        assert_eq!(ask(open, r#"{"fields":{"z":"title","a":"title"}}"#), json!({ "ok": true }));
        let two = r#"{"op":"upsert","docs":[{"id":1,"z":"red","a":"mug"}]}"#;
        assert_eq!(ask(run, two), json!({ "ok": true, "count": 1 }));
        for (words, count) in [("red mug", 1), ("mug red", 0)] {
            let question =
                json!({ "op": "search", "q": format!("\"{words}\""), "highlight": true })
                    .to_string();
            let found = ask(run, &question);
            assert_eq!(found["search"]["total_hits"], count, "{found}");
            if count == 1 {
                let title = &found["search"]["hits"][0]["highlighted_title"];
                assert!(title.as_str().unwrap().starts_with("<mark>red"), "{found}");
            }
        }
        INDEX.set(None);
    }

    #[test]
    fn non_english_language_respects_all_stemmers_feature() {
        let answer = ask(open, r#"{"language":"german"}"#);
        if cfg!(feature = "all-stemmers") {
            assert_eq!(answer, json!({ "ok": true }));
            INDEX.set(None);
        } else {
            assert_eq!(answer["ok"], json!(false));
            assert_eq!(answer["code"], json!("invalid_request"));
            assert!(
                answer["error"].as_str().unwrap_or("").contains("English-only build"),
                "{answer}"
            );
        }
    }
}
