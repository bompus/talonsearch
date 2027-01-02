//! HTTP/1.1 server for TalonSearch indexes, used by `talonsearchd` and `talonsearch serve`.

mod ids;
mod lists;
mod metrics;
mod place;
mod several;
mod sites;
#[cfg(test)]
mod slow;

pub use crate::ids::{parse_http_ids_body, parse_http_ids_body_with_scores};
use crate::lists::TooLong;
use crate::place::{Patient, Place};
pub use crate::sites::host_name;
use crate::sites::{Sender, Sites};

use crate::metrics::{SearchTimes, SlowLog};
use arc_swap::ArcSwap;
#[cfg(unix)]
use parking_lot::MutexGuard;
use parking_lot::{Condvar, Mutex};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, IoSlice, Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use talonsearch_core::doc::{CompleteRequest, FilterSpec, SearchRequest};
use talonsearch_core::freeze::lock_out_writers;
use talonsearch_core::own_file::open_or_create;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::segment::SegmentMeta;
use talonsearch_core::{
    default_threads, delete_index, is_answer_too_large, is_damaged, is_search_timeout,
    meant_option, push_number, read_asked, read_json, read_json_object, spelling_hint,
    write_answer, ArrivingBatch, CompleteBody, Deadline, DocMapper, DocPatch, DocRef, Mapped,
    SearchBody, SearchResponse, SyncReport, TalonEngine, DEFAULT_SEARCH_TIMEOUT_MS,
};

const MAX_HTTP_BODY_BYTES: usize = 64 * 1024 * 1024;
/// For requests that bring no documents. A list can take far more memory than its text.
/// A filter with 100,000 customers takes about 1 MiB, and 100,000 UUIDs take less than 4.
const MAX_QUESTION_BYTES: usize = 4 * 1024 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_MSEARCH_BATCH: usize = 128;
/// Documents that one call gets by their IDs.
const MAX_GET_DOCS: usize = 1000;
/// For the texts of an answer, which is in memory as a whole. One document alone can have more.
const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;
const GET_OPTIONS: &str = "q, limit, offset, need_exact_total, facets, sort, group_by, group_limit, weights, enable_proximity_boost, highlight, highlight_pre, highlight_post, highlight_escape_html, snippet_chars, include_docs, explain, profile, allow_typos, typed_words_first, suggest_spelling, strict_syntax, default_operator, prefix_last_term, include_private, search_timeout_ms";
const COMPLETE_OPTIONS: &str = "q, limit, include_private, search_timeout_ms";

fn has_option(options: &str, name: &str) -> bool {
    options.split(", ").any(|o| o == name)
}

const METRICS_TYPE: &str = "Content-Type: text/plain; version=0.0.4; charset=utf-8";
#[cfg(unix)]
const MAX_CONCURRENT_CONNS: usize = 10_000;
#[cfg(not(unix))]
const MAX_CONCURRENT_CONNS: usize = 1024;
const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// From the first byte of a request to the end of its headers.
const HEAD_TIMEOUT: Duration =
    if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(10) };
/// At least this much of a body has to come in each `BODY_WINDOW`, or the rest of it. That is about
/// 34 KiB a second, which leaves half an hour for the largest one.
const BODY_LEAST: usize = if cfg!(test) { 32 * 1024 } else { 512 * 1024 };
const BODY_WINDOW: Duration =
    if cfg!(test) { Duration::from_millis(500) } else { Duration::from_secs(15) };
/// Before a request. Some clients send one after a body.
const MAX_EMPTY_LINES: usize = 4;
/// For one write of a thread that sends nothing else.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a thread of the pool waits for a client before it gives up its place there.
const SHORT_WAIT: Duration = Duration::from_millis(100);
#[cfg(unix)]
const HOT_KEEPALIVE_TIMEOUT: Duration = Duration::from_millis(2);
const CONN_BUF_CAP: usize = 4 * 1024;

struct ConnGuard(Arc<AtomicUsize>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Identity of an on-disk physical index incarnation so `--read-only-live` detects when a
/// directory at the same path was deleted and recreated (e.g., blue/green index reuse).
#[derive(Clone, Copy, PartialEq, Eq)]
struct IndexIdentity {
    #[cfg(unix)]
    dir_id: (u64, u64),
    #[cfg(unix)]
    shm_id: (u64, u64),
    #[cfg(not(unix))]
    dir_created: Option<SystemTime>,
    #[cfg(not(unix))]
    shm_created: Option<SystemTime>,
}

impl IndexIdentity {
    fn of(dir: &Path) -> Option<Self> {
        let shm_meta = fs::symlink_metadata(dir.join("state.shm")).ok()?;
        let dir_meta = fs::symlink_metadata(dir).ok()?;
        Some(Self {
            #[cfg(unix)]
            dir_id: (dir_meta.dev(), dir_meta.ino()),
            #[cfg(unix)]
            shm_id: (shm_meta.dev(), shm_meta.ino()),
            #[cfg(not(unix))]
            dir_created: dir_meta.created().ok(),
            #[cfg(not(unix))]
            shm_created: shm_meta.created().ok(),
        })
    }
}

/// An open index and how long its searches took.
pub(crate) struct Served {
    engine: Arc<TalonEngine>,
    times: SearchTimes,
    /// `ManagedIndex::source`.
    source: Option<String>,
    /// What `TalonEngine::version` was, and since when.
    written: Mutex<((u64, u64), Instant)>,
    /// On-disk incarnation identity recorded when opened in `--read-only-live` mode.
    identity: Option<IndexIdentity>,
    /// Number of in-flight requests currently operating on this index and whether it is retiring
    /// for deletion, so `delete` and request entry are mutually exclusive.
    inflight: Mutex<InflightState>,
    drained: Condvar,
}

struct InflightState {
    active: usize,
    retiring: bool,
}

/// Guard marking an active request on a [`Served`] index.
pub(crate) struct InFlight(Arc<Served>);

impl InFlight {
    /// Enters an in-flight guard on `served`, returning `None` if `served` has already begun
    /// retiring for deletion.
    pub(crate) fn try_enter(served: Arc<Served>) -> Option<Self> {
        let mut state = served.inflight.lock();
        if state.retiring {
            return None;
        }
        state.active += 1;
        drop(state);
        Some(Self(served))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut state = self.0.inflight.lock();
        state.active -= 1;
        if state.active == 0 && state.retiring {
            self.0.drained.notify_all();
        }
    }
}

impl std::ops::Deref for InFlight {
    type Target = Served;

    fn deref(&self) -> &Served {
        &self.0
    }
}

/// After this time without a write, documents that are still in memory go to disk, where they need little of it.
/// Not sooner, as each time makes a small segment, which is merged later.
const REST_AFTER: Duration = Duration::from_secs(300);
/// Fewer are not worth it.
const REST_FROM_DOCS: usize = 1_000;

impl Served {
    fn new(engine: Arc<TalonEngine>) -> Arc<Self> {
        Self::with(engine, None)
    }

    /// Nothing while the index is built again.
    fn managed(m: &ManagedIndex) -> Option<Arc<Self>> {
        Some(Self::with(Arc::clone(m.engine.get()?), Some(m.source.clone())))
    }

    fn with(engine: Arc<TalonEngine>, source: Option<String>) -> Arc<Self> {
        Self::with_identity(engine, source, None)
    }

    fn with_identity(
        engine: Arc<TalonEngine>,
        source: Option<String>,
        identity: Option<IndexIdentity>,
    ) -> Arc<Self> {
        let written = Mutex::new((engine.version(), Instant::now()));
        Arc::new(Self {
            engine,
            times: SearchTimes::default(),
            source,
            written,
            identity,
            inflight: Mutex::new(InflightState { active: 0, retiring: false }),
            drained: Condvar::new(),
        })
    }

    fn retire_and_drain(&self) {
        let mut state = self.inflight.lock();
        state.retiring = true;
        while state.active > 0 {
            self.drained.wait(&mut state);
        }
    }

    /// Whether documents should go from memory to disk, as nothing was written for the time `after`. Only sees a
    /// write when it is called again after it.
    fn is_due(&self, after: Duration) -> bool {
        let version = self.engine.version();
        let mut written = self.written.lock();
        if written.0 != version {
            *written = (version, Instant::now());
        }
        written.1.elapsed() >= after
            && !self.engine.is_read_only()
            && self.engine.l0_len() >= REST_FROM_DOCS
    }

    /// Whether the index still has to get all that its source has. Until then it may hold part of
    /// that, or what another source had.
    fn is_filling(&self) -> bool {
        self.source.as_deref().is_some_and(|s| !self.engine.is_complete(s))
    }
}

impl std::ops::Deref for Served {
    type Target = TalonEngine;

    fn deref(&self) -> &TalonEngine {
        &self.engine
    }
}

/// Why an index that is there cannot be searched: an earlier version made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outdated {
    /// It is built again now, or after another one.
    Upgrading,
    /// This server only reads, and the program that writes it has not built it again yet.
    WaitsForWriter,
    Failed,
}

#[derive(Clone, Default)]
struct Catalog {
    indexes: FxHashMap<String, Arc<Served>>,
    aliases: BTreeMap<String, String>,
}

impl Catalog {
    fn resolve_name<'a>(&'a self, name: &'a str) -> &'a str {
        self.aliases.get(name).map_or(name, String::as_str)
    }
}

const ALIASES_FILE: &str = "aliases.json";
const ALIASES_LOCK: &str = "aliases.lock";

#[derive(Debug)]
enum DeleteError {
    Conflict(&'static str, String),
    Io(std::io::Error),
}

impl From<std::io::Error> for DeleteError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Acquires the single-writer exclusive OS lock (`aliases.lock`) for `data_dir` without blocking.
/// Fails with `WouldBlock` when another writable `talonsearchd` or `talonsearch serve` already
/// owns `data_dir`.
pub fn acquire_writer_lock(data_dir: &Path) -> std::io::Result<fs::File> {
    fs::create_dir_all(data_dir)?;
    let lock = open_or_create(&data_dir.join(ALIASES_LOCK))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(fs::TryLockError::WouldBlock) => Err(std::io::Error::new(
            ErrorKind::WouldBlock,
            format!(
                "data directory '{}' is already open by another writable talonsearchd process; use --read-only-live for concurrent readers",
                data_dir.display()
            ),
        )),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Whether `path/writer.lock` is currently held by an active writer (such as an in-progress native
/// build between `claim_new` and publishing `manifest.json`).
fn is_writer_locked(path: &Path) -> bool {
    let lock_path = path.join("writer.lock");
    let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(_) => true,
    }
}

fn is_active_physical_dir(path: &Path) -> bool {
    path.join("manifest.json").exists() || is_writer_locked(path)
}

/// Whether `data_dir/<name>` looks like an on-disk physical index directory.
fn has_physical_dir(data_dir: &Path, name: &str) -> bool {
    is_valid_index_name(name) && data_dir.join(name).join("manifest.json").exists()
}

/// Whether `data_dir` contains a physical index directory whose on-disk entry name matches `name`
/// with exact spelling (preventing case-insensitive filesystems from opening `products/` under a
/// differently-cased alias target like `PRODUCTS`).
fn has_exact_physical_dir(data_dir: &Path, name: &str) -> bool {
    if !has_physical_dir(data_dir, name) {
        return false;
    }
    fs::read_dir(data_dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry.file_name().to_str() == Some(name)
                && entry.path().is_dir()
                && entry.path().join("manifest.json").exists()
        })
    })
}

/// Returns the name of any on-disk physical index directory, active native build holding
/// `writer.lock`, or CLI set-aside `.<other>.previous` directory that matches `name`
/// case-insensitively in ASCII with a different spelling.
fn find_other_case_physical_dir(data_dir: &Path, name: &str) -> Option<String> {
    if !is_valid_index_name(name) {
        return None;
    }
    let entries = fs::read_dir(data_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(entry_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if entry_name.eq_ignore_ascii_case(name)
            && entry_name != name
            && is_active_physical_dir(&path)
        {
            return Some(entry_name.to_owned());
        }
        if let Some(stem) = entry_name.strip_prefix('.').and_then(|s| s.strip_suffix(".previous")) {
            if stem.eq_ignore_ascii_case(name)
                && stem != name
                && path.join("manifest.json").exists()
            {
                return Some(stem.to_owned());
            }
        }
    }
    None
}

/// Case-insensitive ASCII check for whether any physical index directory, active native build
/// holding `writer.lock`, or CLI set-aside `.<name>.previous` recovery directory matching `name`
/// exists on disk, so alias/index collision guards behave identically across case-sensitive and
/// case-insensitive filesystems.
fn has_physical_dir_ci(data_dir: &Path, name: &str) -> bool {
    if !is_valid_index_name(name) {
        return false;
    }
    let prev_name = format!(".{name}.previous");
    if is_active_physical_dir(&data_dir.join(name))
        || data_dir.join(&prev_name).join("manifest.json").exists()
    {
        return true;
    }
    let Ok(entries) = fs::read_dir(data_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(entry_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if entry_name.eq_ignore_ascii_case(name) && is_active_physical_dir(&path) {
            return true;
        }
        if entry_name
            .strip_prefix('.')
            .and_then(|s| s.strip_suffix(".previous"))
            .is_some_and(|stem| stem.eq_ignore_ascii_case(name))
            && path.join("manifest.json").exists()
        {
            return true;
        }
    }
    false
}

/// Finds an alias entry matching `name` case-insensitively (ASCII).
fn find_alias_ci<'a>(
    aliases: &'a BTreeMap<String, String>,
    name: &str,
) -> Option<(&'a str, &'a str)> {
    aliases
        .iter()
        .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
        .map(|(alias, target)| (alias.as_str(), target.as_str()))
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum AliasLoadPhase {
    BeforeRead,
    AfterRead,
}

#[cfg(test)]
type AliasLoadHook = Box<dyn FnMut(AliasLoadPhase) -> std::io::Result<()>>;

#[cfg(test)]
thread_local! {
    static ON_ALIAS_LOAD: std::cell::RefCell<Option<AliasLoadHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Opens a physical index in `--read-only-live` mode while capturing its on-disk incarnation
/// identity so later catalog refreshes detect delete-and-recreate reuse at the same path.
fn open_read_only_served(path: &Path) -> std::io::Result<Arc<Served>> {
    let before = IndexIdentity::of(path);
    let eng = TalonEngine::open_read_only_live(path)?;
    let after = IndexIdentity::of(path);
    let (eng, identity) = if before == after {
        (eng, before)
    } else {
        (TalonEngine::open_read_only_live(path)?, after)
    };
    Ok(Served::with_identity(Arc::new(eng), None, identity))
}

/// Fails with `AlreadyExists` if `name` collides (case-insensitively in ASCII) with a persisted
/// alias key or differently-cased alias target in `data_dir/aliases.json`. Used by CLI entry
/// points (`talonsearch serve`, `import`, `sync`, `restore`, `recover`) before creating or
/// installing a physical index directory.
pub fn check_alias_collision(data_dir: &Path, name: &str) -> std::io::Result<()> {
    talonsearch_core::check_persisted_alias_name(data_dir, name)
}

/// Reads the raw JSON object stored in `<data_dir>/aliases.json` (or empty map when missing).
fn read_raw_aliases(data_dir: &Path) -> std::io::Result<BTreeMap<String, String>> {
    let path = data_dir.join(ALIASES_FILE);
    let raw = match talonsearch_core::own_file::read_regular(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e),
    };
    let obj = read_json_object(&raw).map_err(|e| {
        std::io::Error::new(ErrorKind::InvalidData, format!("invalid {ALIASES_FILE}: {e}"))
    })?;
    serde_json::from_value(Value::Object(obj)).map_err(|e| {
        std::io::Error::new(ErrorKind::InvalidData, format!("invalid {ALIASES_FILE}: {e}"))
    })
}

fn load_aliases(
    data_dir: &Path,
    indexes: &FxHashMap<String, Arc<Served>>,
    damaged: &FxHashMap<String, String>,
    outdated: &BTreeMap<String, Outdated>,
    unavailable: &FxHashMap<String, String>,
    reject_collisions: bool,
) -> std::io::Result<BTreeMap<String, String>> {
    #[cfg(test)]
    ON_ALIAS_LOAD.with(|cell| {
        if let Some(hook) = cell.borrow_mut().as_mut() {
            hook(AliasLoadPhase::BeforeRead)
        } else {
            Ok(())
        }
    })?;
    let parsed = read_raw_aliases(data_dir)?;
    #[cfg(test)]
    ON_ALIAS_LOAD.with(|cell| {
        if let Some(hook) = cell.borrow_mut().as_mut() {
            hook(AliasLoadPhase::AfterRead)
        } else {
            Ok(())
        }
    })?;
    let mut physical_lower: FxHashSet<String> = indexes
        .keys()
        .chain(damaged.keys())
        .chain(outdated.keys())
        .chain(unavailable.keys())
        .map(|k| k.to_ascii_lowercase())
        .collect();
    if let Ok(entries) = fs::read_dir(data_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let stem =
                name.strip_prefix('.').and_then(|s| s.strip_suffix(".previous")).unwrap_or(name);
            if is_valid_index_name(stem) && path.join("manifest.json").exists() {
                physical_lower.insert(stem.to_ascii_lowercase());
            }
        }
    }
    let parsed_lower: FxHashSet<String> = parsed.keys().map(|k| k.to_ascii_lowercase()).collect();
    let mut seen_alias_lower: FxHashSet<String> = FxHashSet::default();
    let mut aliases = BTreeMap::new();
    for (alias, target) in &parsed {
        if !is_valid_index_name(alias) || !is_valid_index_name(target) {
            talonsearch_core::log!(
                "talonsearchd: skipping invalid alias entry '{alias}' -> '{target}' in {ALIASES_FILE}"
            );
            continue;
        }
        let alias_lower = alias.to_ascii_lowercase();
        if physical_lower.contains(&alias_lower) {
            let msg = format!(
                "persisted alias '{alias}' -> '{target}' collides with physical index '{alias}'; remove the conflicting alias or rename the physical index"
            );
            if reject_collisions {
                return Err(std::io::Error::new(ErrorKind::AlreadyExists, msg));
            }
            // During `--read-only-live` refresh, never drop a published alias to fall back to a
            // conflicting physical directory: keep the alias and hide the conflicting physical
            // directory from the live catalog instead.
            talonsearch_core::log!("talonsearchd: {msg}; keeping published alias and ignoring conflicting physical directory");
        }
        if !seen_alias_lower.insert(alias_lower) {
            let msg = format!(
                "persisted alias '{alias}' collides case-insensitively with another alias in {ALIASES_FILE}"
            );
            if reject_collisions {
                return Err(std::io::Error::new(ErrorKind::AlreadyExists, msg));
            }
            talonsearch_core::log!("talonsearchd: {msg}");
            continue;
        }
        if parsed_lower.contains(&target.to_ascii_lowercase()) {
            talonsearch_core::log!(
                "talonsearchd: skipping chained alias '{alias}' -> '{target}': target is also an alias"
            );
            continue;
        }
        if reject_collisions
            && !indexes.contains_key(target)
            && !damaged.contains_key(target)
            && !outdated.contains_key(target)
            && !unavailable.contains_key(target)
            && !has_physical_dir(data_dir, target)
        {
            talonsearch_core::log!(
                "talonsearchd: persisted alias '{alias}' -> '{target}' has no physical target index on disk; retaining mapping"
            );
        }
        aliases.insert(alias.clone(), target.clone());
    }
    Ok(aliases)
}

/// Atomically replaces `<data_dir>/aliases.json` via temp file + `sync_data` + `rename`.
/// Callers must publish the updated in-memory catalog immediately after this succeeds, before
/// calling `sync_aliases_dir`, so live state and disk never diverge if directory fsync fails.
fn replace_aliases_file(
    data_dir: &Path,
    aliases: &BTreeMap<String, String>,
) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(aliases)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let tmp = data_dir.join(format!("{ALIASES_FILE}.tmp"));
    let replaced = (|| {
        let mut f = talonsearch_core::own_file::create_anew(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_data()?;
        fs::rename(&tmp, data_dir.join(ALIASES_FILE))
    })();
    if replaced.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    replaced
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = fs::symlink_metadata(path).ok()?;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
struct LiveStamp {
    aliases_meta: Option<FileStamp>,
    dir_meta: Option<FileStamp>,
    #[cfg(not(unix))]
    aliases_raw: Option<Vec<u8>>,
}

impl LiveStamp {
    fn read(data_dir: &Path) -> Self {
        let aliases_path = data_dir.join(ALIASES_FILE);
        Self {
            aliases_meta: FileStamp::of(&aliases_path),
            dir_meta: FileStamp::of(data_dir),
            #[cfg(not(unix))]
            aliases_raw: talonsearch_core::own_file::read_regular(&aliases_path).ok(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RetryDirStamp {
    dir: Option<FileStamp>,
    manifest: Option<FileStamp>,
    shm: Option<FileStamp>,
}

impl RetryDirStamp {
    fn of(path: &Path) -> Self {
        Self {
            dir: FileStamp::of(path),
            manifest: FileStamp::of(&path.join("manifest.json")),
            shm: FileStamp::of(&path.join("state.shm")),
        }
    }
}

struct IndexRegistry {
    data_dir: PathBuf,
    allow_local_import: bool,
    read_only_live: bool,
    /// Exclusive OS lock held for the lifetime of a writable daemon so only one writable
    /// `talonsearchd` owns a `data_dir` at a time (`None` in `--read-only-live` mode).
    _writer_lock: Option<Arc<fs::File>>,
    managed: Vec<ManagedIndex>,
    /// Physical index names declared in the caller's config (including source-free indexes),
    /// reserved case-insensitively against HTTP alias creation so the config stays restartable.
    configured_names: Vec<String>,
    cors_origin: Option<String>,
    /// For TCP. No browser reaches a Unix socket.
    sites: Sites,
    catalog: ArcSwap<Catalog>,
    /// Why some of the indexes are not served: a file that opening them needs is damaged.
    damaged: Mutex<FxHashMap<String, String>>,
    outdated: Mutex<BTreeMap<String, Outdated>>,
    /// Physical index directories present on disk that could not be opened (e.g. locked by another writer).
    unavailable: Mutex<FxHashMap<String, String>>,
    /// Last observed `aliases.json` + `data_dir` metadata in `--read-only-live` mode.
    live_stamp: Mutex<Option<LiveStamp>>,
    /// Valid-named subdirectories seen in `data_dir` that are not yet open in `--read-only-live`
    /// mode (in-progress builds without `manifest.json`, or newly created/unopened indexes whose
    /// `state.shm` has not appeared yet), stamped so `/indexes` and `/health` retry as soon as
    /// their directory, `manifest.json`, or `state.shm` changes.
    pending_dirs: Mutex<FxHashMap<String, RetryDirStamp>>,
    /// Active HTTP sync sessions keyed by unpredictable 128-bit random tokens so an alias swap
    /// mid-sync never strands subsequent batches, commit, or abort calls, and raw engine IDs are
    /// never accepted over HTTP.
    syncs: Mutex<FxHashMap<String, SyncPin>>,
    /// Of searches over several indexes together.
    several: SearchTimes,
    slow: SlowLog,
    refused: AtomicU64,
    /// The most ms that a request may search, and what one gets that asks for none. 0 for no limit.
    search_timeout_ms: u64,
    mutate_lock: Mutex<()>,
    active_conns: Arc<AtomicUsize>,
    /// Large answers of `ids` under way.
    id_answers: Arc<AtomicUsize>,
    #[cfg(test)]
    fail_alias_sync_dir: AtomicBool,
    #[cfg(test)]
    before_upsert: Mutex<Option<UpsertHook>>,
    #[cfg(test)]
    before_enter: Mutex<Option<UpsertHook>>,
}

#[cfg(test)]
type UpsertHook = Box<dyn FnMut(&str) + Send>;

/// Has the documents of quiet indexes moved from memory to disk, one index at a time.
struct Rests {
    /// `REST_AFTER`, but for tests.
    after: Duration,
    next_look: Instant,
    /// The index that was last started with, until its work in the background has ended.
    current: Weak<Served>,
}

impl Rests {
    fn new(after: Duration) -> Self {
        Self { after, next_look: Instant::now() + after / 5, current: Weak::new() }
    }

    /// Call when the time that it returned has passed, or earlier.
    fn look(&mut self, reg: &IndexRegistry) -> Duration {
        let now = Instant::now();
        if now >= self.next_look {
            let mut is_working = self.current.upgrade().is_some_and(|served| served.is_working());
            // All are asked, as each has to see its writes.
            let cat = reg.catalog.load();
            let due: Vec<_> =
                cat.indexes.values().filter(|served| served.is_due(self.after)).collect();
            if let (false, Some(&first)) = (is_working, due.first()) {
                // Also when that fails, so that it does not stand in the way of the others.
                first.written.lock().1 = now;
                first.flush_soon();
                self.current = Arc::downgrade(first);
                is_working = true;
            }
            let rarely = self.after / 5;
            let soon = rarely.min(Duration::from_secs(1));
            self.next_look = now + if is_working { soon } else { rarely };
        }
        self.next_look.saturating_duration_since(Instant::now())
    }
}

impl IndexRegistry {
    #[cfg(test)]
    fn open(
        data_dir: PathBuf,
        allow_local_import: bool,
        read_only_live: bool,
        managed: Vec<ManagedIndex>,
        cors_origin: Option<String>,
        slow: SlowLog,
    ) -> std::io::Result<Self> {
        Self::open_with_writer_lock(
            data_dir,
            allow_local_import,
            read_only_live,
            managed,
            cors_origin,
            slow,
            None,
        )
    }

    fn open_with_writer_lock(
        data_dir: PathBuf,
        allow_local_import: bool,
        read_only_live: bool,
        managed: Vec<ManagedIndex>,
        cors_origin: Option<String>,
        slow: SlowLog,
        held_writer_lock: Option<Arc<fs::File>>,
    ) -> std::io::Result<Self> {
        const MAX_STARTUP_ATTEMPTS: usize = 3;
        fs::create_dir_all(&data_dir)?;
        let writer_lock = if read_only_live {
            None
        } else if let Some(lock) = held_writer_lock {
            Some(lock)
        } else {
            Some(Arc::new(acquire_writer_lock(&data_dir)?))
        };
        let max_attempts = if read_only_live { MAX_STARTUP_ATTEMPTS } else { 1 };
        let (map, damaged, outdated, unavailable, pending_dirs, aliases, live_stamp) = {
            let mut attempt = 0;
            loop {
                attempt += 1;
                let stamp_before = read_only_live.then(|| LiveStamp::read(&data_dir));
                let mut map: FxHashMap<String, Arc<Served>> = FxHashMap::default();
                let mut damaged = FxHashMap::default();
                let mut outdated = BTreeMap::new();
                let mut unavailable = FxHashMap::default();
                let mut pending_dirs = FxHashMap::default();
                for m in &managed {
                    let is_twice = Served::managed(m).map_or_else(
                        || outdated.insert(m.name.clone(), Outdated::Upgrading).is_some(),
                        |served| map.insert(m.name.clone(), served).is_some(),
                    );
                    if !is_valid_index_name(&m.name) || is_twice {
                        return Err(std::io::Error::new(
                            ErrorKind::InvalidInput,
                            format!("index name '{}' is invalid or used twice", m.name),
                        ));
                    }
                }
                for entry in fs::read_dir(&data_dir)? {
                    let entry = entry?;
                    let path = entry.path();
                    if path.is_dir() {
                        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                            continue;
                        };
                        if !is_valid_index_name(name) {
                            continue;
                        }
                        if !path.join("manifest.json").exists() {
                            if read_only_live {
                                pending_dirs.insert(name.to_owned(), RetryDirStamp::of(&path));
                            }
                            continue;
                        }
                        let is_known = map.contains_key(name) || outdated.contains_key(name);
                        if is_known {
                            continue;
                        }
                        if TalonEngine::is_outdated(&path).unwrap_or(false) {
                            let why = if read_only_live {
                                talonsearch_core::log!(
                                    "talonsearchd: index '{name}' was made by an earlier version, and this server only reads. The program that writes it has to build it again, or `talonsearch upgrade {}`; it can be searched here after that",
                                    talonsearch_core::quoted(&path)
                                );
                                Outdated::WaitsForWriter
                            } else {
                                Outdated::Upgrading
                            };
                            outdated.insert(name.to_owned(), why);
                            if read_only_live {
                                pending_dirs.insert(name.to_owned(), RetryDirStamp::of(&path));
                            }
                            continue;
                        }
                        let res = if read_only_live {
                            open_read_only_served(&path)
                        } else {
                            TalonEngine::open(&path).map(|eng| Served::new(Arc::new(eng)))
                        };
                        match res {
                            Ok(served) => {
                                map.insert(name.to_owned(), served);
                            }
                            Err(e) => {
                                talonsearch_core::log!(
                                    "talonsearchd: skipping index '{name}': {e}"
                                );
                                if is_damaged(&e) {
                                    damaged.insert(name.to_owned(), e.to_string());
                                } else {
                                    unavailable.insert(name.to_owned(), e.to_string());
                                }
                                if read_only_live {
                                    pending_dirs.insert(name.to_owned(), RetryDirStamp::of(&path));
                                }
                            }
                        }
                    }
                }
                match load_aliases(&data_dir, &map, &damaged, &outdated, &unavailable, true) {
                    Ok(aliases) => {
                        let live_stamp =
                            stamp_before.filter(|before| *before == LiveStamp::read(&data_dir));
                        break (
                            map,
                            damaged,
                            outdated,
                            unavailable,
                            pending_dirs,
                            aliases,
                            live_stamp,
                        );
                    }
                    Err(e)
                        if read_only_live
                            && e.kind() == ErrorKind::AlreadyExists
                            && attempt < max_attempts
                            && stamp_before.as_ref() != Some(&LiveStamp::read(&data_dir)) => {}
                    Err(e) => return Err(e),
                }
            }
        };
        Ok(Self {
            data_dir,
            allow_local_import,
            read_only_live,
            _writer_lock: writer_lock,
            managed,
            configured_names: Vec::new(),
            cors_origin,
            sites: Sites::default(),
            catalog: ArcSwap::from_pointee(Catalog { indexes: map, aliases }),
            damaged: Mutex::new(damaged),
            outdated: Mutex::new(outdated),
            unavailable: Mutex::new(unavailable),
            live_stamp: Mutex::new(live_stamp),
            pending_dirs: Mutex::new(pending_dirs),
            syncs: Mutex::new(FxHashMap::default()),
            several: SearchTimes::default(),
            slow,
            refused: AtomicU64::new(0),
            search_timeout_ms: DEFAULT_SEARCH_TIMEOUT_MS,
            mutate_lock: Mutex::new(()),
            active_conns: Arc::new(AtomicUsize::new(0)),
            id_answers: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            fail_alias_sync_dir: AtomicBool::new(false),
            #[cfg(test)]
            before_upsert: Mutex::new(None),
            #[cfg(test)]
            before_enter: Mutex::new(None),
        })
    }

    /// When a request that comes in now has to be answered, and how large the answer can be. All its searches
    /// share it.
    fn deadline(&self) -> Deadline {
        Deadline::after(self.search_timeout_ms).with_most_bytes(MAX_ANSWER_BYTES)
    }

    /// Answers one search, unless it could not be read.
    fn answer_search(
        &self,
        name: &str,
        index: &Served,
        asked: Result<SearchRequest, String>,
        mapper: &Arc<DocMapper>,
        out: &mut Vec<u8>,
    ) -> HttpReply {
        match asked {
            Ok(req) => {
                // A single hit may use the whole allowance. Facets can add a separate charge.
                let deadline = if req.need_facets
                    || !req.facets.is_empty()
                    || ((req.limit > 1 || req.group_by.as_ref().is_some_and(|g| g.limit > 1))
                        && (req.include_docs
                            || req.explain
                            || req.query.highlights()
                            || mapper.has_string_ids()))
                {
                    self.deadline()
                } else {
                    Deadline::after(self.search_timeout_ms)
                };
                let req = SearchRequest { deadline: Some(deadline), ..req };
                let found = self.search_with(|req| index.search(req), name, index, &req);
                write_found(self, out, found, mapper)
            }
            Err(msg) => {
                write_json_err(out, "invalid_query", &msg);
                refuse(self)
            }
        }
    }

    fn search_with(
        &self,
        search: impl Fn(&SearchRequest) -> std::io::Result<SearchResponse>,
        name: &str,
        index: &Served,
        req: &SearchRequest,
    ) -> std::io::Result<SearchResponse> {
        let started = Instant::now();
        let found = search(req);
        let hits = found.as_ref().map(|found| found.total_hits);
        self.slow.add(name, index.engine.mapper(), req, started.elapsed(), hits);
        let found = found?;
        index.times.add(&req.query, started.elapsed());
        Ok(found)
    }

    /// Counts a new connection until the guard is dropped, or answers 503 when there are too many.
    fn admit(&self, stream: &mut ConnStream) -> Option<ConnGuard> {
        stream.set_write_timeout(Some(place::WRITE_WAIT));
        let prev = self.active_conns.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_CONCURRENT_CONNS {
            self.active_conns.fetch_sub(1, Ordering::AcqRel);
            let mut head = Vec::with_capacity(256);
            let body =
                b"{\"ok\":false,\"code\":\"server_busy\",\"error\":\"too many concurrent connections\"}";
            let _ = write_http_response(
                stream,
                &mut head,
                "503 Service Unavailable",
                body,
                true,
                self.cors_origin.as_deref(),
                None,
            );
            return None;
        }
        Some(ConnGuard(Arc::clone(&self.active_conns)))
    }

    fn is_managed(&self, name: &str) -> bool {
        self.managed.iter().any(|m| m.name == name)
    }

    /// Whether HTTP document writes (`POST`/`PATCH`/`DELETE /documents`) are permitted on `name`.
    fn allows_document_writes(&self, name: &str) -> bool {
        !self.read_only_live
            && self.managed.iter().find(|m| m.name == name).is_none_or(|m| m.allow_writes)
    }

    /// Indexes that may lag their database.
    fn stale(&self) -> Vec<&str> {
        let lagging = self.managed.iter().filter(|m| m.stale.load(Ordering::Relaxed));
        lagging.map(|m| m.name.as_str()).collect()
    }

    /// Indexes that leave out rows of their database, and how many.
    fn skipped_rows(&self) -> BTreeMap<&str, u64> {
        let counts =
            self.managed.iter().map(|m| (&*m.name, m.skipped_rows.load(Ordering::Relaxed)));
        counts.filter(|(_, n)| *n > 0).collect()
    }

    fn list(&self) -> Vec<String> {
        let mut names: Vec<String> = self.catalog.load().indexes.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    #[cfg(test)]
    fn get(&self, name: &str) -> Option<Arc<Served>> {
        let cat = self.catalog.load();
        cat.indexes.get(cat.resolve_name(name)).cloned()
    }

    /// Looks up an active HTTP sync session by its opaque 128-bit token and verifies that the
    /// request path targets either the route name used at sync begin or the pinned physical index.
    fn sync_pin(&self, requested_or_physical: &str, http_token: &str) -> Option<SyncPin> {
        let syncs = self.syncs.lock();
        let pin = syncs.get(http_token)?;
        (requested_or_physical == pin.requested || requested_or_physical == pin.physical)
            .then(|| pin.clone())
    }

    /// Removes `http_token` only if it is owned by `owner_physical`, so a failed commit/abort on
    /// an unrelated index can never erase another index's active sync pin.
    fn remove_sync_pin(&self, http_token: &str, owner_physical: &str) {
        let mut syncs = self.syncs.lock();
        if syncs.get(http_token).is_some_and(|pin| pin.physical == owner_physical) {
            syncs.remove(http_token);
        }
    }

    /// Revalidates `unavailable` for `name`: if its physical directory no longer exists on disk,
    /// clears the stale entry so the name can be reused without restarting the daemon.
    fn is_unavailable_on_disk(&self, name: &str) -> bool {
        let mut unavailable = self.unavailable.lock();
        if !unavailable.contains_key(name) {
            return false;
        }
        if has_physical_dir(&self.data_dir, name) {
            true
        } else {
            unavailable.remove(name);
            false
        }
    }

    /// Case-insensitive ASCII variant of [`Self::is_unavailable_on_disk`] for name-collision checks.
    fn is_unavailable_on_disk_ci(&self, name: &str) -> bool {
        let mut unavailable = self.unavailable.lock();
        let matching: Vec<String> =
            unavailable.keys().filter(|k| k.eq_ignore_ascii_case(name)).cloned().collect();
        let mut still_present = false;
        for key in matching {
            if has_physical_dir(&self.data_dir, &key) {
                still_present = true;
            } else {
                unavailable.remove(&key);
            }
        }
        still_present
    }

    fn sync_aliases_dir(&self) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_alias_sync_dir.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("injected alias sync_dir failure"));
        }
        talonsearch_core::sync_dir(&self.data_dir)
    }

    // On coarse filesystems a new directory can have the same parent stamp as the
    // previous scan. Known unfinished directories already have their own retry stamps.
    fn has_new_index_dir(&self, cat: &Catalog) -> bool {
        fs::read_dir(&self.data_dir).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else { return false };
                !cat.indexes.contains_key(name)
                    && is_valid_index_name(name)
                    && !self.pending_dirs.lock().contains_key(name)
                    && !self.is_managed(name)
                    && find_alias_ci(&cat.aliases, name).is_none()
                    && entry.path().is_dir()
            })
        })
    }

    /// In `--read-only-live` mode, reloads `aliases.json` and opens/reopens/drops physical indexes
    /// when another writer process has created, replaced, or deleted indexes or updated aliases.
    pub(crate) fn refresh_read_only_live(&self, target_hints: &[&str]) {
        const MAX_REFRESH_ATTEMPTS: usize = 3;
        if !self.read_only_live {
            return;
        }
        let stamp = LiveStamp::read(&self.data_dir);
        let mut needs_refresh = self.live_stamp.lock().as_ref() != Some(&stamp);
        if !needs_refresh {
            let pending = self.pending_dirs.lock();
            needs_refresh = pending
                .iter()
                .any(|(name, prev)| RetryDirStamp::of(&self.data_dir.join(name)) != *prev);
        }
        if !needs_refresh {
            let cat = self.catalog.load();
            let index_changed = |name: &str, served: &Arc<Served>| {
                !self.is_managed(name)
                    && (!has_physical_dir(&self.data_dir, name)
                        || served.identity != IndexIdentity::of(&self.data_dir.join(name)))
            };
            if target_hints.is_empty() {
                needs_refresh =
                    cat.indexes.iter().any(|(name, served)| index_changed(name, served))
                        || self.has_new_index_dir(&cat);
            } else {
                let outdated = self.outdated.lock();
                for &hint in target_hints {
                    let resolved = cat.resolve_name(hint);
                    if let Some(served) = cat.indexes.get(resolved) {
                        if index_changed(resolved, served) {
                            needs_refresh = true;
                            break;
                        }
                    } else {
                        let candidate = if has_physical_dir(&self.data_dir, resolved) {
                            Some(resolved)
                        } else if has_physical_dir(&self.data_dir, hint)
                            && find_alias_ci(&cat.aliases, hint).is_none()
                        {
                            Some(hint)
                        } else {
                            None
                        };
                        if let Some(name) = candidate {
                            let dir = self.data_dir.join(name);
                            // Outdated indexes are polled by `bring_in_outdated`; only refresh
                            // once the writer has placed both a current manifest and `state.shm`.
                            if outdated.contains_key(name) {
                                if !TalonEngine::is_outdated(&dir).unwrap_or(true)
                                    && dir.join("state.shm").exists()
                                {
                                    needs_refresh = true;
                                    break;
                                }
                            } else {
                                needs_refresh = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
        if !needs_refresh {
            return;
        }

        let _guard = self.mutate_lock.lock();
        for _ in 0..MAX_REFRESH_ATTEMPTS {
            let stamp_before = LiveStamp::read(&self.data_dir);
            let Ok(entries) = fs::read_dir(&self.data_dir) else {
                *self.live_stamp.lock() = None;
                return;
            };
            let mut disk_names: FxHashSet<String> = FxHashSet::default();
            let mut pending: FxHashMap<String, RetryDirStamp> = FxHashMap::default();
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !is_valid_index_name(name) {
                    continue;
                }
                if path.join("manifest.json").exists() {
                    disk_names.insert(name.to_owned());
                } else {
                    pending.insert(name.to_owned(), RetryDirStamp::of(&path));
                }
            }

            let mut next = (**self.catalog.load()).clone();
            let mut next_damaged = self.damaged.lock().clone();
            let mut next_outdated = self.outdated.lock().clone();
            let mut next_unavailable = self.unavailable.lock().clone();

            next.indexes.retain(|name, served| {
                self.is_managed(name)
                    || (disk_names.contains(name)
                        && served.identity == IndexIdentity::of(&self.data_dir.join(name)))
            });
            next_damaged.retain(|name, _| disk_names.contains(name));
            next_outdated.retain(|name, _| self.is_managed(name) || disk_names.contains(name));
            next_unavailable.retain(|name, _| disk_names.contains(name));

            for name in &disk_names {
                if next.indexes.contains_key(name) || self.is_managed(name) {
                    continue;
                }
                let path = self.data_dir.join(name);
                if TalonEngine::is_outdated(&path).unwrap_or(false) {
                    next_outdated.insert(name.clone(), Outdated::WaitsForWriter);
                    next_damaged.remove(name);
                    next_unavailable.remove(name);
                    pending.insert(name.clone(), RetryDirStamp::of(&path));
                    continue;
                }
                match open_read_only_served(&path) {
                    Ok(served) => {
                        next.indexes.insert(name.clone(), served);
                        next_damaged.remove(name);
                        next_outdated.remove(name);
                        next_unavailable.remove(name);
                    }
                    Err(e) => {
                        if next_outdated.contains_key(name) {
                            // Keep reporting `index_outdated` while `bring_in_outdated` waits for
                            // the writer to finish putting `state.shm` and segment files in place,
                            // and keep stamping the dir so untargeted `/indexes` discovers it once
                            // upgraded.
                            pending.insert(name.clone(), RetryDirStamp::of(&path));
                            continue;
                        }
                        if is_damaged(&e) {
                            next_damaged.insert(name.clone(), e.to_string());
                            next_unavailable.remove(name);
                        } else {
                            next_unavailable.insert(name.clone(), e.to_string());
                        }
                        pending.insert(name.clone(), RetryDirStamp::of(&path));
                    }
                }
            }

            let loaded = match load_aliases(
                &self.data_dir,
                &next.indexes,
                &next_damaged,
                &next_outdated,
                &next_unavailable,
                false,
            ) {
                Ok(loaded) => loaded,
                Err(e) => {
                    talonsearch_core::log!("talonsearchd: failed to reload {ALIASES_FILE}: {e}");
                    *self.live_stamp.lock() = None;
                    return;
                }
            };
            // Never expose a physical index whose name collides case-insensitively with a
            // published alias, so a stray directory on disk can never shadow or hijack an alias.
            next.indexes.retain(|name, _| find_alias_ci(&loaded, name).is_none());
            next_damaged.retain(|name, _| find_alias_ci(&loaded, name).is_none());
            next_outdated.retain(|name, _| find_alias_ci(&loaded, name).is_none());
            next_unavailable.retain(|name, _| find_alias_ci(&loaded, name).is_none());
            pending.retain(|name, _| find_alias_ci(&loaded, name).is_none());
            next.aliases = loaded;

            if LiveStamp::read(&self.data_dir) == stamp_before {
                *self.damaged.lock() = next_damaged;
                *self.outdated.lock() = next_outdated;
                *self.unavailable.lock() = next_unavailable;
                *self.pending_dirs.lock() = pending;
                self.catalog.store(Arc::new(next));
                *self.live_stamp.lock() = Some(stamp_before);
                return;
            }
        }
        // Directory or aliases kept changing across retries; keep the previous coherent catalog
        // intact and force a fresh attempt on the next request.
        *self.live_stamp.lock() = None;
    }

    /// The answer when `get` has found nothing.
    fn write_missing(&self, out: &mut Vec<u8>, name: &str, hint: &str) -> HttpReply {
        if let Some(why) = self.damaged.lock().get(name) {
            write_json_err(out, INDEX_DAMAGED, &format!("index '{name}' cannot be opened: {why}"));
            return ("500 Internal Server Error", None);
        }
        {
            let mut unavailable = self.unavailable.lock();
            if let Some(why) = unavailable.get(name).cloned() {
                if has_physical_dir(&self.data_dir, name) {
                    write_json_err(
                        out,
                        "index_unavailable",
                        &format!("index '{name}' is currently unavailable: {why}"),
                    );
                    return ("503 Service Unavailable", None);
                }
                unavailable.remove(name);
            }
        }
        let outdated = self.outdated.lock().get(name).copied();
        // It may have come in since.
        let is_in = || self.catalog.load().indexes.contains_key(name);
        let (code, why) = match outdated.or_else(|| is_in().then_some(Outdated::Upgrading)) {
            None => {
                write_json_err(out, "index_not_found", &format!("index '{name}' not found{hint}"));
                return ("404 Not Found", None);
            }
            Some(Outdated::Upgrading) => ("index_upgrading", "is being built again; try again later"),
            Some(Outdated::WaitsForWriter) => (
                "index_outdated",
                "has to be built again by the program that writes it; this server only reads, and opens it after that",
            ),
            Some(Outdated::Failed) => {
                ("index_outdated", "could not be built again; the log of the server says why")
            }
        };
        let msg = format!("index '{name}' was made by an earlier version of TalonSearch and {why}");
        write_json_err(out, code, &msg);
        ("503 Service Unavailable", None)
    }

    fn outdated(&self, is_upgrading: bool) -> Vec<String> {
        let outdated = self.outdated.lock();
        let of_kind =
            outdated.iter().filter(|(_, why)| (**why == Outdated::Upgrading) == is_upgrading);
        of_kind.map(|(name, _)| name.clone()).collect()
    }

    /// Opens the indexes that an earlier version made, once they are built again here or by another program.
    /// One that this server could not build again is not tried a second time.
    fn bring_in_outdated(&self) {
        let mut waiting: Vec<String> = self.outdated.lock().keys().cloned().collect();
        let mut said: FxHashMap<String, String> = FxHashMap::default();
        loop {
            waiting.retain(|name| match self.open_outdated(name) {
                _ if !self.outdated.lock().contains_key(name) => false,
                Ok(Some(served)) => {
                    let _guard = self.mutate_lock.lock();
                    let mut next = (**self.catalog.load()).clone();
                    next.indexes.insert(name.clone(), served);
                    self.catalog.store(Arc::new(next));
                    self.outdated.lock().remove(name);
                    false
                }
                Ok(None) => true,
                // Its writer can be at it still, as it puts one file after another in place.
                Err(e) if self.read_only_live => {
                    let e = e.to_string();
                    if said.get(name) != Some(&e) {
                        talonsearch_core::log!(
                            "talonsearchd: index '{name}' cannot be opened yet, and is tried again every second: {e}"
                        );
                        said.insert(name.clone(), e);
                    }
                    true
                }
                Err(e) => {
                    talonsearch_core::log!("talonsearchd: index '{name}' cannot be searched: {e}");
                    self.outdated.lock().insert(name.clone(), Outdated::Failed);
                    self.is_outdated(name)
                }
            });
            if waiting.is_empty() {
                return;
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    fn is_outdated(&self, name: &str) -> bool {
        TalonEngine::is_outdated(&self.data_dir.join(name)).unwrap_or(true)
    }

    /// Nothing when it has to be tried again.
    fn open_outdated(&self, name: &str) -> std::io::Result<Option<Arc<Served>>> {
        if let Some(managed) = self.managed.iter().find(|m| m.name == name) {
            return Ok(Served::managed(managed));
        }
        let dir = self.data_dir.join(name);
        let has_failed = self.outdated.lock().get(name) == Some(&Outdated::Failed);
        if has_failed && self.is_outdated(name) {
            return Ok(None);
        }
        let opened = if self.read_only_live {
            if TalonEngine::is_outdated(&dir)? {
                return Ok(None);
            }
            open_read_only_served(&dir)
        } else {
            let who = format!("talonsearchd: index '{name}'");
            talonsearch_core::open_upgraded_aloud(&dir, &who).map(|eng| Served::new(Arc::new(eng)))
        };
        match opened {
            Ok(served) => Ok(Some(served)),
            // `talonsearch upgrade` may be at it.
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn create_or_build(
        &self,
        name: &str,
        schema: IndexSchema,
        jsonl_path: Option<&Path>,
        threads: usize,
    ) -> Result<Arc<TalonEngine>, (&'static str, &'static str, String)> {
        if self.read_only_live {
            return Err((
                "403 Forbidden",
                "read_only",
                "daemon is running in --read-only-live mode; send writes to the writer process"
                    .to_owned(),
            ));
        }
        if !is_valid_index_name(name) {
            return Err((
                "400 Bad Request",
                "invalid_index_name",
                "invalid index name (allowed: 1-64 ASCII letters, digits, '-', '_')".to_owned(),
            ));
        }
        let _guard = self.mutate_lock.lock();
        let cur = self.catalog.load();
        if let Some((alias, _)) = find_alias_ci(&cur.aliases, name) {
            return Err((
                "409 Conflict",
                "alias_exists",
                format!(
                    "cannot create index '{name}': alias '{alias}' already exists; DELETE /aliases/{alias} first"
                ),
            ));
        }
        if let Some((owner, target)) = cur
            .aliases
            .iter()
            .find(|(_, target)| target.eq_ignore_ascii_case(name) && target.as_str() != name)
        {
            return Err((
                "409 Conflict",
                "index_exists",
                format!(
                    "cannot create index '{name}': persisted alias '{owner}' targets '{target}' with different casing"
                ),
            ));
        }
        if let Some(configured) = self
            .configured_names
            .iter()
            .find(|cfg_name| cfg_name.eq_ignore_ascii_case(name) && cfg_name.as_str() != name)
        {
            return Err((
                "409 Conflict",
                "index_exists",
                format!(
                    "cannot create index '{name}': configured index '{configured}' uses different casing"
                ),
            ));
        }
        if cur.indexes.keys().any(|k| k.eq_ignore_ascii_case(name))
            || self.outdated.lock().keys().any(|k| k.eq_ignore_ascii_case(name))
            || self.damaged.lock().keys().any(|k| k.eq_ignore_ascii_case(name))
            || self.is_unavailable_on_disk_ci(name)
            || has_physical_dir_ci(&self.data_dir, name)
        {
            return Err((
                "409 Conflict",
                "index_exists",
                format!(
                    "index '{name}' already exists; DELETE /indexes/{name} before recreating it"
                ),
            ));
        }
        let dir = self.data_dir.join(name);
        let eng = match jsonl_path {
            Some(jp) => {
                let (e, _) =
                    TalonEngine::build_and_open_with_schema(jp, &dir, schema, threads.max(1))
                        .map_err(|e| ("400 Bad Request", "build_failed", e.to_string()))?;
                Arc::new(e)
            }
            None => Arc::new(TalonEngine::create_empty(&dir, schema).map_err(|e| {
                let status = if e.kind() == ErrorKind::InvalidInput {
                    "400 Bad Request"
                } else {
                    "500 Internal Server Error"
                };
                (status, "create_failed", e.to_string())
            })?),
        };
        let mut next = (**cur).clone();
        next.indexes.insert(name.to_owned(), Served::new(Arc::clone(&eng)));
        self.catalog.store(Arc::new(next));
        Ok(eng)
    }

    /// Returns any existing open, managed, damaged, outdated, unavailable, configured, on-disk, or
    /// persisted-alias-target name that collides with `target` under case-insensitive ASCII
    /// equivalence with a different spelling.
    fn find_target_case_conflict(&self, cur: &Catalog, target: &str) -> Option<String> {
        if let Some(other) =
            cur.indexes.keys().find(|k| k.eq_ignore_ascii_case(target) && k.as_str() != target)
        {
            return Some(other.clone());
        }
        if let Some(other) = self
            .managed
            .iter()
            .map(|m| &m.name)
            .find(|n| n.eq_ignore_ascii_case(target) && n.as_str() != target)
        {
            return Some(other.clone());
        }
        if let Some(other) = self
            .damaged
            .lock()
            .keys()
            .find(|k| k.eq_ignore_ascii_case(target) && k.as_str() != target)
        {
            return Some(other.clone());
        }
        if let Some(other) = self
            .outdated
            .lock()
            .keys()
            .find(|k| k.eq_ignore_ascii_case(target) && k.as_str() != target)
        {
            return Some(other.clone());
        }
        {
            let mut unavailable = self.unavailable.lock();
            let matching: Vec<String> = unavailable
                .keys()
                .filter(|k| k.eq_ignore_ascii_case(target) && k.as_str() != target)
                .cloned()
                .collect();
            for key in matching {
                if is_active_physical_dir(&self.data_dir.join(&key)) {
                    return Some(key);
                }
                unavailable.remove(&key);
            }
        }
        if let Some(other) = self
            .configured_names
            .iter()
            .find(|n| n.eq_ignore_ascii_case(target) && n.as_str() != target)
        {
            return Some(other.clone());
        }
        if let Some(other) =
            cur.aliases.values().find(|t| t.eq_ignore_ascii_case(target) && t.as_str() != target)
        {
            return Some(other.clone());
        }
        find_other_case_physical_dir(&self.data_dir, target)
    }

    fn set_alias(
        &self,
        alias: &str,
        target: &str,
    ) -> Result<Option<String>, (&'static str, &'static str, String)> {
        if self.read_only_live {
            return Err((
                "403 Forbidden",
                "read_only",
                "daemon is running in --read-only-live mode; send writes to the writer process"
                    .to_owned(),
            ));
        }
        if !is_valid_index_name(alias) {
            return Err((
                "400 Bad Request",
                "invalid_alias_name",
                "invalid alias name (allowed: 1-64 ASCII letters, digits, '-', '_')".to_owned(),
            ));
        }
        if !is_valid_index_name(target) {
            return Err((
                "400 Bad Request",
                "invalid_index_name",
                "invalid index name (allowed: 1-64 ASCII letters, digits, '-', '_')".to_owned(),
            ));
        }
        let _guard = self.mutate_lock.lock();
        let _alias_coord = talonsearch_core::lock_alias_coord(&self.data_dir)
            .map_err(|e| ("500 Internal Server Error", "alias_persist_failed", e.to_string()))?;
        let cur = self.catalog.load();
        if let Some(configured) =
            self.configured_names.iter().find(|n| n.eq_ignore_ascii_case(alias))
        {
            return Err((
                "409 Conflict",
                "alias_conflict",
                format!(
                    "cannot create alias '{alias}': '{configured}' is a configured physical index name"
                ),
            ));
        }
        if cur.indexes.keys().any(|k| k.eq_ignore_ascii_case(alias))
            || self.outdated.lock().keys().any(|k| k.eq_ignore_ascii_case(alias))
            || self.damaged.lock().keys().any(|k| k.eq_ignore_ascii_case(alias))
            || self.is_unavailable_on_disk_ci(alias)
            || has_physical_dir_ci(&self.data_dir, alias)
        {
            return Err((
                "409 Conflict",
                "alias_conflict",
                format!("cannot create alias '{alias}': an index with that name already exists"),
            ));
        }
        if let Some((owner, _)) = cur
            .aliases
            .iter()
            .find(|(_, existing_target)| existing_target.eq_ignore_ascii_case(alias))
        {
            return Err((
                "409 Conflict",
                "alias_conflict",
                format!(
                    "cannot create alias '{alias}': it is already the target of persisted alias '{owner}'"
                ),
            ));
        }
        if let Some((existing, _)) = find_alias_ci(&cur.aliases, alias) {
            if existing != alias {
                return Err((
                    "409 Conflict",
                    "alias_conflict",
                    format!(
                        "cannot create alias '{alias}': alias '{existing}' already exists with different casing"
                    ),
                ));
            }
        }
        if find_alias_ci(&cur.aliases, target).is_some() {
            return Err((
                "400 Bad Request",
                "chained_alias",
                format!(
                    "alias target '{target}' is itself an alias; aliases must point to a physical index"
                ),
            ));
        }
        if let Some(other) = self.find_target_case_conflict(&cur, target) {
            return Err((
                "409 Conflict",
                "alias_conflict",
                format!(
                    "cannot target index '{target}' with alias '{alias}': '{other}' already exists with different casing"
                ),
            ));
        }
        let mut newly_opened: Option<Arc<Served>> = None;
        if !cur.indexes.contains_key(target) {
            if let Some(why) = self.damaged.lock().get(target) {
                return Err((
                    "500 Internal Server Error",
                    INDEX_DAMAGED,
                    format!("index '{target}' cannot be opened: {why}"),
                ));
            }
            if let Some(why) = self.outdated.lock().get(target).copied() {
                let (code, detail) = match why {
                    Outdated::Upgrading => {
                        ("index_upgrading", "is being built again; try again later")
                    }
                    Outdated::WaitsForWriter => (
                        "index_outdated",
                        "has to be built again by the program that writes it; this server only reads, and opens it after that",
                    ),
                    Outdated::Failed => (
                        "index_outdated",
                        "could not be built again; the log of the server says why",
                    ),
                };
                return Err((
                    "503 Service Unavailable",
                    code,
                    format!(
                        "index '{target}' was made by an earlier version of TalonSearch and {detail}"
                    ),
                ));
            }
            if has_exact_physical_dir(&self.data_dir, target) {
                let dir = self.data_dir.join(target);
                match TalonEngine::is_outdated(&dir) {
                    Ok(true) => {
                        return Err((
                            "503 Service Unavailable",
                            "index_outdated",
                            format!(
                                "index '{target}' was made by an earlier version of TalonSearch and must be upgraded before targeting it with an alias"
                            ),
                        ));
                    }
                    Ok(false) => {}
                    Err(e) => {
                        let (status, code) = if is_damaged(&e) || e.kind() == ErrorKind::InvalidData
                        {
                            ("500 Internal Server Error", INDEX_DAMAGED)
                        } else {
                            ("503 Service Unavailable", "index_unavailable")
                        };
                        return Err((
                            status,
                            code,
                            format!("index '{target}' cannot be opened: {e}"),
                        ));
                    }
                }
                match TalonEngine::open(&dir) {
                    Ok(eng) => {
                        newly_opened = Some(Served::new(Arc::new(eng)));
                    }
                    Err(e) => {
                        let (status, code) = if is_damaged(&e) || e.kind() == ErrorKind::InvalidData
                        {
                            ("500 Internal Server Error", INDEX_DAMAGED)
                        } else {
                            ("503 Service Unavailable", "index_unavailable")
                        };
                        return Err((
                            status,
                            code,
                            format!("index '{target}' is currently unavailable: {e}"),
                        ));
                    }
                }
            } else if self.is_unavailable_on_disk(target) {
                let why = self.unavailable.lock().get(target).cloned().unwrap_or_default();
                return Err((
                    "503 Service Unavailable",
                    "index_unavailable",
                    format!("index '{target}' is currently unavailable: {why}"),
                ));
            } else {
                return Err((
                    "404 Not Found",
                    "index_not_found",
                    format!("index '{target}' not found"),
                ));
            }
        }
        let mut next = (**cur).clone();
        if let Some(served) = newly_opened {
            next.indexes.insert(target.to_owned(), served);
        }
        let previous = next.aliases.insert(alias.to_owned(), target.to_owned());
        replace_aliases_file(&self.data_dir, &next.aliases)
            .map_err(|e| ("500 Internal Server Error", "alias_persist_failed", e.to_string()))?;
        // Rename has already committed on disk; publish in memory before syncing the directory so
        // live lookups and deletion guards stay consistent with disk even if directory fsync fails.
        self.unavailable.lock().remove(target);
        self.catalog.store(Arc::new(next));
        self.sync_aliases_dir()
            .map_err(|e| ("500 Internal Server Error", "alias_persist_failed", e.to_string()))?;
        Ok(previous)
    }

    fn delete_alias(&self, alias: &str) -> Result<(), (&'static str, &'static str, String)> {
        if self.read_only_live {
            return Err((
                "403 Forbidden",
                "read_only",
                "daemon is running in --read-only-live mode; send writes to the writer process"
                    .to_owned(),
            ));
        }
        let _guard = self.mutate_lock.lock();
        let cur = self.catalog.load();
        if !cur.aliases.contains_key(alias) {
            return Err(("404 Not Found", "alias_not_found", format!("alias '{alias}' not found")));
        }
        let mut next = (**cur).clone();
        next.aliases.remove(alias);
        replace_aliases_file(&self.data_dir, &next.aliases)
            .map_err(|e| ("500 Internal Server Error", "alias_persist_failed", e.to_string()))?;
        self.catalog.store(Arc::new(next));
        self.sync_aliases_dir()
            .map_err(|e| ("500 Internal Server Error", "alias_persist_failed", e.to_string()))?;
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<bool, DeleteError> {
        if self.read_only_live || self.is_managed(name) {
            return Err(DeleteError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "this index is read-only here; delete it through the process that writes it",
            )));
        }
        let _guard = self.mutate_lock.lock();
        let cur = self.catalog.load();
        if let Some((alias, _)) = find_alias_ci(&cur.aliases, name) {
            return Err(DeleteError::Conflict(
                "is_alias",
                format!(
                    "'{alias}' is an alias, not a physical index; use DELETE /aliases/{alias} to remove the alias"
                ),
            ));
        }
        let referencing: Vec<&str> = cur
            .aliases
            .iter()
            .filter_map(|(alias, target)| {
                target.eq_ignore_ascii_case(name).then_some(alias.as_str())
            })
            .collect();
        if !referencing.is_empty() {
            return Err(DeleteError::Conflict(
                "index_has_aliases",
                format!(
                    "index '{name}' is referenced by alias(es): {}; repoint or delete them first",
                    referencing.join(", ")
                ),
            ));
        }
        let busy = |why: &str| {
            std::io::Error::new(ErrorKind::ResourceBusy, format!("index '{name}' {why}"))
        };
        let outdated = self.outdated.lock().get(name).copied();
        if outdated.is_some_and(|why| why != Outdated::Failed) {
            return Err(busy("is being built again; delete it after that").into());
        }
        let dir = self.data_dir.join(name);
        let mut lock = None;
        if !cur.indexes.contains_key(name) {
            if outdated.is_none() && !self.damaged.lock().contains_key(name) {
                return Ok(false);
            }
            // Another program may have repaired it since, and write to it now.
            if dir.exists() {
                lock = Some(lock_out_writers(&dir).map_err(|e| match e.kind() {
                    ErrorKind::WouldBlock => busy("is open in another program now; close it there"),
                    _ => e,
                })?);
            }
            if outdated.is_some() && !TalonEngine::is_outdated(&dir).unwrap_or(true) {
                return Err(busy("was built again by another program").into());
            }
        }
        let mut next = (**cur).clone();
        let old = next.indexes.remove(name);
        self.catalog.store(Arc::new(next));
        self.syncs.lock().retain(|_, pin| pin.physical != name);
        // Wait for any in-flight operations (including announced sync batches) that already
        // resolved this index to finish before closing the engine and removing its files from disk.
        if let Some(eng) = old {
            eng.retire_and_drain();
            eng.close();
        }
        if dir.exists() {
            delete_index(&dir)?;
        }
        drop(lock);
        // Only now, so that it can be deleted again after an error.
        self.damaged.lock().remove(name);
        self.outdated.lock().remove(name);
        self.unavailable.lock().remove(name);
        Ok(true)
    }
}

#[derive(Clone)]
struct SyncPin {
    requested: String,
    physical: String,
    core_sync_id: String,
}

fn generate_http_sync_token() -> std::io::Result<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| std::io::Error::other(format!("failed to generate sync token: {e}")))?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

/// A batch of an open sync, with the index that the sync began in, also after an alias points elsewhere. It
/// does not keep that index from being deleted while its body arrives, which can take half an hour.
struct AdmittedBatch {
    physical: String,
    core_sync_id: String,
    /// No hold on the files either, which Windows does not delete while one is open.
    eng: Weak<Served>,
    _arriving: ArrivingBatch,
}

/// Index names are 1-64 ASCII letters, digits, `-` or `_`.
pub fn is_valid_index_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetAliasBody {
    index: String,
}

#[derive(Debug, Serialize)]
struct AliasesResp<'a> {
    aliases: &'a BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
struct AliasResp<'a> {
    ok: bool,
    alias: &'a str,
    index: &'a str,
    previous: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateIndexBody {
    #[serde(default)]
    schema: IndexSchema,
    #[serde(default)]
    jsonl_path: Option<String>,
    #[serde(default = "default_threads")]
    threads: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MaintenanceBody {
    #[serde(default = "default_threads")]
    threads: usize,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncCommitBody {
    #[serde(default)]
    allow_empty: bool,
}

#[derive(Debug, Serialize)]
struct SyncBeginResp<'a> {
    ok: bool,
    sync_id: &'a str,
    index: &'a str,
}

#[derive(Debug, Serialize)]
struct SyncResp {
    ok: bool,
    #[serde(flatten)]
    report: SyncReport,
}

#[derive(Debug, Serialize)]
struct HealthResp<'a> {
    ok: bool,
    version: &'a str,
    git_sha: &'a str,
    indexes: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stale: Vec<&'a str>,
    /// How many rows of its source an index leaves out, since that was last read whole.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    skipped_rows: BTreeMap<&'a str, u64>,
    /// Made by an earlier version, and built again now.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    upgrading: Vec<String>,
    /// Made by an earlier version, and not built again: this server only reads, or it failed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    outdated: Vec<String>,
}

#[derive(Debug, Serialize)]
struct MetaResp {
    ok: bool,
    meta: SegmentMeta,
}

#[derive(Debug, Serialize)]
struct StatsResp<'a> {
    ok: bool,
    name: &'a str,
    schema: &'a IndexSchema,
    documents: usize,
    meta: SegmentMeta,
    l0_docs: usize,
    segment_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    writer_health: Option<talonsearch_core::WriterHealth>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum MultiSearchBody {
    Wrapped { requests: Vec<SearchBody> },
    Bare(Vec<SearchBody>),
}

#[derive(Debug)]
struct MultiIndexSearchItem {
    index: Option<String>,
    search: SearchBody,
}

impl<'de> Deserialize<'de> for MultiIndexSearchItem {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ItemVisitor;
        impl<'de> serde::de::Visitor<'de> for ItemVisitor {
            type Value = MultiIndexSearchItem;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a search object with an `index` field")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<MultiIndexSearchItem, A::Error> {
                struct StripIndex<'a, A> {
                    map: A,
                    index: &'a mut Option<String>,
                }

                impl<'de, A: serde::de::MapAccess<'de>> serde::de::MapAccess<'de> for StripIndex<'_, A> {
                    type Error = A::Error;

                    fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(
                        &mut self,
                        seed: K,
                    ) -> Result<Option<K::Value>, Self::Error> {
                        while let Some(key) = self.map.next_key::<std::borrow::Cow<'de, str>>()? {
                            if key == "index" {
                                if self.index.is_some() {
                                    return Err(serde::de::Error::duplicate_field("index"));
                                }
                                let name: String = self.map.next_value()?;
                                *self.index = Some(name);
                                continue;
                            }
                            return seed
                                .deserialize(serde::de::value::StrDeserializer::new(&key))
                                .map(Some);
                        }
                        Ok(None)
                    }

                    fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(
                        &mut self,
                        seed: V,
                    ) -> Result<V::Value, Self::Error> {
                        self.map.next_value_seed(seed)
                    }
                }

                let mut index = None;
                let search =
                    SearchBody::deserialize(serde::de::value::MapAccessDeserializer::new(
                        StripIndex { map, index: &mut index },
                    ))?;
                Ok(MultiIndexSearchItem { index, search })
            }
        }
        d.deserialize_map(ItemVisitor)
    }
}

enum RawMsearchItems<'a> {
    Items(Vec<&'a serde_json::value::RawValue>),
    TooMany,
}

/// Parses the outer wrapper of an `msearch` body (`{"requests":[...]}` or `[...]`) into at most
/// `MAX_MSEARCH_BATCH` raw JSON item slices without buffering into `serde_json::Value`. Stops
/// immediately on item `MAX_MSEARCH_BATCH + 1` with `RawMsearchItems::TooMany` without reading the
/// remainder of the array.
fn raw_msearch_items(body: &[u8]) -> Result<RawMsearchItems<'_>, serde_json::Error> {
    use serde::Deserializer;

    struct BoundedSeq<'a> {
        too_many: &'a std::cell::Cell<bool>,
    }

    impl<'de> serde::de::DeserializeSeed<'de> for BoundedSeq<'_> {
        type Value = Vec<&'de serde_json::value::RawValue>;

        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_seq(self)
        }
    }

    impl<'de> serde::de::Visitor<'de> for BoundedSeq<'_> {
        type Value = Vec<&'de serde_json::value::RawValue>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON array of search requests")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut items = Vec::new();
            loop {
                if items.len() == MAX_MSEARCH_BATCH {
                    if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                        self.too_many.set(true);
                        return Err(serde::de::Error::custom("too many requests"));
                    }
                    break;
                }
                let Some(raw) = seq.next_element::<&'de serde_json::value::RawValue>()? else {
                    break;
                };
                items.push(raw);
            }
            Ok(items)
        }
    }

    struct Envelope<'a> {
        too_many: &'a std::cell::Cell<bool>,
    }

    impl<'de> serde::de::Visitor<'de> for Envelope<'_> {
        type Value = Vec<&'de serde_json::value::RawValue>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON array or an object with `requests`")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            BoundedSeq { too_many: self.too_many }.visit_seq(seq)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut requests = None;
            while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                if key == "requests" {
                    if requests.is_some() {
                        return Err(serde::de::Error::duplicate_field("requests"));
                    }
                    requests = Some(map.next_value_seed(BoundedSeq { too_many: self.too_many })?);
                } else {
                    return Err(serde::de::Error::unknown_field(&key, &["requests"]));
                }
            }
            requests.ok_or_else(|| serde::de::Error::missing_field("requests"))
        }
    }

    let too_many = std::cell::Cell::new(false);
    let mut de = serde_json::Deserializer::from_slice(body);
    match de.deserialize_any(Envelope { too_many: &too_many }) {
        Ok(items) => {
            de.end()?;
            Ok(RawMsearchItems::Items(items))
        }
        Err(_) if too_many.get() => Ok(RawMsearchItems::TooMany),
        Err(e) => Err(e),
    }
}

fn msearch_items(v: &mut Value) -> impl Iterator<Item = (usize, &mut Value)> {
    let items = match v {
        Value::Object(o) => o.get_mut("requests").and_then(Value::as_array_mut),
        Value::Array(a) => Some(a),
        _ => None,
    };
    items.into_iter().flatten().enumerate()
}

/// Says what is wrong with the first request of a batch that cannot be read, as for a single one.
fn wrong_msearch_request<T: serde::de::DeserializeOwned>(body: &[u8]) -> Option<String> {
    let mut v = match read_json(body) {
        Ok(v) => v,
        Err(e) => return Some(format!("invalid msearch JSON: {e}")),
    };
    let mut items = msearch_items(&mut v).take(MAX_MSEARCH_BATCH);
    items.find_map(|(i, item)| {
        let read = T::deserialize(&*item).map(drop).map_err(|e| e.to_string());
        Some(format!("msearch requests[{i}]: {}", bad_search(&read.err()?)))
    })
}

/// Reports a per-item search failure inside an `msearch` batch, prefixing `invalid_query` errors
/// with the failing item ordinal while preserving HTTP status and machine error code.
fn write_msearch_unanswered(
    reg: &IndexRegistry,
    json_buf: &mut Vec<u8>,
    idx: usize,
    e: &std::io::Error,
) -> HttpReply {
    if e.kind() == ErrorKind::InvalidInput && !is_damaged(e) {
        write_json_err(json_buf, "invalid_query", &format!("msearch requests[{idx}]: {e}"));
        return refuse(reg);
    }
    write_unanswered(reg, json_buf, e)
}

/// Handles top-level heterogeneous `POST /msearch`, where each item specifies its own `index`.
fn dispatch_heterogeneous_msearch(
    method: &str,
    query_str: &str,
    (body, js_numbers): (&[u8], bool),
    reg: &IndexRegistry,
    json_buf: &mut Vec<u8>,
) -> HttpReply {
    if method != "POST" {
        return method_not_allowed(
            json_buf,
            "method not allowed; use POST /msearch",
            "Allow: POST, OPTIONS",
        );
    }
    if !query_str.is_empty() {
        write_json_err(
            json_buf,
            "invalid_query",
            "this route takes no query parameters; put them in the JSON body",
        );
        return refuse(reg);
    }
    if let Some((list, item)) = lists::too_long_at(body) {
        let msg = match item {
            Some(idx) if list.code() == "invalid_query" => {
                format!("msearch requests[{idx}]: {list}")
            }
            _ => list.to_string(),
        };
        write_json_err(json_buf, list.code(), &msg);
        return refuse(reg);
    }
    let raw_items = match raw_msearch_items(body) {
        Ok(RawMsearchItems::Items(items)) => items,
        Ok(RawMsearchItems::TooMany) => {
            let long = TooLong::Batch;
            write_json_err(json_buf, long.code(), &long.to_string());
            return refuse(reg);
        }
        Err(e) => {
            let why = format!(
                "invalid msearch JSON: {e}. Expected {{\"requests\":[...]}} or a JSON array"
            );
            write_json_err(json_buf, "invalid_query", &why);
            return refuse(reg);
        }
    };
    let mut raw_reqs = Vec::with_capacity(raw_items.len());
    for (idx, raw) in raw_items.into_iter().enumerate() {
        match read_asked::<MultiIndexSearchItem>(raw.get().as_bytes()) {
            Ok(item) => raw_reqs.push(item),
            Err(e) => {
                write_json_err(
                    json_buf,
                    "invalid_query",
                    &format!("msearch requests[{idx}]: {}", bad_search(&e)),
                );
                return refuse(reg);
            }
        }
    }
    let mut item_names = Vec::with_capacity(raw_reqs.len());
    for (idx, item) in raw_reqs.iter().enumerate() {
        match item.index.as_deref() {
            Some(name) if !name.is_empty() => item_names.push(name.to_owned()),
            _ => {
                write_json_err(
                    json_buf,
                    "invalid_query",
                    &format!("msearch requests[{idx}]: missing required non-empty string `index`"),
                );
                return refuse(reg);
            }
        }
    }
    let hint_refs: Vec<&str> = item_names.iter().map(String::as_str).collect();
    reg.refresh_read_only_live(&hint_refs);
    let (resolved, item_slots) = 'resolve: loop {
        let cat = reg.catalog.load();
        let mut slots: FxHashMap<String, usize> = FxHashMap::default();
        let mut resolved: Vec<(String, InFlight, Arc<DocMapper>)> = Vec::new();
        let mut item_slots = Vec::with_capacity(raw_reqs.len());
        for name in &item_names {
            let target = cat.resolve_name(name);
            if let Some(&slot) = slots.get(target) {
                item_slots.push(slot);
                continue;
            }
            let Some(eng) = cat.indexes.get(target) else {
                return reg.write_missing(json_buf, target, "");
            };
            if eng.is_filling() {
                write_json_err(
                    json_buf,
                    "index_filling",
                    &format!(
                        "index '{target}' has not been filled from its database yet; try again later"
                    ),
                );
                return ("503 Service Unavailable", None);
            }
            let Some(guard) = InFlight::try_enter(Arc::clone(eng)) else {
                continue 'resolve;
            };
            let slot = resolved.len();
            let mapper = mapper_for(guard.mapper(), js_numbers);
            slots.insert(target.to_owned(), slot);
            resolved.push((target.to_owned(), guard, mapper));
            item_slots.push(slot);
        }
        break (resolved, item_slots);
    };
    let deadline = Some(reg.deadline());
    let mut reqs = Vec::with_capacity(raw_reqs.len());
    for (idx, (item, slot)) in raw_reqs.into_iter().zip(item_slots).enumerate() {
        match item.search.into_search_request(&resolved[slot].2).and_then(|r| {
            resolved[slot]
                .1
                .schema()
                .check_customer_filter(&r.filter)
                .map_err(|e| e.to_string())?;
            Ok(r)
        }) {
            Ok(r) => reqs.push((slot, SearchRequest { deadline: deadline.clone(), ..r })),
            Err(msg) => {
                write_json_err(
                    json_buf,
                    "invalid_query",
                    &format!("msearch requests[{idx}]: {msg}"),
                );
                return refuse(reg);
            }
        }
    }
    let searches: Vec<_> =
        match resolved.iter().map(|(_, eng, _)| eng.search_now_within(deadline.as_ref())).collect()
        {
            Ok(searches) => searches,
            Err(e) => return write_failed(json_buf, INDEX_DAMAGED, &e),
        };
    let run = |(idx, (slot, req)): (usize, &(usize, SearchRequest))| {
        let (name, eng, _) = &resolved[*slot];
        reg.search_with(&searches[*slot], name, eng, req).map_err(|e| (idx, e))
    };
    let results: Result<Vec<SearchResponse>, (usize, std::io::Error)> = if reqs.len() >= 4 {
        reqs.par_iter().enumerate().map(run).collect()
    } else {
        reqs.iter().enumerate().map(run).collect()
    };
    let results = match results {
        Ok(results) => results,
        Err((idx, e)) => return write_msearch_unanswered(reg, json_buf, idx, &e),
    };
    json_buf.extend_from_slice(b"{\"results\":[");
    for (i, (found, (slot, _))) in results.into_iter().zip(&reqs).enumerate() {
        if i > 0 {
            json_buf.push(b',');
        }
        write_answer(json_buf, &found, &resolved[*slot].2);
    }
    json_buf.extend_from_slice(b"]}");
    ("200 OK", None)
}

fn bad_search(error: &str) -> String {
    let what = spelling_hint(error).unwrap_or_else(|| {
        format!(
            "{error}. Expected {{\"q\":\"...\",\"limit\":20}} or {{\"query\":{{\"kind\":\"terms\"|\"phrase\"|\"prefix\"|\"infix\"|\"infix_terms\"|\"fuzzy\"|\"combined\"|\"match_all\",...}}}}"
        )
    });
    format!("invalid search JSON: {what}")
}

/// Reads the body of `POST /indexes/:name/search`. The error is the text for the caller.
pub fn parse_http_search_body(body: &[u8], mapper: &DocMapper) -> Result<SearchRequest, String> {
    if let Some(list) = lists::too_long(body) {
        return Err(list.to_string());
    }
    let flat: SearchBody = read_asked(body).map_err(|e| bad_search(&e))?;
    flat.into_search_request(mapper)
}

/// Reads the body of `POST /indexes/:name/complete`.
fn parse_complete_body(body: &[u8], mapper: &DocMapper) -> Result<CompleteRequest, String> {
    let body: CompleteBody = read_asked(body).map_err(|e| {
        let what = spelling_hint(&e)
            .unwrap_or_else(|| format!("{e}. Expected {{\"q\":\"...\",\"limit\":5}}"));
        format!("invalid completion JSON: {what}")
    })?;
    body.into_complete_request(mapper)
}

/// Whether the index has a field to filter by with the name of an option, such as `profile`. In a query
/// string that is a filter, because a search without it would find more than it should. Such an index takes
/// the option in a POST body only.
fn is_own_filter(mapper: &DocMapper, name: &str) -> bool {
    name != "q" && mapper.has_filter(name)
}

fn percent_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                };
                if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    return Err(format!("invalid percent-encoding in {input:?}"));
                }
            }
            b'%' => return Err(format!("truncated percent-encoding in {input:?}")),
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| format!("invalid UTF-8 in query parameter {input:?}"))
}

fn parse_bool_param(name: &str, val: &str) -> Result<bool, String> {
    if val == "1" || val.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if val == "0" || val.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        Err(format!("invalid `{name}` query parameter {val:?}: expected true|false|1|0"))
    }
}

/// The fields in `facets` or `sort` of a query string, such as `price,-created_at`.
fn names_in(list: &str) -> Value {
    list.split(',').map(str::trim).filter(|name| !name.is_empty()).collect()
}

/// Those in `weights`, such as `name:5,summary:0.5`.
fn weights_in(list: &str) -> Result<Value, String> {
    let one = |pair: &str| {
        let (name, weight) = pair.rsplit_once(':')?;
        Some((name.trim().to_owned(), weight.trim().parse::<f64>().ok()?.into()))
    };
    let all = list.split(',').map(one).collect::<Option<Map<String, Value>>>();
    all.map(Value::Object).ok_or_else(|| {
        format!("invalid `weights` query parameter {list:?}: expected names with numbers, such as name:5,summary:0.5")
    })
}

/// Reads a query string as the JSON body that asks the same. Whatever is not in `options` is a filter.
pub(crate) fn read_query_string<T: serde::de::DeserializeOwned>(
    qs: &str,
    mapper: &DocMapper,
    options: &str,
) -> Result<T, String> {
    let (mut asked, mut filter) = (Map::new(), Map::new());
    let (mut group_by_field, mut group_limit) = (None::<String>, None::<u64>);
    for pair in qs.split('&').filter(|s| !s.is_empty()) {
        let (key, val) = pair.split_once('=').unwrap_or((pair, ""));
        let (key, val) = (percent_decode(key)?, percent_decode(val)?);
        if !has_option(options, &key) || is_own_filter(mapper, &key) {
            mapper.check_filterable(&key).map_err(|why| {
                if mapper.has_field(&key) || why.contains("did you mean") {
                    return why;
                }
                meant_option(&key, options.split(", ")).map_or_else(
                    || format!("unknown query parameter `{key}` (use {options}, or a field to filter by)"),
                    |near| format!("unknown query parameter `{key}`; did you mean `{near}`?"),
                )
            })?;
            // With two values for one, a caller could mean either.
            if filter.insert(key.clone(), val.into()).is_some() {
                return Err(format!("query parameter `{key}` is repeated"));
            }
            continue;
        }
        // Without a value, the same as left out.
        if val.is_empty() && key != "q" {
            continue;
        }
        let read = match &*key {
            "group_by" => {
                group_by_field = Some(val);
                continue;
            }
            "group_limit" => {
                let wrong = |_| {
                    format!(
                        "invalid `group_limit` query parameter {val:?}: expected a whole number"
                    )
                };
                group_limit = Some(val.parse::<u64>().map_err(wrong)?);
                continue;
            }
            "q" | "highlight_pre" | "highlight_post" | "default_operator" => val.into(),
            "facets" | "sort" => names_in(&val),
            "weights" => weights_in(&val)?,
            "limit" | "offset" | "snippet_chars" | "search_timeout_ms" => {
                let unit = if key == "search_timeout_ms" {
                    "whole milliseconds"
                } else {
                    "a whole number"
                };
                let wrong = |_| format!("invalid `{key}` query parameter {val:?}: expected {unit}");
                val.parse::<u64>().map_err(wrong)?.into()
            }
            _ => parse_bool_param(&key, &val)?.into(),
        };
        asked.insert(key, read);
    }
    if let Some(field) = group_by_field {
        let value = match group_limit {
            Some(limit) => serde_json::json!({ "field": field, "limit": limit }),
            None => Value::String(field),
        };
        asked.insert("group_by".to_owned(), value);
    } else if group_limit.is_some() {
        return Err("`group_limit` requires `group_by`".to_owned());
    }
    if !asked.contains_key("q") {
        return Err(
            "missing required query parameter `q` (example: ?q=overtime&limit=20)".to_owned()
        );
    }
    asked.insert("filter".to_owned(), Value::Object(filter));
    serde_json::from_value(Value::Object(asked)).map_err(|e| e.to_string())
}

fn write_json_err(buf: &mut Vec<u8>, code: &str, msg: &str) {
    buf.clear();
    buf.extend_from_slice(b"{\"ok\":false,\"code\":");
    let _ = serde_json::to_writer(&mut *buf, code);
    buf.extend_from_slice(b",\"error\":");
    let _ = serde_json::to_writer(&mut *buf, msg);
    buf.push(b'}');
}

/// Up to this size, joining an answer to its header costs less than writing two parts.
const JOINED_BODY_MAX: usize = 16 * 1024;

fn write_both(out: &mut impl Write, head: &mut Vec<u8>, body: &[u8]) -> std::io::Result<()> {
    if body.len() <= JOINED_BODY_MAX {
        head.extend_from_slice(body);
        return out.write_all(head);
    }
    let mut parts = [IoSlice::new(head), IoSlice::new(body)];
    let mut rest = &mut parts[..];
    while !rest.is_empty() {
        match out.write_vectored(rest) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => IoSlice::advance_slices(&mut rest, n),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn push_cors(head: &mut Vec<u8>, origin: Option<&str>) {
    if let Some(origin) = origin {
        let _ = write!(
            head,
            "Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Methods: GET, POST, PUT, PATCH, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: content-type, authorization\r\nAccess-Control-Expose-Headers: X-TalonSearch-Id-Type\r\n"
        );
    }
}

fn write_http_response<W: Write>(
    out: &mut W,
    head: &mut Vec<u8>,
    status: &str,
    body: &[u8],
    close_conn: bool,
    cors_origin: Option<&str>,
    extra_header: Option<&str>,
) -> std::io::Result<()> {
    head.clear();
    if !close_conn && cors_origin.is_none() && extra_header.is_none() && status == "200 OK" {
        head.extend_from_slice(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: ",
        );
        push_number(head, body.len() as u64);
        head.extend_from_slice(b"\r\nConnection: keep-alive\r\n\r\n");
        return write_both(out, head, body);
    }
    let conn = if close_conn { "close" } else { "keep-alive" };
    let _ = write!(
        head,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: {conn}\r\n",
        body.len()
    );
    if extra_header.is_none_or(|h| !h.starts_with("Content-Type: ")) {
        head.extend_from_slice(b"Content-Type: application/json\r\n");
    }
    push_cors(head, cors_origin);
    if let Some(h) = extra_header {
        head.extend_from_slice(h.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    write_both(out, head, body)
}

enum ConnStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl ConnStream {
    fn set_read_timeout(&self, dur: Option<Duration>) {
        match self {
            Self::Tcp(s) => {
                let _ = s.set_read_timeout(dur);
            }
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.set_read_timeout(dur);
            }
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) {
        match self {
            Self::Tcp(s) => {
                let _ = s.set_write_timeout(dur);
            }
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.set_write_timeout(dur);
            }
        }
    }

    #[cfg(unix)]
    fn raw_fd(&self) -> RawFd {
        match self {
            Self::Tcp(s) => s.as_raw_fd(),
            Self::Unix(s) => s.as_raw_fd(),
        }
    }
}

impl Read for ConnStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for ConnStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn write_vectored(&mut self, parts: &[IoSlice<'_>]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write_vectored(parts),
            #[cfg(unix)]
            Self::Unix(s) => s.write_vectored(parts),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

#[cfg(unix)]
struct ManagedConn {
    reader: BufReader<ConnStream>,
    _guard: ConnGuard,
    last_active: Instant,
    /// True when dispatched from `IdlePoller` (data already readable) so we read immediately.
    from_poller: bool,
    /// Cached `SO_RCVTIMEO` state (`0 = unset`, `1 = hot 2ms`, `2 = idle 30s`) to avoid redundant
    /// `setsockopt` syscalls on every hot keep-alive request.
    timeout_state: u8,
}

struct WorkerScratch {
    req_line: Vec<u8>,
    sender: Sender,
    hline: Vec<u8>,
    body: Vec<u8>,
    json_buf: Vec<u8>,
    head: Vec<u8>,
    /// The answer to send with `ServeOutcome::SendIds`.
    ids: Option<ids::Answer>,
}

impl WorkerScratch {
    fn new() -> Self {
        Self {
            req_line: Vec::with_capacity(256),
            sender: Sender::default(),
            hline: Vec::with_capacity(256),
            body: Vec::with_capacity(4096),
            json_buf: Vec::with_capacity(4096),
            head: Vec::with_capacity(4352),
            ids: None,
        }
    }

    /// Gives back what one large request needed. Runs after every request, however it ended.
    fn trim(&mut self) {
        for buf in [&mut self.body, &mut self.json_buf] {
            if buf.capacity() > 64 * 1024 {
                *buf = Vec::with_capacity(4096);
            }
        }
    }
}

/// How long a worker waits for its next request before it ends, with the memory that it has.
#[cfg(unix)]
const WORKER_WAITS: Duration = Duration::from_secs(90);
/// So many always stay, so that the first requests after a quiet time do not wait for a thread.
#[cfg(unix)]
const WORKERS_KEPT: usize = 4;

/// The requests that wait, and the workers.
#[cfg(unix)]
#[derive(Default)]
struct Work {
    conns: VecDeque<ManagedConn>,
    workers: usize,
    /// Of these, the ones that wait for a request.
    waiting: usize,
    /// Threads that are none of the workers until their client goes on.
    aside: usize,
}

/// Worker pool that grows with the requests + Unix `poll(2)` idle keep-alive multiplexer.
/// Active hot clients stay pinned on a worker thread for up to 2 ms between requests (zero poll
/// overhead); idle sockets park in one `poll(2)` thread so `talonsearchd` serves 10,000+
/// concurrent keep-alive connections without per-connection thread spawns or async-runtime bloat.
#[cfg(unix)]
struct ServerRuntime {
    reg: Arc<IndexRegistry>,
    worker_count: usize,
    /// `WORKER_WAITS`, but for tests.
    worker_waits: Duration,
    /// `REST_AFTER`, but for tests.
    rest_after: Duration,
    busy_workers: AtomicUsize,
    work: Mutex<Work>,
    work_cv: Condvar,
    park_queue: Mutex<Vec<ManagedConn>>,
    wake_wr: RawFd,
}

#[cfg(not(unix))]
struct ServerRuntime {
    reg: Arc<IndexRegistry>,
}

#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "POSIX self-pipe for waking the single poll(2) idle keep-alive multiplexer"
)]
fn create_nonblocking_pipe() -> std::io::Result<(RawFd, RawFd)> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    for fd in fds {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags >= 0 {
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }
        let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if fd_flags >= 0 {
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) };
        }
    }
    Ok((fds[0], fds[1]))
}

#[cfg(unix)]
#[expect(unsafe_code, reason = "write 1 wake byte to non-blocking self-pipe")]
fn wake_pipe(fd: RawFd) {
    let byte: u8 = 1;
    let _ = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
}

#[cfg(unix)]
#[expect(unsafe_code, reason = "drain non-blocking self-pipe and run libc::poll")]
fn poll_fds_and_drain(fds: &mut [libc::pollfd], wake_rd: RawFd, timeout_ms: i32) -> i32 {
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if rc > 0 && (fds[0].revents & libc::POLLIN) != 0 {
        let mut sink = [0u8; 64];
        while unsafe { libc::read(wake_rd, sink.as_mut_ptr().cast(), sink.len()) } > 0 {}
    }
    rc
}

#[cfg(not(unix))]
impl ServerRuntime {
    fn start(reg: Arc<IndexRegistry>) -> std::io::Result<Arc<Self>> {
        let resting = Arc::clone(&reg);
        thread::spawn(move || {
            let mut rests = Rests::new(REST_AFTER);
            loop {
                thread::sleep(rests.look(&resting));
            }
        });
        Ok(Arc::new(Self { reg }))
    }

    fn accept_stream(&self, mut stream: ConnStream) {
        let Some(guard) = self.reg.admit(&mut stream) else { return };
        stream.set_read_timeout(Some(IDLE_READ_TIMEOUT));
        let reg = Arc::clone(&self.reg);
        thread::spawn(move || {
            let _guard = guard;
            let mut reader = BufReader::with_capacity(CONN_BUF_CAP, stream);
            let mut scratch = WorkerScratch::new();
            loop {
                let outcome =
                    serve_one_http_request(&mut reader, &reg, &mut scratch, false, Place::alone());
                scratch.trim();
                let goes_on = match (outcome, scratch.ids.take()) {
                    (ServeOutcome::SendIds, Some(ids)) => {
                        ids.send(reader.get_mut(), reg.cors_origin.as_deref()).unwrap_or(false)
                    }
                    (outcome, _) => outcome == ServeOutcome::KeepHot,
                };
                if !goes_on {
                    break;
                }
            }
        });
    }
}

#[cfg(unix)]
impl ServerRuntime {
    fn start(reg: Arc<IndexRegistry>) -> std::io::Result<Arc<Self>> {
        Self::start_with(reg, WORKER_WAITS, REST_AFTER)
    }

    fn start_with(
        reg: Arc<IndexRegistry>,
        worker_waits: Duration,
        rest_after: Duration,
    ) -> std::io::Result<Arc<Self>> {
        let worker_count = default_threads().clamp(8, 32);
        let (wake_rd, wake_wr) = create_nonblocking_pipe()?;
        let rt = Arc::new(Self {
            reg,
            worker_count,
            worker_waits,
            rest_after,
            busy_workers: AtomicUsize::new(0),
            work: Mutex::new(Work { workers: WORKERS_KEPT, ..Work::default() }),
            work_cv: Condvar::new(),
            park_queue: Mutex::new(Vec::with_capacity(256)),
            wake_wr,
        });

        for _ in 0..WORKERS_KEPT {
            let rt_w = Arc::clone(&rt);
            thread::spawn(move || rt_w.worker_loop());
        }

        let rt_p = Arc::clone(&rt);
        thread::spawn(move || rt_p.poller_loop(wake_rd));

        Ok(rt)
    }

    fn should_stay_hot(&self) -> bool {
        let hot_cap = self.worker_count.saturating_sub(4).max(1);
        self.busy_workers.load(Ordering::Relaxed) < hot_cap && self.work.lock().conns.is_empty()
    }

    fn enqueue_work(self: &Arc<Self>, conn: ManagedConn) {
        let mut work = self.work.lock();
        work.conns.push_back(conn);
        self.wake_worker(work);
    }

    /// Finds a worker for the requests that wait.
    fn wake_worker(self: &Arc<Self>, mut work: MutexGuard<'_, Work>) {
        // One that was woken still counts until it has the lock.
        let is_more_wanted = work.conns.len() > work.waiting && work.workers < self.worker_count;
        work.workers += usize::from(is_more_wanted);
        drop(work);
        if is_more_wanted {
            let rt = Arc::clone(self);
            if thread::Builder::new().spawn(move || rt.worker_loop()).is_ok() {
                return;
            }
            // Those that are there have to do it.
            self.work.lock().workers -= 1;
        }
        self.work_cv.notify_one();
    }

    fn park_idle(&self, mut conn: ManagedConn) {
        conn.last_active = Instant::now();
        conn.from_poller = false;
        self.park_queue.lock().push(conn);
        wake_pipe(self.wake_wr);
    }

    fn accept_stream(self: &Arc<Self>, mut stream: ConnStream) {
        let Some(guard) = self.reg.admit(&mut stream) else { return };
        let conn = ManagedConn {
            reader: BufReader::with_capacity(CONN_BUF_CAP, stream),
            _guard: guard,
            last_active: Instant::now(),
            from_poller: false,
            timeout_state: 0,
        };
        if self.should_stay_hot() {
            self.enqueue_work(conn);
        } else {
            // Under high concurrency, park newly accepted sockets straight into `poll(2)` so
            // thousands of idle keep-alive connections never stall the fixed worker pool.
            self.park_idle(conn);
        }
    }

    fn worker_loop(self: &Arc<Self>) {
        let mut scratch = WorkerScratch::new();
        loop {
            let mut conn = {
                let mut work = self.work.lock();
                // One that was aside has come back, and others have its place.
                if work.workers > self.worker_count {
                    work.workers -= 1;
                    return;
                }
                loop {
                    if let Some(conn) = work.conns.pop_front() {
                        break conn;
                    }
                    work.waiting += 1;
                    let waited = self.work_cv.wait_for(&mut work, self.worker_waits);
                    work.waiting -= 1;
                    if waited.timed_out() && work.conns.is_empty() && work.workers > WORKERS_KEPT {
                        work.workers -= 1;
                        return;
                    }
                }
            };
            self.busy_workers.fetch_add(1, Ordering::AcqRel);
            let mut first_from_poller = conn.from_poller;
            loop {
                let use_hot_timeout = !first_from_poller && conn.reader.buffer().is_empty();
                first_from_poller = false;

                if use_hot_timeout && !self.should_stay_hot() {
                    self.park_idle(conn);
                    break;
                }

                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve_one_http_request(
                        &mut conn.reader,
                        &self.reg,
                        &mut scratch,
                        use_hot_timeout,
                        &mut conn.timeout_state,
                        Place::in_pool(self),
                    )
                }))
                .unwrap_or_else(|_| {
                    talonsearch_core::log!(
                        "talonsearchd: recovered from worker panic; closing connection"
                    );
                    ServeOutcome::Close
                });
                scratch.trim();
                match outcome {
                    ServeOutcome::KeepHot => {}
                    ServeOutcome::ParkIdle => {
                        self.park_idle(conn);
                        break;
                    }
                    ServeOutcome::SendIds => {
                        if let Some(ids) = scratch.ids.take() {
                            self.send_ids(conn, ids);
                        }
                        break;
                    }
                    ServeOutcome::Close => break,
                }
            }
            self.busy_workers.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Sends a large answer from a thread of its own, so that a client that reads slowly keeps no worker.
    fn send_ids(self: &Arc<Self>, mut conn: ManagedConn, ids: ids::Answer) {
        let rt = Arc::clone(self);
        let send = move || {
            let cors = rt.reg.cors_origin.as_deref();
            conn.reader.get_ref().set_write_timeout(Some(WRITE_TIMEOUT));
            if ids.send(conn.reader.get_mut(), cors).unwrap_or(false) {
                conn.reader.get_ref().set_write_timeout(Some(place::WRITE_WAIT));
                if conn.reader.buffer().is_empty() {
                    rt.park_idle(conn);
                } else {
                    // The next request is here already, which the poller would not see.
                    rt.enqueue_work(conn);
                }
            }
        };
        if let Err(e) = thread::Builder::new().name("ids".to_owned()).spawn(send) {
            talonsearch_core::log!("talonsearchd: no thread for an answer with IDs: {e}");
        }
    }

    #[cfg(target_os = "linux")]
    fn poller_loop(self: &Arc<Self>, wake_rd: RawFd) {
        // O(ready) Linux epoll poller for up to 10,000 idle keep-alive sockets (eliminates O(C)
        // `poll(2)` array rebuilds on every park/wake).
        const WAKE_TOKEN: u64 = u64::MAX;
        #[expect(unsafe_code, reason = "Linux epoll_create1 for O(ready) idle socket polling")]
        let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epfd < 0 {
            self.poller_loop_poll(wake_rd);
            return;
        }
        let mut wake_ev = libc::epoll_event { events: libc::EPOLLIN as u32, u64: WAKE_TOKEN };
        #[expect(unsafe_code, reason = "register wakeup pipe fd on epoll instance")]
        let wake_rc =
            unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, wake_rd, &raw mut wake_ev) };
        if wake_rc < 0 {
            #[expect(unsafe_code, reason = "close epoll fd before falling back to poll(2)")]
            unsafe {
                libc::close(epfd);
            }
            self.poller_loop_poll(wake_rd);
            return;
        }

        let mut idle: std::collections::HashMap<RawFd, ManagedConn> =
            std::collections::HashMap::with_capacity(256);
        let mut events = vec![libc::epoll_event { events: 0, u64: 0 }; 256];
        let mut last_sweep = Instant::now();
        let mut rests = Rests::new(self.rest_after);

        loop {
            {
                let mut incoming = self.park_queue.lock();
                for c in incoming.drain(..) {
                    let fd = c.reader.get_ref().raw_fd();
                    let mut ev = libc::epoll_event {
                        events: (libc::EPOLLIN | libc::EPOLLRDHUP) as u32,
                        u64: fd as u64,
                    };
                    #[expect(unsafe_code, reason = "register idle socket fd on epoll instance")]
                    let rc = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, fd, &raw mut ev) };
                    if rc == 0 {
                        idle.insert(fd, c);
                    }
                }
            }

            let until_look = rests.look(&self.reg).as_millis() as i32 + 1;
            let timeout_ms = if idle.is_empty() { until_look } else { until_look.min(1000) };
            #[expect(unsafe_code, reason = "wait for ready idle sockets via epoll_wait")]
            let n = unsafe {
                libc::epoll_wait(epfd, events.as_mut_ptr(), events.len() as i32, timeout_ms)
            };
            if n < 0 {
                if std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                    thread::sleep(Duration::from_millis(5));
                }
                continue;
            }
            if n > 0 {
                for ev in &events[..n as usize] {
                    if ev.u64 == WAKE_TOKEN {
                        let mut drain = [0u8; 64];
                        #[expect(unsafe_code, reason = "drain non-blocking wakeup pipe")]
                        while unsafe { libc::read(wake_rd, drain.as_mut_ptr().cast(), drain.len()) }
                            > 0
                        {}
                    } else {
                        let fd = ev.u64 as RawFd;
                        #[expect(unsafe_code, reason = "remove ready socket from epoll instance")]
                        let _ = unsafe {
                            libc::epoll_ctl(epfd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut())
                        };
                        if let Some(mut c) = idle.remove(&fd) {
                            c.from_poller = true;
                            self.enqueue_work(c);
                        }
                    }
                }
            }
            let now = Instant::now();
            if !idle.is_empty() && now.duration_since(last_sweep) >= Duration::from_secs(1) {
                last_sweep = now;
                idle.retain(|&fd, c| {
                    if now.duration_since(c.last_active) >= IDLE_READ_TIMEOUT {
                        #[expect(unsafe_code, reason = "remove expired idle socket from epoll")]
                        let _ = unsafe {
                            libc::epoll_ctl(epfd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut())
                        };
                        false
                    } else {
                        true
                    }
                });
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn poller_loop(self: &Arc<Self>, wake_rd: RawFd) {
        self.poller_loop_poll(wake_rd);
    }

    fn poller_loop_poll(self: &Arc<Self>, wake_rd: RawFd) {
        let mut idle: Vec<ManagedConn> = Vec::with_capacity(256);
        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(257);
        let mut rests = Rests::new(self.rest_after);
        loop {
            {
                let mut incoming = self.park_queue.lock();
                if !incoming.is_empty() {
                    idle.append(&mut *incoming);
                }
            }
            pfds.clear();
            pfds.push(libc::pollfd { fd: wake_rd, events: libc::POLLIN, revents: 0 });
            for c in &idle {
                pfds.push(libc::pollfd {
                    fd: c.reader.get_ref().raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let until_look = rests.look(&self.reg).as_millis() as i32 + 1;
            let timeout_ms = if idle.is_empty() { until_look } else { until_look.min(1000) };
            let rc = poll_fds_and_drain(&mut pfds, wake_rd, timeout_ms);
            if rc < 0 {
                continue;
            }
            let now = Instant::now();
            let mut i = 0usize;
            while i < idle.len() {
                let rev = pfds[i + 1].revents;
                if rev != 0 {
                    let mut c = idle.swap_remove(i);
                    pfds.swap_remove(i + 1);
                    c.from_poller = true;
                    self.enqueue_work(c);
                } else if now.duration_since(idle[i].last_active) >= IDLE_READ_TIMEOUT {
                    idle.swap_remove(i);
                    pfds.swap_remove(i + 1);
                } else {
                    i += 1;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServeOutcome {
    KeepHot,
    #[cfg(unix)]
    ParkIdle,
    SendIds,
    Close,
}

enum LineRead {
    Ok,
    Eof,
    /// Nothing has come yet.
    IdleTimeout,
    /// The request does not come fast enough.
    TooSlow,
    TooLong,
    InvalidUtf8,
}

const MAX_HTTP_TOTAL_HEADER_BYTES: usize = 64 * 1024;

/// Reads the head of one request. Looks at the clock only when it has to wait for a client.
#[derive(Default)]
struct HeadReader {
    /// Set when the client lets the server wait within a request.
    deadline: Option<Instant>,
}

impl HeadReader {
    /// Zero-allocation bounded line reader: reuses `out` across every HTTP request line and header.
    /// The first wait of an idle connection is as long as the socket says. Each later one lasts for the time
    /// that is left, and leaves another read timeout behind.
    fn read_line(
        &mut self,
        r: &mut BufReader<ConnStream>,
        out: &mut Vec<u8>,
        may_be_idle: bool,
        place: &mut Place<'_>,
    ) -> LineRead {
        out.clear();
        loop {
            let is_idle = may_be_idle && out.is_empty();
            if !is_idle && r.buffer().is_empty() {
                let now = Instant::now();
                let deadline = *self.deadline.get_or_insert(now + HEAD_TIMEOUT);
                let left = deadline.saturating_duration_since(now);
                let Some(wait) = place.wait(HEAD_TIMEOUT.saturating_sub(left), left) else {
                    return LineRead::TooSlow;
                };
                r.get_ref().set_read_timeout(Some(wait));
            }
            let buf = match r.fill_buf() {
                Ok(b) => b,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if is_idle {
                        return LineRead::IdleTimeout;
                    }
                    // The time that is left tells whether that was too long.
                    continue;
                }
                Err(_) => return LineRead::Eof,
            };
            if buf.is_empty() {
                if out.is_empty() {
                    return LineRead::Eof;
                }
                break;
            }
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                if out.len() + pos + 1 > MAX_HTTP_HEADER_BYTES {
                    r.consume(pos + 1);
                    return LineRead::TooLong;
                }
                out.extend_from_slice(&buf[..=pos]);
                r.consume(pos + 1);
                break;
            }
            let n = buf.len();
            if out.len() + n > MAX_HTTP_HEADER_BYTES {
                r.consume(n);
                return LineRead::TooLong;
            }
            out.extend_from_slice(buf);
            r.consume(n);
        }
        if std::str::from_utf8(out).is_ok() {
            LineRead::Ok
        } else {
            LineRead::InvalidUtf8
        }
    }
}

#[derive(PartialEq, Eq)]
enum BodyRead {
    Whole,
    TooSlow,
    Eof,
}

/// Reads a body of `len` bytes that comes at least as fast as `BODY_LEAST` says. Leaves another read
/// timeout behind when it had to wait. Takes 1 MiB of memory at first, and more only as more has come.
fn read_body(
    reader: &mut BufReader<ConnStream>,
    body: &mut Vec<u8>,
    len: usize,
    place: &mut Place<'_>,
) -> BodyRead {
    const STEP: usize = 1024 * 1024;
    body.clear();
    body.reserve_exact(len.min(STEP));
    let here = reader.buffer().len().min(len);
    body.extend_from_slice(&reader.buffer()[..here]);
    reader.consume(here);
    if here == len {
        return BodyRead::Whole;
    }
    let mut got = here;
    let started = Instant::now();
    let (mut window_end, mut wanted) = (started + BODY_WINDOW, got + BODY_LEAST);
    while got < len {
        let now = Instant::now();
        if got >= wanted {
            (window_end, wanted) = (now + BODY_WINDOW, got + BODY_LEAST);
        }
        let left = window_end.saturating_duration_since(now);
        let Some(wait) = place.wait(now - started, left) else { return BodyRead::TooSlow };
        if got == body.len() {
            body.resize(len.min(got + STEP), 0);
        }
        reader.get_ref().set_read_timeout(Some(wait));
        match reader.read(&mut body[got..]) {
            Ok(0) => return BodyRead::Eof,
            Ok(n) => got += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            // The time that is left tells whether that was too long.
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return BodyRead::Eof,
        }
    }
    BodyRead::Whole
}

/// Reads what a client still sends after its request was refused, for a second at most. Many read the
/// answer only once they have sent everything, and closing the connection earlier would lose it.
fn discard_body(reader: &mut BufReader<ConnStream>, mut left: usize, place: &mut Place<'_>) {
    if left > reader.buffer().len() && !place.leave() {
        return;
    }
    let end = Instant::now() + Duration::from_secs(1);
    while left > 0 {
        let time = end.saturating_duration_since(Instant::now());
        if time.is_zero() {
            return;
        }
        reader.get_ref().set_read_timeout(Some(time));
        let Ok(got @ 1..) = reader.fill_buf().map(<[u8]>::len) else { return };
        let got = got.min(left);
        reader.consume(got);
        left -= got;
    }
}

fn send_err_close<W: Write>(
    w: &mut W,
    json_buf: &mut Vec<u8>,
    head: &mut Vec<u8>,
    cors: Option<&str>,
    status: &str,
    code: &str,
    msg: &str,
) {
    write_json_err(json_buf, code, msg);
    let _ = write_http_response(w, head, status, json_buf, true, cors, None);
}

#[cfg(unix)]
#[inline]
fn ensure_read_timeout(stream: &ConnStream, state: &mut u8, hot: bool) {
    let want = if hot { 1 } else { 2 };
    if *state != want {
        stream.set_read_timeout(Some(if hot { HOT_KEEPALIVE_TIMEOUT } else { HEAD_TIMEOUT }));
        *state = want;
    }
}

/// Ends a connection whose request takes too long, so that its thread is free for others.
fn too_slow(
    reader: &mut BufReader<ConnStream>,
    s: &mut WorkerScratch,
    cors: Option<&str>,
) -> ServeOutcome {
    send_err_close(
        reader.get_mut(),
        &mut s.json_buf,
        &mut s.head,
        cors,
        "408 Request Timeout",
        "request_too_slow",
        "the request came too slowly: its headers may take 10 s, and of a body at least 512 KiB have to come every 15 s",
    );
    ServeOutcome::Close
}

fn serve_one_http_request(
    reader: &mut BufReader<ConnStream>,
    reg: &IndexRegistry,
    s: &mut WorkerScratch,
    use_hot_timeout: bool,
    #[cfg(unix)] timeout_state: &mut u8,
    mut place: Place<'_>,
) -> ServeOutcome {
    let cors = reg.cors_origin.as_deref();
    let mut head = HeadReader::default();

    #[cfg(unix)]
    ensure_read_timeout(reader.get_ref(), timeout_state, use_hot_timeout);
    #[cfg(not(unix))]
    let _ = use_hot_timeout;

    for empty_lines in 0..=MAX_EMPTY_LINES {
        let req_line_res = head.read_line(reader, &mut s.req_line, empty_lines == 0, &mut place);
        match req_line_res {
            LineRead::Eof => return ServeOutcome::Close,
            LineRead::IdleTimeout => {
                #[cfg(unix)]
                if use_hot_timeout && *timeout_state == 1 {
                    return ServeOutcome::ParkIdle;
                }
                return ServeOutcome::Close;
            }
            LineRead::TooSlow => return too_slow(reader, s, cors),
            LineRead::TooLong => {
                send_err_close(
                    reader.get_mut(),
                    &mut s.json_buf,
                    &mut s.head,
                    cors,
                    "431 Request Header Fields Too Large",
                    "header_too_large",
                    "request line exceeds 16 KiB",
                );
                return ServeOutcome::Close;
            }
            LineRead::InvalidUtf8 => {
                send_err_close(
                    reader.get_mut(),
                    &mut s.json_buf,
                    &mut s.head,
                    cors,
                    "400 Bad Request",
                    "invalid_request_line",
                    "request line is not valid UTF-8",
                );
                return ServeOutcome::Close;
            }
            LineRead::Ok => {}
        }
        let line = std::str::from_utf8(&s.req_line).unwrap_or("").trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("/");
        let version = parts.next().unwrap_or("HTTP/1.1");
        let (path_only, query_str) = target.split_once('?').unwrap_or((target, ""));

        let mut content_length: Option<usize> = None;
        let mut bad_content_length = false;
        let mut is_chunked = false;
        let mut expect_continue = false;
        let (mut js_numbers, mut accepted) = (false, ids::Accepted::default());
        let mut close_conn = version.eq_ignore_ascii_case("HTTP/1.0");
        let mut total_hdr_bytes = s.req_line.len();
        let is_tcp = matches!(reader.get_ref(), ConnStream::Tcp(_));
        s.sender.clear();

        loop {
            let hdr_res = head.read_line(reader, &mut s.hline, false, &mut place);
            match hdr_res {
                LineRead::Eof | LineRead::IdleTimeout => return ServeOutcome::Close,
                LineRead::TooSlow => return too_slow(reader, s, cors),
                LineRead::TooLong => {
                    send_err_close(
                        reader.get_mut(),
                        &mut s.json_buf,
                        &mut s.head,
                        cors,
                        "431 Request Header Fields Too Large",
                        "header_too_large",
                        "HTTP header exceeds 16 KiB",
                    );
                    return ServeOutcome::Close;
                }
                LineRead::InvalidUtf8 => {
                    send_err_close(
                        reader.get_mut(),
                        &mut s.json_buf,
                        &mut s.head,
                        cors,
                        "400 Bad Request",
                        "invalid_header",
                        "HTTP header is not valid UTF-8",
                    );
                    return ServeOutcome::Close;
                }
                LineRead::Ok => {}
            }
            total_hdr_bytes += s.hline.len();
            if total_hdr_bytes > MAX_HTTP_TOTAL_HEADER_BYTES {
                send_err_close(
                    reader.get_mut(),
                    &mut s.json_buf,
                    &mut s.head,
                    cors,
                    "431 Request Header Fields Too Large",
                    "header_too_large",
                    "total HTTP headers exceed 64 KiB",
                );
                return ServeOutcome::Close;
            }
            let h = std::str::from_utf8(&s.hline).unwrap_or("").trim_end_matches(['\r', '\n']);
            if h.is_empty() {
                break;
            }
            if is_tcp && s.sender.repeated_host(h) {
                continue;
            }
            if let Some((k, v)) = h.split_once(':') {
                let val = v.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    match val.parse::<usize>() {
                        Ok(n) if content_length.is_none() || content_length == Some(n) => {
                            content_length = Some(n);
                        }
                        _ => bad_content_length = true,
                    }
                } else if k.eq_ignore_ascii_case("transfer-encoding")
                    && val.as_bytes().windows(7).any(|w| w.eq_ignore_ascii_case(b"chunked"))
                {
                    is_chunked = true;
                } else if k.eq_ignore_ascii_case("expect")
                    && val.eq_ignore_ascii_case("100-continue")
                {
                    expect_continue = true;
                } else if k.eq_ignore_ascii_case("content-type") {
                    js_numbers |= has_js_numbers(val);
                } else if k.eq_ignore_ascii_case("accept") {
                    accepted.add(val);
                } else if k.eq_ignore_ascii_case("connection") {
                    for tok in val.split(',').map(str::trim) {
                        if tok.eq_ignore_ascii_case("close") {
                            close_conn = true;
                        } else if tok.eq_ignore_ascii_case("keep-alive")
                            && version.eq_ignore_ascii_case("HTTP/1.0")
                        {
                            close_conn = false;
                        }
                    }
                } else if is_tcp {
                    s.sender.takes(k, val);
                }
            }
        }

        if let Some((status, code, why)) = reg.sites.refuses(&mut s.sender) {
            send_err_close(
                reader.get_mut(),
                &mut s.json_buf,
                &mut s.head,
                cors,
                status,
                code,
                &why,
            );
            if !expect_continue {
                let left = content_length.unwrap_or(0);
                discard_body(reader, left.min(MAX_HTTP_BODY_BYTES), &mut place);
            }
            return ServeOutcome::Close;
        }
        if bad_content_length {
            send_err_close(
                reader.get_mut(),
                &mut s.json_buf,
                &mut s.head,
                cors,
                "400 Bad Request",
                "invalid_content_length",
                "invalid or conflicting Content-Length header",
            );
            return ServeOutcome::Close;
        }
        if is_chunked {
            send_err_close(
                reader.get_mut(),
                &mut s.json_buf,
                &mut s.head,
                cors,
                "501 Not Implemented",
                "unsupported_transfer_encoding",
                "Transfer-Encoding: chunked is not supported; send a Content-Length header",
            );
            return ServeOutcome::Close;
        }
        let content_length = content_length.unwrap_or(0);
        let most = if brings_documents(method, path_only) {
            MAX_HTTP_BODY_BYTES
        } else {
            MAX_QUESTION_BYTES
        };
        if content_length > most {
            send_err_close(
                reader.get_mut(),
                &mut s.json_buf,
                &mut s.head,
                cors,
                "413 Payload Too Large",
                "payload_too_large",
                &format!("the body of this request may have {} MiB at most", most >> 20),
            );
            if !expect_continue {
                discard_body(reader, content_length.min(MAX_HTTP_BODY_BYTES), &mut place);
            }
            return ServeOutcome::Close;
        }
        // From here on, a commit on another connection knows of the batch.
        let arriving = arriving_batch(reg, method, path_only);
        if expect_continue
            && content_length > 0
            && reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n").is_err()
        {
            return ServeOutcome::Close;
        }

        // Requests that came in one piece, which nearly all do, need no system call for this.
        let waits = head.deadline.is_some() || content_length > reader.buffer().len();
        s.body.clear();
        if content_length > 0 {
            match read_body(reader, &mut s.body, content_length, &mut place) {
                BodyRead::Whole => {}
                BodyRead::TooSlow => return too_slow(reader, s, cors),
                BodyRead::Eof => return ServeOutcome::Close,
            }
        }
        if waits {
            #[cfg(unix)]
            {
                *timeout_state = 0;
            }
            #[cfg(not(unix))]
            reader.get_ref().set_read_timeout(Some(IDLE_READ_TIMEOUT));
        }
        place.come_back();

        let (status, extra_hdr) = dispatch_http_with_admitted(
            method,
            path_only,
            query_str,
            &s.body,
            (js_numbers, accepted),
            reg,
            arriving.as_ref(),
            &mut s.json_buf,
            &mut s.ids,
        );
        // Before the client has the answer, after which it may commit.
        drop(arriving);
        if let Some(ids) = &mut s.ids {
            ids.close = close_conn;
            ids.is_http_10 = version.eq_ignore_ascii_case("HTTP/1.0");
            return ServeOutcome::SendIds;
        }
        if write_http_response(
            &mut Patient::new(reader.get_mut(), &mut place),
            &mut s.head,
            status,
            &s.json_buf,
            close_conn,
            reg.cors_origin.as_deref(),
            extra_hdr,
        )
        .is_err()
        {
            return ServeOutcome::Close;
        }
        if close_conn {
            return ServeOutcome::Close;
        }
        return ServeOutcome::KeepHot;
    }
    // Only empty lines.
    ServeOutcome::Close
}

/// The parts of a path between its slashes. A path with more slashes in front names no route, so that a rule
/// of a proxy for `/aliases/` also holds for `//aliases/`.
fn segments(path: &str) -> std::str::Split<'_, char> {
    path.strip_prefix('/').unwrap_or_default().split('/')
}

/// Announces the batch that a request brings to an open sync, which cannot be committed until it is there.
fn arriving_batch(reg: &IndexRegistry, method: &str, path: &str) -> Option<AdmittedBatch> {
    // Reads the path as `dispatch_http` does.
    let mut parts = segments(path);
    let is_index = parts.next() == Some("indexes");
    let (name, route, id) = (parts.next()?, parts.next()?, parts.next()?);
    let is_batch = is_index && method == "POST" && route == "sync" && parts.next().is_none();
    if !is_batch {
        return None;
    }
    let pin = reg.sync_pin(name, id)?;
    let eng = reg.catalog.load().indexes.get(&pin.physical).cloned()?;
    // Refused later, and must not hold up the sync that `serve` itself has open.
    if reg.is_managed(&pin.physical) {
        return None;
    }
    // The answer says why there is no such sync.
    let arriving = eng.sync_expect(&pin.core_sync_id).ok()?;
    Some(AdmittedBatch {
        physical: pin.physical,
        core_sync_id: pin.core_sync_id,
        eng: Arc::downgrade(&eng),
        _arriving: arriving,
    })
}

/// Whether a request writes documents, or makes an index, whose settings can have many synonyms.
fn brings_documents(method: &str, path: &str) -> bool {
    let mut parts = segments(path);
    let route = (parts.next(), parts.next(), parts.next(), parts.next());
    match route {
        (Some("indexes"), _, Some("documents"), Some("get")) => method != "POST",
        (Some("indexes"), Some(_), None | Some("documents" | "sync"), _) => true,
        _ => false,
    }
}

/// Whether a `Content-Type` such as `application/json; numbers=javascript` says that the numbers in
/// the body come from JavaScript, which rounds large ones. A parameter of this header needs no CORS
/// permission of its own, and a server that does not know it ignores it.
fn has_js_numbers(content_type: &str) -> bool {
    content_type.split([';', ',']).any(|p| p.trim().eq_ignore_ascii_case("numbers=javascript"))
}

type HttpReply = (&'static str, Option<&'static str>);

fn refuse(reg: &IndexRegistry) -> HttpReply {
    reg.refused.fetch_add(1, Ordering::Relaxed);
    ("400 Bad Request", None)
}

fn bad_document(json_buf: &mut Vec<u8>, msg: &str) -> HttpReply {
    write_json_err(json_buf, "invalid_document", msg);
    ("400 Bad Request", None)
}

/// Reports a failed engine write, blaming the request only when the engine did.
/// The `code` of an answer that needs a part of the index which cannot be read.
const INDEX_DAMAGED: &str = "index_damaged";
/// The `code` of an answer that has more than `MAX_ANSWER_BYTES`.
const ANSWER_TOO_LARGE: &str = "answer_too_large";

fn write_found(
    reg: &IndexRegistry,
    json_buf: &mut Vec<u8>,
    found: std::io::Result<SearchResponse>,
    mapper: &Arc<DocMapper>,
) -> HttpReply {
    match found {
        Ok(found) => {
            write_answer(json_buf, &found, mapper);
            ("200 OK", None)
        }
        Err(e) => write_unanswered(reg, json_buf, &e),
    }
}

/// Reports a search that began and has no answer.
fn write_unanswered(reg: &IndexRegistry, json_buf: &mut Vec<u8>, e: &std::io::Error) -> HttpReply {
    if e.kind() == ErrorKind::InvalidInput && !is_damaged(e) {
        write_json_err(json_buf, "invalid_query", &e.to_string());
        return refuse(reg);
    }
    if is_answer_too_large(e) {
        write_json_err(json_buf, ANSWER_TOO_LARGE, &e.to_string());
        reg.refused.fetch_add(1, Ordering::Relaxed);
        return ("413 Payload Too Large", None);
    }
    write_failed(json_buf, INDEX_DAMAGED, e)
}

fn write_failed(json_buf: &mut Vec<u8>, code: &str, e: &std::io::Error) -> HttpReply {
    let (status, code) = match e.kind() {
        _ if is_damaged(e) => ("500 Internal Server Error", INDEX_DAMAGED),
        _ if is_search_timeout(e) => ("503 Service Unavailable", "search_timeout"),
        ErrorKind::InvalidInput => ("400 Bad Request", "invalid_document"),
        ErrorKind::NotFound => ("404 Not Found", "sync_not_found"),
        // Without a number it is the engine that refuses, not the system.
        ErrorKind::PermissionDenied if e.raw_os_error().is_none() => ("403 Forbidden", "read_only"),
        ErrorKind::ResourceBusy => ("503 Service Unavailable", "index_busy"),
        _ => ("500 Internal Server Error", code),
    };
    write_json_err(json_buf, code, &e.to_string());
    (status, None)
}

fn write_sync_report(json_buf: &mut Vec<u8>, report: SyncReport) -> HttpReply {
    let _ = serde_json::to_writer(&mut *json_buf, &SyncResp { ok: true, report });
    ("200 OK", None)
}

fn path_id(mapper: &DocMapper, raw: &str) -> Result<DocRef, String> {
    // `+` is a literal in a path, unlike in a query string.
    mapper.parse_ref(&Value::String(percent_decode(&raw.replace('+', "%2B"))?))
}

/// Reads a partial document whose ID comes from the URL.
fn single_patch(mapper: &DocMapper, raw_id: &str, body: &[u8]) -> Result<DocPatch, String> {
    let id_text = percent_decode(&raw_id.replace('+', "%2B"))?;
    let mut fields = read_json_object(body).map_err(|e| format!("invalid JSON object: {e}"))?;
    let (id, key) = mapper.parse_id(&Value::String(id_text.clone()))?;
    if let Some(v) = fields.get(mapper.id_name()) {
        if mapper.parse_id(v)?.0 != id {
            return Err(format!(
                "the URL names document {id_text} but the body has a different ID"
            ));
        }
    }
    fields.remove(mapper.id_name());
    mapper.patch((id, key), fields)
}

fn method_not_allowed(
    json_buf: &mut Vec<u8>,
    msg: &str,
    allow: &'static str,
) -> (&'static str, Option<&'static str>) {
    write_json_err(json_buf, "method_not_allowed", msg);
    ("405 Method Not Allowed", Some(allow))
}

/// Reads what this caller sends. JavaScript rounds large numbers before it sends them.
fn mapper_for(mapper: &Arc<DocMapper>, js_numbers: bool) -> Arc<DocMapper> {
    if js_numbers {
        Arc::clone(mapper.for_javascript())
    } else {
        Arc::clone(mapper)
    }
}

/// Writes an answer to `json_buf`, except a large one with IDs, which goes to `ids`.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "tests call dispatch_http without admitted batch")
)]
#[expect(clippy::too_many_arguments, reason = "the request, the server and where the answer goes")]
fn dispatch_http(
    method: &str,
    path: &str,
    query_str: &str,
    body: &[u8],
    meta: (bool, ids::Accepted),
    reg: &IndexRegistry,
    json_buf: &mut Vec<u8>,
    ids: &mut Option<ids::Answer>,
) -> (&'static str, Option<&'static str>) {
    dispatch_http_with_admitted(method, path, query_str, body, meta, reg, None, json_buf, ids)
}

#[expect(clippy::too_many_arguments, reason = "the request, the server and where the answer goes")]
fn dispatch_http_with_admitted(
    method: &str,
    path: &str,
    query_str: &str,
    body: &[u8],
    (js_numbers, accepted): (bool, ids::Accepted),
    reg: &IndexRegistry,
    admitted: Option<&AdmittedBatch>,
    json_buf: &mut Vec<u8>,
    ids: &mut Option<ids::Answer>,
) -> (&'static str, Option<&'static str>) {
    json_buf.clear();
    if method == "OPTIONS" {
        return ("204 No Content", None);
    }
    if path == "/" {
        if method != "GET" {
            return method_not_allowed(
                json_buf,
                "method not allowed; use GET /",
                "Allow: GET, OPTIONS",
            );
        }
        let _ = write!(
            json_buf,
            "{{\"ok\":true,\"service\":\"talonsearchd\",\"version\":\"{}\",\"git_sha\":\"{}\",\"routes\":[\"GET /health\",\"GET /metrics\",\"GET /slow\",\"POST /search\",\"POST /msearch\",\"POST /complete\",\"GET /indexes\",\"POST|DELETE /indexes/:name\",\"GET /aliases\",\"PUT|DELETE /aliases/:name\",\"GET /indexes/:name/stats\",\"GET|POST /indexes/:name/search\",\"POST /indexes/:name/msearch\",\"GET|POST /indexes/:name/complete\",\"GET|POST /indexes/:name/ids\",\"POST|PUT|PATCH|DELETE /indexes/:name/documents\",\"POST /indexes/:name/documents/get\",\"GET|PATCH|DELETE /indexes/:name/documents/:id\",\"POST /indexes/:name/sync\",\"POST|DELETE /indexes/:name/sync/:id\",\"POST /indexes/:name/sync/:id/commit\",\"POST /indexes/:name/persist\",\"POST /indexes/:name/flush\",\"POST /indexes/:name/compact\"]}}",
            talonsearch_core::VERSION,
            talonsearch_core::GIT_SHA
        );
        return ("200 OK", None);
    }
    if path == "/health" {
        if method != "GET" {
            return method_not_allowed(
                json_buf,
                "method not allowed; use GET /health",
                "Allow: GET, OPTIONS",
            );
        }
        reg.refresh_read_only_live(&[]);
        let resp = HealthResp {
            ok: true,
            version: talonsearch_core::VERSION,
            git_sha: talonsearch_core::GIT_SHA,
            indexes: reg.list(),
            stale: reg.stale(),
            skipped_rows: reg.skipped_rows(),
            upgrading: reg.outdated(true),
            outdated: reg.outdated(false),
        };
        let _ = serde_json::to_writer(&mut *json_buf, &resp);
        return ("200 OK", None);
    }
    if path == "/metrics" || path == "/slow" {
        if method != "GET" {
            return method_not_allowed(
                json_buf,
                "method not allowed; use GET",
                "Allow: GET, OPTIONS",
            );
        }
        if path == "/slow" {
            reg.slow.write_json(json_buf);
            return ("200 OK", None);
        }
        reg.refresh_read_only_live(&[]);
        json_buf.extend_from_slice(metrics::prometheus(reg).as_bytes());
        return ("200 OK", Some(METRICS_TYPE));
    }
    if path == "/search" || path == "/complete" {
        return several::dispatch(method, path, query_str, (body, js_numbers), reg, json_buf);
    }
    if path == "/msearch" {
        return dispatch_heterogeneous_msearch(
            method,
            query_str,
            (body, js_numbers),
            reg,
            json_buf,
        );
    }
    if path == "/indexes" {
        if method != "GET" {
            return method_not_allowed(
                json_buf,
                "method not allowed; use GET /indexes",
                "Allow: GET, OPTIONS",
            );
        }
        reg.refresh_read_only_live(&[]);
        let _ = serde_json::to_writer(&mut *json_buf, &reg.list());
        return ("200 OK", None);
    }
    if path == "/aliases" {
        if method != "GET" {
            return method_not_allowed(
                json_buf,
                "method not allowed; use GET /aliases",
                "Allow: GET, OPTIONS",
            );
        }
        reg.refresh_read_only_live(&[]);
        let cat = reg.catalog.load();
        let _ = serde_json::to_writer(&mut *json_buf, &AliasesResp { aliases: &cat.aliases });
        return ("200 OK", None);
    }

    let mut seg_iter = segments(path);
    let s0 = seg_iter.next();
    let s1 = seg_iter.next();
    let s2 = seg_iter.next();
    let s3 = seg_iter.next();
    let s4 = seg_iter.next();
    let is_commit = s2 == Some("sync") && s4 == Some("commit") && seg_iter.next().is_none();

    if s0 == Some("aliases") {
        if s1.is_none_or(str::is_empty) || s2.is_some() {
            write_json_err(
                json_buf,
                "not_found",
                "route not found; call GET / for the full route list",
            );
            return ("404 Not Found", None);
        }
        let alias_name = s1.unwrap();
        return match method {
            "PUT" => {
                let req: SetAliasBody = match read_json_object(body)
                    .and_then(|obj| serde_json::from_value(Value::Object(obj)))
                {
                    Ok(r) => r,
                    Err(e) => {
                        write_json_err(
                            json_buf,
                            "invalid_body",
                            &format!("invalid alias body: {e}"),
                        );
                        return ("400 Bad Request", None);
                    }
                };
                match reg.set_alias(alias_name, &req.index) {
                    Ok(previous) => {
                        let _ = serde_json::to_writer(
                            &mut *json_buf,
                            &AliasResp { ok: true, alias: alias_name, index: &req.index, previous },
                        );
                        ("200 OK", None)
                    }
                    Err((status, code, msg)) => {
                        write_json_err(json_buf, code, &msg);
                        (status, None)
                    }
                }
            }
            "DELETE" => match reg.delete_alias(alias_name) {
                Ok(()) => {
                    json_buf.extend_from_slice(b"{\"ok\":true}");
                    ("200 OK", None)
                }
                Err((status, code, msg)) => {
                    write_json_err(json_buf, code, &msg);
                    (status, None)
                }
            },
            _ => method_not_allowed(
                json_buf,
                "method not allowed; use PUT or DELETE /aliases/:name",
                "Allow: PUT, DELETE, OPTIONS",
            ),
        };
    }

    if s0 != Some("indexes") || s1.is_none_or(str::is_empty) || (s4.is_some() && !is_commit) {
        write_json_err(
            json_buf,
            "not_found",
            "route not found; call GET / for the full route list",
        );
        return ("404 Not Found", None);
    }
    let idx_name = s1.unwrap();

    if s2.is_none() && s3.is_none() {
        return match method {
            "POST" => {
                let cfg: CreateIndexBody = if body.is_empty() {
                    CreateIndexBody {
                        schema: IndexSchema::default(),
                        jsonl_path: None,
                        threads: default_threads(),
                    }
                } else {
                    match serde_json::from_slice(body) {
                        Ok(c) => c,
                        Err(e) => {
                            write_json_err(
                                json_buf,
                                "invalid_body",
                                &format!("invalid create-index body: {e}"),
                            );
                            return ("400 Bad Request", None);
                        }
                    }
                };
                if cfg.jsonl_path.is_some() && !reg.allow_local_import {
                    write_json_err(
                        json_buf,
                        "local_import_disabled",
                        "local jsonl_path import requires starting talonsearchd with --allow-local-import",
                    );
                    return ("403 Forbidden", None);
                }
                match reg.create_or_build(
                    idx_name,
                    cfg.schema,
                    cfg.jsonl_path.as_deref().map(Path::new),
                    cfg.threads.max(1),
                ) {
                    Ok(eng) => {
                        let _ = serde_json::to_writer(
                            &mut *json_buf,
                            &MetaResp { ok: true, meta: eng.meta() },
                        );
                        ("201 Created", None)
                    }
                    Err((status, code, msg)) => {
                        write_json_err(json_buf, code, &msg);
                        (status, None)
                    }
                }
            }
            "DELETE" => match reg.delete(idx_name) {
                Ok(true) => {
                    json_buf.extend_from_slice(b"{\"ok\":true}");
                    ("200 OK", None)
                }
                Ok(false) => {
                    write_json_err(
                        json_buf,
                        "index_not_found",
                        &format!("index '{idx_name}' not found"),
                    );
                    ("404 Not Found", None)
                }
                Err(DeleteError::Conflict(code, msg)) => {
                    write_json_err(json_buf, code, &msg);
                    ("409 Conflict", None)
                }
                Err(DeleteError::Io(e)) => write_failed(json_buf, "delete_failed", &e),
            },
            _ => method_not_allowed(
                json_buf,
                "method not allowed; use POST or DELETE /indexes/:name",
                "Allow: POST, DELETE, OPTIONS",
            ),
        };
    }

    // Single route table validates method before engine lookup, then dispatches.
    let allowed: Option<(&str, &'static str)> = match (s2, s3) {
        (Some("stats"), None) if method != "GET" => {
            Some(("method not allowed; use GET /indexes/:name/stats", "Allow: GET, OPTIONS"))
        }
        (Some("search"), None) if !matches!(method, "GET" | "POST") => Some((
            "method not allowed; use GET or POST /indexes/:name/search",
            "Allow: GET, POST, OPTIONS",
        )),
        (Some("complete"), None) if !matches!(method, "GET" | "POST") => Some((
            "method not allowed; use GET or POST /indexes/:name/complete",
            "Allow: GET, POST, OPTIONS",
        )),
        (Some("ids"), None) if !matches!(method, "GET" | "POST") => Some((
            "method not allowed; use GET or POST /indexes/:name/ids",
            "Allow: GET, POST, OPTIONS",
        )),
        (Some("msearch" | "persist" | "flush" | "compact"), None) if method != "POST" => {
            Some(("method not allowed; use POST", "Allow: POST, OPTIONS"))
        }
        (Some("documents"), None) if !matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") => {
            Some((
                "method not allowed; use POST, PUT, PATCH or DELETE /indexes/:name/documents",
                "Allow: POST, PUT, PATCH, DELETE, OPTIONS",
            ))
        }
        (Some("sync"), None) if method != "POST" => {
            Some(("method not allowed; use POST /indexes/:name/sync", "Allow: POST, OPTIONS"))
        }
        (Some("sync"), Some(_)) if is_commit && method != "POST" => Some((
            "method not allowed; use POST /indexes/:name/sync/:id/commit",
            "Allow: POST, OPTIONS",
        )),
        (Some("sync"), Some(_)) if !matches!(method, "POST" | "DELETE") => Some((
            "method not allowed; use POST or DELETE /indexes/:name/sync/:id",
            "Allow: POST, DELETE, OPTIONS",
        )),
        (Some("documents"), Some(id))
            if !matches!(method, "GET" | "PATCH" | "DELETE")
                && (id != "get" || method != "POST") =>
        {
            Some((
                "method not allowed; use GET, PATCH or DELETE /indexes/:name/documents/:id",
                "Allow: GET, PATCH, DELETE, OPTIONS",
            ))
        }
        (
            Some(
                "stats" | "search" | "msearch" | "complete" | "ids" | "documents" | "sync"
                | "persist" | "flush" | "compact",
            ),
            None,
        )
        | (Some("documents" | "sync"), Some(_)) => None,
        _ => {
            write_json_err(json_buf, "not_found", "route not found");
            return ("404 Not Found", None);
        }
    };
    if let Some((msg, allow)) = allowed {
        return method_not_allowed(json_buf, msg, allow);
    }

    let raw_idx_name = idx_name;
    let owned_eng: Option<(String, InFlight)>;
    let resolved_sync_id: Option<String>;
    let (idx_name, eng): (&str, &Served) = if let Some(batch) = admitted {
        let Some(guard) = batch.eng.upgrade().and_then(InFlight::try_enter) else {
            // Another index can have its name by now.
            let msg = format!("index '{}' not found", batch.physical);
            write_json_err(json_buf, "index_not_found", &msg);
            return ("404 Not Found", None);
        };
        resolved_sync_id = Some(batch.core_sync_id.clone());
        owned_eng = Some((batch.physical.clone(), guard));
        let (name, guard) = owned_eng.as_ref().unwrap();
        (name.as_str(), guard)
    } else {
        reg.refresh_read_only_live(&[raw_idx_name]);
        let (target_name, guard, sync_id) = loop {
            let mut sync_override: Option<String> = None;
            let mut loop_sync_id: Option<String> = None;
            if let (Some("sync"), Some(http_token)) = (s2, s3) {
                if let Some(pin) = reg.sync_pin(raw_idx_name, http_token) {
                    loop_sync_id = Some(pin.core_sync_id);
                    sync_override = Some(pin.physical);
                }
            }
            let cat = reg.catalog.load();
            let target = sync_override.as_deref().unwrap_or_else(|| cat.resolve_name(raw_idx_name));
            let Some(eng) = cat.indexes.get(target).cloned() else {
                let hint = if target == raw_idx_name {
                    format!("; create it via POST /indexes/{raw_idx_name}")
                } else {
                    String::new()
                };
                return reg.write_missing(json_buf, target, &hint);
            };
            let target_owned = target.to_owned();
            drop(cat);
            #[cfg(test)]
            if let Some(hook) = reg.before_enter.lock().as_mut() {
                hook(&target_owned);
            }
            if let Some(guard) = InFlight::try_enter(eng) {
                break (target_owned, guard, loop_sync_id);
            }
        };
        resolved_sync_id = sync_id;
        owned_eng = Some((target_name, guard));
        let (name, guard) = owned_eng.as_ref().unwrap();
        (name.as_str(), guard)
    };

    let full_sync = s2 == Some("sync") || (s2 == Some("documents") && method == "PUT");
    let doc_writes = s2 == Some("documents")
        && !full_sync
        && method != "GET"
        && (method != "POST" || s3 != Some("get"));
    if doc_writes && !reg.allows_document_writes(idx_name) && reg.is_managed(idx_name) {
        write_json_err(
            json_buf,
            "read_only",
            &format!("index '{idx_name}' is filled from its database; change the data there"),
        );
        return ("403 Forbidden", None);
    }
    if full_sync && reg.is_managed(idx_name) {
        let msg = if reg.allows_document_writes(idx_name) {
            format!(
                "index '{idx_name}' is synced on a timer from its database; send incremental POST/PATCH/DELETE writes to /documents instead of /sync or PUT /documents"
            )
        } else {
            format!("index '{idx_name}' is filled from its database; change the data there")
        };
        write_json_err(json_buf, "read_only", &msg);
        return ("403 Forbidden", None);
    }

    if matches!(s2, Some("search" | "msearch" | "complete" | "ids" | "documents"))
        && eng.is_filling()
    {
        write_json_err(
            json_buf,
            "index_filling",
            &format!(
                "index '{idx_name}' has not been filled from its database yet; try again later"
            ),
        );
        return ("503 Service Unavailable", None);
    }

    let mapper = &mapper_for(eng.mapper(), js_numbers);
    match (method, s2, s3) {
        ("GET", Some("stats"), None) => {
            let (meta, sizes) = match eng.stats() {
                Ok(stats) => stats,
                Err(e) => return write_failed(json_buf, INDEX_DAMAGED, &e),
            };
            let resp = StatsResp {
                ok: true,
                name: idx_name,
                schema: eng.schema(),
                documents: sizes.documents,
                meta,
                l0_docs: sizes.memory_documents,
                segment_count: sizes.segments,
                writer_health: eng.writer_health(),
            };
            let _ = serde_json::to_writer(&mut *json_buf, &resp);
            ("200 OK", None)
        }
        ("GET", Some("search"), None) => {
            let asked = read_query_string::<SearchBody>(query_str, mapper, GET_OPTIONS)
                .and_then(|asked| asked.into_search_request(mapper));
            reg.answer_search(idx_name, eng, asked, mapper, json_buf)
        }
        ("POST", Some("search"), None) => {
            let asked = parse_http_search_body(body, mapper);
            reg.answer_search(idx_name, eng, asked, mapper, json_buf)
        }
        ("GET" | "POST", Some("ids"), None) => {
            if let Some(list) = lists::too_long(body) {
                write_json_err(json_buf, list.code(), &list.to_string());
                return refuse(reg);
            }
            let asked = if method == "GET" { Err(query_str) } else { Ok(body) };
            ids::dispatch(reg, (idx_name, eng, mapper), asked, accepted, json_buf, ids)
        }
        ("POST", Some("msearch"), None) => {
            if let Some(list) = lists::too_long(body) {
                write_json_err(json_buf, list.code(), &list.to_string());
                return refuse(reg);
            }
            let parsed: MultiSearchBody = match read_asked(body) {
                Ok(m) => m,
                Err(e) => {
                    let why = wrong_msearch_request::<SearchBody>(body).unwrap_or_else(|| {
                        format!(
                            "invalid msearch JSON: {e}. Expected {{\"requests\":[...]}} or a JSON array"
                        )
                    });
                    write_json_err(json_buf, "invalid_query", &why);
                    return refuse(reg);
                }
            };
            let raw_reqs = match parsed {
                MultiSearchBody::Wrapped { requests } | MultiSearchBody::Bare(requests) => requests,
            };
            if raw_reqs.len() > MAX_MSEARCH_BATCH {
                let long = TooLong::Batch;
                write_json_err(json_buf, long.code(), &long.to_string());
                return refuse(reg);
            }
            let deadline = Some(reg.deadline());
            let mut reqs = Vec::with_capacity(raw_reqs.len());
            for (idx, item) in raw_reqs.into_iter().enumerate() {
                match item.into_search_request(mapper).and_then(|r| {
                    eng.schema().check_customer_filter(&r.filter).map_err(|e| e.to_string())?;
                    Ok(r)
                }) {
                    Ok(r) => reqs.push(SearchRequest { deadline: deadline.clone(), ..r }),
                    Err(msg) => {
                        write_json_err(
                            json_buf,
                            "invalid_query",
                            &format!("msearch requests[{idx}]: {msg}"),
                        );
                        return refuse(reg);
                    }
                }
            }
            let search = match eng.search_now_within(deadline.as_ref()) {
                Ok(search) => search,
                Err(e) => return write_failed(json_buf, INDEX_DAMAGED, &e),
            };
            let run = |r: &SearchRequest| reg.search_with(&search, idx_name, eng, r);
            let results: std::io::Result<Vec<_>> = if reqs.len() >= 4 {
                reqs.par_iter().map(run).collect()
            } else {
                reqs.iter().map(run).collect()
            };
            match results {
                Ok(results) => {
                    json_buf.extend_from_slice(b"{\"results\":[");
                    for (i, found) in results.into_iter().enumerate() {
                        if i > 0 {
                            json_buf.push(b',');
                        }
                        write_answer(json_buf, &found, mapper);
                    }
                    json_buf.extend_from_slice(b"]}");
                    ("200 OK", None)
                }
                Err(e) => write_unanswered(reg, json_buf, &e),
            }
        }
        ("GET" | "POST", Some("complete"), None) => {
            let asked = if method == "GET" {
                read_query_string::<CompleteBody>(query_str, mapper, COMPLETE_OPTIONS)
                    .and_then(|asked| asked.into_complete_request(mapper))
            } else {
                parse_complete_body(body, mapper)
            };
            match asked {
                Ok(asked) => {
                    match eng.complete(&CompleteRequest { deadline: Some(reg.deadline()), ..asked })
                    {
                        Ok(found) => {
                            let _ = serde_json::to_writer(&mut *json_buf, &found);
                            ("200 OK", None)
                        }
                        Err(e) => write_unanswered(reg, json_buf, &e),
                    }
                }
                Err(msg) => {
                    write_json_err(json_buf, "invalid_query", &msg);
                    refuse(reg)
                }
            }
        }
        ("POST", Some("documents"), None) => {
            let docs = match mapper.parse_docs(body) {
                Ok(d) => d,
                Err(e) => return bad_document(json_buf, &e),
            };

            if let Some(pair) = query_str.split('&').find(|s| !s.is_empty()) {
                let name = pair.split('=').next().unwrap_or(pair);
                write_json_err(
                    json_buf,
                    "invalid_param",
                    &format!("unknown query parameter `{name}`"),
                );
                return ("400 Bad Request", None);
            }
            #[cfg(test)]
            if let Some(hook) = reg.before_upsert.lock().as_mut() {
                hook(idx_name);
            }
            match eng.upsert(docs) {
                Ok(n) => {
                    let _ = write!(json_buf, "{{\"ok\":true,\"count\":{n}}}");
                    ("200 OK", None)
                }
                Err(e) => write_failed(json_buf, "write_failed", &e),
            }
        }
        ("PUT", Some("documents"), None) => {
            let mut allow_empty = false;
            for pair in query_str.split('&').filter(|s| !s.is_empty()) {
                match pair.split_once('=').unwrap_or((pair, "true")) {
                    ("allow_empty", v) => match parse_bool_param("allow_empty", v) {
                        Ok(b) => allow_empty = b,
                        Err(e) => {
                            write_json_err(json_buf, "invalid_param", &e);
                            return ("400 Bad Request", None);
                        }
                    },
                    (k, _) => {
                        write_json_err(
                            json_buf,
                            "invalid_param",
                            &format!("unknown query parameter `{k}`"),
                        );
                        return ("400 Bad Request", None);
                    }
                }
            }
            let docs = match mapper.parse_docs(body) {
                Ok(d) => d,
                Err(e) => return bad_document(json_buf, &e),
            };
            let res = eng.sync_begin(FilterSpec::default()).and_then(|id| {
                eng.sync_put(&id, docs).and_then(|_| eng.sync_commit(&id, allow_empty)).inspect_err(
                    |_| {
                        let _ = eng.sync_abort(&id);
                    },
                )
            });
            match res {
                Ok(report) => write_sync_report(json_buf, report),
                Err(e) => write_failed(json_buf, "sync_failed", &e),
            }
        }
        ("PATCH", Some("documents"), id_str) => {
            let patches = match id_str {
                None => mapper.parse_patches(body),
                Some(raw) => single_patch(mapper, raw, body).map(|p| vec![p]),
            };
            let patches = match patches {
                Ok(p) => p,
                Err(e) => return bad_document(json_buf, &e),
            };
            match eng.update(&patches) {
                Ok(r) if id_str.is_some() && r.updated == 0 => {
                    write_json_err(
                        json_buf,
                        "document_not_found",
                        &format!(
                            "document {} not found in index '{idx_name}'",
                            id_str.unwrap_or("")
                        ),
                    );
                    ("404 Not Found", None)
                }
                Ok(r) => {
                    let missing: Vec<&Value> = r
                        .missing
                        .iter()
                        .filter_map(|&i| patches[i].fields.get(mapper.id_name()))
                        .collect();
                    let _ = write!(json_buf, "{{\"ok\":true,\"count\":{},\"missing\":", r.updated);
                    let _ = serde_json::to_writer(&mut *json_buf, &missing);
                    json_buf.push(b'}');
                    ("200 OK", None)
                }
                Err(e) => write_failed(json_buf, "write_failed", &e),
            }
        }
        ("POST", Some("sync"), None) => {
            let body = if body.trim_ascii().is_empty() { b"{}" } else { body };
            let scope = match mapper.read_sync_body(body) {
                Ok(s) => s,
                Err(e) => {
                    write_json_err(json_buf, "invalid_body", &e);
                    return ("400 Bad Request", None);
                }
            };
            let http_token = match generate_http_sync_token() {
                Ok(token) => token,
                Err(e) => return write_failed(json_buf, "sync_failed", &e),
            };
            // Serialize core sync creation and HTTP token publication so overlapping
            // `POST /indexes/:name/sync` calls can never leave `syncs` pointing at an older
            // overwritten core session.
            let mut syncs = reg.syncs.lock();
            match eng.sync_begin(scope) {
                Ok(core_sync_id) => {
                    syncs.retain(|_, pin| pin.physical != idx_name);
                    syncs.insert(
                        http_token.clone(),
                        SyncPin {
                            requested: raw_idx_name.to_owned(),
                            physical: idx_name.to_owned(),
                            core_sync_id,
                        },
                    );
                    drop(syncs);
                    let _ = serde_json::to_writer(
                        &mut *json_buf,
                        &SyncBeginResp { ok: true, sync_id: &http_token, index: idx_name },
                    );
                    ("201 Created", None)
                }
                Err(e) => {
                    drop(syncs);
                    write_failed(json_buf, "sync_failed", &e)
                }
            }
        }
        ("POST", Some("sync"), Some(http_token)) if is_commit => {
            let opts: SyncCommitBody = if body.trim_ascii().is_empty() {
                SyncCommitBody::default()
            } else {
                match serde_json::from_slice(body) {
                    Ok(o) => o,
                    Err(e) => {
                        write_json_err(
                            json_buf,
                            "invalid_body",
                            &format!("invalid commit body: {e}"),
                        );
                        return ("400 Bad Request", None);
                    }
                }
            };
            let Some(core_sync_id) = resolved_sync_id.as_deref() else {
                write_json_err(
                    json_buf,
                    "sync_not_found",
                    &format!("sync session '{http_token}' not found on index '{raw_idx_name}'"),
                );
                return ("404 Not Found", None);
            };
            match eng.sync_commit(core_sync_id, opts.allow_empty) {
                Ok(report) => {
                    reg.remove_sync_pin(http_token, idx_name);
                    write_sync_report(json_buf, report)
                }
                Err(e) => {
                    if e.kind() == ErrorKind::NotFound {
                        reg.remove_sync_pin(http_token, idx_name);
                    }
                    write_failed(json_buf, "sync_failed", &e)
                }
            }
        }
        ("POST", Some("sync"), Some(http_token)) => {
            let docs = match mapper.parse_docs(body) {
                Ok(d) => d,
                Err(e) => return bad_document(json_buf, &e),
            };
            let Some(core_sync_id) = resolved_sync_id.as_deref() else {
                write_json_err(
                    json_buf,
                    "sync_not_found",
                    &format!("sync session '{http_token}' not found on index '{raw_idx_name}'"),
                );
                return ("404 Not Found", None);
            };
            match eng.sync_put(core_sync_id, docs) {
                Ok(report) => write_sync_report(json_buf, report),
                Err(e) => {
                    if e.kind() == ErrorKind::NotFound {
                        reg.remove_sync_pin(http_token, idx_name);
                    }
                    write_failed(json_buf, "sync_failed", &e)
                }
            }
        }
        ("DELETE", Some("sync"), Some(http_token)) => {
            let Some(core_sync_id) = resolved_sync_id.as_deref() else {
                write_json_err(
                    json_buf,
                    "sync_not_found",
                    &format!("sync session '{http_token}' not found on index '{raw_idx_name}'"),
                );
                return ("404 Not Found", None);
            };
            match eng.sync_abort(core_sync_id) {
                Ok(()) => {
                    reg.remove_sync_pin(http_token, idx_name);
                    json_buf.extend_from_slice(b"{\"ok\":true}");
                    ("200 OK", None)
                }
                Err(e) => {
                    if e.kind() == ErrorKind::NotFound {
                        reg.remove_sync_pin(http_token, idx_name);
                    }
                    write_failed(json_buf, "sync_failed", &e)
                }
            }
        }
        ("DELETE", Some("documents"), None) => {
            let ids = match mapper.read_ids_body(body) {
                Ok(ids) => ids,
                Err(e) => {
                    write_json_err(json_buf, "invalid_body", &e);
                    return ("400 Bad Request", None);
                }
            };
            match eng.delete_refs(&ids) {
                Ok(n) => {
                    let _ = write!(json_buf, "{{\"ok\":true,\"count\":{n}}}");
                    ("200 OK", None)
                }
                Err(e) => write_failed(json_buf, "delete_failed", &e),
            }
        }
        ("POST", Some("documents"), Some("get")) => {
            let too_many = |json_buf: &mut Vec<u8>| {
                write_json_err(json_buf, TooLong::Ids.code(), &TooLong::Ids.to_string());
                ("400 Bad Request", None)
            };
            if lists::too_many_ids(body).is_some() {
                return too_many(json_buf);
            }
            let ids = match mapper.read_ids_body(body) {
                Ok(ids) if ids.len() > MAX_GET_DOCS => return too_many(json_buf),
                Ok(ids) => ids,
                Err(e) => {
                    write_json_err(json_buf, "invalid_body", &e);
                    return ("400 Bad Request", None);
                }
            };
            json_buf.extend_from_slice(b"{\"ok\":true,\"docs\":");
            match eng.write_refs(&ids, MAX_ANSWER_BYTES, json_buf) {
                Ok(true) => {
                    json_buf.push(b'}');
                    ("200 OK", None)
                }
                Ok(false) => {
                    let most = MAX_ANSWER_BYTES >> 20;
                    write_json_err(
                        json_buf,
                        ANSWER_TOO_LARGE,
                        &format!("the JSON of these documents has more than {most} MiB; get fewer of them in one call"),
                    );
                    ("413 Payload Too Large", None)
                }
                Err(e) => write_failed(json_buf, INDEX_DAMAGED, &e),
            }
        }
        ("GET", Some("documents"), Some(id_str)) => {
            let id = match path_id(mapper, id_str) {
                Ok(id) => id,
                Err(e) => {
                    write_json_err(json_buf, "invalid_id", &e);
                    return ("400 Bad Request", None);
                }
            };
            let found = match eng.get_refs(&[id]) {
                Ok(mut docs) => docs.remove(0),
                Err(e) => return write_failed(json_buf, INDEX_DAMAGED, &e),
            };
            if let Some(doc) = found {
                let _ = serde_json::to_writer(
                    &mut *json_buf,
                    &Mapped { mapper: Arc::clone(mapper), inner: doc },
                );
                ("200 OK", None)
            } else {
                write_json_err(
                    json_buf,
                    "document_not_found",
                    &format!("document {id_str} not found in index '{idx_name}'"),
                );
                ("404 Not Found", None)
            }
        }
        ("DELETE", Some("documents"), Some(id_str)) => {
            let id = match path_id(mapper, id_str) {
                Ok(id) => id,
                Err(e) => {
                    write_json_err(json_buf, "invalid_id", &e);
                    return ("400 Bad Request", None);
                }
            };
            match eng.delete_refs(&[id]) {
                Ok(_) => {
                    json_buf.extend_from_slice(b"{\"ok\":true}");
                    ("200 OK", None)
                }
                Err(e) => write_failed(json_buf, "delete_failed", &e),
            }
        }
        ("POST", Some("persist"), None) => match eng.sync_wal() {
            Ok(()) => {
                json_buf.extend_from_slice(b"{\"ok\":true}");
                ("200 OK", None)
            }
            Err(e) => write_failed(json_buf, "persist_failed", &e),
        },
        ("POST", Some(op @ ("flush" | "compact")), None) => {
            let threads = if body.is_empty() {
                default_threads()
            } else {
                match serde_json::from_slice::<MaintenanceBody>(body) {
                    Ok(m) => m.threads.max(1),
                    Err(e) => {
                        let msg = format!("invalid {op} body: {e}");
                        write_json_err(json_buf, "invalid_body", &msg);
                        return ("400 Bad Request", None);
                    }
                }
            };
            let done = if op == "flush" {
                eng.flush_l0(threads).map(|_| eng.meta())
            } else {
                eng.compact(threads)
            };
            match done {
                Ok(meta) => {
                    let _ = serde_json::to_writer(&mut *json_buf, &MetaResp { ok: true, meta });
                    ("200 OK", None)
                }
                Err(e) if e.kind() == ErrorKind::PermissionDenied || is_damaged(&e) => {
                    write_failed(json_buf, &format!("{op}_failed"), &e)
                }
                Err(e) => {
                    write_json_err(json_buf, &format!("{op}_failed"), &e.to_string());
                    ("500 Internal Server Error", None)
                }
            }
        }
        _ => {
            write_json_err(json_buf, "not_found", "route not found");
            ("404 Not Found", None)
        }
    }
}

/// An index its caller keeps in step with a database.
#[derive(Debug, Clone)]
pub struct ManagedIndex {
    pub name: String,
    /// Empty while the caller builds the index again, which an earlier version made.
    pub engine: Arc<OnceLock<Arc<TalonEngine>>>,
    /// What fills it, as given to `mark_complete`. Searches are refused until the index is complete.
    pub source: String,
    /// Set while the index may lag its database. `GET /health` lists such indexes.
    pub stale: Arc<AtomicBool>,
    /// How many rows of its source cannot become documents. `GET /health` shows it.
    pub skipped_rows: Arc<AtomicU64>,
    /// Allow HTTP document writes (`POST`/`PATCH`/`DELETE /documents`) alongside periodic timer
    /// reconciliation (`allow_writes: true` in `talonsearch.json`).
    pub allow_writes: bool,
}

/// Listener and storage settings for [`serve`].
#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub data_dir: PathBuf,
    /// TCP listen address, or `None` for no TCP listener.
    pub http_addr: Option<String>,
    pub http_unix: Option<PathBuf>,
    /// The site whose pages may send requests, such as `https://app.example.com`, or `*` for all.
    pub cors_origin: Option<String>,
    /// Names by which clients reach the server over TCP, besides `localhost` and addresses. Any name will
    /// do when this is empty and the address can be reached from other machines.
    pub allowed_hosts: Vec<String>,
    pub allow_local_import: bool,
    /// Serve every index read-only, following another process's writes.
    pub read_only_live: bool,
    /// `GET /slow` keeps searches that took at least this long. `None` keeps none.
    pub slow_over: Option<Duration>,
    /// The most ms that a request may search. One can ask for less, not for more. 0 for no limit.
    pub search_timeout_ms: u64,
    /// Keep what was searched for too. It can be personal data.
    pub slow_words: bool,
    /// Already-open indexes the caller keeps in step with a database. HTTP writes to them are
    /// refused, because the next change from the database would overwrite them.
    pub managed: Vec<ManagedIndex>,
    /// Index names declared in the caller's configuration (including source-free indexes),
    /// reserved case-insensitively against HTTP alias creation so the config stays restartable.
    pub configured_names: Vec<String>,
    /// Pre-acquired `aliases.lock` handle from [`acquire_writer_lock`] so callers such as
    /// `talonsearch serve` can claim single-writer ownership before mutating `data_dir`.
    pub writer_lock: Option<Arc<fs::File>>,
    /// Files that are closed once every index is open. The caller's locks, for example.
    pub until_open: Vec<Arc<fs::File>>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("./talonsearch-data"),
            http_addr: Some("127.0.0.1:7700".to_owned()),
            http_unix: None,
            cors_origin: None,
            allowed_hosts: Vec::new(),
            allow_local_import: false,
            read_only_live: false,
            slow_over: Some(Duration::from_millis(100)),
            search_timeout_ms: DEFAULT_SEARCH_TIMEOUT_MS,
            slow_words: false,
            managed: Vec::new(),
            configured_names: Vec::new(),
            writer_lock: None,
            until_open: Vec::new(),
        }
    }
}

/// Lets more new connections wait until they are accepted than the 128 of the standard library. With
/// more at once, a TCP client tries again only after a second. The system can set a lower limit.
#[cfg(unix)]
fn let_more_wait(listener: &impl AsRawFd) {
    #[expect(unsafe_code, reason = "listen(2) again, which only changes how many may wait")]
    // If this fails, the listener goes on as it was.
    let _ = unsafe { libc::listen(listener.as_raw_fd(), 4096) };
}

fn listen_tcp(addr: &str) -> std::io::Result<TcpListener> {
    let listener = TcpListener::bind(addr).map_err(|e| match e.kind() {
        ErrorKind::AddrInUse => {
            let why = format!(
                "{addr} is already in use: stop the program that listens there, or choose another \
                 address (`--http` of talonsearchd, `http` in the configuration file of talonsearch)"
            );
            std::io::Error::new(e.kind(), why)
        }
        _ => e,
    })?;
    #[cfg(unix)]
    let_more_wait(&listener);
    Ok(listener)
}

/// Listens at `path`. Replaces a socket that a stopped server has left there, and nothing else. The
/// path is this server's while it holds the lock on the file returned, which is never deleted: a
/// connection alone does not tell, since macOS refuses it also when a server is only slow to accept.
#[cfg(unix)]
fn listen_unix(path: &Path) -> std::io::Result<(UnixListener, fs::File)> {
    let fail = |kind, why: &str| std::io::Error::new(kind, format!("{}{why}", path.display()));
    let in_use = || {
        fail(
            ErrorKind::AddrInUse,
            " is already in use: stop the program that listens there, or choose another path \
             (`--http-unix` of talonsearchd, `http_unix` in the configuration file of talonsearch)",
        )
    };
    let is_socket = match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_socket() => {
            let why = " is a file, not a socket: choose another path";
            return Err(fail(ErrorKind::AlreadyExists, why));
        }
        found => found.is_ok(),
    };
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock = open_or_create(Path::new(&lock_path))
        .map_err(|e| fail(e.kind(), &format!(".lock cannot be opened: {e}")))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Err(in_use()),
        Err(fs::TryLockError::Error(e)) => {
            return Err(fail(e.kind(), &format!(".lock cannot be locked: {e}")));
        }
    }
    if is_socket {
        // Another kind of program may listen there.
        match UnixStream::connect(path) {
            Ok(_) => return Err(in_use()),
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => fs::remove_file(path)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                let why = " may be in use: find out what listens there, or choose another path";
                return Err(fail(e.kind(), &format!("{why} ({e})")));
            }
        }
    }
    let listener = UnixListener::bind(path)?;
    let_more_wait(&listener);
    Ok((listener, lock))
}

/// Keeps freed memory for a second before the system gets it back, unless the environment says
/// otherwise. The allocator's own tenth of a second is over before the next part of a bulk write
/// asks for memory, and the system then clears each page again.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn keep_freed_memory() {
    let sets_it = |name: &std::ffi::OsStr| {
        ["MIMALLOC_PURGE_DELAY", "MIMALLOC_RESET_DELAY"]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
    };
    if !std::env::vars_os().any(|(name, _)| sets_it(&name)) {
        bun_malloc::Opt::PurgeDelay.set(1000);
    }
}

/// Has the engine give memory back to the system once it is free.
pub fn free_memory_soon() {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    talonsearch_core::set_memory_sweep(bun_malloc::mi_on_thread_idle);
}

/// Grows the process file-descriptor table to at least 256 slots once at startup so the first burst
/// of 64+ concurrent connections does not hit an in-kernel table expansion stall. Best-effort: skips
/// on error or a lower `RLIMIT_NOFILE`, retains zero extra descriptors, and never overwrites a live fd.
#[cfg(target_os = "linux")]
fn presize_fd_table(fd: RawFd) -> Option<RawFd> {
    use std::os::fd::FromRawFd;
    #[expect(
        unsafe_code,
        reason = "F_DUPFD_CLOEXEC allocates a new cloexec fd >= 255 without touching existing fds"
    )]
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 255) };
    if dup >= 0 {
        #[expect(unsafe_code, reason = "dup is a newly created fd owned exclusively here")]
        let _owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) };
        Some(dup)
    } else {
        None
    }
}

/// Opens every index under `data_dir` and serves HTTP until the listeners stop. Prints `READY` to
/// stdout once listening.
pub fn serve(opts: ServerOptions) -> std::io::Result<()> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    keep_freed_memory();
    free_memory_soon();
    let ServerOptions {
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
        managed,
        configured_names,
        writer_lock,
        until_open,
    } = opts;
    if http_addr.is_none() && http_unix.is_none() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "no listener configured: set an HTTP address or a Unix socket path",
        ));
    }
    #[cfg(not(unix))]
    if http_unix.is_some() {
        return Err(std::io::Error::new(
            ErrorKind::Unsupported,
            "this system has no Unix sockets for servers: set an HTTP address and no socket path",
        ));
    }
    let mut reg = IndexRegistry::open_with_writer_lock(
        data_dir.clone(),
        allow_local_import,
        read_only_live,
        managed,
        cors_origin.clone(),
        SlowLog::new(slow_over, slow_words),
        writer_lock,
    )?;
    for name in &configured_names {
        let cat = reg.catalog.load();
        if let Some((alias, target)) = find_alias_ci(&cat.aliases, name) {
            return Err(std::io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "configured index '{name}' collides with persisted alias '{alias}' -> '{target}'; delete the alias (`DELETE /aliases/{alias}`) or rename the index"
                ),
            ));
        }
        if let Some((alias, target)) =
            cat.aliases.iter().find(|(_, t)| t.eq_ignore_ascii_case(name) && t.as_str() != name)
        {
            return Err(std::io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "configured index '{name}' collides with persisted alias target '{target}' (referenced by alias '{alias}') with different casing; use '{target}' or update the alias"
                ),
            ));
        }
    }
    reg.configured_names = configured_names;
    reg.search_timeout_ms = search_timeout_ms;
    drop(until_open);
    // Nothing is served before every address is taken.
    let tcp = http_addr.as_deref().map(listen_tcp).transpose()?;
    let is_local = match &tcp {
        Some(listener) => listener.local_addr()?.ip().to_canonical().is_loopback(),
        None => false,
    };
    reg.sites = Sites::new(cors_origin, &allowed_hosts, is_local)
        .map_err(|why| std::io::Error::new(ErrorKind::InvalidInput, why))?;
    let reg = Arc::new(reg);
    let to_upgrade = Arc::clone(&reg);
    let mut joins = Vec::new();
    let mut listeners_desc = Vec::new();

    // The address in use, which tells the port when port 0 left the choice to the system.
    if let Some(listener) = &tcp {
        listeners_desc.push(format!("http://{}", listener.local_addr()?));
    }
    #[cfg(unix)]
    let unix = http_unix.as_deref().map(listen_unix).transpose()?;
    #[cfg(unix)]
    listeners_desc.extend(http_unix.map(|path| format!("unix://{}", path.display())));
    #[cfg(target_os = "linux")]
    if let Some(fd) =
        tcp.as_ref().map(AsRawFd::as_raw_fd).or_else(|| unix.as_ref().map(|(l, _)| l.as_raw_fd()))
    {
        let _ = presize_fd_table(fd);
    }
    // Its threads keep the indexes open, so not before the addresses are taken either.
    let runtime = ServerRuntime::start(Arc::clone(&reg))?;

    if let Some(listener) = tcp {
        let rt_c = Arc::clone(&runtime);
        joins.push(thread::spawn(move || {
            for res in listener.incoming() {
                match res {
                    Ok(stream) => {
                        let _ = stream.set_nodelay(true);
                        rt_c.accept_stream(ConnStream::Tcp(stream));
                    }
                    Err(e) => {
                        talonsearch_core::log!(
                            "talonsearchd: TCP accept error ({e}); backing off 10ms"
                        );
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }));
    }

    #[cfg(unix)]
    if let Some((listener, lock)) = unix {
        let rt_c = Arc::clone(&runtime);
        joins.push(thread::spawn(move || {
            let _held = lock;
            for res in listener.incoming() {
                match res {
                    Ok(stream) => rt_c.accept_stream(ConnStream::Unix(stream)),
                    Err(e) => {
                        talonsearch_core::log!(
                            "talonsearchd: Unix accept error ({e}); backing off 10ms"
                        );
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }));
    }

    talonsearch_core::log!(
        "talonsearchd {} ({}) listening on {} (data-dir={}, indexes={})",
        talonsearch_core::VERSION,
        talonsearch_core::GIT_SHA,
        listeners_desc.join(", "),
        data_dir.display(),
        reg.list().len()
    );
    let _ = writeln!(std::io::stdout(), "READY");
    let _ = std::io::stdout().flush();
    // The other indexes are searched meanwhile. Not before the addresses are taken, as a server that cannot
    // start should not begin this.
    joins.push(thread::spawn(move || to_upgrade.bring_in_outdated()));

    for j in joins {
        let _ = j.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn presize_fd_table_grows_table_without_leaking_descriptors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut rlim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        #[expect(unsafe_code, reason = "getrlimit reads the current process soft fd limit")]
        let got_limit = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut rlim) } == 0;
        let dup = presize_fd_table(listener.as_raw_fd());
        if got_limit && rlim.rlim_cur <= 255 {
            assert!(dup.is_none(), "expected None when RLIMIT_NOFILE <= 255, got {dup:?}");
            return;
        }
        let dup = dup.expect("F_DUPFD_CLOEXEC should succeed when RLIMIT_NOFILE > 255");
        assert!(dup >= 255, "expected dup >= 255, got {dup}");
        // Compare socket identity so concurrent tests reusing `dup` for another fd do not flake.
        let listener_target = fs::read_link(format!("/proc/self/fd/{}", listener.as_raw_fd())).ok();
        let dup_target = fs::read_link(format!("/proc/self/fd/{dup}")).ok();
        assert!(
            dup_target.is_none() || dup_target != listener_target,
            "temporary duplicate fd {dup} still refers to listener ({dup_target:?})"
        );
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let fd_size: usize =
            status.lines().find_map(|l| l.strip_prefix("FDSize:")).unwrap().trim().parse().unwrap();
        assert!(fd_size >= 256, "expected FDSize >= 256 after presize_fd_table, got {fd_size}");
    }

    #[cfg(unix)]
    #[test]
    fn makes_no_lock_through_a_link() {
        let dir = std::env::temp_dir().join(format!("talon_socket_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let link = dir.join("s.lock");
        std::os::unix::fs::symlink("gone", &link).unwrap();
        assert!(listen_unix(&dir.join("s")).is_err());
        assert!(!dir.join("gone").exists());
        fs::remove_file(&link).unwrap();
        listen_unix(&dir.join("s")).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A socket that takes at most 1000 bytes at once, and is interrupted every third time.
    #[derive(Default)]
    struct Slow {
        got: Vec<u8>,
        calls: usize,
    }

    impl Write for Slow {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.write_vectored(&[IoSlice::new(buf)])
        }

        fn write_vectored(&mut self, parts: &[IoSlice<'_>]) -> std::io::Result<usize> {
            self.calls += 1;
            if self.calls.is_multiple_of(3) {
                return Err(ErrorKind::Interrupted.into());
            }
            let before = self.got.len();
            self.got.extend(parts.iter().flat_map(|p| p.iter()).take(1000));
            Ok(self.got.len() - before)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Other systems have a lower limit of their own.
    #[cfg(target_os = "linux")]
    #[test]
    fn many_connections_at_once_wait_their_turn() {
        let listener = listen_tcp("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Nothing accepts them. One too many would only get a second try after a second.
        let wait = Duration::from_millis(900);
        let connect = |_| TcpStream::connect_timeout(&addr, wait).unwrap();
        assert_eq!((0..400).map(connect).collect::<Vec<_>>().len(), 400);
    }

    #[test]
    fn only_a_batch_that_will_be_taken_is_announced() {
        let dir = std::env::temp_dir().join(format!("talon_announced_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let slow = SlowLog::new(None, false);
        let managed = vec![ManagedIndex {
            name: "from_db".to_owned(),
            engine: Arc::new(OnceLock::from(Arc::new(
                TalonEngine::create_empty(&dir.join("from_db"), IndexSchema::default()).unwrap(),
            ))),
            source: "table".to_owned(),
            stale: Arc::default(),
            skipped_rows: Arc::default(),
            allow_writes: false,
        }];
        let reg = IndexRegistry::open(dir.clone(), false, false, managed, None, slow).unwrap();
        drop(reg.create_or_build("a", IndexSchema::default(), None, 1).unwrap());
        // For an ordinary HTTP-writable index, only a server-issued HTTP sync token is admitted.
        let (st, begun) = http_call(&reg, "POST", "/indexes/a/sync", "", b"{}");
        assert_eq!(st, "201");
        let token = begun["sync_id"].as_str().unwrap().to_owned();
        let core_a_id = reg.syncs.lock().get(&token).unwrap().core_sync_id.clone();
        assert_ne!(token, core_a_id);
        let engine_a = reg.get("a").unwrap();
        let path = format!("/indexes/a/sync/{token}");
        let announced = arriving_batch(&reg, "POST", &path);
        assert!(announced.is_some());
        let commit = engine_a.sync_commit(&core_a_id, true);
        assert!(commit.is_err(), "{commit:?}");
        assert!(arriving_batch(&reg, "DELETE", &path).is_none());
        assert!(arriving_batch(&reg, "POST", &format!("{path}/commit")).is_none());
        // It has no route.
        assert!(arriving_batch(&reg, "POST", &format!("/{path}")).is_none());
        // Raw core engine sync IDs (including managed DB syncs) are never admitted over HTTP.
        assert!(arriving_batch(&reg, "POST", &format!("/indexes/a/sync/{core_a_id}")).is_none());
        drop(engine_a);
        let engine_db = reg.get("from_db").unwrap();
        let db_id = engine_db.sync_begin(FilterSpec::default()).unwrap();
        assert!(arriving_batch(&reg, "POST", &format!("/indexes/from_db/sync/{db_id}")).is_none());
        assert!(engine_db.sync_commit(&db_id, true).is_ok());
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_managed_index_allows_document_writes_but_keeps_sync_and_delete_blocked() {
        let dir = std::env::temp_dir().join(format!("talon_hybrid_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let slow = SlowLog::new(None, false);
        let eng_ro = Arc::new(
            TalonEngine::create_empty(&dir.join("ro_db"), IndexSchema::default()).unwrap(),
        );
        eng_ro.write_from("table");
        eng_ro.mark_complete("table").unwrap();
        let eng_rw = Arc::new(
            TalonEngine::create_empty(&dir.join("rw_db"), IndexSchema::default()).unwrap(),
        );
        eng_rw.write_from("query");
        let managed = vec![
            ManagedIndex {
                name: "ro_db".to_owned(),
                engine: Arc::new(OnceLock::from(Arc::clone(&eng_ro))),
                source: "table".to_owned(),
                stale: Arc::default(),
                skipped_rows: Arc::default(),
                allow_writes: false,
            },
            ManagedIndex {
                name: "rw_db".to_owned(),
                engine: Arc::new(OnceLock::from(Arc::clone(&eng_rw))),
                source: "query".to_owned(),
                stale: Arc::default(),
                skipped_rows: Arc::default(),
                allow_writes: true,
            },
        ];
        let reg =
            Arc::new(IndexRegistry::open(dir.clone(), false, false, managed, None, slow).unwrap());
        let ask = |method: &str, path: &str, body: &[u8]| -> (String, Value) {
            let (mut out, plain) = (Vec::new(), (false, ids::Accepted::default()));
            let (status, _) =
                dispatch_http(method, path, "", body, plain, &reg, &mut out, &mut None);
            (status[..3].to_owned(), serde_json::from_slice(&out).unwrap())
        };
        // Default managed index rejects HTTP document writes with 403 read_only.
        let (st, v) = ask("POST", "/indexes/ro_db/documents", br#"[{"id":1,"title":"x"}]"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("403", Some("read_only")));

        // Hybrid managed index blocks writes until initial fill completes (503 index_filling).
        let (st, v) = ask("POST", "/indexes/rw_db/documents", br#"[{"id":1,"title":"x"}]"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("503", Some("index_filling")));

        // Once filled, HTTP POST/PATCH/DELETE /documents succeed immediately.
        eng_rw.mark_complete("query").unwrap();
        let (st, _) = ask("POST", "/indexes/rw_db/documents", br#"[{"id":1,"title":"alpha"}]"#);
        assert_eq!(st, "200");
        assert_eq!(eng_rw.get_doc(1).unwrap().unwrap().title, "alpha");

        let (st, _) = ask("PATCH", "/indexes/rw_db/documents/1", br#"{"title":"beta"}"#);
        assert_eq!(st, "200");
        assert_eq!(eng_rw.get_doc(1).unwrap().unwrap().title, "beta");

        let (st, _) = ask("DELETE", "/indexes/rw_db/documents/1", b"");
        assert_eq!(st, "200");
        assert!(eng_rw.get_doc(1).unwrap().is_none());

        // Full /sync, PUT /documents (full replacement), and index deletion remain refused so they
        // never wipe DB-backed rows or displace an active timer sync session.
        let (st, _) = ask("POST", "/indexes/rw_db/documents", br#"[{"id":1,"title":"kept"}]"#);
        assert_eq!(st, "200");
        let sync_id = eng_rw.sync_begin_held(FilterSpec::default()).unwrap();
        let (st, v) = ask("PUT", "/indexes/rw_db/documents", br#"[{"id":2,"title":"wipe"}]"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("403", Some("read_only")));
        assert!(v["error"].as_str().unwrap().contains("PUT /documents"));
        let (st, v) = ask("POST", "/indexes/rw_db/sync", b"{}");
        assert_eq!((st.as_str(), v["code"].as_str()), ("403", Some("read_only")));
        assert!(v["error"].as_str().unwrap().contains("/documents instead of /sync"));
        assert_eq!(eng_rw.get_doc(1).unwrap().unwrap().title, "kept");
        eng_rw.sync_abort(&sync_id).unwrap();

        let (st, v) = ask("DELETE", "/indexes/rw_db", b"");
        assert_eq!((st.as_str(), v["code"].as_str()), ("403", Some("read_only")));

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Its filter needs the field. Without it, the sync does not know what to delete.
    #[test]
    fn a_sync_with_a_filter_on_a_damaged_field_says_so() {
        let dir = std::env::temp_dir().join(format!("talon_damaged_sync_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema = serde_json::from_str(r#"{"fields":{"brand":"filter"}}"#).unwrap();
        let index = TalonEngine::create_empty(&dir.join("a"), schema).unwrap();
        index.upsert(index.mapper().parse_docs(br#"[{"id":1,"brand":"x"}]"#).unwrap()).unwrap();
        index.flush_l0(1).unwrap();
        drop(index);
        let segments = fs::read_dir(dir.join("a")).unwrap().map(|e| e.unwrap().path());
        let path = segments.map(|s| s.join("fields.bin")).filter(|p| p.exists()).max().unwrap();
        let mut bytes = fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&path, bytes).unwrap();
        let slow = SlowLog::new(None, false);
        let reg = IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap();
        let reg = Arc::new(reg);
        let ask = |path: &str, body: &[u8]| -> (String, Value) {
            let (mut out, plain) = (Vec::new(), (false, ids::Accepted::default()));
            let path = format!("/indexes/a/sync{path}");
            let (status, _) =
                dispatch_http("POST", &path, "", body, plain, &reg, &mut out, &mut None);
            (status[..3].to_owned(), serde_json::from_slice(&out).unwrap())
        };
        let begun = ask("", br#"{"filter":{"brand":"x"}}"#).1;
        let commit = format!("/{}/commit", begun["sync_id"].as_str().unwrap());
        let (status, said) = ask(&commit, br#"{"allow_empty":true}"#);
        assert!(status == "500" && said["code"] == "index_damaged", "{status} {said}");
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A client that sends its batch again, and one that commits all the same.
    #[test]
    fn a_session_whose_batch_could_not_be_written_deletes_nothing() {
        let dir = std::env::temp_dir().join(format!("talon_failed_batch_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let index = TalonEngine::create_empty(&dir.join("a"), IndexSchema::default()).unwrap();
        index.upsert(index.mapper().parse_docs(br#"[{"id":1}]"#).unwrap()).unwrap();
        drop(index);
        let slow = SlowLog::new(None, false);
        let reg = IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap();
        let reg = Arc::new(reg);
        let ask = |path: &str, body: &[u8]| -> (String, Value) {
            let (mut out, plain) = (Vec::new(), (false, ids::Accepted::default()));
            let path = format!("/indexes/a{path}");
            let (status, _) =
                dispatch_http("POST", &path, "", body, plain, &reg, &mut out, &mut None);
            (status[..3].to_owned(), serde_json::from_slice(&out).unwrap())
        };
        let count =
            || ask("/search", br#"{"q":"*","need_exact_total":true}"#).1["total_hits"].clone();
        let session = format!("/sync/{}", ask("/sync", b"").1["sync_id"].as_str().unwrap());
        // So many become a segment of their own, which cannot be published now.
        let docs: Vec<Value> = (10..5_010).map(|id| serde_json::json!({ "id": id })).collect();
        let docs = serde_json::to_vec(&docs).unwrap();
        let blocker = dir.join("a/manifest.json.tmp");
        fs::create_dir(&blocker).unwrap();
        assert_eq!(ask(&session, &docs).0, "500");
        fs::remove_dir(&blocker).unwrap();
        for options in ["", r#"{"allow_empty":true}"#] {
            let (status, said) = ask(&format!("{session}/commit"), options.as_bytes());
            assert!(status == "500" && said["code"] == "sync_failed", "{status} {said}");
            assert!(said["error"].as_str().unwrap().starts_with("5000 documents"), "{said}");
            assert_eq!(count(), 1);
        }
        assert_eq!(ask(&session, &docs).0, "200");
        let done = ask(&format!("{session}/commit"), b"").1;
        assert_eq!((&done["written"], &done["deleted"]), (&5_000.into(), &1.into()), "{done}");
        assert_eq!(count(), 5_000);
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_index_whose_deletion_failed_can_be_deleted_again() {
        let dir = std::env::temp_dir().join(format!("talon_delete_twice_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        drop(TalonEngine::create_empty(&dir.join("a"), IndexSchema::default()).unwrap());
        fs::write(dir.join("a/seg_1/meta.json"), "{}").unwrap();
        let slow = SlowLog::new(None, false);
        let reg = IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap();
        let status = |hint: &str| reg.write_missing(&mut Vec::new(), "a", hint).0;
        assert_eq!(status(""), "500 Internal Server Error");
        // A directory cannot be deleted as a file.
        let manifest = dir.join("a/manifest.json");
        fs::remove_file(&manifest).unwrap();
        fs::create_dir(&manifest).unwrap();
        assert!(reg.delete("a").is_err());
        assert_eq!(status(""), "500 Internal Server Error");
        fs::remove_dir(&manifest).unwrap();
        assert!(reg.delete("a").unwrap());
        assert_eq!(status(""), "404 Not Found");
        assert!(!reg.delete("a").unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_plain_index_refuses_the_inner_form_of_own_filters() {
        let mapper = DocMapper::new(&IndexSchema::default());
        for (inner, name) in [
            (r#"{"own":[]}"#, "own"),
            (r#"{"by":7}"#, "by"),
            (r#"{"filter":{}}"#, "filter"),
            (r#"{"filter":{"brand":"Acme"}}"#, "filter"),
            (r#"{"by":7,"filter":{"tenant_id":7}}"#, "by"),
        ] {
            let filter = format!(r#""filter":{inner}"#);
            let search = format!(r#"{{"q":"*",{filter}}}"#);
            let batch = format!(r#"{{"requests":[{search}]}}"#);
            for error in [
                parse_http_search_body(search.as_bytes(), &mapper).unwrap_err(),
                parse_complete_body(format!(r#"{{"q":"a",{filter}}}"#).as_bytes(), &mapper)
                    .unwrap_err(),
                match read_asked(batch.as_bytes()).unwrap() {
                    MultiSearchBody::Wrapped { mut requests }
                    | MultiSearchBody::Bare(mut requests) => {
                        requests.remove(0).into_search_request(&mapper).unwrap_err()
                    }
                },
            ] {
                assert!(error.contains(&format!("unknown filter field `{name}`")), "{error}");
            }
        }
        assert!(parse_http_search_body(br#"{"q":"*","filter":{}}"#, &mapper).is_ok());
    }

    #[test]
    fn an_unknown_search_field_is_refused_before_its_value_is_read() {
        let mapper = DocMapper::new(&talonsearch_core::IndexSchema::default());
        for body in [r#"{"limti":"#, r#"{"limti":[1,2,3]}"#] {
            let error = parse_http_search_body(body.as_bytes(), &mapper).unwrap_err();
            assert_eq!(error, "invalid search JSON: unknown field `limti`; did you mean `limit`?");
        }
    }

    /// JavaScript has rounded such a number before it sends it, so it could be the one of another document.
    #[test]
    fn a_number_that_javascript_rounded_is_refused_in_every_search() {
        let dir = std::env::temp_dir().join(format!("talon_js_filter_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema = r#"{"fields": {"code": "filter"}}"#;
        drop(TalonEngine::create_empty(&dir.join("a"), serde_json::from_str(schema).unwrap()));
        let slow = SlowLog::new(None, false);
        let reg = IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap();
        let reg = Arc::new(reg);
        let ask = |js: bool, path: &str, body: &str| {
            let (mut out, from) = (Vec::new(), (js, ids::Accepted::default()));
            let (status, _) =
                dispatch_http("POST", path, "", body.as_bytes(), from, &reg, &mut out, &mut None);
            (status, String::from_utf8(out).unwrap())
        };
        for (path, body) in [
            ("/indexes/a/search", r#"{"q":"*","filter":F}"#),
            ("/indexes/a/msearch", r#"{"requests":[{"q":"*","filter":F}]}"#),
            ("/indexes/a/complete", r#"{"q":"a","filter":F}"#),
            ("/indexes/a/ids", r#"{"q":"*","filter":F}"#),
            ("/indexes/a/sync", r#"{"filter":F}"#),
            ("/search", r#"{"indexes":["a"],"q":"*","filter":F}"#),
            ("/msearch", r#"{"requests":[{"index":"a","q":"*","filter":F}]}"#),
            ("/complete", r#"{"indexes":["a"],"q":"a","filter":F}"#),
        ] {
            let number = body.replace('F', r#"{"code":9007199254740992}"#);
            let (status, said) = ask(true, path, &number);
            assert!(
                status.starts_with("400") && said.contains("rounded"),
                "{path}: {status} {said}"
            );
            assert!(ask(false, path, &number).0.starts_with("20"), "{path}");
            let text = body.replace('F', r#"{"code":"9007199254740992"}"#);
            assert!(ask(true, path, &text).0.starts_with("20"), "{path}");
            // What is left of a filter that went missing must not find everything.
            let (status, said) = ask(false, path, &body.replace('F', "null"));
            let why = "`filter` must be an object, not null";
            assert!(status.starts_with("400") && said.contains(why), "{path}: {status} {said}");
            let without = body.replace(r#","filter":F"#, "").replace(r#""filter":F"#, "");
            for all in [without, body.replace('F', "{}")] {
                assert!(ask(false, path, &all).0.starts_with("20"), "{path}, {all}");
            }
        }
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_way_to_search_takes_facets_and_an_order() {
        let dir = std::env::temp_dir().join(format!("talon_own_http_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema = r#"{"fields": {"title": "title", "price": "number", "brand": "filter", "sale": "filter"}}"#;
        for name in ["a", "b"] {
            let schema = serde_json::from_str(schema).unwrap();
            let index = TalonEngine::create_empty(&dir.join(name), schema).unwrap();
            let first = if name == "a" { 1 } else { 4 };
            let doc = |id: u32| {
                let brand = if id % 2 == 0 { "even" } else { "odd" };
                serde_json::json!({ "id": id, "title": "mug", "price": id * 10, "brand": brand })
            };
            let docs: Vec<Value> = (first..first + 3).map(doc).collect();
            let docs = serde_json::to_vec(&docs).unwrap();
            index.upsert(index.mapper().parse_docs(&docs).unwrap()).unwrap();
        }
        let slow = SlowLog::new(Some(Duration::ZERO), false);
        let reg = IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap();
        let reg = Arc::new(reg);
        let ask = |method: &str, path: &str, query: &str, body: &str| -> Value {
            let (mut out, plain) = (Vec::new(), (false, ids::Accepted::default()));
            let body = body.as_bytes();
            dispatch_http(method, path, query, body, plain, &reg, &mut out, &mut None);
            serde_json::from_slice(&out).unwrap()
        };
        let order = |found: &Value| -> Vec<u64> {
            let hits = found["hits"].as_array().unwrap_or_else(|| panic!("{found}"));
            hits.iter().map(|hit| hit["id"].as_u64().unwrap()).collect()
        };
        let options = r#""sort":["-price"],"facets":["brand"]"#;
        let found = [
            ask("GET", "/indexes/a/search", "q=mug&sort=-price&facets=brand", ""),
            ask("POST", "/indexes/a/search", "", &format!(r#"{{"q":"mug",{options}}}"#)),
            ask(
                "POST",
                "/indexes/a/search",
                "",
                &format!(r#"{{"query":{{"kind":"terms","terms":["mug"]}},{options}}}"#),
            ),
            ask("POST", "/indexes/a/msearch", "", &format!(r#"[{{"q":"mug",{options}}}]"#))
                ["results"][0]
                .clone(),
        ];
        for found in found {
            assert_eq!(order(&found), [3, 2, 1]);
            let odd = serde_json::json!({ "value": "odd", "count": 2 });
            assert_eq!(found["facets"]["brand"]["values"][0], odd);
        }
        let both = format!(r#"{{"indexes":["a","b"],"q":"mug",{options}}}"#);
        let both = ask("POST", "/search", "", &both);
        assert_eq!(order(&both), [6, 5, 4, 3, 2, 1]);
        assert_eq!(both["facets"]["brand"]["values"][1]["count"], 3);

        assert_eq!(
            order(&ask("GET", "/indexes/a/search", "q=mug&brand=odd&sort=price", "")),
            [1, 3]
        );
        let page =
            r#"{"q":"mug","sort":["price","id"],"after":[10,1],"filter":{"price":{"max":25}}}"#;
        assert_eq!(order(&ask("POST", "/indexes/a/search", "", page)), [2]);
        // A hit of several indexes says which one it is from, and the page after it needs that.
        let after = |after: &Value| {
            let after = format!(r#""q":"mug","sort":["price","id"],"limit":1,"after":{after}"#);
            let both = ask("POST", "/search", "", &format!(r#"{{"indexes":["a","b"],{after}}}"#));
            (both, ask("POST", "/indexes/a/search", "", &format!("{{{after}}}")))
        };
        let (mut all, mut last) = (Vec::new(), Value::Null);
        loop {
            let found = after(&last).0;
            all.extend(order(&found));
            last = found["next"].clone();
            if last.is_null() {
                break;
            }
        }
        assert_eq!(all, [1, 2, 3, 4, 5, 6]);
        for (refused, why) in [
            (after(&serde_json::json!([10, 1])).0, "has no number of an index at its end"),
            (after(&serde_json::json!([10, 1, 0])).1, "ends with the number of an index"),
        ] {
            assert_eq!(refused["code"], "invalid_query", "{refused}");
            assert!(refused["error"].as_str().unwrap().contains(why), "{refused}");
        }
        ask("POST", "/indexes/a/search", "", page);
        let logged = ask("GET", "/slow", "", "")["searches"][0].clone();
        assert_eq!(
            (&logged["filters"], &logged["sort"]),
            (&serde_json::json!(["price"]), &serde_json::json!(["price", "id"]))
        );

        for (query, wanted) in [
            ("sort=prise", "`sort` names `prise`"),
            ("facets=title", "facet `title` is no field to count; those are price"),
            ("sort_by=id", "did you mean `sort`?"),
            ("weights=title", "expected names with numbers"),
            ("weights=price:2", "`weights` has `price`"),
            ("limit=few", "expected a whole number"),
            ("title=mug", "cannot filter by `title`"),
            ("tenant_id=1", "unknown query parameter `tenant_id` (use q"),
            ("price=cheap", "filter `price` must be a number"),
        ] {
            let said = ask("GET", "/indexes/a/search", &format!("q=mug&{query}"), "");
            assert!(said["error"].as_str().unwrap_or_default().contains(wanted), "{query}: {said}");
        }
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answer_of_any_size_arrives_whole() {
        for size in [0, 1, JOINED_BODY_MAX, JOINED_BODY_MAX + 1, 100_000] {
            let body: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            for close in [false, true] {
                let (mut out, mut head) = (Slow::default(), Vec::new());
                write_http_response(&mut out, &mut head, "200 OK", &body, close, None, None)
                    .unwrap();
                let end = out.got.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                let head = String::from_utf8(out.got[..end].to_vec()).unwrap();
                assert!(head.contains(&format!("Content-Length: {size}\r\n")), "{head}");
                assert_eq!(out.got[end..], body);
            }
        }
    }

    #[test]
    fn documents_go_to_disk_when_nothing_is_written() {
        let dir = std::env::temp_dir().join(format!("talond_rest_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let served = Served::new(Arc::new(engine));
        let write = |ids: std::ops::RangeInclusive<u64>| {
            let doc = |id| talonsearch_core::DocInput {
                id,
                title: "a title".to_owned(),
                ..Default::default()
            };
            served.engine.upsert_batch_live(ids.map(doc).collect()).unwrap();
        };
        let left = |after| {
            if served.is_due(after) {
                served.flush_soon();
            }
            served.engine.wait_for_maintenance();
            served.engine.l0_len()
        };
        let segments = || served.engine.segment_count();
        // A few hundred at a time, each followed by a quiet time.
        write(1..=300);
        assert_eq!([left(Duration::ZERO), left(Duration::ZERO)], [300, 300]);
        write(301..=999);
        assert_eq!([left(Duration::ZERO), left(Duration::ZERO)], [999, 999]);
        assert_eq!(segments(), 1);
        write(1000..=1000);
        // The first look sees the write, and both come too early.
        assert_eq!([left(REST_AFTER), left(REST_AFTER)], [1000, 1000]);

        // One that only reads leaves that to the one that writes.
        let live = TalonEngine::open_read_only_live(&dir).unwrap();
        let reader = Served::new(Arc::new(live));
        assert_eq!((reader.engine.l0_len(), reader.is_due(Duration::ZERO)), (1000, false));

        assert_eq!(left(Duration::ZERO), 0);
        let after = segments();
        // And then there is nothing to do, however long nothing comes.
        assert_eq!([left(Duration::ZERO), left(Duration::ZERO)], [0, 0]);
        assert_eq!(segments(), after);
        assert_eq!(served.engine.sizes().documents, 1000);
        drop((reader, served));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn threads_that_answer_end_after_the_requests_but_for_a_few() {
        let dir = std::env::temp_dir().join(format!("talond_workers_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let slow = SlowLog::new(None, false);
        let reg = IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap();
        let rt = ServerRuntime::start_with(Arc::new(reg), Duration::from_millis(100), REST_AFTER)
            .unwrap();
        let workers = || {
            let work = rt.work.lock();
            work.workers + work.aside
        };
        let becomes = |is_it: &dyn Fn(usize) -> bool| {
            let started = Instant::now();
            while !is_it(workers()) {
                assert!(started.elapsed() < Duration::from_secs(20), "{} threads", workers());
                thread::sleep(Duration::from_millis(5));
            }
        };
        let ask = |many: usize| {
            let mut clients: Vec<UnixStream> = Vec::new();
            for _ in 0..many {
                let (client, server) = UnixStream::pair().unwrap();
                // It has a worker until the rest comes.
                (&client).write_all(b"GET /health HTTP/1.1\r\n").unwrap();
                rt.accept_stream(ConnStream::Unix(server));
                clients.push(client);
            }
            becomes(&|now| now >= many);
            for mut client in clients {
                client.write_all(b"host: x\r\nconnection: close\r\n\r\n").unwrap();
                let mut answer = String::new();
                client.read_to_string(&mut answer).unwrap();
                assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            }
        };
        assert_eq!(workers(), WORKERS_KEPT);
        for _ in 0..3 {
            ask(WORKERS_KEPT + 2);
            becomes(&|now| now == WORKERS_KEPT);
        }
        // Those that stay wait more than once.
        thread::sleep(Duration::from_millis(300));
        assert_eq!(workers(), WORKERS_KEPT);
        ask(1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn documents_go_to_disk_while_others_only_read() {
        let dir = std::env::temp_dir().join(format!("talond_reads_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let slow = SlowLog::new(None, false);
        let reg = IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap();
        drop(reg.create_or_build("a", IndexSchema::default(), None, 1).unwrap());
        let served = Arc::clone(&reg.catalog.load().indexes["a"]);
        let rest_after = Duration::from_millis(500);
        let rt = ServerRuntime::start_with(Arc::new(reg), WORKER_WAITS, rest_after).unwrap();
        let started = Instant::now();
        for round in 1..=6_u64 {
            let doc = |id| talonsearch_core::DocInput { id, ..Default::default() };
            let ids = round * 10_000..round * 10_000 + 1000;
            served.engine.upsert_batch_live(ids.map(doc).collect()).unwrap();
            // As many at once as there are threads that stay, so none of these waits for long.
            while served.engine.l0_len() > 0 {
                assert!(started.elapsed() < Duration::from_secs(30), "round {round}");
                let ask = |_| {
                    let (mut client, server) = UnixStream::pair().unwrap();
                    let get = b"GET /health HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";
                    client.write_all(get).unwrap();
                    rt.accept_stream(ConnStream::Unix(server));
                    client
                };
                let clients: Vec<_> = (0..WORKERS_KEPT).map(ask).collect();
                for mut client in clients {
                    client.read_to_string(&mut String::new()).unwrap();
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        // Each made a small segment, and enough of them are merged without another write.
        served.engine.wait_for_maintenance();
        assert!(served.engine.segment_count() < 6, "{}", served.engine.segment_count());
        assert_eq!(served.engine.sizes().documents, 6000);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quiet_indexes_go_to_disk_one_after_the_other() {
        let dir = std::env::temp_dir().join(format!("talond_turns_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let slow = SlowLog::new(None, false);
        let reg = IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap();
        for n in 0..8 {
            drop(reg.create_or_build(&n.to_string(), IndexSchema::default(), None, 1).unwrap());
        }
        let all: Vec<_> = reg.catalog.load().indexes.values().cloned().collect();
        for served in &all {
            let doc = |id| talonsearch_core::DocInput { id, ..Default::default() };
            served.engine.upsert_batch_live((1..=8_192).map(doc).collect()).unwrap();
        }
        let mut rests = Rests::new(Duration::from_millis(50));
        let started = Instant::now();
        let left = || all.iter().filter(|served| served.engine.l0_len() > 0).count();
        while left() > 0 {
            assert!(started.elapsed() < Duration::from_secs(60), "{} left", left());
            rests.look(&reg);
            let working = all.iter().filter(|served| served.engine.is_working()).count();
            assert!(working <= 1, "{working} at once");
        }
        assert!(all.iter().all(|served| served.engine.sizes().documents == 8_192));
        drop((all, reg));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_server_that_cannot_listen_leaves_the_indexes_free() {
        let dir = std::env::temp_dir().join(format!("talond_bind_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        drop(TalonEngine::create_empty(&dir.join("a"), IndexSchema::default()).unwrap());
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let options = ServerOptions {
            data_dir: dir.clone(),
            http_addr: Some(taken.local_addr().unwrap().to_string()),
            ..ServerOptions::default()
        };
        assert_eq!(serve(options).unwrap_err().kind(), ErrorKind::AddrInUse);
        TalonEngine::open(&dir.join("a")).unwrap().delete_live(1).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A server that is killed, or an error, can leave some of the files. They must not become an index
    /// again, whose settings may be gone already.
    #[cfg(unix)]
    #[test]
    fn what_is_left_of_a_deleted_index_is_no_index() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("talon_deleted_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = || {
            let slow = SlowLog::new(None, false);
            IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap()
        };
        let schema = IndexSchema {
            language: talonsearch_core::StemmerMode::German,
            ..IndexSchema::default()
        };
        let reg = open();
        for name in ["a", "b", "c", "d"] {
            drop(reg.create_or_build(name, schema.clone(), None, 1).unwrap());
            // Its files cannot be deleted, so the rest may be or may not.
            let segment = dir.join(name).join("seg_1");
            fs::set_permissions(&segment, fs::Permissions::from_mode(0o500)).unwrap();
            let _ = reg.delete(name);
            if segment.exists() {
                fs::set_permissions(&segment, fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        drop(reg);
        let reg = open();
        assert_eq!(reg.list(), Vec::<String>::new());
        let new = reg.create_or_build("a", schema, None, 1).unwrap();
        assert_eq!(
            (new.schema().language, new.sizes().documents),
            (talonsearch_core::StemmerMode::German, 0)
        );
        drop((reg, new));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A filter that is read as an option would find more than was asked for.
    #[test]
    fn a_field_with_the_name_of_an_option_is_a_filter_in_a_query_string() {
        let index = |fields: Value| {
            let schema = serde_json::json!({ "fields": fields });
            DocMapper::new(&serde_json::from_value::<IndexSchema>(schema).unwrap())
        };
        let ways = |qs: &str, mapper: &DocMapper| {
            let search = read_query_string::<SearchBody>(qs, mapper, GET_OPTIONS)
                .and_then(|asked| asked.into_search_request(mapper));
            let ids = read_query_string::<talonsearch_core::IdsRequest>(qs, mapper, ids::OPTIONS)
                .and_then(|asked| asked.into_search(mapper));
            let complete = read_query_string::<CompleteBody>(qs, mapper, COMPLETE_OPTIONS)
                .and_then(|asked| asked.into_complete_request(mapper));
            [search.map(|r| r.filter), ids.map(|(r, _)| r.filter), complete.map(|r| r.filter)]
        };
        for name in GET_OPTIONS.split(", ").filter(|name| *name != "q") {
            for word in ["filter", "number", "customer"] {
                let mapper = index(serde_json::json!({ "sku": "id", "name": "title", name: word }));
                let want = mapper.read_filter(serde_json::json!({ name: "7" })).unwrap();
                assert!(!want.is_empty());
                for found in ways(&format!("q=mug&{name}=7"), &mapper) {
                    assert_eq!(found.as_ref(), Ok(&want), "{name}");
                }
                for found in ways(&format!("{name}=&q=mug"), &mapper) {
                    let is_missing = found
                        .as_ref()
                        .is_err_and(|why| *why == talonsearch_core::doc::missing_tenant(name));
                    assert!(is_missing || word != "customer", "{name}: {found:?}");
                }
            }
        }
        // A field that no filter asks for takes no option away.
        let mapper = index(serde_json::json!({ "sku": "id", "limit": "title" }));
        let search = read_query_string::<SearchBody>("q=mug&limit=3", &mapper, GET_OPTIONS);
        assert_eq!(search.unwrap().into_search_request(&mapper).unwrap().limit, 3);
        for (given, want) in [("500", Some(500)), ("0", Some(0)), ("", None)] {
            let qs = format!("q=mug&search_timeout_ms={given}");
            let search = read_query_string::<SearchBody>(&qs, &mapper, GET_OPTIONS).unwrap();
            assert_eq!(search.into_search_request(&mapper).unwrap().search_timeout_ms, want);
        }
    }

    #[test]
    fn no_route_answers_with_more_than_the_limit() {
        let dir = std::env::temp_dir().join(format!("talon_answer_size_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema = serde_json::from_str(
            r#"{"fields":{"id":"id","title":"title","body":"text","note":"filter"}}"#,
        )
        .unwrap();
        let engine = TalonEngine::create_empty(&dir.join("a"), schema).unwrap();
        let doc = |id: usize| {
            let long = format!("mug {id} {}", "tea ".repeat(5_000));
            serde_json::json!({ "id": id, "title": long, "body": long, "note": &long[..4_000] })
        };
        let docs = serde_json::to_vec(&(1..=1000).map(doc).collect::<Vec<_>>()).unwrap();
        engine.upsert(engine.mapper().parse_docs(&docs).unwrap()).unwrap();
        engine.flush_l0(1).unwrap();
        drop(engine);
        let slow = SlowLog::new(None, false);
        let mut reg =
            IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap();
        reg.search_timeout_ms = 0;
        let ask = |path: &str, body: Value| {
            let (body, mut out) = (serde_json::to_vec(&body).unwrap(), Vec::new());
            let plain = (false, ids::Accepted::default());
            let reply = dispatch_http("POST", path, "", &body, plain, &reg, &mut out, &mut None);
            (reply.0, out)
        };
        let many = |options: Value| {
            let mut one = serde_json::json!({ "q": "mug" });
            one.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
            one
        };
        let docs = serde_json::json!({ "limit": 1000, "include_docs": true });
        let titles = serde_json::json!({ "limit": 1000, "highlight": true });
        let counts =
            serde_json::json!({ "limit": 1, "facets": [{ "field": "note", "limit": 1000 }] });
        let mut refused = 0;
        for (path, body) in [
            ("/indexes/a/search", many(docs.clone())),
            ("/indexes/a/search", many(titles)),
            ("/search", {
                let mut both = many(docs);
                both["indexes"] = serde_json::json!(["a"]);
                both
            }),
            ("/indexes/a/msearch", vec![many(counts.clone()); 128].into()),
        ] {
            let (status, out) = ask(path, body);
            let said = String::from_utf8_lossy(&out[..out.len().min(500)]);
            assert_eq!(status, "413 Payload Too Large", "{path}: {said}");
            assert!(said.contains(r#""code":"answer_too_large""#), "{said}");
            assert!(said.contains("more than 16 MiB; ask for fewer hits"), "{said}");
            refused += 1;
            assert_eq!(reg.refused.load(Ordering::Relaxed), refused, "{path}");
        }
        let few = serde_json::json!({ "limit": 100, "include_docs": true });
        for body in [many(few), many(counts)] {
            assert_eq!(ask("/indexes/a/search", body).0, "200 OK");
        }
        // No texts, however many hits.
        let plain = vec![many(serde_json::json!({ "limit": 1000 })); 128];
        assert_eq!(ask("/indexes/a/msearch", plain.into()).0, "200 OK");
        drop(reg);

        // Facet counts alone must still be refused when they exceed 16 MiB even with no hydrated hits.
        let facet_schema = serde_json::from_str(
            r#"{"fields":{"id":"id","title":"title","body":"text","f1":"filter","f2":"filter","f3":"filter","f4":"filter","f5":"filter"}}"#,
        )
        .unwrap();
        let facet_eng = TalonEngine::create_empty(&dir.join("facets"), facet_schema).unwrap();
        let pad = "v".repeat(3_900);
        let facet_docs: Vec<_> = (1..=1000)
            .map(|id| {
                let v = format!("{id:04}_{pad}");
                serde_json::json!({
                    "id": id,
                    "title": "mug",
                    "f1": v, "f2": v, "f3": v, "f4": v, "f5": v
                })
            })
            .collect();
        let bytes = serde_json::to_vec(&facet_docs).unwrap();
        facet_eng.upsert(facet_eng.mapper().parse_docs(&bytes).unwrap()).unwrap();
        facet_eng.flush_l0(1).unwrap();
        // A single >16 MiB document without facets is still allowed.
        let huge = serde_json::to_vec(&serde_json::json!({
            "id": 9999,
            "title": "giant",
            "body": "x".repeat(17 << 20),
        }))
        .unwrap();
        facet_eng.upsert(facet_eng.mapper().parse_docs(&huge).unwrap()).unwrap();
        drop(facet_eng);
        let slow2 = SlowLog::new(None, false);
        let mut reg2 =
            IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow2).unwrap();
        reg2.search_timeout_ms = 0;
        let ask2 = |path: &str, body: Value| {
            let (body, mut out) = (serde_json::to_vec(&body).unwrap(), Vec::new());
            let plain = (false, ids::Accepted::default());
            let reply = dispatch_http("POST", path, "", &body, plain, &reg2, &mut out, &mut None);
            (reply.0, out)
        };
        let big_facets = serde_json::json!({
            "q": "mug",
            "limit": 1,
            "include_docs": false,
            "facets": [
                { "field": "f1", "limit": 1000 },
                { "field": "f2", "limit": 1000 },
                { "field": "f3", "limit": 1000 },
                { "field": "f4", "limit": 1000 },
                { "field": "f5", "limit": 1000 }
            ]
        });
        for (path, body) in [
            ("/indexes/facets/search", big_facets.clone()),
            ("/search", {
                let mut m = big_facets;
                m["indexes"] = serde_json::json!(["facets"]);
                m
            }),
        ] {
            let (status, out) = ask2(path, body);
            let said = String::from_utf8_lossy(&out[..out.len().min(500)]);
            assert_eq!(status, "413 Payload Too Large", "{path}: {said}");
            assert!(said.contains(r#""code":"answer_too_large""#), "{said}");
        }
        let giant_req = serde_json::json!({ "q": "giant", "limit": 1, "include_docs": true });
        assert_eq!(ask2("/indexes/facets/search", giant_req).0, "200 OK");
        drop(reg2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_search_for_too_many_words_counts_as_refused_once() {
        let dir = std::env::temp_dir().join(format!("talon_many_words_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir.join("a"), IndexSchema::default()).unwrap();
        // Each of these parts stands for every word.
        let body = (0..70_000).map(|n| format!("{}{n}", "a".repeat(40)));
        let body = body.collect::<Vec<_>>().join(" ");
        let doc = talonsearch_core::DocInput { id: 1, body, ..Default::default() };
        engine.upsert_batch_live(vec![doc]).unwrap();
        drop(engine);
        let slow = SlowLog::new(None, false);
        let mut reg =
            IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap();
        reg.search_timeout_ms = 0;
        let parts = (2..32).map(|n| format!("*{}*", "a".repeat(n)));
        let q = parts.collect::<Vec<_>>().join(" OR ");
        let one = serde_json::json!({ "q": q });
        let mut both = one.clone();
        both["indexes"] = serde_json::json!(["a"]);
        for (n, (path, body)) in [
            ("/indexes/a/search", one.clone()),
            ("/indexes/a/ids", one.clone()),
            ("/indexes/a/msearch", serde_json::json!([one, one, one, one])),
            ("/search", both),
        ]
        .into_iter()
        .enumerate()
        {
            let (body, mut out) = (serde_json::to_vec(&body).unwrap(), Vec::new());
            let plain = (false, ids::Accepted::default());
            let reply = dispatch_http("POST", path, "", &body, plain, &reg, &mut out, &mut None);
            let why = String::from_utf8(out).unwrap();
            assert!(reply.0.starts_with("400") && why.contains("more than 2000000 words"), "{why}");
            assert_eq!(reg.refused.load(Ordering::Relaxed), n as u64 + 1, "{path}");
        }
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    /// While a live reader takes up new documents, too. The batches must not wait for each other then.
    #[test]
    fn all_answers_of_a_batch_come_from_one_moment() {
        let dir = std::env::temp_dir().join(format!("talon_one_batch_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let writer = TalonEngine::create_empty(&dir.join("a"), IndexSchema::default()).unwrap();
        let open = |live| {
            IndexRegistry::open(
                dir.clone(),
                false,
                live,
                Vec::new(),
                None,
                SlowLog::new(None, false),
            )
        };
        let mut reader = open(true).unwrap();
        reader.search_timeout_ms = 0;
        let reader = Arc::new(reader);
        let (done, ended) = std::sync::mpsc::channel();
        for _ in 0..4 {
            let (reader, done) = (Arc::clone(&reader), done.clone());
            thread::spawn(move || {
                let body = serde_json::to_vec(&vec![
                    serde_json::json!({
                        "q": "mug",
                        "need_exact_total": true,
                    });
                    64
                ])
                .unwrap();
                let mut out = Vec::new();
                let mut seen = 0;
                while seen < 40 {
                    let path = "/indexes/a/msearch";
                    let plain = (false, ids::Accepted::default());
                    dispatch_http("POST", path, "", &body, plain, &reader, &mut out, &mut None);
                    let found: Value = serde_json::from_slice(&out).unwrap();
                    let total = |r: &Value| r["total_hits"].as_u64().unwrap();
                    let totals: Vec<u64> = found["results"]
                        .as_array()
                        .unwrap_or_else(|| panic!("{found}"))
                        .iter()
                        .map(total)
                        .collect();
                    // All of one moment, and never of an earlier one than before.
                    assert!(totals.iter().all(|t| *t == totals[0]), "{totals:?}");
                    assert!(totals[0] % 500 == 0 && totals[0] >= seen * 500, "{totals:?}");
                    seen = totals[0] / 500;
                }
                done.send(()).unwrap();
            });
        }
        // On a thread of its own, so that the test ends also when the searches hang.
        thread::spawn(move || {
            for n in 0..40u64 {
                let doc = |i| talonsearch_core::doc::DocInput {
                    id: n * 500 + i,
                    title: "mug".to_owned(),
                    ..Default::default()
                };
                writer.upsert_batch_live((0..500).map(doc).collect()).unwrap();
                thread::sleep(Duration::from_millis(5));
            }
        });
        for _ in 0..4 {
            ended.recv_timeout(Duration::from_secs(20)).expect("the searches hang");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_get_and_post_highlight_escape_html() {
        let dir =
            std::env::temp_dir().join(format!("talon_http_escape_html_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let engine = TalonEngine::create_empty(&dir.join("docs"), IndexSchema::default()).unwrap();
        engine
            .upsert_live(talonsearch_core::doc::DocInput {
                id: 1,
                title: r#"<script>alert("x")</script> & 'quoted'"#.to_owned(),
                body: r#"<script>alert("x")</script> & 'quoted'"#.to_owned(),
                ..Default::default()
            })
            .unwrap();
        engine.flush_l0(1).unwrap();
        drop(engine);

        let reg = IndexRegistry::open(
            dir.clone(),
            false,
            false,
            Vec::new(),
            None,
            SlowLog::new(None, false),
        )
        .unwrap();
        let plain = (false, ids::Accepted::default());
        let expected_raw = r#"<script><mark>alert</mark>("x")</script> & 'quoted'"#;
        let expected_esc =
            "&lt;script&gt;<mark>alert</mark>(&quot;x&quot;)&lt;/script&gt; &amp; &#39;quoted&#39;";

        // GET with highlight_escape_html=false gives the text as it is.
        let mut out = Vec::new();
        let (status, _) = dispatch_http(
            "GET",
            "/indexes/docs/search",
            "q=alert&highlight=true&highlight_escape_html=false",
            &[],
            plain,
            &reg,
            &mut out,
            &mut None,
        );
        assert_eq!(status, "200 OK");
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["hits"][0]["highlighted_title"], expected_raw);
        assert_eq!(parsed["hits"][0]["snippet"], expected_raw);

        // GET escapes document text and leaves <mark> untouched when nothing is said.
        out.clear();
        let (status, _) = dispatch_http(
            "GET",
            "/indexes/docs/search",
            "q=alert&highlight=true",
            &[],
            plain,
            &reg,
            &mut out,
            &mut None,
        );
        assert_eq!(status, "200 OK");
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["hits"][0]["highlighted_title"], expected_esc);
        assert_eq!(parsed["hits"][0]["snippet"], expected_esc);

        // POST with custom tags leaves custom tags unescaped.
        let expected_custom = r#"&lt;script&gt;<b class="m">alert</b>(&quot;x&quot;)&lt;/script&gt; &amp; &#39;quoted&#39;"#;
        for body in [
            serde_json::json!({
                "q": "alert",
                "highlight": true,
                "highlight_pre": r#"<b class="m">"#,
                "highlight_post": "</b>",
            }),
            serde_json::json!({
                "query": { "kind": "terms", "terms": ["alert"], "highlight": true },
                "highlight_pre": r#"<b class="m">"#,
                "highlight_post": "</b>",
            }),
        ] {
            out.clear();
            let bytes = serde_json::to_vec(&body).unwrap();
            let (status, _) = dispatch_http(
                "POST",
                "/indexes/docs/search",
                "",
                &bytes,
                plain,
                &reg,
                &mut out,
                &mut None,
            );
            assert_eq!(status, "200 OK");
            let parsed: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(parsed["hits"][0]["highlighted_title"], expected_custom);
            assert_eq!(parsed["hits"][0]["snippet"], expected_custom);
        }

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn heterogeneous_msearch_across_schemas_languages_ids_and_private_fields() {
        let dir = std::env::temp_dir().join(format!("talon_het_msearch_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        // Index 1: English, numeric id, customer ACL + private notes + number field
        let articles_schema: IndexSchema = serde_json::from_str(
            r#"{
                "language": "english",
                "fields": {
                    "id": "id",
                    "title": "title",
                    "body": "text",
                    "secret": "private",
                    "tenant_id": "customer",
                    "year": "number"
                }
            }"#,
        )
        .unwrap();
        let articles = TalonEngine::create_empty(&dir.join("articles"), articles_schema).unwrap();
        let article_docs = serde_json::to_vec(&serde_json::json!([
            {
                "id": 10,
                "title": "Running Shoes Guide",
                "body": "Best shoes for runners.",
                "secret": "internal-audit-token",
                "tenant_id": 7,
                "year": 2025
            },
            {
                "id": 20,
                "title": "Running Hats",
                "body": "Lightweight caps.",
                "secret": "internal-audit-token",
                "tenant_id": 8,
                "year": 2026
            }
        ]))
        .unwrap();
        articles.upsert(articles.mapper().parse_docs(&article_docs).unwrap()).unwrap();
        drop(articles);

        // Index 2: German, text_id, custom filter + price
        let products_schema: IndexSchema = serde_json::from_str(
            r#"{
                "language": "german",
                "fields": {
                    "sku": "text_id",
                    "name": "title",
                    "brand": "filter",
                    "price": "number"
                }
            }"#,
        )
        .unwrap();
        let products = TalonEngine::create_empty(&dir.join("products"), products_schema).unwrap();
        let product_docs = serde_json::to_vec(&serde_json::json!([
            { "sku": "sku-de-1", "name": "Häuser bauen", "brand": "Acme", "price": 49.5 },
            { "sku": "sku-de-2", "name": "Tassen blau", "brand": "Beta", "price": 12.0 }
        ]))
        .unwrap();
        products.upsert(products.mapper().parse_docs(&product_docs).unwrap()).unwrap();
        drop(products);

        let slow = SlowLog::new(None, false);
        let reg = Arc::new(
            IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap(),
        );
        let ask = |method: &str,
                   path: &str,
                   qs: &str,
                   body: &[u8]|
         -> (&'static str, Option<&'static str>, Value) {
            let (mut out, plain) = (Vec::new(), (false, ids::Accepted::default()));
            let (status, hdr) =
                dispatch_http(method, path, qs, body, plain, &reg, &mut out, &mut None);
            let parsed = if out.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&out).unwrap_or_else(|e| {
                    panic!("invalid json ({e}): {}", String::from_utf8_lossy(&out))
                })
            };
            (status, hdr, parsed)
        };

        // GET / advertises POST /msearch
        let (st, _, root) = ask("GET", "/", "", b"");
        assert_eq!(st, "200 OK");
        let routes: Vec<&str> =
            root["routes"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(routes.contains(&"POST /msearch"), "routes missing POST /msearch: {routes:?}");

        // Non-POST returns 405 Method Not Allowed; OPTIONS returns 204
        let (st, hdr, err) = ask("GET", "/msearch", "", b"");
        assert_eq!(st, "405 Method Not Allowed");
        assert_eq!(hdr, Some("Allow: POST, OPTIONS"));
        assert_eq!(err["code"], "method_not_allowed");
        assert_eq!(ask("OPTIONS", "/msearch", "", b"").0, "204 No Content");

        // Query parameters are refused
        let (st, _, err) = ask("POST", "/msearch", "limit=5", b"[]");
        assert_eq!(st, "400 Bad Request");
        assert_eq!(err["code"], "invalid_query");

        // Empty batch (wrapped and bare)
        for empty in [br#"{"requests":[]}"#.as_slice(), b"[]".as_slice()] {
            let (st, _, res) = ask("POST", "/msearch", "", empty);
            assert_eq!(st, "200 OK");
            assert_eq!(res, serde_json::json!({ "results": [] }));
        }

        // Heterogeneous parallel batch (>= 4 items):
        // [0] articles (English stem "run" -> "Running", numeric id, customer ACL tenant 7, default include_private=false)
        // [1] products (German stem "haus" -> "Häuser", text_id "sku-de-1", brand filter + include_docs)
        // [2] articles (query private term with include_private=false -> 0 hits)
        // [3] articles (query private term with include_private=true, tenant 8 -> hit id 20 with secret)
        // [4] products (structured match_all with sort & facets)
        let batch = serde_json::to_vec(&serde_json::json!({
            "requests": [
                { "index": "articles", "q": "run", "filter": { "tenant_id": 7 }, "include_docs": true },
                { "index": "products", "q": "haus", "filter": { "brand": "Acme" }, "include_docs": true },
                { "index": "articles", "q": "internal-audit-token", "filter": { "tenant_id": 8 } },
                { "index": "articles", "q": "internal-audit-token", "filter": { "tenant_id": 8 }, "include_private": true, "include_docs": true },
                { "index": "products", "query": { "kind": "match_all" }, "sort": ["price"], "facets": ["brand"] }
            ]
        }))
        .unwrap();
        let (st, _, res) = ask("POST", "/msearch", "", &batch);
        assert_eq!(st, "200 OK", "{res}");
        let results = res["results"].as_array().unwrap();
        assert_eq!(results.len(), 5);

        // [0]: English numeric id 10, private field stripped from doc
        assert_eq!(results[0]["total_hits"], 1);
        assert_eq!(results[0]["hits"][0]["id"], 10);
        assert_eq!(results[0]["hits"][0]["doc"]["title"], "Running Shoes Guide");
        assert!(results[0]["hits"][0]["doc"].get("secret").is_none());

        // [1]: German text_id "sku-de-1"
        assert_eq!(results[1]["total_hits"], 1);
        assert_eq!(results[1]["hits"][0]["id"], "sku-de-1");
        assert_eq!(results[1]["hits"][0]["doc"]["brand"], "Acme");

        // [2]: private field invisible without include_private
        assert_eq!(results[2]["total_hits"], 0);

        // [3]: private field visible with include_private: true
        assert_eq!(results[3]["total_hits"], 1);
        assert_eq!(results[3]["hits"][0]["id"], 20);
        assert_eq!(results[3]["hits"][0]["doc"]["secret"], "internal-audit-token");

        // [4]: sorted products + facets
        let sorted_skus: Vec<&str> = results[4]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_str().unwrap())
            .collect();
        assert_eq!(sorted_skus, ["sku-de-2", "sku-de-1"]);
        assert_eq!(results[4]["facets"]["brand"]["values"].as_array().unwrap().len(), 2);

        // Bare JSON array works too (sequential path, < 4 items)
        let bare = serde_json::to_vec(&serde_json::json!([
            { "index": "articles", "q": "shoes" },
            { "index": "products", "q": "tassen" }
        ]))
        .unwrap();
        let (st, _, res) = ask("POST", "/msearch", "", &bare);
        assert_eq!(st, "200 OK", "{res}");
        assert_eq!(res["results"][0]["hits"][0]["id"], 10);
        assert_eq!(res["results"][1]["hits"][0]["id"], "sku-de-2");

        // Unknown index returns 404 index_not_found
        let missing_idx =
            br#"{"requests":[{"index":"articles","q":"run"},{"index":"nope","q":"x"}]}"#;
        let (st, _, err) = ask("POST", "/msearch", "", missing_idx);
        assert_eq!(st, "404 Not Found");
        assert_eq!(err["code"], "index_not_found");
        assert!(err["error"].as_str().unwrap().contains("nope"), "{err}");

        // Missing or empty `index` returns 400 invalid_query naming msearch requests[i]
        for (body, expected_idx) in [
            (br#"{"requests":[{"index":"articles","q":"run"},{"q":"run"}]}"#.as_slice(), 1),
            (br#"[{"index":"","q":"run"}]"#.as_slice(), 0),
        ] {
            let (st, _, err) = ask("POST", "/msearch", "", body);
            assert_eq!(st, "400 Bad Request", "{err}");
            assert_eq!(err["code"], "invalid_query");
            assert!(
                err["error"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("msearch requests[{expected_idx}]:")),
                "{err}"
            );
        }

        // Non-string `index` returns 400 invalid_query naming msearch requests[i]
        let non_str = br#"{"requests":[{"index":"articles","q":"run"},{"index":42,"q":"run"}]}"#;
        let (st, _, err) = ask("POST", "/msearch", "", non_str);
        assert_eq!(st, "400 Bad Request");
        assert_eq!(err["code"], "invalid_query");
        assert!(err["error"].as_str().unwrap().contains("msearch requests[1]:"), "{err}");

        // Duplicate `index`, duplicate search option, or duplicate inner filter field refused with
        // 400 naming the failing `msearch requests[i]` item.
        for (dup, expected_idx) in [
            (
                br#"{"requests":[{"index":"articles","index":"products","q":"run"}]}"#.as_slice(),
                0,
            ),
            (
                br#"{"requests":[{"index":"articles","q":"run"},{"index":"products","q":"haus","limit":5,"limit":10}]}"#
                    .as_slice(),
                1,
            ),
            (
                br#"{"requests":[{"index":"products","q":"haus"},{"index":"articles","q":"run","filter":{"year":2025,"year":2026}}]}"#
                    .as_slice(),
                1,
            ),
        ] {
            let (st, _, err) = ask("POST", "/msearch", "", dup);
            assert_eq!(st, "400 Bad Request", "{err}");
            assert_eq!(err["code"], "invalid_query");
            let msg = err["error"].as_str().unwrap();
            assert!(msg.contains(&format!("msearch requests[{expected_idx}]:")), "{err}");
            assert!(msg.contains("duplicate field"), "{err}");
        }

        // Oversized word list in item 1 returns 400 invalid_query naming msearch requests[1]
        let too_many_words = serde_json::to_vec(&serde_json::json!({
            "requests": [
                { "index": "articles", "q": "run" },
                { "index": "products", "q": "haus", "exclude_terms": vec!["x"; 1025] }
            ]
        }))
        .unwrap();
        let (st, _, err) = ask("POST", "/msearch", "", &too_many_words);
        assert_eq!(st, "400 Bad Request", "{err}");
        assert_eq!(err["code"], "invalid_query");
        assert!(err["error"].as_str().unwrap().starts_with("msearch requests[1]:"), "{err}");
        assert!(err["error"].as_str().unwrap().contains("exclude_terms"), "{err}");

        // Per-item execution error (`typed_words_first: true` on an index built without it) names
        // `msearch requests[1]` on both sequential (< 4) and parallel (>= 4) execution paths.
        for batch in [
            serde_json::json!({
                "requests": [
                    { "index": "articles", "q": "run" },
                    { "index": "products", "q": "haus", "typed_words_first": true }
                ]
            }),
            serde_json::json!({
                "requests": [
                    { "index": "articles", "q": "run" },
                    { "index": "products", "q": "haus", "typed_words_first": true },
                    { "index": "articles", "q": "shoes" },
                    { "index": "products", "q": "tassen" }
                ]
            }),
        ] {
            let body = serde_json::to_vec(&batch).unwrap();
            let (st, _, err) = ask("POST", "/msearch", "", &body);
            assert_eq!(st, "400 Bad Request", "{err}");
            assert_eq!(err["code"], "invalid_query");
            let msg = err["error"].as_str().unwrap();
            assert!(msg.starts_with("msearch requests[1]:"), "{err}");
            assert!(msg.contains("typed_words_first"), "{err}");
        }

        // Sequential batch short-circuits when item 0 fails: returns `msearch requests[0]` and
        // leaves the second index's search count unchanged.
        let product_search_counts = || -> Vec<String> {
            metrics::prometheus(&reg)
                .lines()
                .filter(|l| l.starts_with(r#"talonsearch_search_seconds_count{index="products","#))
                .map(str::to_owned)
                .collect()
        };
        let counts_before = product_search_counts();
        let fail_first = serde_json::to_vec(&serde_json::json!({
            "requests": [
                { "index": "articles", "q": "run", "typed_words_first": true },
                { "index": "products", "q": "haus" }
            ]
        }))
        .unwrap();
        let (st, _, err) = ask("POST", "/msearch", "", &fail_first);
        assert_eq!(st, "400 Bad Request", "{err}");
        assert_eq!(err["code"], "invalid_query");
        assert!(err["error"].as_str().unwrap().starts_with("msearch requests[0]:"), "{err}");
        assert_eq!(product_search_counts(), counts_before);

        // Exactly MAX_MSEARCH_BATCH (128) items succeed in both bare and wrapped forms.
        let max_items = vec![serde_json::json!({ "index": "articles", "q": "run" }); 128];
        for body in [
            serde_json::to_vec(&max_items).unwrap(),
            serde_json::to_vec(&serde_json::json!({ "requests": max_items })).unwrap(),
        ] {
            let (st, _, res) = ask("POST", "/msearch", "", &body);
            assert_eq!(st, "200 OK", "{res}");
            assert_eq!(res["results"].as_array().unwrap().len(), 128);
        }

        // Item 129 stops immediately with `batch_too_large` without reading a malformed tail,
        // including when an out-of-range numeric literal makes `lists::look` stop early.
        let rest_128 = vec![r#"{"index":"articles","q":"run"}"#; 128].join(",");
        for truncated in [
            format!(r#"[{{"index":"articles","q":"run","limit":1e500}},{rest_128}, !malformed"#),
            format!(
                r#"{{"requests":[{{"index":"articles","q":"run","limit":1e500}},{rest_128}, !malformed"#
            ),
        ] {
            let (st, _, err) = ask("POST", "/msearch", "", truncated.as_bytes());
            assert_eq!(st, "400 Bad Request", "{err}");
            assert_eq!(err["code"], "batch_too_large", "{err}");
        }

        // Schema-invalid filter for target index returns 400 invalid_query naming msearch requests[i]
        let bad_filter = br#"{"requests":[{"index":"articles","q":"run","filter":{"year":2025}},{"index":"products","q":"haus","filter":{"year":2025}}]}"#;
        let (st, _, err) = ask("POST", "/msearch", "", bad_filter);
        assert_eq!(st, "400 Bad Request");
        assert_eq!(err["code"], "invalid_query");
        assert!(err["error"].as_str().unwrap().contains("msearch requests[1]:"), "{err}");
        assert!(err["error"].as_str().unwrap().contains("year"), "{err}");

        // Unknown search option returns 400 invalid_query naming msearch requests[i] with hint
        let typo_opt = br#"[{"index":"articles","q":"run","limti":5}]"#;
        let (st, _, err) = ask("POST", "/msearch", "", typo_opt);
        assert_eq!(st, "400 Bad Request");
        assert_eq!(err["code"], "invalid_query");
        assert!(err["error"].as_str().unwrap().contains("msearch requests[0]:"), "{err}");
        assert!(err["error"].as_str().unwrap().contains("did you mean `limit`?"), "{err}");

        // > MAX_MSEARCH_BATCH (129 items) refused with 400 batch_too_large (both short and > LEAST_BYTES)
        let too_many_short = serde_json::to_vec(&vec![serde_json::json!({}); 129]).unwrap();
        let (st, _, err) = ask("POST", "/msearch", "", &too_many_short);
        assert_eq!(st, "400 Bad Request");
        assert_eq!(err["code"], "batch_too_large");

        let too_many_full = serde_json::to_vec(&serde_json::json!({
            "requests": vec![serde_json::json!({ "index": "articles", "q": "run" }); 129]
        }))
        .unwrap();
        let (st, _, err) = ask("POST", "/msearch", "", &too_many_full);
        assert_eq!(st, "400 Bad Request");
        assert_eq!(err["code"], "batch_too_large");

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn require_customer_filter_enforced_across_http_routes() {
        let dir = std::env::temp_dir().join(format!("talon_req_cust_http_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let reg = IndexRegistry::open(
            dir.clone(),
            false,
            false,
            Vec::new(),
            None,
            SlowLog::new(None, false),
        )
        .unwrap();
        let plain = (false, ids::Accepted::default());
        let call = |method: &str, path: &str, query: &str, body: &[u8]| -> (&'static str, Value) {
            let mut out = Vec::new();
            let reply = dispatch_http(method, path, query, body, plain, &reg, &mut out, &mut None);
            (reply.0, serde_json::from_slice(&out).unwrap())
        };

        // 1. Reject creating an index with require_customer_filter: true and no customer field.
        let bad_schema =
            br#"{"schema":{"fields":{"title":"title"},"require_customer_filter":true}}"#;
        let (status, body) = call("POST", "/indexes/bad", "", bad_schema);
        assert!(status.starts_with("400"), "{status}: {body}");
        assert!(
            body["error"].as_str().unwrap_or("").contains("requires a `customer` field"),
            "{body}"
        );

        // 2. Create two indexes with require_customer_filter: true, and one without it.
        let strict_schema = br#"{"schema":{"fields":{"title":"title","brand":"filter","shop":"customer"},"require_customer_filter":true}}"#;
        let open_schema =
            br#"{"schema":{"fields":{"title":"title","brand":"filter","shop":"customer"}}}"#;
        for (name, schema) in [
            ("shops_a", &strict_schema[..]),
            ("shops_b", &strict_schema[..]),
            ("shops_open", &open_schema[..]),
        ] {
            let (status, body) = call("POST", &format!("/indexes/{name}"), "", schema);
            assert!(status.starts_with("201"), "{name} {status}: {body}");
        }

        // Seed documents across two customers in shops_a and shops_b.
        let docs_a = br#"[{"id":1,"title":"enamel mug","brand":"Acme","shop":7},{"id":2,"title":"ceramic mug","brand":"Acme","shop":8}]"#;
        let docs_b = br#"[{"id":10,"title":"travel mug","brand":"Bolt","shop":7},{"id":11,"title":"glass mug","brand":"Bolt","shop":9}]"#;
        assert!(call("POST", "/indexes/shops_a/documents", "", docs_a).0.starts_with("200"));
        assert!(call("POST", "/indexes/shops_b/documents", "", docs_b).0.starts_with("200"));

        let check_refused = |label: &str, status: &str, body: &Value| {
            assert!(status.starts_with("400"), "{label}: {status} {body}");
            assert_eq!(body["code"], "invalid_query", "{label}: {body}");
            let msg = body["error"].as_str().unwrap_or("");
            assert!(
                msg.contains("`shop`") && msg.contains("require_customer_filter"),
                "{label}: {msg}"
            );
        };

        // 3. GET & POST /search refuse omitted / empty / non-customer-only / null customer filters.
        let (st, b) = call("GET", "/indexes/shops_a/search", "q=mug", b"");
        check_refused("GET search omitted", st, &b);
        let (st, b) = call("GET", "/indexes/shops_a/search", "q=mug&brand=Acme", b"");
        check_refused("GET search brand-only", st, &b);
        let (st, b) = call("GET", "/indexes/shops_a/search", "q=mug&shop=", b"");
        check_refused("GET search empty shop", st, &b);

        for (label, req) in [
            ("POST search omitted", &br#"{"q":"mug"}"#[..]),
            ("POST search empty filter", &br#"{"q":"mug","filter":{}}"#[..]),
            ("POST search brand-only", &br#"{"q":"mug","filter":{"brand":"Acme"}}"#[..]),
            ("POST search null shop", &br#"{"q":"mug","filter":{"shop":null}}"#[..]),
            ("POST search unset shop", &br#"{"q":"mug","filter":{},"unset_filters":["shop"]}"#[..]),
        ] {
            let (st, b) = call("POST", "/indexes/shops_a/search", "", req);
            check_refused(label, st, &b);
        }

        // Valid single customer and customer array succeed on GET & POST /search.
        let (st, b) = call("GET", "/indexes/shops_a/search", "q=mug&shop=7", b"");
        assert!(st.starts_with("200"), "{st}: {b}");
        assert_eq!(b["hits"].as_array().unwrap().len(), 1);
        assert_eq!(b["hits"][0]["id"], 1);

        let (st, b) =
            call("POST", "/indexes/shops_a/search", "", br#"{"q":"mug","filter":{"shop":[7,8]}}"#);
        assert!(st.starts_with("200"), "{st}: {b}");
        assert_eq!(b["hits"].as_array().unwrap().len(), 2);

        // 4. POST /msearch refuses a batch if any item omits the customer filter.
        let (st, b) = call(
            "POST",
            "/indexes/shops_a/msearch",
            "",
            br#"{"requests":[{"q":"mug","filter":{"shop":7}},{"q":"mug"}]}"#,
        );
        check_refused("POST msearch missing on item 1", st, &b);
        assert!(b["error"].as_str().unwrap().contains("msearch requests[1]"), "{b}");

        let (st, b) = call(
            "POST",
            "/indexes/shops_a/msearch",
            "",
            br#"{"requests":[{"q":"mug","filter":{"shop":7}},{"q":"mug","filter":{"shop":[7,8]}}]}"#,
        );
        assert!(st.starts_with("200"), "{st}: {b}");
        assert_eq!(b["results"][0]["hits"].as_array().unwrap().len(), 1);
        assert_eq!(b["results"][1]["hits"].as_array().unwrap().len(), 2);

        // 5. GET & POST /ids enforce customer filter.
        let (st, b) = call("GET", "/indexes/shops_a/ids", "q=mug", b"");
        check_refused("GET ids omitted", st, &b);
        let (st, b) = call("POST", "/indexes/shops_a/ids", "", br#"{"q":"mug"}"#);
        check_refused("POST ids omitted", st, &b);

        let (st, b) = call("GET", "/indexes/shops_a/ids", "q=mug&shop=7", b"");
        assert!(st.starts_with("200"), "{st}: {b}");
        assert_eq!(b["ids"], serde_json::json!([1]));
        let (st, b) =
            call("POST", "/indexes/shops_a/ids", "", br#"{"q":"mug","filter":{"shop":[7,8]}}"#);
        assert!(st.starts_with("200"), "{st}: {b}");
        assert_eq!(b["ids"], serde_json::json!([1, 2]));

        // 6. GET & POST /complete enforce customer filter.
        let (st, b) = call("GET", "/indexes/shops_a/complete", "q=enam", b"");
        check_refused("GET complete omitted", st, &b);
        let (st, b) = call("POST", "/indexes/shops_a/complete", "", br#"{"q":"enam"}"#);
        check_refused("POST complete omitted", st, &b);

        let (st, b) = call("GET", "/indexes/shops_a/complete", "q=enam&shop=7", b"");
        assert!(st.starts_with("200"), "{st}: {b}");
        assert_eq!(b["completions"], serde_json::json!(["enamel"]));
        let (st, b) = call(
            "POST",
            "/indexes/shops_a/complete",
            "",
            br#"{"q":"ceram","filter":{"shop":[7,8]}}"#,
        );
        assert!(st.starts_with("200"), "{st}: {b}");
        assert_eq!(b["completions"], serde_json::json!(["ceramic"]));

        // 7. POST /search and POST /complete across several indexes.
        let (st, b) = call(
            "POST",
            "/search",
            "",
            br#"{"indexes":["shops_a","shops_open"],"q":"mug","filter":{"shop":7}}"#,
        );
        assert!(st.starts_with("400"), "mixed schemas must fail: {st} {b}");
        assert!(b["error"].as_str().unwrap_or("").contains("require_customer_filter"), "{b}");

        let (st, b) =
            call("POST", "/search", "", br#"{"indexes":["shops_a","shops_b"],"q":"mug"}"#);
        check_refused("POST /search omitted", st, &b);
        let (st, b) =
            call("POST", "/complete", "", br#"{"indexes":["shops_a","shops_b"],"q":"trav"}"#);
        check_refused("POST /complete omitted", st, &b);

        let (st, b) = call(
            "POST",
            "/search",
            "",
            br#"{"indexes":["shops_a","shops_b"],"q":"mug","filter":{"shop":7}}"#,
        );
        assert!(st.starts_with("200"), "{st}: {b}");
        assert_eq!(b["hits"].as_array().unwrap().len(), 2);

        let (st, b) = call(
            "POST",
            "/complete",
            "",
            br#"{"indexes":["shops_a","shops_b"],"q":"trav","filter":{"shop":7}}"#,
        );
        assert!(st.starts_with("200"), "{st}: {b}");
        assert_eq!(b["completions"], serde_json::json!(["travel"]));

        // 8. Full-index sync (empty filter) STILL works on require_customer_filter indexes.
        let (st, b) = call("POST", "/indexes/shops_a/sync", "", b"{}");
        assert!(st.starts_with("201"), "sync begin with empty filter must succeed: {st} {b}");
        let sync_id = b["sync_id"].as_str().unwrap().to_owned();
        let (st, b) = call("DELETE", &format!("/indexes/shops_a/sync/{sync_id}"), "", b"");
        assert!(st.starts_with("200"), "sync abort failed: {st} {b}");

        // 9. GET /stats reports require_customer_filter: true, and omits it when false.
        let (st, b) = call("GET", "/indexes/shops_a/stats", "", b"");
        assert!(st.starts_with("200"), "{st}: {b}");
        assert_eq!(b["schema"]["require_customer_filter"], true);
        let (st, b) = call("GET", "/indexes/shops_open/stats", "", b"");
        assert!(st.starts_with("200"), "{st}: {b}");
        assert!(b["schema"].get("require_customer_filter").is_none(), "{b}");

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stats_includes_writer_health_on_read_only_live_reader_only_when_set() {
        let dir = std::env::temp_dir().join(format!("talon_stats_health_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let writer = TalonEngine::create_empty(&dir.join("a"), IndexSchema::default()).unwrap();
        let reader = IndexRegistry::open(
            dir.clone(),
            false,
            true,
            Vec::new(),
            None,
            SlowLog::new(None, false),
        )
        .unwrap();
        let ask_stats = || -> Value {
            let mut out = Vec::new();
            let plain = (false, ids::Accepted::default());
            let (status, _) = dispatch_http(
                "GET",
                "/indexes/a/stats",
                "",
                b"",
                plain,
                &reader,
                &mut out,
                &mut None,
            );
            assert_eq!(status, "200 OK");
            serde_json::from_slice(&out).unwrap()
        };

        let before = ask_stats();
        assert_eq!(before["ok"], true);
        assert!(before.get("writer_health").is_none(), "{before}");

        let large_lsn: u64 = 9_007_199_254_741_523;
        writer.set_writer_health(
            talonsearch_core::WriterHealthState::Ready,
            1_700_000_005_000,
            1_700_000_004_000,
            large_lsn,
        );
        let after = ask_stats();
        assert_eq!(after["writer_health"]["state"], "ready");
        assert_eq!(after["writer_health"]["heartbeat_ms"], 1_700_000_005_000u64);
        assert_eq!(after["writer_health"]["last_sync_ms"], 1_700_000_004_000u64);
        assert_eq!(after["writer_health"]["source_lsn"], "9007199254741523");

        // Safe integer cursor also serializes losslessly as a decimal string.
        writer.set_writer_health(
            talonsearch_core::WriterHealthState::Ready,
            1_700_000_006_000,
            1_700_000_004_000,
            42,
        );
        assert_eq!(ask_stats()["writer_health"]["source_lsn"], "42");

        drop((reader, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn aliases_swap_atomically_persist_and_enforce_invariants() {
        let dir = std::env::temp_dir().join(format!("talon_aliases_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open_reg = |read_only_live| {
            Arc::new(
                IndexRegistry::open(
                    dir.clone(),
                    false,
                    read_only_live,
                    Vec::new(),
                    None,
                    SlowLog::new(None, false),
                )
                .unwrap(),
            )
        };
        let call = |reg: &IndexRegistry,
                    method: &str,
                    path: &str,
                    query: &str,
                    body: &[u8]|
         -> (String, Value) {
            let (mut out, plain) = (Vec::new(), (false, ids::Accepted::default()));
            let (status, _) =
                dispatch_http(method, path, query, body, plain, reg, &mut out, &mut None);
            (status[..3].to_owned(), serde_json::from_slice(&out).unwrap())
        };

        let reg = open_reg(false);
        // Root advertises alias routes; /aliases starts empty.
        let (st, root) = call(&reg, "GET", "/", "", b"");
        assert_eq!(st, "200");
        let routes = root["routes"].as_array().unwrap();
        assert!(routes.iter().any(|r| r == "GET /aliases"));
        assert!(routes.iter().any(|r| r == "PUT|DELETE /aliases/:name"));
        assert_eq!(
            call(&reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {}}))
        );
        assert_eq!(call(&reg, "POST", "/aliases", "", b"{}").0, "405");
        // A rule of a proxy for `/aliases/` or `/indexes/` must hold for each path that has a route.
        for path in [
            "//aliases/products",
            "aliases/products",
            "//indexes/products",
            "///indexes/products/search",
        ] {
            assert_eq!(call(&reg, "GET", path, "", b"").0, "404", "{path}");
        }
        assert_eq!(call(&reg, "GET", "/aliases/products", "", b"").0, "405");

        // Create v1 + auxiliary index for multi-index search/complete.
        assert_eq!(call(&reg, "POST", "/indexes/products_v1", "", b"{}").0, "201");
        assert_eq!(call(&reg, "POST", "/indexes/blog", "", b"{}").0, "201");
        assert_eq!(
            call(
                &reg,
                "POST",
                "/indexes/products_v1/documents",
                "",
                br#"[{"id":1,"title":"Vintage Lamp","body":"Brass desk lamp"}]"#,
            )
            .0,
            "200"
        );
        assert_eq!(
            call(
                &reg,
                "POST",
                "/indexes/blog/documents",
                "",
                br#"[{"id":50,"title":"Lamp Guide","body":"Picking a warm lamp"}]"#,
            )
            .0,
            "200"
        );

        // Create alias products -> products_v1.
        let (st, created) =
            call(&reg, "PUT", "/aliases/products", "", br#"{"index":"products_v1"}"#);
        assert_eq!(st, "200");
        assert_eq!(
            created,
            serde_json::json!({"ok": true, "alias": "products", "index": "products_v1", "previous": null})
        );
        assert_eq!(
            call(&reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"products": "products_v1"}}))
        );
        // GET /indexes still lists only physical indexes.
        assert_eq!(
            call(&reg, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!(["blog", "products_v1"]))
        );

        // Transparent resolution across stats, search, msearch, complete, ids, doc CRUD, maintenance, /search, /complete.
        let (st, stats) = call(&reg, "GET", "/indexes/products/stats", "", b"");
        assert_eq!(
            (st.as_str(), stats["name"].as_str(), stats["documents"].as_u64()),
            ("200", Some("products_v1"), Some(1))
        );
        let (st, found) = call(&reg, "GET", "/indexes/products/search", "q=lamp", b"");
        assert_eq!((st.as_str(), found["hits"][0]["id"].as_u64()), ("200", Some(1)));
        let (st, found) = call(&reg, "POST", "/indexes/products/search", "", br#"{"q":"lamp"}"#);
        assert_eq!((st.as_str(), found["hits"][0]["id"].as_u64()), ("200", Some(1)));
        let (st, ms) = call(&reg, "POST", "/indexes/products/msearch", "", br#"[{"q":"lamp"}]"#);
        assert_eq!((st.as_str(), ms["results"][0]["hits"][0]["id"].as_u64()), ("200", Some(1)));
        let (st, comp) = call(&reg, "GET", "/indexes/products/complete", "q=la", b"");
        assert_eq!((st.as_str(), &comp["completions"]), ("200", &serde_json::json!(["lamp"])));
        let (st, comp) = call(&reg, "POST", "/indexes/products/complete", "", br#"{"q":"la"}"#);
        assert_eq!((st.as_str(), &comp["completions"]), ("200", &serde_json::json!(["lamp"])));
        let (st, id_res) = call(&reg, "GET", "/indexes/products/ids", "q=lamp", b"");
        assert_eq!((st.as_str(), &id_res["ids"]), ("200", &serde_json::json!([1])));
        let (st, id_res) = call(&reg, "POST", "/indexes/products/ids", "", br#"{"q":"lamp"}"#);
        assert_eq!((st.as_str(), &id_res["ids"]), ("200", &serde_json::json!([1])));
        let (st, doc1) = call(&reg, "GET", "/indexes/products/documents/1", "", b"");
        assert_eq!((st.as_str(), doc1["title"].as_str()), ("200", Some("Vintage Lamp")));
        let (st, docs) =
            call(&reg, "POST", "/indexes/products/documents/get", "", br#"{"ids":[1]}"#);
        assert_eq!((st.as_str(), docs["docs"][0]["id"].as_u64()), ("200", Some(1)));

        // Write, patch, delete, persist, flush, compact through alias.
        assert_eq!(
            call(
                &reg,
                "POST",
                "/indexes/products/documents",
                "",
                br#"[{"id":2,"title":"Desk Fan"}]"#
            )
            .0,
            "200"
        );
        assert_eq!(
            call(&reg, "PATCH", "/indexes/products/documents/2", "", br#"{"title":"Quiet Fan"}"#).0,
            "200"
        );
        let (_, doc2) = call(&reg, "GET", "/indexes/products_v1/documents/2", "", b"");
        assert_eq!(doc2["title"], "Quiet Fan");
        assert_eq!(call(&reg, "DELETE", "/indexes/products/documents/2", "", b"").0, "200");
        assert_eq!(call(&reg, "POST", "/indexes/products/persist", "", b"{}").0, "200");
        assert_eq!(call(&reg, "POST", "/indexes/products/flush", "", b"{}").0, "200");
        assert_eq!(call(&reg, "POST", "/indexes/products/compact", "", b"{}").0, "200");

        // Multi-index /search and /complete resolve aliases and preserve requested index name in hits.
        let (st, multi) =
            call(&reg, "POST", "/search", "", br#"{"indexes":["products","blog"],"q":"lamp"}"#);
        assert_eq!(st, "200");
        let hit_indexes: Vec<&str> = multi["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["index"].as_str().unwrap())
            .collect();
        assert!(hit_indexes.contains(&"products") && hit_indexes.contains(&"blog"), "{multi}");
        let (st, multi_comp) =
            call(&reg, "POST", "/complete", "", br#"{"indexes":["products","blog"],"q":"la"}"#);
        assert_eq!(
            (st.as_str(), &multi_comp["completions"]),
            ("200", &serde_json::json!(["lamp"]))
        );
        // Duplicate physical target across alias + physical name in /search is refused.
        let (st, dup) = call(
            &reg,
            "POST",
            "/search",
            "",
            br#"{"indexes":["products","products_v1"],"q":"lamp"}"#,
        );
        assert_eq!((st.as_str(), dup["code"].as_str()), ("400", Some("invalid_query")));

        // Collision and validation checks.
        let (st, v) = call(&reg, "PUT", "/aliases/blog", "", br#"{"index":"products_v1"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("alias_conflict")));
        let (st, v) = call(&reg, "POST", "/indexes/products", "", b"{}");
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("alias_exists")));
        let (st, v) =
            call(&reg, "PUT", "/aliases/missing_alias", "", br#"{"index":"nonexistent"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("404", Some("index_not_found")));
        let (st, v) = call(&reg, "PUT", "/aliases/chained", "", br#"{"index":"products"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("400", Some("chained_alias")));
        let (st, v) = call(&reg, "PUT", "/aliases/bad%20name", "", br#"{"index":"products_v1"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("400", Some("invalid_alias_name")));
        let (st, v) = call(&reg, "PUT", "/aliases/products", "", br#"{"index":"bad name"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("400", Some("invalid_index_name")));
        let (st, v) =
            call(&reg, "PUT", "/aliases/products", "", br#"{"index":"products_v1","extra":1}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("400", Some("invalid_body")));
        let (st, v) = call(&reg, "PUT", "/aliases/products", "", br#"["products_v1"]"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("400", Some("invalid_body")));
        let (st, v) = call(
            &reg,
            "PUT",
            "/aliases/products",
            "",
            br#"{"index":"products_v1","index":"blog"}"#,
        );
        assert_eq!((st.as_str(), v["code"].as_str()), ("400", Some("invalid_body")));
        let (st, v) = call(&reg, "DELETE", "/aliases/missing", "", b"");
        assert_eq!((st.as_str(), v["code"].as_str()), ("404", Some("alias_not_found")));

        // Cannot DELETE /indexes/<alias> or DELETE /indexes/<target> while referenced.
        let (st, v) = call(&reg, "DELETE", "/indexes/products", "", b"");
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("is_alias")));
        assert!(v["error"].as_str().unwrap().contains("DELETE /aliases/products"), "{v}");
        let (st, v) = call(&reg, "DELETE", "/indexes/products_v1", "", b"");
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("index_has_aliases")));
        assert!(v["error"].as_str().unwrap().contains("products"), "{v}");

        // Build v2 and atomically swap alias products -> products_v2.
        assert_eq!(call(&reg, "POST", "/indexes/products_v2", "", b"{}").0, "201");
        assert_eq!(
            call(
                &reg,
                "POST",
                "/indexes/products_v2/documents",
                "",
                br#"[{"id":10,"title":"Solar Lantern","body":"Camp lantern"}]"#,
            )
            .0,
            "200"
        );
        let (st, swapped) =
            call(&reg, "PUT", "/aliases/products", "", br#"{"index":"products_v2"}"#);
        assert_eq!(st, "200");
        assert_eq!(
            swapped,
            serde_json::json!({"ok": true, "alias": "products", "index": "products_v2", "previous": "products_v1"})
        );
        let (st, found) = call(&reg, "POST", "/indexes/products/search", "", br#"{"q":"lantern"}"#);
        assert_eq!((st.as_str(), found["hits"][0]["id"].as_u64()), ("200", Some(10)));
        // Old v1 can now be deleted because nothing points to it.
        assert_eq!(call(&reg, "DELETE", "/indexes/products_v1", "", b"").0, "200");

        // Concurrent readers never see 404 during swap + old index deletion.
        assert_eq!(call(&reg, "POST", "/indexes/products_v3", "", b"{}").0, "201");
        assert_eq!(
            call(
                &reg,
                "POST",
                "/indexes/products_v3/documents",
                "",
                br#"[{"id":30,"title":"Solar Lantern V3","body":"Camp lantern"}]"#,
            )
            .0,
            "200"
        );
        let stop = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (reg, stop) = (Arc::clone(&reg), Arc::clone(&stop));
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let (mut out, plain) = (Vec::new(), (false, ids::Accepted::default()));
                        let (status, _) = dispatch_http(
                            "POST",
                            "/indexes/products/search",
                            "",
                            br#"{"q":"lantern"}"#,
                            plain,
                            &reg,
                            &mut out,
                            &mut None,
                        );
                        assert_eq!(&status[..3], "200", "{}", String::from_utf8_lossy(&out));
                        let v: Value = serde_json::from_slice(&out).unwrap();
                        let id = v["hits"][0]["id"].as_u64().unwrap();
                        assert!(id == 10 || id == 30, "unexpected id {id}");
                    }
                })
            })
            .collect();
        for _ in 0..20 {
            assert_eq!(
                call(&reg, "PUT", "/aliases/products", "", br#"{"index":"products_v3"}"#).0,
                "200"
            );
            assert_eq!(
                call(&reg, "PUT", "/aliases/products", "", br#"{"index":"products_v2"}"#).0,
                "200"
            );
        }
        assert_eq!(
            call(&reg, "PUT", "/aliases/products", "", br#"{"index":"products_v3"}"#).0,
            "200"
        );
        assert_eq!(call(&reg, "DELETE", "/indexes/products_v2", "", b"").0, "200");
        stop.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().unwrap();
        }

        // Reopen Registry from disk: alias survives restart.
        drop(reg);
        assert!(dir.join(ALIASES_FILE).is_file());
        let ro_reg = open_reg(true);
        assert_eq!(
            call(&ro_reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"products": "products_v3"}}))
        );
        let (st, found) =
            call(&ro_reg, "POST", "/indexes/products/search", "", br#"{"q":"lantern"}"#);
        assert_eq!((st.as_str(), found["hits"][0]["id"].as_u64()), ("200", Some(30)));
        assert_eq!(call(&ro_reg, "PUT", "/aliases/products", "", br#"{"index":"blog"}"#).0, "403");
        assert_eq!(call(&ro_reg, "DELETE", "/aliases/products", "", b"").0, "403");
        drop(ro_reg);

        // Delete alias in writable mode, then delete its former target index.
        let reg2 = open_reg(false);
        assert_eq!(call(&reg2, "DELETE", "/aliases/products", "", b"").0, "200");
        assert_eq!(
            call(&reg2, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {}}))
        );
        assert_eq!(call(&reg2, "DELETE", "/indexes/products_v3", "", b"").0, "200");
        drop(reg2);
        let _ = fs::remove_dir_all(&dir);
    }

    fn http_call(
        reg: &IndexRegistry,
        method: &str,
        path: &str,
        query: &str,
        body: &[u8],
    ) -> (String, Value) {
        let (mut out, plain) = (Vec::new(), (false, ids::Accepted::default()));
        let (status, _) = dispatch_http(method, path, query, body, plain, reg, &mut out, &mut None);
        (status[..3].to_owned(), serde_json::from_slice(&out).unwrap())
    }

    #[test]
    fn second_writable_registry_is_rejected_while_read_only_live_works() {
        let dir = std::env::temp_dir().join(format!("talon_alias_single_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = |ro| {
            IndexRegistry::open(dir.clone(), false, ro, Vec::new(), None, SlowLog::new(None, false))
        };
        let writer = open(false).unwrap();
        // A second writable daemon on the same data_dir is refused immediately.
        let Err(err) = open(false) else {
            panic!("expected second writable registry to fail");
        };
        assert_eq!(err.kind(), ErrorKind::WouldBlock, "{err}");

        // Concurrent `--read-only-live` readers open cleanly and observe writes atomically.
        assert_eq!(http_call(&writer, "POST", "/indexes/a", "", b"{}").0, "201");
        assert_eq!(http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"a"}"#).0, "200");
        let reader = open(true).unwrap();
        assert_eq!(
            http_call(&reader, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "a"}}))
        );
        drop((reader, writer));

        // Once the first writer exits, another writable daemon acquires the lock cleanly.
        let writer2 = open(false).unwrap();
        assert_eq!(
            http_call(&writer2, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "a"}}))
        );
        drop(writer2);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The stamp of the companion is of another write than the index. Nothing is damaged, so the answer is a
    /// `503`, and one of a damaged index stays a `500`.
    #[test]
    fn a_private_search_that_meets_a_write_answers_503() {
        let dir = std::env::temp_dir().join(format!("talon_busy_pair_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = |ro| {
            IndexRegistry::open(dir.clone(), false, ro, Vec::new(), None, SlowLog::new(None, false))
                .unwrap()
        };
        let writer = open(false);
        let schema = br#"{"schema":{"fields":{"title":"title","notes":"private"}}}"#;
        let doc = br#"[{"id":1,"title":"Mug","notes":"old"}]"#;
        for (name, writes) in [("a", 1), ("b", 2)] {
            let index = format!("/indexes/{name}");
            assert_eq!(http_call(&writer, "POST", &index, "", schema).0, "201");
            for _ in 0..writes {
                let (status, said) =
                    http_call(&writer, "POST", &format!("{index}/documents"), "", doc);
                assert_eq!(status, "200", "{said}");
            }
        }
        let reader = open(true);
        let ask = || {
            let one = br#"{"q":"old","include_private":true,"include_docs":true}"#;
            let several =
                br#"{"q":"old","include_private":true,"include_docs":true,"indexes":["a"]}"#;
            [("/indexes/a/search", &one[..]), ("/search", &several[..])]
                .map(|(route, body)| http_call(&reader, "POST", route, "", body))
        };
        for (status, said) in ask() {
            assert_eq!((&*status, &said["hits"][0]["doc"]["title"]), ("200", &"Mug".into()));
        }
        let stamp = |name: &str| dir.join(name).join("private").join("primary.sync");
        fs::copy(stamp("b"), stamp("a")).unwrap();
        for (status, said) in ask() {
            assert_eq!((&*status, &said["code"]), ("503", &"index_busy".into()), "{said}");
        }
        drop((reader, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn locked_physical_index_blocks_alias_collision_and_preserves_existing_alias() {
        let dir = std::env::temp_dir().join(format!("talon_alias_locked_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = || {
            IndexRegistry::open(
                dir.clone(),
                false,
                false,
                Vec::new(),
                None,
                SlowLog::new(None, false),
            )
            .unwrap()
        };
        let reg = open();
        assert_eq!(http_call(&reg, "POST", "/indexes/a", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "POST", "/indexes/b", "", b"{}").0, "201");
        assert_eq!(
            http_call(&reg, "POST", "/indexes/a/documents", "", br#"[{"id":1,"title":"mug"}]"#).0,
            "200"
        );
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"a"}"#).0, "200");
        drop(reg);

        // Hold an exclusive native writer lock on `a` while reopening the daemon.
        let held = TalonEngine::open(&dir.join("a")).unwrap();
        let reg = open();
        let (st, v) = http_call(&reg, "PUT", "/aliases/a", "", br#"{"index":"b"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("alias_conflict")));
        let (st, v) = http_call(&reg, "POST", "/indexes/live/search", "", br#"{"q":"mug"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("503", Some("index_unavailable")));
        // Unrelated alias mutation must preserve `live -> a` on disk.
        assert_eq!(http_call(&reg, "PUT", "/aliases/other", "", br#"{"index":"b"}"#).0, "200");
        drop(reg);
        drop(held);

        let reg = open();
        assert_eq!(
            http_call(&reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "a", "other": "b"}}))
        );
        let (st, found) = http_call(&reg, "POST", "/indexes/live/search", "", br#"{"q":"mug"}"#);
        assert_eq!((st.as_str(), found["hits"][0]["id"].as_u64()), ("200", Some(1)));
        drop(reg);

        // If the external owner removes `a` after startup, `reg` clears its stale unavailable entry
        // and allows reusing `a` (as index or alias) without restarting.
        let held = TalonEngine::open(&dir.join("a")).unwrap();
        let reg = open();
        assert_eq!(http_call(&reg, "POST", "/indexes/a", "", b"{}").0, "409");
        drop(held);
        delete_index(&dir.join("a")).unwrap();
        assert_eq!(http_call(&reg, "DELETE", "/aliases/live", "", b"").0, "200");
        assert_eq!(http_call(&reg, "POST", "/indexes/a", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "DELETE", "/indexes/a", "", b"").0, "200");
        assert_eq!(http_call(&reg, "PUT", "/aliases/a", "", br#"{"index":"b"}"#).0, "200");
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_live_observes_new_indexes_alias_swaps_and_deletions_without_restart() {
        let dir = std::env::temp_dir().join(format!("talon_alias_rolive_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = |ro| {
            IndexRegistry::open(dir.clone(), false, ro, Vec::new(), None, SlowLog::new(None, false))
                .unwrap()
        };
        let writer = open(false);
        assert_eq!(http_call(&writer, "POST", "/indexes/v1", "", b"{}").0, "201");
        assert_eq!(
            http_call(
                &writer,
                "POST",
                "/indexes/v1/documents",
                "",
                br#"[{"id":1,"title":"lamp"}]"#
            )
            .0,
            "200"
        );
        assert_eq!(http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#).0, "200");

        let reader = open(true);
        assert_eq!(
            http_call(&reader, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "v1"}}))
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"lamp"}"#).1["hits"][0]
                ["id"],
            1
        );

        // Writer creates v2, repoints live -> v2, and deletes v1 while reader keeps running.
        assert_eq!(http_call(&writer, "POST", "/indexes/v2", "", b"{}").0, "201");
        assert_eq!(
            http_call(
                &writer,
                "POST",
                "/indexes/v2/documents",
                "",
                br#"[{"id":2,"title":"lantern"}]"#,
            )
            .0,
            "200"
        );
        assert_eq!(
            http_call(&reader, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!(["v1", "v2"]))
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/v2/search", "", br#"{"q":"lantern"}"#).1["hits"]
                [0]["id"],
            2
        );

        assert_eq!(http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"v2"}"#).0, "200");
        assert_eq!(
            http_call(&reader, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "v2"}}))
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"lantern"}"#).1["hits"]
                [0]["id"],
            2
        );

        assert_eq!(http_call(&writer, "DELETE", "/indexes/v1", "", b"").0, "200");
        assert_eq!(
            http_call(&reader, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!(["v2"]))
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/v1/search", "", br#"{"q":"lamp"}"#).0,
            "404"
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"lantern"}"#).1["hits"]
                [0]["id"],
            2
        );

        assert_eq!(http_call(&writer, "DELETE", "/aliases/live", "", b"").0, "200");
        assert_eq!(
            http_call(&reader, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {}}))
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"lantern"}"#).0,
            "404"
        );
        drop((reader, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_through_alias_survives_mid_sync_repoint_for_commit_and_abort() {
        let dir = std::env::temp_dir().join(format!("talon_alias_sync_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let reg = IndexRegistry::open(
            dir.clone(),
            false,
            false,
            Vec::new(),
            None,
            SlowLog::new(None, false),
        )
        .unwrap();
        assert_eq!(http_call(&reg, "POST", "/indexes/v1", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "POST", "/indexes/v2", "", b"{}").0, "201");
        assert_eq!(
            http_call(&reg, "POST", "/indexes/v1/documents", "", br#"[{"id":1,"title":"old"}]"#).0,
            "200"
        );
        assert_eq!(
            http_call(&reg, "POST", "/indexes/v2/documents", "", br#"[{"id":20,"title":"v2doc"}]"#)
                .0,
            "200"
        );
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#).0, "200");

        // 1. Begin sync via alias `live` -> returns canonical physical index `v1`.
        let (st, begun) = http_call(&reg, "POST", "/indexes/live/sync", "", b"{}");
        assert_eq!((st.as_str(), begun["index"].as_str()), ("201", Some("v1")));
        let sid = begun["sync_id"].as_str().unwrap().to_owned();
        let batch_path = format!("/indexes/live/sync/{sid}");
        assert_eq!(
            http_call(&reg, "POST", &batch_path, "", br#"[{"id":2,"title":"batch1"}]"#).0,
            "200"
        );

        // Repoint `live -> v2` mid-sync.
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v2"}"#).0, "200");

        // Unrelated physical index cannot hijack v1's sync session — and failed batch, commit, and
        // abort attempts on `v2` must all return 404 without erasing `v1`'s active pin!
        assert_eq!(
            http_call(&reg, "POST", &format!("/indexes/v2/sync/{sid}"), "", br#"[{"id":99}]"#).0,
            "404"
        );
        let (st, err) =
            http_call(&reg, "POST", &format!("/indexes/v2/sync/{sid}/commit"), "", b"{}");
        assert_eq!((st.as_str(), err["code"].as_str()), ("404", Some("sync_not_found")));
        let (st, err) = http_call(&reg, "DELETE", &format!("/indexes/v2/sync/{sid}"), "", b"");
        assert_eq!((st.as_str(), err["code"].as_str()), ("404", Some("sync_not_found")));
        // Pre-body batch announcement, batch 2 upload, and commit via alias path still hit v1!
        let arriving = arriving_batch(&reg, "POST", &batch_path);
        assert!(arriving.is_some());
        let (mut out, plain) = (Vec::new(), (false, ids::Accepted::default()));
        let (st, _) = dispatch_http_with_admitted(
            "POST",
            &batch_path,
            "",
            br#"[{"id":3,"title":"batch2"}]"#,
            plain,
            &reg,
            arriving.as_ref(),
            &mut out,
            &mut None,
        );
        drop(arriving);
        assert_eq!(&st[..3], "200");
        let (st, report) = http_call(
            &reg,
            "POST",
            &format!("{batch_path}/commit"),
            "",
            br#"{"allow_empty":false}"#,
        );
        assert_eq!(
            (st.as_str(), report["written"].as_u64(), report["deleted"].as_u64()),
            ("200", Some(2), Some(1))
        );
        // v1 has docs 2 & 3 (doc 1 deleted); v2 is completely untouched (still only doc 20).
        assert_eq!(http_call(&reg, "GET", "/indexes/v1/stats", "", b"").1["documents"], 2);
        assert_eq!(http_call(&reg, "GET", "/indexes/v2/stats", "", b"").1["documents"], 1);
        assert_eq!(http_call(&reg, "GET", "/indexes/v2/documents/20", "", b"").0, "200");

        // 2. Abort path after mid-sync repoint also targets the originating physical index.
        let (st, begun2) = http_call(&reg, "POST", "/indexes/live/sync", "", b"{}");
        assert_eq!((st.as_str(), begun2["index"].as_str()), ("201", Some("v2")));
        let sid2 = begun2["sync_id"].as_str().unwrap().to_owned();
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#).0, "200");
        assert_eq!(
            http_call(&reg, "DELETE", &format!("/indexes/live/sync/{sid2}"), "", b"").0,
            "200"
        );
        assert_eq!(http_call(&reg, "GET", "/indexes/v2/stats", "", b"").1["documents"], 1);

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_index_waits_for_inflight_write_after_alias_swap() {
        let dir = std::env::temp_dir().join(format!("talon_alias_drain_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let reg = Arc::new(
            IndexRegistry::open(
                dir.clone(),
                false,
                false,
                Vec::new(),
                None,
                SlowLog::new(None, false),
            )
            .unwrap(),
        );
        assert_eq!(http_call(&reg, "POST", "/indexes/v1", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "POST", "/indexes/v2", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#).0, "200");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *reg.before_upsert.lock() = Some(Box::new(move |idx: &str| {
            if idx == "v1" {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
        }));

        let reg_w = Arc::clone(&reg);
        let writer_handle = thread::spawn(move || {
            http_call(
                &reg_w,
                "POST",
                "/indexes/live/documents",
                "",
                br#"[{"id":11,"title":"inflight"}]"#,
            )
        });
        // Wait until the write has resolved `live -> v1` and entered `InFlight`.
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Atomically repoint `live -> v2` and concurrently delete `v1`.
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v2"}"#).0, "200");
        let (del_tx, del_rx) = std::sync::mpsc::channel();
        let reg_d = Arc::clone(&reg);
        let del_handle = thread::spawn(move || {
            let res = http_call(&reg_d, "DELETE", "/indexes/v1", "", b"");
            let _ = del_tx.send(());
            res
        });

        // `DELETE /indexes/v1` must wait while the in-flight write on `v1` is still running.
        assert!(
            del_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "delete finished before in-flight write drained"
        );

        // Release the paused write: both the in-flight write and the delete must succeed cleanly.
        release_tx.send(()).unwrap();
        let (write_st, write_body) = writer_handle.join().unwrap();
        assert_eq!((write_st.as_str(), write_body["count"].as_u64()), ("200", Some(1)));
        let (del_st, _) = del_handle.join().unwrap();
        assert_eq!(del_st, "200");

        // Subsequent writes to `live` land on `v2`.
        *reg.before_upsert.lock() = None;
        assert_eq!(
            http_call(
                &reg,
                "POST",
                "/indexes/live/documents",
                "",
                br#"[{"id":22,"title":"v2new"}]"#
            )
            .0,
            "200"
        );
        assert_eq!(http_call(&reg, "GET", "/indexes/v2/documents/22", "", b"").0, "200");
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn alias_sync_dir_failure_keeps_live_catalog_and_disk_in_sync() {
        let dir = std::env::temp_dir().join(format!("talon_alias_syncdir_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = |ro| {
            IndexRegistry::open(dir.clone(), false, ro, Vec::new(), None, SlowLog::new(None, false))
                .unwrap()
        };
        let reg = open(false);
        assert_eq!(http_call(&reg, "POST", "/indexes/v1", "", b"{}").0, "201");
        assert_eq!(
            http_call(&reg, "POST", "/indexes/v1/documents", "", br#"[{"id":1,"title":"mug"}]"#).0,
            "200"
        );

        // Inject sync_dir failure after rename on PUT.
        reg.fail_alias_sync_dir.store(true, Ordering::Relaxed);
        let (st, v) = http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("500", Some("alias_persist_failed")));
        // Live catalog, search, deletion guard, and a reopened reader all agree `live -> v1`.
        assert_eq!(
            http_call(&reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "v1"}}))
        );
        assert_eq!(
            http_call(&reg, "POST", "/indexes/live/search", "", br#"{"q":"mug"}"#).1["hits"][0]
                ["id"],
            1
        );
        let (st, v) = http_call(&reg, "DELETE", "/indexes/v1", "", b"");
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("index_has_aliases")));
        let ro = open(true);
        assert_eq!(
            http_call(&ro, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "v1"}}))
        );
        drop(ro);

        // Inject sync_dir failure after rename on DELETE.
        let (st, v) = http_call(&reg, "DELETE", "/aliases/live", "", b"");
        assert_eq!((st.as_str(), v["code"].as_str()), ("500", Some("alias_persist_failed")));
        assert_eq!(
            http_call(&reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {}}))
        );
        assert_eq!(http_call(&reg, "POST", "/indexes/live/search", "", br#"{"q":"mug"}"#).0, "404");
        let ro = open(true);
        assert_eq!(
            http_call(&ro, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {}}))
        );
        drop(ro);
        assert_eq!(http_call(&reg, "DELETE", "/indexes/v1", "", b"").0, "200");

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_live_reopens_recreated_index_after_blue_green_swap() {
        let dir =
            std::env::temp_dir().join(format!("talon_alias_blue_green_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = |ro| {
            IndexRegistry::open(dir.clone(), false, ro, Vec::new(), None, SlowLog::new(None, false))
                .unwrap()
        };
        let writer = open(false);
        assert_eq!(http_call(&writer, "POST", "/indexes/blue", "", b"{}").0, "201");
        assert_eq!(http_call(&writer, "POST", "/indexes/green", "", b"{}").0, "201");
        assert_eq!(
            http_call(
                &writer,
                "POST",
                "/indexes/blue/documents",
                "",
                br#"[{"id":1,"title":"oldblue"}]"#,
            )
            .0,
            "200"
        );
        assert_eq!(
            http_call(
                &writer,
                "POST",
                "/indexes/green/documents",
                "",
                br#"[{"id":2,"title":"greendoc"}]"#,
            )
            .0,
            "200"
        );
        assert_eq!(http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"blue"}"#).0, "200");

        let reader = open(true);
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"oldblue"}"#).1["hits"]
                [0]["id"],
            1
        );

        // Reader stays completely idle while writer moves live -> green, deletes & recreates blue,
        // and moves live back to blue.
        assert_eq!(
            http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"green"}"#).0,
            "200"
        );
        assert_eq!(http_call(&writer, "DELETE", "/indexes/blue", "", b"").0, "200");
        assert_eq!(http_call(&writer, "POST", "/indexes/blue", "", b"{}").0, "201");
        assert_eq!(
            http_call(
                &writer,
                "POST",
                "/indexes/blue/documents",
                "",
                br#"[{"id":10,"title":"newblue"}]"#,
            )
            .0,
            "200"
        );
        assert_eq!(http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"blue"}"#).0, "200");

        // Reader must NOT serve deleted oldblue documents and MUST follow new writes on new blue.
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"oldblue"}"#).1
                ["total_hits"],
            0
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"newblue"}"#).1["hits"]
                [0]["id"],
            10
        );
        assert_eq!(
            http_call(
                &writer,
                "POST",
                "/indexes/blue/documents",
                "",
                br#"[{"id":11,"title":"laterblue"}]"#,
            )
            .0,
            "200"
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"laterblue"}"#).1
                ["hits"][0]["id"],
            11
        );
        drop((reader, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_and_cli_helper_refuse_physical_index_colliding_with_persisted_alias() {
        let dir =
            std::env::temp_dir().join(format!("talon_alias_collision_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let reg = IndexRegistry::open(
            dir.clone(),
            false,
            false,
            Vec::new(),
            None,
            SlowLog::new(None, false),
        )
        .unwrap();
        assert_eq!(http_call(&reg, "POST", "/indexes/products_v2", "", b"{}").0, "201");
        assert_eq!(
            http_call(&reg, "PUT", "/aliases/products", "", br#"{"index":"products_v2"}"#).0,
            "200"
        );
        drop(reg);

        // CLI preflight rejects creating physical index `products` without creating its directory.
        let err = check_alias_collision(&dir, "products").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");
        assert!(!dir.join("products").exists());
        assert!(check_alias_collision(&dir, "other").is_ok());

        // Core `claim_new` also refuses creating a fresh index directly at an alias path.
        let err = TalonEngine::create_empty(&dir.join("products"), IndexSchema::default())
            .map(|_| ())
            .expect_err("create_empty must refuse alias path");
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");
        assert!(!dir.join("products").exists());

        // Starting a daemon with a manually placed physical directory named `products` refuses
        // startup rather than letting it shadow the persisted alias.
        let staged = dir.join("_staged_products");
        drop(TalonEngine::create_empty(&staged, IndexSchema::default()).unwrap());
        fs::rename(&staged, dir.join("products")).unwrap();
        let Err(err) = IndexRegistry::open(
            dir.clone(),
            false,
            false,
            Vec::new(),
            None,
            SlowLog::new(None, false),
        ) else {
            panic!("expected startup to refuse alias collision");
        };
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_live_discovers_completed_build_on_list_and_multi_index_routes() {
        let dir = std::env::temp_dir().join(format!("talon_alias_pending_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = |ro| {
            IndexRegistry::open(dir.clone(), false, ro, Vec::new(), None, SlowLog::new(None, false))
                .unwrap()
        };
        let writer = open(false);
        assert_eq!(http_call(&writer, "POST", "/indexes/base", "", b"{}").0, "201");
        assert_eq!(
            http_call(
                &writer,
                "POST",
                "/indexes/base/documents",
                "",
                br#"[{"id":1,"title":"mug"}]"#
            )
            .0,
            "200"
        );
        assert_eq!(http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"base"}"#).0, "200");
        let reader = open(true);

        // Simulate an in-progress build: directory exists without `manifest.json` yet.
        let pending_dir = dir.join("built");
        fs::create_dir(&pending_dir).unwrap();
        *reader.live_stamp.lock() = Some(LiveStamp::read(&dir));
        // Reader polls `GET /indexes` while the directory has no manifest, recording the root stamp.
        assert_eq!(
            http_call(&reader, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!(["base"]))
        );

        // Build finishes inside `built/` (does not change `data_dir` mtime!).
        let eng = TalonEngine::create_empty(&pending_dir, IndexSchema::default()).unwrap();
        eng.upsert(eng.mapper().parse_docs(br#"[{"id":2,"title":"mug"}]"#).unwrap()).unwrap();
        drop(eng);

        // Without any single-index request, `GET /indexes`, `POST /search`, and `POST /msearch`
        // (including aliases!) immediately discover the completed build.
        assert_eq!(
            http_call(&reader, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!(["base", "built"]))
        );
        let (st, multi) =
            http_call(&reader, "POST", "/search", "", br#"{"indexes":["live","built"],"q":"mug"}"#);
        assert_eq!((st.as_str(), multi["total_hits"].as_u64()), ("200", Some(2)));
        let (st, het) = http_call(
            &reader,
            "POST",
            "/msearch",
            "",
            br#"[{"index":"live","q":"mug"},{"index":"built","q":"mug"}]"#,
        );
        assert_eq!(st, "200");
        assert_eq!(het["results"][0]["hits"][0]["id"], 1);
        assert_eq!(het["results"][1]["hits"][0]["id"], 2);

        drop((reader, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_delete_does_not_wait_for_a_batch_that_still_arrives() {
        let dir =
            std::env::temp_dir().join(format!("talon_alias_sync_drain_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let reg = Arc::new(
            IndexRegistry::open(
                dir.clone(),
                false,
                false,
                Vec::new(),
                None,
                SlowLog::new(None, false),
            )
            .unwrap(),
        );
        assert_eq!(http_call(&reg, "POST", "/indexes/v1", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "POST", "/indexes/v2", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#).0, "200");

        let (st, begun) = http_call(&reg, "POST", "/indexes/live/sync", "", b"{}");
        assert_eq!((st.as_str(), begun["index"].as_str()), ("201", Some("v1")));
        let sid = begun["sync_id"].as_str().unwrap().to_owned();
        let batch_path = format!("/indexes/live/sync/{sid}");

        // Announce batch while `live -> v1` (body upload still in progress).
        let admitted = arriving_batch(&reg, "POST", &batch_path).expect("batch should be admitted");
        // Repoint `live -> v2` and start `DELETE /indexes/v1` while its body still arrives.
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v2"}"#).0, "200");
        // Waiting would hold up every other change of an index or alias, for as long as the client likes.
        assert_eq!(http_call(&reg, "DELETE", "/indexes/v1", "", b"").0, "200");

        assert!(admitted.eng.upgrade().is_none());
        assert_eq!(http_call(&reg, "POST", "/indexes/v1", "", b"{}").0, "201");

        // The batch finds its index gone, and leaves the others untouched.
        let (mut out, plain) = (Vec::new(), (false, ids::Accepted::default()));
        let (st, _) = dispatch_http_with_admitted(
            "POST",
            &batch_path,
            "",
            br#"[{"id":7,"title":"arrived"}]"#,
            plain,
            &reg,
            Some(&admitted),
            &mut out,
            &mut None,
        );
        assert_eq!(&st[..3], "404", "{}", String::from_utf8_lossy(&out));
        drop(admitted);
        for name in ["v1", "v2"] {
            let stats = http_call(&reg, "GET", &format!("/indexes/{name}/stats"), "", b"").1;
            assert_eq!(stats["documents"], 0);
        }
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn persisted_alias_survives_unrelated_alias_mutation_while_target_is_set_aside() {
        let dir =
            std::env::temp_dir().join(format!("talon_alias_set_aside_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = || {
            IndexRegistry::open(
                dir.clone(),
                false,
                false,
                Vec::new(),
                None,
                SlowLog::new(None, false),
            )
            .unwrap()
        };
        let reg = open();
        assert_eq!(http_call(&reg, "POST", "/indexes/products", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "POST", "/indexes/other_idx", "", b"{}").0, "201");
        assert_eq!(
            http_call(
                &reg,
                "POST",
                "/indexes/products/documents",
                "",
                br#"[{"id":1,"title":"kettle"}]"#,
            )
            .0,
            "200"
        );
        assert_eq!(
            http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"products"}"#).0,
            "200"
        );
        drop(reg);

        // Simulate an interrupted CLI rebuild/restore that temporarily moved `products` aside.
        fs::rename(dir.join("products"), dir.join(".products.previous")).unwrap();
        // Also stage a standalone set-aside `.previous` directory not referenced by any alias.
        let standalone =
            TalonEngine::create_empty(&dir.join(".standalone.previous"), IndexSchema::default())
                .unwrap();
        drop(standalone);

        let reg = open();
        // `live` still occupies its name (blocks index creation) and searches report target missing.
        assert_eq!(http_call(&reg, "POST", "/indexes/live", "", b"{}").0, "409");
        assert_eq!(
            http_call(&reg, "POST", "/indexes/live/search", "", br#"{"q":"kettle"}"#).0,
            "404"
        );
        // Persisted alias target `products` AND standalone `.standalone.previous` both reject alias
        // creation (exact and case-insensitive) with 409 `alias_conflict`.
        for blocked in ["products", "PRODUCTS", "standalone", "STANDALONE"] {
            let (st, v) = http_call(
                &reg,
                "PUT",
                &format!("/aliases/{blocked}"),
                "",
                br#"{"index":"other_idx"}"#,
            );
            assert_eq!(
                (st.as_str(), v["code"].as_str()),
                ("409", Some("alias_conflict")),
                "blocked={blocked} resp={v}"
            );
        }
        // Unrelated alias PUT/DELETE must preserve `live -> products` in `aliases.json`.
        assert_eq!(
            http_call(&reg, "PUT", "/aliases/other", "", br#"{"index":"other_idx"}"#).0,
            "200"
        );
        assert_eq!(http_call(&reg, "DELETE", "/aliases/other", "", b"").0, "200");
        drop(reg);

        // Even when `.products.previous` is gone completely, `live -> products` still reserves
        // `products` against alias creation so `aliases.json` can never become chained.
        fs::rename(dir.join(".products.previous"), dir.join("backup_products_out")).unwrap();
        let reg = open();
        let (st, v) = http_call(&reg, "PUT", "/aliases/products", "", br#"{"index":"other_idx"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("alias_conflict")));
        let (st, v) = http_call(&reg, "PUT", "/aliases/PRODUCTS", "", br#"{"index":"other_idx"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("alias_conflict")));
        assert_eq!(
            http_call(&reg, "PUT", "/aliases/other", "", br#"{"index":"other_idx"}"#).0,
            "200"
        );
        assert_eq!(http_call(&reg, "DELETE", "/aliases/other", "", b"").0, "200");
        drop(reg);

        // Recover `products` and reopen: `live -> products` must still work!
        fs::rename(dir.join("backup_products_out"), dir.join("products")).unwrap();
        let _ = fs::remove_dir_all(dir.join(".standalone.previous"));
        let reg = open();
        assert_eq!(
            http_call(&reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "products"}}))
        );
        let (st, found) = http_call(&reg, "POST", "/indexes/live/search", "", br#"{"q":"kettle"}"#);
        assert_eq!((st.as_str(), found["hits"][0]["id"].as_u64()), ("200", Some(1)));

        // Explicitly deleting a dangling alias is still allowed.
        drop(reg);
        fs::rename(dir.join("products"), dir.join(".products.previous")).unwrap();
        let reg = open();
        assert_eq!(http_call(&reg, "DELETE", "/aliases/live", "", b"").0, "200");
        assert_eq!(
            http_call(&reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {}}))
        );
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn case_insensitive_alias_and_index_collisions_are_rejected() {
        let dir = std::env::temp_dir().join(format!("talon_alias_case_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = || {
            IndexRegistry::open(
                dir.clone(),
                false,
                false,
                Vec::new(),
                None,
                SlowLog::new(None, false),
            )
        };
        let reg = open().unwrap();
        assert_eq!(http_call(&reg, "POST", "/indexes/v1", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "POST", "/indexes/v2", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#).0, "200");

        // Creating physical `LIVE` while alias `live` exists is rejected with 409.
        let (st, v) = http_call(&reg, "POST", "/indexes/LIVE", "", b"{}");
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("alias_exists")));
        assert!(!dir.join("LIVE").exists());

        // Setting alias `V1` while physical `v1` exists is rejected with 409.
        let (st, v) = http_call(&reg, "PUT", "/aliases/V1", "", br#"{"index":"v2"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("alias_conflict")));

        // Setting differently-cased alias `LIVE` while `live` exists is rejected with 409.
        let (st, v) = http_call(&reg, "PUT", "/aliases/LIVE", "", br#"{"index":"v2"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("alias_conflict")));

        // Creating physical `V1` while physical `v1` exists is rejected with 409.
        let (st, v) = http_call(&reg, "POST", "/indexes/V1", "", b"{}");
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("index_exists")));

        // Chaining onto `LIVE` (case-insensitive alias target) is rejected with 400.
        let (st, v) = http_call(&reg, "PUT", "/aliases/other", "", br#"{"index":"LIVE"}"#);
        assert_eq!((st.as_str(), v["code"].as_str()), ("400", Some("chained_alias")));

        // CLI preflight helper also rejects `LIVE` case-insensitively.
        let err = check_alias_collision(&dir, "LIVE").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");

        // Core `claim_new` refuses creating `LIVE` directly while `live` is in `aliases.json`.
        drop(reg);
        let err = TalonEngine::create_empty(&dir.join("LIVE"), IndexSchema::default())
            .map(|_| ())
            .expect_err("create_empty must refuse case-insensitive alias path");
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");
        assert!(!dir.join("LIVE").exists());

        // Startup refuses a manually placed physical directory `LIVE` colliding with persisted `live`.
        let staged = dir.join("_staged_live");
        drop(TalonEngine::create_empty(&staged, IndexSchema::default()).unwrap());
        fs::rename(&staged, dir.join("LIVE")).unwrap();
        let Err(err) = open() else {
            panic!("expected startup to reject case-insensitive alias/index collision");
        };
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_live_converges_after_startup_swap_race_and_one_time_reload_failure() {
        struct ClearAliasLoadHook;
        impl Drop for ClearAliasLoadHook {
            fn drop(&mut self) {
                ON_ALIAS_LOAD.with(|cell| *cell.borrow_mut() = None);
            }
        }

        let dir = std::env::temp_dir().join(format!("talon_alias_race_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = |ro| {
            IndexRegistry::open(dir.clone(), false, ro, Vec::new(), None, SlowLog::new(None, false))
                .unwrap()
        };
        let writer = Arc::new(open(false));
        assert_eq!(http_call(&writer, "POST", "/indexes/v1", "", b"{}").0, "201");
        assert_eq!(http_call(&writer, "POST", "/indexes/v2", "", b"{}").0, "201");
        assert_eq!(
            http_call(&writer, "POST", "/indexes/v1/documents", "", br#"[{"id":1,"title":"cup"}]"#)
                .0,
            "200"
        );
        assert_eq!(
            http_call(&writer, "POST", "/indexes/v2/documents", "", br#"[{"id":2,"title":"cup"}]"#)
                .0,
            "200"
        );
        assert_eq!(http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#).0, "200");

        // 1. Startup swap race: writer repoints `live -> v2` right after `reader` reads `v1`
        // during `IndexRegistry::open`. No further writer mutations occur afterward.
        let _clear = ClearAliasLoadHook;
        let writer_for_hook = Arc::clone(&writer);
        let mut swapped = false;
        ON_ALIAS_LOAD.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |phase| {
                if phase == AliasLoadPhase::AfterRead && !swapped {
                    swapped = true;
                    assert_eq!(
                        http_call(
                            &writer_for_hook,
                            "PUT",
                            "/aliases/live",
                            "",
                            br#"{"index":"v2"}"#
                        )
                        .0,
                        "200"
                    );
                }
                Ok(())
            }));
        });
        let reader = open(true);
        ON_ALIAS_LOAD.with(|cell| *cell.borrow_mut() = None);
        // The very first request to `reader` must observe `live -> v2` without another mutation.
        assert_eq!(
            http_call(&reader, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "v2"}}))
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"cup"}"#).1["hits"][0]
                ["id"],
            2
        );

        // 2. One-time reload failure: writer repoints `live -> v1`, first refresh fails to load
        // `aliases.json`, and the next request must retry and converge with no further mutation.
        assert_eq!(http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#).0, "200");
        let mut failed_once = false;
        ON_ALIAS_LOAD.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |phase| {
                if phase == AliasLoadPhase::AfterRead && !failed_once {
                    failed_once = true;
                    return Err(std::io::Error::other("injected one-time alias reload failure"));
                }
                Ok(())
            }));
        });
        // First request hits the one-time reload error and keeps previous catalog (`v2`) for this
        // reply without marking the new stamp observed.
        assert_eq!(
            http_call(&reader, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "v2"}}))
        );
        // Next request retries immediately and converges to `v1` without any new writer mutation.
        assert_eq!(
            http_call(&reader, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "v1"}}))
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"cup"}"#).1["hits"][0]
                ["id"],
            1
        );

        drop((reader, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_live_never_publishes_mixed_catalog_across_cutover() {
        struct ClearAliasLoadHook;
        impl Drop for ClearAliasLoadHook {
            fn drop(&mut self) {
                ON_ALIAS_LOAD.with(|cell| *cell.borrow_mut() = None);
            }
        }

        let dir = std::env::temp_dir().join(format!("talon_alias_cutover_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = |ro| {
            IndexRegistry::open(dir.clone(), false, ro, Vec::new(), None, SlowLog::new(None, false))
                .unwrap()
        };
        let writer = Arc::new(open(false));
        assert_eq!(http_call(&writer, "POST", "/indexes/v1", "", b"{}").0, "201");
        assert_eq!(http_call(&writer, "POST", "/indexes/other", "", b"{}").0, "201");
        assert_eq!(
            http_call(&writer, "POST", "/indexes/v1/documents", "", br#"[{"id":1,"title":"cup"}]"#)
                .0,
            "200"
        );
        assert_eq!(http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#).0, "200");

        let reader = open(true);
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"cup"}"#).1["hits"][0]
                ["id"],
            1
        );

        let _clear = ClearAliasLoadHook;

        // 1. Cutover between directory enumeration and alias load on attempt 1: retry succeeds on
        // attempt 2 and serves complete `v2` without ever publishing a mixed catalog (404).
        assert_eq!(
            http_call(&writer, "PUT", "/aliases/trigger", "", br#"{"index":"other"}"#).0,
            "200"
        );
        let w1 = Arc::clone(&writer);
        let mut did_cutover = false;
        ON_ALIAS_LOAD.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |phase| {
                if phase == AliasLoadPhase::BeforeRead && !did_cutover {
                    did_cutover = true;
                    assert_eq!(http_call(&w1, "POST", "/indexes/v2", "", b"{}").0, "201");
                    assert_eq!(
                        http_call(
                            &w1,
                            "POST",
                            "/indexes/v2/documents",
                            "",
                            br#"[{"id":2,"title":"cup"}]"#,
                        )
                        .0,
                        "200"
                    );
                    assert_eq!(
                        http_call(&w1, "PUT", "/aliases/live", "", br#"{"index":"v2"}"#).0,
                        "200"
                    );
                }
                Ok(())
            }));
        });
        let (st, res) = http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"cup"}"#);
        assert_eq!((st.as_str(), res["hits"][0]["id"].as_u64()), ("200", Some(2)));
        ON_ALIAS_LOAD.with(|cell| *cell.borrow_mut() = None);

        // 2. Repeated mid-refresh cutovers exhaust all 3 retries: triggering search serves the
        // previous coherent generation (`v2`, doc 2 — never 404), and the very next search
        // converges to `v3` (doc 3) with no further writer mutation.
        assert_eq!(http_call(&writer, "DELETE", "/aliases/trigger", "", b"").0, "200");
        let w2 = Arc::clone(&writer);
        let mut attempts = 0usize;
        ON_ALIAS_LOAD.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |phase| {
                if phase == AliasLoadPhase::BeforeRead && attempts < 3 {
                    attempts += 1;
                    if attempts == 1 {
                        assert_eq!(http_call(&w2, "POST", "/indexes/v3", "", b"{}").0, "201");
                        assert_eq!(
                            http_call(
                                &w2,
                                "POST",
                                "/indexes/v3/documents",
                                "",
                                br#"[{"id":3,"title":"cup"}]"#,
                            )
                            .0,
                            "200"
                        );
                        assert_eq!(
                            http_call(&w2, "PUT", "/aliases/live", "", br#"{"index":"v3"}"#).0,
                            "200"
                        );
                    } else if attempts == 2 {
                        assert_eq!(
                            http_call(&w2, "PUT", "/aliases/churn", "", br#"{"index":"other"}"#).0,
                            "200"
                        );
                    } else {
                        assert_eq!(http_call(&w2, "DELETE", "/aliases/churn", "", b"").0, "200");
                    }
                }
                Ok(())
            }));
        });
        let (st, res) = http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"cup"}"#);
        assert_eq!((st.as_str(), res["hits"][0]["id"].as_u64()), ("200", Some(2)));
        let (st, res) = http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"cup"}"#);
        assert_eq!((st.as_str(), res["hits"][0]["id"].as_u64()), ("200", Some(3)));

        drop((reader, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_sync_uses_opaque_random_token_and_rejects_raw_core_sync_id() {
        let dir = std::env::temp_dir().join(format!("talon_sync_token_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let reg = IndexRegistry::open(
            dir.clone(),
            false,
            false,
            Vec::new(),
            None,
            SlowLog::new(None, false),
        )
        .unwrap();
        assert_eq!(http_call(&reg, "POST", "/indexes/v1", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "POST", "/indexes/v2", "", b"{}").0, "201");
        assert_eq!(
            http_call(&reg, "POST", "/indexes/v1/documents", "", br#"[{"id":1,"title":"old"}]"#).0,
            "200"
        );
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#).0, "200");

        let (st, begun) = http_call(&reg, "POST", "/indexes/live/sync", "", b"{}");
        assert_eq!(st, "201");
        let token = begun["sync_id"].as_str().unwrap().to_owned();
        assert_eq!(token.len(), 32, "expected 128-bit hex token: {token}");
        assert!(token.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "{token}");
        let core_id = reg.syncs.lock().get(&token).unwrap().core_sync_id.clone();
        assert_ne!(token, core_id);

        // Swap alias `live -> v2` mid-sync.
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v2"}"#).0, "200");

        // Presenting the raw core sync ID on either `live` or `v1` must be rejected with 404
        // without touching `v1` or `v2` or dropping the real HTTP session.
        for path in [format!("/indexes/live/sync/{core_id}"), format!("/indexes/v1/sync/{core_id}")]
        {
            assert_eq!(
                http_call(&reg, "POST", &path, "", br#"[{"id":99,"title":"forged"}]"#).0,
                "404"
            );
            assert_eq!(
                http_call(&reg, "POST", &format!("{path}/commit"), "", br#"{"allow_empty":true}"#)
                    .0,
                "404"
            );
            assert_eq!(http_call(&reg, "DELETE", &path, "", b"").0, "404");
        }

        // Another session's token on `v2` cannot be used against `v1` or `live`'s old `v1` session.
        let (st, begun_v2) = http_call(&reg, "POST", "/indexes/v2/sync", "", b"{}");
        assert_eq!(st, "201");
        let token_v2 = begun_v2["sync_id"].as_str().unwrap().to_owned();
        assert_ne!(token, token_v2);
        assert_eq!(
            http_call(
                &reg,
                "POST",
                &format!("/indexes/v1/sync/{token_v2}"),
                "",
                br#"[{"id":88,"title":"wrong"}]"#,
            )
            .0,
            "404"
        );
        assert_eq!(
            http_call(&reg, "DELETE", &format!("/indexes/v2/sync/{token_v2}"), "", b"").0,
            "200"
        );

        // Legitimate client using its opaque random token on `/indexes/live/sync/<token>` finishes
        // cleanly on `v1` while leaving `v2` untouched.
        assert_eq!(
            http_call(
                &reg,
                "POST",
                &format!("/indexes/live/sync/{token}"),
                "",
                br#"[{"id":2,"title":"legit"}]"#,
            )
            .0,
            "200"
        );
        let (st, rep) = http_call(
            &reg,
            "POST",
            &format!("/indexes/live/sync/{token}/commit"),
            "",
            br#"{"allow_empty":false}"#,
        );
        assert_eq!(
            (st.as_str(), rep["written"].as_u64(), rep["deleted"].as_u64()),
            ("200", Some(1), Some(1))
        );
        assert_eq!(http_call(&reg, "GET", "/indexes/v1/stats", "", b"").1["documents"], 1);
        assert_eq!(http_call(&reg, "GET", "/indexes/v2/stats", "", b"").1["documents"], 0);

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn configured_index_names_stay_reserved_against_aliases_even_after_delete() {
        let dir =
            std::env::temp_dir().join(format!("talon_alias_configured_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut reg = IndexRegistry::open(
            dir.clone(),
            false,
            false,
            Vec::new(),
            None,
            SlowLog::new(None, false),
        )
        .unwrap();
        reg.configured_names = vec!["products".to_owned()];

        assert_eq!(http_call(&reg, "POST", "/indexes/products", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "POST", "/indexes/products_v2", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "DELETE", "/indexes/products", "", b"").0, "200");

        for alias in ["products", "PRODUCTS"] {
            let (st, v) = http_call(
                &reg,
                "PUT",
                &format!("/aliases/{alias}"),
                "",
                br#"{"index":"products_v2"}"#,
            );
            assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("alias_conflict")));
        }
        assert_eq!(
            http_call(&reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {}}))
        );
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn core_claim_new_refuses_alias_and_live_reader_never_serves_colliding_dir_under_alias() {
        let dir =
            std::env::temp_dir().join(format!("talon_alias_live_guard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = |ro| {
            IndexRegistry::open(dir.clone(), false, ro, Vec::new(), None, SlowLog::new(None, false))
                .unwrap()
        };
        let writer = open(false);
        assert_eq!(http_call(&writer, "POST", "/indexes/products_v2", "", b"{}").0, "201");
        assert_eq!(
            http_call(
                &writer,
                "POST",
                "/indexes/products_v2/documents",
                "",
                br#"[{"id":42,"title":"lantern"}]"#,
            )
            .0,
            "200"
        );
        assert_eq!(
            http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"products_v2"}"#).0,
            "200"
        );

        let reader = open(true);
        assert_eq!(
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"lantern"}"#).1["hits"]
                [0]["id"],
            42
        );

        // Core `TalonEngine::create_empty` refuses creating a physical index at `live` or `LIVE`.
        for blocked in ["live", "LIVE"] {
            let err = TalonEngine::create_empty(&dir.join(blocked), IndexSchema::default())
                .map(|_| ())
                .expect_err("claim_new must refuse alias collision");
            assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{blocked}: {err}");
            assert!(!dir.join(blocked).exists());
        }

        // Even if an external actor manually moves a colliding `live/` directory into `data_dir`,
        // a running `--read-only-live` reader must NEVER serve it under `live` or list it!
        let staged = dir.join("_intruder_stage");
        let eng = TalonEngine::create_empty(&staged, IndexSchema::default()).unwrap();
        eng.upsert(eng.mapper().parse_docs(br#"[{"id":999,"title":"lantern intruder"}]"#).unwrap())
            .unwrap();
        drop(eng);
        fs::rename(&staged, dir.join("live")).unwrap();

        assert_eq!(
            http_call(&reader, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "products_v2"}}))
        );
        assert_eq!(
            http_call(&reader, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!(["products_v2"]))
        );
        let (st, res) =
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"lantern"}"#);
        assert_eq!((st.as_str(), res["hits"][0]["id"].as_u64()), ("200", Some(42)));
        let (st, res) =
            http_call(&reader, "POST", "/indexes/live/search", "", br#"{"q":"intruder"}"#);
        assert_eq!((st.as_str(), res["total_hits"].as_u64()), ("200", Some(0)));

        drop((reader, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn alias_creation_is_rejected_while_native_build_holds_writer_lock() {
        let dir =
            std::env::temp_dir().join(format!("talon_alias_writer_lock_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = || {
            IndexRegistry::open(
                dir.clone(),
                false,
                false,
                Vec::new(),
                None,
                SlowLog::new(None, false),
            )
            .unwrap()
        };
        let reg = open();
        assert_eq!(http_call(&reg, "POST", "/indexes/v1", "", b"{}").0, "201");

        // Simulate a native build that called `claim_new` and holds `writer.lock` before
        // publishing `manifest.json`.
        let building_dir = dir.join("building");
        fs::create_dir_all(&building_dir).unwrap();
        let lock_file = open_or_create(&building_dir.join("writer.lock")).unwrap();
        lock_file.try_lock().unwrap();
        assert!(!building_dir.join("manifest.json").exists());

        for alias in ["building", "BUILDING"] {
            let (st, v) =
                http_call(&reg, "PUT", &format!("/aliases/{alias}"), "", br#"{"index":"v1"}"#);
            assert_eq!(
                (st.as_str(), v["code"].as_str()),
                ("409", Some("alias_conflict")),
                "alias={alias} resp={v}"
            );
        }

        // Release the simulated claim lock, finish creating the physical index, and verify the
        // data directory reopens cleanly with both physical indexes and no conflicting alias.
        drop(lock_file);
        drop(TalonEngine::create_empty(&building_dir, IndexSchema::default()).unwrap());
        drop(reg);

        let reopened = open();
        assert_eq!(
            http_call(&reopened, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!(["building", "v1"]))
        );
        assert_eq!(
            http_call(&reopened, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {}}))
        );
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retiring_engine_rejects_late_entry_and_re_resolves_alias_upsert() {
        let dir = std::env::temp_dir().join(format!("talon_alias_retire_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let reg = Arc::new(
            IndexRegistry::open(
                dir.clone(),
                false,
                false,
                Vec::new(),
                None,
                SlowLog::new(None, false),
            )
            .unwrap(),
        );
        assert_eq!(http_call(&reg, "POST", "/indexes/v1", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "POST", "/indexes/v2", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v1"}"#).0, "200");

        let old_v1 = reg.get("v1").unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut paused_once = false;
        *reg.before_enter.lock() = Some(Box::new(move |target: &str| {
            if target == "v1" && !paused_once {
                paused_once = true;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
        }));

        let reg_w = Arc::clone(&reg);
        let handle = thread::spawn(move || {
            http_call(
                &reg_w,
                "POST",
                "/indexes/live/documents",
                "",
                br#"[{"id":77,"title":"boundary"}]"#,
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // While the upsert holds `v1` from the old catalog BEFORE `InFlight::try_enter`, swap
        // `live -> v2` and delete `v1` completely (retiring `old_v1`).
        assert_eq!(http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"v2"}"#).0, "200");
        assert_eq!(http_call(&reg, "DELETE", "/indexes/v1", "", b"").0, "200");
        assert!(InFlight::try_enter(old_v1).is_none());

        // Release the paused upsert: `try_enter` sees `old_v1` retiring, re-resolves `live -> v2`,
        // and lands doc 77 cleanly on `v2`!
        release_tx.send(()).unwrap();
        let (st, body) = handle.join().unwrap();
        assert_eq!((st.as_str(), body["count"].as_u64()), ("200", Some(1)));
        assert_eq!(http_call(&reg, "GET", "/indexes/v2/documents/77", "", b"").0, "200");

        *reg.before_enter.lock() = None;
        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn overlapping_sync_starts_keep_winning_token_bound_to_active_core_session() {
        let dir = std::env::temp_dir().join(format!("talon_sync_overlap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let reg = Arc::new(
            IndexRegistry::open(
                dir.clone(),
                false,
                false,
                Vec::new(),
                None,
                SlowLog::new(None, false),
            )
            .unwrap(),
        );
        assert_eq!(http_call(&reg, "POST", "/indexes/v1", "", b"{}").0, "201");

        for round in 0..8 {
            let barrier = Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let (reg, barrier) = (Arc::clone(&reg), Arc::clone(&barrier));
                    thread::spawn(move || {
                        barrier.wait();
                        let (st, body) = http_call(&reg, "POST", "/indexes/v1/sync", "", b"{}");
                        assert_eq!(st, "201", "round={round} body={body}");
                        body["sync_id"].as_str().unwrap().to_owned()
                    })
                })
                .collect();
            let tokens: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let active_tokens: Vec<String> = reg.syncs.lock().keys().cloned().collect();
            assert_eq!(active_tokens.len(), 1, "round={round}: {active_tokens:?}");
            let winner = &active_tokens[0];
            assert!(tokens.contains(winner), "round={round}: winner {winner} not returned");

            // The winning token must work end-to-end (batch + commit) against the core session.
            let batch_path = format!("/indexes/v1/sync/{winner}");
            let doc = format!(r#"[{{"id":{},"title":"round"}}]"#, round + 1);
            assert_eq!(
                http_call(&reg, "POST", &batch_path, "", doc.as_bytes()).0,
                "200",
                "round={round}"
            );
            let (st, rep) = http_call(
                &reg,
                "POST",
                &format!("{batch_path}/commit"),
                "",
                br#"{"allow_empty":false}"#,
            );
            assert_eq!((st.as_str(), rep["written"].as_u64()), ("200", Some(1)));
        }

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_live_discovers_index_when_state_shm_appears_after_manifest() {
        fn copy_dir_without_shm(src: &Path, dst: &Path) {
            fs::create_dir_all(dst).unwrap();
            for entry in fs::read_dir(src).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name();
                if name == "state.shm" {
                    continue;
                }
                let src_path = entry.path();
                let dst_path = dst.join(&name);
                if src_path.is_dir() {
                    copy_dir_without_shm(&src_path, &dst_path);
                } else {
                    fs::copy(&src_path, &dst_path).unwrap();
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("talon_ro_delayed_shm_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Build a valid index in a sibling staging directory outside `data_dir`, then copy all
        // files EXCEPT `state.shm` into `data_dir/delayed`, simulating a build right before
        // `state.shm` appears.
        let stage =
            std::env::temp_dir().join(format!("talon_ro_delayed_stage_{}", std::process::id()));
        let _ = fs::remove_dir_all(&stage);
        let eng = TalonEngine::create_empty(&stage, IndexSchema::default()).unwrap();
        eng.upsert(eng.mapper().parse_docs(br#"[{"id":5,"title":"beacon"}]"#).unwrap()).unwrap();
        drop(eng);

        let delayed = dir.join("delayed");
        copy_dir_without_shm(&stage, &delayed);

        // Start `--read-only-live` while `delayed/manifest.json` exists without `state.shm`.
        let reader = IndexRegistry::open(
            dir.clone(),
            false,
            true,
            Vec::new(),
            None,
            SlowLog::new(None, false),
        )
        .unwrap();
        assert_eq!(
            http_call(&reader, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!([]))
        );
        assert_eq!(
            http_call(&reader, "GET", "/health", "", b"").1["indexes"],
            serde_json::json!([])
        );

        // Now place `state.shm` inside `delayed/` WITHOUT modifying `data_dir` itself or sending
        // any targeted `/indexes/delayed/...` request.
        fs::copy(stage.join("state.shm"), delayed.join("state.shm")).unwrap();

        // The next `GET /indexes` and `GET /health` immediately discover `delayed`!
        assert_eq!(
            http_call(&reader, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!(["delayed"]))
        );
        assert_eq!(
            http_call(&reader, "GET", "/health", "", b"").1["indexes"],
            serde_json::json!(["delayed"])
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/delayed/search", "", br#"{"q":"beacon"}"#).1
                ["hits"][0]["id"],
            5
        );

        drop(reader);
        let _ = fs::remove_dir_all(&stage);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_index_rejects_case_variants_of_reserved_targets_and_configured_names() {
        let dir =
            std::env::temp_dir().join(format!("talon_alias_case_target_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = || {
            IndexRegistry::open(
                dir.clone(),
                false,
                false,
                Vec::new(),
                None,
                SlowLog::new(None, false),
            )
            .unwrap()
        };
        let mut reg = open();
        reg.configured_names = vec!["catalog".to_owned()];

        // 1. Absent persisted alias target: `live -> products` persisted while `products` is gone.
        assert_eq!(http_call(&reg, "POST", "/indexes/products", "", b"{}").0, "201");
        assert_eq!(
            http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"products"}"#).0,
            "200"
        );
        drop(reg);
        fs::remove_dir_all(dir.join("products")).unwrap();

        let mut reg = open();
        reg.configured_names = vec!["catalog".to_owned()];
        // Core `claim_new` also rejects case-variant `PRODUCTS` while allowing exact `products`.
        let err = TalonEngine::create_empty(&dir.join("PRODUCTS"), IndexSchema::default())
            .map(|_| ())
            .expect_err("claim_new must reject case-variant alias target");
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{err}");
        assert!(!dir.join("PRODUCTS").exists());

        let (st, v) = http_call(&reg, "POST", "/indexes/PRODUCTS", "", b"{}");
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("index_exists")));
        assert!(!dir.join("PRODUCTS").exists());
        // Exact spelling `products` is allowed and immediately restores `live -> products`.
        assert_eq!(http_call(&reg, "POST", "/indexes/products", "", b"{}").0, "201");
        assert_eq!(
            http_call(
                &reg,
                "POST",
                "/indexes/live/documents",
                "",
                br#"[{"id":1,"title":"restored"}]"#,
            )
            .0,
            "200"
        );
        assert_eq!(
            http_call(&reg, "POST", "/indexes/live/search", "", br#"{"q":"restored"}"#).1["hits"]
                [0]["id"],
            1
        );

        // 2. Deleted configured physical index: `catalog` configured & deleted; `CATALOG` is
        // rejected with 409, while exact spelling `catalog` is allowed.
        assert_eq!(http_call(&reg, "POST", "/indexes/catalog", "", b"{}").0, "201");
        assert_eq!(http_call(&reg, "DELETE", "/indexes/catalog", "", b"").0, "200");
        let (st, v) = http_call(&reg, "POST", "/indexes/CATALOG", "", b"{}");
        assert_eq!((st.as_str(), v["code"].as_str()), ("409", Some("index_exists")));
        assert!(!dir.join("CATALOG").exists());
        assert_eq!(http_call(&reg, "POST", "/indexes/catalog", "", b"{}").0, "201");

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_live_discovers_outdated_index_after_in_place_upgrade() {
        let dir =
            std::env::temp_dir().join(format!("talon_ro_outdated_live_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let reader = IndexRegistry::open(
            dir.clone(),
            false,
            true,
            Vec::new(),
            None,
            SlowLog::new(None, false),
        )
        .unwrap();
        assert_eq!(
            http_call(&reader, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!([]))
        );

        // Place a genuinely outdated index (`word_rules: 2` in its segment meta) in `data_dir`
        // AFTER `reader` started.
        let legacy = dir.join("legacy");
        let eng = TalonEngine::create_empty(&legacy, IndexSchema::default()).unwrap();
        eng.upsert(eng.mapper().parse_docs(br#"[{"id":9,"title":"upgraded"}]"#).unwrap()).unwrap();
        eng.compact(1).unwrap();
        drop(eng);
        for entry in fs::read_dir(&legacy).unwrap() {
            let seg = entry.unwrap().path();
            let meta = seg.join("meta.json");
            if meta.is_file() {
                let text = fs::read_to_string(&meta).unwrap();
                let mut val: Value = serde_json::from_str(&text).unwrap();
                if let Some(obj) = val.as_object_mut() {
                    if obj.contains_key("word_rules") {
                        obj.insert("word_rules".to_owned(), serde_json::json!(2));
                        obj.remove("has_sums");
                        fs::write(&meta, serde_json::to_vec_pretty(&val).unwrap()).unwrap();
                        let _ = fs::remove_file(seg.join("sums.bin"));
                    }
                }
            }
        }
        assert!(TalonEngine::is_outdated(&legacy).unwrap());
        // Model a filesystem whose parent directory stamp did not change on creation.
        *reader.live_stamp.lock() = Some(LiveStamp::read(&dir));
        assert_eq!(
            http_call(&reader, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!([]))
        );
        assert_eq!(
            http_call(&reader, "GET", "/health", "", b"").1["outdated"],
            serde_json::json!(["legacy"])
        );

        // Upgrade `legacy/` in place via `open_upgraded` WITHOUT modifying `data_dir` itself.
        let (upgraded, _) = TalonEngine::open_upgraded(&legacy, |_| {}).unwrap();
        drop(upgraded);

        // Untargeted `GET /indexes` and `GET /health` immediately discover the upgraded index!
        assert_eq!(
            http_call(&reader, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!(["legacy"]))
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/legacy/search", "", br#"{"q":"upgraded"}"#).1
                ["hits"][0]["id"],
            9
        );

        drop(reader);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_live_startup_retries_across_physical_to_alias_cutover() {
        struct ClearAliasLoadHook;
        impl Drop for ClearAliasLoadHook {
            fn drop(&mut self) {
                ON_ALIAS_LOAD.with(|cell| *cell.borrow_mut() = None);
            }
        }

        let dir =
            std::env::temp_dir().join(format!("talon_ro_startup_cutover_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let open = |ro| {
            IndexRegistry::open(dir.clone(), false, ro, Vec::new(), None, SlowLog::new(None, false))
        };
        let writer = Arc::new(open(false).unwrap());
        assert_eq!(http_call(&writer, "POST", "/indexes/products", "", b"{}").0, "201");
        assert_eq!(http_call(&writer, "POST", "/indexes/products_v2", "", b"{}").0, "201");
        assert_eq!(
            http_call(
                &writer,
                "POST",
                "/indexes/products/documents",
                "",
                br#"[{"id":1,"title":"lamp"}]"#,
            )
            .0,
            "200"
        );
        assert_eq!(
            http_call(
                &writer,
                "POST",
                "/indexes/products_v2/documents",
                "",
                br#"[{"id":2,"title":"lamp"}]"#,
            )
            .0,
            "200"
        );

        // During `--read-only-live` startup, after physical `products/` has been scanned into
        // `map`, complete a valid cutover: delete physical `products` and publish alias
        // `products -> products_v2`. Startup must rescan cleanly instead of aborting!
        let _clear = ClearAliasLoadHook;
        let w = Arc::clone(&writer);
        let mut did_cutover = false;
        ON_ALIAS_LOAD.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |phase| {
                if phase == AliasLoadPhase::BeforeRead && !did_cutover {
                    did_cutover = true;
                    assert_eq!(http_call(&w, "DELETE", "/indexes/products", "", b"").0, "200");
                    assert_eq!(
                        http_call(
                            &w,
                            "PUT",
                            "/aliases/products",
                            "",
                            br#"{"index":"products_v2"}"#
                        )
                        .0,
                        "200"
                    );
                }
                Ok(())
            }));
        });
        let reader = open(true).expect("startup must retry across valid physical-to-alias cutover");
        ON_ALIAS_LOAD.with(|cell| *cell.borrow_mut() = None);

        assert_eq!(
            http_call(&reader, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"products": "products_v2"}}))
        );
        assert_eq!(
            http_call(&reader, "POST", "/indexes/products/search", "", br#"{"q":"lamp"}"#).1
                ["hits"][0]["id"],
            2
        );

        drop((reader, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_alias_opens_post_startup_imported_index_and_preserves_alias_on_open_failure() {
        let dir = std::env::temp_dir().join(format!("talon_alias_import_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let writer = IndexRegistry::open(
            dir.clone(),
            false,
            false,
            Vec::new(),
            None,
            SlowLog::new(None, false),
        )
        .unwrap();
        assert_eq!(http_call(&writer, "POST", "/indexes/products_v1", "", b"{}").0, "201");
        assert_eq!(
            http_call(
                &writer,
                "POST",
                "/indexes/products_v1/documents",
                "",
                br#"[{"id":1,"title":"old lamp"}]"#,
            )
            .0,
            "200"
        );
        assert_eq!(
            http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"products_v1"}"#).0,
            "200"
        );

        // 1. External CLI import creates `products_v2` in `data_dir` after writer startup, still
        // holding its writer lock -> `PUT /aliases/live` must fail and preserve `live -> products_v1`.
        let imported =
            TalonEngine::create_empty(&dir.join("products_v2"), IndexSchema::default()).unwrap();
        imported
            .upsert(imported.mapper().parse_docs(br#"[{"id":2,"title":"solar lantern"}]"#).unwrap())
            .unwrap();
        let (st, err) =
            http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"products_v2"}"#);
        assert_eq!((st.as_str(), err["code"].as_str()), ("503", Some("index_unavailable")));
        assert_eq!(
            http_call(&writer, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "products_v1"}}))
        );
        assert_eq!(
            http_call(&writer, "POST", "/indexes/live/search", "", br#"{"q":"lamp"}"#).1["hits"][0]
                ["id"],
            1
        );

        // 2. A damaged post-startup directory also fails without altering `live -> products_v1`.
        let broken = dir.join("broken_v2");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("manifest.json"), b"{not valid json").unwrap();
        let (st, err) = http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"broken_v2"}"#);
        assert_eq!((st.as_str(), err["code"].as_str()), ("500", Some(INDEX_DAMAGED)));
        assert_eq!(
            http_call(&writer, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "products_v1"}}))
        );

        // 3. Once the CLI import closes `products_v2`, `PUT /aliases/live -> products_v2` opens
        // it and atomically swaps `live` without restarting the writer!
        drop(imported);
        let (st, swapped) =
            http_call(&writer, "PUT", "/aliases/live", "", br#"{"index":"products_v2"}"#);
        assert_eq!(st, "200", "{swapped}");
        assert_eq!(
            swapped,
            serde_json::json!({
                "ok": true,
                "alias": "live",
                "index": "products_v2",
                "previous": "products_v1",
            })
        );
        assert_eq!(
            http_call(&writer, "GET", "/indexes", "", b""),
            ("200".into(), serde_json::json!(["products_v1", "products_v2"]))
        );
        assert_eq!(
            http_call(&writer, "POST", "/indexes/live/search", "", br#"{"q":"lantern"}"#).1["hits"]
                [0]["id"],
            2
        );

        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_alias_rejects_target_with_differently_cased_physical_or_configured_index() {
        let dir =
            std::env::temp_dir().join(format!("talon_alias_target_case_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Pre-populate both `products` and `PRODUCTS` on disk (only distinct on case-sensitive
        // filesystems; skip the dual-directory assertion if the host filesystem folds case).
        drop(TalonEngine::create_empty(&dir.join("products"), IndexSchema::default()).unwrap());
        drop(TalonEngine::create_empty(&dir.join("other_v1"), IndexSchema::default()).unwrap());
        let has_dual_case_fs =
            TalonEngine::create_empty(&dir.join("PRODUCTS"), IndexSchema::default())
                .map(drop)
                .is_ok();

        let open_with_cfg = |configured: Vec<String>| {
            let mut reg = IndexRegistry::open(
                dir.clone(),
                false,
                false,
                Vec::new(),
                None,
                SlowLog::new(None, false),
            )
            .unwrap();
            reg.configured_names = configured;
            reg
        };

        let reg = open_with_cfg(vec!["products".into(), "PRODUCTS".into(), "other_v1".into()]);
        assert_eq!(
            http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"other_v1"}"#).0,
            "200"
        );

        // Even when `products` is already open, targeting it with an alias must fail with 409
        // because `PRODUCTS` also exists (open and configured), preserving `live -> other_v1`.
        let (st, err) = http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"products"}"#);
        assert_eq!((st.as_str(), err["code"].as_str()), ("409", Some("alias_conflict")));
        assert_eq!(
            http_call(&reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "other_v1"}}))
        );

        // CLI collision checks and restarting with the same config must still succeed cleanly.
        check_alias_collision(&dir, "products").unwrap();
        check_alias_collision(&dir, "PRODUCTS").unwrap();
        check_alias_collision(&dir, "other_v1").unwrap();
        drop(reg);

        // Even with empty `configured_names`, having both `products` and `PRODUCTS` open must
        // reject targeting `products` via `cur.indexes`.
        if has_dual_case_fs {
            let reg = open_with_cfg(Vec::new());
            let (st, err) = http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"products"}"#);
            assert_eq!((st.as_str(), err["code"].as_str()), ("409", Some("alias_conflict")));
            assert_eq!(
                http_call(&reg, "GET", "/aliases", "", b""),
                ("200".into(), serde_json::json!({"aliases": {"live": "other_v1"}}))
            );
            drop(reg);
        }

        let reg = open_with_cfg(vec!["products".into(), "PRODUCTS".into(), "other_v1".into()]);

        // Deleting physical `PRODUCTS` while it stays in `configured_names` still blocks targeting
        // `products` so the configured server stays restartable.
        if has_dual_case_fs {
            assert_eq!(http_call(&reg, "DELETE", "/indexes/PRODUCTS", "", b"").0, "200");
        }
        let (st, err) = http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"products"}"#);
        assert_eq!((st.as_str(), err["code"].as_str()), ("409", Some("alias_conflict")));
        assert_eq!(
            http_call(&reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "other_v1"}}))
        );

        // Reopen without `PRODUCTS` in `configured_names`; if a post-startup `PRODUCTS` directory
        // exists on disk (not yet opened), targeting `products` is still rejected with 409.
        drop(reg);
        let reg = open_with_cfg(vec!["products".into(), "other_v1".into()]);
        if has_dual_case_fs {
            drop(TalonEngine::create_empty(&dir.join("PRODUCTS"), IndexSchema::default()).unwrap());
            let (st, err) = http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"products"}"#);
            assert_eq!((st.as_str(), err["code"].as_str()), ("409", Some("alias_conflict")));
            fs::remove_dir_all(dir.join("PRODUCTS")).unwrap();
        }

        // Once no differently-cased `PRODUCTS` remains, `PUT /aliases/live -> products` succeeds.
        let (st, ok) = http_call(&reg, "PUT", "/aliases/live", "", br#"{"index":"products"}"#);
        assert_eq!(st, "200", "{ok}");
        assert_eq!(
            http_call(&reg, "GET", "/aliases", "", b""),
            ("200".into(), serde_json::json!({"aliases": {"live": "products"}}))
        );

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_group_by_across_get_post_msearch_and_several_indexes() {
        let dir = std::env::temp_dir().join(format!("talon_http_group_by_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let slow = SlowLog::new(Some(Duration::ZERO), false);
        let reg = IndexRegistry::open(dir.clone(), false, false, Vec::new(), None, slow).unwrap();
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": {
                "title": "title",
                "body": "text",
                "page_url": "filter",
                "priority": "number"
            }
        }))
        .unwrap();
        for (idx, docs) in [
            (
                "a",
                serde_json::json!([
                    { "id": 1, "title": "Install Guide", "body": "install steps", "page_url": "/install", "priority": 10 },
                    { "id": 2, "title": "Install Docker", "body": "install", "page_url": "/install", "priority": 8 },
                    { "id": 3, "title": "FAQ", "body": "install faq", "page_url": "/faq", "priority": 5 }
                ]),
            ),
            (
                "b",
                serde_json::json!([
                    { "id": 4, "title": "Install CLI", "body": "install cli", "page_url": "/install", "priority": 12 }
                ]),
            ),
        ] {
            let eng = reg.create_or_build(idx, schema.clone(), None, 1).unwrap();
            let raw = serde_json::to_vec(&docs).unwrap();
            eng.upsert(eng.mapper().parse_docs(&raw).unwrap()).unwrap();
        }
        let ask = |method: &str, path: &str, query: &str, body: &str| -> (String, Value) {
            let (mut out, plain) = (Vec::new(), (false, ids::Accepted::default()));
            let reply = dispatch_http(
                method,
                path,
                query,
                body.as_bytes(),
                plain,
                &reg,
                &mut out,
                &mut None,
            );
            (reply.0.to_owned(), serde_json::from_slice(&out).unwrap())
        };

        // GET with group_by + group_limit
        let (st, get_res) = ask(
            "GET",
            "/indexes/a/search",
            "q=install&group_by=page_url&group_limit=2&include_docs=true",
            "",
        );
        assert_eq!(st, "200 OK");
        assert_eq!(get_res["total_hits"], 2);
        let install = get_res["hits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["doc"]["page_url"] == "/install")
            .unwrap();
        assert_eq!(install["group_total"], 2);
        assert_eq!(install["group_hits"].as_array().unwrap().len(), 1);

        // POST /indexes/a/search + msearch + POST /search
        let (_, post_res) = ask(
            "POST",
            "/indexes/a/search",
            "",
            r#"{"q":"install","group_by":{"field":"page_url","limit":2},"include_docs":true}"#,
        );
        assert_eq!(post_res["total_hits"], 2);
        assert_eq!(post_res["hits"], get_res["hits"]);

        let (_, msearch_res) =
            ask("POST", "/indexes/a/msearch", "", r#"[{"q":"install","group_by":"page_url"}]"#);
        assert_eq!(msearch_res["results"][0]["total_hits"], 2);

        let (_, both_res) = ask(
            "POST",
            "/search",
            "",
            r#"{"indexes":["a","b"],"q":"install","sort":["-priority"],"group_by":{"field":"page_url","limit":3}}"#,
        );
        assert_eq!(both_res["total_hits"], 2);
        assert_eq!(both_res["hits"][0]["index"], "b");
        assert_eq!(both_res["hits"][0]["id"], 4);
        assert_eq!(both_res["hits"][0]["group_total"], 3);
        assert_eq!(both_res["hits"][0]["group_hits"].as_array().unwrap().len(), 2);

        // Slow log records group_by field name.
        let (_, logged) = ask("GET", "/slow", "", "");
        assert_eq!(logged["searches"][0]["group_by"], "page_url");

        // Validation errors over HTTP.
        for (method, path, qs, body, expected) in [
            (
                "GET",
                "/indexes/a/search",
                "q=install&group_limit=2",
                "",
                "`group_limit` requires `group_by`",
            ),
            (
                "GET",
                "/indexes/a/search",
                "q=install&group_by=page_ur",
                "",
                "did you mean `page_url`?",
            ),
            (
                "POST",
                "/indexes/a/search",
                "",
                r#"{"q":"install","group_by":{"field":"page_url","limit":0}}"#,
                "invalid `group_by.limit`: 0",
            ),
            (
                "POST",
                "/indexes/a/search",
                "",
                r#"{"q":"install","group_by":{"field":"page_url","limit":11}}"#,
                "invalid `group_by.limit`: 11",
            ),
            (
                "POST",
                "/indexes/a/search",
                "",
                r#"{"q":"install","sort":["priority","id"],"after":[10,1],"group_by":"page_url"}"#,
                "`group_by` cannot be combined with `after`",
            ),
        ] {
            let (status, err) = ask(method, path, qs, body);
            assert!(status.starts_with("400"), "{status}: {err}");
            assert_eq!(err["code"], "invalid_query", "{err}");
            assert!(
                err["error"].as_str().unwrap_or_default().contains(expected),
                "expected {expected:?} in {err}"
            );
        }

        drop(reg);
        let _ = fs::remove_dir_all(&dir);
    }
}
