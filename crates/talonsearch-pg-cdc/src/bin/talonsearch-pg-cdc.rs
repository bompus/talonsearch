use std::env;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::TalonEngine;
use talonsearch_pg_cdc::wire::{run_replication_stream, PgReplConfig, SslMode};
use talonsearch_pg_cdc::{CdcProcessor, TableMapping};

fn print_usage() {
    eprintln!(
        "talonsearch-pg-cdc \\\n  \
         --host 127.0.0.1 --port 5432 --user postgres [--password <pw>] --database <db> \\\n  \
         [--sslmode disable|prefer|require] \\\n  \
         --slot <slot_name> --publication <pub_name> [--create-slot] [--backfill] \\\n  \
         --index-dir <dir> --mapping <mapping.json> \\\n  \
         [--checkpoint <lsn.checkpoint>] [--max-commits <n>] [--print-ready]"
    );
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let mut host = "127.0.0.1".to_owned();
    let mut port = 5432u16;
    let mut user = "postgres".to_owned();
    let mut password: Option<String> = env::var("PGPASSWORD").ok();
    let mut database = "postgres".to_owned();
    let mut ssl_mode = SslMode::Prefer;
    let mut slot = String::new();
    let mut publication = String::new();
    let mut create_slot = false;
    let mut backfill = false;
    let mut index_dir: Option<PathBuf> = None;
    let mut mapping_path: Option<PathBuf> = None;
    let mut checkpoint_path: Option<PathBuf> = None;
    let mut max_commits: Option<u64> = None;
    let mut print_ready = false;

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
            "--host" => host = next_arg(&args, &mut i, "--host"),
            "--port" => {
                let v = next_arg(&args, &mut i, "--port");
                port = v.parse::<u16>().unwrap_or_else(|_| {
                    eprintln!("invalid --port: {v}");
                    std::process::exit(2);
                });
            }
            "--user" => user = next_arg(&args, &mut i, "--user"),
            "--password" => password = Some(next_arg(&args, &mut i, "--password")),
            "--database" => database = next_arg(&args, &mut i, "--database"),
            "--sslmode" => ssl_mode = SslMode::parse(&next_arg(&args, &mut i, "--sslmode"))?,
            "--slot" => slot = next_arg(&args, &mut i, "--slot"),
            "--publication" => publication = next_arg(&args, &mut i, "--publication"),
            "--create-slot" => create_slot = true,
            "--backfill" => backfill = true,
            "--index-dir" => {
                index_dir = Some(PathBuf::from(next_arg(&args, &mut i, "--index-dir")));
            }
            "--mapping" => {
                mapping_path = Some(PathBuf::from(next_arg(&args, &mut i, "--mapping")));
            }
            "--checkpoint" => {
                checkpoint_path = Some(PathBuf::from(next_arg(&args, &mut i, "--checkpoint")));
            }
            "--max-commits" => {
                let v = next_arg(&args, &mut i, "--max-commits");
                max_commits = Some(v.parse::<u64>().unwrap_or_else(|_| {
                    eprintln!("invalid --max-commits: {v}");
                    std::process::exit(2);
                }));
            }
            "--print-ready" => print_ready = true,
            "--help" | "-h" => {
                print_usage();
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other}");
                print_usage();
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let (Some(idx_dir), Some(map_path)) = (index_dir, mapping_path) else {
        eprintln!("--index-dir and --mapping are required");
        print_usage();
        std::process::exit(2);
    };
    if slot.is_empty() || publication.is_empty() {
        eprintln!("--slot and --publication are required");
        print_usage();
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

    let engine = if idx_dir.join("manifest.json").exists() {
        Arc::new(TalonEngine::open(&idx_dir)?)
    } else {
        Arc::new(TalonEngine::create_empty(&idx_dir, IndexSchema::default())?)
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
        create_slot,
        backfill,
        max_commits,
        print_ready,
    };

    run_replication_stream(&cfg, &mut processor)
}
