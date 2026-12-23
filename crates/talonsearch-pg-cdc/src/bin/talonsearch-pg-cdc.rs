use std::env;
use std::path::PathBuf;
use talonsearch_cdc_common::{
    db_env, default_cdc_threads, env_value, open_mapping_file, Flags, ParsedDbUrl,
};
use talonsearch_pg_cdc::wire::{parse_pg_url, run_replication_stream, PgReplConfig, SslMode};
use talonsearch_pg_cdc::CdcProcessor;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[global_allocator]
static GLOBAL: bun_malloc::Global = bun_malloc::Global;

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
           --threads <n>            Parallel builder threads (default: min(vCPUs, 2))\n  \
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

fn main() -> std::io::Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();

    // Handle --help / --version before inspecting environment variables so broken DATABASE_URL/PGSSLMODE never block help.
    for arg in &args {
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

    let mut conn = ParsedDbUrl::default();
    // Precedence: defaults < DATABASE_URL < explicit PG* env vars < CLI flags.
    if let Some(url) = env_value("DATABASE_URL") {
        conn = parse_pg_url(&url)?;
    }
    conn =
        db_env(["PGHOST", "PGPORT", "PGUSER", "PGPASSWORD", "PGDATABASE", "PGSSLMODE"])?.or(conn);
    if let Some(pem) = env_value("PGSSLROOTCERT") {
        conn.ssl_root_cert = Some(PathBuf::from(pem));
    }

    let mut slot = String::new();
    let mut publication = String::new();
    let mut create_slot = false;
    let mut failover_slot = false;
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

    let mut flags = Flags::new(args);
    while let Some(flag) = flags.next_flag() {
        match flag.as_str() {
            "--url" => conn = parse_pg_url(&flags.value())?.or(conn),
            "--host" => conn.host = Some(flags.value()),
            "--port" => conn.port = Some(flags.number()),
            "--user" => conn.user = Some(flags.value()),
            "--password" => conn.password = Some(flags.value()),
            "--database" => conn.database = Some(flags.value()),
            "--sslmode" => conn.ssl_mode = Some(SslMode::parse(&flags.value())?),
            "--sslrootcert" => conn.ssl_root_cert = Some(PathBuf::from(flags.value())),
            "--slot" => slot = flags.value(),
            "--publication" => publication = flags.value(),
            "--create-slot" => create_slot = flags.is_on(),
            "--failover-slot" => failover_slot = flags.is_on(),
            "--backfill" => backfill = flags.is_on(),
            "--reconnect-max-ms" => reconnect_max_ms = flags.number(),
            "--max-reconnects" => max_reconnects = Some(flags.number()),
            "--compact-every" => compact_every = Some(flags.number()),
            "--threads" => threads = flags.number(),
            "--index-dir" => index_dir = Some(PathBuf::from(flags.value())),
            "--mapping" => mapping_path = Some(PathBuf::from(flags.value())),
            "--schema" => schema_path = Some(PathBuf::from(flags.value())),
            "--checkpoint" => checkpoint_path = Some(PathBuf::from(flags.value())),
            "--max-commits" => max_commits = Some(flags.number()),
            "--print-ready" => print_ready = flags.is_on(),
            other => {
                eprintln!("unknown argument: {other}\nRun `talonsearch-pg-cdc --help` for usage.");
                std::process::exit(2);
            }
        }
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

    let table_engines =
        open_mapping_file("talonsearch-pg-cdc", &idx_dir, &map_path, schema_path.as_deref())?;

    let ckpt = checkpoint_path.unwrap_or_else(|| idx_dir.join("lsn.checkpoint"));
    let mut processor = CdcProcessor::new_multi(table_engines, Some(ckpt))?;
    let cfg = PgReplConfig {
        host: conn.host.unwrap_or_else(|| "127.0.0.1".to_owned()),
        port: conn.port.unwrap_or(5432),
        user: conn.user.unwrap_or_else(|| "postgres".to_owned()),
        password: conn.password,
        database: conn.database.unwrap_or_else(|| "postgres".to_owned()),
        slot,
        publication,
        ssl_mode: conn.ssl_mode.unwrap_or_default(),
        ssl_root_cert: conn.ssl_root_cert,
        create_slot,
        failover_slot,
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
