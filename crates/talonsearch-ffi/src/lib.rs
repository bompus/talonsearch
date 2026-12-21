mod napi;
pub use napi::napi_register_module_v1;

use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use talonsearch_core::doc::{
    DocInput, FilterSpec, ParsedSearchRequest, SearchRequest, SearchResponse,
};
use talonsearch_core::parser::parse_query;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::segment::SegmentMeta;
use talonsearch_core::{default_threads, TalonEngine};

pub(crate) const FAST_MAX_LIMIT: usize = 256;
const MAX_MSEARCH_BATCH: usize = 128;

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

fn default_ffi_threads() -> usize {
    default_threads()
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
    MultiSearch {
        requests: Vec<SearchRequest>,
    },
    Upsert {
        doc: DocInput,
    },
    UpsertBatch {
        docs: Vec<DocInput>,
    },
    IngestSegment {
        docs: Vec<DocInput>,
        #[serde(default = "default_ffi_threads")]
        threads: usize,
    },
    Delete {
        id: u64,
    },
    DeleteBatch {
        ids: Vec<u64>,
    },
    GetDoc {
        id: u64,
    },
    GetDocs {
        ids: Vec<u64>,
    },
    FlushL0 {
        #[serde(default = "default_ffi_threads")]
        threads: usize,
    },
    Compact {
        #[serde(default = "default_ffi_threads")]
        threads: usize,
    },
    Stats,
}

#[derive(Debug, Serialize)]
pub struct FfiResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<SearchResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub results: Option<Vec<SearchResponse>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<DocInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<Vec<Option<DocInput>>>,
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
    pub code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl FfiResponse {
    fn empty_ok() -> Self {
        Self {
            ok: true,
            search: None,
            results: None,
            doc: None,
            docs: None,
            schema: None,
            meta: None,
            l0_docs: None,
            segment_count: None,
            count: None,
            code: None,
            error: None,
        }
    }
    fn ok_search(search: SearchResponse) -> Self {
        Self { search: Some(search), ..Self::empty_ok() }
    }
    fn ok_results(results: Vec<SearchResponse>) -> Self {
        Self { results: Some(results), ..Self::empty_ok() }
    }
    fn ok_doc(doc: Option<DocInput>) -> Self {
        Self { doc, ..Self::empty_ok() }
    }
    fn ok_docs(docs: Vec<Option<DocInput>>) -> Self {
        Self { docs: Some(docs), ..Self::empty_ok() }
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
    pub(crate) fn err(msg: impl ToString) -> Self {
        Self { ok: false, code: Some("error"), error: Some(msg.to_string()), ..Self::empty_ok() }
    }
    pub(crate) fn err_code(code: &'static str, msg: impl ToString) -> Self {
        Self { ok: false, code: Some(code), error: Some(msg.to_string()), ..Self::empty_ok() }
    }
}

pub fn execute_ffi_command(engine: &TalonEngine, cmd: FfiCommand) -> FfiResponse {
    match cmd {
        FfiCommand::Search { request } => {
            if let Some(ref fw) = request.field_weights {
                if let Err(msg) = fw.validate() {
                    return FfiResponse::err_code("invalid_field_weights", msg);
                }
            }
            FfiResponse::ok_search(engine.search(&request))
        }
        FfiCommand::SearchParsed { req } => {
            if let Some(ref fw) = req.field_weights {
                if let Err(msg) = fw.validate() {
                    return FfiResponse::err_code("invalid_field_weights", msg);
                }
            }
            FfiResponse::ok_search(engine.search(&req.into_search_request()))
        }
        FfiCommand::MultiSearch { requests } => {
            if requests.len() > MAX_MSEARCH_BATCH {
                return FfiResponse::err_code(
                    "invalid_request",
                    format!("msearch batch exceeds maximum of {MAX_MSEARCH_BATCH} requests"),
                );
            }
            for r in &requests {
                if let Some(ref fw) = r.field_weights {
                    if let Err(msg) = fw.validate() {
                        return FfiResponse::err_code("invalid_field_weights", msg);
                    }
                }
            }
            let out = requests.iter().map(|r| engine.search(r)).collect();
            FfiResponse::ok_results(out)
        }
        FfiCommand::Upsert { doc } => match engine.upsert_live(doc) {
            Ok(()) => FfiResponse::ok_count(1),
            Err(e) => FfiResponse::err(e),
        },
        FfiCommand::UpsertBatch { docs } => match engine.upsert_batch_live(docs) {
            Ok(n) => FfiResponse::ok_count(n),
            Err(e) => FfiResponse::err(e),
        },
        FfiCommand::IngestSegment { docs, threads } => {
            match engine.ingest_segment_from_docs(&docs, threads.max(1)) {
                Ok(meta) => FfiResponse::ok_meta(meta),
                Err(e) => FfiResponse::err(e),
            }
        }
        FfiCommand::Delete { id } => match engine.delete_live(id) {
            Ok(()) => FfiResponse::ok_count(1),
            Err(e) => FfiResponse::err(e),
        },
        FfiCommand::DeleteBatch { ids } => match engine.delete_batch_live(&ids) {
            Ok(n) => FfiResponse::ok_count(n),
            Err(e) => FfiResponse::err(e),
        },
        FfiCommand::GetDoc { id } => FfiResponse::ok_doc(engine.get_doc(id)),
        FfiCommand::GetDocs { ids } => FfiResponse::ok_docs(engine.get_docs(&ids)),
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

pub(crate) fn exec_json_str(engine: &TalonEngine, raw: &str) -> String {
    let resp = match serde_json::from_str::<FfiCommand>(raw) {
        Ok(cmd) => execute_ffi_command(engine, cmd),
        Err(e) => FfiResponse::err(e),
    };
    serde_json::to_string(&resp).unwrap_or_else(|_| "{\"ok\":false}".to_owned())
}

pub(crate) fn parse_schema_str(raw: Option<&str>) -> Result<IndexSchema, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(IndexSchema::default());
    };
    serde_json::from_str(s).map_err(|e| format!("invalid schema JSON: {e}"))
}

const FLAG_EXACT_TOTAL: u32 = 1;
const FLAG_PROXIMITY_BOOST: u32 = 2;
const FLAG_HAS_TENANT: u32 = 4;
const FLAG_HAS_YEAR_MIN: u32 = 8;
const FLAG_HAS_YEAR_MAX: u32 = 16;

#[expect(clippy::too_many_arguments, reason = "shared zero-JSON search helper for C-ABI and N-API")]
pub(crate) fn run_search_fast(
    engine: &TalonEngine,
    q_str: &str,
    limit: u32,
    flags: u32,
    tenant_id: u32,
    year_min: u32,
    year_max: u32,
    status: Option<&str>,
    category: Option<&str>,
    out_ids: &mut [u64],
    out_scores: &mut [f32],
    out_total: &mut u64,
) -> u32 {
    if limit == 0 || out_ids.is_empty() || out_scores.is_empty() {
        *out_total = 0;
        return 0;
    }
    let lim = (limit as usize).clamp(1, FAST_MAX_LIMIT).min(out_ids.len()).min(out_scores.len());
    let mut req = parse_query(q_str, lim);
    req.need_exact_total = (flags & FLAG_EXACT_TOTAL) != 0;
    req.enable_proximity_boost = (flags & FLAG_PROXIMITY_BOOST) != 0;
    req.filter = FilterSpec {
        tenant_id: ((flags & FLAG_HAS_TENANT) != 0).then_some(tenant_id),
        year_min: ((flags & FLAG_HAS_YEAR_MIN) != 0).then_some(year_min),
        year_max: ((flags & FLAG_HAS_YEAR_MAX) != 0).then_some(year_max),
        status: status.map(ToOwned::to_owned),
        category: category.map(ToOwned::to_owned),
        ..FilterSpec::default()
    };

    let resp = engine.search(&req);
    *out_total = resp.total_hits;
    let n = resp.hits.len().min(lim);
    for (i, hit) in resp.hits.iter().take(n).enumerate() {
        out_ids[i] = hit.id;
        out_scores[i] = hit.score;
    }
    n as u32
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
        let raw_schema = match cstr_strict(schema_json) {
            Ok(s) => s,
            Err(e) => {
                set_last_error(e);
                return std::ptr::null_mut();
            }
        };
        let schema = match parse_schema_str(raw_schema) {
            Ok(s) => s,
            Err(e) => {
                set_last_error(e);
                return std::ptr::null_mut();
            }
        };
        box_or_null(TalonEngine::create_empty(Path::new(dir), schema))
    })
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
        let raw_schema = match cstr_strict(schema_json) {
            Ok(s) => s,
            Err(e) => {
                set_last_error(e);
                return std::ptr::null_mut();
            }
        };
        let schema = match parse_schema_str(raw_schema) {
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
        let raw_schema = match cstr_strict(schema_json) {
            Ok(s) => s,
            Err(e) => {
                set_last_error(e);
                return std::ptr::null_mut();
            }
        };
        let schema = match parse_schema_str(raw_schema) {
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

/// Zero-JSON binary search fast path writing top-K `(id, score)` directly into caller-owned
/// buffers (`out_ids`, `out_scores`, `out_total`). Returns hit count written (up to `limit`).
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
    if !out_total.is_null() {
        *out_total = 0;
    }
    if handle.is_null()
        || query.is_null()
        || out_ids.is_null()
        || out_scores.is_null()
        || out_total.is_null()
    {
        set_last_error("null pointer passed to talon_search_fast");
        return 0;
    }
    if limit == 0 {
        clear_last_error();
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
                set_last_error(e);
                return 0;
            }
        };
        let st = match cstr_strict(status) {
            Ok(s) => s,
            Err(e) => {
                set_last_error(e);
                return 0;
            }
        };
        let cat = match cstr_strict(category) {
            Ok(s) => s,
            Err(e) => {
                set_last_error(e);
                return 0;
            }
        };
        let lim = (limit as usize).clamp(1, FAST_MAX_LIMIT);
        let ids_slice = std::slice::from_raw_parts_mut(out_ids, lim);
        let scores_slice = std::slice::from_raw_parts_mut(out_scores, lim);
        clear_last_error();
        run_search_fast(
            &*handle,
            q_str,
            limit,
            flags,
            tenant_id,
            year_min,
            year_max,
            st,
            cat,
            ids_slice,
            scores_slice,
            &mut *out_total,
        )
    })) {
        n
    } else {
        *out_total = 0;
        set_last_error("internal panic inside talon_search_fast");
        0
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
        set_last_error("null pointer passed to talon_exec_json");
        return std::ptr::null_mut();
    }
    let s = match catch_unwind(AssertUnwindSafe(|| match cstr_strict(cmd_json) {
        Ok(Some(raw)) => exec_json_str(&*handle, raw),
        Ok(None) => serde_json::to_string(&FfiResponse::err("empty command JSON"))
            .unwrap_or_else(|_| "{\"ok\":false}".to_owned()),
        Err(e) => serde_json::to_string(&FfiResponse::err(e))
            .unwrap_or_else(|_| "{\"ok\":false}".to_owned()),
    })) {
        Ok(s) => s,
        Err(_) => "{\"ok\":false,\"error\":\"internal panic inside talon_exec_json\"}".to_owned(),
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
