use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::TalonEngine;
use talonsearch_pg_cdc::wire::{parse_pg_url, run_replication_stream, PgReplConfig, SslMode};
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
           --sslmode <mode>         disable | prefer | require | no-verify (default: prefer)\n  \
           --sslrootcert <pem>      Custom PEM root CA bundle for TLS verification\n\n\
         REPLICATION & INDEX OPTIONS:\n  \
           --slot <name>            Logical replication slot name (required)\n  \
           --publication <name>     PostgreSQL publication name (required)\n  \
           --create-slot            Create logical slot if missing\n  \
           --backfill               Snapshot-consistent COPY backfill before WAL streaming\n  \
           --compact-every <n>      Flush/compact tiered segments every N committed transactions\n  \
           --threads <n>            Parallel builder threads for backfill/compaction (default: 4)\n  \\
           --index-dir <dir>        TalonSearch index directory (required)\n  \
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

fn main() -> std::io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let mut host = env::var("PGHOST").unwrap_or_else(|_| "127.0.0.1".to_owned());
    let mut port: u16 = env::var("PGPORT").ok().and_then(|v| v.parse::<u16>().ok()).unwrap_or(5432);
    let mut user = env::var("PGUSER").unwrap_or_else(|_| "postgres".to_owned());
    let mut password: Option<String> = env::var("PGPASSWORD").ok();
    let mut database = env::var("PGDATABASE").unwrap_or_else(|_| "postgres".to_owned());
    let mut ssl_mode = match env::var("PGSSLMODE") {
        Ok(v) if !v.is_empty() => SslMode::parse(&v)?,
        _ => SslMode::Prefer,
    };
    let mut ssl_root_cert: Option<PathBuf> =
        env::var("PGSSLROOTCERT").ok().filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Ok(db_url) = env::var("DATABASE_URL") {
        if !db_url.is_empty() {
            let u = parse_pg_url(&db_url)?;
            if let Some(h) = u.host {
                host = h;
            }
            if let Some(p) = u.port {
                port = p;
            }
            if let Some(usr) = u.user {
                user = usr;
            }
            if let Some(pw) = u.password {
                password = Some(pw);
            }
            if let Some(db) = u.database {
                database = db;
            }
            if let Some(sm) = u.ssl_mode {
                ssl_mode = sm;
            }
            if let Some(rc) = u.ssl_root_cert {
                ssl_root_cert = Some(rc);
            }
        }
    }
    let mut slot = String::new();
    let mut publication = String::new();
    let mut create_slot = false;
    let mut backfill = false;
    let mut compact_every: Option<u64> = None;
    let mut threads: usize = 4;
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
            "--url" => {
                let u = parse_pg_url(&take_val("--url"))?;
                if let Some(h) = u.host {
                    host = h;
                }
                if let Some(p) = u.port {
                    port = p;
                }
                if let Some(usr) = u.user {
                    user = usr;
                }
                if let Some(pw) = u.password {
                    password = Some(pw);
                }
                if let Some(db) = u.database {
                    database = db;
                }
                if let Some(sm) = u.ssl_mode {
                    ssl_mode = sm;
                }
                if let Some(rc) = u.ssl_root_cert {
                    ssl_root_cert = Some(rc);
                }
            }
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
            "--create-slot" => create_slot = true,
            "--backfill" => backfill = true,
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
            "--print-ready" => print_ready = true,
            "--version" | "-V" => {
                println!("talonsearch-pg-cdc {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                print_usage();
                return Ok(());
            }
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

    let schema = match schema_path {
        Some(p) => serde_json::from_str(&fs::read_to_string(&p)?)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
        None => IndexSchema::default(),
    };

    let engine = if idx_dir.join("manifest.json").exists() {
        Arc::new(TalonEngine::open(&idx_dir)?)
    } else {
        Arc::new(TalonEngine::create_empty(&idx_dir, schema)?)
    };

    let ckpt = checkpoint_path.unwrap_or_else(|| idx_dir.join("lsn.checkpoint"));
    let mut processor = CdcProcessor::new(engine, mappings, Some(ckpt))?;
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
        backfill,
        compact_every,
        threads,
        max_commits,
        print_ready,
    };

    run_replication_stream(&cfg, &mut processor)
}
