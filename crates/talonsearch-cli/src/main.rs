//! `talonsearch`: build, sync and serve indexes from one `talonsearch.json`.
//!
//! Results go to stdout as JSON. Progress and errors go to stderr.

#![forbid(unsafe_code)]

mod backup;
mod config;
mod csv;
mod db;
mod init;
mod site;
mod tables;

use crate::config::{fail, Config, IndexConfig, Mode, Source};
use crate::db::{Database, LiveIndex};
use rustc_hash::FxHashMap;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use talonsearch_cdc_common::SkippedRows;
use talonsearch_core::own_file::create_anew;
use talonsearch_core::{
    default_threads, now_unix_ms, DocInput, DocMapper, DocRef, FramePacker, IdsRequest, Mapped,
    ParsedSearchRequest, StoredDocs, SyncReport, TalonEngine, Upgrade, WriterHealthState,
};
use talonsearchd::{ManagedIndex, ServerOptions};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[global_allocator]
static GLOBAL: bun_malloc::Global = bun_malloc::Global;

const HELP: &str = "\
talonsearch: build, sync and serve search indexes from one talonsearch.json

USAGE:
  talonsearch <command> [options]

COMMANDS:
  init [table...]            Write a talonsearch.json, drafted from the database in --url or
                             $DATABASE_URL when there is one
  check [index...]           Check the config and show three rows from each source as they would
                             be indexed. Writes nothing
  import <index> <file>      Add documents from .jsonl, .json or .csv, plain or packed
                             with zstd (.jsonl.zst). '-' reads JSONL from stdin.
                             CSV has no types, so values to keep come back as text
  index-site <dir>           Index static HTML and Markdown files in a directory into a
                             TalonSearch index (--out) or JSON / NDJSON
  export <index> [file]      Write every document as a line of JSON to stdout or a new file, packed with
                             zstd if its name ends with .zst. `import` makes the same index from it.
                             Takes the folder of an index too, also one that an earlier version made
  bundle <index> <file>      Write a new single-file read-only binary bundle (.tsb) for
                             `talonsearch/browser` (`TalonBrowserIndex.openBundle`).
                             Create-only; takes the folder of an index too
  sync [index...]            Make indexes match their database source once
  serve                      Create the indexes, keep sources in sync, and serve HTTP
  search <index> <query>     Run one search and print the result
  ids <index> <query>        Print the IDs of all documents that a search matches, one on each line
  upgrade [index...]         Build indexes that an earlier version made again from their own texts, as
                             `serve` does when it starts. Takes the folder of an index too
  backup <dir> [index...]    Save the indexes to a directory, also while they are being served.
                             Files it has already are not copied again
  list-backups <dir> [index...]
                             List the backups in a directory
  restore <index> <dir>      Put the newest backup in place, after checking every file

OPTIONS:
  --config <file>            Config file (default: ./talonsearch.json)
  --url <url>                init: database to read tables from
  --force                    init: replace an existing config file
                             restore: replace an existing index
                             export: replace an existing file, by one that only you can read
  --out <path>               bundle: output bundle path (same as positional <file>; also -o)
                             index-site: new directory to write the built search index into
  --base-url <url>           index-site: URL prefix for every page (such as /docs)
  --exclude <path>           index-site: skip a path prefix or glob (repeatable)
  --language <lang>          index-site: stemming language (default: english)
  --sections                 index-site: split pages on h2/h3 headings into sections (default)
  --no-sections              index-site: emit one document per page without section splitting
  --ndjson <file>            index-site: write extracted documents as NDJSON to a new file ('-' for stdout)
  --json                     index-site: print extracted documents as a JSON array to stdout
  --keep <n>                 backup: of each index, delete those older than the newest n
  --at <time>                restore: the newest backup up to this time in UTC, such as 2026-12-22
                             or 2026-12-22T17:00
  --replace                  import: also delete documents the file does not contain
  --rebuild                  sync: build a new index and swap it in, for changed settings
  --allow-empty              sync, import --replace: accept a source with no rows
  --limit <n>                search: number of results (default 10)
                             ids: print no more than this
  --request <file>           search, ids: in place of <query> and --limit, a whole search as JSON from
                             a file ('-' reads stdin). It is what the server takes at
                             POST /indexes/<index>/search or /ids, with the same defaults
  --                         What follows is a name or a search, also when it starts with -
  -V, --version              Print the version
  -h, --help                 Print this help
";

/// Each command with an example, which `talonsearch <command> --help` adds to its part of `HELP`.
const EXAMPLES: &[(&str, &str)] = &[
    ("init", "talonsearch init"),
    ("check", "talonsearch check products"),
    ("import", "talonsearch import products products.jsonl"),
    ("index-site", "talonsearch index-site ./public --out ./site-index --base-url /docs"),
    ("export", "talonsearch export products products.jsonl.zst"),
    ("bundle", "talonsearch bundle products index.tsb"),
    ("sync", "talonsearch sync products"),
    ("serve", "talonsearch serve"),
    (
        "search",
        r#"echo '{"q":"mug","filter":{"status":"active"},"limit":5}' | talonsearch search products --request -"#,
    ),
    ("ids", "talonsearch ids products mug"),
    ("upgrade", "talonsearch upgrade"),
    ("backup", "talonsearch backup ./backups --keep 48"),
    ("list-backups", "talonsearch list-backups ./backups"),
    ("restore", "talonsearch restore products ./backups --force"),
];

/// The commands that use each option. The others refuse it.
const USED_BY: &[(&str, &[&str])] = &[
    ("--url", &["init"]),
    ("--force", &["init", "restore", "export"]),
    ("--out", &["bundle", "index-site"]),
    ("--base-url", &["index-site"]),
    ("--exclude", &["index-site"]),
    ("--language", &["index-site"]),
    ("--sections", &["index-site"]),
    ("--no-sections", &["index-site"]),
    ("--ndjson", &["index-site"]),
    ("--json", &["index-site"]),
    ("--keep", &["backup"]),
    ("--at", &["restore"]),
    ("--replace", &["import"]),
    ("--rebuild", &["sync"]),
    ("--allow-empty", &["sync", "import"]),
    ("--limit", &["search", "ids"]),
    ("--request", &["search", "ids"]),
];

/// The lines of `HELP` for one command: all but those of other commands, and of options that name
/// only other commands in front of a colon.
fn help_for(command: &str) -> Option<String> {
    const INDENT: &str = "                             ";
    let (_, example) = EXAMPLES.iter().find(|(name, _)| *name == command)?;
    let is_command = |word: &str| EXAMPLES.iter().any(|(name, _)| *name == word);

    let mut out = String::new();
    let (mut left, mut keep) = (INDENT, true);
    for line in HELP.lines() {
        let mut text = line;
        if let Some(more) = line.strip_prefix(INDENT) {
            text = more;
        } else {
            let first = line.trim_start().split(' ').next().unwrap_or("");
            keep = !is_command(first) || first == command;
            left = "";
            if let Some((name, about)) = line.split_at_checked(INDENT.len()) {
                if name.starts_with("  ") && name.ends_with("  ") {
                    (left, text) = (name, about);
                }
            }
        }
        // Such as `sync, import --replace: `.
        if let Some((names, _)) = text.split_once(": ") {
            let mut names = names.split(", ").map(|n| n.split(' ').next().unwrap_or(""));
            if names.clone().all(is_command) {
                keep = names.any(|n| n == command);
            }
        }
        if keep {
            out.extend([left, text, "\n"]);
            left = INDENT;
        }
    }
    out.extend(["\nEXAMPLE:\n  ", example, "\n"]);
    Some(out)
}

#[derive(Default)]
struct Args {
    words: Vec<String>,
    config: Option<PathBuf>,
    url: Option<String>,
    base_url: Option<String>,
    exclude: Vec<String>,
    language: Option<String>,
    ndjson: Option<String>,
    limit: Option<usize>,
    request: Option<String>,
    keep: Option<usize>,
    at: Option<String>,
    out: Option<String>,
    force: bool,
    replace: bool,
    rebuild: bool,
    allow_empty: bool,
    sections: bool,
    no_sections: bool,
    json: bool,
}

fn parse_args() -> io::Result<Args> {
    let mut out = Args::default();
    let mut it = std::env::args().skip(1);
    let mut given = Vec::new();
    while let Some(raw) = it.next() {
        if raw == "--" {
            // What follows are words, such as the name of the index `-old`.
            out.words.extend(it);
            break;
        }
        if !raw.starts_with('-') || raw == "-" {
            out.words.push(raw);
            continue;
        }
        let (flag, inline) = match raw.split_once('=') {
            Some((f, v)) => (f.to_owned(), Some(v.to_owned())),
            None => (raw, None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| it.next())
                .ok_or_else(|| fail(format!("{flag} needs a value")))
        };
        match flag.as_str() {
            "--config" => out.config = Some(PathBuf::from(value()?)),
            "--url" => out.url = Some(value()?),
            "--base-url" => out.base_url = Some(value()?),
            "--exclude" => out.exclude.push(value()?),
            "--language" => out.language = Some(value()?),
            "--ndjson" => out.ndjson = Some(value()?),
            "--limit" => {
                let raw = value()?;
                out.limit = Some(raw.parse().map_err(|_| {
                    fail(format!("--limit needs a whole number at least 0, got {raw:?}"))
                })?);
            }
            "--request" => out.request = Some(value()?),
            "--keep" => {
                let raw = value()?;
                out.keep = Some(raw.parse().ok().filter(|n| *n > 0).ok_or_else(|| {
                    fail(format!("--keep needs a whole number above 0, got {raw:?}"))
                })?);
            }
            "--at" => out.at = Some(value()?),
            "--out" | "-o" => {
                out.out = Some(value()?);
                given.push("--out".to_owned());
                continue;
            }
            // Or `--force=false` would mean `--force`.
            "--force" | "--replace" | "--rebuild" | "--allow-empty" | "--sections"
            | "--no-sections" | "--json"
                if inline.is_some() =>
            {
                return Err(fail(format!("{flag} takes no value; leave it out to turn it off")));
            }
            "--force" => out.force = true,
            "--replace" => out.replace = true,
            "--rebuild" => out.rebuild = true,
            "--allow-empty" => out.allow_empty = true,
            "--sections" => out.sections = true,
            "--no-sections" => out.no_sections = true,
            "--json" => out.json = true,
            "--version" | "-V" => out.words.insert(0, "version".to_owned()),
            "--help" | "-h" => out.words.insert(0, "help".to_owned()),
            other => return Err(fail(format!("unknown option {other}; see `talonsearch --help`"))),
        }
        given.push(flag);
    }
    let Some(command) = out.words.first() else {
        if let Some((option, commands)) = USED_BY.iter().find(|(o, _)| given.iter().any(|g| g == o))
        {
            return Err(fail(format!(
                "{option} needs a command: `talonsearch {}`",
                commands.join("` or `talonsearch ")
            )));
        }
        return Ok(out);
    };
    let command = command.as_str();
    if EXAMPLES.iter().any(|(name, _)| *name == command) {
        for (option, commands) in USED_BY {
            if given.iter().any(|g| g == option) && !commands.contains(&command) {
                return Err(fail(format!(
                    "`talonsearch {command}` does not take {option}, which only works with `talonsearch {}`",
                    commands.join("` and `talonsearch ")
                )));
            }
        }
    }
    if command == "import" && out.allow_empty && !out.replace {
        return Err(fail("`talonsearch import` takes --allow-empty only together with --replace"));
    }
    if command == "index-site" && out.sections && out.no_sections {
        return Err(fail("`talonsearch index-site` takes --sections or --no-sections, not both"));
    }
    if command == "serve" && out.words.len() > 1 {
        return Err(fail(
            "`talonsearch serve` takes no names; it serves every index in the config",
        ));
    }
    Ok(out)
}

/// The answer of `export`. A `json!` of the settings would lose the order of their `fields`.
#[derive(Serialize)]
struct Exported<'a, F> {
    documents: u64,
    file: F,
    settings: &'a talonsearch_core::IndexSchema,
}

/// The answer of `bundle`.
#[derive(Serialize)]
struct Bundled<'a> {
    documents: usize,
    bytes: u64,
    file: &'a str,
}

fn print_json(v: &impl Serialize) {
    let mut out = io::stdout().lock();
    let _ = serde_json::to_writer_pretty(&mut out, v);
    let _ = writeln!(out);
}

fn main() -> ExitCode {
    let run = || {
        let args = parse_args()?;
        let path = args.config.clone().unwrap_or_else(|| PathBuf::from("talonsearch.json"));
        let rest = args.words.get(1..).unwrap_or(&[]);
        match args.words.first().map(String::as_str) {
            None | Some("help") => {
                let part = rest.first().and_then(|command| help_for(command));
                print!("{}", part.as_deref().unwrap_or(HELP));
                Ok(())
            }
            Some("version") => {
                println!(
                    "talonsearch {} ({})",
                    talonsearch_core::VERSION,
                    talonsearch_core::GIT_SHA
                );
                Ok(())
            }
            Some("init") => cmd_init(&args, &path, rest),
            Some("check") => cmd_check(&Config::load(&path)?, rest),
            Some("import") => cmd_import(&args, &Config::load(&path)?, rest),
            Some("index-site") => cmd_index_site(&args, rest),
            Some("export") => cmd_export(&args, &path, rest),
            Some("bundle") => cmd_bundle(&args, &path, rest),
            Some("sync") => cmd_sync(&args, &Config::load(&path)?, rest),
            Some("serve") => cmd_serve(&Config::load(&path)?),
            Some("search") => cmd_search(&args, &Config::load(&path)?, rest),
            Some("ids") => cmd_ids(&args, &Config::load(&path)?, rest),
            Some("upgrade") => cmd_upgrade(&args, &path, rest),
            Some("backup") => cmd_backup(&args, &Config::load(&path)?, rest),
            Some("list-backups") => cmd_list_backups(rest),
            Some("restore") => cmd_restore(&args, &Config::load(&path)?, rest),
            Some(other) => {
                Err(fail(format!("unknown command `{other}`; see `talonsearch --help`")))
            }
        }
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            talonsearch_core::log!("talonsearch: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_init(args: &Args, path: &Path, tables: &[String]) -> io::Result<()> {
    if fs::symlink_metadata(path).is_ok() && !args.force {
        return Err(fail(format!("{} already exists; use --force to replace it", path.display())));
    }
    let url = args.url.clone().or_else(|| std::env::var("DATABASE_URL").ok());
    let db = url.filter(|u| !u.is_empty()).map(|u| Database::connect_info(&u)).transpose()?;
    if db.is_none() && !tables.is_empty() {
        return Err(fail("naming tables needs --url or $DATABASE_URL"));
    }
    let draft = init::draft(db.as_ref(), tables)?;
    let mut text = serde_json::to_string_pretty(&draft).map_err(io::Error::other)?;
    text.push('\n');
    create_anew(path)?.write_all(text.as_bytes())?;
    let names: Vec<&String> = draft.indexes.keys().collect();
    print_json(&json!({"config": path.display().to_string(), "indexes": names}));
    talonsearch_core::log!("Next: edit {}, then run `talonsearch check`", path.display());
    Ok(())
}

/// The named indexes, or every index with a source when none is named.
fn selected<'a>(cfg: &'a Config, names: &[String]) -> io::Result<Vec<&'a IndexConfig>> {
    if names.is_empty() {
        return Ok(cfg.indexes.iter().filter(|i| i.source.is_some()).collect());
    }
    names.iter().map(|n| cfg.index(n)).collect()
}

fn at(idx: &IndexConfig, e: &io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("index `{}`: {e}", idx.name))
}

fn cmd_check(cfg: &Config, names: &[String]) -> io::Result<()> {
    let list: Vec<&IndexConfig> =
        if names.is_empty() { cfg.indexes.iter().collect() } else { selected(cfg, names)? };
    let mut out = Vec::with_capacity(list.len());
    let mut failed = 0usize;
    let mut needs: BTreeMap<&str, Vec<(String, String)>> = BTreeMap::new();
    for idx in list {
        let mapper = Arc::new(DocMapper::new(&idx.schema));
        let Some(src) = &idx.source else {
            out.push(json!({"index": idx.name, "source": null, "fields": mapper.known_fields()}));
            continue;
        };
        let mut mode = src.mode()?;
        let mut sample: Vec<DocInput> = Vec::new();
        let began = Instant::now();
        let read = src.resolved_url().and_then(|u| Database::connect_info(&u)).and_then(|db| {
            db.read_docs(src, &mapper, Some(3), |d| {
                if sample.len() < 3 {
                    sample.push(d);
                }
                Ok(())
            })?;
            let took = began.elapsed();
            mode = db.with_timer(src)?.mode()?;
            if mode != Mode::Live {
                return Ok(Value::Null);
            }
            // Others that follow with the same publication need the same of it.
            let mut beside = Vec::new();
            for other in cfg.indexes.iter().filter(|other| other.name != idx.name) {
                let Some(of) = &other.source else { continue };
                let place = of.resolved_url().and_then(|u| Database::connect_info(&u));
                if place.is_ok_and(|p| p.identity() == db.identity())
                    && db.publication(of) == db.publication(src)
                {
                    if !needs.contains_key(other.name.as_str()) {
                        needs.insert(&other.name, db.needs(of)?);
                    }
                    beside.extend(needs[other.name.as_str()].iter().cloned());
                }
            }
            let mut published = db.publishes(db.publication(src), &db.needs(src)?, &beside)?;
            if published.leaves_out {
                published.problems.push("changes may be missing already, so run `talonsearch sync` after that and before `talonsearch serve`".to_owned());
            }
            if src.follow.is_none() {
                db.check_live_table(src, &mapper, &published)?;
                let hints = db.can_miss(src, &mapper, db.publication(src))?;
                return Ok(match &hints[..] {
                    [] => Value::Null,
                    _ => json!({ "problems": [], "hints": hints }),
                });
            }
            let some: Vec<DocRef> =
                sample.iter().map(|d| DocRef { id: d.id, key: d.key.clone() }).collect();
            db.check_follow(src, &mapper, &some, took, &published)
        });
        let mode = match mode {
            Mode::Live => "live".to_owned(),
            Mode::Poll(d) => format!("every {}s", d.as_secs()),
        };
        let mut entry = json!({"index": idx.name, "source": src.describe(), "mode": mode});
        if src.allow_writes {
            entry["allow_writes"] = json!(true);
        }
        match read {
            Ok(follow) => {
                if follow != Value::Null {
                    failed += usize::from(follow["problems"] != json!([]));
                    entry["follow"] = follow;
                }
                // Engine field names show where each column goes; `returned` is what a search gives.
                entry["indexed"] = serde_json::to_value(&sample).map_err(io::Error::other)?;
                let docs: Vec<Mapped<DocInput>> = sample
                    .into_iter()
                    .map(|inner| Mapped { mapper: Arc::clone(&mapper), inner })
                    .collect();
                entry["returned"] = serde_json::to_value(&docs).map_err(io::Error::other)?;
            }
            Err(e) => {
                failed += 1;
                entry["error"] = json!(e.to_string());
            }
        }
        out.push(entry);
    }
    print_json(&json!({"ok": failed == 0, "indexes": out}));
    if failed > 0 {
        return Err(fail(format!(
            "{failed} source(s) cannot be read or followed; see `error` and `problems` above"
        )));
    }
    Ok(())
}

fn report_json(idx: &IndexConfig, r: SyncReport) -> Value {
    json!({"index": idx.name, "written": r.written, "unchanged": r.unchanged, "deleted": r.deleted})
}

const IMPORT_RECORD_BYTES: usize = 1 << 30;
const IMPORT_BATCH_DOCS: usize = 50_000;
const JSON_IMPORT_PART_BYTES: usize = 32 * 1024 * 1024;

/// Appends one physical line. A record of `limit` bytes and its CRLF leave one byte, so that one that goes on is refused.
fn import_line(
    src: &mut impl BufRead,
    raw: &mut Vec<u8>,
    line: usize,
    limit: usize,
) -> io::Result<usize> {
    let read = src.take((limit + 3 - raw.len()) as u64).read_until(b'\n', raw)?;
    let content = raw.strip_suffix(b"\r\n").or_else(|| raw.strip_suffix(b"\n")).unwrap_or(raw);
    if content.len() > limit {
        return Err(fail(format!("line {line}: record exceeds {limit} bytes")));
    }
    Ok(read)
}

struct BatchFlusher<'a, F> {
    max_batch: usize,
    pending: Vec<DocInput>,
    on_batch: &'a mut F,
}

impl<'a, F: FnMut(Vec<DocInput>) -> io::Result<()>> BatchFlusher<'a, F> {
    fn new(max_batch: usize, on_batch: &'a mut F) -> Self {
        Self { max_batch: max_batch.max(1), pending: Vec::new(), on_batch }
    }

    fn push(&mut self, batch: Vec<DocInput>, is_last: bool) -> io::Result<()> {
        if batch.is_empty() {
            return if is_last { self.finish() } else { Ok(()) };
        }
        if self.pending.is_empty() && batch.len() <= self.max_batch {
            return (self.on_batch)(batch);
        }
        if self.pending.len() + batch.len() < self.max_batch {
            // Never hold an ordinary chunk across iterations; only carry tails of oversized chunks.
            self.pending.extend(batch);
            return self.finish();
        }
        let mut iter = std::mem::take(&mut self.pending).into_iter().chain(batch);
        loop {
            let chunk: Vec<DocInput> = iter.by_ref().take(self.max_batch).collect();
            let len = chunk.len();
            if len == self.max_batch || is_last {
                if len > 0 {
                    (self.on_batch)(chunk)?;
                }
                if len < self.max_batch {
                    break;
                }
            } else {
                self.pending = chunk;
                break;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            (self.on_batch)(std::mem::take(&mut self.pending))?;
        }
        Ok(())
    }
}

fn next_json_chunk(
    src: &mut dyn Read,
    raw: &mut Vec<u8>,
    part: usize,
    target: &mut usize,
) -> io::Result<usize> {
    let lookahead = part.min(1024 * 1024);
    loop {
        let want = (*target).saturating_add(lookahead).saturating_sub(raw.len());
        let got = src.take(want as u64).read_to_end(raw)?;
        if got < want {
            return Ok(raw.len());
        }
        if let Some(at) = talonsearch_core::json_array_cut(raw, part) {
            raw[at] = b']';
            return Ok(at + 1);
        }
        // One large document can exceed the target.
        *target = target.saturating_mul(2);
    }
}

fn advance_json_raw(raw: &mut Vec<u8>, end: usize, part: usize) -> usize {
    let cap_target = part.saturating_add(part.min(1024 * 1024));
    raw.drain(..end - 1);
    raw[0] = b'[';
    if raw.capacity() > cap_target.saturating_mul(2) && raw.len() <= part {
        raw.shrink_to(cap_target);
    }
    part.max(raw.len())
}

fn json_parse_error(
    path: &Path,
    mapper: &DocMapper,
    file: &mut fs::File,
    raw: &mut Vec<u8>,
    replay_whole: bool,
    mut error: String,
) -> io::Result<io::Error> {
    // Restore document and column numbers on the same file. Never replay a pipe.
    if replay_whole && file.metadata()?.is_file() && file.rewind().is_ok() {
        raw.clear();
        talonsearch_core::unpacked_file(path, file)?.read_to_end(raw)?;
        if let Err(whole) = mapper.parse_docs(raw) {
            error = whole;
        }
    }
    Ok(fail(format!("{}: {error}", path.display())))
}

static NEXT_SPOOL: AtomicU64 = AtomicU64::new(0);

/// Private temporary file storing validated JSON array chunks so the streaming pass reads from
/// an immutable snapshot rather than re-reading an external file or pipe.
struct SpoolFile {
    file: Option<fs::File>,
    #[cfg(not(unix))]
    path: Option<PathBuf>,
}

impl SpoolFile {
    fn create() -> io::Result<Self> {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        loop {
            let n = NEXT_SPOOL.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".talonsearch-import-{pid}-{n}.tmp"));
            match backup::private().read(true).create_new(true).open(&path) {
                Ok(file) => {
                    #[cfg(unix)]
                    let _ = fs::remove_file(&path);
                    return Ok(Self {
                        file: Some(file),
                        #[cfg(not(unix))]
                        path: Some(path),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        let file = self.file.as_mut().ok_or_else(|| io::Error::other("spool closed"))?;
        file.write_all(&(bytes.len() as u64).to_le_bytes())?;
        file.write_all(bytes)
    }

    fn rewind(&mut self) -> io::Result<()> {
        let file = self.file.as_mut().ok_or_else(|| io::Error::other("spool closed"))?;
        file.flush()?;
        file.rewind()
    }

    fn read_chunk(&mut self, buf: &mut Vec<u8>, cap_target: usize) -> io::Result<()> {
        let file = self.file.as_mut().ok_or_else(|| io::Error::other("spool closed"))?;
        let mut header = [0u8; 8];
        file.read_exact(&mut header)?;
        let len = usize::try_from(u64::from_le_bytes(header)).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "chunk exceeds address space")
        })?;
        buf.clear();
        if buf.capacity() > cap_target.saturating_mul(2) && len <= cap_target {
            buf.shrink_to(cap_target);
        }
        buf.resize(len, 0);
        file.read_exact(buf)
    }
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        self.file.take();
        #[cfg(not(unix))]
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Tracks the last occurrence index of each document ID across a multi-chunk JSON array so
/// `--replace` preserves whole-array last-copy semantics and report totals across chunk splits.
enum LastSeen {
    Numeric(FxHashMap<u64, usize>),
    Text(FxHashMap<String, usize>),
}

impl LastSeen {
    fn new(string_ids: bool) -> Self {
        if string_ids {
            Self::Text(FxHashMap::default())
        } else {
            Self::Numeric(FxHashMap::default())
        }
    }

    fn record(&mut self, docs: Vec<DocInput>, next_idx: &mut usize) {
        match self {
            Self::Numeric(map) => {
                for doc in docs {
                    map.insert(doc.id, *next_idx);
                    *next_idx += 1;
                }
            }
            Self::Text(map) => {
                for doc in docs {
                    map.insert(doc.key, *next_idx);
                    *next_idx += 1;
                }
            }
        }
    }

    fn retain_last(&self, docs: Vec<DocInput>, next_idx: &mut usize) -> Vec<DocInput> {
        let mut out = Vec::with_capacity(docs.len());
        match self {
            Self::Numeric(map) => {
                for doc in docs {
                    let idx = *next_idx;
                    *next_idx += 1;
                    if map.get(&doc.id) == Some(&idx) {
                        out.push(doc);
                    }
                }
            }
            Self::Text(map) => {
                for doc in docs {
                    let idx = *next_idx;
                    *next_idx += 1;
                    if map.get(&doc.key) == Some(&idx) {
                        out.push(doc);
                    }
                }
            }
        }
        out
    }
}

fn dedup_last_single(docs: Vec<DocInput>, string_ids: bool) -> Vec<DocInput> {
    let mut last = LastSeen::new(string_ids);
    match &mut last {
        LastSeen::Numeric(map) => {
            for (i, doc) in docs.iter().enumerate() {
                map.insert(doc.id, i);
            }
        }
        LastSeen::Text(map) => {
            for (i, doc) in docs.iter().enumerate() {
                map.insert(doc.key.clone(), i);
            }
        }
    }
    let mut idx = 0;
    last.retain_last(docs, &mut idx)
}

/// Streams a JSON file's documents into `on_batch` in bounded chunks. Multi-chunk inputs are
/// validated and spooled to a private temporary snapshot before emitting the first batch so late
/// errors, malformed pipes, or concurrent source mutations never leave partial writes in the index.
fn json_docs(
    path: &Path,
    mapper: &DocMapper,
    part: usize,
    dedup_last: bool,
    on_batch: &mut impl FnMut(Vec<DocInput>) -> io::Result<()>,
) -> io::Result<()> {
    json_docs_with_limits(path, mapper, part, IMPORT_BATCH_DOCS, dedup_last, on_batch)
}

fn json_docs_with_limits(
    path: &Path,
    mapper: &DocMapper,
    part: usize,
    max_batch: usize,
    dedup_last: bool,
    on_batch: &mut impl FnMut(Vec<DocInput>) -> io::Result<()>,
) -> io::Result<()> {
    let part = part.max(1);
    let cap_target = part.saturating_add(part.min(1024 * 1024));
    let open_error = |e| fail(format!("cannot read {}: {e}", path.display()));
    let mut file = fs::File::open(path).map_err(open_error)?;
    let meta = file.metadata().map_err(open_error)?;
    let is_regular = meta.is_file();
    let file_len = meta.len();
    let file_modified = meta.modified().ok();

    let mut src = talonsearch_core::unpacked_file(path, &mut file).map_err(open_error)?;
    let mut raw = Vec::new();
    let mut target = part;
    let end = next_json_chunk(&mut *src, &mut raw, part, &mut target)?;
    let first = match mapper.parse_docs(&raw[..end]) {
        Ok(batch) => batch,
        Err(error) => {
            drop(src);
            let has_more = end < raw.len();
            return Err(json_parse_error(path, mapper, &mut file, &mut raw, has_more, error)?);
        }
    };
    let mut flusher = BatchFlusher::new(max_batch, on_batch);
    if end == raw.len() {
        drop(src);
        drop(raw);
        let first = if dedup_last && first.len() > max_batch {
            dedup_last_single(first, mapper.has_string_ids())
        } else {
            first
        };
        return flusher.push(first, true);
    }

    // Validate all chunks and spool the validated JSON slices to a private temporary snapshot
    // before calling `on_batch`, so failures or source rewrites never corrupt the index.
    let mut spool = SpoolFile::create()?;
    let mut last_seen = dedup_last.then(|| LastSeen::new(mapper.has_string_ids()));
    let mut seen_idx = 0usize;
    spool.write_chunk(&raw[..end])?;
    if let Some(last) = last_seen.as_mut() {
        last.record(first, &mut seen_idx);
    } else {
        drop(first);
    }
    let mut chunk_count = 1usize;
    let mut chunk_end = end;
    loop {
        target = advance_json_raw(&mut raw, chunk_end, part);
        chunk_end = next_json_chunk(&mut *src, &mut raw, part, &mut target)?;
        match mapper.parse_docs(&raw[..chunk_end]) {
            Ok(batch) => {
                spool.write_chunk(&raw[..chunk_end])?;
                if let Some(last) = last_seen.as_mut() {
                    last.record(batch, &mut seen_idx);
                }
                chunk_count += 1;
            }
            Err(error) => {
                drop(spool);
                drop(src);
                return Err(json_parse_error(path, mapper, &mut file, &mut raw, true, error)?);
            }
        }
        if chunk_end == raw.len() {
            break;
        }
    }
    drop(src);
    if is_regular {
        let cur = file.metadata().map_err(open_error)?;
        if cur.len() != file_len || cur.modified().ok() != file_modified {
            return Err(fail(format!("{}: input changed while reading the list", path.display())));
        }
    }
    drop(file);
    spool.rewind()?;

    let mut emit_idx = 0usize;
    for chunk_i in 0..chunk_count {
        spool.read_chunk(&mut raw, cap_target)?;
        let batch = mapper
            .parse_docs(&raw)
            .map_err(|error| fail(format!("{}: {error}", path.display())))?;
        let batch = match last_seen.as_ref() {
            Some(last) => last.retain_last(batch, &mut emit_idx),
            None => batch,
        };
        let is_last = chunk_i + 1 == chunk_count;
        if is_last {
            drop(raw);
            drop(spool);
            drop(last_seen);
            flusher.push(batch, true)?;
            return Ok(());
        }
        flusher.push(batch, false)?;
    }
    Ok(())
}

/// Feeds a file's documents to `on_batch` in batches.
fn read_file(
    file: &str,
    mapper: &DocMapper,
    json_part: usize,
    dedup_json_ids: bool,
    mut on_batch: impl FnMut(Vec<DocInput>) -> io::Result<()>,
) -> io::Result<()> {
    let name = file.to_ascii_lowercase();
    let ext = Path::new(name.strip_suffix(".zst").unwrap_or(&name)).extension();
    let ext = ext.and_then(|e| e.to_str()).unwrap_or("");
    let open = || {
        if file == "-" {
            return talonsearch_core::unpacked(io::stdin());
        }
        talonsearch_core::open_unpacked(Path::new(file))
    };
    let open = || open().map_err(|e| fail(format!("cannot read {file}: {e}")));
    let mut batch: Vec<DocInput> = Vec::new();
    match ext {
        "csv" => {
            let mut rows = csv::Reader::new(BufReader::new(open()?));
            let header = rows.next_row()?.ok_or_else(|| fail(format!("{file} is empty")))?;
            while let Some(row) = rows.next_row()? {
                let line = rows.line();
                if row.len() != header.len() {
                    return Err(fail(format!(
                        "{file} line {line}: {} values for {} columns",
                        row.len(),
                        header.len()
                    )));
                }
                let doc = mapper
                    .read_owned_text_row(
                        header.iter().map(String::as_str),
                        row.into_iter().map(|v| (!v.is_empty()).then_some(v)),
                    )
                    .map_err(|e| fail(format!("{file} line {line}: {e}")))?;
                batch.push(doc);
                if batch.len() >= IMPORT_BATCH_DOCS {
                    on_batch(std::mem::take(&mut batch))?;
                }
            }
        }
        "json" => {
            return json_docs(Path::new(file), mapper, json_part, dedup_json_ids, &mut on_batch);
        }
        "jsonl" | "ndjson" | "" => {
            let mut src = BufReader::new(open()?);
            let mut raw = Vec::new();
            for number in 1.. {
                raw.clear();
                if import_line(&mut src, &mut raw, number, IMPORT_RECORD_BYTES)? == 0 {
                    break;
                }
                let line = std::str::from_utf8(&raw)
                    .map_err(|e| fail(format!("{file} line {number}: {e}")))?;
                if line.trim().is_empty() {
                    continue;
                }
                let docs = mapper
                    .parse_docs(line.as_bytes())
                    .map_err(|e| fail(format!("{file} line {number}: {e}")))?;
                batch.extend(docs);
                if batch.len() >= IMPORT_BATCH_DOCS {
                    on_batch(std::mem::take(&mut batch))?;
                }
            }
        }
        other => {
            return Err(fail(format!("cannot import .{other} files; use .jsonl, .json or .csv")))
        }
    }
    if !batch.is_empty() {
        on_batch(batch)?;
    }
    Ok(())
}

fn cmd_index_site(args: &Args, words: &[String]) -> io::Result<()> {
    let [site_dir] = words else {
        return Err(fail(
            "usage: talonsearch index-site <site-dir> --out <index-dir> [--base-url <url>] [--exclude <path>...] [--language <lang>] [--sections | --no-sections] [--ndjson <file> | --json]",
        ));
    };
    if args.out.is_none() && args.ndjson.is_none() && !args.json {
        return Err(fail(
            "`talonsearch index-site` needs --out <index-dir>, --ndjson <file>, or --json",
        ));
    }
    if args.json && (args.out.is_some() || args.ndjson.is_some()) {
        return Err(fail(
            "`talonsearch index-site` does not combine --json with --out or --ndjson",
        ));
    }
    let language = match args.language.as_deref() {
        Some(raw) => site::parse_language(raw)?,
        None => talonsearch_core::StemmerMode::English,
    };
    let opts = site::SiteOptions {
        site_dir: PathBuf::from(site_dir),
        out_dir: args.out.as_deref().map(PathBuf::from),
        base_url: args.base_url.clone(),
        exclude: args.exclude.clone(),
        language,
        sections: !args.no_sections,
        ndjson: args.ndjson.clone(),
        json: args.json,
    };
    if let Some(summary) = site::run(&opts)? {
        print_json(&summary);
    }
    Ok(())
}

fn import_replace(
    eng: &TalonEngine,
    file: &str,
    allow_empty: bool,
    json_part: usize,
) -> io::Result<SyncReport> {
    let id = eng.sync_begin(talonsearch_core::FilterSpec::default())?;
    let res = read_file(file, eng.mapper(), json_part, true, |b| eng.sync_put(&id, b).map(|_| ()))
        .and_then(|()| eng.sync_commit(&id, allow_empty));
    res.inspect_err(|_| {
        let _ = eng.sync_abort(&id);
    })
}

fn import_upsert(eng: &TalonEngine, file: &str, json_part: usize) -> io::Result<usize> {
    let mut n = 0usize;
    read_file(file, eng.mapper(), json_part, false, |b| {
        n += eng.upsert(b)?;
        Ok(())
    })?;
    eng.sync_wal()?;
    Ok(n)
}

fn cmd_import(args: &Args, cfg: &Config, words: &[String]) -> io::Result<()> {
    let [name, file] = words else {
        return Err(fail("usage: talonsearch import <index> <file>"));
    };
    let idx = cfg.index(name)?;
    let eng = cfg.open(idx)?;
    if args.replace {
        let r = import_replace(&eng, file, args.allow_empty, JSON_IMPORT_PART_BYTES)?;
        print_json(&report_json(idx, r));
        return Ok(());
    }
    let n = import_upsert(&eng, file, JSON_IMPORT_PART_BYTES)?;
    print_json(&json!({"index": idx.name, "written": n}));
    Ok(())
}

fn is_explicit_dir_arg(name: &str) -> bool {
    name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || Path::new(name).is_absolute()
}

/// The folder of the index that `name` stands for: one in the config, or else a folder itself.
/// When resolved from config, also returns the loaded `Config` and matched index name so callers
/// can check the built index against the current configured schema.
fn index_dir_with_config_in(
    args: &Args,
    config: &Path,
    name: &str,
    base: &Path,
) -> io::Result<(PathBuf, Option<(Config, String)>)> {
    let folder = if Path::new(name).is_absolute() || base == Path::new(".") {
        PathBuf::from(name)
    } else {
        base.join(name)
    };
    let is_folder = folder.join("manifest.json").exists();
    let explicit_dir = is_explicit_dir_arg(name);
    if is_folder && args.config.is_none() && (explicit_dir || fs::symlink_metadata(config).is_err())
    {
        return Ok((folder, None));
    }
    let cfg = match Config::load(config) {
        Err(_) if is_folder && args.config.is_none() && explicit_dir => return Ok((folder, None)),
        cfg => cfg?,
    };
    let idx = match cfg.index(name) {
        Ok(idx) => idx,
        Err(_) if is_folder => {
            let folder_canon = match fs::canonicalize(&folder) {
                Ok(p) => p,
                Err(e) => {
                    if cfg.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(name)) {
                        return Err(e);
                    }
                    return Ok((folder, None));
                }
            };
            let mut matched: Vec<&IndexConfig> = Vec::new();
            for i in &cfg.indexes {
                let configured_dir = cfg.dir_of(i);
                match fs::canonicalize(&configured_dir) {
                    Ok(p) if p == folder_canon => matched.push(i),
                    Err(e)
                        if i.name.eq_ignore_ascii_case(name)
                            && e.kind() != io::ErrorKind::NotFound =>
                    {
                        return Err(e);
                    }
                    Ok(_) | Err(_) => {}
                }
            }
            match matched.as_slice() {
                [] => return Ok((folder, None)),
                [only] => *only,
                _ => {
                    return Err(fail(format!(
                        "index `{name}` matches more than one index in the config"
                    )));
                }
            }
        }
        Err(e) => return Err(e),
    };
    let matched_name = idx.name.clone();
    let dir = cfg.built(idx).map_err(|e| at(idx, &e))?.ok_or_else(|| {
        fail(format!("index `{matched_name}` has not been built, so it has no documents"))
    })?;
    Ok((dir, Some((cfg, matched_name))))
}

fn index_dir_with_config(
    args: &Args,
    config: &Path,
    name: &str,
) -> io::Result<(PathBuf, Option<(Config, String)>)> {
    index_dir_with_config_in(args, config, name, Path::new("."))
}

/// The folder of the index that `name` stands for: one in the config, or else a folder itself.
fn index_dir(args: &Args, config: &Path, name: &str) -> io::Result<PathBuf> {
    index_dir_with_config(args, config, name).map(|(dir, _)| dir)
}

fn cmd_export(args: &Args, config: &Path, words: &[String]) -> io::Result<()> {
    let (name, file) = match words {
        [name] => (name, "-"),
        [name, file] => (name, file.as_str()),
        _ => return Err(fail("usage: talonsearch export <index> [file]")),
    };
    let to = Path::new(file);
    let exists = || fail(format!("{file} already exists; use --force to replace it"));
    if file != "-" && to.exists() {
        if !to.is_file() {
            return Err(fail(format!("{file} is not a file")));
        }
        if !args.force {
            return Err(exists());
        }
    }
    let docs = StoredDocs::open(&index_dir(args, config, name)?)?;
    let mut lost = 0;
    // Nothing is lost by these, so they do not make the export fail.
    for problem in docs.damaged_lists().iter().chain(docs.problems()) {
        talonsearch_core::log!("talonsearch: {problem}");
    }
    let mut write = |out: &mut dyn Write| {
        docs.write_jsonl(out, |e| {
            lost += 1;
            talonsearch_core::log!("talonsearch: {e}");
        })
    };
    let written = if file == "-" {
        let mut out = io::stdout().lock();
        let written = write(&mut out)?;
        out.flush()?;
        talonsearch_core::log!("talonsearch: {written} documents");
        written
    } else {
        let cannot = |e: io::Error| io::Error::new(e.kind(), format!("cannot write {file}: {e}"));
        // The file that a link names, and not the link.
        let to = if to.exists() { fs::canonicalize(to).map_err(cannot)? } else { to.to_owned() };
        // Under another name until it is whole and on the disk, since the index may be deleted next.
        let (part, mut out) = create_beside(&to).map_err(cannot)?;
        let written = if to.extension().is_some_and(|e| e.eq_ignore_ascii_case("zst")) {
            packed(&mut out, &mut write)
        } else {
            write(&mut out)
        };
        let written = written.and_then(|n| out.sync_all().map(|()| n)).map_err(cannot);
        let placed = written.and_then(|n| {
            drop(out);
            // An empty file holds the name, so that no other program's file is replaced.
            let claimed = !args.force;
            if claimed {
                backup::private().create_new(true).open(&to).map_err(|e| match e.kind() {
                    io::ErrorKind::AlreadyExists => exists(),
                    _ => cannot(e),
                })?;
            }
            fs::rename(&part, &to).map_err(cannot).inspect_err(|_| {
                if claimed {
                    let _ = fs::remove_file(&to);
                }
            })?;
            talonsearch_core::sync_dir(folder_of(&to)).map(|()| n).map_err(cannot)
        });
        let written = placed.inspect_err(|_| {
            let _ = fs::remove_file(&part);
        })?;
        print_json(&Exported { documents: written, file, settings: docs.schema() });
        written
    };
    if lost == 0 && docs.problems().is_empty() {
        return Ok(());
    }
    Err(fail(format!(
        "the export is not complete, or may not be, as said above: {written} documents were written, and {lost} are damaged or cannot be written as they are. A backup may have the rest"
    )))
}

fn cmd_bundle(args: &Args, config: &Path, words: &[String]) -> io::Result<()> {
    cmd_bundle_in(args, config, words, Path::new("."))
}

fn cmd_bundle_in(args: &Args, config: &Path, words: &[String], base: &Path) -> io::Result<()> {
    let (name, file) = match (words, args.out.as_deref()) {
        ([name, file], None) => (name.as_str(), file.as_str()),
        ([name], Some(file)) => (name.as_str(), file),
        ([_, _], Some(_)) => {
            return Err(fail(
                "give the output bundle path either as <file> or with --out/-o, not both",
            ));
        }
        _ => return Err(fail("usage: talonsearch bundle <index> <file>")),
    };
    if file.is_empty() || file == "-" {
        return Err(fail(
            "`talonsearch bundle` writes a binary file and needs an output file path",
        ));
    }
    let (dir, configured) = index_dir_with_config_in(args, config, name, base)?;
    if let Some((cfg, matched_name)) = configured {
        let idx = cfg.index(&matched_name)?;
        if idx.schema.fields.has_private() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "cannot create a browser bundle from index `{matched_name}` because its config declares `private` fields"
                ),
            ));
        }
        let built = TalonEngine::settings_of(&dir).map_err(|e| at(idx, &e))?;
        cfg.refuse_changed_settings(idx, &built)?;
    }
    let out_path = if Path::new(file).is_absolute() || base == Path::new(".") {
        PathBuf::from(file)
    } else {
        base.join(file)
    };
    let stats = talonsearch_core::bundle::write_bundle_file_from_dir(&dir, &out_path)?;
    print_json(&Bundled { documents: stats.documents, bytes: stats.bytes, file });
    Ok(())
}

fn folder_of(file: &Path) -> &Path {
    file.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// Creates a file in the folder of `to`, under a name that nothing had. Only this user can read it.
fn create_beside(to: &Path) -> io::Result<(PathBuf, fs::File)> {
    let name = to.file_name().unwrap_or_default().to_string_lossy();
    let mut n = 0;
    loop {
        let part = folder_of(to).join(format!(".{name}.{}-{n}.part", std::process::id()));
        match backup::private().create_new(true).open(&part) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            file => return Ok((part, file?)),
        }
    }
}

/// Packs what `write` writes with zstd.
fn packed(
    to: &mut fs::File,
    write: &mut (dyn FnMut(&mut dyn Write) -> io::Result<u64> + Send),
) -> io::Result<u64> {
    let (mut from, mut lines) = io::pipe()?;
    thread::scope(|s| {
        // The packer ends when this thread has dropped its end of the pipe, whatever the reason.
        let written = s.spawn(move || write(&mut lines));
        let mut packer = FramePacker::new((default_threads() / 2).max(1));
        let packed = packer.pack(&mut from, to, &mut |_| ());
        drop(from);
        let written = written.join().map_err(|_| io::Error::other("reading the index failed"))?;
        packed?;
        let written = written?;
        if written == 0 {
            // A frame without content, as an empty file is not one that zstd reads.
            to.write_all(&[0x28, 0xB5, 0x2F, 0xFD, 0x20, 0, 1, 0, 0])?;
        }
        Ok(written)
    })
}

fn cmd_sync(args: &Args, cfg: &Config, names: &[String]) -> io::Result<()> {
    let list = selected(cfg, names)?;
    if list.is_empty() {
        return Err(fail("no index in the config has a `source`"));
    }
    let mut out = Vec::with_capacity(list.len());
    for idx in list {
        let src = idx.source.as_ref().ok_or_else(|| {
            fail(format!(
                "index `{0}` has no `source` to sync from; to make it match a file, run `talonsearch import {0} <file> --replace`",
                idx.name
            ))
        })?;
        let db = Database::connect_info(&src.resolved_url()?)?;
        let skipped = SkippedRows::default();
        // Once no server has the index open. The rows read here can be newer than the position that
        // `serve` saved, and a failover could lose them after it, so `serve` reads the table again. With
        // PostgreSQL it reads all of its group, or it could get changes from before these rows.
        let sync = |eng: &TalonEngine, forget_fill: bool| {
            if forget_fill {
                db::forget_position(&cfg.data_dir, &idx.name)?;
            }
            if let Some(group) = db::group_key(src)? {
                db::forget_group(&cfg.data_dir, &group)?;
            }
            db::sync_index(&db, src, eng, args.allow_empty, &cfg.data_dir, &idx.name, &skipped)
        };
        let r = if args.rebuild {
            rebuild(cfg, idx, args.allow_empty, |eng| sync(eng, false))
        } else {
            cfg.open(idx).and_then(|eng| sync(&eng, true))
        };
        let mut report = report_json(idx, r.map_err(|e| at(idx, &e))?);
        // Only when there are some, which the log explains.
        if skipped.count() > 0 {
            report["skipped_rows"] = skipped.count().into();
        }
        out.push(report);
    }
    print_json(&json!({"indexes": out}));
    Ok(())
}

/// Builds a new index beside the old one and swaps it in only when it is complete.
fn rebuild(
    cfg: &Config,
    idx: &IndexConfig,
    allow_empty: bool,
    fill: impl FnOnce(&TalonEngine) -> io::Result<SyncReport>,
) -> io::Result<SyncReport> {
    talonsearchd::check_alias_collision(&cfg.data_dir, &idx.name)?;
    let dir = cfg.dir_of(idx);
    let _lock = cfg.lock(idx)?;
    cfg.recover(idx)?;
    let in_use = |e| config::in_use(&dir, e);
    let lock_out = || talonsearch_core::freeze::lock_out_writers(&dir).map_err(in_use);
    let (had, old) = if dir.join("manifest.json").exists() {
        let had = match TalonEngine::open(&dir) {
            Ok(eng) => Some(eng.sizes().documents),
            // Damaged, or of another version: a reason to build it again.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                talonsearch_core::log!(
                    "talonsearch: building `{}` again, which cannot be read: {e}",
                    idx.name
                );
                None
            }
            Err(e) => return Err(in_use(e)),
        };
        // So that no server is writing to it while it is replaced.
        (had, Some(lock_out()?))
    } else if backup::names_in(&dir)?.is_empty() {
        (Some(0), None)
    } else {
        // What is left of an index, or one that another program is making.
        (Some(0), Some(lock_out()?))
    };
    let next = cfg.data_dir.join(format!(".{}.rebuild", idx.name));
    let prev = cfg.previous_of(idx);
    // Everything here is deleted once the new index is in place.
    for d in [&dir, &next, &prev] {
        config::refuse_foreign(d)?;
    }
    if next.exists() {
        fs::remove_dir_all(&next)?;
    }
    talonsearch_core::rights::create_dir_for(&next, &dir)?;
    let eng = TalonEngine::create_successor(&next, idx.schema.clone(), &dir)?;
    // Clear any stale `.fill` marker left by a prior `serve` run only after staging succeeds,
    // right before `fill` begins, so a staging failure preserves the live index's marker.
    let filled = db::forget_position(&cfg.data_dir, &idx.name)
        .and_then(|()| fill(&eng))
        .and_then(|r| {
            if had != Some(0) && r.written == 0 && !allow_empty {
                let had = had.map_or("some".to_owned(), |had| had.to_string());
                return Err(fail(format!(
                    "the source returned no documents, and the index holds {had}; pass --allow-empty if that is intended"
                )));
            }
            eng.compact(default_threads())?;
            Ok(r)
        });
    drop(eng);
    let report = filled.inspect_err(|_| {
        let _ = fs::remove_dir_all(&next);
    })?;
    talonsearch_core::rights::take_rights(&next, &dir)?;
    cfg.swap_in(idx, &next, old)?;
    Ok(report)
}

/// Opens the index that `command` names first, and reads the search in `--request` if there is one. The
/// text of the search is empty then.
fn search_args<'a>(
    command: &str,
    args: &Args,
    cfg: &Config,
    words: &'a [String],
) -> io::Result<(TalonEngine, &'a str, Option<Vec<u8>>)> {
    let (name, query) = match (words, &args.request) {
        ([name, query], None) => (name, query.as_str()),
        ([name], Some(_)) => (name, ""),
        ([_, _], Some(_)) => {
            return Err(fail("give the search as <query> or in --request, not both"));
        }
        _ => {
            return Err(fail(format!(
                "usage: talonsearch {command} <index> <query>, or talonsearch {command} <index> --request <file>",
            )))
        }
    };
    if args.limit.is_some() && args.request.is_some() {
        return Err(fail("--limit does not go with --request; put `limit` in the request"));
    }
    let idx = cfg.index(name)?;
    let dir = cfg.built(idx).map_err(|e| at(idx, &e))?.ok_or_else(|| {
        fail(format!("index `{name}` has not been built; run `talonsearch sync` or `import`"))
    })?;
    // A live reader works whether or not a server has the index open.
    let eng = TalonEngine::open_read_only_live(&dir)?;
    // A field that became private stays searchable until the index is built again.
    if idx.schema.fields.has_private() && idx.schema.fields != eng.schema().fields {
        cfg.refuse_changed_settings(idx, eng.schema())?;
    }
    if idx.schema.require_customer_filter {
        if !eng.schema().require_customer_filter {
            return Err(fail(format!(
                "index '{}' was created without `require_customer_filter`; rebuild it to change it",
                dir.display()
            )));
        }
        if idx.schema.fields.customer() != eng.schema().fields.customer() {
            let stored = eng.schema().fields.customer().unwrap_or("none");
            let wanted = idx.schema.fields.customer().unwrap_or("none");
            return Err(fail(format!(
                "index '{}' was created with customer field `{stored}`, not `{wanted}`; rebuild it to change it",
                dir.display()
            )));
        }
    }
    let Some(file) = &args.request else { return Ok((eng, query, None)) };
    let mut body = Vec::new();
    let read = if file == "-" {
        io::stdin().read_to_end(&mut body)
    } else {
        fs::File::open(file).and_then(|mut f| f.read_to_end(&mut body))
    };
    read.map_err(|e| {
        fail(format!("cannot read {file}: {e}; --request takes a file, or '-' for stdin"))
    })?;
    Ok((eng, query, Some(body)))
}

fn cmd_search(args: &Args, cfg: &Config, words: &[String]) -> io::Result<()> {
    let (eng, query, body) = search_args("search", args, cfg, words)?;
    let mapped = |inner| Mapped { mapper: Arc::clone(eng.mapper()), inner };
    if let Some(body) = body {
        let request = talonsearchd::parse_http_search_body(&body, eng.mapper()).map_err(fail)?;
        print_json(&mapped(eng.search(&request)?));
        return Ok(());
    }
    let request = ParsedSearchRequest {
        query: query.to_owned(),
        limit: args.limit.unwrap_or(10),
        include_docs: true,
        need_exact_total: true,
        ..ParsedSearchRequest::default()
    }
    .into_search_request(eng.mapper())
    .map_err(fail)?;
    let out = mapped(eng.search(&request)?);
    print_json(&serde_json::to_value(&out).map_err(io::Error::other)?);
    Ok(())
}

fn write_scored_ids_json(
    found: &mut talonsearch_core::MatchingIds,
    out: &mut impl Write,
    piece_size: usize,
) -> io::Result<()> {
    let mut piece = Vec::with_capacity(piece_size);
    loop {
        piece.clear();
        let more = found.write_json(&mut piece, piece_size)?;
        out.write_all(&piece)?;
        if !more {
            break;
        }
    }
    out.write_all(b"\n")
}

fn cmd_ids(args: &Args, cfg: &Config, words: &[String]) -> io::Result<()> {
    let (eng, query, body) = search_args("ids", args, cfg, words)?;
    let request = match body {
        Some(body) => talonsearchd::parse_http_ids_body_with_scores(&body, eng.mapper()),
        None => IdsRequest {
            q: Some(query.to_owned()),
            limit: args.limit.map(|n| n as u64),
            ..IdsRequest::default()
        }
        .into_search_with_scores(eng.mapper()),
    };
    let (request, limit, include_scores) = request.map_err(fail)?;
    let mut found = if include_scores {
        eng.search_ids_scored(&request, limit)?
    } else {
        eng.search_ids(&request, limit)?
    };
    if include_scores {
        let mut out = io::BufWriter::new(io::stdout().lock());
        write_scored_ids_json(&mut found, &mut out, 64 * 1024)?;
        out.flush()?;
        return Ok(());
    }
    let (total, printed) = (found.total(), found.left());
    let mut out = io::BufWriter::new(io::stdout().lock());
    let (mut numbers, mut texts) = (Vec::new(), Vec::new());
    while found.left() > 0 {
        found.read_numbers(&mut numbers);
        found.read_texts(&mut texts)?;
        for id in numbers.drain(..) {
            writeln!(out, "{id}")?;
        }
        for id in texts.drain(..) {
            if id.contains(['\n', '\r']) {
                let name = &words[0];
                return Err(fail(format!(
                    "the ID {} has a line break, so it cannot be one line of this list; the IDs before it, if any, are not all. Get them as JSON from the server, at /indexes/{name}/ids",
                    json!(id)
                )));
            }
            writeln!(out, "{id}")?;
        }
    }
    out.flush()?;
    if printed < total {
        talonsearch_core::log!(
            "talonsearch: these are {printed} of {total} IDs, because of the limit"
        );
    }
    Ok(())
}

/// An index in the config, or the folder of another one.
enum Target<'a> {
    Index(&'a Config, &'a IndexConfig),
    Folder(PathBuf),
}

impl Target<'_> {
    /// Nothing for an index that was never built.
    fn upgrade(&self) -> io::Result<Option<Upgrade>> {
        let (dir, _lock) = match self {
            Self::Index(cfg, idx) => {
                let lock = cfg.lock(idx)?;
                // Compares the settings, which cannot be changed any more after this.
                cfg.is_outdated(idx, &lock)?;
                (cfg.dir_of(idx), Some(lock))
            }
            Self::Folder(dir) => (dir.clone(), None),
        };
        if !dir.join("manifest.json").exists() {
            return Ok(None);
        }
        TalonEngine::upgrade(&dir).map(Some).map_err(|e| config::in_use(&dir, e))
    }
}

fn cmd_upgrade(args: &Args, config: &Path, words: &[String]) -> io::Result<()> {
    let is_folder = |name: &String| Path::new(name).join("manifest.json").exists();
    let cfg = match Config::load(config) {
        // Folders need none.
        Err(_) if args.config.is_none() && !words.is_empty() && words.iter().all(is_folder) => None,
        cfg => Some(cfg?),
    };
    let target = |name: &String| match (&cfg, cfg.as_ref().map(|cfg| cfg.index(name))) {
        (Some(cfg), Some(Ok(idx))) => Ok((name.clone(), Target::Index(cfg, idx))),
        (_, Some(Err(e))) if !is_folder(name) => Err(e),
        _ => Ok((name.clone(), Target::Folder(PathBuf::from(name)))),
    };
    let all: Vec<String> = cfg.iter().flat_map(|c| &c.indexes).map(|i| i.name.clone()).collect();
    let names = if words.is_empty() { &all } else { words };
    let targets: Vec<(String, Target<'_>)> = names.iter().map(target).collect::<io::Result<_>>()?;
    let (mut out, mut failed) = (Vec::new(), Vec::new());
    for (name, target) in targets {
        match target.upgrade() {
            Ok(Some(done)) => out.push(json!({
                "index": name, "upgraded": done.was_needed(), "documents": done.documents,
                "from_format": done.from, "format": done.to,
            })),
            Ok(None) => {}
            // The others can still be upgraded.
            Err(e) => {
                let (named, said) = (format!("index `{name}`"), e.to_string());
                failed.push(if said.starts_with(&named) {
                    said
                } else {
                    format!("{named}: {said}")
                });
            }
        }
    }
    print_json(&json!({"indexes": out}));
    if failed.is_empty() {
        return Ok(());
    }
    Err(fail(failed.join("\n")))
}

fn cmd_backup(args: &Args, cfg: &Config, words: &[String]) -> io::Result<()> {
    let [to, names @ ..] = words else {
        return Err(fail("usage: talonsearch backup <dir> [index...]"));
    };
    let store = backup::Store::new(to)?;
    let (mut out, mut failed) = (Vec::new(), Vec::new());
    let mut list: Vec<&IndexConfig> = Vec::new();
    if names.is_empty() {
        list.extend(&cfg.indexes);
    }
    for name in names {
        match cfg.index(name) {
            Ok(idx) => list.push(idx),
            Err(e) => failed.push(e.to_string()),
        }
    }
    for idx in list {
        match backup::take(cfg, idx, &store, args.keep) {
            Ok(t) => {
                let (bytes, stored_bytes) = t.backup.bytes();
                if args.keep.is_some() && t.backup.documents == 0 {
                    talonsearch_core::log!(
                        "talonsearch: `{}` has no documents, so --keep deleted none of its backups",
                        idx.name
                    );
                }
                out.push(json!({
                    "index": idx.name, "at": t.backup.at, "documents": t.backup.documents,
                    "bytes": bytes, "stored_bytes": stored_bytes, "new_bytes": t.stored,
                    "deleted_backups": t.deleted,
                }));
            }
            // The others are still worth saving.
            Err(e) => failed.push(at(idx, &e).to_string()),
        }
    }
    print_json(&json!({"backups": out}));
    if failed.is_empty() {
        Ok(())
    } else {
        Err(fail(failed.join("\n")))
    }
}

fn cmd_list_backups(words: &[String]) -> io::Result<()> {
    let [from, names @ ..] = words else {
        return Err(fail("usage: talonsearch list-backups <dir> [index...]"));
    };
    let store = backup::Store::new(from)?;
    let names = if names.is_empty() {
        store.indexes()?
    } else {
        store.refuse_unreadable()?;
        names.to_vec()
    };
    let mut out = Vec::new();
    for name in &names {
        store.each_backup(name, |at, backup| {
            out.push(match backup {
                Ok(b) => {
                    let (bytes, stored_bytes) = b.bytes();
                    json!({
                        "index": name, "at": at, "documents": b.documents, "bytes": bytes,
                        "stored_bytes": stored_bytes,
                    })
                }
                Err(e) => json!({"index": name, "at": at, "error": e.to_string()}),
            });
        })?;
    }
    print_json(&json!({"backups": out}));
    Ok(())
}

fn cmd_restore(args: &Args, cfg: &Config, words: &[String]) -> io::Result<()> {
    let [name, from] = words else {
        return Err(fail("usage: talonsearch restore <index> <dir>"));
    };
    let idx = cfg.index(name)?;
    let store = backup::Store::new(from)?;
    let found = backup::restore(cfg, idx, &store, args.at.as_deref(), args.force)
        .map_err(|e| at(idx, &e))?;
    print_json(&json!({"index": name, "at": found.at, "documents": found.documents}));
    Ok(())
}

/// An index with a source that an earlier version made. It is built again while the server answers for the
/// others.
struct ToUpgrade {
    name: String,
    dir: PathBuf,
    rows_id: String,
    comparison_stale: bool,
    engine: Arc<OnceLock<Arc<TalonEngine>>>,
    /// Of the index, so that no command changes it meanwhile.
    _lock: fs::File,
}

impl ToUpgrade {
    fn open(self) -> io::Result<()> {
        let who = format!("talonsearch: `{}`", self.name);
        let engine = talonsearch_core::open_upgraded_aloud(&self.dir, &who).map_err(|e| {
            let e = config::in_use(&self.dir, e);
            let why = format!(
                "index `{0}`: {e}\n`talonsearch sync {0} --rebuild` makes it anew from its source",
                self.name
            );
            io::Error::new(e.kind(), why)
        })?;
        engine.write_from(&self.rows_id);
        publish_initial_health(&engine, &self.rows_id, self.comparison_stale);
        let _ = self.engine.set(Arc::new(engine));
        Ok(())
    }
}

/// Publishes initial live-session health metadata for a source-backed index on `serve` startup.
/// `state.shm` writer health is live process-session metadata: `last_sync_ms` and `source_lsn`
/// start at `0` on restart until the writer establishes its stream or completes a sync/fill.
/// If a followed-query comparison failed before restart (`comparison_stale`), the writer marks
/// comparison staleness sticky so stream acceptance keeps reporting `stale` until reconciliation
/// succeeds.
fn publish_initial_health(engine: &TalonEngine, rows_id: &str, comparison_stale: bool) {
    let now = now_unix_ms();
    let state = if engine.is_complete(rows_id) {
        WriterHealthState::Stale
    } else {
        WriterHealthState::Filling
    };
    engine.record_stream_health(false, state, now, false, None);
    if comparison_stale {
        engine.record_comparison_health(false, now);
    }
}

fn cmd_serve(cfg: &Config) -> io::Result<()> {
    talonsearchd::free_memory_soon();
    // Without a listener this only follows, and is ready when the indexes are.
    let only_follows = cfg.http.is_none() && cfg.http_unix.is_none();
    if only_follows && cfg.indexes.iter().all(|i| i.source.is_none()) {
        return Err(fail(
            "nothing to do: no index has a `source` to follow, and there is no `http` or `http_unix` to listen on",
        ));
    }
    fs::create_dir_all(&cfg.data_dir)?;
    // Take the single-writer data-directory lock before opening/creating indexes or pruning
    // `.fill` markers so a rejected second listener-enabled `talonsearch serve` leaves the
    // running server's data directory untouched.
    let writer_lock = if only_follows {
        None
    } else {
        Some(Arc::new(talonsearchd::acquire_writer_lock(&cfg.data_dir)?))
    };
    for idx in &cfg.indexes {
        if only_follows && idx.source.is_none() {
            continue;
        }
        talonsearchd::check_alias_collision(&cfg.data_dir, &idx.name).map_err(|e| at(idx, &e))?;
    }
    let mut managed: Vec<ManagedIndex> = Vec::new();
    let mut live: BTreeMap<String, Vec<LiveIndex>> = BTreeMap::new();
    let mut to_upgrade: BTreeMap<String, Vec<ToUpgrade>> = BTreeMap::new();
    let mut polled = Vec::new();
    let mut locks = Vec::with_capacity(cfg.indexes.len());
    for idx in &cfg.indexes {
        if only_follows && idx.source.is_none() {
            continue; // Another process may write to it, or make it.
        }
        let lock = cfg.lock(idx).map_err(|e| at(idx, &e))?;
        let is_outdated = cfg.is_outdated(idx, &lock).map_err(|e| at(idx, &e))?;
        let engine = Arc::new(OnceLock::new());
        let eng = if is_outdated { None } else { Some(cfg.open_locked(idx, &lock)?) };
        let Some(src) = &idx.source else {
            // The server opens it again as an ordinary writable index.
            drop(eng);
            locks.push(Arc::new(lock));
            continue;
        };
        let db = src.resolved_url().and_then(|u| Database::connect_info(&u));
        let db = db.map_err(|e| at(idx, &e))?;
        let group = db::group_key(src).map_err(|e| at(idx, &e))?;
        // Either an index of a group, or one that is read again on a timer.
        let turn = group.clone().unwrap_or_else(|| format!("polled {}", idx.name));
        let rows_id = db.rows_id(src);
        let comparison_stale =
            src.follow.is_some() && db::has_comparison_stale(&cfg.data_dir, &idx.name, &rows_id);
        let stale = Arc::new(AtomicBool::new(true));
        let item = LiveIndex {
            name: idx.name.clone(),
            source: src.clone(),
            engine: Arc::clone(&engine),
            rows_id: rows_id.clone(),
            publication: db.publication(src).to_owned(),
            stale: Arc::clone(&stale),
            stream_stale: Arc::new(AtomicBool::new(true)),
            comparison_stale: Arc::new(AtomicBool::new(comparison_stale)),
            skipped: SkippedRows::default(),
        };
        if let Some(eng) = eng {
            eng.write_from(&rows_id);
            publish_initial_health(&eng, &rows_id, comparison_stale);
            let _ = engine.set(Arc::new(eng));
            locks.push(Arc::new(lock));
        } else {
            to_upgrade.entry(turn).or_default().push(ToUpgrade {
                name: idx.name.clone(),
                dir: cfg.dir_of(idx),
                rows_id: rows_id.clone(),
                comparison_stale,
                engine: Arc::clone(&engine),
                _lock: lock,
            });
        }
        managed.push(ManagedIndex {
            name: idx.name.clone(),
            engine,
            source: rows_id,
            stale,
            skipped_rows: item.skipped.counter(),
            allow_writes: src.allow_writes,
        });
        match (group, src.mode()?) {
            (Some(key), _) => {
                if src.follow.is_some() {
                    talonsearch_core::log!(
                        "talonsearch: `{}` is compared with all of {} every {}s",
                        item.name,
                        src.describe(),
                        src.compare_every()?.as_secs()
                    );
                }
                live.entry(key).or_default().push(item);
            }
            (None, Mode::Poll(every)) => polled.push((item, db, every)),
            (None, Mode::Live) => {}
        }
    }

    db::forget_old_positions(&cfg.data_dir, &live)?;

    // Each index with a source says once that it is filled.
    let sources = live.values().map(Vec::len).sum::<usize>() + polled.len();
    let (filled, is_filled) = mpsc::channel::<()>();

    // Any source thread that cannot continue ends the process, so stale results are never served
    // quietly. A supervisor can then restart it.
    let (stop, stopped) = mpsc::channel::<io::Error>();
    let tell = Tell { only_follows, filled, stop };
    let publications: Vec<(String, String, String, Source)> = live
        .iter()
        .flat_map(|(key, group)| group.iter().map(move |l| (key, l)))
        .map(|(key, l)| {
            let db = Database::connect_info(&l.source.resolved_url()?)?;
            Ok((key.clone(), db.identity(), l.publication.clone(), l.source.clone()))
        })
        .collect::<io::Result<_>>()?;
    for (key, group) in live {
        let own: Vec<_> = publications.iter().filter(|p| p.0 == key).collect();
        let beside: Vec<Source> = publications
            .iter()
            .filter(|p| p.0 != key && own.iter().any(|o| o.1 == p.1 && o.2 == p.2))
            .map(|p| p.3.clone())
            .collect();
        let dir = cfg.data_dir.clone();
        let tell = tell.clone();
        let to_upgrade = to_upgrade.remove(&key).unwrap_or_default();
        thread::spawn(move || {
            let names = names_of(&group);
            let upgraded = to_upgrade.into_iter().try_for_each(ToUpgrade::open);
            let ended = upgraded.and_then(|()| {
                keep_in_step(&key, group, &beside, &dir, &tell)
                    .map_err(|e| io::Error::new(e.kind(), format!("live sync for {names}: {e}")))
            });
            if let Err(e) = ended {
                let _ = tell.stop.send(e);
            }
        });
    }
    for (item, db, every) in polled {
        let tell = tell.clone();
        let data_dir = cfg.data_dir.clone();
        let to_upgrade = to_upgrade.remove(&format!("polled {}", item.name)).unwrap_or_default();
        thread::spawn(move || match to_upgrade.into_iter().try_for_each(ToUpgrade::open) {
            Ok(()) => read_on_a_timer(item, db, every, data_dir, tell),
            Err(e) => drop(tell.stop.send(e)),
        });
    }
    let Tell { stop, .. } = tell;

    if only_follows {
        drop(locks);
        thread::spawn(move || {
            if (0..sources).all(|_| is_filled.recv().is_ok()) {
                let _ = writeln!(io::stdout(), "READY");
            }
        });
        return Err(stopped.recv().unwrap_or_else(|_| io::Error::other("nothing is followed")));
    }

    let configured_names = cfg.indexes.iter().map(|i| i.name.clone()).collect();
    let opts = ServerOptions {
        data_dir: cfg.data_dir.clone(),
        http_addr: cfg.http.clone(),
        http_unix: cfg.http_unix.clone(),
        cors_origin: cfg.cors_origin.clone(),
        allowed_hosts: cfg.allowed_hosts.clone(),
        managed,
        configured_names,
        writer_lock,
        until_open: locks,
        slow_over: cfg.slow_over,
        slow_words: cfg.slow_words,
        search_timeout_ms: cfg.search_timeout_ms,
        ..ServerOptions::default()
    };
    thread::spawn(move || {
        let e = talonsearchd::serve(opts).err();
        let _ = stop.send(e.unwrap_or_else(|| io::Error::other("the server stopped")));
    });
    Err(stopped.recv().unwrap_or_else(|_| io::Error::other("the server stopped")))
}

/// What the threads that fill indexes go by, and whom they tell.
#[derive(Clone)]
struct Tell {
    /// Nothing listens, so there is nothing to answer from before all is filled.
    only_follows: bool,
    filled: mpsc::Sender<()>,
    stop: mpsc::Sender<io::Error>,
}

fn names_of(group: &[LiveIndex]) -> String {
    group.iter().map(|l| l.name.as_str()).collect::<Vec<_>>().join(", ")
}

/// Follows the tables of a group until waiting cannot help, and has its views read on a timer.
fn keep_in_step(
    key: &str,
    mut group: Vec<LiveIndex>,
    beside: &[Source],
    dir: &Path,
    tell: &Tell,
) -> io::Result<()> {
    db::set_timers(&mut group, tell.only_follows)?;
    let mut tables = Vec::with_capacity(group.len());
    for l in group {
        if let Mode::Poll(every) = l.source.mode()? {
            // Should the name become that of a table again.
            db::forget_position(dir, &l.name)?;
            let db = Database::connect_info(&l.source.resolved_url()?)?;
            read_on_a_timer(l, db, every, dir.to_path_buf(), tell.clone());
        } else {
            tables.push(l);
        }
    }
    let Some(first) = tables.first() else { return Ok(()) };
    let url = first.source.resolved_url()?;
    let mut unfilled = tables.len();
    Err(db::keep_following(&url, key, &tables, beside, dir, tell.only_follows, || {
        talonsearch_core::log!("talonsearch: following changes for {}", names_of(&tables));
        for _ in 0..std::mem::take(&mut unfilled) {
            let _ = tell.filled.send(());
        }
    }))
}

/// Makes an index equal to its source every so often, in a thread of its own.
fn read_on_a_timer(item: LiveIndex, db: Database, every: Duration, data_dir: PathBuf, tell: Tell) {
    const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
    talonsearch_core::log!(
        "talonsearch: `{}` is read from {} every {}s",
        item.name,
        item.source.describe(),
        every.as_secs()
    );
    let mut is_filled = false;
    thread::spawn(move || loop {
        if !db::has_copy(&item) {
            item.publish_timer_health(WriterHealthState::Filling, false);
        }
        // One that has held its whole source also follows it to empty.
        let read = |engine| {
            db::sync_index(
                &db,
                &item.source,
                engine,
                db::has_copy(&item),
                &data_dir,
                &item.name,
                &item.skipped,
            )
        };
        let res = item.engine().and_then(|engine| read(engine));
        let state = if res.is_ok() {
            item.publish_timer_health(WriterHealthState::Ready, true);
            if !std::mem::replace(&mut is_filled, true) {
                let _ = tell.filled.send(());
            }
            WriterHealthState::Ready
        } else {
            let state = if db::has_copy(&item) {
                WriterHealthState::Stale
            } else {
                WriterHealthState::Filling
            };
            item.publish_timer_health(state, false);
            state
        };
        // Nothing can be found before the first round, so that one is tried again sooner.
        let is_awaited = tell.only_follows && !is_filled;
        let wait = if is_awaited { every.min(Duration::from_secs(5)) } else { every };
        match res {
            Err(e) if is_awaited && !db.is_retryable(&e) => {
                let e = io::Error::new(e.kind(), format!("`{}`: {e}", item.name));
                let _ = tell.stop.send(e);
                return;
            }
            Ok(r) if r.written + r.deleted > 0 => talonsearch_core::log!(
                "talonsearch: `{}` synced: {} written, {} unchanged, {} deleted",
                item.name,
                r.written,
                r.unchanged,
                r.deleted
            ),
            Ok(_) => {}
            // The last good copy stays in place and the next round tries again.
            Err(e) => talonsearch_core::log!(
                "talonsearch: `{}` could not sync: {e}; trying again in {}s",
                item.name,
                wait.as_secs()
            ),
        }
        let mut remaining = wait;
        while !remaining.is_zero() {
            let step = remaining.min(HEARTBEAT_EVERY);
            thread::sleep(step);
            remaining = remaining.saturating_sub(step);
            if !remaining.is_zero() {
                item.publish_timer_health(state, false);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_parts_keep_order_and_report_positions_in_the_whole_array() {
        let path = std::env::temp_dir().join(format!("talon_array_{}.json", std::process::id()));
        let mapper = DocMapper::new(&talonsearch_core::IndexSchema::default());
        let row = r#"{"id":1,"title":"a },{ \" b"}"#;
        for sep in [",", ", ", " ,\n  "] {
            let prefix = format!("[{}{}", [row; 40].join(sep), sep);
            let valid = format!(r#"{prefix}{{"id":1,"title":"last"}}]"#);
            fs::write(&path, valid).unwrap();
            let mut docs = Vec::new();
            let mut batches = 0usize;
            json_docs(&path, &mapper, 64, false, &mut |batch| {
                assert_ne!(batch.len(), 0);
                batches += 1;
                docs.extend(batch);
                Ok(())
            })
            .unwrap();
            assert!(batches > 1, "expected multi-chunk streaming, got {batches} batch(es)");
            assert_eq!(docs.len(), 41);
            assert_eq!(docs[40].title, "last");
            for tail in [
                b"{},]".as_slice(),
                b"{}",
                b"{\"id\":2}] extra",
                b"{\"id\":\"\xff\"}]",
                b"{\"title\":\"no id\"}]",
            ] {
                let bad = [prefix.as_bytes(), tail].concat();
                fs::write(&path, &bad).unwrap();
                let mut emitted = 0usize;
                let error = json_docs(&path, &mapper, 64, false, &mut |batch| {
                    emitted += batch.len();
                    Ok(())
                })
                .unwrap_err();
                assert_eq!(emitted, 0, "bad array must not emit any batch");
                assert_eq!(
                    error.to_string(),
                    format!("{}: {}", path.display(), mapper.parse_docs(&bad).unwrap_err())
                );
            }
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn json_streaming_handles_edge_shapes_batch_caps_and_exact_line_errors() {
        let dir = std::env::temp_dir().join(format!("talon_json_stream_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mapper = DocMapper::new(&talonsearch_core::IndexSchema::default());

        // Empty array and whitespace-padded array never emit empty batches.
        let empty = dir.join("empty.json");
        fs::write(&empty, "  [  \n  ]  ").unwrap();
        let mut calls = 0usize;
        json_docs(&empty, &mapper, 64, false, &mut |_| {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 0);

        // Single object (non-array) and whitespace-padded single-element array.
        let single = dir.join("single.json");
        for raw in [r#"  {"id":7,"title":"solo"}  "#, r#"  [  {"id":7,"title":"solo"}  ]  "#] {
            fs::write(&single, raw).unwrap();
            let mut docs = Vec::new();
            json_docs(&single, &mapper, 64, false, &mut |b| {
                docs.extend(b);
                Ok(())
            })
            .unwrap();
            assert_eq!(docs.len(), 1);
            assert_eq!(docs[0].id, 7);
        }

        // Non-array invalid JSON returns an error without calling on_batch.
        let bad_kind = dir.join("bad_kind.json");
        fs::write(&bad_kind, "12345").unwrap();
        assert!(json_docs(&bad_kind, &mapper, 64, false, &mut |_| Ok(())).is_err());

        // Oversized chunks split by max_batch and carry tails across chunks without empty batches.
        let capped = dir.join("capped.json");
        let items: Vec<String> =
            (1..=11).map(|i| format!(r#"{{"id":{i},"title":"item {i}"}}"#)).collect();
        fs::write(&capped, format!("[{}]", items.join(","))).unwrap();
        for part in [1024 * 1024, 150] {
            let mut sizes = Vec::new();
            let mut ids = Vec::new();
            json_docs_with_limits(&capped, &mapper, part, 4, false, &mut |b| {
                sizes.push(b.len());
                ids.extend(b.into_iter().map(|d| d.id));
                Ok(())
            })
            .unwrap();
            assert_eq!(sizes, vec![4, 4, 3], "part={part}");
            assert_eq!(ids, (1..=11).collect::<Vec<u64>>());
        }

        // Multiline syntax error in chunk 2+ reports the exact line number in the whole file.
        let multiline = dir.join("multiline_bad.json");
        let bad_multiline = concat!(
            "[\n",
            "  {\"id\":1,\"title\":\"line two\"},\n",
            "  {\"id\":2,\"title\":\"line three\"},\n",
            "  {\"id\":3,\"title\":\"line four\"},\n",
            "  {\"id\":4,\"title\":\"line five\"},\n",
            "  {\"id\":5,\"title\": broken}\n",
            "]\n",
        );
        fs::write(&multiline, bad_multiline).unwrap();
        let mut emitted = 0usize;
        let err = json_docs(&multiline, &mapper, 64, false, &mut |b| {
            emitted += b.len();
            Ok(())
        })
        .unwrap_err();
        assert_eq!(emitted, 0);
        assert!(err.to_string().contains("line 6"), "expected exact line 6, got: {err}");
        assert_eq!(
            err.to_string(),
            format!(
                "{}: {}",
                multiline.display(),
                mapper.parse_docs(bad_multiline.as_bytes()).unwrap_err()
            )
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn json_replace_import_streams_multi_chunk_and_leaves_index_untouched_on_late_error() {
        let dir = std::env::temp_dir().join(format!("talon_json_replace_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let eng =
            TalonEngine::create_empty(&dir.join("idx"), talonsearch_core::IndexSchema::default())
                .unwrap();

        // Seed initial documents.
        let seed_path = dir.join("seed.json");
        let seed: Vec<String> =
            (1..=10).map(|i| format!(r#"{{"id":{i},"title":"seed {i}"}}"#)).collect();
        fs::write(&seed_path, format!("[{}]", seed.join(","))).unwrap();
        let written = import_upsert(&eng, seed_path.to_str().unwrap(), 64).unwrap();
        assert_eq!(written, 10);

        // A multi-chunk array whose chunk 2+ has a syntax or schema error must leave the index
        // completely unchanged for both upsert and --replace.
        let bad_path = dir.join("bad_chunk2.json");
        let bad_prefix: Vec<String> =
            (1..=8).map(|i| format!(r#"{{"id":{i},"title":"corrupted {i}"}}"#)).collect();
        for bad_tail in [r#",{"title":"missing id"}]"#, ",{\"id\":9,\"title\":\"oops\",}]"] {
            fs::write(&bad_path, format!("[{}{bad_tail}", bad_prefix.join(","))).unwrap();
            assert!(import_upsert(&eng, bad_path.to_str().unwrap(), 64).is_err());
            assert!(import_replace(&eng, bad_path.to_str().unwrap(), false, 64).is_err());
            assert_eq!(eng.sizes().documents, 10);
            assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "seed 1");
            assert_eq!(eng.get_doc(10).unwrap().unwrap().title, "seed 10");
        }

        // Valid multi-chunk --replace updates kept docs and deletes removed docs.
        let next_path = dir.join("next.json");
        let next: Vec<String> =
            (1..=6).map(|i| format!(r#"{{"id":{i},"title":"updated {i}"}}"#)).collect();
        fs::write(&next_path, format!("[{}]", next.join(","))).unwrap();
        let report = import_replace(&eng, next_path.to_str().unwrap(), false, 64).unwrap();
        assert_eq!((report.written, report.deleted), (6, 4));
        assert_eq!(eng.sizes().documents, 6);
        assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "updated 1");
        assert!(eng.get_doc(10).unwrap().is_none());

        // Empty array with --replace refuses without --allow-empty and clears with it.
        let empty_path = dir.join("empty.json");
        fs::write(&empty_path, "[]").unwrap();
        assert!(import_replace(&eng, empty_path.to_str().unwrap(), false, 64).is_err());
        assert_eq!(eng.sizes().documents, 6);
        let cleared = import_replace(&eng, empty_path.to_str().unwrap(), true, 64).unwrap();
        assert_eq!(cleared.deleted, 6);
        assert_eq!(eng.sizes().documents, 0);

        drop(eng);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn json_snapshot_survives_source_mutation_after_first_callback() {
        let dir = std::env::temp_dir().join(format!("talon_json_mutate_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("items.json");
        let items: Vec<String> =
            (1..=12).map(|i| format!(r#"{{"id":{i},"title":"snapshot {i}"}}"#)).collect();
        fs::write(&src_path, format!("[{}]", items.join(","))).unwrap();

        let eng =
            TalonEngine::create_empty(&dir.join("idx"), talonsearch_core::IndexSchema::default())
                .unwrap();
        let mut callbacks = 0usize;
        json_docs(&src_path, eng.mapper(), 64, false, &mut |batch| {
            callbacks += 1;
            if callbacks == 1 {
                // Overwrite/truncate the external source file after publishing begins.
                fs::write(&src_path, b"[{\"id\":1,\"title\":\"corrupted\"}, broken").unwrap();
            }
            eng.upsert(batch)?;
            Ok(())
        })
        .unwrap();
        assert!(callbacks > 1, "expected multiple streaming callbacks");
        assert_eq!(eng.sizes().documents, 12);
        assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "snapshot 1");
        assert_eq!(eng.get_doc(12).unwrap().unwrap().title, "snapshot 12");

        drop(eng);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn malformed_named_pipe_json_preserves_seed_in_upsert_and_replace() {
        use std::os::fd::AsRawFd;

        let dir = std::env::temp_dir().join(format!("talon_json_pipe_seed_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let eng =
            TalonEngine::create_empty(&dir.join("idx"), talonsearch_core::IndexSchema::default())
                .unwrap();
        eng.upsert(vec![
            DocInput { id: 1, title: "seed 1".into(), ..DocInput::default() },
            DocInput { id: 2, title: "seed 2".into(), ..DocInput::default() },
            DocInput { id: 3, title: "seed 3".into(), ..DocInput::default() },
        ])
        .unwrap();

        for replace in [false, true] {
            let (read, mut write) = std::io::pipe().unwrap();
            write
                .write_all(
                    br#"[{"id":1,"title":"overwrite 1"},{"id":2,"title":"overwrite 2"},{"id":3,"title":"overwrite 3"},{}]"#,
                )
                .unwrap();
            drop(write);
            let pipe_path = dir.join(format!("bad_{replace}.json"));
            std::os::unix::fs::symlink(format!("/proc/self/fd/{}", read.as_raw_fd()), &pipe_path)
                .unwrap();
            let err = if replace {
                import_replace(&eng, pipe_path.to_str().unwrap(), false, 24).unwrap_err()
            } else {
                import_upsert(&eng, pipe_path.to_str().unwrap(), 24).unwrap_err()
            };
            assert!(err.to_string().contains("missing"), "{err}");
            assert_eq!(eng.sizes().documents, 3);
            assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "seed 1");
            assert_eq!(eng.get_doc(2).unwrap().unwrap().title, "seed 2");
            assert_eq!(eng.get_doc(3).unwrap().unwrap().title, "seed 3");
        }

        drop(eng);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn json_replace_repeated_ids_match_single_chunk_report_across_chunks() {
        let dir = std::env::temp_dir().join(format!("talon_json_dedup_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Numeric IDs: repeated ID 1 changes to "temporary" in chunk 1 and returns to "original"
        // (matching seed) in a later chunk, alongside an unchanged doc, an added doc, and a delete.
        let num_payload = concat!(
            "[",
            "{\"id\":1,\"title\":\"temporary\"},",
            "{\"id\":2,\"title\":\"keep\"},",
            "{\"id\":4,\"title\":\"added-v1\"},",
            "{\"id\":1,\"title\":\"original\"},",
            "{\"id\":4,\"title\":\"added-final\"}",
            "]"
        );
        let num_path = dir.join("num.json");
        fs::write(&num_path, num_payload).unwrap();

        let mut reports = Vec::new();
        for (label, part) in [("single", 1024 * 1024), ("multi", 48)] {
            let eng = TalonEngine::create_empty(
                &dir.join(format!("num_{label}")),
                talonsearch_core::IndexSchema::default(),
            )
            .unwrap();
            eng.upsert(vec![
                DocInput { id: 1, title: "original".into(), ..DocInput::default() },
                DocInput { id: 2, title: "keep".into(), ..DocInput::default() },
                DocInput { id: 3, title: "stale".into(), ..DocInput::default() },
            ])
            .unwrap();
            let r = import_replace(&eng, num_path.to_str().unwrap(), false, part).unwrap();
            assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "original");
            assert_eq!(eng.get_doc(4).unwrap().unwrap().title, "added-final");
            assert!(eng.get_doc(3).unwrap().is_none());
            reports.push((r.written, r.unchanged, r.deleted));
        }
        assert_eq!(reports[0], (1, 2, 1));
        assert_eq!(reports[1], reports[0]);

        // Pure unchanged repeated-ID case with string IDs (`text_id`).
        let text_schema: talonsearch_core::IndexSchema =
            serde_json::from_value(serde_json::json!({
                "fields": { "id": "text_id", "title": "title" }
            }))
            .unwrap();
        let text_payload = concat!(
            "[",
            "{\"id\":\"sku-1\",\"title\":\"temporary\"},",
            "{\"id\":\"sku-1\",\"title\":\"temp-2\"},",
            "{\"id\":\"sku-1\",\"title\":\"original\"}",
            "]"
        );
        let text_path = dir.join("text.json");
        fs::write(&text_path, text_payload).unwrap();
        let mut text_reports = Vec::new();
        for (label, part) in [("single", 1024 * 1024), ("multi", 40)] {
            let eng =
                TalonEngine::create_empty(&dir.join(format!("text_{label}")), text_schema.clone())
                    .unwrap();
            let seed = eng.mapper().parse_docs(br#"[{"id":"sku-1","title":"original"}]"#).unwrap();
            eng.upsert(seed).unwrap();
            let r = import_replace(&eng, text_path.to_str().unwrap(), false, part).unwrap();
            text_reports.push((r.written, r.unchanged, r.deleted));
        }
        assert_eq!(text_reports[0], (0, 1, 0));
        assert_eq!(text_reports[1], text_reports[0]);

        // Single-chunk array exceeding max_batch also deduplicates repeated IDs when dedup_last=true.
        let mapper = DocMapper::new(&talonsearch_core::IndexSchema::default());
        let mut seen = Vec::new();
        json_docs_with_limits(&num_path, &mapper, 1024 * 1024, 2, true, &mut |b| {
            seen.extend(b.into_iter().map(|d| (d.id, d.title)));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            seen,
            vec![(2, "keep".to_owned()), (1, "original".to_owned()), (4, "added-final".to_owned()),]
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_bad_json_part_from_a_pipe_needs_no_second_read() {
        use std::os::fd::AsRawFd;
        let (read, mut write) = std::io::pipe().unwrap();
        write.write_all(b"[{\"id\":1},{\"id\":2},{\"id\":3},{}]").unwrap();
        drop(write);
        let path = PathBuf::from(format!("/proc/self/fd/{}", read.as_raw_fd()));
        let error = json_docs(
            &path,
            &DocMapper::new(&talonsearch_core::IndexSchema::default()),
            10,
            false,
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("document 2"), "{error}");
    }

    #[test]
    fn import_names_the_line_and_limit_of_an_oversized_record() {
        let mut raw = Vec::new();
        let mut input = &b"1234\r\n12345\n"[..];
        assert_eq!(import_line(&mut input, &mut raw, 1, 4).unwrap(), 6);
        raw.clear();
        let err = import_line(&mut input, &mut raw, 2, 4).unwrap_err();
        assert_eq!(err.to_string(), "line 2: record exceeds 4 bytes");
        raw.clear();
        import_line(&mut &b"short\n"[..], &mut raw, 1, IMPORT_RECORD_BYTES).unwrap();
        assert!(raw.capacity() < 1024);
        // A quoted value of the longest record goes on in the next line.
        raw.clear();
        let mut input = &b"\"234\r\n5\""[..];
        assert_eq!(import_line(&mut input, &mut raw, 1, 4).unwrap(), 6);
        assert!(import_line(&mut input, &mut raw, 2, 4).is_err());
    }

    #[test]
    fn the_help_of_a_command_shows_the_options_it_takes() {
        for (command, _) in EXAMPLES {
            let help = help_for(command).unwrap();
            for (option, commands) in USED_BY {
                let shown = help.lines().any(|l| l.starts_with(&format!("  {option} ")));
                assert_eq!(shown, commands.contains(command), "{command} {option}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn init_makes_no_file_through_a_link() {
        let dir = std::env::temp_dir().join(format!("talon_init_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let (path, gone) = (dir.join("talonsearch.json"), dir.join("gone"));
        std::os::unix::fs::symlink("gone", &path).unwrap();
        // A database in the environment would be asked for its tables.
        let mut args = Args { url: Some(String::new()), ..Args::default() };
        assert!(cmd_init(&args, &path, &[]).is_err());
        args.force = true;
        cmd_init(&args, &path, &[]).unwrap();
        assert!(!gone.exists() && !path.is_symlink() && path.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rebuild_clears_stale_fill_marker_before_building_and_preserves_foreign_file() {
        let root = std::env::temp_dir().join(format!("talon_rebuild_fill_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let cfg_path = root.join("talonsearch.json");
        fs::write(&cfg_path, r#"{"data_dir":"data","indexes":{"products":{}}}"#).unwrap();
        let cfg = Config::load(&cfg_path).unwrap();
        let idx = cfg.index("products").unwrap();
        let fill_marker = db::fill_file(&cfg.data_dir, &idx.name);

        // Seed an initial index so rebuild replaces an existing index directory.
        let eng = cfg.open(idx).unwrap();
        eng.upsert(vec![DocInput { id: 1, title: "old".into(), ..DocInput::default() }]).unwrap();
        drop(eng);

        // A staging-creation failure (with `data_dir` still writable so `forget_position` WOULD
        // succeed if called too early) must preserve the live index's valid `.fill` marker and
        // never invoke `fill`.
        let valid_marker = "0123456789abcdef fedcba9876543210";
        fs::write(&fill_marker, valid_marker).unwrap();
        let next = cfg.data_dir.join(format!(".{}.rebuild", idx.name));
        let blocker = talonsearch_core::previous_dir(&next).unwrap();
        fs::create_dir_all(&blocker).unwrap();
        fs::write(blocker.join("manifest.json"), "{}").unwrap();
        let mut fill_called = false;
        let err = rebuild(&cfg, idx, false, |_| {
            fill_called = true;
            Ok(SyncReport { written: 1, ..SyncReport::default() })
        })
        .expect_err("expected create_successor to fail via refuse_set_aside");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(err.to_string().contains("stopped halfway"), "{err}");
        assert!(!fill_called, "fill must not run when staging creation fails");
        assert_eq!(
            fs::read_to_string(&fill_marker).unwrap(),
            valid_marker,
            "staging failure must preserve the live index's .fill marker"
        );
        fs::remove_dir_all(&blocker).unwrap();
        let _ = fs::remove_dir_all(&next);

        // Stale markers written by `serve` (position, position + OID, and unfinished) must be
        // removed AFTER staging succeeds and BEFORE the rebuild fill callback runs.
        for stale in [
            "0123456789abcdef fedcba9876543210",
            "0123456789abcdef fedcba9876543210 16384",
            "unfinished",
        ] {
            fs::write(&fill_marker, stale).unwrap();
            assert!(fill_marker.exists());
            let mut existed_during_fill = true;
            rebuild(&cfg, idx, false, |eng| {
                existed_during_fill = fill_marker.exists();
                eng.upsert(vec![DocInput { id: 2, title: "rebuilt".into(), ..DocInput::default() }])
                    .map(|_| SyncReport { written: 1, ..SyncReport::default() })
            })
            .unwrap();
            assert!(!existed_during_fill, "stale marker `{stale}` was still present during fill");
            assert!(!fill_marker.exists(), "stale marker `{stale}` survived rebuild");
        }

        // Unrelated foreign files sharing the `.fill` or `.compare-stale` names are not removed.
        let compare_stale_marker = db::compare_stale_file(&cfg.data_dir, &idx.name);
        fs::write(&fill_marker, "someone else's note").unwrap();
        fs::write(&compare_stale_marker, "someone else's compare note").unwrap();
        rebuild(&cfg, idx, false, |eng| {
            eng.upsert(vec![DocInput { id: 3, title: "again".into(), ..DocInput::default() }])
                .map(|_| SyncReport { written: 1, ..SyncReport::default() })
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&fill_marker).unwrap(), "someone else's note");
        assert_eq!(
            fs::read_to_string(&compare_stale_marker).unwrap(),
            "someone else's compare note"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn switching_from_cdc_to_timer_clears_source_lsn_and_ordinary_reopen_omits_health() {
        let dir =
            std::env::temp_dir().join(format!("talon_cli_mode_switch_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let eng =
            TalonEngine::create_empty(&dir, talonsearch_core::IndexSchema::default()).unwrap();
        eng.mark_complete("rows_a").unwrap();
        eng.set_writer_health(
            WriterHealthState::Ready,
            1_700_000_000_000,
            1_700_000_000_000,
            0xABCD,
        );
        drop(eng);

        // Ordinary reopen clears previous CDC health completely.
        let ordinary = TalonEngine::open(&dir).unwrap();
        assert_eq!(ordinary.writer_health(), None);
        drop(ordinary);

        // Restarting serve never restores stale session progress: starts at (0, 0) until stream/sync confirms.
        let eng = Arc::new(TalonEngine::open(&dir).unwrap());
        publish_initial_health(&eng, "rows_a", false);
        let init = eng.writer_health().unwrap();
        assert_eq!(init.state, WriterHealthState::Stale);
        assert_eq!(init.source_lsn, 0);
        assert_eq!(init.last_sync_ms, 0);

        let src: Source = serde_json::from_value(
            json!({"url": "postgres://u@127.0.0.1:1/d", "table": "t", "every": "1m"}),
        )
        .unwrap();
        let item = LiveIndex {
            name: "p".into(),
            source: src,
            engine: Arc::new(OnceLock::from(Arc::clone(&eng))),
            rows_id: "rows_a".into(),
            publication: String::new(),
            stale: Arc::new(AtomicBool::new(true)),
            stream_stale: Arc::new(AtomicBool::new(true)),
            comparison_stale: Arc::new(AtomicBool::new(false)),
            skipped: SkippedRows::default(),
        };
        // Even if a prior CDC cursor were present in memory, timer publish resets source_lsn to 0.
        eng.set_writer_health(WriterHealthState::Ready, 100, 100, 0xDEAD_BEEF);
        item.publish_timer_health(WriterHealthState::Ready, true);
        let timer_h = eng.writer_health().unwrap();
        assert_eq!(timer_h.state, WriterHealthState::Ready);
        assert_eq!(timer_h.source_lsn, 0);
        assert!(timer_h.last_sync_ms > 0);

        drop((item, eng));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restarting_after_failed_comparison_stays_stale_through_stream_acceptance_until_reconciled() {
        use std::sync::atomic::Ordering;

        let root =
            std::env::temp_dir().join(format!("talon_cli_cmp_restart_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let idx_dir = root.join("q");
        let eng =
            TalonEngine::create_empty(&idx_dir, talonsearch_core::IndexSchema::default()).unwrap();
        eng.mark_complete("rows_q").unwrap();
        db::mark_comparison_stale_file(&root, "q", "rows_q").unwrap();
        drop(eng);

        // Simulate a fresh serve restart reading the persisted comparison-stale marker.
        let eng = Arc::new(TalonEngine::open(&idx_dir).unwrap());
        let comparison_stale = db::has_comparison_stale(&root, "q", "rows_q");
        assert!(comparison_stale);
        let stale = Arc::new(AtomicBool::new(true));
        let src: Source = serde_json::from_value(
            json!({"url": "postgres://u@127.0.0.1:1/d", "query": "SELECT 1", "follow": {"t": "id"}}),
        )
        .unwrap();
        let item = LiveIndex {
            name: "q".into(),
            source: src,
            engine: Arc::new(OnceLock::from(Arc::clone(&eng))),
            rows_id: "rows_q".into(),
            publication: String::new(),
            stale: Arc::clone(&stale),
            stream_stale: Arc::new(AtomicBool::new(true)),
            comparison_stale: Arc::new(AtomicBool::new(comparison_stale)),
            skipped: SkippedRows::default(),
        };
        publish_initial_health(&eng, "rows_q", comparison_stale);

        // Stream acceptance clears stream_stale, but BOTH state.shm and HTTP stale remain stale.
        eng.record_stream_health(true, WriterHealthState::Ready, now_unix_ms(), false, Some(0x400));
        item.mark_stream_ready();
        let after_accept = eng.writer_health().unwrap();
        assert_eq!(after_accept.state, WriterHealthState::Stale);
        assert_eq!(after_accept.source_lsn, 0x400);
        assert!(
            stale.load(Ordering::Relaxed),
            "HTTP health must stay stale until comparison succeeds"
        );

        // Once reconciliation succeeds, the marker is removed and both shared-memory and HTTP health turn ready.
        db::clear_comparison_stale_file(&root, "q").unwrap();
        item.publish_comparison_health(true);
        assert!(!db::has_comparison_stale(&root, "q", "rows_q"));
        let after_cmp = eng.writer_health().unwrap();
        assert_eq!(after_cmp.state, WriterHealthState::Ready);
        assert!(after_cmp.last_sync_ms > 0);
        assert!(!stale.load(Ordering::Relaxed));

        drop((item, eng));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn write_scored_ids_json_streams_in_bounded_pieces() {
        let dir = std::env::temp_dir().join(format!("talon_cli_scored_ids_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: talonsearch_core::IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "id": "text_id", "title": "title" }
        }))
        .unwrap();
        let eng = TalonEngine::open_or_create(&dir, schema).unwrap();
        let docs: Vec<_> = (0..40)
            .map(|i| serde_json::json!({ "id": format!("item-{i:03}"), "title": format!("mug {i}") }))
            .collect();
        let parsed = eng.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
        eng.upsert_batch_live(parsed).unwrap();
        let req = talonsearch_core::parser::parse_query("mug", 20);
        let mut found = eng.search_ids_scored(&req, None).unwrap();
        let mut out = Vec::new();
        write_scored_ids_json(&mut found, &mut out, 128).unwrap();
        assert!(out.ends_with(b"\n"));
        let answer: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(answer["total_hits"], 40);
        assert_eq!(answer["ids"].as_array().unwrap().len(), 40);
        assert_eq!(answer["scores"].as_array().unwrap().len(), 40);
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cmd_bundle_is_create_only_and_refuses_existing_or_source_index_paths() {
        let dir = std::env::temp_dir().join(format!("talon_cli_bundle_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let idx_dir = dir.join("docs");
        let eng =
            TalonEngine::create_empty(&idx_dir, talonsearch_core::IndexSchema::default()).unwrap();
        eng.upsert_batch_live(vec![
            DocInput {
                id: 1,
                title: "Pre-built browser bundle".into(),
                body: "Zero re-indexing on page load".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 2,
                title: "Static site guide".into(),
                body: "Ship a single compact .tsb file".into(),
                ..DocInput::default()
            },
        ])
        .unwrap();
        drop(eng);

        let out_file = dir.join("index.tsb");
        let cfg = dir.join("missing-talonsearch.json");

        // Positional output path.
        let args = Args::default();
        cmd_bundle(
            &args,
            &cfg,
            &[idx_dir.to_string_lossy().into_owned(), out_file.to_string_lossy().into_owned()],
        )
        .unwrap();
        assert!(out_file.is_file());
        let original = fs::read(&out_file).unwrap();

        // Refuses to overwrite an existing file (create-only).
        let err = cmd_bundle(
            &args,
            &cfg,
            &[idx_dir.to_string_lossy().into_owned(), out_file.to_string_lossy().into_owned()],
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(fs::read(&out_file).unwrap(), original);

        // Succeeds via --out to a brand-new file.
        let out_file2 = dir.join("index-2.tsb");
        let args_out =
            Args { out: Some(out_file2.to_string_lossy().into_owned()), ..Args::default() };
        cmd_bundle(&args_out, &cfg, &[idx_dir.to_string_lossy().into_owned()]).unwrap();
        assert!(out_file2.is_file());

        // Refuses writing inside the source index directory (e.g. l0.wal or a new file inside it).
        for bad in [idx_dir.join("l0.wal"), idx_dir.join("nested.tsb")] {
            let err = cmd_bundle(
                &args,
                &cfg,
                &[idx_dir.to_string_lossy().into_owned(), bad.to_string_lossy().into_owned()],
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad:?}: {err}");
        }

        // Refuses giving both positional and --out.
        assert!(cmd_bundle(
            &args_out,
            &cfg,
            &[idx_dir.to_string_lossy().into_owned(), out_file2.to_string_lossy().into_owned()],
        )
        .is_err());

        // Verify the produced file opens cleanly and searches accurately.
        let loaded = TalonEngine::from_bundle(fs::read(&out_file2).unwrap()).unwrap();
        assert_eq!(loaded.sizes().documents, 2);
        let hits = loaded.search_parsed("bundle", 5).unwrap().hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cmd_bundle_refuses_named_index_when_config_marks_field_private_or_changes_settings() {
        let root =
            std::env::temp_dir().join(format!("talon_cli_bundle_cfg_priv_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("data")).unwrap();

        let cfg_path = root.join("talonsearch.json");
        fs::write(
            &cfg_path,
            br#"{
                "data_dir": "data",
                "indexes": {
                    "notes": {
                        "fields": { "title": "title", "secret": "text" }
                    }
                }
            }"#,
        )
        .unwrap();

        // Build the named index while `secret` is still `text`.
        let cfg = Config::load(&cfg_path).unwrap();
        let idx = cfg.index("notes").unwrap();
        let eng = cfg.open(idx).unwrap();
        let docs = eng
            .mapper()
            .parse_docs(br#"[{"id":1,"title":"Public note","secret":"classified_note_token"}]"#)
            .unwrap();
        eng.upsert_batch_live(docs).unwrap();
        eng.compact(1).unwrap();
        drop(eng);

        // Named bundle export succeeds while config matches the built public schema.
        let args = Args { config: Some(cfg_path.clone()), ..Args::default() };
        let initial_bundle = root.join("initial.tsb");
        cmd_bundle(
            &args,
            &cfg_path,
            &["notes".to_owned(), initial_bundle.to_string_lossy().into_owned()],
        )
        .unwrap();
        assert!(initial_bundle.is_file());

        // Change `secret` from `text` to `private` in config WITHOUT rebuilding the index.
        fs::write(
            &cfg_path,
            br#"{
                "data_dir": "data",
                "indexes": {
                    "notes": {
                        "fields": { "title": "title", "secret": "private" }
                    }
                }
            }"#,
        )
        .unwrap();
        let private_bundle = root.join("must_not_publish_private.tsb");
        let err = cmd_bundle(
            &args,
            &cfg_path,
            &["notes".to_owned(), private_bundle.to_string_lossy().into_owned()],
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        assert!(err.to_string().contains("private"), "{err}");
        assert!(!private_bundle.exists());

        // Removing `secret` from config without rebuilding also refuses bundling the stale snapshot.
        fs::write(
            &cfg_path,
            br#"{
                "data_dir": "data",
                "indexes": {
                    "notes": {
                        "fields": { "title": "title" }
                    }
                }
            }"#,
        )
        .unwrap();
        let drift_bundle = root.join("must_not_publish_drift.tsb");
        let err = cmd_bundle(
            &args,
            &cfg_path,
            &["notes".to_owned(), drift_bundle.to_string_lossy().into_owned()],
        )
        .unwrap_err();
        assert!(err.to_string().contains("fields"), "{err}");
        assert!(!drift_bundle.exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cmd_bundle_propagates_config_load_error_for_bare_index_name_but_allows_explicit_dir_path() {
        let root =
            std::env::temp_dir().join(format!("talon_cli_bundle_cfg_err_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        assert!(!is_explicit_dir_arg("notes"));
        assert!(is_explicit_dir_arg("./notes"));
        assert!(is_explicit_dir_arg("sub/notes"));
        assert!(is_explicit_dir_arg("/tmp/notes"));
        assert!(is_explicit_dir_arg("."));
        assert!(is_explicit_dir_arg(".."));

        // Build `root/notes` with `data_dir: "."` while `secret` is still `text`.
        let cfg_path = root.join("talonsearch.json");
        fs::write(
            &cfg_path,
            br#"{
                "data_dir": ".",
                "indexes": {
                    "notes": {
                        "fields": { "title": "title", "secret": "text" }
                    }
                }
            }"#,
        )
        .unwrap();
        let cfg = Config::load(&cfg_path).unwrap();
        let idx = cfg.index("notes").unwrap();
        let eng = cfg.open(idx).unwrap();
        let docs = eng
            .mapper()
            .parse_docs(br#"[{"id":1,"title":"Public note","secret":"classified_note_token"}]"#)
            .unwrap();
        eng.upsert_batch_live(docs).unwrap();
        eng.compact(1).unwrap();
        drop(eng);

        // Now mark `secret` as `private` and add an unset env var in `http` so `Config::load`
        // fails, without passing `--config`.
        fs::write(
            &cfg_path,
            br#"{
                "data_dir": ".",
                "http": "${MISSING_HTTP_VAR}",
                "indexes": {
                    "notes": {
                        "fields": { "title": "title", "secret": "private" }
                    }
                }
            }"#,
        )
        .unwrap();

        let args = Args::default();
        let err =
            cmd_bundle_in(&args, &cfg_path, &["notes".to_owned(), "site.tsb".to_owned()], &root)
                .unwrap_err();
        assert!(err.to_string().contains("MISSING_HTTP_VAR"), "{err}");
        assert!(!root.join("site.tsb").exists());

        // An explicit directory path (`./notes`) bypasses `talonsearch.json` and exports directly.
        cmd_bundle_in(&args, &cfg_path, &["./notes".to_owned(), "explicit.tsb".to_owned()], &root)
            .unwrap();
        assert!(root.join("explicit.tsb").is_file());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cmd_bundle_enforces_config_for_case_variant_and_same_dir_bare_names() {
        let root = std::env::temp_dir()
            .join(format!("talon_cli_bundle_case_alias_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let cfg_path = root.join("talonsearch.json");
        fs::write(
            &cfg_path,
            br#"{
                "data_dir": ".",
                "indexes": {
                    "notes": {
                        "fields": { "title": "title", "secret": "text" }
                    }
                }
            }"#,
        )
        .unwrap();
        let cfg = Config::load(&cfg_path).unwrap();
        let idx = cfg.index("notes").unwrap();
        let eng = cfg.open(idx).unwrap();
        let docs = eng
            .mapper()
            .parse_docs(br#"[{"id":1,"title":"Public note","secret":"classified_token"}]"#)
            .unwrap();
        eng.upsert_batch_live(docs).unwrap();
        eng.compact(1).unwrap();
        drop(eng);

        // Simulate both a case-variant bare directory (`Notes`) and a same-directory symlink
        // (`notes_alias -> notes`) alongside `notes` in CWD. On a case-insensitive filesystem
        // `Notes` already resolves to the `notes` directory itself, so no case-variant alias
        // can exist there (creating one fails with AlreadyExists); the bare-name assertions
        // below still apply, because `index_dir_with_config_in` binds by canonical path and
        // `Notes` canonicalizes to the configured dir with or without the alias symlink.
        #[cfg(unix)]
        {
            if !root.join("NOTES").exists() {
                std::os::unix::fs::symlink(root.join("notes"), root.join("Notes")).unwrap();
            }
            std::os::unix::fs::symlink(root.join("notes"), root.join("notes_alias")).unwrap();
        }
        #[cfg(not(unix))]
        {
            let _ = root.join("Notes");
        }

        // Update config to mark `secret` as `private` without rebuilding.
        fs::write(
            &cfg_path,
            br#"{
                "data_dir": ".",
                "indexes": {
                    "notes": {
                        "fields": { "title": "title", "secret": "private" }
                    }
                }
            }"#,
        )
        .unwrap();

        let args = Args::default();
        let err = cmd_bundle_in(
            &args,
            &cfg_path,
            &["Notes".to_owned(), "case_private.tsb".to_owned()],
            &root,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        assert!(err.to_string().contains("private"), "{err}");
        assert!(!root.join("case_private.tsb").exists());

        // So does the path of the folder, when the config is named too.
        let named = Args { config: Some(cfg_path.clone()), ..Args::default() };
        let words = ["./notes".to_owned(), "path_private.tsb".to_owned()];
        let err = cmd_bundle_in(&named, &cfg_path, &words, &root).unwrap_err();
        assert!(err.to_string().contains("private"), "{err}");
        assert!(!root.join("path_private.tsb").exists());

        #[cfg(unix)]
        {
            let err = cmd_bundle_in(
                &args,
                &cfg_path,
                &["notes_alias".to_owned(), "alias_private.tsb".to_owned()],
                &root,
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
            assert!(err.to_string().contains("private"), "{err}");
            assert!(!root.join("alias_private.tsb").exists());
        }

        // Also enforce schema-drift rejection (removing `secret` without rebuilding).
        fs::write(
            &cfg_path,
            br#"{
                "data_dir": ".",
                "indexes": {
                    "notes": {
                        "fields": { "title": "title" }
                    }
                }
            }"#,
        )
        .unwrap();
        let err = cmd_bundle_in(
            &args,
            &cfg_path,
            &["Notes".to_owned(), "case_drift.tsb".to_owned()],
            &root,
        )
        .unwrap_err();
        assert!(err.to_string().contains("fields"), "{err}");
        assert!(!root.join("case_drift.tsb").exists());

        // Explicit directory path (`./Notes`) still exports directly.
        cmd_bundle_in(
            &args,
            &cfg_path,
            &["./Notes".to_owned(), "explicit_case.tsb".to_owned()],
            &root,
        )
        .unwrap();
        assert!(root.join("explicit_case.tsb").is_file());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn bare_distinct_case_variant_dir_does_not_substitute_configured_index() {
        let root =
            std::env::temp_dir().join(format!("talon_cli_distinct_case_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("data")).unwrap();

        let cfg_path = root.join("talonsearch.json");
        fs::write(
            &cfg_path,
            br#"{
                "data_dir": "data",
                "indexes": {
                    "notes": {
                        "fields": { "title": "title", "body": "text" }
                    }
                }
            }"#,
        )
        .unwrap();

        // Build configured `data/notes` with doc id 100.
        let cfg = Config::load(&cfg_path).unwrap();
        let idx = cfg.index("notes").unwrap();
        let configured_eng = cfg.open(idx).unwrap();
        let docs = configured_eng
            .mapper()
            .parse_docs(br#"[{"id":100,"title":"Configured data notes","body":"from data/notes"}]"#)
            .unwrap();
        configured_eng.upsert_batch_live(docs).unwrap();
        configured_eng.compact(1).unwrap();
        drop(configured_eng);

        // Build a physically distinct standalone directory `Notes` in `root` with doc id 200.
        let standalone_dir = root.join("Notes");
        let standalone_eng =
            TalonEngine::create_empty(&standalone_dir, talonsearch_core::IndexSchema::default())
                .unwrap();
        standalone_eng
            .upsert_live(DocInput {
                id: 200,
                title: "Standalone Notes dir".into(),
                body: "from standalone Notes".into(),
                ..DocInput::default()
            })
            .unwrap();
        standalone_eng.compact(1).unwrap();
        drop(standalone_eng);

        // Confirm `Notes` and `data/notes` are physically distinct directories.
        assert_ne!(
            fs::canonicalize(&standalone_dir).unwrap(),
            fs::canonicalize(root.join("data/notes")).unwrap()
        );

        // `index_dir_with_config_in` (used by both `export` and `bundle`) must resolve bare
        // `Notes` to the standalone `Notes` directory, NOT silently substitute `data/notes`.
        let args = Args::default();
        let (resolved, resolved_cfg) =
            index_dir_with_config_in(&args, &cfg_path, "Notes", &root).unwrap();
        assert!(resolved_cfg.is_none(), "distinct directory must not bind to `data/notes`");
        assert_eq!(
            fs::canonicalize(&resolved).unwrap(),
            fs::canonicalize(&standalone_dir).unwrap()
        );

        // `cmd_bundle_in` on bare `Notes` exports doc 200 (not doc 100 from `data/notes`).
        cmd_bundle_in(&args, &cfg_path, &["Notes".to_owned(), "standalone.tsb".to_owned()], &root)
            .unwrap();
        let loaded =
            TalonEngine::from_bundle(fs::read(root.join("standalone.tsb")).unwrap()).unwrap();
        assert!(loaded.get_doc(200).unwrap().is_some());
        assert!(loaded.get_doc(100).unwrap().is_none());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn index_site_validates_required_and_conflicting_options() {
        let dir = "site".to_owned();
        let err = cmd_index_site(&Args::default(), std::slice::from_ref(&dir)).unwrap_err();
        assert!(err.to_string().contains("--out"));

        let both = Args { out: Some("out".to_owned()), json: true, ..Args::default() };
        let err = cmd_index_site(&both, std::slice::from_ref(&dir)).unwrap_err();
        assert!(err.to_string().contains("--json"));

        let bad_lang = Args {
            out: Some("out".to_owned()),
            language: Some("klingon".to_owned()),
            ..Args::default()
        };
        let err = cmd_index_site(&bad_lang, &[dir]).unwrap_err();
        assert!(err.to_string().contains("--language"));
    }
}
