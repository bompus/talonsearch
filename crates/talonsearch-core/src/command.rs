//! Commands in JSON, for programs that have the engine in them: the C library and WebAssembly.

use crate::doc::{not_null, Completions, DocInput, FilterSpec, SearchRequest, SearchResponse};
use crate::json::{from_text, reader};
use crate::parser::parse_query_for;
use crate::schema::IndexSchema;
use crate::segment::SegmentMeta;
use crate::{
    changed_number, default_threads, is_damaged, is_search_timeout, is_search_too_large, pack_json,
    read_asked, read_json, spelling_hint, write_answer, AskedFilter, CompleteBody, DocMapper,
    DocPatch, DocRef, IdsRequest, IndexSizes, Mapped, MatchingIds, PlainDoc, SearchBody,
    SeveralIndexes, SyncReport, TalonEngine, WriterHealth, HAS_MEMORY,
};
use serde::de::value::MapAccessDeserializer;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::marker::PhantomData;
use std::sync::Arc;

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

#[derive(Debug)]
enum Command {
    /// The body of the server's `POST /indexes/:name/search`.
    Search(Box<SearchBody>),
    /// The body of `POST /indexes/:name/complete`.
    Complete(CompleteBody),
    /// The engine picks the write path for the batch size.
    Upsert {
        docs: Vec<DocInput>,
    },
    Update {
        patches: Vec<DocPatch>,
    },
    SyncBegin {
        scope: FilterSpec,
    },
    SyncPut {
        sync_id: String,
        docs: Vec<DocInput>,
    },
    SyncCommit(SyncCommit),
    SyncAbort {
        sync_id: String,
    },
    Delete {
        ids: Vec<DocRef>,
    },
    GetDoc {
        id: DocRef,
    },
    GetDocs {
        ids: Vec<DocRef>,
    },
    /// Returns once every write that finished before the call survives a power loss.
    Persist,
    #[cfg_attr(target_family = "wasm", expect(dead_code, reason = "unused on wasm"))]
    FlushL0(Threads),
    #[cfg_attr(target_family = "wasm", expect(dead_code, reason = "unused on wasm"))]
    Compact(Threads),
    #[cfg_attr(target_family = "wasm", expect(dead_code, reason = "unused on wasm"))]
    WriteBundle(WriteBundle),
    Stats,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncCommit {
    sync_id: String,
    #[serde(default)]
    allow_empty: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncAbort {
    sync_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Threads {
    #[serde(default = "default_threads")]
    threads: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteBundle {
    path: String,
    #[serde(default)]
    expected_schema_json: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

/// A write or a read of documents in an index without settings, where nothing needs translating.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlainCommand {
    op: String,
    #[serde(default, deserialize_with = "plain_doc")]
    doc: Option<DocInput>,
    #[serde(default, deserialize_with = "some_plain_docs")]
    docs: Option<Vec<DocInput>>,
    #[serde(default, deserialize_with = "not_null")]
    sync_id: Option<String>,
    #[serde(default, deserialize_with = "not_null")]
    id: Option<DocRef>,
    #[serde(default, deserialize_with = "not_null")]
    ids: Option<Vec<DocRef>>,
}

#[derive(Debug, Serialize)]
struct Answer {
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
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub l0_docs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writer_health: Option<WriterHealth>,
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

impl Answer {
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
            bytes: None,
            l0_docs: None,
            segment_count: None,
            writer_health: None,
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
    #[cfg(not(target_family = "wasm"))]
    fn ok_meta(meta: SegmentMeta) -> Self {
        Self { meta: Some(meta), ..Self::empty_ok() }
    }
    fn ok_stats(
        schema: IndexSchema,
        meta: SegmentMeta,
        sizes: &IndexSizes,
        writer_health: Option<WriterHealth>,
    ) -> Self {
        Self {
            schema: Some(schema),
            meta: Some(meta),
            documents: Some(sizes.documents),
            l0_docs: Some(sizes.memory_documents),
            segment_count: Some(sizes.segments),
            writer_health,
            ..Self::empty_ok()
        }
    }
    fn ok_count(count: usize) -> Self {
        Self { count: Some(count), ..Self::empty_ok() }
    }
    fn err(msg: impl ToString) -> Self {
        Self { ok: false, code: Some("error"), error: Some(msg.to_string()), ..Self::empty_ok() }
    }
    fn failed(e: &std::io::Error) -> Self {
        let code = if is_damaged(e) {
            "index_damaged"
        } else if e.kind() == std::io::ErrorKind::PermissionDenied && e.raw_os_error().is_none() {
            "read_only"
        } else {
            "error"
        };
        Self::err_code(code, e)
    }
    fn err_code(code: &'static str, msg: impl ToString) -> Self {
        Self { ok: false, code: Some(code), error: Some(msg.to_string()), ..Self::empty_ok() }
    }
}

fn mapped<T>(engine: &TalonEngine, inner: T) -> Mapped<T> {
    Mapped { mapper: Arc::clone(engine.mapper()), inner }
}

/// Answers a search of one index or of several.
#[inline]
fn answer_search(
    mapper: &Arc<DocMapper>,
    request: Result<SearchRequest, String>,
    search: impl FnOnce(&SearchRequest) -> std::io::Result<SearchResponse>,
) -> Answer {
    let request = match request.and_then(|r| r.check_size().map(|()| r)) {
        Ok(request) => request,
        Err(msg) => return Answer::err_code("invalid_request", msg),
    };
    found(search(&request), |r| Answer::ok_search(Mapped { mapper: Arc::clone(mapper), inner: r }))
}

fn answer_complete(completed: std::io::Result<Completions>) -> Answer {
    found(completed, |found| Answer { completions: Some(found.completions), ..Answer::empty_ok() })
}

/// The answer with what was read, or the error of a stored document that cannot be read.
fn found<T>(read: std::io::Result<T>, answer: impl FnOnce(T) -> Answer) -> Answer {
    read.map_or_else(unanswered, answer)
}

/// Why there is no answer: the search was stopped, invalid, met a write, or a part of the index cannot be read.
fn unanswered(e: std::io::Error) -> Answer {
    let code = match () {
        () if is_search_timeout(&e) => "search_timeout",
        () if is_search_too_large(&e) => "invalid_request",
        () if e.kind() == std::io::ErrorKind::InvalidInput && !is_damaged(&e) => "invalid_request",
        () if e.kind() == std::io::ErrorKind::ResourceBusy && !is_damaged(&e) => "index_busy",
        () => "index_damaged",
    };
    Answer::err_code(code, e)
}

fn ok_sync(report: SyncReport) -> Answer {
    Answer { sync: Some(report), ..Answer::empty_ok() }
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

/// Reads the rest of a command from its text, as [`read_command`] does, or there would be a second reader for
/// each type.
fn typed<T: serde::de::DeserializeOwned>(rest: &Value) -> Result<T, String> {
    from_text(&rest.to_string()).map_err(|e| {
        // The place is not one in the caller's text.
        let why = e.to_string();
        why.rsplit_once(" at line ").map_or(why.clone(), |(why, _)| why.to_owned())
    })
}

/// Reads a command whose documents, IDs or filters need translating (or explaining).
fn read_mapped_command(mapper: &DocMapper, mut v: Value) -> Result<Command, String> {
    let fields = v.as_object_mut().ok_or("the command must be an object")?;
    let Value::String(op) = fields.remove("op").ok_or("missing field `op`")? else {
        return Err("`op` must be a text".to_owned());
    };
    // Says so before it looks at the documents, and a page that only reads does not download how.
    let is_write = matches!(
        &*op,
        "upsert" | "update" | "delete" | "sync_begin" | "sync_put" | "sync_commit" | "sync_abort"
    );
    if !HAS_MEMORY && is_write {
        return Ok(Command::Delete { ids: Vec::new() });
    }
    check_fields(&op, &v)?;
    let mut take = |k: &str| {
        v.as_object_mut()
            .and_then(|o| o.remove(k))
            .ok_or_else(|| format!("command `{op}` is missing `{k}`"))
    };
    match op.as_str() {
        "upsert" if HAS_MEMORY => {
            let docs = take("docs").or_else(|_| take("doc"))?;
            Ok(Command::Upsert { docs: mapper.docs_from_value(docs)? })
        }
        "update" if HAS_MEMORY => {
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
            Ok(Command::Update { patches: mapper.parse_patches(&raw)? })
        }
        "sync_begin" if HAS_MEMORY => Ok(Command::SyncBegin {
            scope: mapper.read_filter(take("filter").unwrap_or_else(|_| serde_json::json!({})))?,
        }),
        "sync_put" if HAS_MEMORY => {
            let docs = mapper.docs_from_value(take("docs")?)?;
            Ok(Command::SyncPut { sync_id: typed(&take("sync_id")?)?, docs })
        }
        "delete" if HAS_MEMORY => {
            let ids = match take("ids") {
                Ok(ids) => mapper.parse_ids(&ids)?,
                Err(_) => vec![mapper.parse_ref(&take("id")?)?],
            };
            Ok(Command::Delete { ids })
        }
        "get_doc" => Ok(Command::GetDoc { id: mapper.parse_ref(&take("id")?)? }),
        "get_docs" => Ok(Command::GetDocs { ids: mapper.parse_ids(&take("ids")?)? }),
        "search" => typed(&v).map(Command::Search),
        "complete" => typed(&v).map(Command::Complete),
        "sync_commit" if HAS_MEMORY => typed(&v).map(Command::SyncCommit),
        "sync_abort" if HAS_MEMORY => typed(&v).map(|SyncAbort { sync_id }| Command::SyncAbort { sync_id }),
        "persist" => typed(&v).map(|NoFields {}| Command::Persist),
        "flush_l0" => typed(&v).map(Command::FlushL0),
        "compact" => typed(&v).map(Command::Compact),
        "write_bundle" => typed(&v).map(Command::WriteBundle),
        "stats" => typed(&v).map(|NoFields {}| Command::Stats),
        _ => Err(format!(
            "unknown variant `{op}`, expected one of `search`, `complete`, `upsert`, `update`, `sync_begin`, `sync_put`, `sync_commit`, `sync_abort`, `delete`, `get_doc`, `get_docs`, `persist`, `flush_l0`, `compact`, `write_bundle`, `stats`"
        )),
    }
}

/// Runs a command, whose values `mapper` reads as its caller sends them.
fn execute(engine: &TalonEngine, mapper: &DocMapper, cmd: Command) -> Answer {
    match cmd {
        Command::Upsert { .. }
        | Command::Update { .. }
        | Command::SyncBegin { .. }
        | Command::SyncPut { .. }
        | Command::SyncCommit(_)
        | Command::SyncAbort { .. }
        | Command::Delete { .. }
            if !HAS_MEMORY =>
        {
            Answer::err_code("read_only", "bundle index is read-only")
        }
        Command::Search(body) => {
            let request = body.into_search_request(mapper);
            answer_search(engine.mapper(), request, |r| engine.search(r))
        }
        Command::Complete(body) => match body.into_complete_request(mapper) {
            Ok(request) => answer_complete(engine.complete(&request)),
            Err(e) => Answer::err_code("invalid_request", e),
        },
        Command::Upsert { docs } => match engine.upsert(docs) {
            Ok(n) => Answer::ok_count(n),
            Err(e) => Answer::failed(&e),
        },
        Command::Update { patches } => match engine.update(&patches) {
            Ok(r) => {
                let id_name = engine.mapper().id_name();
                let missing = r
                    .missing
                    .iter()
                    .filter_map(|&i| patches[i].fields.get(id_name).cloned())
                    .collect();
                Answer { missing: Some(missing), ..Answer::ok_count(r.updated) }
            }
            Err(e) => Answer::failed(&e),
        },
        Command::SyncBegin { scope } => match engine.sync_begin(scope) {
            Ok(id) => Answer { sync_id: Some(id), ..Answer::empty_ok() },
            Err(e) => Answer::failed(&e),
        },
        Command::SyncPut { sync_id, docs } => {
            engine.sync_put(&sync_id, docs).map_or_else(|e| Answer::failed(&e), ok_sync)
        }
        Command::SyncCommit(SyncCommit { sync_id, allow_empty }) => {
            let done = engine.sync_commit(&sync_id, allow_empty);
            done.map_or_else(|e| Answer::failed(&e), ok_sync)
        }
        Command::SyncAbort { sync_id } => match engine.sync_abort(&sync_id) {
            Ok(()) => Answer::empty_ok(),
            Err(e) => Answer::failed(&e),
        },
        Command::Delete { ids } => match engine.delete_refs(&ids) {
            Ok(n) => Answer::ok_count(n),
            Err(e) => Answer::failed(&e),
        },
        Command::GetDoc { id } => {
            let doc = engine.get_refs(&[id]).map(|mut docs| docs.remove(0));
            found(doc, |doc| Answer::ok_doc(doc.map(|d| mapped(engine, d))))
        }
        Command::GetDocs { ids } => {
            found(engine.get_refs(&ids), |docs| Answer::ok_docs(mapped(engine, docs)))
        }
        #[cfg(target_family = "wasm")]
        Command::Persist | Command::FlushL0(_) | Command::Compact(_) | Command::WriteBundle(_) => {
            Answer::err("this command is not available in the browser")
        }
        #[cfg(not(target_family = "wasm"))]
        Command::Persist => match engine.sync_wal() {
            Ok(()) => Answer::empty_ok(),
            Err(e) => Answer::failed(&e),
        },
        #[cfg(not(target_family = "wasm"))]
        Command::FlushL0(Threads { threads }) => match engine.flush_l0(threads.max(1)) {
            Ok(_) => Answer::ok_meta(engine.meta()),
            Err(e) => Answer::failed(&e),
        },
        #[cfg(not(target_family = "wasm"))]
        Command::Compact(Threads { threads }) => match engine.compact(threads.max(1)) {
            Ok(meta) => Answer::ok_meta(meta),
            Err(e) => Answer::failed(&e),
        },
        #[cfg(not(target_family = "wasm"))]
        Command::WriteBundle(WriteBundle { path, expected_schema_json }) => {
            if let Some(raw_schema) = expected_schema_json {
                let expected: IndexSchema = match crate::read_asked(raw_schema.as_bytes()) {
                    Ok(schema) => schema,
                    Err(e) => return Answer::err_code("invalid_request", e),
                };
                if expected.fields.has_private() {
                    return Answer::err_code(
                        "invalid_request",
                        "cannot create a browser bundle because its config declares `private` fields",
                    );
                }
                if let Some(changed) = engine.schema().differs_in(&expected) {
                    return Answer::err_code(
                        "invalid_request",
                        format!(
                            "cannot create a browser bundle because its configured `{changed}` differs from the built index; rebuild it first"
                        ),
                    );
                }
            }
            match engine.write_bundle_file(std::path::Path::new(&path)) {
                Ok(stats) => Answer {
                    documents: Some(stats.documents),
                    bytes: Some(stats.bytes),
                    ..Answer::empty_ok()
                },
                Err(e) => Answer::failed(&e),
            }
        }
        Command::Stats => match engine.stats() {
            Ok((meta, sizes)) => {
                Answer::ok_stats(engine.schema().clone(), meta, &sizes, engine.writer_health())
            }
            Err(e) => Answer::failed(&e),
        },
    }
}

/// A large command as the clients write it, whose documents are read on several threads.
fn read_large_upsert(mapper: &DocMapper, raw: &str) -> Option<Command> {
    if !HAS_MEMORY {
        return None;
    }
    let docs = raw.strip_prefix(r#"{"op":"upsert","docs":"#)?.strip_suffix('}')?;
    let docs = mapper.parse_large_array(docs)?;
    Some(Command::Upsert { docs })
}

/// Reads a command for an index without settings, whose documents and IDs need no translation. The other way
/// reads all other commands, and explains what is wrong with those that this does not take.
fn read_plain(mapper: &DocMapper, raw: &str) -> Option<Command> {
    if !HAS_MEMORY {
        return None;
    }
    // Serde would also take a list with the values of a command.
    let command: PlainCommand =
        raw.trim_start().starts_with('{').then(|| from_text(raw).ok())??;
    let PlainCommand { op, doc, docs, sync_id, id, ids } = command;
    let numbers = doc.iter().chain(docs.iter().flatten()).map(|doc| doc.id);
    let mut numbers = numbers.chain(id.iter().chain(ids.iter().flatten()).map(|id| id.id));
    if !numbers.all(|id| mapper.is_exact(id)) {
        return None;
    }
    Some(match (op.as_str(), doc, docs, sync_id, id, ids) {
        ("upsert", Some(doc), None, None, None, None) => Command::Upsert { docs: vec![doc] },
        ("upsert", None, Some(docs), None, None, None) => Command::Upsert { docs },
        ("sync_put", None, Some(docs), Some(sync_id), None, None) => {
            Command::SyncPut { sync_id, docs }
        }
        ("delete", None, None, None, Some(id), None) => Command::Delete { ids: vec![id] },
        ("delete", None, None, None, None, Some(ids)) => Command::Delete { ids },
        ("get_doc", None, None, None, Some(id), None) => Command::GetDoc { id },
        ("get_docs", None, None, None, None, Some(ids)) => Command::GetDocs { ids },
        _ => return None,
    })
}

/// The answer as JSON.
#[inline]
fn to_json(answer: Answer) -> Vec<u8> {
    if let Some(Mapped { mapper, inner }) = answer.search {
        let mut out = b"{\"ok\":true,\"search\":".to_vec();
        write_answer(&mut out, &inner, &mapper);
        out.push(b'}');
        return out;
    }
    serde_json::to_vec(&answer).unwrap_or_else(|_| b"{\"ok\":false}".to_vec())
}

/// Reads what follows `start` as this library's clients write it, with no look at other forms. The other way
/// explains what is wrong.
#[inline]
fn read_body<T: serde::de::DeserializeOwned>(raw: &str, start: &str) -> Option<T> {
    struct Body<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Body<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a command")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<T, A::Error> {
            // `op`, as the text begins with it.
            map.next_entry::<IgnoredAny, IgnoredAny>()?;
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }
    if !raw.starts_with(start) || changed_number(raw.as_bytes()).is_some() {
        return None;
    }
    let mut text = reader(raw);
    let body = text.deserialize_map(Body(PhantomData)).ok()?;
    text.end().is_ok().then_some(body)
}

/// Runs a command in JSON, whose values `mapper` reads, and answers in JSON.
// Inlined with what a search passes through, or freeing the hits costs a call for each.
#[inline]
pub fn run(engine: &TalonEngine, mapper: &DocMapper, raw: &str) -> Vec<u8> {
    if let Some(body) = read_body::<SearchBody>(raw, r#"{"op":"search","#) {
        let request = body.into_search_request(mapper);
        return to_json(answer_search(engine.mapper(), request, |r| engine.search(r)));
    }
    let typed = read_body(raw, r#"{"op":"complete","#).map(Command::Complete);
    let typed = typed.or_else(|| read_large_upsert(mapper, raw));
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
        Err(e) => Answer::err_code("invalid_request", spelling_hint(&e).unwrap_or(e)),
    };
    to_json(resp)
}

/// Answers an [`IdsRequest`] in JSON with [`MatchingIds::into_packed`], or with an error
/// in the same form.
pub fn search_ids(engine: &TalonEngine, mapper: &DocMapper, raw: &str) -> Vec<u64> {
    let request = read_asked::<IdsRequest>(raw.as_bytes());
    let error = match request.and_then(|r| r.into_search_with_scores(mapper)) {
        Ok((request, limit, include_scores)) => {
            let found = if include_scores {
                engine.search_ids_scored(&request, limit)
            } else {
                engine.search_ids(&request, limit)
            };
            match found.and_then(MatchingIds::into_packed) {
                Ok(ids) => return ids,
                Err(e) => unanswered(e),
            }
        }
        Err(e) => Answer::err_code("invalid_request", spelling_hint(&e).unwrap_or(e)),
    };
    pack_json(serde_json::to_vec(&error).unwrap_or_default())
}

/// Runs a command on `count` indexes, which are read only if a search takes so many.
pub fn run_on_several<'a>(
    count: usize,
    engines: impl FnOnce() -> Result<Vec<&'a TalonEngine>, String>,
    mapper_for: impl Fn(&Arc<DocMapper>) -> &Arc<DocMapper>,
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
        let mapper = mapper_for(indexes.mapper());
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
        Answer::err_code("invalid_request", spelling_hint(&e).unwrap_or(e))
    });
    to_json(resp)
}

/// What a command answers that could not be run.
pub fn failed(why: impl ToString) -> Vec<u8> {
    to_json(Answer::err(why))
}

pub const FAST_MAX_LIMIT: usize = 256;
const FLAG_EXACT_TOTAL: u32 = 1;
const FLAG_PROXIMITY_BOOST: u32 = 2;
const FLAG_HAS_CUSTOMER: u32 = 4;
const FLAG_TYPED_WORDS_OFF: u32 = 8;

/// The error is what [`run`] would answer.
#[expect(clippy::too_many_arguments, reason = "shared zero-JSON search helper for C-ABI and N-API")]
pub fn run_search_fast(
    engine: &TalonEngine,
    caller_mapper: impl Fn(&Arc<DocMapper>) -> &Arc<DocMapper>,
    q_str: &str,
    limit: u32,
    flags: u32,
    customer: u32,
    filter: Option<&str>,
    out_ids: &mut [u64],
    out_scores: &mut [f32],
    out_total: &mut u64,
) -> Result<u32, String> {
    let said = |answer: Answer| serde_json::to_string(&answer).unwrap_or_default();
    let refused =
        |e: String| said(Answer::err_code("invalid_request", spelling_hint(&e).unwrap_or(e)));
    *out_total = 0;
    let lim = (limit as usize).min(FAST_MAX_LIMIT).min(out_ids.len()).min(out_scores.len());
    let mut req = parse_query_for(q_str, lim.max(1), engine.mapper());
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
    engine.schema().check_customer_filter(&req.filter).map_err(|e| said(unanswered(e)))?;
    req.check_size().map_err(refused)?;
    if lim == 0 {
        return Ok(0);
    }
    let resp = engine.search(&req).map_err(|e| said(unanswered(e)))?;
    *out_total = resp.total_hits;
    let n = resp.hits.len().min(lim);
    for (i, hit) in resp.hits.iter().take(n).enumerate() {
        out_ids[i] = hit.id;
        out_scores[i] = hit.score;
    }
    Ok(n as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// As over HTTP: a document of an index without settings has an ID, a title and a body.
    #[test]
    fn an_index_without_settings_refuses_other_fields_in_every_write() {
        let dir = std::env::temp_dir().join(format!("talon_ffi_plain_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let ask = |command: &str| -> Value {
            serde_json::from_slice(&run(&engine, engine.mapper(), command)).unwrap()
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

    /// The companion has a write that the primary does not. Nothing is damaged, so the caller can try again.
    #[test]
    fn a_private_search_that_meets_a_write_is_told_to_try_again() {
        let dir = std::env::temp_dir().join(format!("talon_busy_pair_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema =
            serde_json::from_value(json!({ "fields": { "title": "title", "notes": "private" } }));
        let engine = TalonEngine::create_empty(&dir, schema.unwrap()).unwrap();
        let docs = || engine.mapper().parse_docs(br#"[{"id":1,"title":"Mug","notes":"old"}]"#);
        engine.upsert_batch_live(docs().unwrap()).unwrap();
        let search = r#""op":"search","q":"old","include_private":true,"include_docs":true"#;
        let ask = || -> [Value; 2] {
            let one = run(&engine, engine.mapper(), &format!("{{{search}}}"));
            let several = format!(r#"{{{search},"indexes":["a"]}}"#);
            let several = run_on_several(1, || Ok(vec![&engine]), |mapper| mapper, &several);
            [one, several].map(|said| serde_json::from_slice(&said).unwrap())
        };
        for said in ask() {
            assert_eq!(said["search"]["hits"][0]["doc"]["title"], "Mug", "{said}");
        }
        let companion = engine.private.as_ref().unwrap().load_full();
        companion.upsert_batch_live(docs().unwrap()).unwrap();
        for said in ask() {
            assert_eq!(said["code"], "index_busy", "{said}");
        }
        drop((companion, engine));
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
            let schema = serde_json::from_str(schema).unwrap();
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
                    if let Some(short) = read_body::<SearchBody>(&raw, r#"{"op":"search","#) {
                        let short = short.into_search_request(mapper);
                        let long = long().and_then(|command| match command {
                            Command::Search(body) => body.into_search_request(mapper),
                            other => Err(format!("{other:?}")),
                        });
                        assert_eq!(format!("{short:?}"), format!("{long:?}"), "{raw}");
                        read += 1;
                        continue;
                    }
                    let short = read_body(&raw, r#"{"op":"complete","#).map(Command::Complete);
                    let plain = || is_plain.then(|| read_plain(mapper, &raw)).flatten();
                    let short = short.or_else(plain);
                    let Some(short) = short else {
                        left += 1;
                        continue;
                    };
                    let long = long();
                    let [short, long] =
                        [Ok(short), long].map(|read| read.map(|read| format!("{read:?}")));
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
            let added =
                run(&engine, engine.mapper(), &format!(r#"{{"op":"upsert","docs":{docs}}}"#));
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
                let long: Value =
                    serde_json::from_slice(&run(&engine, engine.mapper(), &raw)).unwrap();
                let (mut ids, mut scores, mut total) = ([0; 9], [0.0; 9], 0);
                let flags = FLAG_EXACT_TOTAL | FLAG_PROXIMITY_BOOST;
                let q = q.replace('\\', "");
                let short = run_search_fast(
                    &engine,
                    |mapper| mapper,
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

    #[test]
    fn typed_words_first_on_plain_index_reports_invalid_request() {
        let dir = std::env::temp_dir().join(format!("talon_cmd_twf_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let raw = r#"{"op":"search","q":"mug","typed_words_first":true}"#;
        let out: Value = serde_json::from_slice(&run(&engine, engine.mapper(), raw)).unwrap();
        assert_eq!(out["ok"], false);
        assert_eq!(out["code"], "invalid_request");
        assert!(out["error"].as_str().unwrap().contains("typed_words_first"));
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }
}
