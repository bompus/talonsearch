use arc_swap::ArcSwap;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use talonsearch_core::doc::{DocInput, FilterSpec, ParsedSearchRequest, QueryKind, SearchRequest};
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::segment::SegmentMeta;
use talonsearch_core::TalonEngine;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[expect(
    unsafe_code,
    reason = "mimalloc mi_collect purges abandoned build-thread arenas to the OS"
)]
fn purge_allocator() {
    extern "C" {
        fn mi_collect(force: bool);
    }
    unsafe {
        mi_collect(true);
    }
}

#[cfg(unix)]
mod unix_signal {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int};
    use std::path::Path;
    use std::sync::atomic::{AtomicPtr, Ordering};

    static SOCK_PATH: AtomicPtr<c_char> = AtomicPtr::new(std::ptr::null_mut());

    extern "C" {
        fn signal(sig: c_int, handler: extern "C" fn(c_int)) -> usize;
        fn unlink(path: *const c_char) -> c_int;
        fn _exit(status: c_int) -> !;
    }

    #[expect(unsafe_code, reason = "async-signal-safe POSIX unlink and _exit on SIGINT/SIGTERM")]
    extern "C" fn handle_term(_sig: c_int) {
        let p = SOCK_PATH.load(Ordering::Relaxed);
        if !p.is_null() {
            unsafe {
                unlink(p);
            }
        }
        unsafe {
            _exit(0);
        }
    }

    #[expect(unsafe_code, reason = "registers async-signal-safe SIGINT/SIGTERM cleanup handler")]
    pub(crate) fn register_socket_cleanup(path: &Path) {
        const SIGINT: c_int = 2;
        const SIGTERM: c_int = 15;
        if let Some(s) = path.to_str() {
            if let Ok(c) = CString::new(s) {
                SOCK_PATH.store(c.into_raw(), Ordering::Release);
            }
        }
        unsafe {
            let _ = signal(SIGINT, handle_term);
            let _ = signal(SIGTERM, handle_term);
        }
    }
}

const MAX_HTTP_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 512;
const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(60);

struct ConnGuard(Arc<AtomicUsize>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct IndexRegistry {
    data_dir: PathBuf,
    allow_local_import: bool,
    cors_origin: Option<String>,
    indexes: ArcSwap<FxHashMap<String, Arc<TalonEngine>>>,
    mutate_lock: Mutex<()>,
    active_conns: Arc<AtomicUsize>,
}

impl IndexRegistry {
    fn open(
        data_dir: PathBuf,
        allow_local_import: bool,
        cors_origin: Option<String>,
    ) -> std::io::Result<Self> {
        fs::create_dir_all(&data_dir)?;
        let mut map = FxHashMap::default();
        for entry in fs::read_dir(&data_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() && path.join("manifest.json").exists() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    match TalonEngine::open(&path) {
                        Ok(eng) => {
                            map.insert(name.to_owned(), Arc::new(eng));
                        }
                        Err(e) => {
                            eprintln!("talonsearchd: skipping index '{name}': {e}");
                        }
                    }
                }
            }
        }
        purge_allocator();
        Ok(Self {
            data_dir,
            allow_local_import,
            cors_origin,
            indexes: ArcSwap::from_pointee(map),
            mutate_lock: Mutex::new(()),
            active_conns: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn list(&self) -> Vec<String> {
        let mut names: Vec<String> = self.indexes.load().keys().cloned().collect();
        names.sort_unstable();
        names
    }

    fn get(&self, name: &str) -> Option<Arc<TalonEngine>> {
        self.indexes.load().get(name).cloned()
    }

    fn create_or_build(
        &self,
        name: &str,
        schema: IndexSchema,
        jsonl_path: Option<&Path>,
        threads: usize,
    ) -> Result<Arc<TalonEngine>, (&'static str, &'static str, String)> {
        if !is_valid_index_name(name) {
            return Err((
                "400 Bad Request",
                "invalid_index_name",
                "invalid index name (allowed: 1-64 ASCII letters, digits, '-', '_')".to_owned(),
            ));
        }
        if self.indexes.load().contains_key(name) {
            return Err((
                "409 Conflict",
                "index_exists",
                format!(
                    "index '{name}' already exists; DELETE /indexes/{name} before recreating it"
                ),
            ));
        }
        let dir = self.data_dir.join(name);
        let eng = match jsonl_path {
            Some(jp) => {
                let (e, _) =
                    TalonEngine::build_and_open_with_schema(jp, &dir, schema, threads.max(1))
                        .map_err(|e| ("400 Bad Request", "build_failed", e.to_string()))?;
                purge_allocator();
                Arc::new(e)
            }
            None => Arc::new(
                TalonEngine::create_empty(&dir, schema)
                    .map_err(|e| ("500 Internal Server Error", "create_failed", e.to_string()))?,
            ),
        };
        let _guard = self.mutate_lock.lock();
        let cur = self.indexes.load();
        if cur.contains_key(name) {
            return Err((
                "409 Conflict",
                "index_exists",
                format!("index '{name}' was created concurrently"),
            ));
        }
        let mut next = (**cur).clone();
        next.insert(name.to_owned(), Arc::clone(&eng));
        self.indexes.store(Arc::new(next));
        Ok(eng)
    }

    fn delete(&self, name: &str) -> Result<bool, std::io::Error> {
        let removed = {
            let _guard = self.mutate_lock.lock();
            let cur = self.indexes.load();
            if !cur.contains_key(name) {
                return Ok(false);
            }
            let mut next = (**cur).clone();
            let old = next.remove(name);
            self.indexes.store(Arc::new(next));
            old
        };
        drop(removed);
        let dir = self.data_dir.join(name);
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
        purge_allocator();
        Ok(true)
    }
}

fn is_valid_index_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Debug, Deserialize)]
struct CreateIndexBody {
    #[serde(default)]
    schema: IndexSchema,
    #[serde(default)]
    jsonl_path: Option<String>,
    #[serde(default = "default_threads")]
    threads: usize,
}

const fn default_threads() -> usize {
    4
}

#[derive(Debug, Serialize)]
struct HealthResp<'a> {
    ok: bool,
    version: &'a str,
    indexes: Vec<String>,
}

#[derive(Debug, Serialize)]
struct MetaResp {
    ok: bool,
    meta: SegmentMeta,
}

#[derive(Debug, Serialize)]
struct MultiSearchResp {
    results: Vec<talonsearch_core::SearchResponse>,
}

#[derive(Debug, Serialize)]
struct StatsResp<'a> {
    ok: bool,
    name: &'a str,
    schema: &'a IndexSchema,
    meta: SegmentMeta,
    l0_docs: usize,
    segment_count: usize,
}

/// Fast single-pass search body parser with actionable schema errors.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawQueryField {
    Text(String),
    Structured(QueryKind),
}

#[derive(Debug, Deserialize)]
struct FlatSearchBody {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    query: Option<RawQueryField>,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    filter: FilterSpec,
    #[serde(default)]
    need_exact_total: bool,
    #[serde(default)]
    need_facets: bool,
    #[serde(default = "default_proximity")]
    enable_proximity_boost: bool,
    #[serde(default)]
    highlight_body: bool,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum MultiSearchBody {
    Wrapped { requests: Vec<FlatSearchBody> },
    Bare(Vec<FlatSearchBody>),
}

const fn default_limit() -> usize {
    20
}
const fn default_proximity() -> bool {
    true
}

impl FlatSearchBody {
    fn into_search_request(self) -> Result<SearchRequest, String> {
        if let Some(q) = self.q {
            return Ok(ParsedSearchRequest {
                query: q,
                limit: self.limit,
                filter: self.filter,
                need_exact_total: self.need_exact_total,
                need_facets: self.need_facets,
                enable_proximity_boost: self.enable_proximity_boost,
                highlight_body: self.highlight_body,
            }
            .into_search_request());
        }
        match self.query {
            Some(RawQueryField::Text(q)) => Ok(ParsedSearchRequest {
                query: q,
                limit: self.limit,
                filter: self.filter,
                need_exact_total: self.need_exact_total,
                need_facets: self.need_facets,
                enable_proximity_boost: self.enable_proximity_boost,
                highlight_body: self.highlight_body,
            }
            .into_search_request()),
            Some(RawQueryField::Structured(mut kind)) => {
                if self.highlight_body {
                    match &mut kind {
                        QueryKind::Terms { highlight_body, .. }
                        | QueryKind::Phrase { highlight_body, .. } => *highlight_body = true,
                        QueryKind::Infix { .. } | QueryKind::Fuzzy { .. } => {}
                    }
                }
                Ok(SearchRequest {
                    query: kind,
                    filter: self.filter,
                    limit: self.limit,
                    need_exact_total: self.need_exact_total,
                    need_facets: self.need_facets,
                    enable_proximity_boost: self.enable_proximity_boost,
                })
            }
            None => Err(
                "search body must include `\"q\": \"<query>\"` or `\"query\": { \"kind\": \"terms\"|\"phrase\"|\"infix\"|\"fuzzy\", ... }`"
                    .to_owned(),
            ),
        }
    }
}

fn parse_http_search_body(body: &[u8]) -> Result<SearchRequest, String> {
    let flat: FlatSearchBody = serde_json::from_slice(body).map_err(|e| {
        format!(
            "invalid search JSON: {e}. Expected {{\"q\":\"...\",\"limit\":20}} or {{\"query\":{{\"kind\":\"terms\"|\"phrase\"|\"infix\"|\"fuzzy\",...}}}}"
        )
    })?;
    flat.into_search_request()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                };
                if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_u32_param(name: &str, val: &str) -> Result<u32, String> {
    val.parse::<u32>()
        .map_err(|_| format!("invalid `{name}` query parameter {val:?}: expected unsigned integer"))
}

fn parse_get_search_query(qs: &str) -> Result<SearchRequest, String> {
    let mut q: Option<String> = None;
    let mut limit = 20usize;
    let mut filter = FilterSpec::default();
    let mut need_exact_total = false;
    let mut need_facets = false;
    let mut enable_proximity_boost = true;
    let mut highlight_body = false;

    for pair in qs.split('&').filter(|s| !s.is_empty()) {
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let val = percent_decode(raw_v);
        match raw_k {
            "q" | "query" => q = Some(val),
            "limit" if !val.is_empty() => {
                let parsed = val.parse::<isize>().map_err(|_| {
                    format!("invalid `limit` query parameter {val:?}: expected integer")
                })?;
                limit = parsed.clamp(1, 1000) as usize;
            }
            "tenant_id" if !val.is_empty() => {
                filter.tenant_id = Some(parse_u32_param("tenant_id", &val)?);
            }
            "status" if !val.is_empty() => filter.status = Some(val),
            "category" if !val.is_empty() => filter.category = Some(val),
            "year_min" if !val.is_empty() => {
                filter.year_min = Some(parse_u32_param("year_min", &val)?);
            }
            "year_max" if !val.is_empty() => {
                filter.year_max = Some(parse_u32_param("year_max", &val)?);
            }
            "exact_total" | "need_exact_total" => {
                need_exact_total = val == "1" || val.eq_ignore_ascii_case("true");
            }
            "facets" | "need_facets" => {
                need_facets = val == "1" || val.eq_ignore_ascii_case("true");
            }
            "proximity" | "enable_proximity_boost" => {
                enable_proximity_boost = !(val == "0" || val.eq_ignore_ascii_case("false"));
            }
            "highlight_body" | "snippets" => {
                highlight_body = val == "1" || val.eq_ignore_ascii_case("true");
            }
            _ => {}
        }
    }
    let query_str = q.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).ok_or_else(|| {
        "missing required query parameter `q` (example: GET /indexes/<name>/search?q=overtime&limit=20)"
            .to_owned()
    })?;
    Ok(ParsedSearchRequest {
        query: query_str,
        limit,
        filter,
        need_exact_total,
        need_facets,
        enable_proximity_boost,
        highlight_body,
    }
    .into_search_request())
}

fn write_json_err(buf: &mut Vec<u8>, code: &str, msg: &str) {
    buf.clear();
    buf.extend_from_slice(b"{\"ok\":false,\"code\":");
    let _ = serde_json::to_writer(&mut *buf, code);
    buf.extend_from_slice(b",\"error\":");
    let _ = serde_json::to_writer(&mut *buf, msg);
    buf.push(b'}');
}

fn write_http_response<W: Write>(
    out: &mut W,
    resp_buf: &mut Vec<u8>,
    status: &str,
    body: &[u8],
    close_conn: bool,
    cors_origin: Option<&str>,
    extra_header: Option<&str>,
) -> std::io::Result<()> {
    resp_buf.clear();
    let conn = if close_conn { "close" } else { "keep-alive" };
    let _ = write!(
        resp_buf,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn}\r\n",
        body.len()
    );
    if let Some(origin) = cors_origin {
        let _ = write!(
            resp_buf,
            "Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: content-type, authorization\r\n"
        );
    }
    if let Some(h) = extra_header {
        resp_buf.extend_from_slice(h.as_bytes());
        resp_buf.extend_from_slice(b"\r\n");
    }
    resp_buf.extend_from_slice(b"\r\n");
    resp_buf.extend_from_slice(body);
    out.write_all(resp_buf)
}

fn spawn_conn_handler<S: Read + Write + Send + 'static>(mut stream: S, reg: Arc<IndexRegistry>) {
    let prev = reg.active_conns.fetch_add(1, Ordering::AcqRel);
    if prev >= MAX_CONCURRENT_CONNS {
        reg.active_conns.fetch_sub(1, Ordering::AcqRel);
        let mut resp_buf = Vec::with_capacity(256);
        let body =
            b"{\"ok\":false,\"code\":\"server_busy\",\"error\":\"too many concurrent connections\"}";
        let _ = write_http_response(
            &mut stream,
            &mut resp_buf,
            "503 Service Unavailable",
            body,
            true,
            reg.cors_origin.as_deref(),
            None,
        );
        return;
    }
    let guard = ConnGuard(Arc::clone(&reg.active_conns));
    thread::spawn(move || {
        let _guard = guard;
        handle_http_stream(stream, reg);
    });
}

fn handle_http_stream<S: Read + Write>(stream: S, reg: Arc<IndexRegistry>) {
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let mut req_line = String::with_capacity(256);
    let mut hline = String::with_capacity(256);
    let mut body: Vec<u8> = Vec::with_capacity(4096);
    let mut json_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut resp_buf: Vec<u8> = Vec::with_capacity(4352);

    loop {
        req_line.clear();
        match reader.read_line(&mut req_line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = req_line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("/");
        let (path_only, query_str) = target.split_once('?').unwrap_or((target, ""));

        let mut content_length = 0usize;
        let mut bad_content_length = false;
        let mut is_chunked = false;
        let mut expect_continue = false;
        let mut close_conn = false;

        loop {
            hline.clear();
            match reader.read_line(&mut hline) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let h = hline.trim_end_matches(['\r', '\n']);
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let val = v.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    match val.parse::<usize>() {
                        Ok(n) => content_length = n,
                        Err(_) => bad_content_length = true,
                    }
                } else if k.eq_ignore_ascii_case("transfer-encoding")
                    && val.as_bytes().windows(7).any(|w| w.eq_ignore_ascii_case(b"chunked"))
                {
                    is_chunked = true;
                } else if k.eq_ignore_ascii_case("expect")
                    && val.eq_ignore_ascii_case("100-continue")
                {
                    expect_continue = true;
                } else if k.eq_ignore_ascii_case("connection") && val.eq_ignore_ascii_case("close")
                {
                    close_conn = true;
                }
            }
        }

        if bad_content_length {
            write_json_err(
                &mut json_buf,
                "invalid_content_length",
                "invalid Content-Length header",
            );
            let _ = write_http_response(
                reader.get_mut(),
                &mut resp_buf,
                "400 Bad Request",
                &json_buf,
                true,
                reg.cors_origin.as_deref(),
                None,
            );
            return;
        }
        if is_chunked {
            write_json_err(
                &mut json_buf,
                "unsupported_transfer_encoding",
                "Transfer-Encoding: chunked is not supported; send a Content-Length header",
            );
            let _ = write_http_response(
                reader.get_mut(),
                &mut resp_buf,
                "501 Not Implemented",
                &json_buf,
                true,
                reg.cors_origin.as_deref(),
                None,
            );
            return;
        }
        if content_length > MAX_HTTP_BODY_BYTES {
            write_json_err(&mut json_buf, "payload_too_large", "payload exceeds 64 MiB limit");
            let _ = write_http_response(
                reader.get_mut(),
                &mut resp_buf,
                "413 Payload Too Large",
                &json_buf,
                true,
                reg.cors_origin.as_deref(),
                None,
            );
            return;
        }
        if expect_continue
            && content_length > 0
            && reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n").is_err()
        {
            return;
        }

        body.resize(content_length, 0);
        if content_length > 0 && reader.read_exact(&mut body).is_err() {
            return;
        }

        let (status, extra_hdr) =
            dispatch_http(method, path_only, query_str, &body, &reg, &mut json_buf);
        if write_http_response(
            reader.get_mut(),
            &mut resp_buf,
            status,
            &json_buf,
            close_conn,
            reg.cors_origin.as_deref(),
            extra_hdr,
        )
        .is_err()
        {
            return;
        }
        if close_conn {
            return;
        }
        if body.capacity() > 64 * 1024 {
            body = Vec::with_capacity(4096);
        }
        if json_buf.capacity() > 64 * 1024 {
            json_buf = Vec::with_capacity(4096);
        }
        if resp_buf.capacity() > 64 * 1024 {
            resp_buf = Vec::with_capacity(4352);
        }
    }
}

fn dispatch_http(
    method: &str,
    path: &str,
    query_str: &str,
    body: &[u8],
    reg: &IndexRegistry,
    json_buf: &mut Vec<u8>,
) -> (&'static str, Option<&'static str>) {
    json_buf.clear();
    if method == "OPTIONS" {
        return ("204 No Content", None);
    }
    if path == "/health" {
        if method != "GET" {
            write_json_err(json_buf, "method_not_allowed", "method not allowed; use GET /health");
            return ("405 Method Not Allowed", Some("Allow: GET, OPTIONS"));
        }
        let resp = HealthResp { ok: true, version: env!("CARGO_PKG_VERSION"), indexes: reg.list() };
        let _ = serde_json::to_writer(&mut *json_buf, &resp);
        return ("200 OK", None);
    }
    if path == "/indexes" {
        if method != "GET" {
            write_json_err(json_buf, "method_not_allowed", "method not allowed; use GET /indexes");
            return ("405 Method Not Allowed", Some("Allow: GET, OPTIONS"));
        }
        let _ = serde_json::to_writer(&mut *json_buf, &reg.list());
        return ("200 OK", None);
    }

    // Zero-allocation stack path split for `/indexes/:name[/action[/id]]`.
    let mut seg_iter = path.trim_start_matches('/').split('/');
    let s0 = seg_iter.next();
    let s1 = seg_iter.next();
    let s2 = seg_iter.next();
    let s3 = seg_iter.next();
    let s4 = seg_iter.next();

    if s0 != Some("indexes") || s1.is_none_or(str::is_empty) || s4.is_some() {
        write_json_err(
            json_buf,
            "not_found",
            "route not found; valid routes: GET /health, GET /indexes, POST|DELETE /indexes/:name, GET /indexes/:name/stats, GET|POST /indexes/:name/search, POST /indexes/:name/msearch, POST /indexes/:name/documents, GET|DELETE /indexes/:name/documents/:id, POST /indexes/:name/flush, POST /indexes/:name/compact",
        );
        return ("404 Not Found", None);
    }
    let idx_name = s1.unwrap();

    // Index lifecycle routes (do not require an already-open engine)
    if s2.is_none() && s3.is_none() {
        return match method {
            "POST" => {
                let cfg: CreateIndexBody = if body.is_empty() {
                    CreateIndexBody { schema: IndexSchema::default(), jsonl_path: None, threads: 4 }
                } else {
                    match serde_json::from_slice(body) {
                        Ok(c) => c,
                        Err(e) => {
                            write_json_err(
                                json_buf,
                                "invalid_body",
                                &format!("invalid create-index body: {e}"),
                            );
                            return ("400 Bad Request", None);
                        }
                    }
                };
                if cfg.jsonl_path.is_some() && !reg.allow_local_import {
                    write_json_err(
                        json_buf,
                        "local_import_disabled",
                        "local jsonl_path import requires starting talonsearchd with --allow-local-import",
                    );
                    return ("403 Forbidden", None);
                }
                match reg.create_or_build(
                    idx_name,
                    cfg.schema,
                    cfg.jsonl_path.as_deref().map(Path::new),
                    cfg.threads,
                ) {
                    Ok(eng) => {
                        let _ = serde_json::to_writer(
                            &mut *json_buf,
                            &MetaResp { ok: true, meta: eng.meta() },
                        );
                        ("201 Created", None)
                    }
                    Err((status, code, msg)) => {
                        write_json_err(json_buf, code, &msg);
                        (status, None)
                    }
                }
            }
            "DELETE" => match reg.delete(idx_name) {
                Ok(true) => {
                    json_buf.extend_from_slice(b"{\"ok\":true}");
                    ("200 OK", None)
                }
                Ok(false) => {
                    write_json_err(
                        json_buf,
                        "index_not_found",
                        &format!("index '{idx_name}' not found"),
                    );
                    ("404 Not Found", None)
                }
                Err(e) => {
                    write_json_err(json_buf, "delete_failed", &e.to_string());
                    ("500 Internal Server Error", None)
                }
            },
            _ => {
                write_json_err(
                    json_buf,
                    "method_not_allowed",
                    "method not allowed; use POST or DELETE /indexes/:name",
                );
                ("405 Method Not Allowed", Some("Allow: POST, DELETE, OPTIONS"))
            }
        };
    }

    // Validate method + route shape before engine lookup for clean 405s.
    match (method, s2, s3) {
        ("GET", Some("stats"), None)
        | ("GET" | "POST", Some("search"), None)
        | ("POST", Some("msearch" | "documents" | "flush" | "compact"), None)
        | ("GET" | "DELETE", Some("documents"), Some(_)) => {}
        (_, Some("search"), None) => {
            write_json_err(
                json_buf,
                "method_not_allowed",
                "method not allowed; use GET or POST /indexes/:name/search",
            );
            return ("405 Method Not Allowed", Some("Allow: GET, POST, OPTIONS"));
        }
        (_, Some("msearch"), None) => {
            write_json_err(
                json_buf,
                "method_not_allowed",
                "method not allowed; use POST /indexes/:name/msearch",
            );
            return ("405 Method Not Allowed", Some("Allow: POST, OPTIONS"));
        }
        (_, Some("stats"), None) => {
            write_json_err(
                json_buf,
                "method_not_allowed",
                "method not allowed; use GET /indexes/:name/stats",
            );
            return ("405 Method Not Allowed", Some("Allow: GET, OPTIONS"));
        }
        (_, Some("documents"), None) => {
            write_json_err(
                json_buf,
                "method_not_allowed",
                "method not allowed; use POST /indexes/:name/documents",
            );
            return ("405 Method Not Allowed", Some("Allow: POST, OPTIONS"));
        }
        (_, Some("documents"), Some(_)) => {
            write_json_err(
                json_buf,
                "method_not_allowed",
                "method not allowed; use GET or DELETE /indexes/:name/documents/:id",
            );
            return ("405 Method Not Allowed", Some("Allow: GET, DELETE, OPTIONS"));
        }
        (_, Some("flush"), None) => {
            write_json_err(
                json_buf,
                "method_not_allowed",
                "method not allowed; use POST /indexes/:name/flush",
            );
            return ("405 Method Not Allowed", Some("Allow: POST, OPTIONS"));
        }
        (_, Some("compact"), None) => {
            write_json_err(
                json_buf,
                "method_not_allowed",
                "method not allowed; use POST /indexes/:name/compact",
            );
            return ("405 Method Not Allowed", Some("Allow: POST, OPTIONS"));
        }
        _ => {
            write_json_err(json_buf, "not_found", "route not found");
            return ("404 Not Found", None);
        }
    }

    let Some(eng) = reg.get(idx_name) else {
        write_json_err(
            json_buf,
            "index_not_found",
            &format!("index '{idx_name}' not found; create it via POST /indexes/{idx_name}"),
        );
        return ("404 Not Found", None);
    };

    match (method, s2, s3) {
        ("GET", Some("stats"), None) => {
            let resp = StatsResp {
                ok: true,
                name: idx_name,
                schema: eng.schema(),
                meta: eng.meta(),
                l0_docs: eng.l0_len(),
                segment_count: eng.segment_count(),
            };
            let _ = serde_json::to_writer(&mut *json_buf, &resp);
            ("200 OK", None)
        }
        ("GET", Some("search"), None) => match parse_get_search_query(query_str) {
            Ok(req) => {
                let _ = serde_json::to_writer(&mut *json_buf, &eng.search(&req));
                ("200 OK", None)
            }
            Err(msg) => {
                write_json_err(json_buf, "invalid_query", &msg);
                ("400 Bad Request", None)
            }
        },
        ("POST", Some("search"), None) => match parse_http_search_body(body) {
            Ok(req) => {
                let _ = serde_json::to_writer(&mut *json_buf, &eng.search(&req));
                ("200 OK", None)
            }
            Err(msg) => {
                write_json_err(json_buf, "invalid_query", &msg);
                ("400 Bad Request", None)
            }
        },
        ("POST", Some("msearch"), None) => {
            let parsed: MultiSearchBody = match serde_json::from_slice(body) {
                Ok(m) => m,
                Err(e) => {
                    write_json_err(
                        json_buf,
                        "invalid_query",
                        &format!(
                            "invalid msearch JSON: {e}. Expected {{\"requests\":[...]}} or a JSON array"
                        ),
                    );
                    return ("400 Bad Request", None);
                }
            };
            let raw_reqs = match parsed {
                MultiSearchBody::Wrapped { requests } | MultiSearchBody::Bare(requests) => requests,
            };
            let mut results = Vec::with_capacity(raw_reqs.len());
            for (idx, item) in raw_reqs.into_iter().enumerate() {
                let req = match item.into_search_request() {
                    Ok(r) => r,
                    Err(msg) => {
                        write_json_err(
                            json_buf,
                            "invalid_query",
                            &format!("msearch requests[{idx}]: {msg}"),
                        );
                        return ("400 Bad Request", None);
                    }
                };
                results.push(eng.search(&req));
            }
            let _ = serde_json::to_writer(&mut *json_buf, &MultiSearchResp { results });
            ("200 OK", None)
        }
        ("POST", Some("documents"), None) => {
            let trimmed = body.trim_ascii();
            let docs: Vec<DocInput> = if trimmed.starts_with(b"[") {
                match serde_json::from_slice(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        write_json_err(
                            json_buf,
                            "invalid_document",
                            &format!("invalid document array JSON: {e}"),
                        );
                        return ("400 Bad Request", None);
                    }
                }
            } else if let Ok(single) = serde_json::from_slice::<DocInput>(trimmed) {
                // Accepts compact OR pretty-printed single JSON document objects.
                vec![single]
            } else if trimmed.contains(&b'\n') {
                let mut out = Vec::new();
                for line in trimmed.split(|&b| b == b'\n') {
                    let l = line.trim_ascii();
                    if l.is_empty() {
                        continue;
                    }
                    match serde_json::from_slice::<DocInput>(l) {
                        Ok(d) => out.push(d),
                        Err(e) => {
                            write_json_err(
                                json_buf,
                                "invalid_document",
                                &format!("invalid JSONL document: {e}"),
                            );
                            return ("400 Bad Request", None);
                        }
                    }
                }
                out
            } else {
                match serde_json::from_slice::<DocInput>(trimmed) {
                    Ok(d) => vec![d],
                    Err(e) => {
                        write_json_err(
                            json_buf,
                            "invalid_document",
                            &format!("invalid document JSON: {e}"),
                        );
                        return ("400 Bad Request", None);
                    }
                }
            };
            match eng.upsert_batch_live(docs) {
                Ok(n) => {
                    let _ = write!(json_buf, "{{\"ok\":true,\"count\":{n}}}");
                    ("200 OK", None)
                }
                Err(e) => {
                    write_json_err(json_buf, "write_failed", &e.to_string());
                    ("500 Internal Server Error", None)
                }
            }
        }
        ("GET", Some("documents"), Some(id_str)) => {
            let Ok(id) = id_str.parse::<u64>() else {
                write_json_err(
                    json_buf,
                    "invalid_id",
                    "invalid document id (expected unsigned 64-bit integer)",
                );
                return ("400 Bad Request", None);
            };
            if let Some(doc) = eng.get_doc(id) {
                let _ = serde_json::to_writer(&mut *json_buf, &doc);
                ("200 OK", None)
            } else {
                write_json_err(
                    json_buf,
                    "document_not_found",
                    &format!("document {id} not found in index '{idx_name}'"),
                );
                ("404 Not Found", None)
            }
        }
        ("DELETE", Some("documents"), Some(id_str)) => {
            let Ok(id) = id_str.parse::<u64>() else {
                write_json_err(
                    json_buf,
                    "invalid_id",
                    "invalid document id (expected unsigned 64-bit integer)",
                );
                return ("400 Bad Request", None);
            };
            match eng.delete_live(id) {
                Ok(()) => {
                    json_buf.extend_from_slice(b"{\"ok\":true}");
                    ("200 OK", None)
                }
                Err(e) => {
                    write_json_err(json_buf, "delete_failed", &e.to_string());
                    ("500 Internal Server Error", None)
                }
            }
        }
        ("POST", Some("flush"), None) => match eng.flush_l0(4) {
            Ok(_) => {
                let _ =
                    serde_json::to_writer(&mut *json_buf, &MetaResp { ok: true, meta: eng.meta() });
                ("200 OK", None)
            }
            Err(e) => {
                write_json_err(json_buf, "flush_failed", &e.to_string());
                ("500 Internal Server Error", None)
            }
        },
        ("POST", Some("compact"), None) => match eng.compact(4) {
            Ok(meta) => {
                purge_allocator();
                let _ = serde_json::to_writer(&mut *json_buf, &MetaResp { ok: true, meta });
                ("200 OK", None)
            }
            Err(e) => {
                write_json_err(json_buf, "compact_failed", &e.to_string());
                ("500 Internal Server Error", None)
            }
        },
        _ => {
            write_json_err(json_buf, "not_found", "route not found");
            ("404 Not Found", None)
        }
    }
}

fn print_help() {
    println!(
        "talonsearchd {} — multi-index TalonSearch HTTP/1.1 daemon\n\n\
         USAGE:\n  \
           talonsearchd [OPTIONS]\n\n\
         OPTIONS:\n  \
           --data-dir <dir>         Index storage directory (env: TALONSEARCH_DATA_DIR, default: ./talonsearch-data)\n  \
           --http <addr|none>       TCP listen address or 'none' (env: TALONSEARCH_HTTP, default: 127.0.0.1:7700)\n  \
           --http-unix <path>       Unix domain socket path (alias: --unix-socket; env: TALONSEARCH_HTTP_UNIX)\n  \
           --cors-origin <origin>   Enable CORS with Access-Control-Allow-Origin (env: TALONSEARCH_CORS_ORIGIN)\n  \
           --allow-local-import     Allow POST /indexes/:name with local jsonl_path\n  \
           -V, --version            Print version and exit\n  \
           -h, --help               Print this help and exit\n\n\
         ENDPOINTS:\n  \
           GET    /health\n  \
           GET    /indexes\n  \
           POST   /indexes/:name\n  \
           DELETE /indexes/:name\n  \
           GET    /indexes/:name/stats\n  \
           GET    /indexes/:name/search?q=<query>&limit=20\n  \
           POST   /indexes/:name/search\n  \
           POST   /indexes/:name/msearch\n  \
           POST   /indexes/:name/documents\n  \
           GET    /indexes/:name/documents/:id\n  \
           DELETE /indexes/:name/documents/:id\n  \
           POST   /indexes/:name/flush\n  \
           POST   /indexes/:name/compact",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let mut data_dir = PathBuf::from(
        env::var("TALONSEARCH_DATA_DIR").unwrap_or_else(|_| "./talonsearch-data".into()),
    );
    let mut http_addr: Option<String> = match env::var("TALONSEARCH_HTTP") {
        Ok(v) if v == "none" => None,
        Ok(v) => Some(v),
        Err(_) => Some("127.0.0.1:7700".to_owned()),
    };
    let mut http_unix: Option<PathBuf> =
        env::var("TALONSEARCH_HTTP_UNIX").ok().filter(|s| !s.is_empty()).map(PathBuf::from);
    let mut cors_origin: Option<String> =
        env::var("TALONSEARCH_CORS_ORIGIN").ok().filter(|s| !s.is_empty());
    let mut allow_local_import = false;

    let mut i = 1;
    while i < args.len() {
        let raw = args[i].as_str();
        let (flag, inline_val) = match raw.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (raw, None),
        };
        let mut take_val = |flag_name: &str| -> String {
            if let Some(v) = inline_val {
                return v.to_owned();
            }
            i += 1;
            args.get(i).cloned().unwrap_or_else(|| {
                eprintln!("missing value for {flag_name}");
                std::process::exit(2);
            })
        };
        match flag {
            "--data-dir" => data_dir = PathBuf::from(take_val("--data-dir")),
            "--http" => {
                let val = take_val("--http");
                http_addr = if val == "none" { None } else { Some(val) };
            }
            "--http-unix" | "--unix-socket" => {
                http_unix = Some(PathBuf::from(take_val(flag)));
            }
            "--cors-origin" => cors_origin = Some(take_val("--cors-origin")),
            "--allow-local-import" => allow_local_import = true,
            "--version" | "-V" => {
                println!("talonsearchd {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                print_help();
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other}\nRun `talonsearchd --help` for usage.");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    if http_addr.is_none() && http_unix.is_none() {
        eprintln!(
            "talonsearchd: no listener configured (specify --http <addr> or --http-unix <path>)"
        );
        std::process::exit(2);
    }

    let reg = Arc::new(IndexRegistry::open(data_dir.clone(), allow_local_import, cors_origin)?);
    let mut joins = Vec::new();
    let mut listeners_desc = Vec::new();

    if let Some(addr) = http_addr {
        let listener = TcpListener::bind(&addr)?;
        listeners_desc.push(format!("http://{addr}"));
        let reg_c = Arc::clone(&reg);
        joins.push(thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(IDLE_READ_TIMEOUT));
                spawn_conn_handler(stream, Arc::clone(&reg_c));
            }
        }));
    }

    #[cfg(unix)]
    if let Some(sock_path) = http_unix {
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        unix_signal::register_socket_cleanup(&sock_path);
        listeners_desc.push(format!("unix://{}", sock_path.display()));
        let reg_c = Arc::clone(&reg);
        joins.push(thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(IDLE_READ_TIMEOUT));
                spawn_conn_handler(stream, Arc::clone(&reg_c));
            }
        }));
    }

    eprintln!(
        "talonsearchd {} listening on {} (data-dir={}, indexes={})",
        env!("CARGO_PKG_VERSION"),
        listeners_desc.join(", "),
        data_dir.display(),
        reg.list().len()
    );
    println!("READY");
    let _ = std::io::stdout().flush();

    for j in joins {
        let _ = j.join();
    }
    Ok(())
}
