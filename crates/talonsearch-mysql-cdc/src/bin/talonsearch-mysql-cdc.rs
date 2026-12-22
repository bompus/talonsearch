use std::env;
use std::fs;
use std::path::PathBuf;
use talonsearch_cdc_common::{default_cdc_threads, open_mapped_engines, parse_bool_flag};
use talonsearch_core::schema::IndexSchema;
use talonsearch_mysql_cdc::wire::{
    parse_mysql_url, run_replication_stream, MysqlReplConfig, ParsedMysqlUrl, SslMode,
};
use talonsearch_mysql_cdc::{MysqlCdcProcessor, TableMapping};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[global_allocator]
static GLOBAL: bun_malloc::Global = bun_malloc::Global;

fn print_usage() {
    println!(
        "talonsearch-mysql-cdc {} — MySQL / MariaDB binlog v4 row-based CDC streamer\n\n\
         USAGE:\n  \
           talonsearch-mysql-cdc --index-dir <dir> --mapping <file.json> [OPTIONS]\n\n\
         CONNECTION OPTIONS (MYSQL_URL and MYSQL_HOST/MYSQL_PORT/MYSQL_USER/MYSQL_PWD/MYSQL_DATABASE/MYSQL_SSLMODE supported):\n  \
           --url <uri>              MySQL/MariaDB connection URL (mysql://user:pass@host:3306/db)\n  \
           --host <host>            Server host (default: 127.0.0.1)\n  \
           --port <port>            Server port (default: 3306)\n  \
           --user <user>            Replication user (default: root)\n  \
           --password <pw>          Password (prefer MYSQL_PWD env var)\n  \
           --database <db>          Default database\n  \
           --sslmode <mode>         disable | prefer | require | verify-ca | verify-full | no-verify (default: prefer)\n  \
           --sslrootcert <pem>      Custom PEM root CA bundle for TLS verification\n\n\
         REPLICATION & INDEX OPTIONS:\n  \
           --server-id <u32>        Unique replication server_id (default: 947201)\n  \
           --binlog-file <file>     Starting binlog filename if no checkpoint exists\n  \
           --binlog-pos <u64>       Starting binlog position if no checkpoint exists (default: 4)\n  \
           --backfill               Consistent-snapshot SELECT backfill before binlog streaming\n  \
           --reconnect-max-ms <ms>  Max backoff between transient reconnects (default: 30000)\n  \
           --max-reconnects <n>     Max reconnect attempts (default: unlimited; 0 disables)\n  \
           --compact-every <n>      Flush/compact tiered segments every N committed transactions\n  \
           --threads <n>            Parallel builder threads (default: min(vCPUs, 2))\n  \
           --index-dir <dir>        TalonSearch index root directory (required)\n  \
           --mapping <file.json>    TableMapping JSON file (single object or array, required)\n  \
           --schema <file.json>     Optional IndexSchema JSON used when creating a new index\n  \
           --checkpoint <file>      Binlog checkpoint file (default: <index-dir>/binlog.checkpoint)\n  \
           --max-commits <n>        Exit cleanly after N committed transactions\n  \
           --print-ready            Print READY to stdout once streaming begins\n  \
           -V, --version            Print version and exit\n  \
           -h, --help               Print this help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

#[expect(clippy::too_many_arguments, reason = "applies parsed URL fields to connection options")]
fn apply_mysql_url(
    u: ParsedMysqlUrl,
    host: &mut String,
    port: &mut u16,
    user: &mut String,
    password: &mut Option<String>,
    database: &mut Option<String>,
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
        *database = Some(db);
    }
    if let Some(sm) = u.ssl_mode {
        *ssl_mode = sm;
    }
    if let Some(rc) = u.ssl_root_cert {
        *ssl_root_cert = Some(rc);
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = env::args().collect();

    for arg in &args[1..] {
        match arg.as_str() {
            "--version" | "-V" => {
                println!(
                    "talonsearch-mysql-cdc {} ({})",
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
    let mut port: u16 = 3306;
    let mut user = "root".to_owned();
    let mut password: Option<String> = None;
    let mut database: Option<String> = None;
    let mut ssl_mode = SslMode::Prefer;
    let mut ssl_root_cert: Option<PathBuf> = None;

    if let Ok(db_url) = env::var("MYSQL_URL") {
        if !db_url.is_empty() {
            apply_mysql_url(
                parse_mysql_url(&db_url)?,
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
    if let Ok(v) = env::var("MYSQL_HOST") {
        if !v.is_empty() {
            host = v;
        }
    }
    if let Ok(v) = env::var("MYSQL_PORT") {
        if !v.is_empty() {
            port = v.parse::<u16>().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("invalid MYSQL_PORT: {v}"),
                )
            })?;
        }
    }
    if let Ok(v) = env::var("MYSQL_USER") {
        if !v.is_empty() {
            user = v;
        }
    }
    if let Ok(v) = env::var("MYSQL_PWD") {
        if !v.is_empty() {
            password = Some(v);
        }
    }
    if let Ok(v) = env::var("MYSQL_DATABASE") {
        if !v.is_empty() {
            database = Some(v);
        }
    }
    if let Ok(v) = env::var("MYSQL_SSLMODE") {
        if !v.is_empty() {
            ssl_mode = SslMode::parse(&v)?;
        }
    }

    let mut server_id: u32 = 947_201;
    let mut binlog_file: Option<String> = None;
    let mut binlog_pos: Option<u64> = None;
    let mut backfill = false;
    let mut reconnect_max_ms: u64 = 30_000;
    let mut max_reconnects: Option<u32> = None;
    let mut compact_every: Option<u64> = None;
    let mut threads: usize = default_cdc_threads();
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
            "--url" => apply_mysql_url(
                parse_mysql_url(&take_val("--url"))?,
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
            "--database" => database = Some(take_val("--database")),
            "--sslmode" => ssl_mode = SslMode::parse(&take_val("--sslmode"))?,
            "--sslrootcert" => ssl_root_cert = Some(PathBuf::from(take_val("--sslrootcert"))),
            "--server-id" => {
                let v = take_val("--server-id");
                server_id = v.parse::<u32>().unwrap_or_else(|_| {
                    eprintln!("invalid --server-id: {v}");
                    std::process::exit(2);
                });
            }
            "--binlog-file" => binlog_file = Some(take_val("--binlog-file")),
            "--binlog-pos" => {
                let v = take_val("--binlog-pos");
                binlog_pos = Some(v.parse::<u64>().unwrap_or_else(|_| {
                    eprintln!("invalid --binlog-pos: {v}");
                    std::process::exit(2);
                }));
            }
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
                eprintln!(
                    "unknown argument: {other}\nRun `talonsearch-mysql-cdc --help` for usage."
                );
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let (Some(idx_dir), Some(map_path)) = (index_dir, mapping_path) else {
        eprintln!(
            "--index-dir and --mapping are required\nRun `talonsearch-mysql-cdc --help` for usage."
        );
        std::process::exit(2);
    };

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

    let table_engines = open_mapped_engines(
        "talonsearch-mysql-cdc",
        &idx_dir,
        &default_schema,
        schema_path.is_some(),
        mappings,
        |m| m.index_dir.as_deref(),
        |m| m.index_schema.as_ref(),
    )?;

    let ckpt = checkpoint_path.unwrap_or_else(|| idx_dir.join("binlog.checkpoint"));
    let mut processor = MysqlCdcProcessor::new_multi(table_engines, Some(ckpt))?;
    let cfg = MysqlReplConfig {
        host,
        port,
        user,
        password,
        database,
        server_id,
        binlog_file,
        binlog_pos,
        ssl_mode,
        ssl_root_cert,
        backfill,
        compact_every,
        threads: threads.max(1),
        max_commits,
        print_ready,
        reconnect_max_ms,
        max_reconnects,
        expect_server: None,
    };

    run_replication_stream(&cfg, &mut processor, &mut || {})
}
