use std::io;
use talonsearch_cdc_common::args::{Args, Program};
use talonsearch_mysql_cdc::wire::{parse_mysql_url, run_replication_stream, MysqlReplConfig};
use talonsearch_mysql_cdc::MysqlCdcProcessor;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[global_allocator]
static GLOBAL: bun_malloc::Global = bun_malloc::Global;

const PROGRAM: Program = Program {
    name: "talonsearch-mysql-cdc",
    parse_url: parse_mysql_url,
    url_var: "MYSQL_URL",
    part_vars: [
        "MYSQL_HOST",
        "MYSQL_PORT",
        "MYSQL_USER",
        "MYSQL_PWD",
        "MYSQL_DATABASE",
        "MYSQL_SSLMODE",
    ],
    root_cert_var: None,
    checkpoint: "binlog.checkpoint",
    help: "— MySQL / MariaDB binlog v4 row-based CDC streamer\n\n\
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
};

fn main() -> io::Result<()> {
    let mut server_id: u32 = 947_201;
    let mut binlog_file = None;
    let mut binlog_pos = None;
    let args = Args::read(&PROGRAM, |flag, flags| {
        match flag {
            "--server-id" => server_id = flags.number(),
            "--binlog-file" => binlog_file = Some(flags.value()),
            "--binlog-pos" => binlog_pos = Some(flags.number()),
            _ => return false,
        }
        true
    })?;
    let (tables, checkpoint) = args.open(&PROGRAM)?;
    let mut processor = MysqlCdcProcessor::new_multi(tables, Some(checkpoint))?;
    let conn = args.conn;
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
        backfill: args.backfill,
        compact_every: args.compact_every,
        threads: args.threads,
        max_commits: args.max_commits,
        print_ready: args.print_ready,
        reconnect_max_ms: args.reconnect_max_ms,
        max_reconnects: args.max_reconnects,
        expect_server: None,
    };
    run_replication_stream(&cfg, &mut processor, &mut || {})
}
