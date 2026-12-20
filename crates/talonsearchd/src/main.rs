use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use talonsearch_core::doc::{DocInput, FilterSpec, SearchRequest};
use talonsearch_core::parser::parse_query;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::TalonEngine;
use talonsearch_ffi::{execute_ffi_command, FfiCommand, FfiResponse};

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
    Simple {
        q: String,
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
}

const fn default_limit() -> usize {
    20
}
const fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct IpcEnvelope {
    index: String,
    #[serde(flatten)]
    cmd: FfiCommand,
}

#[derive(Debug, Serialize)]
struct HealthResp<'a> {
    ok: bool,
    version: &'a str,
    indexes: Vec<String>,
}

const MAX_HTTP_BODY_BYTES: usize = 64 * 1024 * 1024;

fn handle_http_stream<S: Read + Write>(stream: S, reg: Arc<IndexRegistry>) {
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    loop {
        let mut req_line = String::new();
        match reader.read_line(&mut req_line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let req_line = req_line.trim_end_matches(['\r', '\n']);
        if req_line.is_empty() {
            continue;
        }
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("/");
        let path_only = path.split('?').next().unwrap_or(path);

        let mut content_length = 0usize;
        let mut close_conn = false;
        loop {
            let mut hline = String::new();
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
        let mut body = vec![0u8; content_length];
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
        return ("404 Not Found", "{\"ok\":false,\"error\":\"not found\"}".to_owned());
    }
    let idx_name = segs[1];

    match (method, segs.as_slice()) {
        ("POST", ["indexes", _]) => {
            let cfg: CreateIndexBody = if body.is_empty() {
                CreateIndexBody { schema: IndexSchema::default(), jsonl_path: None, threads: 4 }
            } else {
                match serde_json::from_slice(body) {
                    Ok(c) => c,
                    Err(e) => {
                        return (
                            "400 Bad Request",
                            format!(
                                "{{\"ok\":false,\"error\":{}}}",
                                serde_json::to_string(&e.to_string()).unwrap()
                            ),
                        );
                    }
                }
            };
            if cfg.jsonl_path.is_some() && !reg.allow_local_import {
                return (
                    "403 Forbidden",
                    "{\"ok\":false,\"error\":\"local jsonl_path import requires --allow-local-import\"}"
                        .to_owned(),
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
                    serde_json::to_string(&FfiResponse {
                        ok: true,
                        search: None,
                        meta: Some(eng.meta()),
                        count: None,
                        error: None,
                    })
                    .unwrap(),
                ),
                Err(e) => (
                    "400 Bad Request",
                    format!(
                        "{{\"ok\":false,\"error\":{}}}",
                        serde_json::to_string(&e.to_string()).unwrap()
                    ),
                ),
            }
        }
        ("POST", ["indexes", _, "search"]) => {
            let Some(eng) = reg.get(idx_name) else {
                return (
                    "404 Not Found",
                    "{\"ok\":false,\"error\":\"index not found\"}".to_owned(),
                );
            };
            let req = match serde_json::from_slice::<HttpSearchBody>(body) {
                Ok(HttpSearchBody::Structured(r)) => r,
                Ok(HttpSearchBody::Simple {
                    q,
                    limit,
                    filter,
                    need_exact_total,
                    need_facets,
                    enable_proximity_boost,
                }) => {
                    let mut r = parse_query(&q, limit);
                    r.filter = filter;
                    r.need_exact_total = need_exact_total;
                    r.need_facets = need_facets;
                    r.enable_proximity_boost = enable_proximity_boost;
                    r
                }
                Err(e) => {
                    return (
                        "400 Bad Request",
                        format!(
                            "{{\"ok\":false,\"error\":{}}}",
                            serde_json::to_string(&e.to_string()).unwrap()
                        ),
                    );
                }
            };
            let resp = eng.search(&req);
            ("200 OK", serde_json::to_string(&resp).unwrap())
        }
        ("POST", ["indexes", _, "documents"]) => {
            let Some(eng) = reg.get(idx_name) else {
                return (
                    "404 Not Found",
                    "{\"ok\":false,\"error\":\"index not found\"}".to_owned(),
                );
            };
            let trimmed = body.trim_ascii();
            let docs: Vec<DocInput> = if trimmed.starts_with(b"[") {
                match serde_json::from_slice(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        return (
                            "400 Bad Request",
                            format!(
                                "{{\"ok\":false,\"error\":{}}}",
                                serde_json::to_string(&e.to_string()).unwrap()
                            ),
                        );
                    }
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
                        Err(e) => {
                            return (
                                "400 Bad Request",
                                format!(
                                    "{{\"ok\":false,\"error\":{}}}",
                                    serde_json::to_string(&e.to_string()).unwrap()
                                ),
                            );
                        }
                    }
                }
                out
            } else {
                match serde_json::from_slice::<DocInput>(trimmed) {
                    Ok(d) => vec![d],
                    Err(e) => {
                        return (
                            "400 Bad Request",
                            format!(
                                "{{\"ok\":false,\"error\":{}}}",
                                serde_json::to_string(&e.to_string()).unwrap()
                            ),
                        );
                    }
                }
            };
            let n = docs.len();
            for d in docs {
                if let Err(e) = eng.upsert_live(d) {
                    return (
                        "500 Internal Server Error",
                        format!(
                            "{{\"ok\":false,\"error\":{}}}",
                            serde_json::to_string(&e.to_string()).unwrap()
                        ),
                    );
                }
            }
            ("200 OK", format!("{{\"ok\":true,\"count\":{n}}}"))
        }
        ("DELETE", ["indexes", _, "documents", id_str]) => {
            let Some(eng) = reg.get(idx_name) else {
                return (
                    "404 Not Found",
                    "{\"ok\":false,\"error\":\"index not found\"}".to_owned(),
                );
            };
            let Ok(id) = id_str.parse::<u64>() else {
                return ("400 Bad Request", "{\"ok\":false,\"error\":\"invalid id\"}".to_owned());
            };
            match eng.delete_live(id) {
                Ok(()) => ("200 OK", "{\"ok\":true}".to_owned()),
                Err(e) => (
                    "500 Internal Server Error",
                    format!(
                        "{{\"ok\":false,\"error\":{}}}",
                        serde_json::to_string(&e.to_string()).unwrap()
                    ),
                ),
            }
        }
        ("POST", ["indexes", _, "compact"]) => {
            let Some(eng) = reg.get(idx_name) else {
                return (
                    "404 Not Found",
                    "{\"ok\":false,\"error\":\"index not found\"}".to_owned(),
                );
            };
            match eng.compact(4) {
                Ok(meta) => (
                    "200 OK",
                    serde_json::to_string(&FfiResponse {
                        ok: true,
                        search: None,
                        meta: Some(meta),
                        count: None,
                        error: None,
                    })
                    .unwrap(),
                ),
                Err(e) => (
                    "500 Internal Server Error",
                    format!(
                        "{{\"ok\":false,\"error\":{}}}",
                        serde_json::to_string(&e.to_string()).unwrap()
                    ),
                ),
            }
        }
        _ => ("404 Not Found", "{\"ok\":false,\"error\":\"route not found\"}".to_owned()),
    }
}

fn handle_ipc_stream<R: Read, W: Write>(reader_io: R, writer_io: W, reg: Arc<IndexRegistry>) {
    let mut reader = BufReader::with_capacity(64 * 1024, reader_io);
    let mut writer = BufWriter::with_capacity(64 * 1024, writer_io);
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<IpcEnvelope>(trimmed) {
            Ok(env) => match reg.get(&env.index) {
                Some(eng) => execute_ffi_command(&eng, env.cmd),
                None => FfiResponse {
                    ok: false,
                    search: None,
                    meta: None,
                    count: None,
                    error: Some(format!("index not found: {}", env.index)),
                },
            },
            Err(e) => FfiResponse {
                ok: false,
                search: None,
                meta: None,
                count: None,
                error: Some(e.to_string()),
            },
        };
        let out = serde_json::to_string(&resp).unwrap();
        if writer.write_all(out.as_bytes()).is_err()
            || writer.write_all(b"\n").is_err()
            || writer.flush().is_err()
        {
            return;
        }
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let mut data_dir = PathBuf::from("./talonsearch-data");
    let mut http_addr: Option<String> = Some("127.0.0.1:7700".to_owned());
    let mut http_unix: Option<PathBuf> = None;
    let mut ipc_addr: Option<String> = None;
    let mut ipc_unix: Option<PathBuf> = None;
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
            "--ipc-addr" => ipc_addr = Some(next_arg(&args, &mut i, "--ipc-addr")),
            "--ipc-unix" => ipc_unix = Some(PathBuf::from(next_arg(&args, &mut i, "--ipc-unix"))),
            "--allow-local-import" => allow_local_import = true,
            "--help" | "-h" => {
                eprintln!(
                    "talonsearchd --data-dir <dir> [--http 127.0.0.1:7700|none] [--http-unix <path>] [--ipc-addr 127.0.0.1:7701] [--ipc-unix <path>] [--allow-local-import]"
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

    if let Some(addr) = ipc_addr {
        let listener = TcpListener::bind(&addr)?;
        let reg_c = Arc::clone(&reg);
        joins.push(thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_nodelay(true);
                if let Ok(r_clone) = stream.try_clone() {
                    let reg_t = Arc::clone(&reg_c);
                    thread::spawn(move || handle_ipc_stream(r_clone, stream, reg_t));
                }
            }
        }));
    }

    #[cfg(unix)]
    if let Some(sock_path) = ipc_unix {
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        let reg_c = Arc::clone(&reg);
        joins.push(thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if let Ok(r_clone) = stream.try_clone() {
                    let reg_t = Arc::clone(&reg_c);
                    thread::spawn(move || handle_ipc_stream(r_clone, stream, reg_t));
                }
            }
        }));
    }

    println!("READY");
    for j in joins {
        let _ = j.join();
    }
    Ok(())
}
