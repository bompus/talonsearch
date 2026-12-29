#[cfg(any(target_os = "android", test))]
mod jni;
#[cfg(not(target_os = "android"))]
mod napi;
#[cfg(not(target_os = "android"))]
pub use napi::napi_register_module_v1;

use serde::de::value::MapAccessDeserializer;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use talonsearch_core::doc::{Completions, DocInput, FilterSpec, SearchRequest, SearchResponse};
use talonsearch_core::parser::parse_query_for;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::segment::SegmentMeta;
use talonsearch_core::{
    changed_number, default_threads, is_damaged, is_search_timeout, is_search_too_large, pack_json,
    read_asked, read_json, spelling_hint, write_answer, AskedFilter, CompleteBody, DocMapper,
    DocPatch, DocRef, IdsRequest, IndexSizes, Mapped, MatchingIds, PlainDoc, SearchBody,
    SeveralIndexes, SyncReport, TalonEngine,
};

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[global_allocator]
static GLOBAL: bun_malloc::Global = bun_malloc::Global;

pub(crate) const FAST_MAX_LIMIT: usize = 256;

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

/// Leaves a field that is `null` to [`check_fields`], which tells it from one that is not there.
fn not_null<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// As [`not_null`]. The documents of an index without settings have three fields, and any other is refused.
fn plain_doc<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<DocInput>, D::Error> {
    // `PlainDoc::deserialize` would be the inner one, which takes a list too.
    <PlainDoc as Deserialize>::deserialize(d).map(|doc| Some(doc.into()))
}

fn plain_docs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<DocInput>, D::Error> {
    Vec::<PlainDoc>::deserialize(d).map(|docs| docs.into_iter().map(DocInput::from).collect())
}

fn some_plain_docs<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<DocInput>>, D::Error> {
    plain_docs(d).map(Some)
}

/// Refuses unknown fields, because it does not see that one of them is repeated.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum FfiCommand {
    /// The body of the server's `POST /indexes/:name/search`.
    Search(Box<SearchBody>),
    /// The body of `POST /indexes/:name/complete`.
    Complete(CompleteBody),
    /// One `doc`, or many in `docs`. The engine picks the write path for the batch size.
    Upsert {
        #[serde(default, deserialize_with = "plain_doc")]
        doc: Option<DocInput>,
        #[serde(default, deserialize_with = "some_plain_docs")]
        docs: Option<Vec<DocInput>>,
    },
    #[serde(skip)]
    Update {
        patches: Vec<DocPatch>,
    },
    #[serde(skip)]
    SyncBegin {
        scope: FilterSpec,
    },
    SyncPut {
        sync_id: String,
        #[serde(deserialize_with = "plain_docs")]
        docs: Vec<DocInput>,
    },
    SyncCommit {
        sync_id: String,
        #[serde(default)]
        allow_empty: bool,
    },
    SyncAbort {
        sync_id: String,
    },
    /// One `id`, or many in `ids`.
    Delete {
        #[serde(default, deserialize_with = "not_null")]
        id: Option<DocRef>,
        #[serde(default, deserialize_with = "not_null")]
        ids: Option<Vec<DocRef>>,
    },
    GetDoc {
        id: DocRef,
    },
    GetDocs {
        ids: Vec<DocRef>,
    },
    /// Returns once every write that finished before the call survives a power loss.
    Persist {},
    FlushL0 {
        #[serde(default = "default_threads")]
        threads: usize,
    },
    Compact {
        #[serde(default = "default_threads")]
        threads: usize,
    },
    Stats {},
}

#[derive(Debug, Serialize)]
pub(crate) struct FfiResponse {
    pub ok: bool,
    /// [`to_json`] writes it.
    #[serde(skip)]
    pub search: Option<Mapped<SearchResponse>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<Mapped<DocInput>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<Mapped<Vec<Option<DocInput>>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<IndexSchema>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<SegmentMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documents: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub l0_docs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    /// IDs an update did not find.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync: Option<SyncReport>,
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
            completions: None,
            doc: None,
            docs: None,
            schema: None,
            meta: None,
            documents: None,
            l0_docs: None,
            segment_count: None,
            count: None,
            missing: None,
            sync_id: None,
            sync: None,
            code: None,
            error: None,
        }
    }
    fn ok_search(search: Mapped<SearchResponse>) -> Self {
        Self { search: Some(search), ..Self::empty_ok() }
    }
    fn ok_doc(doc: Option<Mapped<DocInput>>) -> Self {
        Self { doc, ..Self::empty_ok() }
    }
    fn ok_docs(docs: Mapped<Vec<Option<DocInput>>>) -> Self {
        Self { docs: Some(docs), ..Self::empty_ok() }
    }
    fn ok_meta(meta: SegmentMeta) -> Self {
        Self { meta: Some(meta), ..Self::empty_ok() }
    }
    fn ok_stats(schema: IndexSchema, meta: SegmentMeta, sizes: &IndexSizes) -> Self {
        Self {
            schema: Some(schema),
            meta: Some(meta),
            documents: Some(sizes.documents),
            l0_docs: Some(sizes.memory_documents),
            segment_count: Some(sizes.segments),
            ..Self::empty_ok()
        }
    }
    fn ok_count(count: usize) -> Self {
        Self { count: Some(count), ..Self::empty_ok() }
    }
    pub(crate) fn err(msg: impl ToString) -> Self {
        Self { ok: false, code: Some("error"), error: Some(msg.to_string()), ..Self::empty_ok() }
    }
    fn failed(e: &std::io::Error) -> Self {
        Self::err_code(if is_damaged(e) { "index_damaged" } else { "error" }, e)
    }
    pub(crate) fn err_code(code: &'static str, msg: impl ToString) -> Self {
        Self { ok: false, code: Some(code), error: Some(msg.to_string()), ..Self::empty_ok() }
    }
}

fn mapped<T>(engine: &TalonEngine, inner: T) -> Mapped<T> {
    Mapped { mapper: Arc::clone(engine.mapper()), inner }
}

/// Answers a search of one index or of several.
fn answer_search(
    mapper: &Arc<DocMapper>,
    request: Result<SearchRequest, String>,
    search: impl FnOnce(&SearchRequest) -> std::io::Result<SearchResponse>,
) -> FfiResponse {
    let request = match request.and_then(|r| r.check_size().map(|()| r)) {
        Ok(request) => request,
        Err(msg) => return FfiResponse::err_code("invalid_request", msg),
    };
    found(search(&request), |r| {
        FfiResponse::ok_search(Mapped { mapper: Arc::clone(mapper), inner: r })
    })
}

fn answer_complete(completed: std::io::Result<Completions>) -> FfiResponse {
    found(completed, |found| FfiResponse {
        completions: Some(found.completions),
        ..FfiResponse::empty_ok()
    })
}

/// The answer with what was read, or the error of a stored document that cannot be read.
fn found<T>(read: std::io::Result<T>, answer: impl FnOnce(T) -> FfiResponse) -> FfiResponse {
    read.map_or_else(unanswered, answer)
}

/// Why there is no answer: the search was stopped, or a part of the index cannot be read.
fn unanswered(e: std::io::Error) -> FfiResponse {
    let code = match () {
        () if is_search_timeout(&e) => "search_timeout",
        () if is_search_too_large(&e) => "invalid_request",
        () => "index_damaged",
    };
    FfiResponse::err_code(code, e)
}

fn ok_sync(report: SyncReport) -> FfiResponse {
    FfiResponse { sync: Some(report), ..FfiResponse::empty_ok() }
}

/// The fields of the commands that `read_mapped_command` takes apart. Serde knows those of the others.
fn fields_of(op: &str) -> Option<&'static [&'static str]> {
    Some(match op {
        "upsert" => &["doc", "docs"],
        "update" => &["id", "changes", "docs"],
        "sync_begin" => &["filter"],
        "sync_put" => &["sync_id", "docs"],
        "delete" => &["id", "ids"],
        "get_doc" => &["id"],
        "get_docs" => &["ids"],
        _ => return None,
    })
}

fn both(op: &str, one: &str, many: &str) -> String {
    format!("command `{op}` takes `{one}` or `{many}`, not both")
}

/// Refuses a field that the command would not read. A sync whose `filter` has another name would be one of
/// the whole index, and delete what it was not meant for.
fn check_fields(op: &str, command: &Value) -> Result<(), String> {
    let (Some(known), Some(given)) = (fields_of(op), command.as_object()) else { return Ok(()) };
    let has = |name: &str| given.contains_key(name);
    if let Some(bad) = given.keys().find(|name| *name != "op" && !known.contains(&name.as_str())) {
        return Err(format!("unknown field `{bad}`, expected `{}`", known.join("`, `")));
    }
    for (one, many) in [("doc", "docs"), ("id", "ids"), ("id", "docs"), ("changes", "docs")] {
        if has(one) && has(many) {
            return Err(both(op, one, many));
        }
    }
    Ok(())
}

/// Reads a command whose documents, IDs or filters need translating (or explaining).
fn read_mapped_command(mapper: &DocMapper, mut v: Value) -> Result<FfiCommand, String> {
    let op = v.get("op").and_then(Value::as_str).unwrap_or("").to_owned();
    check_fields(&op, &v)?;
    let mut take = |k: &str| {
        v.as_object_mut()
            .and_then(|o| o.remove(k))
            .ok_or_else(|| format!("command `{op}` is missing `{k}`"))
    };
    let typed = |v: Value| serde_json::from_value(v).map_err(|e| e.to_string());
    match op.as_str() {
        "upsert" => {
            let docs = take("docs").or_else(|_| take("doc"))?;
            Ok(FfiCommand::Upsert { doc: None, docs: Some(mapper.docs_from_value(docs)?) })
        }
        "update" => {
            let docs = if let Ok(id) = take("id") {
                let mut changes = take("changes")?;
                let o = changes
                    .as_object_mut()
                    .ok_or_else(|| "`changes` must be an object of fields".to_owned())?;
                o.insert(mapper.id_name().to_owned(), id);
                changes
            } else {
                take("docs")?
            };
            let raw = serde_json::to_vec(&docs).map_err(|e| e.to_string())?;
            Ok(FfiCommand::Update { patches: mapper.parse_patches(&raw)? })
        }
        "sync_begin" => Ok(FfiCommand::SyncBegin {
            scope: mapper.read_filter(take("filter").unwrap_or_else(|_| serde_json::json!({})))?,
        }),
        "sync_put" => {
            let docs = mapper.docs_from_value(take("docs")?)?;
            Ok(FfiCommand::SyncPut { sync_id: typed(take("sync_id")?).map(|s: String| s)?, docs })
        }
        "delete" => {
            let ids = match take("ids") {
                Ok(ids) => mapper.parse_ids(&ids)?,
                Err(_) => vec![mapper.parse_ref(&take("id")?)?],
            };
            Ok(FfiCommand::Delete { id: None, ids: Some(ids) })
        }
        "get_doc" => Ok(FfiCommand::GetDoc { id: mapper.parse_ref(&take("id")?)? }),
        "get_docs" => Ok(FfiCommand::GetDocs { ids: mapper.parse_ids(&take("ids")?)? }),
        _ => serde_json::from_value(v).map_err(|e| e.to_string()),
    }
}

/// Runs a command, whose values `mapper` reads as its caller sends them.
fn execute(engine: &TalonEngine, mapper: &DocMapper, cmd: FfiCommand) -> FfiResponse {
    match cmd {
        FfiCommand::Search(body) => {
            let request = body.into_search_request(mapper);
            answer_search(engine.mapper(), request, |r| engine.search(r))
        }
        FfiCommand::Complete(body) => match body.into_complete_request(mapper) {
            Ok(request) => answer_complete(engine.complete(&request)),
            Err(e) => FfiResponse::err_code("invalid_request", e),
        },
        FfiCommand::Upsert { doc: Some(_), docs: Some(_) } => {
            FfiResponse::err_code("invalid_request", both("upsert", "doc", "docs"))
        }
        FfiCommand::Delete { id: Some(_), ids: Some(_) } => {
            FfiResponse::err_code("invalid_request", both("delete", "id", "ids"))
        }
        FfiCommand::Upsert { doc, docs } => {
            let Some(docs) = docs.or_else(|| doc.map(|d| vec![d])) else {
                return FfiResponse::err("command `upsert` needs `doc` or `docs`");
            };
            match engine.upsert(docs) {
                Ok(n) => FfiResponse::ok_count(n),
                Err(e) => FfiResponse::failed(&e),
            }
        }
        FfiCommand::Update { patches } => match engine.update(&patches) {
            Ok(r) => {
                let id_name = engine.mapper().id_name();
                let missing = r
                    .missing
                    .iter()
                    .filter_map(|&i| patches[i].fields.get(id_name).cloned())
                    .collect();
                FfiResponse { missing: Some(missing), ..FfiResponse::ok_count(r.updated) }
            }
            Err(e) => FfiResponse::failed(&e),
        },
        FfiCommand::SyncBegin { scope } => match engine.sync_begin(scope) {
            Ok(id) => FfiResponse { sync_id: Some(id), ..FfiResponse::empty_ok() },
            Err(e) => FfiResponse::failed(&e),
        },
        FfiCommand::SyncPut { sync_id, docs } => {
            engine.sync_put(&sync_id, docs).map_or_else(|e| FfiResponse::failed(&e), ok_sync)
        }
        FfiCommand::SyncCommit { sync_id, allow_empty } => {
            let done = engine.sync_commit(&sync_id, allow_empty);
            done.map_or_else(|e| FfiResponse::failed(&e), ok_sync)
        }
        FfiCommand::SyncAbort { sync_id } => match engine.sync_abort(&sync_id) {
            Ok(()) => FfiResponse::empty_ok(),
            Err(e) => FfiResponse::failed(&e),
        },
        FfiCommand::Delete { id, ids } => {
            let Some(ids) = ids.or_else(|| id.map(|i| vec![i])) else {
                return FfiResponse::err("command `delete` needs `id` or `ids`");
            };
            match engine.delete_refs(&ids) {
                Ok(n) => FfiResponse::ok_count(n),
                Err(e) => FfiResponse::failed(&e),
            }
        }
        FfiCommand::GetDoc { id } => {
            let doc = engine.get_refs(&[id]).map(|mut docs| docs.remove(0));
            found(doc, |doc| FfiResponse::ok_doc(doc.map(|d| mapped(engine, d))))
        }
        FfiCommand::GetDocs { ids } => {
            found(engine.get_refs(&ids), |docs| FfiResponse::ok_docs(mapped(engine, docs)))
        }
        FfiCommand::Persist {} => match engine.sync_wal() {
            Ok(()) => FfiResponse::empty_ok(),
            Err(e) => FfiResponse::failed(&e),
        },
        FfiCommand::FlushL0 { threads } => match engine.flush_l0(threads.max(1)) {
            Ok(_) => FfiResponse::ok_meta(engine.meta()),
            Err(e) => FfiResponse::failed(&e),
        },
        FfiCommand::Compact { threads } => match engine.compact(threads.max(1)) {
            Ok(meta) => FfiResponse::ok_meta(meta),
            Err(e) => FfiResponse::failed(&e),
        },
        FfiCommand::Stats {} => match engine.stats() {
            Ok((meta, sizes)) => FfiResponse::ok_stats(engine.schema().clone(), meta, &sizes),
            Err(e) => FfiResponse::failed(&e),
        },
    }
}

/// A large command as the clients write it, whose documents are read on several threads.
fn read_large_upsert(mapper: &DocMapper, raw: &str) -> Option<FfiCommand> {
    let docs = raw.strip_prefix(r#"{"op":"upsert","docs":"#)?.strip_suffix('}')?;
    let docs = mapper.parse_large_array(docs)?;
    Some(FfiCommand::Upsert { doc: None, docs: Some(docs) })
}

/// Reads a command for an index without settings, whose documents and IDs need no translation. The other way
/// explains what is wrong with those that it does not take.
fn read_plain(mapper: &DocMapper, raw: &str) -> Option<FfiCommand> {
    // Serde would also take a list with the values of a command.
    let command = raw.trim_start().starts_with('{').then(|| serde_json::from_str(raw).ok())??;
    let is_exact = match &command {
        FfiCommand::Upsert { doc, docs } => {
            doc.iter().chain(docs.iter().flatten()).all(|doc| mapper.is_exact(doc.id))
        }
        FfiCommand::SyncPut { docs, .. } => docs.iter().all(|doc| mapper.is_exact(doc.id)),
        FfiCommand::Delete { id, ids } => {
            id.iter().chain(ids.iter().flatten()).all(|id| mapper.is_exact(id.id))
        }
        FfiCommand::GetDoc { id } => mapper.is_exact(id.id),
        FfiCommand::GetDocs { ids } => ids.iter().all(|id| mapper.is_exact(id.id)),
        _ => changed_number(raw.as_bytes()).is_none(),
    };
    is_exact.then_some(command)
}

/// The answer as JSON.
fn to_json(answer: FfiResponse) -> Vec<u8> {
    if let Some(Mapped { mapper, inner }) = answer.search {
        let mut out = b"{\"ok\":true,\"search\":".to_vec();
        write_answer(&mut out, &inner, &mapper);
        out.push(b'}');
        return out;
    }
    serde_json::to_vec(&answer).unwrap_or_else(|_| b"{\"ok\":false}".to_vec())
}

/// Reads a search as this library's clients write it. The other way explains what is wrong.
fn read_search(mapper: &DocMapper, raw: &str) -> Option<Result<SearchRequest, String>> {
    struct Command<'a>(&'a DocMapper);
    impl<'de> Visitor<'de> for Command<'_> {
        type Value = Result<SearchRequest, String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a search")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            // `op`, as the text begins with it.
            map.next_entry::<IgnoredAny, IgnoredAny>()?;
            let body = SearchBody::deserialize(MapAccessDeserializer::new(map))?;
            Ok(body.into_search_request(self.0))
        }
    }
    if !raw.starts_with(r#"{"op":"search","#) || changed_number(raw.as_bytes()).is_some() {
        return None;
    }
    let mut text = serde_json::Deserializer::from_str(raw);
    let request = text.deserialize_map(Command(mapper)).ok()?;
    text.end().is_ok().then_some(request)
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
    let mapper = caller_mapper(engine.mapper());
    if let Some(request) = read_search(mapper, raw) {
        return to_json(answer_search(engine.mapper(), request, |r| engine.search(r)));
    }
    let typed = read_large_upsert(mapper, raw);
    let typed = typed.or_else(|| mapper.is_plain().then(|| read_plain(mapper, raw)).flatten());
    let cmd = typed.map_or_else(
        || {
            read_json(raw.as_bytes())
                .map_err(|e| e.to_string())
                .and_then(|v| read_mapped_command(mapper, v))
        },
        Ok,
    );
    let resp = match cmd {
        Ok(cmd) => execute(engine, mapper, cmd),
        Err(e) => FfiResponse::err_code("invalid_request", spelling_hint(&e).unwrap_or(e)),
    };
    to_json(resp)
}

/// Answers an [`IdsRequest`] in JSON with [`talonsearch_core::MatchingIds::into_packed`], or with an error
/// in the same form.
pub(crate) fn search_ids_packed(engine: &TalonEngine, raw: &str) -> Vec<u64> {
    let mapper = caller_mapper(engine.mapper());
    let request = read_asked::<IdsRequest>(raw.as_bytes());
    let error = match request.and_then(|r| r.into_search(mapper)) {
        Ok((request, limit)) => {
            match engine.search_ids(&request, limit).and_then(MatchingIds::into_packed) {
                Ok(ids) => return ids,
                Err(e) => unanswered(e),
            }
        }
        Err(e) => FfiResponse::err_code("invalid_request", spelling_hint(&e).unwrap_or(e)),
    };
    pack_json(serde_json::to_vec(&error).unwrap_or_default())
}

pub(crate) fn parse_schema_str(raw: Option<&str>) -> Result<IndexSchema, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(IndexSchema::default());
    };
    serde_json::from_str(s).map_err(|e| format!("invalid schema JSON: {e}"))
}

const FLAG_EXACT_TOTAL: u32 = 1;
const FLAG_PROXIMITY_BOOST: u32 = 2;
const FLAG_HAS_CUSTOMER: u32 = 4;
const FLAG_TYPED_WORDS_OFF: u32 = 8;

/// The error is what [`exec_json`] would answer.
#[expect(clippy::too_many_arguments, reason = "shared zero-JSON search helper for C-ABI and N-API")]
pub(crate) fn run_search_fast(
    engine: &TalonEngine,
    q_str: &str,
    limit: u32,
    flags: u32,
    customer: u32,
    filter: Option<&str>,
    out_ids: &mut [u64],
    out_scores: &mut [f32],
    out_total: &mut u64,
) -> Result<u32, String> {
    let said = |answer: FfiResponse| serde_json::to_string(&answer).unwrap_or_default();
    let refused =
        |e: String| said(FfiResponse::err_code("invalid_request", spelling_hint(&e).unwrap_or(e)));
    *out_total = 0;
    if limit == 0 || out_ids.is_empty() || out_scores.is_empty() {
        return Ok(0);
    }
    let lim = (limit as usize).clamp(1, FAST_MAX_LIMIT).min(out_ids.len()).min(out_scores.len());
    let mut req = parse_query_for(q_str, lim, engine.mapper());
    req.need_exact_total = (flags & FLAG_EXACT_TOTAL) != 0;
    req.enable_proximity_boost = (flags & FLAG_PROXIMITY_BOOST) != 0;
    req.typed_words_first = (flags & FLAG_TYPED_WORDS_OFF != 0).then_some(false);
    if let Some(filter) = filter {
        let mapper = caller_mapper(engine.mapper());
        let filter = read_asked::<AskedFilter>(filter.as_bytes()).map_err(refused)?;
        req.filter = mapper.read_filter(filter).map_err(refused)?;
    }
    // Beside a filter that names a customer too, neither may widen the other.
    if (flags & FLAG_HAS_CUSTOMER) != 0 {
        if engine.schema().fields.customer().is_none() {
            return Err(refused(
                "this index has no field with the word `customer` to filter by".to_owned(),
            ));
        }
        if req.filter.tenant_id.is_some() || req.filter.tenant_ids.is_some() {
            return Err(refused("the customer is given twice".to_owned()));
        }
        req.filter.tenant_id = Some(customer);
    }
    req.check_size().map_err(refused)?;
    let resp = engine.search(&req).map_err(|e| said(unanswered(e)))?;
    *out_total = resp.total_hits;
    let n = resp.hits.len().min(lim);
    for (i, hit) in resp.hits.iter().take(n).enumerate() {
        out_ids[i] = hit.id;
        out_scores[i] = hit.score;
    }
    Ok(n as u32)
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
    serde_json::to_string(&FfiResponse::err(why)).unwrap_or_default()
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
        || out_ids.is_null()
        || out_scores.is_null()
        || out_total.is_null()
    {
        set_last_error(refusal("null pointer passed to talon_search_filtered"));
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
        let lim = (limit as usize).clamp(1, FAST_MAX_LIMIT);
        let ids_slice = std::slice::from_raw_parts_mut(out_ids, lim);
        let scores_slice = std::slice::from_raw_parts_mut(out_scores, lim);
        clear_last_error();
        run_search_fast(
            &*handle,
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
    let answer = (|| {
        SeveralIndexes::check_count(count)?;
        let engines = engines()?;
        let mut command = read_json(raw.as_bytes()).map_err(|e| e.to_string())?;
        let o = command.as_object_mut().ok_or("the command must be an object")?;
        let op = o.remove("op");
        let names = o.remove("indexes").ok_or("missing `indexes`")?;
        let names: Vec<String> =
            serde_json::from_value(names).map_err(|e| format!("`indexes`: {e}"))?;
        if names.len() != engines.len() {
            return Err(format!("{} names for {} indexes", names.len(), engines.len()));
        }
        let named = names.iter().map(String::as_str).zip(engines).collect();
        let indexes = SeveralIndexes::new(named)?;
        // The rest is the body of the server's route.
        let mapper = caller_mapper(indexes.mapper());
        let wrong = |e: serde_json::Error| e.to_string();
        match op.as_ref().and_then(Value::as_str) {
            Some("search") => {
                let body: SearchBody = serde_json::from_value(command).map_err(wrong)?;
                let request = body.into_search_request(mapper);
                Ok(answer_search(mapper, request, |r| indexes.search(r)))
            }
            Some("complete") => {
                let body: CompleteBody = serde_json::from_value(command).map_err(wrong)?;
                Ok(answer_complete(indexes.complete(&body.into_complete_request(mapper)?)))
            }
            _ => Err("several indexes take only `search` and `complete`".to_owned()),
        }
    })();
    let resp = answer.unwrap_or_else(|e: String| {
        FfiResponse::err_code("invalid_request", spelling_hint(&e).unwrap_or(e))
    });
    to_json(resp)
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
            Err(e) => to_json(FfiResponse::err(e)),
        }
    }));
    let s = answer.unwrap_or_else(|_| {
        br#"{"ok":false,"error":"internal panic inside talon_exec_json_several"}"#.to_vec()
    });
    CString::new(s).unwrap_or_else(|_| c"{\"ok\":false}".to_owned()).into_raw()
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
        Ok(Some(raw)) => exec_json(&*handle, raw),
        Ok(None) => to_json(FfiResponse::err("empty command JSON")),
        Err(e) => to_json(FfiResponse::err(e)),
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
    if handle.is_null() || request_json.is_null() || out_len.is_null() {
        set_last_error("null pointer passed to talon_search_ids");
        return std::ptr::null_mut();
    }
    *out_len = 0;
    let found = catch_unwind(AssertUnwindSafe(|| match cstr_strict(request_json) {
        Ok(raw) => search_ids_packed(&*handle, raw.unwrap_or("")),
        Err(e) => pack_json(serde_json::to_vec(&FfiResponse::err(e)).unwrap_or_default()),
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
    use serde_json::json;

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

    /// As over HTTP: a document of an index without settings has an ID, a title and a body.
    #[test]
    fn an_index_without_settings_refuses_other_fields_in_every_write() {
        let dir = std::env::temp_dir().join(format!("talon_ffi_plain_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let ask = |command: &str| -> Value {
            serde_json::from_slice(&exec_json(&engine, command)).unwrap()
        };
        let sync = ask(r#"{"op":"sync_begin"}"#)["sync_id"].as_str().unwrap().to_owned();
        let many = (10..3_000).map(|id| format!(r#",{{"id":{id},"body":"mug"}}"#));
        let many = many.collect::<Vec<_>>().concat();
        for field in ["tenant_id", "category", "status", "year", "code", "extra", "key"] {
            for value in ["7", r#""7""#, "null"] {
                let doc = format!(r#"{{"id":1,"title":"Mug","{field}":{value}}}"#);
                for command in [
                    format!(r#"{{"op":"upsert","doc":{doc}}}"#),
                    format!(r#"{{"op":"upsert","docs":[{doc}]}}"#),
                    format!(r#"{{"op":"upsert","docs":[{doc}{many}]}}"#),
                    format!(r#"{{"op":"sync_put","sync_id":"{sync}","docs":[{doc}]}}"#),
                    format!(r#"{{"op":"update","docs":[{doc}]}}"#),
                ] {
                    let said = ask(&command);
                    // An update of a document that is not there writes nothing either.
                    let why = said["error"].as_str().unwrap_or_default();
                    let is_refused = why.contains(&format!("unknown field `{field}`"));
                    assert!(is_refused || said["missing"] == json!([1]), "{field}: {said}");
                }
            }
        }
        assert_eq!(engine.sizes().documents, 0);
        // What JavaScript may have rounded is refused in the short form of a command too.
        let mapper = engine.mapper().for_javascript();
        for id in [1u64 << 53, (1 << 53) - 1] {
            for command in [
                format!(r#"{{"op":"upsert","doc":{{"id":{id}}}}}"#),
                format!(r#"{{"op":"upsert","docs":[{{"id":1}},{{"id":{id}}}]}}"#),
                format!(r#"{{"op":"sync_put","sync_id":"{sync}","docs":[{{"id":{id}}}]}}"#),
                format!(r#"{{"op":"delete","id":{id}}}"#),
                format!(r#"{{"op":"delete","ids":[1,{id}]}}"#),
                format!(r#"{{"op":"get_doc","id":{id}}}"#),
                format!(r#"{{"op":"get_docs","ids":[{id}]}}"#),
            ] {
                let is_right = id < 1 << 53;
                assert_eq!(read_plain(mapper, &command).is_some(), is_right, "{command}");
                let long = read_json(command.as_bytes()).unwrap();
                assert_eq!(read_mapped_command(mapper, long).is_ok(), is_right, "{command}");
            }
        }
        drop(engine);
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

    /// The short ways to read a command, and to search without JSON, get the same odd inputs as the long one.
    #[test]
    fn a_short_way_does_what_the_long_one_does() {
        use std::fmt::Write;
        const ODD: [&str; 34] = [
            "null",
            "\"\"",
            "\"mug\"",
            "\"a\\u0000\"",
            "\"\\ud800\"",
            "true",
            "0",
            "-0",
            "7",
            "007",
            "1.0",
            "1e2",
            "2.5",
            "-1",
            "4294967295",
            "4294967296",
            "9007199254740993",
            "18446744073709551615",
            "18446744073709551616",
            "[]",
            "[null]",
            "[7]",
            "[7,\"b\"]",
            "[1,1]",
            "{}",
            "{\"min\":2020}",
            "{\"min\":null}",
            "{\"not\":7}",
            "{\"not\":[]}",
            "{\"min\":1,\"min\":2}",
            "\"7\"",
            "\"2020\"",
            "nul",
            "",
        ];
        let seed = std::cell::Cell::new(9u64);
        let below = |n: usize| {
            let next =
                seed.get().wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            seed.set(next);
            (next >> 33) as usize % n
        };
        let dir = std::env::temp_dir().join(format!("talon_ffi_ways_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let own =
            r#"{"fields":{"title":"title","shop":"customer","kind":"filter","year":"number"}}"#;
        for (name, schema) in [("plain", "{}"), ("own", own)] {
            let schema = parse_schema_str(Some(schema)).unwrap();
            let engine = TalonEngine::create_empty(&dir.join(name), schema).unwrap();
            let is_plain = engine.mapper().is_plain();
            let (mut read, mut left) = (0, 0);
            for _ in 0..100_000 {
                let ops = [
                    "search", "complete", "upsert", "sync_put", "delete", "get_doc", "get_docs",
                    "update",
                ];
                let names = [
                    "q",
                    "filter",
                    "docs",
                    "doc",
                    "id",
                    "ids",
                    "limit",
                    "sort",
                    "sync_id",
                    "query",
                    "highlight",
                    "x",
                ];
                let doc = || {
                    let of = |_| {
                        let name = ["id", "title", "body", "shop", "kind", "year"][below(6)];
                        format!("\"{name}\":{}", ODD[below(ODD.len())])
                    };
                    let fields: Vec<_> = (0..2).map(of).collect();
                    format!("{{\"id\":7,{}}}", fields[usize::from(fields[0].starts_with("\"id"))])
                };
                let docs = [doc(), doc()];
                let mut raw = format!("{{\"op\":\"{}\"", ops[below(ops.len())]);
                for _ in 0..=below(3) {
                    let value = match below(5) {
                        0 => docs[0].clone(),
                        1 => format!("[{}]", docs.join(",")),
                        2 => "\"mug\"".to_owned(),
                        _ => ODD[below(ODD.len())].to_owned(),
                    };
                    write!(raw, ",\"{}\":{value}", names[below(names.len())]).unwrap();
                }
                raw += "}";
                for mapper in [engine.mapper(), engine.mapper().for_javascript()] {
                    let long = || {
                        let value = read_json(raw.as_bytes()).map_err(|e| e.to_string())?;
                        read_mapped_command(mapper, value)
                    };
                    if let Some(short) = read_search(mapper, &raw) {
                        let long = long().and_then(|command| match command {
                            FfiCommand::Search(body) => body.into_search_request(mapper),
                            other => Err(format!("{other:?}")),
                        });
                        assert_eq!(format!("{short:?}"), format!("{long:?}"), "{raw}");
                        read += 1;
                        continue;
                    }
                    let short = is_plain.then(|| read_plain(mapper, &raw)).flatten();
                    let Some(short) = short else {
                        left += 1;
                        continue;
                    };
                    let long = long();
                    // One document or ID is the same as a list with it.
                    let listed = |command: FfiCommand| match command {
                        FfiCommand::Upsert { doc: Some(doc), docs: None } => {
                            FfiCommand::Upsert { doc: None, docs: Some(vec![doc]) }
                        }
                        FfiCommand::Delete { id: Some(id), ids: None } => {
                            FfiCommand::Delete { id: None, ids: Some(vec![id]) }
                        }
                        other => other,
                    };
                    let [short, long] = [Ok(short), long]
                        .map(|read| read.map(|read| format!("{:?}", listed(read))));
                    assert_eq!(short, long, "{raw}");
                    read += 1;
                }
            }
            assert!(read > 1_000 && left > 1_000, "{read} {left}");
            assert!(read_plain(engine.mapper(), r#"["get_doc",1]"#).is_none());

            let docs = if is_plain {
                r#"[{"id":1,"title":"mug"},{"id":2,"title":"mug"}]"#
            } else {
                r#"[{"id":1,"title":"mug","shop":7,"kind":"b","year":2020},{"id":2,"title":"mug","shop":8}]"#
            };
            let added = exec_json(&engine, &format!(r#"{{"op":"upsert","docs":{docs}}}"#));
            assert_eq!(String::from_utf8(added).unwrap(), r#"{"ok":true,"count":2}"#);
            let (mut found, mut refused) = (0, 0);
            for _ in 0..20_000 {
                let of = |_| {
                    let name = ["title", "shop", "kind", "year", "nothing"][below(5)];
                    format!("\"{name}\":{}", ODD[below(ODD.len())])
                };
                let fields: Vec<_> = (0..[0, 1, 1, 2][below(4)]).map(of).collect();
                let filter = if below(20) == 0 {
                    ODD[below(ODD.len() - 2)].to_owned()
                } else {
                    format!("{{{}}}", fields.join(","))
                };
                let q = ["mug", "", "*", "\\\"mug", "@title mug", "nothing"][below(6)];
                let raw = format!(
                    r#"{{"op":"search","q":"{q}","filter":{filter},"need_exact_total":true}}"#
                );
                let long: Value = serde_json::from_slice(&exec_json(&engine, &raw)).unwrap();
                let (mut ids, mut scores, mut total) = ([0; 9], [0.0; 9], 0);
                let flags = FLAG_EXACT_TOTAL | FLAG_PROXIMITY_BOOST;
                let q = q.replace('\\', "");
                let short = run_search_fast(
                    &engine,
                    &q,
                    9,
                    flags,
                    0,
                    Some(&filter),
                    &mut ids,
                    &mut scores,
                    &mut total,
                );
                match short {
                    Ok(count) => {
                        let hits = long["search"]["hits"]
                            .as_array()
                            .unwrap_or_else(|| panic!("{raw}: {long}"));
                        let wanted: Vec<_> =
                            hits.iter().map(|hit| hit["id"].as_u64().unwrap()).collect();
                        assert_eq!(ids[..count as usize], wanted, "{raw}");
                        assert_eq!(total, long["search"]["total_hits"], "{raw}");
                        found += count;
                    }
                    Err(short) => {
                        let short: Value = serde_json::from_str(&short).unwrap();
                        assert_eq!(short["code"], long["code"], "{raw}");
                        // The place of an error of the JSON is in the filter, or in the whole command.
                        let [short, long] = [&short, &long].map(|said| {
                            let why = said["error"].as_str().unwrap();
                            why.split(" at line ").next().unwrap().to_owned()
                        });
                        assert_eq!(short, long, "{raw}");
                        refused += 1;
                    }
                }
            }
            assert!(found > 500 && refused > 1_000, "{found} {refused}");
        }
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
}
