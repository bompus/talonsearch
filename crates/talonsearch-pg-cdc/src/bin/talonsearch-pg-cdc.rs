use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::{default_threads, TalonEngine};
use talonsearch_pg_cdc::wire::{
    parse_pg_url, run_replication_stream, ParsedPgUrl, PgReplConfig, SslMode,
};
use talonsearch_pg_cdc::{CdcProcessor, TableMapping};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn print_usage() {
    println!(
        "talonsearch-pg-cdc {} — PostgreSQL pgoutput logical-replication CDC streamer\n\n\
         USAGE:\n  \
           talonsearch-pg-cdc --slot <slot> --publication <pub> --index-dir <dir> --mapping <file.json> [OPTIONS]\n\n\
         CONNECTION OPTIONS (DATABASE_URL and PGHOST/PGPORT/PGUSER/PGPASSWORD/PGDATABASE/PGSSLMODE/PGSSLROOTCERT supported):\n  \
           --url <uri>              PostgreSQL connection URL (postgres://user:pass@host:port/db)\n  \
           --host <host>            PostgreSQL host (default: 127.0.0.1)\n  \
           --port <port>            PostgreSQL port (default: 5432)\n  \
           --user <user>            PostgreSQL user (default: postgres)\n  \
           --password <pw>          PostgreSQL password (prefer PGPASSWORD env var)\n  \
           --database <db>          PostgreSQL database (default: postgres)\n  \
           --sslmode <mode>         disable | prefer | require | verify-ca | verify-full | no-verify (default: prefer)\n  \
           --sslrootcert <pem>      Custom PEM root CA bundle for TLS verification\n\n\
         REPLICATION & INDEX OPTIONS:\n  \
           --slot <name>            Logical replication slot name (required)\n  \
           --publication <name>     PostgreSQL publication name (required)\n  \
           --create-slot            Create logical slot if missing\n  \
           --failover-slot          Add PG 17+ (FAILOVER) when creating a logical slot\n  \
           --backfill               Snapshot-consistent COPY backfill before WAL streaming\n  \
           --reconnect-max-ms <ms>  Max backoff between transient reconnects (default: 30000)\n  \
           --max-reconnects <n>     Max reconnect attempts (default: unlimited; 0 disables)\n  \
           --compact-every <n>      Flush/compact tiered segments every N committed transactions\n  \
           --threads <n>            Parallel builder threads (default: host vCPUs)\n  \
           --index-dir <dir>        TalonSearch index root directory (required)\n  \
           --mapping <file.json>    TableMapping JSON file (single object or array, required)\n  \
           --schema <file.json>     Optional IndexSchema JSON used when creating a new index\n  \
           --checkpoint <file>      LSN checkpoint file (default: <index-dir>/lsn.checkpoint)\n  \
           --max-commits <n>        Exit cleanly after N committed transactions\n  \
           --print-ready            Print READY to stdout once streaming begins\n  \
           -V, --version            Print version and exit\n  \
           -h, --help               Print this help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

#[expect(clippy::too_many_arguments, reason = "applies parsed URL fields to connection options")]
fn apply_pg_url(
    u: ParsedPgUrl,
    host: &mut String,
    port: &mut u16,
    user: &mut String,
    password: &mut Option<String>,
    database: &mut String,
    ssl_mode: &mut SslMode,
    ssl_root_cert: &mut Option<PathBuf>,
) {
    if let Some(h) = u.host {
        *host = h;
    }
    if let Some(p) = u.port {
        *port = p;
    }
    if let Some(usr) = u.user {
        *user = usr;
    }
    if let Some(pw) = u.password {
        *password = Some(pw);
    }
    if let Some(db) = u.database {
        *database = db;
    }
    if let Some(sm) = u.ssl_mode {
        *ssl_mode = sm;
    }
    if let Some(rc) = u.ssl_root_cert {
        *ssl_root_cert = Some(rc);
    }
}

fn parse_bool_flag(inline_val: Option<&str>, flag_name: &str) -> bool {
    match inline_val {
        None => true,
        Some(v) if v.eq_ignore_ascii_case("true") || v == "1" => true,
        Some(v) if v.eq_ignore_ascii_case("false") || v == "0" => false,
        Some(other) => {
            eprintln!("invalid boolean value for {flag_name}: {other}");
            std::process::exit(2);
        }
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = env::args().collect();

    // Handle --help / --version before inspecting environment variables so broken DATABASE_URL/PGSSLMODE never block help.
    for arg in &args[1..] {
        match arg.as_str() {
            "--version" | "-V" => {
                println!(
                    "talonsearch-pg-cdc {} ({})",
                    talonsearch_core::VERSION,
                    talonsearch_core::GIT_SHA
                );
                return Ok(());
            }
            "--help" | "-h" => {
                print_usage();
                return Ok(());
            }
            _ => {}
        }
    }

    let mut host = "127.0.0.1".to_owned();
    let mut port: u16 = 5432;
    let mut user = "postgres".to_owned();
    let mut password: Option<String> = None;
    let mut database = "postgres".to_owned();
    let mut ssl_mode = SslMode::Prefer;
    let mut ssl_root_cert: Option<PathBuf> = None;

    // Precedence: defaults < DATABASE_URL < explicit PG* env vars < CLI flags.
    if let Ok(db_url) = env::var("DATABASE_URL") {
        if !db_url.is_empty() {
            apply_pg_url(
                parse_pg_url(&db_url)?,
                &mut host,
                &mut port,
                &mut user,
                &mut password,
                &mut database,
                &mut ssl_mode,
                &mut ssl_root_cert,
            );
        }
    }
    if let Ok(v) = env::var("PGHOST") {
        if !v.is_empty() {
            host = v;
        }
    }
    if let Ok(v) = env::var("PGPORT") {
        if !v.is_empty() {
            port = v.parse::<u16>().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("invalid PGPORT: {v}"),
                )
            })?;
        }
    }
    if let Ok(v) = env::var("PGUSER") {
        if !v.is_empty() {
            user = v;
        }
    }
    if let Ok(v) = env::var("PGPASSWORD") {
        if !v.is_empty() {
            password = Some(v);
        }
    }
    if let Ok(v) = env::var("PGDATABASE") {
        if !v.is_empty() {
            database = v;
        }
    }
    if let Ok(v) = env::var("PGSSLMODE") {
        if !v.is_empty() {
            ssl_mode = SslMode::parse(&v)?;
        }
    }
    if let Ok(v) = env::var("PGSSLROOTCERT") {
        if !v.is_empty() {
            ssl_root_cert = Some(PathBuf::from(v));
        }
    }

    let mut slot = String::new();
    let mut publication = String::new();
    let mut create_slot = false;
    let mut failover_slot = false;
    let mut backfill = false;
    let mut reconnect_max_ms: u64 = 30_000;
    let mut max_reconnects: Option<u32> = None;
    let mut compact_every: Option<u64> = None;
    let mut threads: usize = default_threads();
    let mut index_dir: Option<PathBuf> = None;
    let mut mapping_path: Option<PathBuf> = None;
    let mut schema_path: Option<PathBuf> = None;
    let mut checkpoint_path: Option<PathBuf> = None;
    let mut max_commits: Option<u64> = None;
    let mut print_ready = false;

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
            "--url" => apply_pg_url(
                parse_pg_url(&take_val("--url"))?,
                &mut host,
                &mut port,
                &mut user,
                &mut password,
                &mut database,
                &mut ssl_mode,
                &mut ssl_root_cert,
            ),
            "--host" => host = take_val("--host"),
            "--port" => {
                let v = take_val("--port");
                port = v.parse::<u16>().unwrap_or_else(|_| {
                    eprintln!("invalid --port: {v}");
                    std::process::exit(2);
                });
            }
            "--user" => user = take_val("--user"),
            "--password" => password = Some(take_val("--password")),
            "--database" => database = take_val("--database"),
            "--sslmode" => ssl_mode = SslMode::parse(&take_val("--sslmode"))?,
            "--sslrootcert" => ssl_root_cert = Some(PathBuf::from(take_val("--sslrootcert"))),
            "--slot" => slot = take_val("--slot"),
            "--publication" => publication = take_val("--publication"),
            "--create-slot" => create_slot = parse_bool_flag(inline_val, "--create-slot"),
            "--failover-slot" => failover_slot = parse_bool_flag(inline_val, "--failover-slot"),
            "--backfill" => backfill = parse_bool_flag(inline_val, "--backfill"),
            "--reconnect-max-ms" => {
                let v = take_val("--reconnect-max-ms");
                reconnect_max_ms = v.parse::<u64>().unwrap_or_else(|_| {
                    eprintln!("invalid --reconnect-max-ms: {v}");
                    std::process::exit(2);
                });
            }
            "--max-reconnects" => {
                let v = take_val("--max-reconnects");
                max_reconnects = Some(v.parse::<u32>().unwrap_or_else(|_| {
                    eprintln!("invalid --max-reconnects: {v}");
                    std::process::exit(2);
                }));
            }
            "--compact-every" => {
                let v = take_val("--compact-every");
                compact_every = Some(v.parse::<u64>().unwrap_or_else(|_| {
                    eprintln!("invalid --compact-every: {v}");
                    std::process::exit(2);
                }));
            }
            "--threads" => {
                let v = take_val("--threads");
                threads = v.parse::<usize>().unwrap_or_else(|_| {
                    eprintln!("invalid --threads: {v}");
                    std::process::exit(2);
                });
            }
            "--index-dir" => index_dir = Some(PathBuf::from(take_val("--index-dir"))),
            "--mapping" => mapping_path = Some(PathBuf::from(take_val("--mapping"))),
            "--schema" => schema_path = Some(PathBuf::from(take_val("--schema"))),
            "--checkpoint" => checkpoint_path = Some(PathBuf::from(take_val("--checkpoint"))),
            "--max-commits" => {
                let v = take_val("--max-commits");
                max_commits = Some(v.parse::<u64>().unwrap_or_else(|_| {
                    eprintln!("invalid --max-commits: {v}");
                    std::process::exit(2);
                }));
            }
            "--print-ready" => print_ready = parse_bool_flag(inline_val, "--print-ready"),
            other => {
                eprintln!("unknown argument: {other}\nRun `talonsearch-pg-cdc --help` for usage.");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let (Some(idx_dir), Some(map_path)) = (index_dir, mapping_path) else {
        eprintln!(
            "--index-dir and --mapping are required\nRun `talonsearch-pg-cdc --help` for usage."
        );
        std::process::exit(2);
    };
    if slot.is_empty() || publication.is_empty() {
        eprintln!(
            "--slot and --publication are required\nRun `talonsearch-pg-cdc --help` for usage."
        );
        std::process::exit(2);
    }

    let raw_map = fs::read_to_string(&map_path)?;
    let mappings: Vec<TableMapping> = if raw_map.trim_start().starts_with('[') {
        serde_json::from_str(&raw_map)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
    } else {
        let single: TableMapping = serde_json::from_str(&raw_map)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        vec![single]
    };

    let default_schema: IndexSchema = match schema_path.as_ref() {
        Some(p) => serde_json::from_str(&fs::read_to_string(p)?)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
        None => IndexSchema::default(),
    };

    fs::create_dir_all(&idx_dir)?;
    let mut opened_engines: HashMap<PathBuf, Arc<TalonEngine>> = HashMap::new();
    let mut table_engines: Vec<(TableMapping, Arc<TalonEngine>)> =
        Vec::with_capacity(mappings.len());

    for m in mappings {
        let target_dir = match m.index_dir.as_deref() {
            Some(rel) if !rel.is_empty() => {
                let p = Path::new(rel);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    idx_dir.join(p)
                }
            }
            _ => idx_dir.clone(),
        };
        let eng = if let Some(existing) = opened_engines.get(&target_dir) {
            Arc::clone(existing)
        } else {
            let e = if target_dir.join("manifest.json").exists() {
                if schema_path.is_some() || m.index_schema.is_some() {
                    eprintln!(
                        "talonsearch-pg-cdc: WARNING — schema config is ignored because index '{}' already exists",
                        target_dir.display()
                    );
                }
                Arc::new(TalonEngine::open(&target_dir)?)
            } else {
                let sc = m.index_schema.clone().unwrap_or_else(|| default_schema.clone());
                Arc::new(TalonEngine::create_empty(&target_dir, sc)?)
            };
            opened_engines.insert(target_dir, Arc::clone(&e));
            e
        };
        table_engines.push((m, eng));
    }

    let ckpt = checkpoint_path.unwrap_or_else(|| idx_dir.join("lsn.checkpoint"));
    let mut processor = CdcProcessor::new_multi(table_engines, Some(ckpt))?;
    let cfg = PgReplConfig {
        host,
        port,
        user,
        password,
        database,
        slot,
        publication,
        ssl_mode,
        ssl_root_cert,
        create_slot,
        failover_slot,
        backfill,
        compact_every,
        threads: threads.max(1),
        max_commits,
        print_ready,
        reconnect_max_ms,
        max_reconnects,
    };

    run_replication_stream(&cfg, &mut processor)
}
