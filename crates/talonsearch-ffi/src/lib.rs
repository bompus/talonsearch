#[cfg(any(target_os = "android", test))]
mod jni;
#[cfg(not(target_os = "android"))]
mod napi;
#[cfg(not(target_os = "android"))]
pub use napi::napi_register_module_v1;

use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use talonsearch_core::command::{self, run_search_fast, FAST_MAX_LIMIT};
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::{default_threads, pack_json, DocMapper, TalonEngine};

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[global_allocator]
static GLOBAL: bun_malloc::Global = bun_malloc::Global;

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

pub(crate) fn set_last_error(msg: impl ToString) {
    let clean = msg.to_string().replace('\0', " ");
    LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = CString::new(clean).ok();
    });
}

pub(crate) fn clear_last_error() {
    LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

pub(crate) fn take_last_error_string() -> Option<String> {
    LAST_ERROR.with(|cell| cell.borrow().as_ref().map(|c| c.to_string_lossy().into_owned()))
}

/// Returns a static NUL-terminated build version string (`"<semver>+<git_sha>"`).
/// The returned pointer is valid for the lifetime of the library and must NOT be freed.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub extern "C" fn talon_version() -> *const c_char {
    talonsearch_core::BUILD_VERSION_Z.as_ptr().cast::<c_char>()
}

/// Returns a static NUL-terminated JSON object (`{"version","git_sha","build_version"}`).
/// The returned pointer is valid for the lifetime of the library and must NOT be freed.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub extern "C" fn talon_build_info() -> *const c_char {
    talonsearch_core::BUILD_INFO_JSON_Z.as_ptr().cast::<c_char>()
}

/// Returns a pointer to the last FFI error string on the current thread, or null if none.
/// The pointer stays valid until the next `talon_*` call on the same thread.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub extern "C" fn talon_last_error() -> *const c_char {
    LAST_ERROR.with(|cell| match cell.borrow().as_ref() {
        Some(cstr) => cstr.as_ptr(),
        None => std::ptr::null(),
    })
}

/// Whether the program around this library is JavaScript, which rounds large numbers before it sends them.
pub(crate) static JAVASCRIPT: AtomicBool = AtomicBool::new(false);

/// Reads what the caller sends. All commands get their mapper here.
fn caller_mapper(mapper: &Arc<DocMapper>) -> &Arc<DocMapper> {
    if JAVASCRIPT.load(Ordering::Relaxed) {
        mapper.for_javascript()
    } else {
        mapper
    }
}

/// Says once that all commands come from JavaScript. Node.js needs no such call.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub extern "C" fn talon_from_javascript() {
    JAVASCRIPT.store(true, Ordering::Relaxed);
}

pub(crate) fn exec_json(engine: &TalonEngine, raw: &str) -> Vec<u8> {
    command::run(engine, caller_mapper(engine.mapper()), raw)
}

pub(crate) fn search_ids_packed(engine: &TalonEngine, raw: &str) -> Vec<u64> {
    command::search_ids(engine, caller_mapper(engine.mapper()), raw)
}

pub(crate) fn parse_schema_str(raw: Option<&str>) -> Result<IndexSchema, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(IndexSchema::default());
    };
    serde_json::from_str(s).map_err(|e| format!("invalid schema JSON: {e}"))
}

#[expect(unsafe_code, reason = "C-ABI helper converting nullable NUL-terminated UTF-8 pointer")]
unsafe fn cstr_strict<'a>(p: *const c_char) -> Result<Option<&'a str>, &'static str> {
    if p.is_null() {
        return Ok(None);
    }
    CStr::from_ptr(p).to_str().map(Some).map_err(|_| "invalid UTF-8 string")
}

#[expect(unsafe_code, reason = "C-ABI helper converting required NUL-terminated UTF-8 pointer")]
unsafe fn cstr_non_empty<'a>(p: *const c_char) -> Option<&'a str> {
    cstr_strict(p).ok().flatten().filter(|s| !s.is_empty())
}

/// Only Bun's allocator has memory to give back for each thread.
pub(crate) fn set_memory_sweep() {
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    talonsearch_core::set_memory_sweep(bun_malloc::mi_on_thread_idle);
}

fn box_or_null(res: std::io::Result<TalonEngine>) -> *mut TalonEngine {
    match res {
        Ok(eng) => {
            set_memory_sweep();
            clear_last_error();
            Box::into_raw(Box::new(eng))
        }
        Err(e) => {
            set_last_error(e);
            std::ptr::null_mut()
        }
    }
}

fn catch_ptr(f: impl FnOnce() -> *mut TalonEngine) -> *mut TalonEngine {
    if let Ok(ptr) = catch_unwind(AssertUnwindSafe(f)) {
        ptr
    } else {
        set_last_error("internal panic inside talonsearch-ffi");
        std::ptr::null_mut()
    }
}

/// Create a brand-new empty index at `index_dir` (fails if one already exists).
///
/// # Safety
/// `index_dir` must be a valid NUL-terminated UTF-8 string; `schema_json` may be null or valid UTF-8.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_create_empty(
    index_dir: *const c_char,
    schema_json: *const c_char,
) -> *mut TalonEngine {
    catch_ptr(|| {
        let Some(dir) = cstr_non_empty(index_dir) else {
            set_last_error("index_dir must be a non-empty UTF-8 string");
            return std::ptr::null_mut();
        };
        let schema = match parse_c_schema(schema_json) {
            Ok(s) => s,
            Err(e) => {
                set_last_error(e);
                return std::ptr::null_mut();
            }
        };
        box_or_null(TalonEngine::create_empty(Path::new(dir), schema))
    })
}

#[expect(unsafe_code, reason = "validates raw C-ABI schema JSON string")]
unsafe fn parse_c_schema(schema_json: *const c_char) -> Result<IndexSchema, String> {
    let raw = cstr_strict(schema_json)?;
    parse_schema_str(raw)
}

/// Open an existing index at `index_dir` or create a new empty one if absent.
///
/// # Safety
/// `index_dir` must be a valid NUL-terminated UTF-8 string; `schema_json` may be null or valid UTF-8.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_open_or_create(
    index_dir: *const c_char,
    schema_json: *const c_char,
) -> *mut TalonEngine {
    catch_ptr(|| {
        let Some(dir) = cstr_non_empty(index_dir) else {
            set_last_error("index_dir must be a non-empty UTF-8 string");
            return std::ptr::null_mut();
        };
        let schema = match parse_c_schema(schema_json) {
            Ok(s) => s,
            Err(e) => {
                set_last_error(e);
                return std::ptr::null_mut();
            }
        };
        box_or_null(TalonEngine::open_or_create(Path::new(dir), schema))
    })
}

/// Build a segment from `jsonl_path` into `index_dir` and return an open read-write handle.
///
/// # Safety
/// `jsonl_path` and `index_dir` must be valid NUL-terminated UTF-8 strings; `schema_json` may be null or valid UTF-8.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_build_and_open(
    jsonl_path: *const c_char,
    index_dir: *const c_char,
    schema_json: *const c_char,
    threads: u32,
) -> *mut TalonEngine {
    catch_ptr(|| {
        let (Some(jsonl), Some(dir)) = (cstr_non_empty(jsonl_path), cstr_non_empty(index_dir))
        else {
            set_last_error("jsonl_path and index_dir must be non-empty UTF-8 strings");
            return std::ptr::null_mut();
        };
        let schema = match parse_c_schema(schema_json) {
            Ok(s) => s,
            Err(e) => {
                set_last_error(e);
                return std::ptr::null_mut();
            }
        };
        let t = if threads == 0 { default_threads() } else { threads as usize };
        box_or_null(
            TalonEngine::build_and_open_with_schema(Path::new(jsonl), Path::new(dir), schema, t)
                .map(|(eng, _)| eng),
        )
    })
}

/// Open an existing index at `index_dir` in single-writer read-write mode.
///
/// # Safety
/// `index_dir` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_open(index_dir: *const c_char) -> *mut TalonEngine {
    catch_ptr(|| {
        let Some(dir) = cstr_non_empty(index_dir) else {
            set_last_error("index_dir must be a non-empty UTF-8 string");
            return std::ptr::null_mut();
        };
        box_or_null(TalonEngine::open(Path::new(dir)))
    })
}

/// Build an index of an earlier format again from its own texts, if it has one, and open it as `talon_open`
/// does. This can take minutes for a large index.
///
/// # Safety
/// `index_dir` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_upgrade(index_dir: *const c_char) -> *mut TalonEngine {
    catch_ptr(|| {
        let Some(dir) = cstr_non_empty(index_dir) else {
            set_last_error("index_dir must be a non-empty UTF-8 string");
            return std::ptr::null_mut();
        };
        let opened = TalonEngine::open_upgraded(Path::new(dir), |_| ());
        box_or_null(opened.map(|(engine, _)| engine))
    })
}

/// Open an existing index at `index_dir` in zero-IPC `read_only_live` shared-memory mode.
///
/// # Safety
/// `index_dir` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_open_read_only_live(index_dir: *const c_char) -> *mut TalonEngine {
    catch_ptr(|| {
        let Some(dir) = cstr_non_empty(index_dir) else {
            set_last_error("index_dir must be a non-empty UTF-8 string");
            return std::ptr::null_mut();
        };
        box_or_null(TalonEngine::open_read_only_live(Path::new(dir)))
    })
}

fn refusal(why: &str) -> String {
    String::from_utf8(command::failed(why)).unwrap_or_default()
}

/// When its arguments change, so does its name. A client and a library that do not fit then fail while the client
/// loads the library, and not in a call.
///
/// Zero-JSON binary search fast path writing top-K `(id, score)` directly into caller-owned
/// buffers (`out_ids`, `out_scores`, `out_total`). Returns hit count written (up to `limit`). `flags` adds up
/// 1 for the exact total, 2 for the bonus of words close together, and 4 to search only `customer`. Any other
/// filter comes as JSON in `filter`, which can be null. After an error it returns 0, and `talon_last_error` has the
/// JSON that [`talon_exec_json`] would answer.
///
/// # Safety
/// `handle` must be live; `query` and `filter` must be valid NUL-terminated UTF-8; `out_ids` and `out_scores` must have
/// capacity >= `limit`; `out_total` must be valid for writing one `u64`.
#[no_mangle]
#[expect(unsafe_code, reason = "zero-JSON C-ABI fast path writes directly to caller typed arrays")]
pub unsafe extern "C" fn talon_search_filtered(
    handle: *mut TalonEngine,
    query: *const c_char,
    limit: u32,
    flags: u32,
    customer: u32,
    filter: *const c_char,
    out_ids: *mut u64,
    out_scores: *mut f32,
    out_total: *mut u64,
) -> u32 {
    if !out_total.is_null() {
        *out_total = 0;
    }
    if handle.is_null()
        || query.is_null()
        || (limit > 0 && (out_ids.is_null() || out_scores.is_null()))
        || out_total.is_null()
    {
        set_last_error(refusal("null pointer passed to talon_search_filtered"));
        return 0;
    }
    if let Ok(n) = catch_unwind(AssertUnwindSafe(|| {
        let q_str = match cstr_strict(query) {
            Ok(Some(s)) => s,
            Ok(None) => {
                clear_last_error();
                return 0;
            }
            Err(e) => {
                set_last_error(refusal(e));
                return 0;
            }
        };
        let filter = match cstr_strict(filter) {
            Ok(filter) => filter,
            Err(e) => {
                set_last_error(refusal(e));
                return 0;
            }
        };
        let lim = (limit as usize).min(FAST_MAX_LIMIT);
        let ids_slice =
            if lim == 0 { &mut [] } else { std::slice::from_raw_parts_mut(out_ids, lim) };
        let scores_slice =
            if lim == 0 { &mut [] } else { std::slice::from_raw_parts_mut(out_scores, lim) };
        clear_last_error();
        run_search_fast(
            &*handle,
            caller_mapper,
            q_str,
            limit,
            flags,
            customer,
            filter,
            ids_slice,
            scores_slice,
            &mut *out_total,
        )
        .unwrap_or_else(|e| {
            set_last_error(e);
            0
        })
    })) {
        n
    } else {
        *out_total = 0;
        set_last_error(refusal("internal panic inside talon_search_filtered"));
        0
    }
}

/// Runs a command on `count` indexes, which are read from their handles only if a search takes so many.
pub(crate) fn exec_several<'a>(
    count: usize,
    engines: impl FnOnce() -> Result<Vec<&'a TalonEngine>, String>,
    raw: &str,
) -> Vec<u8> {
    command::run_on_several(count, engines, caller_mapper, raw)
}

/// Searches several indexes as if they were one, or completes a word from all of them. `cmd_json` is an
/// object with `op`, which is `search` or `complete`, `indexes`, a list with a name for each of the
/// `count` handles in their order, and the other fields of `POST /search` or `POST /complete`. Returns
/// what `talon_exec_json` returns. Each hit has the name of its index in `index`.
///
/// # Safety
/// `handles` must be valid for reading `count` live pointers returned by `talon_*`, and `cmd_json` a valid
/// NUL-terminated UTF-8 string. Free the returned pointer with `talon_free_str`.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_exec_json_several(
    handles: *const *mut TalonEngine,
    count: u32,
    cmd_json: *const c_char,
) -> *mut c_char {
    if handles.is_null() || cmd_json.is_null() {
        set_last_error("null pointer passed to talon_exec_json_several");
        return std::ptr::null_mut();
    }
    let answer = catch_unwind(AssertUnwindSafe(|| {
        let engines = || {
            let handles = std::slice::from_raw_parts(handles, count as usize);
            let engines = handles.iter().map(|h| h.as_ref()).collect::<Option<Vec<_>>>();
            engines.ok_or_else(|| "one of the handles is null".to_owned())
        };
        match cstr_strict(cmd_json) {
            Ok(raw) => exec_several(count as usize, engines, raw.unwrap_or("")),
            Err(e) => command::failed(e),
        }
    }));
    let s = answer.unwrap_or_else(|_| {
        br#"{"ok":false,"error":"internal panic inside talon_exec_json_several"}"#.to_vec()
    });
    CString::new(s).unwrap_or_else(|_| c"{\"ok\":false}".to_owned()).into_raw()
}

/// Execute a JSON command against `handle` and return a heap-allocated NUL-terminated JSON string.
///
/// # Safety
/// `handle` must be a live pointer returned by `talon_*`; `cmd_json` must be a valid NUL-terminated UTF-8 string.
/// Free the returned pointer with `talon_free_str`.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_exec_json(
    handle: *mut TalonEngine,
    cmd_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() || cmd_json.is_null() {
        set_last_error("null pointer passed to talon_exec_json");
        return std::ptr::null_mut();
    }
    let s = match catch_unwind(AssertUnwindSafe(|| match cstr_strict(cmd_json) {
        Ok(Some(raw)) => exec_json(&*handle, raw),
        Ok(None) => command::failed("empty command JSON"),
        Err(e) => command::failed(e),
    })) {
        Ok(s) => s,
        Err(_) => br#"{"ok":false,"error":"internal panic inside talon_exec_json"}"#.to_vec(),
    };
    CString::new(s).unwrap_or_else(|_| CString::new("{\"ok\":false}").unwrap()).into_raw()
}

/// Free a string previously returned by `talon_exec_json`.
///
/// # Safety
/// `ptr` must be null or a pointer returned by `talon_exec_json` that has not already been freed.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI string free")]
pub unsafe extern "C" fn talon_free_str(ptr: *mut c_char) {
    if !ptr.is_null() {
        drop(CString::from_raw(ptr));
    }
}

/// Finds the IDs of all documents that a search matches. `request_json` has `q` or `query`, and may have
/// `filter`, `exclude_terms`, `field_weights`, `allow_typos`, `strict_syntax` and `limit`.
///
/// Returns `out_len` numbers. The first says how many bytes of JSON follow, which end at a whole number of
/// 8 bytes: `{"total_hits":3}` and then the IDs, one number each, in rising order. With text IDs the JSON
/// has them, in `ids`, and nothing follows. After an error it is `{"ok":false,"code":"...","error":"..."}`.
/// Null only when a pointer is null or the engine panicked; `talon_last_error` says which.
///
/// # Safety
/// `handle` must be a live pointer returned by `talon_*`, `request_json` a valid NUL-terminated UTF-8
/// string, and `out_len` valid for writing one `u64`. Free the result with `talon_free_ids`.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_search_ids(
    handle: *mut TalonEngine,
    request_json: *const c_char,
    out_len: *mut u64,
) -> *mut u64 {
    if !out_len.is_null() {
        *out_len = 0;
    }
    if handle.is_null() || request_json.is_null() || out_len.is_null() {
        set_last_error("null pointer passed to talon_search_ids");
        return std::ptr::null_mut();
    }
    let found = catch_unwind(AssertUnwindSafe(|| match cstr_strict(request_json) {
        Ok(raw) => search_ids_packed(&*handle, raw.unwrap_or("")),
        Err(e) => pack_json(command::failed(e)),
    }));
    let Ok(found) = found else {
        set_last_error("internal panic inside talon_search_ids");
        return std::ptr::null_mut();
    };
    clear_last_error();
    let found = found.into_boxed_slice();
    *out_len = found.len() as u64;
    Box::into_raw(found).cast::<u64>()
}

/// Free what `talon_search_ids` returned, with the length that it gave.
///
/// # Safety
/// `ids` must be null or a pointer returned by `talon_search_ids` that has not been freed, and `len` its
/// length.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI array free")]
pub unsafe extern "C" fn talon_free_ids(ids: *mut u64, len: u64) {
    if !ids.is_null() {
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ids, len as usize)));
    }
}

/// Close and free an engine handle returned by `talon_*`.
///
/// # Safety
/// `handle` must be null or a live pointer returned by `talon_*` that has not already been closed.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI handle close")]
pub unsafe extern "C" fn talon_close(handle: *mut TalonEngine) {
    if !handle.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(Box::from_raw(handle));
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use talonsearch_core::DocInput;

    /// Every command, on an index without settings and on one with them, which are read in two ways.
    #[test]
    fn a_command_with_a_field_that_it_does_not_know_does_nothing() {
        let dir = std::env::temp_dir().join(format!("talon_ffi_unknown_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (name, schema) in
            [("plain", "{}"), ("own", r#"{"fields":{"title":"title","state":"filter"}}"#)]
        {
            let schema = parse_schema_str(Some(schema)).unwrap();
            let engine = TalonEngine::create_empty(&dir.join(name), schema).unwrap();
            let ask = |command: &str| -> Value {
                serde_json::from_slice(&exec_json(&engine, command)).unwrap()
            };
            let docs = r#"{"op":"upsert","docs":[{"id":1,"title":"mug"},{"id":2,"title":"mug"}]}"#;
            assert_eq!(ask(docs)["count"], 2);
            let begun = ask(r#"{"op":"sync_begin"}"#);
            let id = begun["sync_id"].as_str().unwrap();
            let commands: Vec<(&str, String, &str, &str)> = vec![
                ("search", r#""q":"mug""#.into(), "filtr", "filter"),
                ("complete", r#""q":"mu""#.into(), "filtr", "filter"),
                ("upsert", r#""docs":[{"id":3}]"#.into(), "dosc", "doc"),
                ("update", r#""docs":[{"id":1,"title":"cup"}]"#.into(), "chnges", "changes"),
                ("update", r#""id":1,"changes":{"title":"cup"}"#.into(), "change", "changes"),
                ("sync_begin", r#""filter":{}"#.into(), "fitler", "filter"),
                ("sync_begin", String::new(), "scope", ""),
                ("sync_put", format!(r#""sync_id":"{id}","docs":[{{"id":1}}]"#), "sync", ""),
                ("sync_commit", format!(r#""sync_id":"{id}""#), "allow_emtpy", "allow_empty"),
                ("sync_abort", format!(r#""sync_id":"{id}""#), "sync_ids", "sync_id"),
                ("delete", r#""ids":[1]"#.into(), "idz", ""),
                ("get_doc", r#""id":1"#.into(), "document", ""),
                ("get_docs", r#""ids":[1]"#.into(), "documents", ""),
                ("persist", String::new(), "threads", ""),
                ("flush_l0", String::new(), "thread", "threads"),
                ("compact", String::new(), "thread", "threads"),
                ("write_bundle", r#""path":"unused.tsb""#.into(), "pth", "path"),
                ("stats", String::new(), "full", ""),
            ];
            for (op, rest, bad, near) in &commands {
                let comma = if rest.is_empty() { "" } else { "," };
                let said = ask(&format!(r#"{{"op":"{op}"{comma}{rest},"{bad}":true}}"#));
                assert_eq!(said["code"], "invalid_request", "{name}, {op}: {said}");
                let why = said["error"].as_str().unwrap();
                assert!(why.starts_with(&format!("unknown field `{bad}`")), "{name}, {op}: {why}");
                assert!(
                    near.is_empty() || why.contains(&format!("did you mean `{near}`?")),
                    "{name}, {op}: {why}"
                );
            }
            // The variants of the enum, so that a new command has to be in the table.
            let all = ask(r#"{"op":"none"}"#)["error"].as_str().unwrap().to_owned();
            let known = all.split('`').skip(3).step_by(2).chain(["update", "sync_begin"]);
            for op in known {
                assert!(commands.iter().any(|c| c.0 == op), "{op} is not tested");
            }
            assert!(all.contains("sync_put"), "{all}");
            for (op, rest) in
                [("search", r#""q":"mug""#), ("complete", r#""q":"mu""#), ("sync_begin", "")]
            {
                let comma = if rest.is_empty() { "" } else { "," };
                let said = ask(&format!(r#"{{"op":"{op}"{comma}{rest},"filter":null}}"#));
                let why = said["error"].as_str().unwrap_or_default();
                assert!(
                    why.starts_with("`filter` must be an object, not null"),
                    "{name}, {op}: {said}"
                );
            }
            for (op, rest) in [
                ("upsert", r#""doc":{"id":3},"docs":[{"id":4}]"#),
                ("upsert", r#""doc":null,"docs":[{"id":4}]"#),
                ("upsert", r#""doc":{"id":3},"docs":null"#),
                ("delete", r#""id":1,"ids":[2]"#),
                ("delete", r#""id":null,"ids":[1]"#),
                ("delete", r#""id":1,"ids":null"#),
                ("update", r#""id":1,"changes":{},"docs":[]"#),
            ] {
                let why = ask(&format!(r#"{{"op":"{op}",{rest}}}"#));
                assert_eq!(why["code"], "invalid_request", "{name}, {op}, {rest}: {why}");
                assert!(why["error"].as_str().unwrap().contains("not both"), "{name}, {op}: {why}");
            }
            // A tenant that got lost on the way must not become all of them.
            for filter in ["null", "[]", "7"] {
                let said = ask(&format!(r#"{{"op":"sync_begin","filter":{filter}}}"#));
                assert_eq!(said["code"], "invalid_request", "{name}, {filter}: {said}");
            }
            let found: Vec<u64> = search_ids_packed(&engine, r#"{"q":"mug","filtr":{}}"#);
            let bytes: Vec<u8> = found.iter().flat_map(|w| w.to_le_bytes()).collect();
            assert!(String::from_utf8_lossy(&bytes).contains("did you mean `filter`?"));
            // The sync that was open is still that one, and nothing was written or deleted.
            assert_eq!(ask(&format!(r#"{{"op":"sync_abort","sync_id":"{id}"}}"#))["ok"], true);
            let left = ask(r#"{"op":"get_docs","ids":[1,2,3,4]}"#)["docs"].to_string();
            assert_eq!(left.matches("mug").count(), 2, "{left}");
            assert_eq!(engine.sizes().documents, 2);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_plain_index_refuses_the_inner_form_of_own_filters() {
        let dir = std::env::temp_dir().join(format!("talon_ffi_own_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        for (filter, name) in [
            (r#"{"own":[]}"#, "`own`"),
            (r#"{"by":7}"#, "`by`"),
            (r#"{"filter":{}}"#, "`filter`"),
            (r#"{"filter":{"brand":"Acme"}}"#, "`filter`"),
        ] {
            for command in
                [r#""op":"search","q":"*""#, r#""op":"complete","q":"a""#, r#""op":"sync_begin""#]
            {
                let command = format!(r#"{{{command},"filter":{filter}}}"#);
                let said = String::from_utf8(exec_json(&engine, &command)).unwrap();
                assert!(said.contains(r#""ok":false"#) && said.contains(name), "{said}");
            }
            let packed = search_ids_packed(&engine, &format!(r#"{{"q":"*","filter":{filter}}}"#));
            let said: Vec<u8> = packed.into_iter().flat_map(u64::to_le_bytes).collect();
            let said = String::from_utf8_lossy(&said);
            assert!(said.contains(r#""ok":false"#) && said.contains(name), "{said}");
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whatever the order of the fields and the space between them.
    #[test]
    fn a_number_with_too_many_digits_is_refused_in_every_command() {
        let dir = std::env::temp_dir().join(format!("talon_ffi_digits_{}", std::process::id()));
        for schema in ["{}", r#"{"fields":{"title":"title"}}"#] {
            let _ = std::fs::remove_dir_all(&dir);
            let schema = parse_schema_str(Some(schema)).unwrap();
            let engine = TalonEngine::create_empty(&dir, schema).unwrap();
            let docs = r#"{"op":"upsert","docs":[{"id":1704067200,"title":"mug"}]}"#;
            assert!(exec_json(&engine, docs).starts_with(br#"{"ok":true"#));
            for command in [
                r#"{"op":"search","q":"*","sort":"id","after":[N]}"#,
                r#"{ "op": "search", "q": "*", "sort": "id", "after": [N] }"#,
                r#"{"after":[N],"sort":["id"],"q":"*","op":"search"}"#,
                r#"{"q":"mu","limit":N,"op":"complete"}"#,
                r#"{"op":"get_doc","id":N}"#,
                r#"{"ids":[N],"op":"get_docs"}"#,
                r#"{"op":"delete","ids":[N]}"#,
                r#"{"op":"update","id":N,"changes":{"title":"x"}}"#,
            ] {
                for number in ["1704067199.999999999", "18446744073709551617"] {
                    let command = command.replace('N', number);
                    let said = String::from_utf8(exec_json(&engine, &command)).unwrap();
                    assert!(said.contains("more digits than a number keeps"), "{command}: {said}");
                }
                if !command.contains("complete") {
                    let command = command.replace('N', "1704067199");
                    let said = exec_json(&engine, &command);
                    assert!(said.starts_with(br#"{"ok":"#), "{command}");
                }
            }
            drop(engine);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The clients build this JSON from objects, but a program in C writes it itself.
    #[test]
    fn a_command_that_repeats_a_field_is_refused() {
        let dir = std::env::temp_dir().join(format!("talon_ffi_repeated_{}", std::process::id()));
        let own = r#"{"fields":{"shop":"customer","title":"title"}}"#;
        for (name, schema, tenant) in [("plain", "{}", "body"), ("own", own, "shop")] {
            let _ = std::fs::remove_dir_all(dir.join(name));
            let schema = parse_schema_str(Some(schema)).unwrap();
            let engine = TalonEngine::create_empty(&dir.join(name), schema).unwrap();
            let doc =
                format!(r#"{{"op":"upsert","docs":[{{"id":1,"{tenant}":1,"title":"mug"}}]}}"#);
            assert!(exec_json(&engine, &doc).starts_with(br#"{"ok":true"#));
            let twice = format!(r#"{{"{tenant}":1,"{tenant}":2}}"#);
            for (command, field) in [
                (format!(r#"{{"op":"search","q":"mug","filter":{twice}}}"#), tenant),
                (r#"{"op":"search","q":"mug","filter":{},"filter":{}}"#.into(), "filter"),
                (
                    format!(r#"{{"op":"search","query":{{"kind":"match_all"}},"filter":{twice}}}"#),
                    tenant,
                ),
                (format!(r#"{{"op":"complete","q":"mu","filter":{twice}}}"#), tenant),
                (format!(r#"{{"op":"sync_begin","filter":{twice}}}"#), tenant),
                (r#"{"op":"delete","ids":[1],"ids":[]}"#.into(), "ids"),
                (r#"{"op":"get_doc","id":1,"id":2}"#.into(), "id"),
                (r#"{"op":"get_doc","op":"delete","id":1}"#.into(), "op"),
                (format!(r#"{{"op":"update","id":1,"changes":{twice}}}"#), tenant),
                (
                    format!(
                        r#"{{"op":"search","query":{{"kind":"match_all"}},"filter":{{"{tenant}":1}},"filter":{{}}}}"#
                    ),
                    "filter",
                ),
                (r#"{"op":"search","q":"mug","x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"complete","q":"mu","x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"upsert","docs":[],"x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"sync_put","sync_id":"a","docs":[],"x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"sync_commit","sync_id":"a","x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"sync_abort","sync_id":"a","x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"delete","ids":[1],"x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"get_doc","id":1,"x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"get_docs","ids":[1],"x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"persist","x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"flush_l0","x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"compact","x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"write_bundle","path":"a.tsb","x":1,"x":2}"#.into(), "x"),
                (r#"{"op":"stats","x":1,"x":2}"#.into(), "x"),
                (
                    format!(r#"{{"op":"upsert","docs":[{{"id":2,"{tenant}":1,"{tenant}":2}}]}}"#),
                    tenant,
                ),
            ] {
                let said = String::from_utf8(exec_json(&engine, &command)).unwrap();
                assert!(
                    said.contains(&format!("duplicate field `{field}` at line 1")),
                    "{command}: {said}"
                );
            }
            assert_eq!(engine.sizes().documents, 1);
            let schema = parse_schema_str(Some(r#"{"fields":{"a":"text","a":"code"}}"#));
            assert!(schema.unwrap_err().contains("duplicate field `a`"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_sync_says_that_the_index_is_damaged_as_other_writes_do() {
        let dir = std::env::temp_dir().join(format!("talon_ffi_sync_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let docs = (1..=6000).map(|n| DocInput { id: n * 1000, ..DocInput::default() }).collect();
        engine.upsert(docs).unwrap();
        engine.flush_l0(1).unwrap();
        drop(engine);
        let segments = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path());
        let path = segments.map(|s| s.join("docids.bin")).filter(|p| p.exists()).max().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&path, bytes).unwrap();
        let engine = TalonEngine::open(&dir).unwrap();
        let ask = |command: &str| -> serde_json::Value {
            serde_json::from_slice(&exec_json(&engine, command)).unwrap()
        };
        assert_eq!(ask(r#"{"op":"upsert","docs":[{"id":2}]}"#)["code"], "index_damaged");
        let id = ask(r#"{"op":"sync_begin"}"#)["sync_id"].as_str().unwrap().to_owned();
        for rest in [r#"put","docs":[{"id":2}]"#, r#"commit""#] {
            let said = ask(&format!(r#"{{"op":"sync_{rest},"sync_id":"{id}"}}"#));
            assert_eq!(said["code"], "index_damaged", "{rest}: {said}");
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Its filter needs the field. Without it, the sync does not know what to delete.
    #[test]
    fn a_sync_with_a_filter_on_a_damaged_field_says_so() {
        let dir = std::env::temp_dir().join(format!("talon_ffi_field_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema = serde_json::from_str(r#"{"fields":{"brand":"filter"}}"#).unwrap();
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        exec_json(&engine, r#"{"op":"upsert","docs":[{"id":2,"brand":"x"}]}"#);
        engine.flush_l0(1).unwrap();
        drop(engine);
        let segments = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path());
        let path = segments.map(|s| s.join("fields.bin")).filter(|p| p.exists()).max().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&path, bytes).unwrap();
        let engine = TalonEngine::open(&dir).unwrap();
        let ask = |command: &str| -> serde_json::Value {
            serde_json::from_slice(&exec_json(&engine, command)).unwrap()
        };
        let begun = ask(r#"{"op":"sync_begin","filter":{"brand":"x"}}"#);
        let id = begun["sync_id"].as_str().unwrap();
        let commit = format!(r#"{{"op":"sync_commit","sync_id":"{id}","allow_empty":true}}"#);
        let said = ask(&commit);
        assert_eq!(said["code"], "index_damaged", "{said} {begun}");
        assert!(engine.get_doc(2).unwrap().is_some());
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[expect(unsafe_code, reason = "tests C-ABI FFI guards with hostile inputs")]
    fn last_error_text() -> Option<String> {
        let p = talon_last_error();
        if p.is_null() {
            return None;
        }
        // SAFETY: `talon_last_error` returns a valid NUL-terminated UTF-8 string on this thread.
        Some(unsafe { CStr::from_ptr(p) }.to_str().unwrap().to_owned())
    }

    #[expect(unsafe_code, reason = "tests C-ABI FFI guards with hostile inputs")]
    fn take_json_str(ptr: *mut c_char) -> Value {
        assert!(!ptr.is_null(), "expected JSON error string, got null: {:?}", last_error_text());
        // SAFETY: `ptr` was returned by `talon_exec_json*` and is freed once via `talon_free_str`.
        let parsed = unsafe {
            let text = CStr::from_ptr(ptr).to_str().unwrap().to_owned();
            talon_free_str(ptr);
            serde_json::from_str::<Value>(&text).unwrap()
        };
        parsed
    }

    #[expect(unsafe_code, reason = "tests C-ABI FFI guards with hostile inputs")]
    fn unpack_ids_error(ptr: *mut u64, len: u64) -> Value {
        assert!(!ptr.is_null() && len >= 1, "expected packed error, got null/empty");
        // SAFETY: `ptr` was returned by `talon_search_ids` with `len` u64 words.
        let bytes: Vec<u8> = unsafe {
            let slice = std::slice::from_raw_parts(ptr, len as usize);
            let out: Vec<u8> = slice.iter().flat_map(|w| w.to_le_bytes()).collect();
            talon_free_ids(ptr, len);
            out
        };
        let json_len = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize;
        assert!(8 + json_len <= bytes.len(), "json_len={json_len} exceeds {}", bytes.len());
        serde_json::from_slice(&bytes[8..8 + json_len]).unwrap()
    }

    #[test]
    #[expect(unsafe_code, reason = "tests C-ABI FFI open/create/build guards with hostile inputs")]
    fn hostile_ffi_open_and_build_reject_null_empty_invalid_utf8_and_bad_schema() {
        let dir =
            std::env::temp_dir().join(format!("talon_ffi_hostile_open_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dir_c = CString::new(dir.to_str().unwrap()).unwrap();
        let bad_utf8: [c_char; 3] = [0xFF_u8 as c_char, 0xFE_u8 as c_char, 0]; // 0xFF, 0xFE, NUL
        let deep_schema =
            CString::new(format!("{}1{}", "{\"a\":".repeat(260), "}".repeat(260))).unwrap();
        let malformed_schema = CString::new("{not valid json").unwrap();
        let truncated_schema = CString::new(r#"{"fields":{"title":"#).unwrap();

        unsafe {
            // Static version/build_info entry points must always return valid UTF-8.
            let version = CStr::from_ptr(talon_version()).to_str().unwrap();
            assert_ne!(version, "");
            let info: Value =
                serde_json::from_str(CStr::from_ptr(talon_build_info()).to_str().unwrap()).unwrap();
            assert!(info["version"].is_string());

            // Null, empty, and invalid UTF-8 paths across all open/create/upgrade entry points.
            for bad_path in [std::ptr::null(), c"".as_ptr(), bad_utf8.as_ptr()] {
                assert!(talon_create_empty(bad_path, std::ptr::null()).is_null());
                assert!(last_error_text().is_some());
                assert!(talon_open_or_create(bad_path, std::ptr::null()).is_null());
                assert!(last_error_text().is_some());
                assert!(talon_open(bad_path).is_null());
                assert!(last_error_text().is_some());
                assert!(talon_upgrade(bad_path).is_null());
                assert!(last_error_text().is_some());
                assert!(talon_open_read_only_live(bad_path).is_null());
                assert!(last_error_text().is_some());
                assert!(
                    talon_build_and_open(bad_path, dir_c.as_ptr(), std::ptr::null(), 0).is_null()
                );
                assert!(last_error_text().is_some());
                assert!(talon_build_and_open(dir_c.as_ptr(), bad_path, std::ptr::null(), u32::MAX)
                    .is_null());
                assert!(last_error_text().is_some());
            }

            // Invalid UTF-8, malformed, truncated, and deeply nested schema JSON.
            for bad_schema in [
                bad_utf8.as_ptr(),
                malformed_schema.as_ptr(),
                truncated_schema.as_ptr(),
                deep_schema.as_ptr(),
            ] {
                assert!(talon_create_empty(dir_c.as_ptr(), bad_schema).is_null());
                assert!(last_error_text().is_some());
                assert!(talon_open_or_create(dir_c.as_ptr(), bad_schema).is_null());
                assert!(last_error_text().is_some());
                assert!(
                    talon_build_and_open(dir_c.as_ptr(), dir_c.as_ptr(), bad_schema, 1).is_null()
                );
                assert!(last_error_text().is_some());
            }
            assert!(!dir.exists());

            // Free/close entry points accept null pointers idempotently without panicking.
            for _ in 0..3 {
                talon_free_str(std::ptr::null_mut());
                talon_free_ids(std::ptr::null_mut(), 0);
                talon_free_ids(std::ptr::null_mut(), u64::MAX);
                talon_close(std::ptr::null_mut());
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[expect(unsafe_code, reason = "tests C-ABI FFI exec/search/ids guards with hostile inputs")]
    fn hostile_ffi_exec_search_and_ids_return_clean_errors_without_panicking() {
        let dir =
            std::env::temp_dir().join(format!("talon_ffi_hostile_ops_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dir_c = CString::new(dir.to_str().unwrap()).unwrap();
        let bad_utf8: [c_char; 3] = [0xFF_u8 as c_char, 0xFE_u8 as c_char, 0];
        let deep_json = CString::new(format!(
            "{{\"op\":\"search\",\"q\":\"mug\",\"filter\":{}1{}}}",
            "{\"a\":".repeat(260),
            "}".repeat(260)
        ))
        .unwrap();
        let deep_filter =
            CString::new(format!("{}1{}", "{\"a\":".repeat(260), "}".repeat(260))).unwrap();

        unsafe {
            let handle = talon_create_empty(dir_c.as_ptr(), std::ptr::null());
            assert!(!handle.is_null(), "{:?}", last_error_text());

            // 1. talon_exec_json null pointers.
            assert!(talon_exec_json(std::ptr::null_mut(), c"{}".as_ptr()).is_null());
            assert!(last_error_text().unwrap().contains("null pointer"));
            assert!(talon_exec_json(handle, std::ptr::null()).is_null());
            assert!(last_error_text().unwrap().contains("null pointer"));
            assert!(talon_exec_json(std::ptr::null_mut(), std::ptr::null()).is_null());

            // 2. talon_exec_json invalid UTF-8, empty, malformed, truncated, deeply nested, bad IDs.
            let bad_cmds: Vec<*const c_char> = vec![
                bad_utf8.as_ptr(),
                c"".as_ptr(),
                c"{not json".as_ptr(),
                c"{\"op\":\"search\",\"q\":".as_ptr(),
                c"[]".as_ptr(),
                c"123".as_ptr(),
                c"null".as_ptr(),
                c"\"string\"".as_ptr(),
                deep_json.as_ptr(),
                c"{\"op\":\"unknown_op\"}".as_ptr(),
                c"{\"op\":\"upsert\",\"doc\":{\"id\":-1,\"title\":\"bad\"}}".as_ptr(),
                c"{\"op\":\"upsert\",\"doc\":{\"id\":18446744073709551616}}".as_ptr(),
                c"{\"op\":\"get_doc\",\"id\":-5}".as_ptr(),
                c"{\"op\":\"delete\",\"ids\":[\"not_a_number\"]}".as_ptr(),
            ];
            for cmd in bad_cmds {
                let res = take_json_str(talon_exec_json(handle, cmd));
                assert_eq!(res["ok"], false, "{res}");
                assert!(res["error"].is_string(), "{res}");
            }

            // 3. talon_exec_json_several null pointers, zero/oversized counts, null element, bad JSON.
            assert!(talon_exec_json_several(std::ptr::null(), 1, c"{}".as_ptr()).is_null());
            assert!(last_error_text().unwrap().contains("null pointer"));
            let one = [handle];
            assert!(talon_exec_json_several(one.as_ptr(), 1, std::ptr::null()).is_null());
            assert!(last_error_text().unwrap().contains("null pointer"));

            let zero_res = take_json_str(talon_exec_json_several(
                one.as_ptr(),
                0,
                c"{\"op\":\"search\",\"indexes\":[],\"q\":\"mug\"}".as_ptr(),
            ));
            assert_eq!(zero_res["ok"], false, "{zero_res}");

            // Oversized count must fail check_count BEFORE reading `handles` past index 0.
            let huge_res = take_json_str(talon_exec_json_several(
                one.as_ptr(),
                u32::MAX,
                c"{\"op\":\"search\",\"indexes\":[\"a\"],\"q\":\"mug\"}".as_ptr(),
            ));
            assert_eq!(huge_res["ok"], false, "{huge_res}");

            let with_null = [handle, std::ptr::null_mut()];
            let null_elem = take_json_str(talon_exec_json_several(
                with_null.as_ptr(),
                2,
                c"{\"op\":\"search\",\"indexes\":[\"a\",\"b\"],\"q\":\"mug\"}".as_ptr(),
            ));
            assert_eq!(null_elem["ok"], false, "{null_elem}");
            assert!(null_elem["error"].as_str().unwrap().contains("null"), "{null_elem}");

            for bad_cmd in [
                bad_utf8.as_ptr(),
                c"".as_ptr(),
                c"{bad".as_ptr(),
                deep_json.as_ptr(),
                c"{\"op\":\"delete\",\"indexes\":[\"a\"],\"ids\":[1]}".as_ptr(),
                c"{\"op\":\"search\",\"indexes\":[\"a\",\"b\"],\"q\":\"mug\"}".as_ptr(),
            ] {
                let res = take_json_str(talon_exec_json_several(one.as_ptr(), 1, bad_cmd));
                assert_eq!(res["ok"], false, "{res}");
            }

            // 4. talon_search_filtered null pointers, zero limit, clamped huge limit, invalid UTF-8/filter.
            let mut ids = [0u64; FAST_MAX_LIMIT];
            let mut scores = [0f32; FAST_MAX_LIMIT];
            let mut total = 99u64;

            assert_eq!(
                talon_search_filtered(
                    std::ptr::null_mut(),
                    c"mug".as_ptr(),
                    10,
                    0,
                    0,
                    std::ptr::null(),
                    ids.as_mut_ptr(),
                    scores.as_mut_ptr(),
                    &raw mut total,
                ),
                0
            );
            assert_eq!(total, 0);
            let err: Value = serde_json::from_str(&last_error_text().unwrap()).unwrap();
            assert_eq!(err["ok"], false);

            assert_eq!(
                talon_search_filtered(
                    handle,
                    std::ptr::null(),
                    10,
                    0,
                    0,
                    std::ptr::null(),
                    ids.as_mut_ptr(),
                    scores.as_mut_ptr(),
                    &raw mut total,
                ),
                0
            );
            assert_eq!(
                talon_search_filtered(
                    handle,
                    c"mug".as_ptr(),
                    10,
                    0,
                    0,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    scores.as_mut_ptr(),
                    &raw mut total,
                ),
                0
            );
            assert_eq!(
                talon_search_filtered(
                    handle,
                    c"mug".as_ptr(),
                    10,
                    0,
                    0,
                    std::ptr::null(),
                    ids.as_mut_ptr(),
                    std::ptr::null_mut(),
                    &raw mut total,
                ),
                0
            );
            assert_eq!(
                talon_search_filtered(
                    handle,
                    c"mug".as_ptr(),
                    10,
                    0,
                    0,
                    std::ptr::null(),
                    ids.as_mut_ptr(),
                    scores.as_mut_ptr(),
                    std::ptr::null_mut(),
                ),
                0
            );

            // Zero limit succeeds cleanly with 0 hits and clears last_error.
            total = 77;
            assert_eq!(
                talon_search_filtered(
                    handle,
                    c"mug".as_ptr(),
                    0,
                    0,
                    0,
                    std::ptr::null(),
                    ids.as_mut_ptr(),
                    scores.as_mut_ptr(),
                    &raw mut total,
                ),
                0
            );
            assert_eq!(total, 0);
            assert!(last_error_text().is_none());

            // Invalid UTF-8 query and hostile filters produce JSON errors in last_error.
            for (q, flt, flags) in [
                (bad_utf8.as_ptr(), std::ptr::null(), 0u32),
                (c"mug".as_ptr(), bad_utf8.as_ptr(), 0),
                (c"mug".as_ptr(), c"{bad".as_ptr(), 0),
                (c"mug".as_ptr(), c"{\"truncated\":".as_ptr(), 0),
                (c"mug".as_ptr(), deep_filter.as_ptr(), 0),
                (c"mug".as_ptr(), std::ptr::null(), u32::MAX),
            ] {
                assert_eq!(
                    talon_search_filtered(
                        handle,
                        q,
                        10,
                        flags,
                        1,
                        flt,
                        ids.as_mut_ptr(),
                        scores.as_mut_ptr(),
                        &raw mut total,
                    ),
                    0
                );
                let err: Value = serde_json::from_str(&last_error_text().unwrap()).unwrap();
                assert_eq!(err["ok"], false, "{err}");
            }

            // Oversized limit (u32::MAX) clamps to FAST_MAX_LIMIT and writes within buffers.
            let up = take_json_str(talon_exec_json(
                handle,
                c"{\"op\":\"upsert\",\"doc\":{\"id\":42,\"title\":\"mug\"}}".as_ptr(),
            ));
            assert_eq!(up["ok"], true);
            assert_eq!(
                talon_search_filtered(
                    handle,
                    c"mug".as_ptr(),
                    u32::MAX,
                    1,
                    0,
                    std::ptr::null(),
                    ids.as_mut_ptr(),
                    scores.as_mut_ptr(),
                    &raw mut total,
                ),
                1
            );
            assert_eq!(ids[0], 42);
            assert_eq!(total, 1);

            // 5. talon_search_ids null pointers, invalid UTF-8, malformed/deeply nested JSON.
            let mut out_len = 123u64;
            assert!(talon_search_ids(
                std::ptr::null_mut(),
                c"{\"q\":\"mug\"}".as_ptr(),
                &raw mut out_len
            )
            .is_null());
            assert_eq!(out_len, 0);
            assert!(last_error_text().unwrap().contains("null pointer"));

            out_len = 123;
            assert!(talon_search_ids(handle, std::ptr::null(), &raw mut out_len).is_null());
            assert_eq!(out_len, 0);
            assert!(talon_search_ids(handle, c"{\"q\":\"mug\"}".as_ptr(), std::ptr::null_mut())
                .is_null());

            for bad_req in [
                bad_utf8.as_ptr(),
                c"".as_ptr(),
                c"{bad".as_ptr(),
                c"{\"q\":".as_ptr(),
                deep_filter.as_ptr(),
                c"{\"q\":\"mug\",\"limit\":-1}".as_ptr(),
            ] {
                out_len = 0;
                let ptr = talon_search_ids(handle, bad_req, &raw mut out_len);
                let err = unpack_ids_error(ptr, out_len);
                assert_eq!(err["ok"], false, "{err}");
            }

            // Engine remains completely healthy after all hostile calls.
            out_len = 0;
            let ptr = talon_search_ids(handle, c"{\"q\":\"mug\"}".as_ptr(), &raw mut out_len);
            assert!(!ptr.is_null() && out_len >= 2);
            talon_free_ids(ptr, out_len);

            talon_close(handle);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn talon_search_filtered_enforces_require_customer_filter_at_limit_zero_and_one() {
        let dir = std::env::temp_dir().join(format!("talon_ffi_req_cust_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_str(
            r#"{"fields":{"title":"title","shop":"customer"},"require_customer_filter":true}"#,
        )
        .unwrap();
        let mut engine = TalonEngine::create_empty(&dir, schema).unwrap();
        assert!(exec_json(
            &engine,
            r#"{"op":"upsert","docs":[{"id":1,"title":"mug","shop":7},{"id":2,"title":"mug","shop":8}]}"#,
        )
        .starts_with(br#"{"ok":true"#));

        let q = std::ffi::CString::new("mug").unwrap();
        let good_filter = std::ffi::CString::new(r#"{"shop":7}"#).unwrap();
        let empty_filter = std::ffi::CString::new("{}").unwrap();
        let last_err = || {
            let ptr = talon_last_error();
            if ptr.is_null() {
                None
            } else {
                #[expect(unsafe_code, reason = "C-ABI test reads NUL-terminated error")]
                Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
            }
        };

        // Unscoped limit == 0 and limit == 1 both fail with require_customer_filter and never touch buffers.
        for limit in [0u32, 1u32] {
            for filter_ptr in [std::ptr::null(), empty_filter.as_ptr()] {
                let mut ids = [u64::MAX];
                let mut scores = [f32::NEG_INFINITY];
                let mut total = 99u64;
                #[expect(unsafe_code, reason = "C-ABI test invokes talon_search_filtered")]
                let n = unsafe {
                    talon_search_filtered(
                        &raw mut engine,
                        q.as_ptr(),
                        limit,
                        0,
                        0,
                        filter_ptr,
                        ids.as_mut_ptr(),
                        scores.as_mut_ptr(),
                        &raw mut total,
                    )
                };
                assert_eq!(n, 0, "limit={limit}");
                assert_eq!(total, 0, "limit={limit}");
                assert_eq!(ids[0], u64::MAX, "buffer must stay untouched on error (limit={limit})");
                assert_eq!(
                    scores[0],
                    f32::NEG_INFINITY,
                    "buffer must stay untouched (limit={limit})"
                );
                let err = last_err().expect("expected required customer filter error");
                assert!(
                    err.contains("require_customer_filter") && err.contains("`shop`"),
                    "limit={limit}: {err}"
                );
            }
        }

        // Valid scoped limit == 0 (JSON filter, FLAG_HAS_CUSTOMER, and null zero-cap buffers) succeeds with 0 writes.
        let mut ids = [u64::MAX];
        let mut scores = [f32::NEG_INFINITY];
        let mut total = 99u64;
        #[expect(unsafe_code, reason = "C-ABI test invokes talon_search_filtered")]
        let n = unsafe {
            talon_search_filtered(
                &raw mut engine,
                q.as_ptr(),
                0,
                0,
                0,
                good_filter.as_ptr(),
                ids.as_mut_ptr(),
                scores.as_mut_ptr(),
                &raw mut total,
            )
        };
        assert_eq!(
            (n, total, ids[0], scores[0], last_err()),
            (0, 0, u64::MAX, f32::NEG_INFINITY, None)
        );

        let flag_has_customer: u32 = 4;
        #[expect(unsafe_code, reason = "C-ABI test invokes talon_search_filtered")]
        let n = unsafe {
            talon_search_filtered(
                &raw mut engine,
                q.as_ptr(),
                0,
                flag_has_customer,
                7,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut total,
            )
        };
        assert_eq!((n, total, last_err()), (0, 0, None));

        // Valid scoped limit == 1 returns the customer's doc.
        #[expect(unsafe_code, reason = "C-ABI test invokes talon_search_filtered")]
        let n = unsafe {
            talon_search_filtered(
                &raw mut engine,
                q.as_ptr(),
                1,
                0,
                0,
                good_filter.as_ptr(),
                ids.as_mut_ptr(),
                scores.as_mut_ptr(),
                &raw mut total,
            )
        };
        assert_eq!((n, ids[0], last_err()), (1, 1, None));

        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }
}
