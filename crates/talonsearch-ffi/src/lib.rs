use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::Path;
use talonsearch_core::doc::{DocInput, FilterSpec, SearchRequest, SearchResponse};
use talonsearch_core::parser::parse_query;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::segment::SegmentMeta;
use talonsearch_core::TalonEngine;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FfiCommand {
    Search {
        request: SearchRequest,
    },
    SearchParsed {
        query: String,
        #[serde(default = "default_limit")]
        limit: usize,
        #[serde(default)]
        filter: FilterSpec,
        #[serde(default)]
        need_exact_total: bool,
        #[serde(default)]
        need_facets: bool,
        #[serde(default = "default_true")]
        enable_proximity_boost: bool,
    },
    Upsert {
        doc: DocInput,
    },
    UpsertBatch {
        docs: Vec<DocInput>,
    },
    Delete {
        id: u64,
    },
    Compact {
        #[serde(default = "default_threads")]
        threads: usize,
    },
    Stats,
}

const fn default_limit() -> usize {
    20
}
const fn default_true() -> bool {
    true
}
const fn default_threads() -> usize {
    4
}

#[derive(Debug, Serialize)]
pub struct FfiResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<SearchResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<SegmentMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn execute_ffi_command(engine: &TalonEngine, cmd: FfiCommand) -> FfiResponse {
    match cmd {
        FfiCommand::Search { request } => {
            let resp = engine.search(&request);
            FfiResponse { ok: true, search: Some(resp), meta: None, count: None, error: None }
        }
        FfiCommand::SearchParsed {
            query,
            limit,
            filter,
            need_exact_total,
            need_facets,
            enable_proximity_boost,
        } => {
            let mut req = parse_query(&query, limit);
            req.filter = filter;
            req.need_exact_total = need_exact_total;
            req.need_facets = need_facets;
            req.enable_proximity_boost = enable_proximity_boost;
            let resp = engine.search(&req);
            FfiResponse { ok: true, search: Some(resp), meta: None, count: None, error: None }
        }
        FfiCommand::Upsert { doc } => match engine.upsert_live(doc) {
            Ok(()) => {
                FfiResponse { ok: true, search: None, meta: None, count: Some(1), error: None }
            }
            Err(e) => FfiResponse {
                ok: false,
                search: None,
                meta: None,
                count: None,
                error: Some(e.to_string()),
            },
        },
        FfiCommand::UpsertBatch { docs } => {
            let n = docs.len();
            for d in docs {
                if let Err(e) = engine.upsert_live(d) {
                    return FfiResponse {
                        ok: false,
                        search: None,
                        meta: None,
                        count: None,
                        error: Some(e.to_string()),
                    };
                }
            }
            FfiResponse { ok: true, search: None, meta: None, count: Some(n), error: None }
        }
        FfiCommand::Delete { id } => match engine.delete_live(id) {
            Ok(()) => {
                FfiResponse { ok: true, search: None, meta: None, count: Some(1), error: None }
            }
            Err(e) => FfiResponse {
                ok: false,
                search: None,
                meta: None,
                count: None,
                error: Some(e.to_string()),
            },
        },
        FfiCommand::Compact { threads } => match engine.compact(threads.max(1)) {
            Ok(meta) => {
                FfiResponse { ok: true, search: None, meta: Some(meta), count: None, error: None }
            }
            Err(e) => FfiResponse {
                ok: false,
                search: None,
                meta: None,
                count: None,
                error: Some(e.to_string()),
            },
        },
        FfiCommand::Stats => FfiResponse {
            ok: true,
            search: None,
            meta: Some(engine.meta()),
            count: None,
            error: None,
        },
    }
}

fn parse_optional_schema(schema_json: *const c_char) -> IndexSchema {
    if schema_json.is_null() {
        return IndexSchema::default();
    }
    #[expect(unsafe_code, reason = "C-ABI caller supplies valid NUL-terminated UTF-8 string")]
    let raw = unsafe { CStr::from_ptr(schema_json) }.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return IndexSchema::default();
    }
    serde_json::from_str(trimmed).unwrap_or_default()
}

/// Create a brand-new empty index at `index_dir`.
///
/// # Safety
/// `index_dir` must be a valid NUL-terminated UTF-8 string; `schema_json` may be null or valid NUL-terminated UTF-8.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_create_empty(
    index_dir: *const c_char,
    schema_json: *const c_char,
) -> *mut TalonEngine {
    if index_dir.is_null() {
        return std::ptr::null_mut();
    }
    let dir = CStr::from_ptr(index_dir).to_string_lossy();
    let schema = parse_optional_schema(schema_json);
    match TalonEngine::create_empty(Path::new(dir.as_ref()), schema) {
        Ok(eng) => Box::into_raw(Box::new(eng)),
        Err(_) => std::ptr::null_mut(),
    }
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
    if jsonl_path.is_null() || index_dir.is_null() {
        return std::ptr::null_mut();
    }
    let jsonl = CStr::from_ptr(jsonl_path).to_string_lossy();
    let dir = CStr::from_ptr(index_dir).to_string_lossy();
    let schema = parse_optional_schema(schema_json);
    match TalonEngine::build_and_open_with_schema(
        Path::new(jsonl.as_ref()),
        Path::new(dir.as_ref()),
        schema,
        (threads as usize).max(1),
    ) {
        Ok((eng, _)) => Box::into_raw(Box::new(eng)),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Open an existing index at `index_dir` in single-writer read-write mode.
///
/// # Safety
/// `index_dir` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_open(index_dir: *const c_char) -> *mut TalonEngine {
    if index_dir.is_null() {
        return std::ptr::null_mut();
    }
    let dir = CStr::from_ptr(index_dir).to_string_lossy();
    match TalonEngine::open(Path::new(dir.as_ref())) {
        Ok(eng) => Box::into_raw(Box::new(eng)),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Open an existing index at `index_dir` in zero-IPC `read_only_live` shared-memory mode.
///
/// # Safety
/// `index_dir` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_open_read_only_live(index_dir: *const c_char) -> *mut TalonEngine {
    if index_dir.is_null() {
        return std::ptr::null_mut();
    }
    let dir = CStr::from_ptr(index_dir).to_string_lossy();
    match TalonEngine::open_read_only_live(Path::new(dir.as_ref())) {
        Ok(eng) => Box::into_raw(Box::new(eng)),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Execute a JSON `FfiCommand` against `handle` and return a heap-allocated NUL-terminated JSON string.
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
        return std::ptr::null_mut();
    }
    let engine = &*handle;
    let raw = CStr::from_ptr(cmd_json).to_string_lossy();
    let resp = match serde_json::from_str::<FfiCommand>(&raw) {
        Ok(cmd) => execute_ffi_command(engine, cmd),
        Err(e) => FfiResponse {
            ok: false,
            search: None,
            meta: None,
            count: None,
            error: Some(e.to_string()),
        },
    };
    let s = serde_json::to_string(&resp).unwrap_or_else(|_| "{\"ok\":false}".to_owned());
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

/// Close and free an engine handle returned by `talon_*`.
///
/// # Safety
/// `handle` must be null or a live pointer returned by `talon_*` that has not already been closed.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI handle close")]
pub unsafe extern "C" fn talon_close(handle: *mut TalonEngine) {
    if !handle.is_null() {
        drop(Box::from_raw(handle));
    }
}
