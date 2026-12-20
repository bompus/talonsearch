use parking_lot::RwLock;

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
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use talonsearch_core::doc::{DocInput, ParsedSearchRequest, SearchRequest};
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::segment::SegmentMeta;
use talonsearch_core::TalonEngine;

const MAX_HTTP_BODY_BYTES: usize = 64 * 1024 * 1024;

struct IndexRegistry {
    data_dir: PathBuf,
    allow_local_import: bool,
    indexes: RwLock<FxHashMap<String, Arc<TalonEngine>>>,
}

impl IndexRegistry {
    fn open(data_dir: PathBuf, allow_local_import: bool) -> std::io::Result<Self> {
        fs::create_dir_all(&data_dir)?;
        let mut map = FxHashMap::default();
        for entry in fs::read_dir(&data_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() && path.join("manifest.json").exists() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    if let Ok(eng) = TalonEngine::open(&path) {
                        map.insert(name.to_owned(), Arc::new(eng));
                    }
                }
            }
        }
        Ok(Self { data_dir, allow_local_import, indexes: RwLock::new(map) })
    }

    fn list(&self) -> Vec<String> {
        let mut names: Vec<String> = self.indexes.read().keys().cloned().collect();
        names.sort_unstable();
        names
    }

    fn get(&self, name: &str) -> Option<Arc<TalonEngine>> {
        self.indexes.read().get(name).cloned()
    }

    fn create_or_build(
        &self,
        name: &str,
        schema: IndexSchema,
        jsonl_path: Option<&Path>,
        threads: usize,
    ) -> std::io::Result<Arc<TalonEngine>> {
        if !is_valid_index_name(name) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid index name (allowed: ASCII letters, digits, '-', '_')",
            ));
        }
        let dir = self.data_dir.join(name);
        let eng = match jsonl_path {
            Some(jp) => {
                let (e, _) =
                    TalonEngine::build_and_open_with_schema(jp, &dir, schema, threads.max(1))?;
                purge_allocator();
                Arc::new(e)
            }
            None => Arc::new(TalonEngine::create_empty(&dir, schema)?),
        };
        self.indexes.write().insert(name.to_owned(), Arc::clone(&eng));
        Ok(eng)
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

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum HttpSearchBody {
    Structured(SearchRequest),
    Simple(ParsedSearchRequest),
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

fn json_err(status: &'static str, msg: impl ToString) -> (&'static str, String) {
    let escaped = serde_json::to_string(&msg.to_string()).unwrap_or_else(|_| "\"error\"".into());
    (status, format!("{{\"ok\":false,\"error\":{escaped}}}"))
}

fn handle_http_stream<S: Read + Write>(stream: S, reg: Arc<IndexRegistry>) {
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let mut req_line = String::with_capacity(256);
    let mut hline = String::with_capacity(256);
    let mut body: Vec<u8> = Vec::with_capacity(4096);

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
        let path = parts.next().unwrap_or("/");
        let path_only = path.split('?').next().unwrap_or(path);

        let mut content_length = 0usize;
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
                if k.eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse::<usize>().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("connection")
                    && v.trim().eq_ignore_ascii_case("close")
                {
                    close_conn = true;
                }
            }
        }

        if content_length > MAX_HTTP_BODY_BYTES {
            let err_body = "{\"ok\":false,\"error\":\"payload too large\"}";
            let resp = format!(
                "HTTP/1.1 413 Payload Too Large\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                err_body.len(),
                err_body
            );
            let out = reader.get_mut();
            let _ = out.write_all(resp.as_bytes());
            let _ = out.flush();
            return;
        }
        body.resize(content_length, 0);
        if content_length > 0 && reader.read_exact(&mut body).is_err() {
            return;
        }

        let (status, json_body) = dispatch_http(method, path_only, &body, &reg);
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
            json_body.len(),
            if close_conn { "close" } else { "keep-alive" }
        );
        let out = reader.get_mut();
        if out.write_all(resp.as_bytes()).is_err()
            || out.write_all(json_body.as_bytes()).is_err()
            || out.flush().is_err()
        {
            return;
        }
        if close_conn {
            return;
        }
    }
}

fn dispatch_http(
    method: &str,
    path: &str,
    body: &[u8],
    reg: &IndexRegistry,
) -> (&'static str, String) {
    if method == "GET" && path == "/health" {
        let resp = HealthResp { ok: true, version: env!("CARGO_PKG_VERSION"), indexes: reg.list() };
        return ("200 OK", serde_json::to_string(&resp).unwrap());
    }
    if method == "GET" && path == "/indexes" {
        return ("200 OK", serde_json::to_string(&reg.list()).unwrap());
    }

    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if segs.first().copied() != Some("indexes") || segs.len() < 2 {
        return json_err("404 Not Found", "not found");
    }
    let idx_name = segs[1];

    match (method, segs.as_slice()) {
        ("POST", ["indexes", _]) => {
            let cfg: CreateIndexBody = if body.is_empty() {
                CreateIndexBody { schema: IndexSchema::default(), jsonl_path: None, threads: 4 }
            } else {
                match serde_json::from_slice(body) {
                    Ok(c) => c,
                    Err(e) => return json_err("400 Bad Request", e),
                }
            };
            if cfg.jsonl_path.is_some() && !reg.allow_local_import {
                return json_err(
                    "403 Forbidden",
                    "local jsonl_path import requires --allow-local-import",
                );
            }
            match reg.create_or_build(
                idx_name,
                cfg.schema,
                cfg.jsonl_path.as_deref().map(Path::new),
                cfg.threads,
            ) {
                Ok(eng) => (
                    "201 Created",
                    serde_json::to_string(&MetaResp { ok: true, meta: eng.meta() }).unwrap(),
                ),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", ["indexes", _, "search"]) => {
            let Some(eng) = reg.get(idx_name) else {
                return json_err("404 Not Found", "index not found");
            };
            let req = match serde_json::from_slice::<HttpSearchBody>(body) {
                Ok(HttpSearchBody::Structured(r)) => r,
                Ok(HttpSearchBody::Simple(p)) => p.into_search_request(),
                Err(e) => return json_err("400 Bad Request", e),
            };
            ("200 OK", serde_json::to_string(&eng.search(&req)).unwrap())
        }
        ("POST", ["indexes", _, "documents"]) => {
            let Some(eng) = reg.get(idx_name) else {
                return json_err("404 Not Found", "index not found");
            };
            let trimmed = body.trim_ascii();
            let docs: Vec<DocInput> = if trimmed.starts_with(b"[") {
                match serde_json::from_slice(trimmed) {
                    Ok(v) => v,
                    Err(e) => return json_err("400 Bad Request", e),
                }
            } else if trimmed.contains(&b'\n') {
                let mut out = Vec::new();
                for line in trimmed.split(|&b| b == b'\n') {
                    let l = line.trim_ascii();
                    if l.is_empty() {
                        continue;
                    }
                    match serde_json::from_slice::<DocInput>(l) {
                        Ok(d) => out.push(d),
                        Err(e) => return json_err("400 Bad Request", e),
                    }
                }
                out
            } else {
                match serde_json::from_slice::<DocInput>(trimmed) {
                    Ok(d) => vec![d],
                    Err(e) => return json_err("400 Bad Request", e),
                }
            };
            match eng.upsert_batch_live(docs) {
                Ok(n) => ("200 OK", format!("{{\"ok\":true,\"count\":{n}}}")),
                Err(e) => json_err("500 Internal Server Error", e),
            }
        }
        ("DELETE", ["indexes", _, "documents", id_str]) => {
            let Some(eng) = reg.get(idx_name) else {
                return json_err("404 Not Found", "index not found");
            };
            let Ok(id) = id_str.parse::<u64>() else {
                return json_err("400 Bad Request", "invalid id");
            };
            match eng.delete_live(id) {
                Ok(()) => ("200 OK", "{\"ok\":true}".to_owned()),
                Err(e) => json_err("500 Internal Server Error", e),
            }
        }
        ("POST", ["indexes", _, "compact"]) => {
            let Some(eng) = reg.get(idx_name) else {
                return json_err("404 Not Found", "index not found");
            };
            match eng.compact(4) {
                Ok(meta) => {
                    purge_allocator();
                    ("200 OK", serde_json::to_string(&MetaResp { ok: true, meta }).unwrap())
                }
                Err(e) => json_err("500 Internal Server Error", e),
            }
        }
        _ => json_err("404 Not Found", "route not found"),
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let mut data_dir = PathBuf::from("./talonsearch-data");
    let mut http_addr: Option<String> = Some("127.0.0.1:7700".to_owned());
    let mut http_unix: Option<PathBuf> = None;
    let mut allow_local_import = false;

    let next_arg = |args: &[String], idx: &mut usize, flag: &str| -> String {
        *idx += 1;
        args.get(*idx).cloned().unwrap_or_else(|| {
            eprintln!("missing value for {flag}");
            std::process::exit(2);
        })
    };

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" => data_dir = PathBuf::from(next_arg(&args, &mut i, "--data-dir")),
            "--http" => {
                let val = next_arg(&args, &mut i, "--http");
                http_addr = if val == "none" { None } else { Some(val) };
            }
            "--http-unix" => {
                http_unix = Some(PathBuf::from(next_arg(&args, &mut i, "--http-unix")));
            }
            "--allow-local-import" => allow_local_import = true,
            "--help" | "-h" => {
                eprintln!(
                    "talonsearchd --data-dir <dir> [--http 127.0.0.1:7700|none] [--http-unix <path>] [--allow-local-import]"
                );
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let reg = Arc::new(IndexRegistry::open(data_dir, allow_local_import)?);
    let mut joins = Vec::new();

    if let Some(addr) = http_addr {
        let listener = TcpListener::bind(&addr)?;
        let reg_c = Arc::clone(&reg);
        joins.push(thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_nodelay(true);
                let r = Arc::clone(&reg_c);
                thread::spawn(move || handle_http_stream(stream, r));
            }
        }));
    }

    #[cfg(unix)]
    if let Some(sock_path) = http_unix {
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        let reg_c = Arc::clone(&reg);
        joins.push(thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let r = Arc::clone(&reg_c);
                thread::spawn(move || handle_http_stream(stream, r));
            }
        }));
    }

    println!("READY");
    for j in joins {
        let _ = j.join();
    }
    Ok(())
}
