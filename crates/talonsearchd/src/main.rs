use arc_swap::ArcSwap;
use parking_lot::Mutex;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use talonsearch_core::doc::{
    DocInput, FilterSpec, ParsedSearchRequest, QueryKind, SearchRequest, MAX_SEARCH_LIMIT,
    MAX_SEARCH_OFFSET,
};
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::segment::SegmentMeta;
use talonsearch_core::{default_threads, TalonEngine};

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

const MAX_HTTP_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_MSEARCH_BATCH: usize = 128;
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
    read_only_live: bool,
    cors_origin: Option<String>,
    indexes: ArcSwap<FxHashMap<String, Arc<TalonEngine>>>,
    mutate_lock: Mutex<()>,
    active_conns: Arc<AtomicUsize>,
}

impl IndexRegistry {
    fn open(
        data_dir: PathBuf,
        allow_local_import: bool,
        read_only_live: bool,
        cors_origin: Option<String>,
    ) -> std::io::Result<Self> {
        fs::create_dir_all(&data_dir)?;
        let mut map = FxHashMap::default();
        for entry in fs::read_dir(&data_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() && path.join("manifest.json").exists() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    let res = if read_only_live {
                        TalonEngine::open_read_only_live(&path)
                    } else {
                        TalonEngine::open(&path)
                    };
                    match res {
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
            read_only_live,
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
        if self.read_only_live {
            return Err((
                "403 Forbidden",
                "read_only",
                "daemon is running in --read-only-live mode; send writes to the writer process"
                    .to_owned(),
            ));
        }
        if !is_valid_index_name(name) {
            return Err((
                "400 Bad Request",
                "invalid_index_name",
                "invalid index name (allowed: 1-64 ASCII letters, digits, '-', '_')".to_owned(),
            ));
        }
        let _guard = self.mutate_lock.lock();
        let cur = self.indexes.load();
        if cur.contains_key(name) {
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
        let mut next = (**cur).clone();
        next.insert(name.to_owned(), Arc::clone(&eng));
        self.indexes.store(Arc::new(next));
        Ok(eng)
    }

    fn delete(&self, name: &str) -> Result<bool, std::io::Error> {
        if self.read_only_live {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "daemon is running in --read-only-live mode",
            ));
        }
        let _guard = self.mutate_lock.lock();
        let cur = self.indexes.load();
        if !cur.contains_key(name) {
            return Ok(false);
        }
        let mut next = (**cur).clone();
        let old = next.remove(name);
        self.indexes.store(Arc::new(next));
        drop(old);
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
#[serde(deny_unknown_fields)]
struct CreateIndexBody {
    #[serde(default)]
    schema: IndexSchema,
    #[serde(default)]
    jsonl_path: Option<String>,
    #[serde(default = "default_threads")]
    threads: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MaintenanceBody {
    #[serde(default = "default_threads")]
    threads: usize,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum IdsBody {
    Wrapped { ids: Vec<u64> },
    Bare(Vec<u64>),
}

#[derive(Debug, Serialize)]
struct DocsResp {
    ok: bool,
    docs: Vec<Option<DocInput>>,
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
#[serde(deny_unknown_fields)]
struct FlatSearchBody {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    query: Option<RawQueryField>,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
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
    #[serde(default)]
    include_docs: bool,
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
        let limit = self.limit.clamp(1, MAX_SEARCH_LIMIT);
        let offset = self.offset.min(MAX_SEARCH_OFFSET);
        let text_q = match (self.q, self.query) {
            (Some(q), _) | (None, Some(RawQueryField::Text(q))) => Some(q),
            (None, Some(RawQueryField::Structured(mut kind))) => {
                if self.highlight_body {
                    match &mut kind {
                        QueryKind::Terms { highlight_body, .. }
                        | QueryKind::Phrase { highlight_body, .. } => *highlight_body = true,
                        QueryKind::Infix { .. } | QueryKind::Fuzzy { .. } => {}
                    }
                }
                return Ok(SearchRequest {
                    query: kind,
                    filter: self.filter,
                    limit,
                    offset,
                    need_exact_total: self.need_exact_total,
                    need_facets: self.need_facets,
                    enable_proximity_boost: self.enable_proximity_boost,
                    include_docs: self.include_docs,
                });
            }
            (None, None) => None,
        };
        let Some(q) = text_q else {
            return Err(
                "search body must include `\"q\": \"<query>\"` or `\"query\": { \"kind\": \"terms\"|\"phrase\"|\"infix\"|\"fuzzy\", ... }`"
                    .to_owned(),
            );
        };
        Ok(ParsedSearchRequest {
            query: q,
            limit,
            offset,
            filter: self.filter,
            need_exact_total: self.need_exact_total,
            need_facets: self.need_facets,
            enable_proximity_boost: self.enable_proximity_boost,
            highlight_body: self.highlight_body,
            include_docs: self.include_docs,
        }
        .into_search_request())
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

fn percent_decode(input: &str) -> Result<String, String> {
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
                    return Err(format!("invalid percent-encoding in {input:?}"));
                }
            }
            b'%' => return Err(format!("truncated percent-encoding in {input:?}")),
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| format!("invalid UTF-8 in query parameter {input:?}"))
}

fn parse_u32_param(name: &str, val: &str) -> Result<u32, String> {
    val.parse::<u32>()
        .map_err(|_| format!("invalid `{name}` query parameter {val:?}: expected unsigned integer"))
}

fn parse_bool_param(name: &str, val: &str) -> Result<bool, String> {
    if val == "1" || val.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if val == "0" || val.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        Err(format!("invalid `{name}` query parameter {val:?}: expected true|false|1|0"))
    }
}

fn parse_get_search_query(qs: &str) -> Result<SearchRequest, String> {
    let mut q: Option<String> = None;
    let mut limit = 20usize;
    let mut offset = 0usize;
    let mut filter = FilterSpec::default();
    let mut need_exact_total = false;
    let mut need_facets = false;
    let mut enable_proximity_boost = true;
    let mut highlight_body = false;
    let mut include_docs = false;

    for pair in qs.split('&').filter(|s| !s.is_empty()) {
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let val = percent_decode(raw_v)?;
        match raw_k {
            "q" | "query" => q = Some(val),
            "limit" if !val.is_empty() => {
                let parsed = val.parse::<usize>().map_err(|_| {
                    format!("invalid `limit` query parameter {val:?}: expected positive integer")
                })?;
                if parsed == 0 {
                    return Err("invalid `limit` query parameter: must be >= 1".to_owned());
                }
                limit = parsed.clamp(1, MAX_SEARCH_LIMIT);
            }
            "offset" if !val.is_empty() => {
                let parsed = val.parse::<usize>().map_err(|_| {
                    format!(
                        "invalid `offset` query parameter {val:?}: expected non-negative integer"
                    )
                })?;
                offset = parsed.min(MAX_SEARCH_OFFSET);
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
            "exact_total" | "need_exact_total" if !val.is_empty() => {
                need_exact_total = parse_bool_param(raw_k, &val)?;
            }
            "facets" | "need_facets" if !val.is_empty() => {
                need_facets = parse_bool_param(raw_k, &val)?;
            }
            "proximity" | "enable_proximity_boost" if !val.is_empty() => {
                enable_proximity_boost = parse_bool_param(raw_k, &val)?;
            }
            "highlight_body" | "snippets" if !val.is_empty() => {
                highlight_body = parse_bool_param(raw_k, &val)?;
            }
            "include_docs" if !val.is_empty() => {
                include_docs = parse_bool_param(raw_k, &val)?;
            }
            "limit"
            | "offset"
            | "tenant_id"
            | "status"
            | "category"
            | "year_min"
            | "year_max"
            | "exact_total"
            | "need_exact_total"
            | "facets"
            | "need_facets"
            | "proximity"
            | "enable_proximity_boost"
            | "highlight_body"
            | "snippets"
            | "include_docs" => {}
            other => {
                return Err(format!(
                    "unknown query parameter `{other}` (use tenant_id, status, category, year_min, year_max, limit, offset, exact_total, facets, proximity, highlight_body, include_docs)"
                ));
            }
        }
    }
    let query_str = q.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).ok_or_else(|| {
        "missing required query parameter `q` (example: GET /indexes/<name>/search?q=overtime&limit=20)"
            .to_owned()
    })?;
    Ok(ParsedSearchRequest {
        query: query_str,
        limit,
        offset,
        filter,
        need_exact_total,
        need_facets,
        enable_proximity_boost,
        highlight_body,
        include_docs,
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

enum LineRead {
    Ok,
    Eof,
    TooLong,
    InvalidUtf8,
}

const MAX_HTTP_TOTAL_HEADER_BYTES: usize = 64 * 1024;

fn read_bounded_line<R: BufRead>(r: &mut R, out: &mut String, max_bytes: usize) -> LineRead {
    out.clear();
    let mut raw = Vec::new();
    loop {
        let Ok(buf) = r.fill_buf() else {
            return LineRead::Eof;
        };
        if buf.is_empty() {
            if raw.is_empty() {
                return LineRead::Eof;
            }
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if raw.len() + pos + 1 > max_bytes {
                r.consume(pos + 1);
                return LineRead::TooLong;
            }
            raw.extend_from_slice(&buf[..=pos]);
            r.consume(pos + 1);
            break;
        }
        let n = buf.len();
        if raw.len() + n > max_bytes {
            r.consume(n);
            return LineRead::TooLong;
        }
        raw.extend_from_slice(buf);
        r.consume(n);
    }
    match String::from_utf8(raw) {
        Ok(s) => {
            *out = s;
            LineRead::Ok
        }
        Err(_) => LineRead::InvalidUtf8,
    }
}

fn send_err_close<W: Write>(
    w: &mut W,
    json_buf: &mut Vec<u8>,
    resp_buf: &mut Vec<u8>,
    cors: Option<&str>,
    status: &str,
    code: &str,
    msg: &str,
) {
    write_json_err(json_buf, code, msg);
    let _ = write_http_response(w, resp_buf, status, json_buf, true, cors, None);
}

fn handle_http_stream<S: Read + Write>(stream: S, reg: Arc<IndexRegistry>) {
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let mut req_line = String::with_capacity(256);
    let mut hline = String::with_capacity(256);
    let mut body: Vec<u8> = Vec::with_capacity(4096);
    let mut json_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut resp_buf: Vec<u8> = Vec::with_capacity(4352);
    let cors = reg.cors_origin.as_deref();

    loop {
        match read_bounded_line(&mut reader, &mut req_line, MAX_HTTP_HEADER_BYTES) {
            LineRead::Eof => return,
            LineRead::TooLong => {
                send_err_close(
                    reader.get_mut(),
                    &mut json_buf,
                    &mut resp_buf,
                    cors,
                    "431 Request Header Fields Too Large",
                    "header_too_large",
                    "request line exceeds 16 KiB",
                );
                return;
            }
            LineRead::InvalidUtf8 => {
                send_err_close(
                    reader.get_mut(),
                    &mut json_buf,
                    &mut resp_buf,
                    cors,
                    "400 Bad Request",
                    "invalid_request_line",
                    "request line is not valid UTF-8",
                );
                return;
            }
            LineRead::Ok => {}
        }
        let line = req_line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("/");
        let version = parts.next().unwrap_or("HTTP/1.1");
        let (path_only, query_str) = target.split_once('?').unwrap_or((target, ""));

        let mut content_length: Option<usize> = None;
        let mut bad_content_length = false;
        let mut is_chunked = false;
        let mut expect_continue = false;
        let mut close_conn = version.eq_ignore_ascii_case("HTTP/1.0");
        let mut total_hdr_bytes = req_line.len();

        loop {
            match read_bounded_line(&mut reader, &mut hline, MAX_HTTP_HEADER_BYTES) {
                LineRead::Eof => return,
                LineRead::TooLong => {
                    send_err_close(
                        reader.get_mut(),
                        &mut json_buf,
                        &mut resp_buf,
                        cors,
                        "431 Request Header Fields Too Large",
                        "header_too_large",
                        "HTTP header exceeds 16 KiB",
                    );
                    return;
                }
                LineRead::InvalidUtf8 => {
                    send_err_close(
                        reader.get_mut(),
                        &mut json_buf,
                        &mut resp_buf,
                        cors,
                        "400 Bad Request",
                        "invalid_header",
                        "HTTP header is not valid UTF-8",
                    );
                    return;
                }
                LineRead::Ok => {}
            }
            total_hdr_bytes += hline.len();
            if total_hdr_bytes > MAX_HTTP_TOTAL_HEADER_BYTES {
                send_err_close(
                    reader.get_mut(),
                    &mut json_buf,
                    &mut resp_buf,
                    cors,
                    "431 Request Header Fields Too Large",
                    "header_too_large",
                    "total HTTP headers exceed 64 KiB",
                );
                return;
            }
            let h = hline.trim_end_matches(['\r', '\n']);
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let val = v.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    match val.parse::<usize>() {
                        Ok(n) if content_length.is_none() || content_length == Some(n) => {
                            content_length = Some(n);
                        }
                        _ => bad_content_length = true,
                    }
                } else if k.eq_ignore_ascii_case("transfer-encoding")
                    && val.as_bytes().windows(7).any(|w| w.eq_ignore_ascii_case(b"chunked"))
                {
                    is_chunked = true;
                } else if k.eq_ignore_ascii_case("expect")
                    && val.eq_ignore_ascii_case("100-continue")
                {
                    expect_continue = true;
                } else if k.eq_ignore_ascii_case("connection") {
                    for tok in val.split(',').map(str::trim) {
                        if tok.eq_ignore_ascii_case("close") {
                            close_conn = true;
                        } else if tok.eq_ignore_ascii_case("keep-alive")
                            && version.eq_ignore_ascii_case("HTTP/1.0")
                        {
                            close_conn = false;
                        }
                    }
                }
            }
        }

        if bad_content_length {
            send_err_close(
                reader.get_mut(),
                &mut json_buf,
                &mut resp_buf,
                cors,
                "400 Bad Request",
                "invalid_content_length",
                "invalid or conflicting Content-Length header",
            );
            return;
        }
        if is_chunked {
            send_err_close(
                reader.get_mut(),
                &mut json_buf,
                &mut resp_buf,
                cors,
                "501 Not Implemented",
                "unsupported_transfer_encoding",
                "Transfer-Encoding: chunked is not supported; send a Content-Length header",
            );
            return;
        }
        let content_length = content_length.unwrap_or(0);
        if content_length > MAX_HTTP_BODY_BYTES {
            send_err_close(
                reader.get_mut(),
                &mut json_buf,
                &mut resp_buf,
                cors,
                "413 Payload Too Large",
                "payload_too_large",
                "payload exceeds 64 MiB limit",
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

fn method_not_allowed(
    json_buf: &mut Vec<u8>,
    msg: &str,
    allow: &'static str,
) -> (&'static str, Option<&'static str>) {
    write_json_err(json_buf, "method_not_allowed", msg);
    ("405 Method Not Allowed", Some(allow))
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
    if path == "/" {
        if method != "GET" {
            return method_not_allowed(
                json_buf,
                "method not allowed; use GET /",
                "Allow: GET, OPTIONS",
            );
        }
        let _ = write!(
            json_buf,
            "{{\"ok\":true,\"service\":\"talonsearchd\",\"version\":\"{}\",\"routes\":[\"GET /health\",\"GET /indexes\",\"POST|DELETE /indexes/:name\",\"GET /indexes/:name/stats\",\"GET|POST /indexes/:name/search\",\"POST /indexes/:name/msearch\",\"POST|DELETE /indexes/:name/documents\",\"POST /indexes/:name/documents/get\",\"GET|DELETE /indexes/:name/documents/:id\",\"POST /indexes/:name/flush\",\"POST /indexes/:name/compact\"]}}",
            env!("CARGO_PKG_VERSION")
        );
        return ("200 OK", None);
    }
    if path == "/health" {
        if method != "GET" {
            return method_not_allowed(
                json_buf,
                "method not allowed; use GET /health",
                "Allow: GET, OPTIONS",
            );
        }
        let resp = HealthResp { ok: true, version: env!("CARGO_PKG_VERSION"), indexes: reg.list() };
        let _ = serde_json::to_writer(&mut *json_buf, &resp);
        return ("200 OK", None);
    }
    if path == "/indexes" {
        if method != "GET" {
            return method_not_allowed(
                json_buf,
                "method not allowed; use GET /indexes",
                "Allow: GET, OPTIONS",
            );
        }
        let _ = serde_json::to_writer(&mut *json_buf, &reg.list());
        return ("200 OK", None);
    }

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
            "route not found; call GET / for the full route list",
        );
        return ("404 Not Found", None);
    }
    let idx_name = s1.unwrap();

    if s2.is_none() && s3.is_none() {
        return match method {
            "POST" => {
                let cfg: CreateIndexBody = if body.is_empty() {
                    CreateIndexBody {
                        schema: IndexSchema::default(),
                        jsonl_path: None,
                        threads: default_threads(),
                    }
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
                    cfg.threads.max(1),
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
            _ => method_not_allowed(
                json_buf,
                "method not allowed; use POST or DELETE /indexes/:name",
                "Allow: POST, DELETE, OPTIONS",
            ),
        };
    }

    // Single route table validates method before engine lookup, then dispatches.
    let allowed: Option<(&str, &'static str)> = match (s2, s3) {
        (Some("stats"), None) if method != "GET" => {
            Some(("method not allowed; use GET /indexes/:name/stats", "Allow: GET, OPTIONS"))
        }
        (Some("search"), None) if !matches!(method, "GET" | "POST") => Some((
            "method not allowed; use GET or POST /indexes/:name/search",
            "Allow: GET, POST, OPTIONS",
        )),
        (Some("msearch" | "flush" | "compact"), None) if method != "POST" => {
            Some(("method not allowed; use POST", "Allow: POST, OPTIONS"))
        }
        (Some("documents"), None) if !matches!(method, "POST" | "DELETE") => Some((
            "method not allowed; use POST or DELETE /indexes/:name/documents",
            "Allow: POST, DELETE, OPTIONS",
        )),
        (Some("documents"), Some("get")) if method != "POST" => Some((
            "method not allowed; use POST /indexes/:name/documents/get",
            "Allow: POST, OPTIONS",
        )),
        (Some("documents"), Some(id)) if id != "get" && !matches!(method, "GET" | "DELETE") => {
            Some((
                "method not allowed; use GET or DELETE /indexes/:name/documents/:id",
                "Allow: GET, DELETE, OPTIONS",
            ))
        }
        (Some("stats" | "search" | "msearch" | "documents" | "flush" | "compact"), None)
        | (Some("documents"), Some(_)) => None,
        _ => {
            write_json_err(json_buf, "not_found", "route not found");
            return ("404 Not Found", None);
        }
    };
    if let Some((msg, allow)) = allowed {
        return method_not_allowed(json_buf, msg, allow);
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
            if raw_reqs.len() > MAX_MSEARCH_BATCH {
                write_json_err(
                    json_buf,
                    "batch_too_large",
                    &format!("msearch batch exceeds maximum of {MAX_MSEARCH_BATCH} requests"),
                );
                return ("400 Bad Request", None);
            }
            let mut reqs = Vec::with_capacity(raw_reqs.len());
            for (idx, item) in raw_reqs.into_iter().enumerate() {
                match item.into_search_request() {
                    Ok(r) => reqs.push(r),
                    Err(msg) => {
                        write_json_err(
                            json_buf,
                            "invalid_query",
                            &format!("msearch requests[{idx}]: {msg}"),
                        );
                        return ("400 Bad Request", None);
                    }
                }
            }
            let results: Vec<_> = if reqs.len() >= 4 {
                reqs.par_iter().map(|r| eng.search(r)).collect()
            } else {
                reqs.iter().map(|r| eng.search(r)).collect()
            };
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
            } else if trimmed.contains(&b'\n') {
                // Fast check: try single-object parse first only when the first line is NOT a
                // complete JSON object (i.e. pretty-printed single doc), otherwise parse NDJSON.
                let first_line =
                    trimmed.split(|&b| b == b'\n').next().unwrap_or(trimmed).trim_ascii();
                if first_line.starts_with(b"{") && first_line.ends_with(b"}") {
                    let mut out = Vec::new();
                    for (line_no, line) in trimmed.split(|&b| b == b'\n').enumerate() {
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
                                    &format!("invalid JSONL document at line {}: {e}", line_no + 1),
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
                }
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

            let mut segment_mode = false;
            let mut ingest_threads = default_threads();
            for pair in query_str.split('&').filter(|s| !s.is_empty()) {
                let Some((k, v)) = pair.split_once('=') else {
                    write_json_err(
                        json_buf,
                        "invalid_param",
                        &format!("unknown query parameter `{pair}`"),
                    );
                    return ("400 Bad Request", None);
                };
                match k {
                    "mode" if v == "segment" => segment_mode = true,
                    "mode" if v == "wal" => segment_mode = false,
                    "mode" => {
                        write_json_err(
                            json_buf,
                            "invalid_param",
                            "invalid `mode` parameter: expected `wal` or `segment`",
                        );
                        return ("400 Bad Request", None);
                    }
                    "threads" => match v.parse::<usize>() {
                        Ok(t) if t >= 1 => ingest_threads = t,
                        _ => {
                            write_json_err(
                                json_buf,
                                "invalid_param",
                                "invalid `threads` parameter: expected positive integer",
                            );
                            return ("400 Bad Request", None);
                        }
                    },
                    _ => {
                        write_json_err(
                            json_buf,
                            "invalid_param",
                            &format!("unknown query parameter `{k}`"),
                        );
                        return ("400 Bad Request", None);
                    }
                }
            }
            if segment_mode {
                let n = docs.len();
                match eng.ingest_segment_from_docs(&docs, ingest_threads) {
                    Ok(_) => {
                        purge_allocator();
                        let _ = write!(json_buf, "{{\"ok\":true,\"count\":{n}}}");
                        ("200 OK", None)
                    }
                    Err(e) => {
                        write_json_err(json_buf, "write_failed", &e.to_string());
                        ("500 Internal Server Error", None)
                    }
                }
            } else {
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
        }
        ("DELETE", Some("documents"), None) => {
            let parsed: IdsBody = match serde_json::from_slice(body) {
                Ok(b) => b,
                Err(e) => {
                    write_json_err(
                        json_buf,
                        "invalid_body",
                        &format!("invalid batch delete JSON: {e}. Expected {{\"ids\":[...]}}"),
                    );
                    return ("400 Bad Request", None);
                }
            };
            let ids = match parsed {
                IdsBody::Wrapped { ids } | IdsBody::Bare(ids) => ids,
            };
            match eng.delete_batch_live(&ids) {
                Ok(n) => {
                    let _ = write!(json_buf, "{{\"ok\":true,\"count\":{n}}}");
                    ("200 OK", None)
                }
                Err(e) => {
                    write_json_err(json_buf, "delete_failed", &e.to_string());
                    ("500 Internal Server Error", None)
                }
            }
        }
        ("POST", Some("documents"), Some("get")) => {
            let parsed: IdsBody = match serde_json::from_slice(body) {
                Ok(b) => b,
                Err(e) => {
                    write_json_err(
                        json_buf,
                        "invalid_body",
                        &format!("invalid batch get JSON: {e}. Expected {{\"ids\":[...]}}"),
                    );
                    return ("400 Bad Request", None);
                }
            };
            let ids = match parsed {
                IdsBody::Wrapped { ids } | IdsBody::Bare(ids) => ids,
            };
            let resp = DocsResp { ok: true, docs: eng.get_docs(&ids) };
            let _ = serde_json::to_writer(&mut *json_buf, &resp);
            ("200 OK", None)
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
        ("POST", Some("flush"), None) => {
            let threads = if body.is_empty() {
                default_threads()
            } else {
                match serde_json::from_slice::<MaintenanceBody>(body) {
                    Ok(m) => m.threads.max(1),
                    Err(e) => {
                        write_json_err(
                            json_buf,
                            "invalid_body",
                            &format!("invalid flush body: {e}"),
                        );
                        return ("400 Bad Request", None);
                    }
                }
            };
            match eng.flush_l0(threads) {
                Ok(_) => {
                    purge_allocator();
                    let _ = serde_json::to_writer(
                        &mut *json_buf,
                        &MetaResp { ok: true, meta: eng.meta() },
                    );
                    ("200 OK", None)
                }
                Err(e) => {
                    write_json_err(json_buf, "flush_failed", &e.to_string());
                    ("500 Internal Server Error", None)
                }
            }
        }
        ("POST", Some("compact"), None) => {
            let threads = if body.is_empty() {
                default_threads()
            } else {
                match serde_json::from_slice::<MaintenanceBody>(body) {
                    Ok(m) => m.threads.max(1),
                    Err(e) => {
                        write_json_err(
                            json_buf,
                            "invalid_body",
                            &format!("invalid compact body: {e}"),
                        );
                        return ("400 Bad Request", None);
                    }
                }
            };
            match eng.compact(threads) {
                Ok(meta) => {
                    purge_allocator();
                    let _ = serde_json::to_writer(&mut *json_buf, &MetaResp { ok: true, meta });
                    ("200 OK", None)
                }
                Err(e) => {
                    write_json_err(json_buf, "compact_failed", &e.to_string());
                    ("500 Internal Server Error", None)
                }
            }
        }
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
           --allow-local-import     Allow POST /indexes/:name with local jsonl_path (env: TALONSEARCH_ALLOW_LOCAL_IMPORT)\n  \
           --read-only-live         Open indexes via state.shm read_only_live (co-located with talonsearch-pg-cdc; env: TALONSEARCH_READ_ONLY_LIVE)\n  \
           -V, --version            Print version and exit\n  \
           -h, --help               Print this help and exit\n\n\
         ENDPOINTS:\n  \
           GET    /\n  \
           GET    /health\n  \
           GET    /indexes\n  \
           POST   /indexes/:name\n  \
           DELETE /indexes/:name\n  \
           GET    /indexes/:name/stats\n  \
           GET    /indexes/:name/search?q=<query>&limit=20\n  \
           POST   /indexes/:name/search\n  \
           POST   /indexes/:name/msearch\n  \
           POST   /indexes/:name/documents[?mode=segment&threads=N]\n  \
           POST   /indexes/:name/documents/get\n  \
           DELETE /indexes/:name/documents\n  \
           GET    /indexes/:name/documents/:id\n  \
           DELETE /indexes/:name/documents/:id\n  \
           POST   /indexes/:name/flush\n  \
           POST   /indexes/:name/compact",
        env!("CARGO_PKG_VERSION")
    );
}

fn parse_env_bool(name: &str) -> bool {
    env::var(name).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn parse_cli_bool(inline_val: Option<&str>, flag: &str) -> bool {
    match inline_val {
        None | Some("true" | "1") => true,
        Some("false" | "0") => false,
        Some(other) => {
            eprintln!("invalid value for {flag}: {other} (expected true|false)");
            std::process::exit(2);
        }
    }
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
    let mut allow_local_import = parse_env_bool("TALONSEARCH_ALLOW_LOCAL_IMPORT");
    let mut read_only_live = parse_env_bool("TALONSEARCH_READ_ONLY_LIVE");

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
            "--allow-local-import" => {
                allow_local_import = parse_cli_bool(inline_val, "--allow-local-import");
            }
            "--read-only-live" => {
                read_only_live = parse_cli_bool(inline_val, "--read-only-live");
            }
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

    let reg = Arc::new(IndexRegistry::open(
        data_dir.clone(),
        allow_local_import,
        read_only_live,
        cors_origin,
    )?);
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
        if let Ok(meta) = fs::symlink_metadata(&sock_path) {
            if !meta.file_type().is_socket() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "refusing to overwrite non-socket path '{}' for --http-unix",
                        sock_path.display()
                    ),
                ));
            }
            let _ = fs::remove_file(&sock_path);
        }
        let listener = UnixListener::bind(&sock_path)?;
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
