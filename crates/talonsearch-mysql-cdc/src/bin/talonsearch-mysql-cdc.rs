use std::env;
use std::path::PathBuf;
use talonsearch_cdc_common::{
    db_env, default_cdc_threads, env_value, open_mapping_file, Flags, ParsedDbUrl,
};
use talonsearch_mysql_cdc::wire::{
    parse_mysql_url, run_replication_stream, MysqlReplConfig, SslMode,
};
use talonsearch_mysql_cdc::MysqlCdcProcessor;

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

fn main() -> std::io::Result<()> {
    let mut conn = ParsedDbUrl::default();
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

    let mut flags = Flags::new(env::args().skip(1).collect());
    while let Some(flag) = flags.next_flag() {
        match flag.as_str() {
            "--url" => conn = parse_mysql_url(&flags.value())?.or(conn),
            "--host" => conn.host = Some(flags.value()),
            "--port" => conn.port = Some(flags.number()),
            "--user" => conn.user = Some(flags.value()),
            "--password" => conn.password = Some(flags.value()),
            "--database" => conn.database = Some(flags.value()),
            "--sslmode" => conn.ssl_mode = Some(SslMode::parse(&flags.value())?),
            "--sslrootcert" => conn.ssl_root_cert = Some(PathBuf::from(flags.value())),
            "--server-id" => server_id = flags.number(),
            "--binlog-file" => binlog_file = Some(flags.value()),
            "--binlog-pos" => binlog_pos = Some(flags.number()),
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
            other => {
                eprintln!(
                    "unknown argument: {other}\nRun `talonsearch-mysql-cdc --help` for usage."
                );
                std::process::exit(2);
            }
        }
    }

    // After the flags, so that a broken variable never blocks --help. Flags win over MYSQL_*
    // variables, and those over MYSQL_URL.
    conn = conn.or(db_env([
        "MYSQL_HOST",
        "MYSQL_PORT",
        "MYSQL_USER",
        "MYSQL_PWD",
        "MYSQL_DATABASE",
        "MYSQL_SSLMODE",
    ])?);
    if let Some(url) = env_value("MYSQL_URL") {
        conn = conn.or(parse_mysql_url(&url)?);
    }

    let (Some(idx_dir), Some(map_path)) = (index_dir, mapping_path) else {
        eprintln!(
            "--index-dir and --mapping are required\nRun `talonsearch-mysql-cdc --help` for usage."
        );
        std::process::exit(2);
    };

    let table_engines =
        open_mapping_file("talonsearch-mysql-cdc", &idx_dir, &map_path, schema_path.as_deref())?;

    let ckpt = checkpoint_path.unwrap_or_else(|| idx_dir.join("binlog.checkpoint"));
    let mut processor = MysqlCdcProcessor::new_multi(table_engines, Some(ckpt))?;
    let cfg = MysqlReplConfig {
        host: conn.host.unwrap_or_else(|| "127.0.0.1".to_owned()),
        port: conn.port.unwrap_or(3306),
        user: conn.user.unwrap_or_else(|| "root".to_owned()),
        password: conn.password,
        database: conn.database,
        server_id,
        binlog_file,
        binlog_pos,
        ssl_mode: conn.ssl_mode.unwrap_or_default(),
        ssl_root_cert: conn.ssl_root_cert,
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
