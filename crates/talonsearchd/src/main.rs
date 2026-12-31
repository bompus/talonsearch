//! `talonsearchd`: serves TalonSearch indexes over HTTP/1.1.

use std::env;
use std::path::PathBuf;
use std::time::Duration;
use talonsearchd::ServerOptions;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[global_allocator]
static GLOBAL: bun_malloc::Global = bun_malloc::Global;

fn print_help() {
    println!(
        "talonsearchd {} — multi-index TalonSearch HTTP/1.1 daemon\n\n\
         USAGE:\n  \
           talonsearchd [OPTIONS]\n\n\
         OPTIONS:\n  \
           --data-dir <dir>         Index storage directory (env: TALONSEARCH_DATA_DIR, default: ./talonsearch-data)\n  \
           --http <addr|none>       TCP listen address or 'none' (env: TALONSEARCH_HTTP, default: 127.0.0.1:7700)\n  \
           --http-unix <path>       Unix domain socket path (env: TALONSEARCH_HTTP_UNIX)\n  \
           --cors-origin <origin>   Site whose pages may send requests, or * for all (env: TALONSEARCH_CORS_ORIGIN)\n  \
           --allowed-hosts <names>  Names of this server besides localhost, separated by commas (env: TALONSEARCH_ALLOWED_HOSTS)\n  \
           --allow-local-import     Allow POST /indexes/:name with local jsonl_path (env: TALONSEARCH_ALLOW_LOCAL_IMPORT)\n  \
           --read-only-live         Open indexes via state.shm read_only_live (while another program writes to them; env: TALONSEARCH_READ_ONLY_LIVE)\n  \
           --search-timeout-ms <ms>  Stop a search after this long; a request can ask for less (env: TALONSEARCH_SEARCH_TIMEOUT_MS, default: 2000, 0: never)\n  \
           --slow-ms <ms|none>      Keep searches this slow for GET /slow (env: TALONSEARCH_SLOW_MS, default: 100)\n  \
           --slow-words             Keep what was searched for in GET /slow too; it can be personal data (env: TALONSEARCH_SLOW_WORDS)\n  \
           -V, --version            Print version and exit\n  \
           -h, --help               Print this help and exit\n\n\
         ENDPOINTS:\n  \
           GET    /\n  \
           GET    /health\n  \
           GET    /metrics\n  \
           GET    /slow\n  \
           POST   /search\n  \
           POST   /msearch\n  \
           POST   /complete\n  \
           GET    /indexes\n  \
           POST   /indexes/:name\n  \
           DELETE /indexes/:name\n  \
           GET    /aliases\n  \
           PUT    /aliases/:name\n  \
           DELETE /aliases/:name\n  \
           GET    /indexes/:name/stats\n  \
           GET    /indexes/:name/search?q=<query>&limit=20\n  \
           POST   /indexes/:name/search\n  \
           POST   /indexes/:name/msearch\n  \
           GET    /indexes/:name/complete?q=<text>\n  \
           POST   /indexes/:name/complete\n  \
           POST   /indexes/:name/documents\n  \
           PATCH  /indexes/:name/documents\n  \
           PUT    /indexes/:name/documents[?allow_empty=true]\n  \
           POST   /indexes/:name/documents/get\n  \
           DELETE /indexes/:name/documents\n  \
           GET    /indexes/:name/documents/:id\n  \
           PATCH  /indexes/:name/documents/:id\n  \
           DELETE /indexes/:name/documents/:id\n  \
           POST   /indexes/:name/sync\n  \
           POST   /indexes/:name/sync/:id\n  \
           POST   /indexes/:name/sync/:id/commit\n  \
           DELETE /indexes/:name/sync/:id\n  \
           POST   /indexes/:name/persist\n  \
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
            talonsearch_core::log!("invalid value for {flag}: {other} (expected true|false)");
            std::process::exit(2);
        }
    }
}

fn slow_ms_or_exit(v: &str, name: &str) -> Option<Duration> {
    if v == "none" {
        return None;
    }
    let ms = v.parse::<u64>().unwrap_or_else(|_| {
        talonsearch_core::log!(
            "invalid value for {name}: {v} (expected whole milliseconds or none)"
        );
        std::process::exit(2);
    });
    Some(Duration::from_millis(ms))
}

fn timeout_ms_or_exit(v: &str, name: &str) -> u64 {
    v.parse().unwrap_or_else(|_| {
        talonsearch_core::log!(
            "invalid value for {name}: {v} (expected whole milliseconds, 0 for never)"
        );
        std::process::exit(2);
    })
}

fn names_or_exit(v: &str) -> Vec<String> {
    let names = v.split(',').filter(|name| !name.trim().is_empty());
    names.map(talonsearchd::host_name).collect::<Result<_, _>>().unwrap_or_else(|why| {
        talonsearch_core::log!("{why}");
        std::process::exit(2);
    })
}

fn main() {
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
    let mut allowed_hosts =
        env::var("TALONSEARCH_ALLOWED_HOSTS").map_or_else(|_| Vec::new(), |v| names_or_exit(&v));
    let mut allow_local_import = parse_env_bool("TALONSEARCH_ALLOW_LOCAL_IMPORT");
    let mut read_only_live = parse_env_bool("TALONSEARCH_READ_ONLY_LIVE");

    let mut slow_over = env::var("TALONSEARCH_SLOW_MS")
        .map_or(ServerOptions::default().slow_over, |v| slow_ms_or_exit(&v, "TALONSEARCH_SLOW_MS"));
    let mut slow_words = parse_env_bool("TALONSEARCH_SLOW_WORDS");
    let mut search_timeout_ms = env::var("TALONSEARCH_SEARCH_TIMEOUT_MS")
        .map_or(ServerOptions::default().search_timeout_ms, |v| {
            timeout_ms_or_exit(&v, "TALONSEARCH_SEARCH_TIMEOUT_MS")
        });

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
                talonsearch_core::log!("missing value for {flag_name}");
                std::process::exit(2);
            })
        };
        match flag {
            "--data-dir" => data_dir = PathBuf::from(take_val("--data-dir")),
            "--http" => {
                let val = take_val("--http");
                http_addr = if val == "none" { None } else { Some(val) };
            }
            "--http-unix" => {
                http_unix = Some(PathBuf::from(take_val(flag)));
            }
            "--cors-origin" => cors_origin = Some(take_val("--cors-origin")),
            "--allowed-hosts" => allowed_hosts = names_or_exit(&take_val(flag)),
            "--allow-local-import" => {
                allow_local_import = parse_cli_bool(inline_val, "--allow-local-import");
            }
            "--read-only-live" => {
                read_only_live = parse_cli_bool(inline_val, "--read-only-live");
            }
            "--slow-ms" => slow_over = slow_ms_or_exit(&take_val("--slow-ms"), "--slow-ms"),
            "--search-timeout-ms" => search_timeout_ms = timeout_ms_or_exit(&take_val(flag), flag),
            "--slow-words" => slow_words = parse_cli_bool(inline_val, "--slow-words"),
            "--version" | "-V" => {
                println!(
                    "talonsearchd {} ({})",
                    talonsearch_core::VERSION,
                    talonsearch_core::GIT_SHA
                );
                return;
            }
            "--help" | "-h" => {
                print_help();
                return;
            }
            other => {
                talonsearch_core::log!(
                    "unknown argument: {other}\nRun `talonsearchd --help` for usage."
                );
                std::process::exit(2);
            }
        }
        i += 1;
    }

    if http_addr.is_none() && http_unix.is_none() {
        talonsearch_core::log!(
            "talonsearchd: no listener configured (specify --http <addr> or --http-unix <path>)"
        );
        std::process::exit(2);
    }
    let served = talonsearchd::serve(ServerOptions {
        data_dir,
        http_addr,
        http_unix,
        cors_origin,
        allowed_hosts,
        allow_local_import,
        read_only_live,
        slow_over,
        search_timeout_ms,
        slow_words,
        managed: Vec::new(),
        configured_names: Vec::new(),
        writer_lock: None,
        until_open: Vec::new(),
    });
    if let Err(e) = served {
        talonsearch_core::log!("talonsearchd: {e}");
        std::process::exit(1);
    }
}
