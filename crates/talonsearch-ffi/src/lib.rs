mod napi;
pub use napi::napi_register_module_v1;

use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::Path;
use talonsearch_core::doc::{
    DocInput, FilterSpec, ParsedSearchRequest, SearchRequest, SearchResponse,
};
use talonsearch_core::parser::parse_query;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::segment::SegmentMeta;
use talonsearch_core::TalonEngine;

const FAST_MAX_LIMIT: usize = 256;

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_last_error(msg: impl ToString) {
    let clean = msg.to_string().replace('\0', " ");
    LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = CString::new(clean).ok();
    });
}

fn clear_last_error() {
    LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = None;
    });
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

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FfiCommand {
    Search {
        request: SearchRequest,
    },
    SearchParsed {
        #[serde(flatten)]
        req: ParsedSearchRequest,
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
    GetDoc {
        id: u64,
    },
    FlushL0 {
        #[serde(default = "default_threads")]
        threads: usize,
    },
    Compact {
        #[serde(default = "default_threads")]
        threads: usize,
    },
    Stats,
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
    pub doc: Option<DocInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<IndexSchema>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<SegmentMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub l0_docs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl FfiResponse {
    fn empty_ok() -> Self {
        Self {
            ok: true,
            search: None,
            doc: None,
            schema: None,
            meta: None,
            l0_docs: None,
            segment_count: None,
            count: None,
            error: None,
        }
    }
    fn ok_search(search: SearchResponse) -> Self {
        Self { search: Some(search), ..Self::empty_ok() }
    }
    fn ok_doc(doc: Option<DocInput>) -> Self {
        Self { doc, ..Self::empty_ok() }
    }
    fn ok_meta(meta: SegmentMeta) -> Self {
        Self { meta: Some(meta), ..Self::empty_ok() }
    }
    fn ok_stats(
        schema: IndexSchema,
        meta: SegmentMeta,
        l0_docs: usize,
        segment_count: usize,
    ) -> Self {
        Self {
            schema: Some(schema),
            meta: Some(meta),
            l0_docs: Some(l0_docs),
            segment_count: Some(segment_count),
            ..Self::empty_ok()
        }
    }
    fn ok_count(count: usize) -> Self {
        Self { count: Some(count), ..Self::empty_ok() }
    }
    fn err(msg: impl ToString) -> Self {
        Self { ok: false, error: Some(msg.to_string()), ..Self::empty_ok() }
    }
}

pub fn execute_ffi_command(engine: &TalonEngine, cmd: FfiCommand) -> FfiResponse {
    match cmd {
        FfiCommand::Search { request } => FfiResponse::ok_search(engine.search(&request)),
        FfiCommand::SearchParsed { req } => {
            FfiResponse::ok_search(engine.search(&req.into_search_request()))
        }
        FfiCommand::Upsert { doc } => match engine.upsert_live(doc) {
            Ok(()) => FfiResponse::ok_count(1),
            Err(e) => FfiResponse::err(e),
        },
        FfiCommand::UpsertBatch { docs } => match engine.upsert_batch_live(docs) {
            Ok(n) => FfiResponse::ok_count(n),
            Err(e) => FfiResponse::err(e),
        },
        FfiCommand::Delete { id } => match engine.delete_live(id) {
            Ok(()) => FfiResponse::ok_count(1),
            Err(e) => FfiResponse::err(e),
        },
        FfiCommand::GetDoc { id } => FfiResponse::ok_doc(engine.get_doc(id)),
        FfiCommand::FlushL0 { threads } => match engine.flush_l0(threads.max(1)) {
            Ok(_) => FfiResponse::ok_meta(engine.meta()),
            Err(e) => FfiResponse::err(e),
        },
        FfiCommand::Compact { threads } => match engine.compact(threads.max(1)) {
            Ok(meta) => FfiResponse::ok_meta(meta),
            Err(e) => FfiResponse::err(e),
        },
        FfiCommand::Stats => FfiResponse::ok_stats(
            engine.schema().clone(),
            engine.meta(),
            engine.l0_len(),
            engine.segment_count(),
        ),
    }
}

#[expect(unsafe_code, reason = "C-ABI helper converting nullable NUL-terminated UTF-8 pointer")]
unsafe fn cstr_opt<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    CStr::from_ptr(p).to_str().ok().filter(|s| !s.is_empty())
}

#[expect(unsafe_code, reason = "C-ABI helper parsing optional schema JSON")]
unsafe fn parse_optional_schema(schema_json: *const c_char) -> Result<IndexSchema, String> {
    let Some(raw) = cstr_opt(schema_json).map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(IndexSchema::default());
    };
    serde_json::from_str(raw).map_err(|e| format!("invalid schema JSON: {e}"))
}

fn box_or_null(res: std::io::Result<TalonEngine>) -> *mut TalonEngine {
    match res {
        Ok(eng) => {
            clear_last_error();
            Box::into_raw(Box::new(eng))
        }
        Err(e) => {
            set_last_error(e);
            std::ptr::null_mut()
        }
    }
}

/// Create a brand-new empty index at `index_dir`.
///
/// # Safety
/// `index_dir` must be a valid NUL-terminated UTF-8 string; `schema_json` may be null or valid UTF-8.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_create_empty(
    index_dir: *const c_char,
    schema_json: *const c_char,
) -> *mut TalonEngine {
    let Some(dir) = cstr_opt(index_dir) else {
        set_last_error("index_dir must be a non-empty UTF-8 string");
        return std::ptr::null_mut();
    };
    let schema = match parse_optional_schema(schema_json) {
        Ok(s) => s,
        Err(e) => {
            set_last_error(e);
            return std::ptr::null_mut();
        }
    };
    box_or_null(TalonEngine::create_empty(Path::new(dir), schema))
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
    let (Some(jsonl), Some(dir)) = (cstr_opt(jsonl_path), cstr_opt(index_dir)) else {
        set_last_error("jsonl_path and index_dir must be non-empty UTF-8 strings");
        return std::ptr::null_mut();
    };
    let schema = match parse_optional_schema(schema_json) {
        Ok(s) => s,
        Err(e) => {
            set_last_error(e);
            return std::ptr::null_mut();
        }
    };
    box_or_null(
        TalonEngine::build_and_open_with_schema(
            Path::new(jsonl),
            Path::new(dir),
            schema,
            (threads as usize).max(1),
        )
        .map(|(eng, _)| eng),
    )
}

/// Open an existing index at `index_dir` in single-writer read-write mode.
///
/// # Safety
/// `index_dir` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_open(index_dir: *const c_char) -> *mut TalonEngine {
    let Some(dir) = cstr_opt(index_dir) else {
        set_last_error("index_dir must be a non-empty UTF-8 string");
        return std::ptr::null_mut();
    };
    box_or_null(TalonEngine::open(Path::new(dir)))
}

/// Open an existing index at `index_dir` in zero-IPC `read_only_live` shared-memory mode.
///
/// # Safety
/// `index_dir` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
#[expect(unsafe_code, reason = "C-ABI FFI entry point")]
pub unsafe extern "C" fn talon_open_read_only_live(index_dir: *const c_char) -> *mut TalonEngine {
    let Some(dir) = cstr_opt(index_dir) else {
        set_last_error("index_dir must be a non-empty UTF-8 string");
        return std::ptr::null_mut();
    };
    box_or_null(TalonEngine::open_read_only_live(Path::new(dir)))
}

/// Zero-JSON binary search fast path writing top-K `(id, score)` directly into caller-owned
/// buffers (`out_ids`, `out_scores`, `out_total`). Returns hit count written (up to `limit`).
///
/// Bit flags in `flags`:
/// - bit 0 (`1`): `need_exact_total`
/// - bit 1 (`2`): `enable_proximity_boost`
/// - bit 2 (`4`): `has_tenant_id`
/// - bit 3 (`8`): `has_year_min`
/// - bit 4 (`16`): `has_year_max`
///
/// # Safety
/// `handle` must be live; `query` must be valid NUL-terminated UTF-8; `status`/`category` may be null
/// or valid NUL-terminated UTF-8; `out_ids` and `out_scores` must have capacity >= `limit`; `out_total`
/// must be valid for writing one `u64`.
#[no_mangle]
#[expect(unsafe_code, reason = "zero-JSON C-ABI fast path writes directly to caller typed arrays")]
pub unsafe extern "C" fn talon_search_fast(
    handle: *mut TalonEngine,
    query: *const c_char,
    limit: u32,
    flags: u32,
    tenant_id: u32,
    year_min: u32,
    year_max: u32,
    status: *const c_char,
    category: *const c_char,
    out_ids: *mut u64,
    out_scores: *mut f32,
    out_total: *mut u64,
) -> u32 {
    if handle.is_null()
        || query.is_null()
        || out_ids.is_null()
        || out_scores.is_null()
        || out_total.is_null()
    {
        return 0;
    }
    let Some(q_str) = cstr_opt(query) else {
        *out_total = 0;
        return 0;
    };
    let engine = &*handle;
    let lim = (limit as usize).clamp(1, FAST_MAX_LIMIT);
    let mut req = parse_query(q_str, lim);
    req.need_exact_total = (flags & 1) != 0;
    req.enable_proximity_boost = (flags & 2) != 0;
    req.filter = FilterSpec {
        tenant_id: ((flags & 4) != 0).then_some(tenant_id),
        year_min: ((flags & 8) != 0).then_some(year_min),
        year_max: ((flags & 16) != 0).then_some(year_max),
        status: cstr_opt(status).map(ToOwned::to_owned),
        category: cstr_opt(category).map(ToOwned::to_owned),
    };

    let resp = engine.search(&req);
    *out_total = resp.total_hits;
    let n = resp.hits.len().min(lim);
    for (i, hit) in resp.hits.iter().take(n).enumerate() {
        *out_ids.add(i) = hit.id;
        *out_scores.add(i) = hit.score;
    }
    n as u32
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
        Err(e) => FfiResponse::err(e),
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
