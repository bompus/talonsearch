use std::io;
use talonsearch_cdc_common::args::{Args, Program};
use talonsearch_pg_cdc::wire::{parse_pg_url, run_replication_stream, PgReplConfig};
use talonsearch_pg_cdc::CdcProcessor;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[global_allocator]
static GLOBAL: bun_malloc::Global = bun_malloc::Global;

const PROGRAM: Program = Program {
    name: "talonsearch-pg-cdc",
    parse_url: parse_pg_url,
    url_var: "DATABASE_URL",
    part_vars: ["PGHOST", "PGPORT", "PGUSER", "PGPASSWORD", "PGDATABASE", "PGSSLMODE"],
    root_cert_var: Some("PGSSLROOTCERT"),
    checkpoint: "lsn.checkpoint",
    help: "— PostgreSQL pgoutput logical-replication CDC streamer\n\n\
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
};

fn main() -> io::Result<()> {
    let mut slot = String::new();
    let mut publication = String::new();
    let mut create_slot = false;
    let mut failover_slot = false;
    let args = Args::read(&PROGRAM, |flag, flags| {
        match flag {
            "--slot" => slot = flags.value(),
            "--publication" => publication = flags.value(),
            "--create-slot" => create_slot = flags.is_on(),
            "--failover-slot" => failover_slot = flags.is_on(),
            _ => return false,
        }
        true
    })?;
    if slot.is_empty() || publication.is_empty() {
        PROGRAM.refuse("--slot and --publication are required");
    }
    let (tables, checkpoint) = args.open(&PROGRAM)?;
    let mut processor = CdcProcessor::new_multi(tables, Some(checkpoint))?;
    let conn = args.conn;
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
        backfill: args.backfill,
        compact_every: args.compact_every,
        threads: args.threads,
        max_commits: args.max_commits,
        print_ready: args.print_ready,
        reconnect_max_ms: args.reconnect_max_ms,
        max_reconnects: args.max_reconnects,
        expect_server: None,
        others: Vec::new(),
        address: String::new(),
        servers: None,
        leave_at: None,
    };
    run_replication_stream(&cfg, &mut processor, &mut || {})
}
