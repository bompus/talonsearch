//! TalonSearch core embedded full-text search engine.
//!
//! # Quick start
//! ```no_run
//! use std::path::Path;
//! use talonsearch_core::{DocInput, IndexSchema, TalonEngine};
//!
//! let eng = TalonEngine::open_or_create(Path::new("./idx"), IndexSchema::default())?;
//! eng.upsert_live(DocInput {
//!     id: 1,
//!     title: "Paid Family Leave".into(),
//!     body: "Eligibility handbook for registered nurses.".into(),
//!     ..DocInput::default()
//! })?;
//! let res = eng.search_parsed("family | leave", 10)?;
//! assert_eq!(res.hits[0].id, 1);
//! # Ok::<(), std::io::Error>(())
//! ```
// On wasm32, TalonEngine runs strictly in memory (no disk segments, WAL, SHM, or Rayon),
// so disk/segment helpers and parallel branches are intentionally gated out for LTO stripping.
#![cfg_attr(
    target_family = "wasm",
    allow(
        dead_code,
        unreachable_code,
        unused_imports,
        unused_variables,
        unused_assignments,
        unused_mut
    )
)]

/// Writes a line to stderr, like `eprintln!`, but goes on when that fails. `eprintln!` ends the thread
/// then, as on a full disk or when the program that read the lines is gone. A server would take no more
/// connections, or follow its database no longer.
#[macro_export]
macro_rules! log {
    ($($what:tt)*) => { $crate::write_log(format_args!($($what)*)) };
}

#[doc(hidden)]
pub fn write_log(text: std::fmt::Arguments<'_>) {
    let _ = std::io::stderr().write_all(format!("{text}\n").as_bytes());
}

pub mod analyzer;
mod answer;
mod block_zstd;
mod body;
pub mod bundle;
mod checked;
mod clock;
pub mod codec;
mod column;
pub mod combined;
pub mod command;
pub mod dict;
pub mod doc;
mod export;
pub mod fields;
mod fold;
mod forms;
pub mod freeze;
mod html;
pub mod id_key;
mod ids_request;
pub mod infix;
mod ingest;
mod json;
pub mod keyed;
mod lists;
mod maintenance;
pub mod mapping;
pub mod memtable;
mod near;
mod number;
pub mod own;
pub mod own_file;
mod packing;
pub mod parser;
pub mod query;
pub mod rights;
pub mod schema;
pub mod segment;
mod several;
pub mod shm;
mod snippet;
mod sort;
mod source;
mod synonyms;
#[cfg(test)]
#[path = "../tests/support/dir.rs"]
mod test_dir;
mod text_query;
mod upgrade;
#[cfg(test)]
mod views;

/// SemVer crate version (`CARGO_PKG_VERSION`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Short Git commit SHA (with `-dirty` suffix when built with modified tracked files, or `"unknown"`).
pub const GIT_SHA: &str = env!("TALONSEARCH_GIT_SHA");
/// The zstd that packs stored documents and backups: `"bun"` or `"c"`.
pub const ZSTD: &str = env!("TALONSEARCH_ZSTD");
/// Combined SemVer + Git build string (e.g. `"0.1.0+a0246c37366e"`).
pub const BUILD_VERSION: &str =
    concat!(env!("CARGO_PKG_VERSION"), "+", env!("TALONSEARCH_GIT_SHA"));
/// NUL-terminated static build version string for zero-allocation C-ABI FFI exposure.
pub const BUILD_VERSION_Z: &str =
    concat!(env!("CARGO_PKG_VERSION"), "+", env!("TALONSEARCH_GIT_SHA"), "\0");
/// NUL-terminated static JSON build info for zero-allocation C-ABI / Node-API provenance checks.
pub const BUILD_INFO_JSON: &str = concat!(
    "{\"version\":\"",
    env!("CARGO_PKG_VERSION"),
    "\",\"git_sha\":\"",
    env!("TALONSEARCH_GIT_SHA"),
    "\",\"build_version\":\"",
    env!("CARGO_PKG_VERSION"),
    "+",
    env!("TALONSEARCH_GIT_SHA"),
    "\",\"zstd\":\"",
    env!("TALONSEARCH_ZSTD"),
    "\"}"
);
/// NUL-terminated `BUILD_INFO_JSON` for C-ABI `talon_build_info()`.
pub const BUILD_INFO_JSON_Z: &str = concat!(
    "{\"version\":\"",
    env!("CARGO_PKG_VERSION"),
    "\",\"git_sha\":\"",
    env!("TALONSEARCH_GIT_SHA"),
    "\",\"build_version\":\"",
    env!("CARGO_PKG_VERSION"),
    "+",
    env!("TALONSEARCH_GIT_SHA"),
    "\",\"zstd\":\"",
    env!("TALONSEARCH_ZSTD"),
    "\"}\0"
);

pub use crate::answer::write_answer;
#[cfg(not(target_family = "wasm"))]
pub use crate::block_zstd::frames::{unpack_frames, FramePacker};
pub use crate::body::{CompleteBody, SearchBody};
pub use crate::bundle::BundleStats;
pub use crate::checked::is_damaged;
pub use crate::clock::{
    is_answer_too_large, is_search_timeout, is_search_too_large, Deadline,
    DEFAULT_SEARCH_TIMEOUT_MS,
};
pub use crate::doc::{
    CompleteRequest, Completions, DefaultOperator, DocInput, FacetCounts, FieldMask, FieldWeights,
    FilterSpec, GroupBy, GroupField, HitGroup, NoHits, ParsedSearchRequest, PartExplain, QueryKind,
    ScoreExplain, SearchHit, SearchProfile, SearchRequest, SearchResponse, SegmentProfile,
    SimilarWords, SortBy, TermExplain, WordCount, DEFAULT_GROUP_LIMIT, MAX_GROUP_LIMIT,
};
pub use crate::export::StoredDocs;
pub use crate::fields::FieldList;
pub use crate::fold::is_combining_mark;
pub use crate::html::{decode_attr_entities, decode_entities as decode_html_entities};
pub use crate::ids_request::IdsRequest;
pub use crate::ingest::{ArrivingBatch, SyncReport, UpdateReport};
pub use crate::json::{
    changed_number, from_text, read_asked, read_json, read_json_object, with_all_digits, Asked,
    AskedFilter,
};
pub use crate::maintenance::{set_memory_sweep, FillThreads, JobStats};
pub use crate::mapping::{
    closest, meant_option, spelling_hint, DocMapper, DocPatch, DocRef, Mapped, PlainDoc,
};
pub use crate::own::{FieldCounts, FieldKind, LeftOut, RangeCount, ValueCount};
pub use crate::schema::{IndexSchema, StemmerMode};
pub use crate::segment::SegmentMeta;
pub use crate::several::{SeveralIndexes, MAX_INDEXES};
pub use crate::shm::{now_unix_ms, WriterHealth, WriterHealthState};
pub use crate::source::{json_array_cut, open_unpacked, unpacked, unpacked_file};
pub use crate::synonyms::Synonyms;
pub use crate::upgrade::{open_upgraded_aloud, Upgrade};

use crate::checked::{whole, Damaged};
use crate::id_key::IdKey;
use crate::keyed::KeyedSet;
use crate::maintenance::{Built, Maintenance, NextSegments, Tail};
use crate::memtable::{read_wal, L0Memtable};
use crate::parser::parse_query_for;
use crate::query::execute_search_multi;
pub use crate::query::{pack_json, push_number, HitPages, IndexState, MatchingIds};
use crate::segment::{
    build_empty_segment, build_segment_from_docs_with_older_dict, build_segments_from_jsonl,
    remove_segment_dir, MmapSegment, SegmentTombstones, DICT_SAMPLE_BLOCKS,
};
use crate::shm::{ShmReader, ShmWriter};
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, File};
use std::io::{Cursor, ErrorKind, Write};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

/// So many documents never go into memory at once, not even from several writers together: a table there
/// has room for 2^24.
pub const HUGE_BATCH_DOCS: usize = 1 << 18;

/// Default worker thread count derived from host parallelism (never hardcoded to 4).
pub fn default_threads() -> usize {
    // Linux reads several files to answer, which takes longer than writing a small document.
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS
        .get_or_init(|| std::thread::available_parallelism().map_or(4, usize::from).clamp(1, 32))
}

/// The threads for work that a caller wants done with `asked` of them: at least one, and no more than
/// there are processors, as more only take memory.
fn threads_for(asked: usize) -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    let most = MOST.get_or_init(|| std::thread::available_parallelism().map_or(4, usize::from));
    asked.clamp(1, *most)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestSegment {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tombstone_file: Option<String>,
}

fn deserialize_wal_avgdl<'de, D>(deserializer: D) -> Result<Option<[f32; 4]>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(vals) = Option::<Vec<f32>>::deserialize(deserializer)? else {
        return Ok(None);
    };
    match *vals.as_slice() {
        [t, c, b] => Ok(Some([t, c, b, 8.0])),
        [t, c, b, h] => Ok(Some([t, c, b, h])),
        _ => Err(serde::de::Error::invalid_length(vals.len(), &"3 or 4 floats")),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EngineManifest {
    generation: u64,
    #[serde(default)]
    segments: Vec<ManifestSegment>,
    #[serde(default)]
    next_seg_id: u64,
    /// `L0Memtable::avgdl` for the WAL that goes with these segments. Without it, the segments'
    /// own averages apply.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_wal_avgdl"
    )]
    wal_avgdl: Option<[f32; 4]>,
    /// See `EngineCore::is_complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    complete: Option<String>,
    /// Only of an index with text IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id_key: Option<IdKey>,
    /// `Some(true)` for the internal `<index>/private` companion view of an index with `private`
    /// fields, `Some(false)` for a public index created by this version, and `None` for an older
    /// manifest whose provenance is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    private_companion: Option<bool>,
    /// `hash` of the generation before this one, or 0 for generation 1 and for the first
    /// generation this version writes over a manifest of an earlier format (which had no chain).
    #[serde(default, skip_serializing_if = "is_zero64")]
    prev_hash: u64,
    /// XXH64 of this manifest with `hash` itself zeroed (see `sealed_hash`). It binds every field
    /// above, `prev_hash` included, so an edited or half-written manifest is refused at open
    /// instead of being read as a plausible other generation. 0 in a manifest written before
    /// format 13, which `read` still accepts so that it can be upgraded or exported.
    #[serde(default, skip_serializing_if = "is_zero64")]
    hash: u64,
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde passes a reference")]
const fn is_zero64(n: &u64) -> bool {
    *n == 0
}

#[cfg(test)]
thread_local! {
    static SEALED_HASH_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn sealed_hash_calls() -> u64 {
    SEALED_HASH_CALLS.with(std::cell::Cell::get)
}

/** Largest manifest whose raw bytes a live reader caches as already verified. Bigger
 * heads simply re-verify on each provenance check; caching must never fail an open. */
const VERIFIED_MANIFEST_LIMIT: usize = 4 * 1024 * 1024;

/// Remembers `raw` as verified manifest bytes when it fits the cache limit and the
/// allocation succeeds; failure to cache is silent (the head just re-verifies next time).
fn remember_verified_manifest(cache: &Mutex<Option<Vec<u8>>>, raw: &[u8]) {
    if raw.len() > VERIFIED_MANIFEST_LIMIT {
        return;
    }
    let mut owned = Vec::new();
    if owned.try_reserve_exact(raw.len()).is_err() {
        return;
    }
    owned.extend_from_slice(raw);
    *cache.lock() = Some(owned);
}

/// Domain separator for the manifest chain hash, keeping its preimage distinct from the plain
/// XXH64 of a manifest JSON elsewhere (segment sums, bundle entries). That is all it does: a
/// collision between the two hashes would be an XXH64 collision between two different byte
/// strings, which separation does not rule out.
const MANIFEST_HASH_DOMAIN: &[u8] = b"talonsearch manifest generation, format 13\n";

impl EngineManifest {
    /// The chain hash of this manifest: XXH64 (seed 0, as in `sums.bin`) of a domain
    /// separator and the manifest as JSON with `hash` zeroed, so `prev_hash`, the generation,
    /// the segment list and every other field are bound. Recomputed from the parsed fields, not
    /// the raw bytes, so reformatting `manifest.json` does not break it. XXH64 is a corruption
    /// check, not a signature: anyone can recompute it, so it evidences accidental damage and
    /// edits that do not reseal, and no more. Never 0, so 0 always means "no hash was written".
    fn sealed_hash(&mut self) -> std::io::Result<u64> {
        #[cfg(test)]
        SEALED_HASH_CALLS.with(|calls| calls.set(calls.get() + 1));
        let mut sum = crate::mapping::Xxh64::new();
        sum.write_all(MANIFEST_HASH_DOMAIN)?;
        // A name from someone else's folder can have any length, so nothing here is copied.
        let hash = std::mem::take(&mut self.hash);
        let written = serde_json::to_writer_pretty(&mut sum, self);
        self.hash = hash;
        written?;
        Ok(sum.finish().max(1))
    }

    /// Reads what `manifest.json` of the index in `root_dir` has. Every name in it is one that an index gives
    /// a file of its own, and no segment is a link, so what it names is in this folder and may be deleted.
    fn read(root_dir: &Path, raw: &[u8]) -> std::io::Result<Self> {
        let mut manifest: Self = serde_json::from_slice(raw).map_err(|e| {
            // It is replaced as a whole, so another try reads the same.
            checked::Damaged::new(format!("{}: {e}", root_dir.join("manifest.json").display()))
        })?;
        // Verify the seal before any structural validation: a damaged manifest whose
        // edited bytes also fail name checks must surface as typed damage, not as a
        // plain InvalidData that refresh paths treat as retryable.
        if manifest.hash != 0 {
            let computed = manifest.sealed_hash()?;
            if computed != manifest.hash {
                // No `upgrade` advice here: rebuilding and exporting both read this manifest
                // first, so neither can get past a failed hash check. What remains is a
                // verified backup, or the documents as they were originally sent.
                // Typed as Damaged (still InvalidData) so live-reader refresh propagates
                // it immediately instead of silently retaining the previous snapshot.
                return Err(Damaged::new(format!(
                    "generation {} of '{}' failed its manifest hash check (it says {}, the manifest as written hashes to {}), so the index is damaged and was not opened; restore the index from a verified backup, or rebuild it from the original source documents, and search it only once a manifest that passes its hash check is in place",
                    manifest.generation,
                    root_dir.join("manifest.json").display(),
                    manifest.hash,
                    computed,
                ))
                .into());
            }
        }
        Self::check_segment_names(root_dir, &manifest)?;
        Ok(manifest)
    }

    /// Parses and structurally checks a manifest without verifying its sealed hash.
    /// Callers that skip verification must have verified these exact bytes themselves;
    /// structural validation still runs on this path.
    fn parse(root_dir: &Path, raw: &[u8]) -> std::io::Result<Self> {
        let wrong = |e: String| std::io::Error::new(ErrorKind::InvalidData, e);
        let manifest: Self = serde_json::from_slice(raw).map_err(|e| wrong(e.to_string()))?;
        Self::check_segment_names(root_dir, &manifest)?;
        Ok(manifest)
    }

    fn check_segment_names(root_dir: &Path, manifest: &Self) -> std::io::Result<()> {
        let wrong = |e: String| std::io::Error::new(ErrorKind::InvalidData, e);
        for ManifestSegment { name, tombstone_file } in &manifest.segments {
            let deletions = tombstone_file.as_deref().filter(|name| !is_tombstone_name(name));
            if let Some(name) = deletions.or((!is_segment_name(name)).then_some(name)) {
                // It can have any length.
                let name: String = name.chars().take(100).collect();
                return Err(wrong(format!(
                    "'{}' names {name:?}, which is no part of an index; the folder was not made by talonsearch, or is damaged",
                    root_dir.join("manifest.json").display()
                )));
            }
            let dir = root_dir.join(name);
            if fs::symlink_metadata(&dir).is_ok_and(|found| found.is_symlink()) {
                return Err(wrong(format!(
                    "'{}' is a link, and the segments of an index have to be in its own folder",
                    dir.display()
                )));
            }
        }
        Ok(())
    }

    fn effective_next_seg_id(&self) -> u64 {
        let max_seen = self
            .segments
            .iter()
            .filter_map(|s| s.name.strip_prefix("seg_").and_then(|n| n.parse::<u64>().ok()))
            .max()
            .unwrap_or(0);
        self.next_seg_id.max(max_seen + 1).max(self.generation + 1)
    }
}

fn invalid_input(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, msg.into())
}

fn write_atomic_durable(dir: &Path, file_name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = dir.join(format!("{file_name}.tmp"));
    let replaced = (|| {
        let mut f = own_file::create_anew(&tmp)?;
        f.write_all(bytes)?;
        f.sync_data()?;
        fs::rename(&tmp, dir.join(file_name))
    })();
    if replaced.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    replaced?;
    sync_dir(dir)
}

/// The whole path of `dir` as a word for a shell, for a command that a message names. No index has such a
/// name, so the command means this folder, in every folder and with every config.
pub fn quoted(dir: &Path) -> String {
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_owned());
    format!("'{}'", dir.display().to_string().replace('\'', r"'\''"))
}

/// Makes renames in `dir` survive a power loss. Does nothing on systems that cannot sync a
/// directory.
pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if maintenance::tests::fail_this_sync() {
        return Err(std::io::Error::other("injected"));
    }
    if cfg!(unix) {
        match File::open(dir)?.sync_all() {
            Err(e) if !matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported) => {
                return Err(e)
            }
            _ => {}
        }
    }
    Ok(())
}

/// Who loads a snapshot. A reader gives the generation and WAL offset the writer has published, and a copy
/// how much of the log it has to read, when that is more.
#[derive(Clone, Copy)]
enum Access {
    Write,
    Read(u64, u64, Option<u64>),
}

/// Saved writes that no writer has published: the versions that are published, and the length of the log.
type Saved = ((u64, u64), u64);

impl Access {
    /// How much of the log was there for others, if that is known for this generation.
    fn published(self, of: u64) -> Option<u64> {
        match self {
            Self::Read(generation, offset, _) if generation == of => Some(offset),
            _ => None,
        }
    }
}

struct EngineSnapshot {
    generation: u64,
    wal_offset: u64,
    /// `true` when a live reader could not replay the full published WAL prefix `0..wal_offset`
    /// (for example because the published WAL tail was truncated or corrupted on disk).
    wal_damaged: bool,
    /// `true` when a live reader loaded content past the `(generation, wal_offset)` its
    /// `state.shm` had published (a writer that appended the WAL, or replaced the manifest,
    /// but had not published yet). The labels stay the published ones, so pair verification
    /// must refuse this snapshot: its content is not what the labels claim.
    wal_unpublished: bool,
    manifest_segments: Vec<ManifestSegment>,
    /// Ordered oldest -> newest immutable L1 segments.
    segments: Vec<Arc<MmapSegment>>,
    /// Parallel to `segments`: internal doc ordinals deleted or superseded by newer segments/L0.
    tombstones: Vec<SegmentTombstones>,
    l0: Arc<L0Memtable>,
    /// Aggregated metadata across all immutable segments.
    meta: SegmentMeta,
}

fn aggregate_meta(segments: &[Arc<MmapSegment>], tombstones: &[SegmentTombstones]) -> SegmentMeta {
    if segments.len() == 1 && tombstones.first().is_none_or(SegmentTombstones::is_empty) {
        return segments[0].meta.clone();
    }
    let mut doc_count = 0u32;
    let mut sum_t = 0.0f64;
    let mut sum_c = 0.0f64;
    let mut sum_b = 0.0f64;
    let mut sum_h = 0.0f64;
    let mut raw_bytes = 0u64;
    let mut unique_stems = 0u32;
    let mut unique_surfaces = 0u32;
    for (seg, ts) in segments.iter().zip(tombstones) {
        let live = seg.meta.doc_count.saturating_sub(ts.len() as u32);
        doc_count = doc_count.saturating_add(live);
        let w = f64::from(seg.meta.doc_count);
        sum_t += f64::from(seg.meta.avgdl_title) * w;
        sum_c += f64::from(seg.meta.avgdl_code) * w;
        sum_b += f64::from(seg.meta.avgdl_body) * w;
        sum_h += f64::from(seg.meta.avgdl_heading) * w;
        raw_bytes += seg.meta.raw_bytes;
        unique_stems = unique_stems.max(seg.meta.unique_stems);
        unique_surfaces = unique_surfaces.max(seg.meta.unique_surfaces);
    }
    let raw_total: f64 = segments.iter().map(|s| f64::from(s.meta.doc_count)).sum();
    let denom = if raw_total > 0.0 { raw_total } else { 1.0 };
    SegmentMeta {
        doc_count,
        avgdl_title: if raw_total > 0.0 { (sum_t / denom) as f32 } else { 6.0 },
        avgdl_code: if raw_total > 0.0 { (sum_c / denom) as f32 } else { 3.0 },
        avgdl_body: if raw_total > 0.0 { (sum_b / denom) as f32 } else { 40.0 },
        avgdl_heading: if raw_total > 0.0 { (sum_h / denom) as f32 } else { 8.0 },
        unique_stems,
        unique_surfaces,
        docstore_block_size: segments
            .first()
            .map_or(segment::DOC_STORE_BLOCK_SIZE as u16, |s| s.meta.docstore_block_size),
        raw_bytes,
        word_rules: 0,
        has_sums: false,
        own_fields: segments.first().map_or(0, |s| s.meta.own_fields),
        typed_words: false,
        // The aggregate spans segments, so it says no zonemap bounds of its own.
        year_min: None,
        year_max: None,
        first_term: String::new(),
        last_term: String::new(),
    }
}

/// `true` when the engine itself writes a file of this name at the top of an index directory.
pub fn is_index_file(name: &str) -> bool {
    // Only the files replaced in one step are first written under a temporary name.
    let whole = name.strip_suffix(".tmp").unwrap_or(name);
    matches!(name, "writer.lock" | "state.shm" | "private")
        || matches!(name, "l0.wal.locked.tmp" | memtable::LOG_AGAIN)
        || matches!(whole, "manifest.json" | "schema.json" | "l0.wal")
        || is_segment_name(name)
        || is_tombstone_name(whole)
}

/// Returns `true` when `dir` is a genuine TalonSearch index directory (valid `EngineManifest`
/// in `manifest.json`, `state.shm` with TalonSearch's magic header, or `writer.lock` accompanied
/// by a valid TalonSearch `schema.json` / `l0.wal` / active exclusive writer lock), avoiding
/// false positives on unrelated PWA `manifest.json` or JSON Schema `schema.json` files.
pub fn is_index_dir(dir: &Path) -> bool {
    if let Ok(raw) = own_file::read_regular(&dir.join("manifest.json")) {
        if EngineManifest::read(dir, &raw).is_ok()
            && serde_json::from_slice::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| {
                    v.as_object()
                        .map(|o| o.contains_key("segments") && o.contains_key("next_seg_id"))
                })
                .unwrap_or(false)
        {
            return true;
        }
    }
    if shm::has_magic(&dir.join("state.shm")) {
        return true;
    }
    let lock_path = dir.join("writer.lock");
    if fs::symlink_metadata(&lock_path).is_ok_and(|m| m.is_file()) {
        if dir.join("l0.wal").exists() || dir.join(PRIVATE_SYNC_FILE).exists() {
            return true;
        }
        if own_file::read_regular(&dir.join("schema.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice::<IndexSchema>(&raw).ok())
            .is_some()
        {
            return true;
        }
        if File::open(&lock_path).is_ok_and(|f| f.try_lock_shared().is_err()) {
            return true;
        }
    }
    false
}

/// File inside `private/` recording the primary `(generation, wal_offset)` that the companion index
/// has been synced up to, plus the companion `(generation, wal_offset)` that incorporated it.
/// Any mismatch on reopen triggers a clean rebuild of `private/` from primary: the companion
/// half identifies the companion content the stamp claims, so a companion WAL that lost its
/// last append (or gained an unstamped delete) cannot pass under a surviving stamp.
pub(crate) const PRIVATE_SYNC_FILE: &str = "primary.sync";

/// One completed primary write as evidenced in `private/`: the primary version covered and
/// the companion version that incorporated it. `companion` is `None` only for the legacy
/// 16-byte stamp written before companion evidence existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PrivateStamp {
    pub(crate) primary: (u64, u64),
    pub(crate) companion: Option<(u64, u64)>,
}

pub(crate) fn read_private_sync(priv_dir: &Path) -> Option<PrivateStamp> {
    let bytes = own_file::read_regular(&priv_dir.join(PRIVATE_SYNC_FILE)).ok()?;
    let le = |b: &[u8]| -> Option<u64> { Some(u64::from_le_bytes(b.try_into().ok()?)) };
    match bytes.len() {
        32 => Some(PrivateStamp {
            primary: (le(&bytes[..8])?, le(&bytes[8..16])?),
            companion: Some((le(&bytes[16..24])?, le(&bytes[24..32])?)),
        }),
        16 => {
            Some(PrivateStamp { primary: (le(&bytes[..8])?, le(&bytes[8..16])?), companion: None })
        }
        _ => None,
    }
}

fn private_stamp_bytes(stamp: PrivateStamp) -> Vec<u8> {
    // Absent companion evidence stays absent on disk (the legacy 16-byte form), never a
    // fabricated `(0, 0)` version no companion snapshot can match.
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&stamp.primary.0.to_le_bytes());
    bytes[8..16].copy_from_slice(&stamp.primary.1.to_le_bytes());
    if let Some(companion) = stamp.companion {
        bytes[16..24].copy_from_slice(&companion.0.to_le_bytes());
        bytes[24..32].copy_from_slice(&companion.1.to_le_bytes());
    }
    bytes[..if stamp.companion.is_some() { 32 } else { 16 }].to_vec()
}

pub(crate) fn write_private_sync(priv_dir: &Path, stamp: PrivateStamp) -> std::io::Result<()> {
    let bytes = private_stamp_bytes(stamp);
    let tmp = priv_dir.join("primary.sync.tmp");
    own_file::check_regular_if_present(&tmp)?;
    let _ = fs::remove_file(&tmp);
    let replaced = (|| {
        let mut f = own_file::create_anew(&tmp)?;
        f.write_all(&bytes)?;
        fs::rename(&tmp, priv_dir.join(PRIVATE_SYNC_FILE))
    })();
    if replaced.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    replaced
}

/// [`write_private_sync`] covered by file and directory syncs, for `sync_wal`'s final
/// stamp publication.
fn write_private_sync_durable(priv_dir: &Path, stamp: PrivateStamp) -> std::io::Result<()> {
    write_atomic_durable(priv_dir, PRIVATE_SYNC_FILE, &private_stamp_bytes(stamp))
}

/// `true` when `name`, with `/` between its parts, is a file of an index: one at the top of its
/// directory, or one in a segment.
pub fn is_file_of_index(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("private/") {
        if rest == PRIVATE_SYNC_FILE || rest == "primary.sync.tmp" {
            return true;
        }
        return !rest.starts_with("private/") && is_file_of_index(rest);
    }
    match name.split_once('/') {
        Some((dir, file)) => is_segment_name(dir) && segment::SEGMENT_FILES.contains(&file),
        None => is_index_file(name) && !is_segment_name(name) && name != "private",
    }
}

/// The first file in an index directory that the engine did not write. `partial` is for a directory
/// that copying or deleting may have left with some of an index's files.
pub fn foreign_file(dir: &Path, partial: bool) -> std::io::Result<Option<PathBuf>> {
    foreign_file_inner(dir, partial, true)
}

fn foreign_file_inner(
    dir: &Path,
    partial: bool,
    allow_private: bool,
) -> std::io::Result<Option<PathBuf>> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name();
        let name = name.to_str().unwrap_or("/");
        if name == "private" && allow_private && e.file_type()?.is_dir() {
            if let Some(found) = foreign_file_inner(&e.path(), partial, false)? {
                return Ok(Some(found));
            }
            continue;
        }
        if !allow_private
            && matches!(name, PRIVATE_SYNC_FILE | "primary.sync.tmp")
            && !e.file_type()?.is_dir()
        {
            continue;
        }
        let segment = is_segment_name(name);
        if !is_index_file(name) || name == "private" || e.file_type()?.is_dir() != segment {
            return Ok(Some(e.path()));
        }
        if segment {
            for f in fs::read_dir(e.path())? {
                let f = f?;
                let known = f.file_name().to_str().is_some_and(segment::can_be_in_segment);
                if !known || f.file_type()?.is_dir() {
                    return Ok(Some(f.path()));
                }
            }
            if !partial && !segment::looks_like_segment_dir(&e.path()) {
                return Ok(Some(e.path()));
            }
        }
    }
    Ok(None)
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_segment_name(name: &str) -> bool {
    name.strip_prefix("seg_").is_some_and(is_digits)
}

fn is_tombstone_name(name: &str) -> bool {
    name.strip_prefix("tomb_")
        .and_then(|s| s.strip_suffix(".roar"))
        .and_then(|s| s.split_once('_'))
        .is_some_and(|(generation, seg)| is_digits(generation) && is_segment_name(seg))
}

/// Starts a file of deleted documents. Then come their checksum and the documents. A file of an earlier
/// version has only the documents, which never start like this.
const TOMBSTONE_MAGIC: [u8; 4] = *b"TSD1";

fn load_tombstone_file(root_dir: &Path, rel: Option<&str>) -> std::io::Result<RoaringBitmap> {
    let Some(name) = rel else {
        return Ok(RoaringBitmap::new());
    };
    let wrong = |e: &dyn std::fmt::Display| {
        Damaged::new(format!(
            "{name} is damaged ({e}), so deleted documents would be found again; restore the index from a backup, or build it again"
        ))
    };
    let bytes = match own_file::read_regular(&root_dir.join(name)) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(wrong(&"it is missing").into()),
        read => read?,
    };
    let mut docs = &bytes[..];
    if let Some(rest) = docs.strip_prefix(&TOMBSTONE_MAGIC) {
        docs = rest.split_first_chunk().map_or(&[], |(sum, docs)| {
            let is_right = crc32fast::hash(docs).to_le_bytes() == *sum;
            if is_right {
                docs
            } else {
                &[]
            }
        });
        if docs.is_empty() {
            return Err(wrong(&"it is not what was written").into());
        }
    }
    RoaringBitmap::deserialize_from(Cursor::new(docs)).map_err(|e| wrong(&e).into())
}

fn write_tombstone_file(
    root_dir: &Path,
    file_name: &str,
    bm: &RoaringBitmap,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(bm.serialized_size() + 8);
    buf.extend(TOMBSTONE_MAGIC);
    buf.extend([0; 4]);
    bm.serialize_into(&mut buf)?;
    let sum = crc32fast::hash(&buf[8..]);
    buf[4..8].copy_from_slice(&sum.to_le_bytes());
    write_atomic_durable(root_dir, file_name, &buf)
}

/// Marks `ids` as deleted in every segment. A set that grows counts as unsaved, so the next flush
/// writes it before the WAL that named those documents is dropped.
fn apply_ext_tombstones(
    segments: &[Arc<MmapSegment>],
    tombstones: Vec<SegmentTombstones>,
    ids: &KeyedSet<u64>,
) -> Vec<SegmentTombstones> {
    segments
        .iter()
        .zip(tombstones)
        .map(|(seg, ts)| {
            let dead: Vec<u32> =
                ids.iter().filter_map(|&id| seg.find_internal_id_by_ext_id(id)).collect();
            ts.with_added(&dead).unwrap_or(ts)
        })
        .collect()
}

/// TalonSearch core engine: tiered immutable mmap L1 segments + CRC32-WAL L0 memtable + lock-free
/// `ArcSwap` snapshots + `state.shm` live single-writer / multi-reader synchronization.
///
/// Flushes and merges run on background threads, which dropping the engine stops and waits for.
pub struct TalonEngine {
    core: Arc<EngineCore>,
}

impl Deref for TalonEngine {
    type Target = EngineCore;

    fn deref(&self) -> &EngineCore {
        &self.core
    }
}

impl Drop for TalonEngine {
    fn drop(&mut self) {
        self.core.stop_maintenance();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexSizes {
    /// Documents that can be found, those in memory included.
    pub documents: usize,
    /// Documents in memory, not yet in a segment.
    pub memory_documents: usize,
    pub segments: usize,
}

/// A pending maintenance advance of the private stamp: `(before, after)` primary versions.
type PrivateSyncPending = Option<(PrivateStamp, PrivateStamp)>;

/// Everything an open index does. Reached through [`TalonEngine`].
pub struct EngineCore {
    root_dir: PathBuf,
    schema: IndexSchema,
    mapper: Arc<DocMapper>,
    /// Active `sync_begin` session. Lock order: `write_lock`, then `sync`.
    sync: Mutex<Option<ingest::SyncState>>,
    snap: ArcSwap<EngineSnapshot>,
    write_lock: Mutex<()>,
    _writer_flock: Option<File>,
    shm_writer: Option<ShmWriter>,
    shm_reader: Option<ShmReader>,
    read_only_bundle: bool,
    private_companion: Option<bool>,
    maintenance: Maintenance,
    /// The manifest on disk is newer than the snapshot in memory, because the step after it failed.
    /// Publishing again would give two different manifests the same generation.
    half_published: AtomicBool,
    /// What the manifest says. Changes under `write_lock`.
    complete: Mutex<Option<String>>,
    /// The sync after a change of `complete` failed, so a power loss can leave what any of the last manifests
    /// said. The next one that is synced ends this.
    complete_is_unsure: AtomicBool,
    /// See `write_from`.
    writes_from: Mutex<Option<String>>,
    /// Companion full-view index holding `private` text fields alongside public ones, only present
    /// when `schema.fields.has_private()` is `true`. Swapped on `open_read_only_live` handles if
    /// the writer rebuilds `private/` (replacing `private/state.shm`).
    private: Option<ArcSwap<TalonEngine>>,
    /// Last primary `(generation, wal_offset)` confirmed committed into `private/`. Serializes
    /// updates to `private/primary.sync` so `sync_wal` and maintenance never stamp ahead of it.
    private_synced: Arc<Mutex<Option<PrivateStamp>>>,
    /// When this engine is a parent's companion, the parent's `private_synced` arc:
    /// autonomous companion maintenance (background flush/merge) advances the
    /// stamp's companion half through this handle at its publication points.
    parent_stamp: Mutex<Option<Arc<Mutex<Option<PrivateStamp>>>>>,
    /// A content-preserving maintenance advance whose companion sync failed transiently:
    /// `(before, after)` to finish confirming once a later sync succeeds, instead of
    /// leaving hydrated searches retrying for good.
    private_sync_pending: Mutex<PrivateSyncPending>,
    /// Raw bytes of this reader's manifest head after its hash verified, so repeated
    /// provenance checks against an unchanged head skip the sealed recompute.
    verified_manifest: Mutex<Option<Vec<u8>>>,
    /// A live reader can keep its verified pair if its original directory is replaced
    /// and neither mapped index has advanced. Attached searches never use this cache.
    pinned_private_pair: Mutex<Option<(Arc<EngineSnapshot>, Arc<EngineSnapshot>)>>,
    #[cfg(test)]
    crash_test: Mutex<Option<maintenance::Hook>>,
    me: Weak<Self>,
}

impl fmt::Debug for TalonEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.core.fmt(f)
    }
}

impl fmt::Debug for EngineCore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TalonEngine")
            .field("root_dir", &self.root_dir)
            .field("read_only_live", &self.shm_reader.is_some())
            .field("read_only_bundle", &self.read_only_bundle)
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

type LoadedSegments = (Vec<ManifestSegment>, Vec<Arc<MmapSegment>>, Vec<RoaringBitmap>);

/// Deletes the directory of an index, which must be closed. The manifest goes first: what a stop halfway
/// leaves is then no index, and not one without some of its documents or settings. Of a link, only the
/// link itself is deleted.
pub fn delete_index(root_dir: &Path) -> std::io::Result<()> {
    // Without `/` or `/.` at the end, with which a link stands for its target.
    let root_dir = &root_dir.components().collect::<PathBuf>();
    if fs::symlink_metadata(root_dir)?.is_symlink() {
        // Windows has a kind of link that counts as a directory.
        return fs::remove_file(root_dir).or_else(|e| fs::remove_dir(root_dir).map_err(|_| e));
    }
    match fs::remove_file(root_dir.join("manifest.json")) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => sync_dir(root_dir)?,
    }
    for f in fs::read_dir(root_dir)?.flatten() {
        // Not through a link, whose target is someone else's.
        let is_dir = f.file_type().is_ok_and(|t| t.is_dir());
        if is_dir && f.file_name().to_str() == Some("private") {
            let _ = delete_index(&f.path());
        } else if is_dir && f.file_name().to_str().is_some_and(is_segment_name) {
            segment::remove_segment_dir(&f.path());
        }
    }
    fs::remove_dir_all(root_dir)
}

/// Where the `talonsearch` command keeps the index in `root_dir` while it puts a new one in its place.
pub fn previous_dir(root_dir: &Path) -> std::io::Result<PathBuf> {
    let root_dir = std::path::absolute(root_dir)?;
    let mut name = std::ffi::OsString::from(".");
    name.push(root_dir.file_name().unwrap_or_default());
    name.push(".previous");
    Ok(root_dir.with_file_name(name))
}

/// For an index that this version cannot read, not even its documents.
fn made_before(root_dir: &Path) -> std::io::Error {
    let why = format!(
        "the index in {} was made before the format of TalonSearch changed, and this version cannot read it; \
         `talonsearch export` of the version that made it writes its documents to a file, and `talonsearch import` \
         of this version makes a new index from them. An index with a `source` is made anew with \
         `talonsearch sync --rebuild`",
        crate::quoted(root_dir)
    );
    std::io::Error::new(ErrorKind::InvalidData, why)
}

/// Short-lived exclusive coordination lock serializing alias updates against fresh physical index
/// claims (`claim_new`) and CLI `swap_in` installs inside `data_dir`. Named without a leading dot
/// so it can never collide with CLI per-index locks (`.<name>.lock`).
pub fn lock_alias_coord(data_dir: &Path) -> std::io::Result<File> {
    let lock = own_file::open_or_create(&data_dir.join("aliases.coord.lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Fails with `AlreadyExists` when `name` either collides (case-insensitively in ASCII) with a
/// persisted alias key in `<data_dir>/aliases.json`, OR matches a persisted alias target with
/// different ASCII casing (exact target spelling is allowed so an absent target can be recovered).
pub fn check_persisted_alias_name(data_dir: &Path, name: &str) -> std::io::Result<()> {
    let aliases_path = data_dir.join("aliases.json");
    let raw = match own_file::read_regular(&aliases_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let obj = read_json_object(&raw).map_err(|e| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid '{}': {e}", aliases_path.display()),
        )
    })?;
    for (alias, target) in &obj {
        if alias.eq_ignore_ascii_case(name) {
            let target_str = target.as_str().unwrap_or("<invalid>");
            return Err(std::io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "index '{name}' collides with persisted alias '{alias}' -> '{target_str}' in '{}'; delete the alias (`DELETE /aliases/{alias}`) or rename the index",
                    aliases_path.display()
                ),
            ));
        }
    }
    for (alias, target) in &obj {
        if let Some(target_str) = target.as_str() {
            if target_str.eq_ignore_ascii_case(name) && target_str != name {
                return Err(std::io::Error::new(
                    ErrorKind::AlreadyExists,
                    format!(
                        "index '{name}' collides with persisted alias target '{target_str}' (referenced by alias '{alias}') in '{}' with different casing; use '{target_str}' or update the alias",
                        aliases_path.display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Fails with `AlreadyExists` when `root_dir`'s directory name collides with a persisted alias
/// or case-variant alias target in `<parent>/aliases.json`.
pub fn refuse_alias_collision(root_dir: &Path) -> std::io::Result<()> {
    let abs = std::path::absolute(root_dir)?;
    let Some(name) = abs.file_name().and_then(|s| s.to_str()) else {
        return Ok(());
    };
    let Some(parent) = abs.parent() else {
        return Ok(());
    };
    check_persisted_alias_name(parent, name)
}

/// Fails when a new index in `root_dir` would hide the one that a stopped rebuild or restore has
/// left in `previous_dir`.
fn refuse_set_aside(root_dir: &Path) -> std::io::Result<()> {
    let previous = previous_dir(root_dir)?;
    if root_dir.join("manifest.json").exists() || !previous.join("manifest.json").exists() {
        return Ok(());
    }
    let name = root_dir.file_name().unwrap_or_default().display();
    Err(std::io::Error::new(
        ErrorKind::AlreadyExists,
        format!(
            "a rebuild or restore of '{}' was stopped halfway, or is still running, and the index is in '{}'; to put it back, type `talonsearch search {name} word` where talonsearch.json is, or to begin a new one, delete that directory",
            root_dir.display(),
            previous.display()
        ),
    ))
}

impl TalonEngine {
    fn bootstrap_and_open(
        root_dir: &Path,
        schema: IndexSchema,
        id_key: Option<IdKey>,
        seg_names: Vec<String>,
        writer_flock: File,
        private_companion: bool,
    ) -> std::io::Result<Self> {
        let next_seg_id = 1 + seg_names.len() as u64;
        let segments = seg_names
            .into_iter()
            .map(|name| ManifestSegment { name, tombstone_file: None })
            .collect();
        EngineCore::write_schema(root_dir, &schema)?;
        EngineCore::write_manifest_atomic(
            root_dir,
            &EngineManifest {
                generation: 1,
                segments,
                next_seg_id,
                wal_avgdl: None,
                complete: None,
                id_key,
                private_companion: Some(private_companion),
                prev_hash: 0,
                hash: 0,
            },
            0,
        )?;
        Self::open_with_held_lock(root_dir, Some(writer_flock))
    }

    /// Makes the directory of a new index, takes its writer lock, and clears what an unfinished build
    /// left. Refuses a directory that holds an index, or whose index is set aside.
    fn claim_new(root_dir: &Path) -> std::io::Result<File> {
        // Also before the directory is made, which would be in the way of the index set aside
        // or shadow a persisted alias in `<parent>/aliases.json`.
        let coord_lock = std::path::absolute(root_dir)
            .ok()
            .and_then(|abs| abs.parent().map(Path::to_path_buf))
            .filter(|parent| {
                parent.join("aliases.lock").exists() || parent.join("aliases.json").exists()
            })
            .map(|parent| lock_alias_coord(&parent))
            .transpose()?;
        refuse_alias_collision(root_dir)?;
        refuse_set_aside(root_dir)?;
        fs::create_dir_all(root_dir)?;
        let writer_flock = EngineCore::acquire_writer_lock(root_dir)?;
        if root_dir.join("manifest.json").exists() {
            return Err(std::io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "index already exists at '{}'; delete it first, or use another directory",
                    root_dir.display()
                ),
            ));
        }
        refuse_alias_collision(root_dir)?;
        refuse_set_aside(root_dir)?;
        // `writer.lock` is now held on disk so concurrent alias writes observe the reservation.
        drop(coord_lock);
        // What is left of a deleted index. Its segments hold texts of its documents, and a frozen copy can
        // share their files, so none may be written to. By its state, readers of the old index would take
        // the new one for theirs.
        for f in fs::read_dir(root_dir)? {
            let f = f?;
            let name = f.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name == "private" {
                let dir = f.path();
                // Not through a link, whose target is someone else's.
                if f.file_type()?.is_dir() && foreign_file_inner(&dir, true, false)?.is_none() {
                    let _ = delete_index(&dir);
                }
                if fs::symlink_metadata(&dir).is_ok() {
                    return Err(std::io::Error::other(format!(
                        "'{}' is in the way of the new index; delete it, or use another directory",
                        dir.display()
                    )));
                }
                continue;
            }
            if !is_segment_name(name) {
                continue;
            }
            let dir = f.path();
            // Not through a link, whose target is someone else's.
            if f.file_type()?.is_dir() && segment::looks_like_segment_dir(&dir) {
                segment::remove_segment_dir(&dir);
            }
            if fs::symlink_metadata(&dir).is_ok() {
                return Err(std::io::Error::other(format!(
                    "'{}' is in the way of the new index; delete it, or use another directory",
                    dir.display()
                )));
            }
        }
        for name in ["state.shm", "l0.wal"] {
            match fs::remove_file(root_dir.join(name)) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    let why = format!(
                        "cannot delete '{name}' of an index that was in '{}': {e}; close the programs that read it",
                        root_dir.display()
                    );
                    return Err(std::io::Error::new(e.kind(), why));
                }
                _ => {}
            }
        }
        Ok(writer_flock)
    }

    /// An empty index that lives in memory only, for WebAssembly, which has no files. Its documents stay in
    /// the table for new ones, and score as they do there.
    #[cfg(any(target_family = "wasm", test))]
    pub fn in_memory(schema: IndexSchema) -> std::io::Result<Self> {
        let id_key = DocMapper::new(&schema).id_key();
        Self::in_memory_with_key(schema, id_key, false)
    }

    #[cfg(any(target_family = "wasm", test))]
    fn in_memory_with_key(
        schema: IndexSchema,
        id_key: Option<IdKey>,
        private_companion: bool,
    ) -> std::io::Result<Self> {
        if !HAS_MEMORY {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "this engine only opens bundles; talonsearch.wasm and talonsearch-en.wasm take documents",
            ));
        }
        schema.validate().map_err(invalid_input)?;
        let meta = aggregate_meta(&[], &[]);
        let (l0, _, wal_offset) = L0Memtable::open_with_mode(None, true, 0, &schema, meta.avgdl())?;
        let snapshot = EngineSnapshot {
            generation: 1,
            wal_offset,
            wal_damaged: false,
            wal_unpublished: false,
            manifest_segments: Vec::new(),
            segments: Vec::new(),
            tombstones: Vec::new(),
            l0: Arc::new(l0),
            meta,
        };
        let shared_stamp = Arc::new(Mutex::new(None));
        let private = if schema.fields.has_private() {
            let companion = Self::in_memory_with_key(schema.full_view(), id_key, true)?;
            *companion.core.parent_stamp.lock() = Some(Arc::clone(&shared_stamp));
            Some(ArcSwap::from_pointee(companion))
        } else {
            None
        };
        let core = Arc::new_cyclic(|me| EngineCore {
            root_dir: PathBuf::new(),
            mapper: Arc::new(DocMapper::with_key(&schema, id_key)),
            sync: Mutex::new(None),
            schema,
            snap: ArcSwap::from_pointee(snapshot),
            write_lock: Mutex::new(()),
            _writer_flock: None,
            shm_writer: None,
            shm_reader: None,
            read_only_bundle: false,
            private_companion: Some(private_companion),
            maintenance: Maintenance::new(1),
            half_published: AtomicBool::new(false),
            complete: Mutex::new(None),
            complete_is_unsure: AtomicBool::new(false),
            writes_from: Mutex::new(None),
            private,
            private_synced: Arc::clone(&shared_stamp),
            parent_stamp: Mutex::new(None),
            private_sync_pending: Mutex::new(None),
            verified_manifest: Mutex::new(None),
            pinned_private_pair: Mutex::new(None),
            #[cfg(test)]
            crash_test: Mutex::new(None),
            me: Weak::clone(me),
        });
        Ok(Self { core })
    }

    /// How many documents the memory has, with those that were replaced or deleted.
    #[cfg(target_family = "wasm")]
    pub fn memory_slots(&self) -> usize {
        self.snap.load().l0.total_slots()
    }

    /// The documents in memory, but for the first `slots`, and without those that were replaced or deleted.
    #[cfg(target_family = "wasm")]
    pub fn memory_docs(&self, slots: usize) -> Vec<Arc<DocInput>> {
        self.snap.load().l0.live_docs_from(slots)
    }

    /// Create a brand-new empty index with the given schema. Fails with `AlreadyExists` if an
    /// index manifest already exists at `root_dir` (use `open_or_create` for idempotent open).
    pub fn create_empty(root_dir: &Path, schema: IndexSchema) -> std::io::Result<Self> {
        let id_key = DocMapper::new(&schema).id_key();
        Self::create_with_key(root_dir, schema, id_key)
    }

    /// `create_empty` for an index that will take the place of the one in `old`. Text IDs keep their numbers,
    /// if the old index can say how it makes them, so that documents with equal scores keep their order.
    pub fn create_successor(
        root_dir: &Path,
        schema: IndexSchema,
        old: &Path,
    ) -> std::io::Result<Self> {
        let of_old = EngineCore::read_manifest(old).ok().and_then(|manifest| manifest.id_key);
        let id_key = DocMapper::new(&schema).id_key().map(|new| of_old.unwrap_or(new));
        Self::create_with_key(root_dir, schema, id_key)
    }

    pub(crate) fn create_with_key(
        root_dir: &Path,
        schema: IndexSchema,
        id_key: Option<IdKey>,
    ) -> std::io::Result<Self> {
        Self::create_with_key_and_role(root_dir, schema, id_key, false)
    }

    fn create_with_key_and_role(
        root_dir: &Path,
        schema: IndexSchema,
        id_key: Option<IdKey>,
        private_companion: bool,
    ) -> std::io::Result<Self> {
        schema.validate().map_err(invalid_input)?;
        let writer_flock = Self::claim_new(root_dir)?;
        build_empty_segment(&root_dir.join("seg_1"), &schema)?;
        Self::bootstrap_and_open(
            root_dir,
            schema,
            id_key,
            vec!["seg_1".to_owned()],
            writer_flock,
            private_companion,
        )
    }

    /// Open an existing index in read-write mode, or create a new empty one if absent. Fails when
    /// `schema` has other `fields` than the existing index; without `fields` it takes those of the index.
    pub fn open_or_create(root_dir: &Path, schema: IndexSchema) -> std::io::Result<Self> {
        schema.validate().map_err(invalid_input)?;
        if root_dir.join("manifest.json").exists() {
            let eng = Self::open(root_dir)?;
            if schema.fields.is_given() && schema.fields != eng.schema.fields {
                return Err(invalid_input(format!(
                    "index '{}' was created with other `fields`; rebuild it to change them",
                    root_dir.display()
                )));
            }
            if schema.require_customer_filter && !eng.schema.require_customer_filter {
                return Err(invalid_input(format!(
                    "index '{}' was created without `require_customer_filter`; rebuild it to change it",
                    root_dir.display()
                )));
            }
            Ok(eng)
        } else {
            Self::create_empty(root_dir, schema)
        }
    }

    /// Builds a new index from a file of NDJSON documents. Fails with `AlreadyExists`, and changes
    /// nothing, if `root_dir` already holds an index.
    pub fn build_and_open_with_schema(
        jsonl_path: &Path,
        root_dir: &Path,
        schema: IndexSchema,
        num_threads: usize,
    ) -> std::io::Result<(Self, SegmentMeta)> {
        let mapper = DocMapper::new(&schema);
        Self::build_with_mapper(jsonl_path, root_dir, schema, &mapper, num_threads)
    }

    fn build_with_mapper(
        jsonl_path: &Path,
        root_dir: &Path,
        schema: IndexSchema,
        mapper: &DocMapper,
        num_threads: usize,
    ) -> std::io::Result<(Self, SegmentMeta)> {
        schema.validate().map_err(invalid_input)?;
        let writer_flock = Self::claim_new(root_dir)?;
        let id_key = mapper.id_key();
        let built =
            build_segments_from_jsonl(jsonl_path, root_dir, 1, &schema, mapper, num_threads)?;
        let names: Vec<String> = built.into_iter().map(|(name, _)| name).collect();
        if names.len() <= 1 {
            let eng =
                Self::bootstrap_and_open(root_dir, schema, id_key, names, writer_flock, false)?;
            let meta = eng.meta();
            return Ok((eng, meta));
        }
        // If multi-wave JSONL inputs contain overlapping external IDs across waves, tombstone
        // superseded earlier-wave copies (last-write-wins). Disjoint waves skip in O(waves^2).
        let opened: Vec<MmapSegment> = names
            .iter()
            .map(|n| MmapSegment::open(&root_dir.join(n)))
            .collect::<std::io::Result<_>>()?;
        opened.iter().try_for_each(|seg| seg.check_ids())?;
        let mut manifest_segs = Vec::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            let older = &opened[i];
            let mut tomb = RoaringBitmap::new();
            if older.meta.doc_count > 0 {
                for newer in &opened[i + 1..] {
                    if newer.meta.doc_count > 0
                        && newer.min_ext_id <= older.max_ext_id
                        && newer.max_ext_id >= older.min_ext_id
                    {
                        for d in 0..newer.meta.doc_count {
                            if let Some(old_internal) =
                                older.find_internal_id_by_ext_id(newer.external_id(d))
                            {
                                if schema.fields.has_text_ids() {
                                    let (old, new) = (
                                        older.key_by_internal_id(old_internal)?,
                                        newer.key_by_internal_id(d)?,
                                    );
                                    if old != new {
                                        return Err(ingest::key_clash(&new));
                                    }
                                }
                                tomb.insert(old_internal);
                            }
                        }
                    }
                }
            }
            let tombstone_file = if tomb.is_empty() {
                None
            } else {
                let tf = format!("tomb_1_{name}.roar");
                write_tombstone_file(root_dir, &tf, &tomb)?;
                Some(tf)
            };
            manifest_segs.push(ManifestSegment { name: name.clone(), tombstone_file });
        }
        drop(opened);
        let next_seg_id = 1 + manifest_segs.len() as u64;
        EngineCore::write_schema(root_dir, &schema)?;
        EngineCore::write_manifest_atomic(
            root_dir,
            &EngineManifest {
                generation: 1,
                segments: manifest_segs,
                next_seg_id,
                wal_avgdl: None,
                complete: None,
                id_key,
                private_companion: Some(false),
                prev_hash: 0,
                hash: 0,
            },
            0,
        )?;
        let eng = Self::open_with_held_lock(root_dir, Some(writer_flock))?;
        let meta = eng.meta();
        Ok((eng, meta))
    }

    /// Builds a new index from `docs`. Fails with `AlreadyExists`, and changes nothing, if `root_dir`
    /// already holds an index. With text IDs, only the `key` of a document counts, as its `id` comes from that.
    pub fn build_from_docs_with_schema(
        docs: &[DocInput],
        root_dir: &Path,
        schema: IndexSchema,
        num_threads: usize,
    ) -> std::io::Result<(Self, SegmentMeta)> {
        schema.validate().map_err(invalid_input)?;
        if schema.fields.has_text_ids() && docs.iter().any(|doc| doc.key.is_empty()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "this index uses string IDs; the document has no key",
            ));
        }
        let writer_flock = Self::claim_new(root_dir)?;
        let id_key = DocMapper::new(&schema).id_key();
        let numbers: Option<Vec<u64>> =
            id_key.map(|key| docs.iter().map(|doc| key.number_of(&doc.key)).collect());
        let (first, numbers) = ("seg_1".to_owned(), numbers.as_deref());
        let dir = root_dir.join(&first);
        let meta = build_segment_from_docs_with_older_dict(
            docs,
            numbers,
            &dir,
            &schema,
            num_threads,
            None,
        )?;
        let eng =
            Self::bootstrap_and_open(root_dir, schema, id_key, vec![first], writer_flock, false)?;
        Ok((eng, meta))
    }

    fn open_with_mode(root_dir: &Path, writable: bool) -> std::io::Result<Self> {
        let writer_flock =
            if writable { Some(EngineCore::acquire_writer_lock(root_dir)?) } else { None };
        Self::open_with_held_lock(root_dir, writer_flock)
    }

    fn open_with_held_lock(root_dir: &Path, writer_flock: Option<File>) -> std::io::Result<Self> {
        // The program can go to another directory, where the same path is another index.
        let root_dir = &std::path::absolute(root_dir)?;
        let writable = writer_flock.is_some();
        let schema = EngineCore::read_schema(root_dir)?;
        let mapper = EngineCore::read_mapper(root_dir, &schema)?;
        let shm_path = root_dir.join("state.shm");
        own_file::check_regular_if_present(&shm_path)?;
        own_file::check_regular_if_present(&root_dir.join("l0.wal"))?;
        let (snapshot, shm_writer, shm_reader) = if writable {
            let mut s =
                EngineCore::load_snapshot_from_manifest(root_dir, &schema, Access::Write, None)?;
            // The WAL may be new, or may have replaced another just before a failure. Its name must
            // be on disk before a write is acknowledged or an unused file is deleted.
            sync_dir(root_dir)?;
            // A power loss has taken the end of the WAL. A reader may know the length from before, and could
            // not tell what follows now from what was there. In a new generation it reads all of it.
            let before = ShmReader::open(&shm_path).ok().map(|shm| shm.snapshot_versions());
            if before.is_some_and(|(g, offset)| g == s.generation && offset > s.wal_offset) {
                s.generation += 1;
                let manifest = EngineCore::read_manifest(root_dir)?;
                let prev_hash = manifest.hash;
                let next = EngineManifest { generation: s.generation, ..manifest };
                EngineCore::write_manifest_atomic(root_dir, &next, prev_hash)?;
            }
            let shm = ShmWriter::open_or_create(&shm_path, s.generation, s.wal_offset)?;
            (s, Some(shm), None)
        } else {
            let shm = ShmReader::open(&shm_path)?;
            let s = EngineCore::open_reader_snapshot(root_dir, &schema, &shm)?;
            (s, None, Some(shm))
        };
        let manifest = EngineCore::read_manifest(root_dir)?;
        let next_seg_id = manifest.effective_next_seg_id();
        let primary_version = (snapshot.generation, snapshot.wal_offset);
        let shared_stamp = Arc::new(Mutex::new(None));
        let private = if schema.fields.has_private() {
            let primary_docs = EngineCore::sizes_of(&snapshot).documents;
            Some(ArcSwap::from_pointee(Self::open_or_build_private(
                root_dir,
                &schema,
                &mapper,
                manifest.id_key,
                primary_docs,
                primary_version,
                writable,
                Arc::clone(&shared_stamp),
            )?))
        } else {
            None
        };
        if private.is_some() && writable {
            *shared_stamp.lock() = Some(PrivateStamp {
                primary: primary_version,
                companion: private.as_ref().map(|p| p.load().version()),
            });
        }

        let private_companion = if bundle::is_private_companion_dir(root_dir) {
            Some(true)
        } else {
            manifest.private_companion
        };
        let core = Arc::new_cyclic(|me| EngineCore {
            root_dir: root_dir.clone(),
            mapper: Arc::new(mapper),
            sync: Mutex::new(None),
            schema,
            snap: ArcSwap::from_pointee(snapshot),
            write_lock: Mutex::new(()),
            _writer_flock: writer_flock,
            shm_writer,
            shm_reader,
            read_only_bundle: false,
            private_companion,
            maintenance: Maintenance::new(next_seg_id),
            half_published: AtomicBool::new(false),
            complete: Mutex::new(manifest.complete),
            complete_is_unsure: AtomicBool::new(false),
            writes_from: Mutex::new(None),
            private,
            private_synced: shared_stamp,
            parent_stamp: Mutex::new(None),
            private_sync_pending: Mutex::new(None),
            verified_manifest: Mutex::new(None),
            pinned_private_pair: Mutex::new(None),
            #[cfg(test)]
            crash_test: Mutex::new(None),
            me: Weak::clone(me),
        });
        if writable {
            core.remove_leftovers();
        }
        Ok(Self { core })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the companion open inputs plus the shared stamp"
    )]
    fn open_or_build_private(
        root_dir: &Path,
        schema: &IndexSchema,
        mapper: &DocMapper,
        id_key: Option<IdKey>,
        primary_docs: usize,
        primary_version: (u64, u64),
        writable: bool,
        shared_stamp: Arc<Mutex<Option<PrivateStamp>>>,
    ) -> std::io::Result<Self> {
        let priv_dir = root_dir.join("private");
        if fs::symlink_metadata(&priv_dir).is_ok_and(|found| found.is_symlink()) {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "'{}' is a link, and the private part of an index has to be in its own folder",
                    priv_dir.display()
                ),
            ));
        }
        if !writable {
            return Self::open_read_only_live(&priv_dir);
        }
        let full_schema = schema.full_view();
        if priv_dir.join("manifest.json").exists() {
            if let Ok(existing) = Self::open(&priv_dir) {
                // The stamp must evidence exactly this companion: its primary half covers
                // the current primary version and its companion half is the recovered
                // companion version. A companion WAL that lost (or gained) its last
                // append in a crash recovers to a different version and rebuilds here.
                let expected =
                    PrivateStamp { primary: primary_version, companion: Some(existing.version()) };
                if existing.schema().differs_in(&full_schema).is_none()
                    && existing.sizes().documents == primary_docs
                    && read_private_sync(&priv_dir) == Some(expected)
                {
                    *existing.core.parent_stamp.lock() = Some(Arc::clone(&shared_stamp));
                    return Ok(existing);
                }
            }
            let _ = delete_index(&priv_dir);
        }
        let eng = Self::create_with_key_and_role(&priv_dir, full_schema, id_key, true)?;
        if primary_docs > 0 {
            let stored = StoredDocs::open(root_dir)?;
            let mut batch = Vec::with_capacity(4096);
            stored.each(|doc| {
                let doc = doc?;
                batch.push(mapper.doc_with_private(&doc));
                if batch.len() >= 4096 {
                    eng.upsert_batch_live(std::mem::take(&mut batch))?;
                }
                Ok(())
            })?;
            if !batch.is_empty() {
                eng.upsert_batch_live(batch)?;
            }
        }
        write_private_sync(
            &priv_dir,
            PrivateStamp { primary: primary_version, companion: Some(eng.version()) },
        )?;
        *eng.core.parent_stamp.lock() = Some(shared_stamp);
        Ok(eng)
    }

    /// Open an existing index in read-write mode (single writer), publishing atomic versions to `state.shm`.
    pub fn open(root_dir: &Path) -> std::io::Result<Self> {
        Self::open_with_mode(root_dir, true)
    }

    /// Open an existing index in zero-IPC `read_only_live` mode (co-located reader sharing a writer's directory).
    pub fn open_read_only_live(root_dir: &Path) -> std::io::Result<Self> {
        Self::open_with_mode(root_dir, false)
    }
}

/// Whether an index can have segments. Where it cannot, the compiler leaves out what reads them.
const HAS_SEGMENTS: bool = cfg!(any(not(target_family = "wasm"), feature = "web-bundles"));
/// The same for documents in memory.
const HAS_MEMORY: bool = cfg!(any(not(target_family = "wasm"), feature = "web-memory"));
/// Whether Chinese, Japanese and Korean text is split into pairs of characters. Where it is not, each run of
/// it is one word.
pub(crate) const HAS_CJK: bool = cfg!(any(not(target_family = "wasm"), feature = "web-cjk"));

impl EngineSnapshot {
    #[inline]
    pub(crate) fn segments(&self) -> &[Arc<MmapSegment>] {
        if HAS_SEGMENTS {
            &self.segments
        } else {
            &[]
        }
    }

    #[inline]
    pub(crate) fn tombstones(&self) -> &[SegmentTombstones] {
        if HAS_SEGMENTS {
            &self.tombstones
        } else {
            &[]
        }
    }

    /// Checks the IDs of all documents on disk. Comes before every write, which must not stop halfway.
    fn check_ids(&self) -> std::io::Result<()> {
        self.segments().iter().try_for_each(|seg| seg.check_ids())
    }
}

/// The covered stamp read for one pair-pinning attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Covered {
    /// The stamp itself (`None` when no completed pair was ever recorded).
    Stamp(Option<PrivateStamp>),
    /// The in-memory stamp lock is held by a concurrent sync; unverified this attempt.
    Contended,
}

impl EngineCore {
    fn load_manifest_segments(
        root_dir: &Path,
        manifest: &EngineManifest,
        prev: Option<(&[ManifestSegment], &[Arc<MmapSegment>])>,
    ) -> std::io::Result<LoadedSegments> {
        let entries = manifest.segments.clone();
        let mut segments = Vec::with_capacity(entries.len());
        let mut tombstones = Vec::with_capacity(entries.len());
        for entry in &entries {
            // Reuse unchanged immutable mmap segments (preserving lazy infix, filter cache, and
            // ID order) instead of re-opening and re-decompressing from disk on every flush.
            let reused = prev.and_then(|(prev_entries, prev_segs)| {
                prev_entries
                    .iter()
                    .zip(prev_segs)
                    .find(|(pe, _)| pe.name == entry.name)
                    .map(|(_, seg)| Arc::clone(seg))
            });
            let seg = match reused {
                Some(s) => s,
                None => Arc::new(MmapSegment::open(&root_dir.join(&entry.name))?),
            };
            segments.push(seg);
            tombstones.push(load_tombstone_file(root_dir, entry.tombstone_file.as_deref())?);
        }
        Ok((entries, segments, tombstones))
    }

    fn load_snapshot_from_manifest(
        root_dir: &Path,
        schema: &IndexSchema,
        access: Access,
        prev: Option<(&[ManifestSegment], &[Arc<MmapSegment>])>,
    ) -> std::io::Result<EngineSnapshot> {
        let manifest = Self::read_manifest(root_dir)?;
        let generation = manifest.generation;
        let (manifest_segments, segments, base_ts) =
            Self::load_manifest_segments(root_dir, &manifest, prev)?;
        let init_ts: Vec<SegmentTombstones> =
            base_ts.into_iter().map(SegmentTombstones::from_bitmap).collect();
        let init_meta = aggregate_meta(&segments, &init_ts);

        let wal_upto = match (Self::wal_end(root_dir, generation, access), access) {
            // What a reader sees published while it is open was not undone by a power loss.
            (Err(_), Access::Read(_, offset, _)) if prev.is_some() => offset,
            (end, _) => end?,
        };
        #[cfg(test)]
        if matches!(access, Access::Read(..)) {
            maintenance::tests::before_reading_wal();
        }
        let wal_path = root_dir.join("l0.wal");
        let (l0, ext_tombstones, wal_offset) = L0Memtable::open_with_mode(
            Some(&wal_path),
            matches!(access, Access::Write),
            wal_upto,
            schema,
            manifest.wal_avgdl.unwrap_or_else(|| init_meta.avgdl()),
        )?;
        // Only the IDs that it needs have to be right.
        let tombstones = whole(|| Ok(apply_ext_tombstones(&segments, init_ts, &ext_tombstones)))?;
        let meta = aggregate_meta(&segments, &tombstones);
        Ok(EngineSnapshot {
            generation,
            wal_offset,
            wal_damaged: false,
            wal_unpublished: false,
            manifest_segments,
            segments,
            tombstones,
            l0: Arc::new(l0),
            meta,
        })
    }

    /// How far to read the WAL that goes with the manifest of `generation`. Fails when it goes on past
    /// what was published, and nothing tells whether a writer could still take that back.
    fn wal_end(root_dir: &Path, generation: u64, access: Access) -> std::io::Result<u64> {
        Ok(match access {
            Access::Read(g, _, Some(saved)) if g == generation => saved,
            // Bytes past the published offset can belong to a write that is about to fail.
            Access::Read(g, offset, _)
                if g == generation && !Self::has_more_than(root_dir, offset)? =>
            {
                offset
            }
            _ => u64::MAX,
        })
    }

    /// Loads a snapshot for a live reader, or `None` when the writer replaced the segments
    /// meanwhile.
    ///
    /// The writer replaces the manifest, then the WAL, then publishes both versions, and it can
    /// stall or stop anywhere in between. A new manifest is complete with either WAL, but not under
    /// which versions it will be published. Such a snapshot keeps the versions published before it
    /// was read, so the reader loads again as soon as they change.
    fn load_reader_snapshot(
        root_dir: &Path,
        schema: &IndexSchema,
        shm: &ShmReader,
        prev: Option<(&[ManifestSegment], &[Arc<MmapSegment>])>,
        saved: Option<Saved>,
    ) -> std::io::Result<Option<EngineSnapshot>> {
        let loaded = Self::load_at_one_moment(root_dir, shm, saved, |access| {
            let s = Self::load_snapshot_from_manifest(root_dir, schema, access, prev)?;
            Ok((s.generation, s))
        })?;
        Ok(loaded.map(|((generation, wal_offset), s)| {
            let wal_damaged = s.generation == generation && s.wal_offset < wal_offset;
            // Retain whether the loaded content matches the published labels: replaying
            // past the published offset (or a newer manifest) keeps the old labels here.
            let wal_unpublished = (s.generation, s.wal_offset) != (generation, wal_offset);
            EngineSnapshot { generation, wal_offset, wal_damaged, wal_unpublished, ..s }
        }))
    }

    /// What `load` reads of the files of one generation, which it gives too, and the versions that were
    /// published before. `None` when it read files of several moments.
    fn load_at_one_moment<T>(
        root_dir: &Path,
        shm: &ShmReader,
        saved: Option<Saved>,
        load: impl FnOnce(Access) -> std::io::Result<(u64, T)>,
    ) -> std::io::Result<Option<((u64, u64), T)>> {
        let versions = shm.snapshot_versions();
        // A writer that has published something since has published these too.
        let saved = saved.filter(|(before, _)| *before == versions).map(|(_, length)| length);
        let (generation, loaded) = match load(Access::Read(versions.0, versions.1, saved)) {
            // The writer has deleted a segment meanwhile, and had published another state before.
            Err(e)
                if is_damaged(&e)
                    && (shm.snapshot_versions().0 != versions.0
                        || !shm.is_still(&root_dir.join("state.shm"))
                        || !root_dir.join("manifest.json").exists()) =>
            {
                return Ok(None);
            }
            loaded => loaded?,
        };
        // An unpublished generation's WAL is read to its end, and saved writes that are not published are
        // read too, which is only right while the writer has not moved on.
        let same = Self::read_manifest(root_dir)?.generation == generation
            && (generation == versions.0 && saved.is_none() || shm.snapshot_versions() == versions)
            && shm.is_still(&root_dir.join("state.shm"));
        Ok(same.then_some((versions, loaded)))
    }

    fn open_reader_snapshot(
        root_dir: &Path,
        schema: &IndexSchema,
        shm: &ShmReader,
    ) -> std::io::Result<EngineSnapshot> {
        Self::until_one_moment(|| Self::load_reader_snapshot(root_dir, schema, shm, None, None))
    }

    /// The first thing that `load` gives, or its error when that does not pass.
    fn until_one_moment<T>(
        mut load: impl FnMut() -> std::io::Result<Option<T>>,
    ) -> std::io::Result<T> {
        for _ in 0..100 {
            // An error here can mean the writer has just deleted a file it no longer needs.
            if let Ok(Some(loaded)) = load() {
                return Ok(loaded);
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        load()?.ok_or_else(|| std::io::Error::other("the index kept changing while it was opened"))
    }

    /// Whether the WAL goes on past the published `offset` with no writer that could still take
    /// those bytes back. A power loss can undo the last published offsets, but not synced writes.
    fn has_more_than(root_dir: &Path, offset: u64) -> std::io::Result<bool> {
        Ok(Self::log_goes_on(root_dir, offset)? && !Self::has_writer(root_dir)?)
    }

    /// Whether the log is longer than `offset`.
    fn log_goes_on(root_dir: &Path, offset: u64) -> std::io::Result<bool> {
        Ok(Self::log_length(root_dir)? > offset)
    }

    fn log_length(root_dir: &Path) -> std::io::Result<u64> {
        match fs::metadata(root_dir.join("l0.wal")) {
            Ok(m) => Ok(m.len()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e),
        }
    }

    /// Waits while the log goes on past the `published` generation and length, and there is a writer, which
    /// then is in the middle of a write, or finds saved writes after a power loss. Gives the saved writes
    /// that stay unpublished because there is no writer. A search does not wait, but a copy that leaves out
    /// saved writes looks like a whole one.
    pub(crate) fn wait_for_write(
        root_dir: &Path,
        published: impl Fn() -> std::io::Result<Option<(u64, u64)>>,
    ) -> std::io::Result<Option<Saved>> {
        // A large write takes seconds.
        const LONGEST: std::time::Duration =
            std::time::Duration::from_secs(if cfg!(test) { 2 } else { 300 });
        let Some(first) = published()? else { return Ok(None) };
        let start = std::time::Instant::now();
        loop {
            let length = Self::log_length(root_dir)?;
            if length <= first.1 {
                return Ok(None);
            }
            let has_writer = Self::has_writer(root_dir)?;
            // After that, or a writer could have published them and gone in between.
            if published()? != Some(first) {
                return Ok(None);
            }
            if !has_writer {
                return Ok(Some((first, length)));
            }
            if start.elapsed() > LONGEST {
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "a write to the index has gone on for 5 minutes, and a copy made now could lack saved documents; try again when it is done",
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// The saved writes that a copy has to read beside what is published, once no write is going on. To be
    /// called before the copy reads anything, as a writer that comes later hides them until it publishes
    /// them. `shm` belongs to `root_dir`.
    pub(crate) fn saved_writes(root_dir: &Path, shm: &ShmReader) -> std::io::Result<Option<Saved>> {
        // The log of an index that took the place of this one says nothing about it.
        let published =
            || Ok(shm.is_still(&root_dir.join("state.shm")).then(|| shm.snapshot_versions()));
        Self::wait_for_write(root_dir, published)
    }

    /// Fails when that cannot be told.
    fn has_writer(root_dir: &Path) -> std::io::Result<bool> {
        let path = root_dir.join("writer.lock");
        let locked = own_file::open_read_regular(&path).and_then(|f| match f.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(fs::TryLockError::WouldBlock) => Ok(true),
            Err(fs::TryLockError::Error(e)) => Err(e),
        });
        match locked {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => {
                let why = format!(
                    "cannot tell whether a program is writing to the index, so its newest documents could be missing: '{}': {e}",
                    path.display()
                );
                Err(std::io::Error::new(own_file::kind_of(&e), why))
            }
            locked => locked,
        }
    }

    fn acquire_writer_lock(root_dir: &Path) -> std::io::Result<File> {
        let lock_path = root_dir.join("writer.lock");
        let lock_file = own_file::open_or_create(&lock_path)?;
        let mut locked = lock_file.try_lock();
        for _ in 0..5 {
            if locked.is_ok() {
                break;
            }
            // A reader holds it for a moment to see whether there is a writer.
            std::thread::sleep(std::time::Duration::from_millis(2));
            locked = lock_file.try_lock();
        }
        locked.map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "index '{}' is already open by another writer ({e}); use open_read_only_live for concurrent readers",
                    root_dir.display()
                ),
            )
        })?;
        Ok(lock_file)
    }

    fn write_schema(root_dir: &Path, schema: &IndexSchema) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(schema).map_err(std::io::Error::other)?;
        write_atomic_durable(root_dir, "schema.json", &bytes)
    }

    fn read_schema(root_dir: &Path) -> std::io::Result<IndexSchema> {
        let p = root_dir.join("schema.json");
        let bytes = match own_file::read_regular(&p) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(IndexSchema::default()),
            read => read?,
        };
        serde_json::from_slice(&bytes).map_err(|e| {
            if schema::is_from_before_the_list(&bytes) {
                return made_before(root_dir);
            }
            std::io::Error::new(ErrorKind::InvalidData, format!("{}: {e}", p.display()))
        })
    }

    /// Reads the documents of the index in `root_dir`, whose settings are `schema`.
    fn read_mapper(root_dir: &Path, schema: &IndexSchema) -> std::io::Result<DocMapper> {
        let id_key = Self::read_manifest(root_dir)?.id_key;
        if schema.fields.has_text_ids() && id_key.is_none() {
            return Err(made_before(root_dir));
        }
        Ok(DocMapper::with_key(schema, id_key))
    }

    fn read_manifest(root_dir: &Path) -> std::io::Result<EngineManifest> {
        EngineManifest::read(root_dir, &own_file::read_regular(&root_dir.join("manifest.json"))?)
    }

    /// Seals `manifest` as the chain head over `prev_hash` (the `hash` of the generation on
    /// disk before this write, or 0 for generation 1) and renames it into place in one sync.
    /// The rename is the publish: a crash leaves the whole old manifest or the whole new one,
    /// each self-consistent under its hash, never a mixture.
    fn write_manifest_atomic(
        root_dir: &Path,
        manifest: &EngineManifest,
        prev_hash: u64,
    ) -> std::io::Result<()> {
        let mut sealed = manifest.clone();
        sealed.prev_hash = prev_hash;
        sealed.hash = sealed.sealed_hash()?;
        let bytes = serde_json::to_vec_pretty(&sealed).map_err(std::io::Error::other)?;
        write_atomic_durable(root_dir, "manifest.json", &bytes)
    }

    /// Returns once every write that finished before the call survives a power loss. Writes and
    /// searches go on meanwhile.
    pub fn sync_wal(&self) -> std::io::Result<()> {
        self.ensure_writable()?;
        if cfg!(target_family = "wasm") {
            return Ok(());
        }
        #[cfg(test)]
        if maintenance::tests::fail_this_sync() {
            return Err(std::io::Error::other("injected"));
        }
        // Documents that have left this memtable since are in a segment or a WAL already on disk.
        self.snap.load_full().l0.sync_wal()?;
        if let Some(priv_eng) = &self.private {
            // Capture the last primary version confirmed committed into `private/` BEFORE syncing
            // `private/`, so a concurrent write that updated primary (but not yet `private/`)
            // can never be stamped into `primary.sync`.
            let committed = *self.private_synced.lock();
            priv_eng.load().sync_wal()?;
            // The companion synced above, so a maintenance advance that failed on a
            // transient companion sync error can now be confirmed in memory; the durable
            // publication below is then the last stamp rename of this persist.
            let finished = self.finish_pending_private_sync(false);
            let current = *self.private_synced.lock();
            if let Some(stamp) = current {
                if (finished || Some(stamp) == committed) && !self.root_dir.as_os_str().is_empty() {
                    write_private_sync_durable(&self.root_dir.join("private"), stamp)?;
                }
            }
        }
        Ok(())
    }

    /// The companion snapshot's published `(generation, wal_offset)` right now.
    fn private_companion_version(&self) -> Option<(u64, u64)> {
        self.private.as_ref().map(|priv_eng| priv_eng.load().version())
    }

    pub(crate) fn record_private_sync(&self, generation: u64, wal_offset: u64) {
        if let Some(companion) = self.private_companion_version() {
            let stamp =
                PrivateStamp { primary: (generation, wal_offset), companion: Some(companion) };
            // Hold the lock across the file publication too: searches only ever try-lock,
            // so this serialization costs them a retry, never a blocked deadline, and
            // concurrent stamp writers cannot remove each other's temporary file.
            let mut synced = self.private_synced.lock();
            *synced = Some(stamp);
            // A completed document write supersedes any pending maintenance advance.
            *self.private_sync_pending.lock() = None;
            if !self.root_dir.as_os_str().is_empty() {
                let _ = write_private_sync(&self.root_dir.join("private"), stamp);
            }
        }
    }

    /// Companion-side evidence advance at an autonomous maintenance publication point
    /// (this engine's own flush or merge completed, possibly on its background thread):
    /// if the shared stamp still names `from` as its companion version, move it to this
    /// engine's new published version and republish the stamp file. Only ever moves
    /// from the exact version the stamp already names.
    pub(crate) fn advance_shared_companion_stamp(&self, from: (u64, u64)) {
        let Some(shared) = self.parent_stamp.lock().clone() else {
            return;
        };
        let to = self.version();
        if to == from {
            return;
        }
        let mut synced = shared.lock();
        if synced.map(|s| s.companion) != Some(Some(from)) {
            return;
        }
        let stamp = PrivateStamp { primary: synced.unwrap().primary, companion: Some(to) };
        *synced = Some(stamp);
        if let Some(parent) = self.root_dir.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = write_private_sync(&parent.join("private"), stamp);
            }
        }
    }

    /// Advances the companion half of the evidence from `from` to the companion's
    /// current version, after a verified content-preserving transition of the companion
    /// itself (its flush or merge, whose caller captured `from` immediately before).
    /// Only ever moves evidence forward from the exact version it already names, in the
    /// confirmed stamp or in a pending advance's endpoint; it never infers a pairing
    /// from independently sampled versions.
    pub(crate) fn refresh_private_companion_stamp(&self, from: (u64, u64)) {
        let Some(companion) = self.private_companion_version() else {
            return;
        };
        if companion == from {
            return;
        }
        let mut synced = self.private_synced.lock();
        let mut pending = self.private_sync_pending.lock();
        if synced.map(|s| s.companion) == Some(Some(from)) {
            let stamp =
                PrivateStamp { primary: synced.unwrap().primary, companion: Some(companion) };
            *synced = Some(stamp);
            if !self.root_dir.as_os_str().is_empty() {
                let _ = write_private_sync(&self.root_dir.join("private"), stamp);
            }
        } else if let Some((_, after)) = pending.as_mut() {
            if after.companion == Some(from) {
                after.companion = Some(companion);
            }
        }
    }

    /// Finishes a pending maintenance advance after the companion synced successfully:
    /// the content did not change across it, so confirming `after` still stamps nothing
    /// the companion lacks. The endpoint is stamped exactly as recorded when the advance
    /// was verified (its companion half may since have been refreshed through verified
    /// companion transitions). A pending entry whose `before` no longer matches is stale
    /// (another advance or write moved the stamp past it) and is dropped. With
    /// `durable`, the stamp file is published here; without it, the caller (`sync_wal`)
    /// publishes the final stamp durably itself. Returns whether an advance finished.
    fn finish_pending_private_sync(&self, durable: bool) -> bool {
        let pending = self.private_sync_pending.lock().take();
        let Some((before, after)) = pending else {
            return false;
        };
        let mut synced = self.private_synced.lock();
        if *synced != Some(before) {
            return false;
        }
        *synced = Some(after);
        if durable && !self.root_dir.as_os_str().is_empty() {
            let _ = write_private_sync(&self.root_dir.join("private"), after);
        }
        true
    }

    /// Advances `primary.sync` across a primary-only generation bump (flush/merge) only when
    /// `private/` was already synced with `before`, ensuring a diverged `private/` is never
    /// stamped current. A second consecutive bump chains onto a pending advance's endpoint
    /// (retaining its confirmed starting point) instead of stranding it.
    pub(crate) fn advance_private_sync(&self, before: (u64, u64), after: (u64, u64)) {
        let Some(priv_eng) = &self.private else {
            return;
        };
        let (start_stamp, link_stamp) = {
            let synced = self.private_synced.lock();
            let Some(start) = *synced else {
                return;
            };
            if start.primary == before {
                (start, start)
            } else {
                // Chain onto a pending advance that ends where this one begins.
                let pending = self.private_sync_pending.lock();
                match *pending {
                    Some((p_before, p_after)) if p_before == start && p_after.primary == before => {
                        let link = PrivateStamp { primary: before, companion: p_after.companion };
                        (start, link)
                    }
                    _ => return,
                }
            }
        };
        let after_stamp = PrivateStamp { primary: after, companion: link_stamp.companion };
        if priv_eng.load().sync_wal().is_err() {
            // Transient: remember (or extend) the advance so the next successful sync
            // finishes it instead of leaving the stamp behind for good.
            *self.private_sync_pending.lock() = Some((start_stamp, after_stamp));
            return;
        }
        // The companion may have flushed (its own generation bump) since `before` was
        // stamped; confirm the companion version as it stands after the sync above.
        // Callers hold the primary write lock, so no document write is in flight and
        // the sampled companion version pairs with `after` (see commit_generation_locked).
        let after_stamp = PrivateStamp {
            primary: after_stamp.primary,
            companion: self.private_companion_version().or(after_stamp.companion),
        };
        let mut synced = self.private_synced.lock();
        if *synced == Some(start_stamp) {
            *synced = Some(after_stamp);
            *self.private_sync_pending.lock() = None;
            if !self.root_dir.as_os_str().is_empty() {
                let _ = write_private_sync(&self.root_dir.join("private"), after_stamp);
            }
        }
    }

    /// Translator between the caller's field names and the engine's.
    pub const fn mapper(&self) -> &Arc<DocMapper> {
        &self.mapper
    }

    pub fn schema(&self) -> &IndexSchema {
        &self.schema
    }

    pub fn meta(&self) -> SegmentMeta {
        let _ = self.maybe_refresh_reader();
        self.snap.load().meta.clone()
    }

    /// `meta` and `sizes` of one moment, or an error where those have what was there before: when a live
    /// reader cannot read the files that the writer has published since.
    pub fn stats(&self) -> std::io::Result<(SegmentMeta, IndexSizes)> {
        whole(|| self.maybe_refresh_reader())?;
        let s = self.snap.load();
        Ok((s.meta.clone(), Self::sizes_of(&s)))
    }

    /// How much the index holds, all at one moment.
    pub fn sizes(&self) -> IndexSizes {
        let _ = self.maybe_refresh_reader();
        Self::sizes_of(&self.snap.load())
    }

    fn sizes_of(s: &EngineSnapshot) -> IndexSizes {
        let memory_documents = s.l0.len();
        IndexSizes {
            documents: s.meta.doc_count as usize + memory_documents,
            memory_documents,
            segments: s.segments().len(),
        }
    }

    pub fn segment_count(&self) -> usize {
        let _ = self.maybe_refresh_reader();
        self.snap.load().segments.len()
    }

    /// Differs after every write.
    pub fn version(&self) -> (u64, u64) {
        let s = self.snap.load();
        (s.generation, s.wal_offset)
    }

    pub fn l0_len(&self) -> usize {
        let _ = self.maybe_refresh_reader();
        self.snap.load().l0.len()
    }

    /// Fetch a stored document by external `u64` ID (checking L0 first, then newest -> oldest L1).
    /// An error when it is there and cannot be read, as with all that reads documents.
    pub fn get_doc(&self, id: u64) -> std::io::Result<Option<DocInput>> {
        whole(|| {
            self.maybe_refresh_reader()?;
            let s = self.snap.load();
            Self::get_doc_in_snap(&s, id)
        })
    }

    /// Fetch multiple stored documents by external `u64` IDs under one snapshot load.
    pub fn get_docs(&self, ids: &[u64]) -> std::io::Result<Vec<Option<DocInput>>> {
        let mut docs = vec![None; ids.len()];
        self.each_doc(ids, |place, doc| {
            docs[place] = doc;
            true
        })?;
        Ok(docs)
    }

    /// Hands over the document of each ID, or `None`, with its place in `ids`, in the order that reads
    /// them fastest. Ends when `take` returns false.
    pub(crate) fn each_doc(
        &self,
        ids: &[u64],
        mut take: impl FnMut(usize, Option<DocInput>) -> bool,
    ) -> std::io::Result<()> {
        whole(|| {
            self.maybe_refresh_reader()?;
            let s = self.snap.load();
            let mut stored = Vec::new();
            for (place, &id) in ids.iter().enumerate() {
                let doc = s.l0.get_doc(id);
                if doc.is_none() {
                    if let Some((segment, internal)) = Self::find_in_segments(&s, id) {
                        stored.push((segment, internal, place));
                        continue;
                    }
                }
                if !take(place, doc) {
                    return Ok(());
                }
            }
            // In the order of the stored blocks, so that each is unpacked once.
            stored.sort_unstable();
            for (segment, internal, place) in stored {
                if !take(place, Some(s.segments()[segment].get_doc_by_internal_id(internal)?)) {
                    return Ok(());
                }
            }
            Ok(())
        })
    }

    fn get_doc_in_snap(s: &EngineSnapshot, id: u64) -> std::io::Result<Option<DocInput>> {
        if let Some(doc) = s.l0.get_doc(id) {
            return Ok(Some(doc));
        }
        let found = Self::find_in_segments(s, id);
        found.map(|(seg, internal)| s.segments()[seg].get_doc_by_internal_id(internal)).transpose()
    }

    /// The newest segment that holds a live document with this ID, and its place there.
    fn find_in_segments(s: &EngineSnapshot, id: u64) -> Option<(usize, u32)> {
        s.segments().iter().zip(s.tombstones()).enumerate().rev().find_map(|(i, (seg, dead))| {
            let internal = seg.find_internal_id_by_ext_id(id)?;
            (!dead.contains(internal)).then_some((i, internal))
        })
    }

    pub fn is_read_only(&self) -> bool {
        self.shm_reader.is_some() || self.read_only_bundle
    }

    /// Whether any live document in this index has a numeric external ID strictly above `limit`.
    pub fn has_numeric_id_above(&self, limit: u64) -> std::io::Result<bool> {
        checked::whole(|| {
            self.maybe_refresh_reader()?;
            let snap = self.snap.load();
            for (seg, dead) in snap.segments.iter().zip(&snap.tombstones) {
                if seg.has_live_id_above(limit, dead) {
                    return Ok(true);
                }
            }
            Ok(snap.l0.live_docs().into_iter().any(|doc| doc.id > limit))
        })
    }

    /// Publishes live writer health/staleness metadata into `state.shm` for zero-IPC
    /// `open_read_only_live` readers. No-op on read-only or in-memory handles.
    pub fn set_writer_health(
        &self,
        state: WriterHealthState,
        heartbeat_ms: u64,
        last_sync_ms: u64,
        source_lsn: u64,
    ) {
        #[cfg(not(target_family = "wasm"))]
        if let Some(ref shm) = self.shm_writer {
            shm.publish_health(state, heartbeat_ms, last_sync_ms, source_lsn);
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = (state, heartbeat_ms, last_sync_ms, source_lsn);
        }
    }

    /// Atomically transforms and publishes writer health metadata in `state.shm` under the
    /// writer's health mutex so concurrent threads never clobber each other's updates.
    pub fn update_writer_health(
        &self,
        f: impl FnOnce(WriterHealth) -> WriterHealth,
    ) -> Option<WriterHealth> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.shm_writer.as_ref().map(|shm| shm.update_health(f))
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = f;
            None
        }
    }

    /// Atomically records CDC stream health/progress under the writer's health mutex,
    /// preserving `Stale` while an independent followed-query comparison failure is active.
    pub fn record_stream_health(
        &self,
        stream_ok: bool,
        fallback_state: WriterHealthState,
        heartbeat_ms: u64,
        sync_completed: bool,
        source_lsn: Option<u64>,
    ) -> Option<WriterHealth> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.shm_writer.as_ref().map(|shm| {
                shm.record_stream_health(
                    stream_ok,
                    fallback_state,
                    heartbeat_ms,
                    sync_completed,
                    source_lsn,
                )
            })
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = (stream_ok, fallback_state, heartbeat_ms, sync_completed, source_lsn);
            None
        }
    }

    /// Atomically records a followed-query comparison outcome under the writer's health mutex.
    pub fn record_comparison_health(&self, ok: bool, heartbeat_ms: u64) -> Option<WriterHealth> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.shm_writer.as_ref().map(|shm| shm.record_comparison_health(ok, heartbeat_ms))
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = (ok, heartbeat_ms);
            None
        }
    }

    /// Clears a sticky comparison failure flag after a full refill completes.
    pub fn clear_comparison_stale(&self) {
        #[cfg(not(target_family = "wasm"))]
        if let Some(ref shm) = self.shm_writer {
            shm.clear_comparison_stale();
        }
    }

    /// Reads live writer health/staleness metadata from `state.shm` via its seqlock without IPC.
    /// Returns `None` when no writer has published health metadata (all slots zero) or on
    /// in-memory handles without `state.shm`.
    pub fn writer_health(&self) -> Option<WriterHealth> {
        #[cfg(not(target_family = "wasm"))]
        {
            if let Some(ref shm) = self.shm_reader {
                shm.writer_health()
            } else {
                self.shm_writer.as_ref()?.writer_health()
            }
        }
        #[cfg(target_family = "wasm")]
        {
            None
        }
    }

    /// Fast ~1 ns check for `read_only_live` readers against `state.shm`.
    fn maybe_refresh_reader(&self) -> std::io::Result<()> {
        self.refresh_reader(false, None)
    }

    /// Strict refresh for bundle exports: fails closed when `state.shm` advertises a newer
    /// generation or WAL offset that cannot be read instead of exporting a stale snapshot.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn refresh_reader_strict(&self) -> std::io::Result<()> {
        match &self.shm_reader {
            Some(shm) => {
                let saved = Self::saved_writes(&self.root_dir, shm)?;
                self.refresh_reader(true, saved)
            }
            None => Ok(()),
        }
    }

    fn refresh_reader(&self, strict: bool, saved: Option<Saved>) -> std::io::Result<()> {
        if cfg!(target_family = "wasm") {
            return Ok(());
        }
        let Some(ref shm) = self.shm_reader else {
            return Ok(());
        };
        let is_current = |cur: &EngineSnapshot, versions: (u64, u64)| {
            (cur.generation, cur.wal_offset) == versions
                && saved.is_none_or(|(before, _)| before != versions)
        };
        let (shm_gen, shm_wal) = shm.snapshot_versions();
        let cur = self.snap.load();
        if is_current(&cur, (shm_gen, shm_wal)) {
            return Ok(());
        }
        // Another index is in its place now. What was read last is whole, and nothing follows it.
        if shm.is_replaced() {
            return Ok(());
        }
        let _guard = self.write_lock.lock();
        let cur = self.snap.load();
        let (shm_gen, shm_wal) = shm.snapshot_versions();
        if is_current(&cur, (shm_gen, shm_wal)) {
            return Ok(());
        }
        if shm.is_replaced() {
            return Ok(());
        }

        if !strict && !cur.wal_damaged && shm_gen == cur.generation && shm_wal > cur.wal_offset {
            let raw = self.read_published_wal(cur.wal_offset, shm_wal, shm_gen);
            // The documents that go are found by their IDs. When some of those are damaged, a snapshot of
            // its own tells whether they are needed, and nothing has changed if they are.
            if let Some(raw) = raw.filter(|_| cur.check_ids().is_ok()) {
                let mut ids = Vec::new();
                let used = cur.l0.apply_frames(&raw, &self.schema, &mut ids);
                if used == raw.len() {
                    self.store_wal_snapshot(&cur, shm_wal, &ids);
                    return Ok(());
                }
            }
        }
        let mut last_err: Option<std::io::Error> = None;
        for _ in 0..3 {
            let prev = Some((&*cur.manifest_segments, &*cur.segments));
            match Self::load_reader_snapshot(&self.root_dir, &self.schema, shm, prev, saved) {
                Ok(Some(next)) => {
                    self.snap.store(Arc::new(next));
                    return Ok(());
                }
                // Without the new files, the answers would stay those of before, and nobody would know.
                Err(e) if is_damaged(&e) => return Err(e),
                Err(e) => last_err = Some(e),
                // The writer has gone on meanwhile.
                Ok(None) => {}
            }
        }
        // A manifest is replaced as a whole, so one that cannot be understood stays so. So does a lack of
        // rights to it, but Windows also refuses a file that is being replaced.
        let stays = |e: &std::io::Error| match e.kind() {
            ErrorKind::InvalidData => true,
            ErrorKind::PermissionDenied => {
                !cfg!(windows) && Self::read_manifest(&self.root_dir).is_err()
            }
            _ => false,
        };
        if let Some(e) = last_err.take_if(|e| stays(e)) {
            return Err(e);
        }
        if strict && !shm.is_replaced() {
            return Err(last_err.unwrap_or_else(|| {
                std::io::Error::other(
                    "the index kept changing while refreshing snapshot for bundle export",
                )
            }));
        }
        Ok(())
    }

    /// WAL bytes `from..upto`, or `None` when they are not there or the WAL no longer belongs to
    /// `generation`.
    fn read_published_wal(&self, from: u64, upto: u64, generation: u64) -> Option<Vec<u8>> {
        let raw = read_wal(&self.root_dir.join("l0.wal"), from, upto).ok()?;
        // The writer replaces the manifest first, so an unchanged one means the same WAL.
        let same = Self::read_manifest(&self.root_dir).ok()?.generation == generation
            && self.shm_reader.as_ref()?.is_still(&self.root_dir.join("state.shm"));
        (same && raw.len() as u64 == upto - from).then_some(raw)
    }

    fn store_wal_snapshot(&self, cur: &EngineSnapshot, new_off: u64, tombstone_ids: &[u64]) {
        if cfg!(target_family = "wasm") {
            self.snap.store(Arc::new(EngineSnapshot {
                generation: cur.generation,
                wal_offset: new_off,
                wal_damaged: false,
                wal_unpublished: false,
                manifest_segments: Vec::new(),
                segments: Vec::new(),
                tombstones: Vec::new(),
                l0: Arc::new(cur.l0.newest()),
                meta: cur.meta.clone(),
            }));
            return;
        }
        let mut next_ts: Vec<SegmentTombstones> = Vec::with_capacity(cur.tombstones.len());
        let mut any_changed = false;
        for (seg, existing) in cur.segments.iter().zip(&cur.tombstones) {
            let mut added: Vec<u32> = Vec::new();
            for &id in tombstone_ids {
                if let Some(internal) = seg.find_internal_id_by_ext_id(id) {
                    if !existing.contains(internal) {
                        added.push(internal);
                    }
                }
            }
            if let Some(updated) = existing.with_added(&added) {
                any_changed = true;
                next_ts.push(updated);
            } else {
                next_ts.push(existing.clone());
            }
        }
        let next_meta =
            if any_changed { aggregate_meta(&cur.segments, &next_ts) } else { cur.meta.clone() };
        self.snap.store(Arc::new(EngineSnapshot {
            generation: cur.generation,
            wal_offset: new_off,
            wal_damaged: false,
            wal_unpublished: false,
            manifest_segments: cur.manifest_segments.clone(),
            segments: cur.segments.clone(),
            tombstones: next_ts,
            // In one step with the documents that this hides in segments.
            l0: Arc::new(cur.l0.newest()),
            meta: next_meta,
        }));
    }

    fn ensure_writable(&self) -> std::io::Result<()> {
        if self.read_only_bundle || !HAS_MEMORY {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "bundle index is read-only",
            ));
        }
        if cfg!(target_family = "wasm") {
            return Ok(());
        }
        if self.shm_reader.is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "cannot write to a read_only_live TalonEngine handle; send writes to the writer/daemon",
            ));
        }
        if self.maintenance.is_closing() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "this index was closed or deleted",
            ));
        }
        if self.half_published.load(Ordering::Acquire) {
            return Err(std::io::Error::other(
                "saving a new set of segments failed halfway; reopen the index to write to it",
            ));
        }
        Ok(())
    }

    fn publish_wal_mutation(&self, cur: &EngineSnapshot, new_off: u64, tombstone_ids: &[u64]) {
        self.store_wal_snapshot(cur, new_off, tombstone_ids);
        #[cfg(not(target_family = "wasm"))]
        if let Some(ref shm) = self.shm_writer {
            shm.publish_wal_offset(new_off);
        }
    }

    pub fn upsert_live(&self, doc: DocInput) -> std::io::Result<()> {
        self.upsert_batch_live(vec![doc]).map(|_| ())
    }

    /// Atomically append a batch of upserts under one lock and one WAL/SHM publish.
    /// Past 32,768 docs or 32 MiB of WAL, a background thread moves L0 to a new segment. A huge batch
    /// becomes a segment right away.
    pub fn upsert_batch_live(&self, docs: Vec<DocInput>) -> std::io::Result<usize> {
        self.write_batch_live(docs, &[])
    }

    /// As [`upsert_batch_live`](Self::upsert_batch_live), and deletes the documents `gone`, none of which is in
    /// `docs`. It fails as a whole, except that a batch of [`HUGE_BATCH_DOCS`] or more can be there without the
    /// deletes.
    pub fn write_batch_live(&self, docs: Vec<DocInput>, gone: &[u64]) -> std::io::Result<usize> {
        self.ensure_writable()?;
        if docs.is_empty() {
            self.delete_batch_live(gone)?;
            return Ok(0);
        }
        if docs.len() >= HUGE_BATCH_DOCS && !cfg!(target_family = "wasm") {
            let count = self.upsert(docs)?;
            self.delete_batch_live(gone)?;
            return Ok(count);
        }
        self.make_room()?;
        let _w = self.write_lock.lock();
        self.check_key_collisions(&docs)?;
        let count = self.write_batch_locked(docs, gone)?;
        self.sync_note_deleted(gone);
        Ok(count)
    }

    fn upsert_batch_locked(&self, docs: Vec<DocInput>) -> std::io::Result<usize> {
        self.write_batch_locked(docs, &[])
    }

    fn write_batch_locked(&self, docs: Vec<DocInput>, gone: &[u64]) -> std::io::Result<usize> {
        if !HAS_MEMORY {
            return self.ensure_writable().map(|()| 0);
        }
        let cur = self.snap.load();
        let mut ids: Vec<u64> = docs.iter().map(|d| d.id).collect();
        let count = docs.len();
        let priv_docs: Option<Vec<DocInput>> = self
            .private
            .as_ref()
            .map(|_| docs.iter().map(|d| self.mapper.doc_with_private(d)).collect());
        // Write primary first so upserted documents are always present in primary before `private/`
        // can return them, and a failed primary write never commits into `private/`.
        let new_off = cur.l0.insert_batch(docs, gone, &self.schema, || self.before_write())?;
        ids.extend(gone);
        self.publish_wal_mutation(&cur, new_off, &ids);
        if let (Some(priv_eng), Some(priv_docs)) = (&self.private, priv_docs) {
            if let Err(e) = priv_eng.load().write_batch_live(priv_docs, gone) {
                self.half_published.store(true, Ordering::Release);
                return Err(e);
            }
            self.record_private_sync(cur.generation, new_off);
        }
        self.flush_soon_if_full();
        self.merge_soon_if_dirty_large();
        self.sync_note_written(&ids[..count]);
        Ok(count)
    }

    pub fn delete_live(&self, doc_id: u64) -> std::io::Result<()> {
        self.delete_batch_live(&[doc_id]).map(|_| ())
    }

    /// Atomically delete a batch of document IDs under one WAL flush and one SHM publish.
    pub fn delete_batch_live(&self, doc_ids: &[u64]) -> std::io::Result<usize> {
        self.ensure_writable()?;
        if doc_ids.is_empty() {
            return Ok(0);
        }
        self.make_room()?;
        let _w = self.write_lock.lock();
        self.delete_batch_locked(doc_ids)?;
        self.sync_note_deleted(doc_ids);
        Ok(doc_ids.len())
    }

    fn delete_batch_locked(&self, doc_ids: &[u64]) -> std::io::Result<usize> {
        self.before_write()?;
        let cur = self.snap.load();
        // Delete from `private/` before primary: primary stays the commit point, so a
        // failed delete leaves the document readable (and rollback callers whole). The
        // stamp still names the pre-delete companion version, and pair verification
        // requires the companion snapshot to equal it, so readers fail closed on the
        // companion-only deletion until a reopen rebuilds `private/` from primary.
        if let Some(priv_eng) = &self.private {
            priv_eng.load().delete_batch_live(doc_ids)?;
        }
        let new_off = match cur.l0.delete_batch(doc_ids) {
            Ok(off) => off,
            Err(e) => {
                if self.private.is_some() {
                    self.half_published.store(true, Ordering::Release);
                }
                return Err(e);
            }
        };
        self.publish_wal_mutation(&cur, new_off, doc_ids);
        self.record_private_sync(cur.generation, new_off);
        self.flush_soon_if_full();
        self.merge_soon_if_dirty_large();
        Ok(doc_ids.len())
    }

    /// Publishes a new set of segments, `built` among them, and `tail` in place of the memtable and WAL when given.
    /// The caller holds `write_lock`, and `cur` is the current snapshot.
    fn commit_generation_locked(
        &self,
        cur: &EngineSnapshot,
        mut next: NextSegments,
        built: &mut Built,
        tail: Option<Tail>,
    ) -> std::io::Result<()> {
        self.ensure_writable()?;
        self.crash_point("before the manifest", Some(cur));
        let generation = cur.generation + 1;
        let meta = aggregate_meta(&next.segments, &next.tombstones);
        // An empty WAL has no scores to keep, so its next documents use the new averages.
        let (next_l0, next_len) =
            tail.as_ref().map_or((&*cur.l0, cur.wal_offset), |t| (&t.l0, t.len));
        let wal_avgdl = if next_len == 0 { meta.avgdl() } else { next_l0.wal_avgdl() };
        // The chain head before this publish is the manifest on disk (generation `cur`'s, held
        // by the writer lock). Its read must succeed and verify first: publishing over a head
        // that cannot be read would silently chain from 0 and rename over the evidence.
        let prev_hash = Self::read_manifest(&self.root_dir)?.hash;
        let written = Self::write_manifest_atomic(
            &self.root_dir,
            &EngineManifest {
                generation,
                segments: next.entries.clone(),
                next_seg_id: self.maintenance.next_seg_id.load(Ordering::Relaxed),
                wal_avgdl: Some(wal_avgdl),
                complete: self.complete.lock().clone(),
                id_key: self.mapper.id_key(),
                private_companion: self.private_companion,
                prev_hash: 0,
                hash: 0,
            },
            prev_hash,
        );
        if let Err(e) = written {
            // The new manifest may be in place all the same, if only the sync after it failed.
            if !Self::read_manifest(&self.root_dir).is_ok_and(|m| m.generation != generation) {
                built.keep();
                next.written.keep();
                self.half_published.store(true, Ordering::Release);
            }
            return Err(e);
        }
        self.complete_is_unsure.store(false, Ordering::Relaxed);
        built.keep();
        next.written.keep();
        self.crash_point("after the manifest", Some(cur));
        // After a crash here, replaying the old WAL over the new segments gives the same documents.
        let (l0, wal_offset) = if let Some(t) = tail {
            let (l0, len) = self
                .replace_wal(&cur.l0, t)
                .inspect_err(|_| self.half_published.store(true, Ordering::Release))?;
            (Arc::new(l0), len)
        } else {
            (Arc::clone(&cur.l0), cur.wal_offset)
        };
        if wal_offset == 0 {
            l0.set_avgdl(wal_avgdl);
        }
        self.snap.store(Arc::new(EngineSnapshot {
            generation,
            wal_offset,
            wal_damaged: false,
            wal_unpublished: false,
            manifest_segments: next.entries,
            segments: next.segments,
            tombstones: next.tombstones,
            l0,
            meta,
        }));
        self.crash_point("after the log", None);
        if let Some(ref shm) = self.shm_writer {
            shm.publish(generation, wal_offset);
        }
        for f in next.obsolete_files {
            let _ = fs::remove_file(f);
        }
        for d in next.obsolete_dirs {
            remove_segment_dir(&d);
        }
        Ok(())
    }

    /// The newest dictionary learned from a full sample of documents, else the newest one, and which
    /// of the two it is.
    fn newest_docstore_dict(&self, cur: &EngineSnapshot) -> Option<(PathBuf, bool)> {
        let sample = DICT_SAMPLE_BLOCKS * segment::DOC_STORE_BLOCK_SIZE;
        let mut newest = None;
        for (entry, seg) in cur.manifest_segments.iter().zip(&cur.segments).rev() {
            let is_full = seg.meta.doc_count as usize >= sample;
            if newest.is_some() && !is_full {
                continue;
            }
            let p = self.root_dir.join(&entry.name).join("docstore.dict");
            // A new segment would keep a damaged one as if it were right.
            if seg.has_right_docstore_dict() {
                if is_full {
                    return Some((p, true));
                }
                newest = Some((p, false));
            }
        }
        newest
    }

    fn persist_kept_tombstone(
        &self,
        next_gen: u64,
        entry: &ManifestSegment,
        ts: &SegmentTombstones,
        next: &mut NextSegments,
    ) -> std::io::Result<Option<String>> {
        if !ts.is_dirty() {
            if let Some(ref existing) = entry.tombstone_file {
                if !ts.is_empty() {
                    return Ok(Some(existing.clone()));
                }
            }
        }
        if let Some(ref old_tf) = entry.tombstone_file {
            next.obsolete_files.push(self.root_dir.join(old_tf));
        }
        if ts.is_empty() {
            return Ok(None);
        }
        let tf_name = format!("tomb_{next_gen}_{}.roar", entry.name);
        let bm = ts.to_roaring();
        next.write_tombstones(self, &tf_name, &bm)?;
        Ok(Some(tf_name))
    }

    /// Directly build and atomically publish a new immutable sorted L1 segment from `docs`
    /// without writing `l0.wal` or populating the L0 memtable (15×–40× faster bulk/CDC backfill).
    pub fn ingest_segment_from_docs(
        &self,
        docs: &[DocInput],
        num_threads: usize,
    ) -> std::io::Result<SegmentMeta> {
        self.ensure_writable()?;
        if docs.is_empty() {
            return Ok(self.meta());
        }
        self.make_room()?;
        // Leaves little for the flush under the write lock.
        self.flush_l0(num_threads)?;
        let _w = self.write_lock.lock();
        let sorted = self.check_key_collisions(docs)?;
        self.ingest_segment_locked(docs, num_threads, sorted)
    }

    fn ingest_segment_locked(
        &self,
        docs: &[DocInput],
        num_threads: usize,
        sorted: Option<Vec<(u64, u32)>>,
    ) -> std::io::Result<SegmentMeta> {
        self.ensure_writable()?;
        if !self.snap.load().l0.is_empty() || self.snap.load().wal_offset > 0 {
            self.flush_l0_locked(num_threads)?;
        }
        let cur = self.snap.load();
        let next_gen = cur.generation + 1;
        let mut built = self.build_segment(&cur, docs, num_threads)?;
        let (seg_name, new_seg) = built.segments[0].clone();
        let meta = new_seg.meta.clone();

        let ids = sorted.unwrap_or_else(|| crate::ingest::sorted_ids(docs));
        let batch_min = ids.first().map_or(u64::MAX, |&(id, _)| id);
        let batch_max = ids.last().map_or(0, |&(id, _)| id);
        let drop_empty_only = cur.segments.len() == 1 && cur.segments[0].meta.doc_count == 0;
        let mut next = NextSegments::with_capacity(cur.segments.len() + 1);

        cur.check_ids()?;
        let replaced: Vec<Vec<u32>> = cur
            .segments
            .par_iter()
            .map(|seg| {
                let mut held = Vec::new();
                seg.find_sorted(&ids, |_, internal| held.push(internal));
                held
            })
            .collect();

        for (((entry, seg), existing_ts), replaced) in
            cur.manifest_segments.iter().zip(&cur.segments).zip(&cur.tombstones).zip(&replaced)
        {
            if drop_empty_only {
                next.retire(self, entry);
                continue;
            }
            // Skip tombstone scan completely when batch ID range is disjoint from this segment!
            let ranges_overlap = seg.meta.doc_count > 0
                && batch_min <= seg.max_ext_id
                && batch_max >= seg.min_ext_id;
            let mut changed = false;
            let mut bm = if ranges_overlap {
                existing_ts.to_roaring().into_owned()
            } else {
                RoaringBitmap::new()
            };
            if ranges_overlap {
                for &internal in replaced {
                    changed |= bm.insert(internal);
                }
            }
            let (ts_next, tf_name) = if !ranges_overlap {
                (existing_ts.clone(), entry.tombstone_file.clone())
            } else if bm.is_empty() {
                (existing_ts.clone(), None)
            } else if changed || entry.tombstone_file.is_none() {
                let tf = format!("tomb_{next_gen}_{}.roar", entry.name);
                next.write_tombstones(self, &tf, &bm)?;
                if let Some(ref old_tf) = entry.tombstone_file {
                    next.obsolete_files.push(self.root_dir.join(old_tf));
                }
                (SegmentTombstones::from_bitmap(bm), Some(tf))
            } else {
                (existing_ts.clone(), entry.tombstone_file.clone())
            };
            next.push(entry.name.clone(), tf_name, Arc::clone(seg), ts_next);
        }

        next.push(seg_name, None, new_seg, SegmentTombstones::empty());
        self.before_write()?;
        self.commit_generation_locked(&cur, next, &mut built, None)?;
        if let Some(priv_eng) = &self.private {
            let priv_docs: Vec<DocInput> =
                docs.iter().map(|d| self.mapper.doc_with_private(d)).collect();
            if let Err(e) = priv_eng.load().ingest_segment_from_docs(&priv_docs, num_threads) {
                self.half_published.store(true, Ordering::Release);
                return Err(e);
            }
            let after = self.snap.load();
            self.record_private_sync(after.generation, after.wal_offset);
        }
        self.merge_soon_if_dirty_large();
        self.sync_note_written(docs.iter().map(|d| &d.id));
        Ok(meta)
    }

    /// Returns the current companion full-view engine, reopening it on `open_read_only_live`
    /// handles if a writer restarted or rebuilt `private/` (replacing `private/state.shm`).
    pub(crate) fn private_engine(&self) -> std::io::Result<Option<Arc<TalonEngine>>> {
        let Some(slot) = &self.private else {
            return Ok(None);
        };
        if self.half_published.load(Ordering::Acquire) {
            return Err(std::io::Error::other(
                "private index is out of sync after a failed write; reopen the index to rebuild it",
            ));
        }
        let cur = slot.load_full();
        let priv_shm = self.root_dir.join("private").join("state.shm");
        let replaced = self.shm_reader.is_some()
            && !self.root_dir.as_os_str().is_empty()
            && cur.shm_reader.as_ref().is_some_and(|s| s.is_replaced() || !s.is_still(&priv_shm));
        if !replaced {
            return Ok(Some(cur));
        }
        // Only reopen `private/` when the primary index itself was not replaced.
        let primary_shm = self.root_dir.join("state.shm");
        if self.shm_reader.as_ref().is_some_and(|s| s.is_replaced() || !s.is_still(&primary_shm)) {
            return Ok(Some(cur));
        }
        let _guard = self.write_lock.lock();
        let cur = slot.load_full();
        let still_replaced =
            cur.shm_reader.as_ref().is_some_and(|s| s.is_replaced() || !s.is_still(&priv_shm));
        if !still_replaced {
            return Ok(Some(cur));
        }
        let priv_dir = self.root_dir.join("private");
        if !priv_dir.join("manifest.json").exists() || !priv_shm.exists() {
            return Ok(Some(cur));
        }
        match TalonEngine::open_read_only_live(&priv_dir) {
            Ok(fresh) => {
                let fresh = Arc::new(fresh);
                slot.store(Arc::clone(&fresh));
                Ok(Some(fresh))
            }
            Err(e) if is_damaged(&e) => Err(e),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => {
                Ok(Some(cur))
            }
            Err(e) => Err(e),
        }
    }

    /// Hydrates `hit.doc` from `snap` while enforcing `req`'s byte budget (`Deadline::most_bytes`),
    /// timeout, and `req.only_doc` filter — charging only the hydrated stored-document bytes so
    /// snippets/titles/explanations already charged by the companion pass are not double-counted,
    /// and allowing the very first hit of an empty answer (`allow_first`) to exceed the limit.
    pub(crate) fn hydrate_private_hits_in(
        snap: &EngineSnapshot,
        hits: &mut [SearchHit],
        req: &SearchRequest,
        clock: &crate::clock::Clock,
        allow_first: bool,
    ) -> std::io::Result<()> {
        Self::hydrate_private_with_groups_in(snap, hits, None, req, clock, allow_first)
    }

    fn hydrate_private_with_groups_in(
        snap: &EngineSnapshot,
        hits: &mut [SearchHit],
        mut groups: Option<&mut [HitGroup]>,
        req: &SearchRequest,
        clock: &crate::clock::Clock,
        allow_first: bool,
    ) -> std::io::Result<()> {
        struct HydrateSlot {
            place: Option<(usize, u32)>,
            hit: usize,
            sub: Option<usize>,
        }
        if hits.is_empty() || !req.include_docs {
            return Ok(());
        }
        let ticks = crate::clock::Ticks::new(clock);
        let mut order: Vec<HydrateSlot> = Vec::with_capacity(hits.len());
        let find_place = |id: u64| {
            if snap.l0.get_doc(id).is_some() {
                None
            } else {
                Self::find_in_segments(snap, id)
            }
        };
        for (i, hit) in hits.iter().enumerate() {
            if req.only_doc.is_none_or(|only| hit.id == only) {
                order.push(HydrateSlot { place: find_place(hit.id), hit: i, sub: None });
            }
            if let Some(group) = groups.as_deref().and_then(|g| g.get(i)) {
                for (j, sub) in group.group_hits.iter().enumerate() {
                    if req.only_doc.is_none_or(|only| sub.id == only) {
                        order.push(HydrateSlot { place: find_place(sub.id), hit: i, sub: Some(j) });
                    }
                }
            }
        }
        // Sort segment reads by (seg_idx, internal_id) so each zstd block is unpacked once.
        crate::sort::unstable_by(&mut order, |a, b| a.place.cmp(&b.place));
        for (pos, slot) in order.into_iter().enumerate() {
            let is_first = allow_first && pos == 0;
            if !is_first {
                clock.check_room();
            }
            ticks.look();
            let target = match slot.sub {
                None => &mut hits[slot.hit],
                Some(j) => &mut groups.as_deref_mut().unwrap()[slot.hit].group_hits[j],
            };
            let hydrated = match slot.place {
                None => snap.l0.get_doc(target.id),
                Some((seg, internal)) => Some(snap.segments[seg].get_doc_by_internal_id(internal)?),
            };
            // Never expose a primary document that no longer satisfies the caller's filter (e.g.
            // an ID concurrently reassigned to another customer between companion search and
            // primary hydration).
            target.doc =
                hydrated.filter(|doc| req.filter.is_empty() || req.filter.matches_doc(doc));
            clock.takes_doc(|| target.doc.as_ref().map_or(0, doc::doc_text_bytes), is_first);
        }
        Ok(())
    }

    /// The primary `(generation, wal_offset)` the companion has confirmed it includes.
    ///
    /// A writer validates its own snapshots with its confirmed in-memory stamp: when the
    /// `private/primary.sync` write fails (its error is ignored at the call site), the disk
    /// stamp stays stale and must not make the writer reject its own completed writes.
    /// Other processes have only the disk stamp, which the writer republishes on the next
    /// successful record/`sync_wal`. In-memory indexes have only the in-memory stamp.
    /// [`Covered::Contended`] when the in-memory stamp lock is held by a concurrent sync:
    /// the caller must treat this attempt as unverified instead of blocking past its
    /// deadline on a disk sync.
    fn private_covered_version(&self) -> Covered {
        let in_memory = || self.private_synced.try_lock().map(|v| *v);
        if self.shm_writer.is_some() {
            return match in_memory() {
                Some(stamp) => Covered::Stamp(stamp),
                None => Covered::Contended,
            };
        }
        if self.root_dir.as_os_str().is_empty() {
            match in_memory() {
                Some(stamp) => Covered::Stamp(stamp),
                None => Covered::Contended,
            }
        } else {
            match read_private_sync(&self.root_dir.join("private")) {
                Some(v) => Covered::Stamp(Some(v)),
                None => match in_memory() {
                    Some(stamp) => Covered::Stamp(stamp),
                    None => Covered::Contended,
                },
            }
        }
    }

    /// Whether `priv_snap` demonstrably includes everything the companion had published when
    /// the covered stamp was read. For a live-reader companion that means its snapshot matches
    /// the versions its `state.shm` publishes (the reader-side revalidation `load_at_one_moment`
    /// applies per index), undamaged, and its version is exactly the companion version the
    /// stamp evidences (a legacy stamp without one falls back to the SHM check alone). For
    /// the writer's own companion handle the ordering is in-process: the companion snapshot
    /// is stored before `record_private_sync` advances the stamp, so a snapshot loaded after
    /// the stamp was read includes it.
    fn private_snap_covers(
        priv_eng: &TalonEngine,
        priv_snap: &EngineSnapshot,
        stamp: Option<PrivateStamp>,
    ) -> bool {
        match &priv_eng.shm_reader {
            Some(shm) => {
                !priv_snap.wal_damaged
                    && !priv_snap.wal_unpublished
                    && (priv_snap.generation, priv_snap.wal_offset) == shm.snapshot_versions()
                    && stamp
                        .and_then(|s| s.companion)
                        .is_none_or(|c| c == (priv_snap.generation, priv_snap.wal_offset))
            }
            // Writer-side: the in-process ordering argument covers writes that record
            // the stamp, but a companion-only step (a delete whose primary append has
            // not landed) advances the companion past the stamp — require equality
            // there too whenever the stamp carries companion evidence.
            None => stamp
                .and_then(|s| s.companion)
                .is_none_or(|c| c == (priv_snap.generation, priv_snap.wal_offset)),
        }
    }

    /// Whether the covered stamp positively evidences `primary`: the primary version is
    /// exactly what the companion has confirmed it includes. Equality, not ordering: an
    /// older primary means this handle's refresh failed to load what the stamp covers, and
    /// a newer primary is a write the companion has not confirmed yet. An absent stamp
    /// passes only for an in-memory index (no write recorded yet, nothing to cover); on
    /// disk it means the companion has not published a completed pair (e.g. still
    /// rebuilding), so pinning must not accept.
    fn pair_stamp_ok(&self, covered: Option<PrivateStamp>, primary: &EngineSnapshot) -> bool {
        match covered {
            // A legacy stamp carries no companion evidence, so it cannot positively
            // evidence a pair: a disk-backed read waits for a writer to validate or
            // rebuild the companion (which rewrites the stamp with evidence).
            Some(stamp) => {
                stamp.companion.is_some()
                    && (primary.generation, primary.wal_offset) == stamp.primary
            }
            None => self.root_dir.as_os_str().is_empty(),
        }
    }

    /// Whether `primary`'s content is what its `(generation, wal_offset)` labels claim. A
    /// live reader's labels come from `state.shm` even when the content was loaded from a
    /// newer manifest the writer has not published yet (`load_reader_snapshot`), so for
    /// readers the manifest generation on disk must match the label, and the snapshot must
    /// also match the versions its own `state.shm` currently publishes: a snapshot retained
    /// after a failed refresh lags them even when a stale stamp still equals it. A damaged
    /// WAL prefix never proves coverage.
    /// Reads this index's manifest, reusing the hash verification when the on-disk bytes
    /// are byte-identical to the ones this engine last verified. Changed bytes (including
    /// same-generation amendments) always verify before use.
    fn read_verified_manifest(&self) -> std::io::Result<EngineManifest> {
        let raw = own_file::read_regular(&self.root_dir.join("manifest.json"))?;
        if self.verified_manifest.lock().as_deref() == Some(raw.as_slice()) {
            return EngineManifest::parse(&self.root_dir, &raw);
        }
        let manifest = EngineManifest::read(&self.root_dir, &raw)?;
        remember_verified_manifest(&self.verified_manifest, &raw);
        Ok(manifest)
    }

    fn primary_provenance_ok(&self, primary: &EngineSnapshot) -> std::io::Result<bool> {
        if primary.wal_damaged || primary.wal_unpublished {
            return Ok(false);
        }
        if let Some(shm) = &self.shm_reader {
            // A damaged manifest propagates as the damage itself, not as a retryable
            // "changed" verdict that would hide the generation-specific diagnostic.
            match self.read_verified_manifest() {
                Ok(m) => Ok((primary.generation, primary.wal_offset) == shm.snapshot_versions()
                    && m.generation == primary.generation),
                Err(e) if is_damaged(&e) => Err(e),
                Err(_) => Ok(false),
            }
        } else {
            Ok(true)
        }
    }

    /// Whether this handle's index directory was replaced (or this private companion's was):
    /// the snapshots this handle retains no longer correspond to the paths they would
    /// validate against, exactly the freeze `is_replaced`/`is_still` checks refresh uses.
    fn pair_detached(&self, priv_eng: &Arc<TalonEngine>) -> bool {
        self.is_detached() || priv_eng.is_detached()
    }

    fn is_detached(&self) -> bool {
        (self.shm_reader.as_ref())
            .is_some_and(|s| s.is_replaced() || !s.is_still(&self.root_dir.join("state.shm")))
    }

    /// A replacement directory has its own versions. Check the original mappings instead.
    /// A later write to either index can invalidate the customer's access to a cached hit.
    fn detached_pair(
        &self,
        priv_eng: &TalonEngine,
    ) -> Option<(Arc<EngineSnapshot>, Arc<EngineSnapshot>)> {
        let shm = self.shm_reader.as_ref()?;
        if !self.is_detached() {
            return None;
        }
        let (private, primary) = self.pinned_private_pair.lock().clone()?;
        if shm.snapshot_versions() != (primary.generation, primary.wal_offset)
            || priv_eng.shm_reader.as_ref()?.snapshot_versions()
                != (private.generation, private.wal_offset)
        {
            return None;
        }
        Some((private, primary))
    }

    /// Identity of the index directories this handle opened (device + inode of the primary
    /// root and the companion root), where the platform exposes it. A directory replaced
    /// mid-capture changes it, so a pair verified against the replacement's stamp/manifest
    /// is never cached.
    fn pair_identity(&self, priv_eng: &Arc<TalonEngine>) -> Option<(u64, u64, u64, u64)> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let root = fs::metadata(&self.root_dir).ok()?;
            let priv_root = fs::metadata(&priv_eng.root_dir).ok()?;
            Some((root.dev(), root.ino(), priv_root.dev(), priv_root.ino()))
        }
        #[cfg(not(unix))]
        {
            let _ = priv_eng;
            None
        }
    }

    /// Pins a `(private, primary)` snapshot pair from the same completed write, without
    /// waiting on any writer.
    ///
    /// Writer publish order is primary first, companion second (`write_batch_locked`,
    /// `ingest_segment_locked`), with `private_covered_version` advancing only after the
    /// companion has incorporated the write (`record_private_sync` / `advance_private_sync`).
    /// So the stamp is a seqlock version for the pair: read it, load both snapshots, read it
    /// again. A candidate pair is accepted only if the stamp did not move, it positively
    /// covers the primary snapshot (`pair_stamp_ok`), the private snapshot includes the
    /// stamp (`private_snap_covers`), the primary's provenance checks out
    /// (`primary_provenance_ok`), and the index directory identity is unchanged across
    /// the capture (`pair_identity`, rechecked before caching). A few immediate attempts absorb a write completing
    /// mid-capture; the request clock is checked between attempts, so an expired deadline
    /// returns the usual timeout error. If no attempt verifies, an attached index fails
    /// closed, with `ResourceBusy` unless another try cannot help. A previous search may predate a completed ownership change. Only a reader
    /// detached from its primary directory may reuse an unchanged pair.
    /// The stamp and both `state.shm` files are on disk, so this holds for cross-process
    /// live readers, not just in-process handles. A search of several indexes pins one pair
    /// of each.
    pub(crate) fn pin_private_pair(
        &self,
        priv_eng: &Arc<TalonEngine>,
        clock: &crate::clock::Clock,
    ) -> std::io::Result<(Arc<EngineSnapshot>, Arc<EngineSnapshot>)> {
        let ticks = crate::clock::Ticks::new(clock);
        let busy = |why: &str| std::io::Error::new(ErrorKind::ResourceBusy, why);
        let changed =
            || busy("private index changed while pinning a consistent snapshot; retry the search");
        let left_by_writer = || {
            std::io::Error::other(
                "a program stopped while it was writing to the private index; open the index for writing once, and then retry the search",
            )
        };
        let detached = || {
            if self.is_detached() {
                // A server does so by itself.
                return busy("the index was replaced after it was opened; open it again and retry the search");
            }
            let is_left = EngineCore::has_writer(&self.root_dir).is_ok_and(|has| !has)
                // Asked after that, as the writer can have been done just before. A rebuild writes both.
                && ["manifest.json", "state.shm"]
                    .iter()
                    .any(|name| !self.root_dir.join("private").join(name).exists());
            if is_left {
                left_by_writer()
            } else {
                changed()
            }
        };
        // What another try does not change.
        let mut lasting = None;
        let mut has_writer = Ok(true);
        // Detached (directory replaced): only a previously verified pair may be served,
        // and the clock is still honored first. With none retained, fail closed.
        if self.pair_detached(priv_eng) {
            ticks.look();
            return self.detached_pair(priv_eng).ok_or_else(detached);
        }
        let identity = self.pair_identity(priv_eng);
        for attempt in 0..3 {
            ticks.look();
            if attempt == 2 && self.shm_reader.is_some() {
                // Asked before the last try, so that a write which ended meanwhile is seen by it.
                has_writer = EngineCore::has_writer(&self.root_dir);
            }
            if self.pair_detached(priv_eng) {
                return self.detached_pair(priv_eng).ok_or_else(detached);
            }
            let covered = self.private_covered_version();
            priv_eng.maybe_refresh_reader()?;
            let priv_snap = priv_eng.snap.load_full();
            self.maybe_refresh_reader()?;
            let primary = self.snap.load_full();
            // Identity is rechecked after the loads, before caching: a directory replaced
            // mid-capture invalidates stamp/manifest evidence read along the way.
            let identity_same = identity.is_none() || self.pair_identity(priv_eng) == identity;
            let (stamp_ok, covered_stamp) = match covered {
                Covered::Stamp(stamp) => (self.pair_stamp_ok(stamp, &primary), stamp),
                Covered::Contended => (false, None),
            };
            if identity_same
                && covered == self.private_covered_version()
                && stamp_ok
                && Self::private_snap_covers(priv_eng, &priv_snap, covered_stamp)
                && self.primary_provenance_ok(&primary)?
            {
                let pair = (priv_snap, primary);
                if self.shm_reader.is_some() {
                    *self.pinned_private_pair.lock() = Some(pair.clone());
                }
                return Ok(pair);
            }
            lasting = if primary.wal_damaged {
                let why = "l0.wal is damaged, so its newest documents are missing; restore a backup, or open the index for writing to go on without them";
                Some(crate::checked::Damaged::new(why.to_owned()).into())
            } else if priv_snap.wal_damaged {
                let why = "private/l0.wal is damaged; open the index for writing once, which builds the private index again from the stored documents, and then retry the search";
                Some(crate::checked::Damaged::new(why.to_owned()).into())
            } else if covered_stamp.is_some_and(|stamp| stamp.companion.is_none()) {
                Some(std::io::Error::other(
                    "the private index was last written by an earlier version; open the index for writing once, and then retry the search",
                ))
            } else {
                None
            };
            std::thread::yield_now();
        }
        ticks.look();
        Err(lasting.or_else(|| self.unreadable_for_pair(&ticks)).unwrap_or_else(
            || match has_writer {
                Ok(true) => changed(),
                Ok(false) => left_by_writer(),
                // There can be one, so another try can help.
                Err(e) => busy(&format!("{}; {e}", changed())),
            },
        ))
    }

    /// An error when a live reader cannot open one of the files that the newest private and primary
    /// snapshots are read from, or that tell whether they belong together.
    fn unreadable_for_pair(&self, ticks: &crate::clock::Ticks<'_>) -> Option<std::io::Error> {
        self.shm_reader.as_ref()?;
        let mut files = vec![PathBuf::from("private").join(PRIVATE_SYNC_FILE)];
        for part in ["", "private"].map(Path::new) {
            files.extend(["manifest.json", "l0.wal"].map(|name| part.join(name)));
            let manifest = Self::read_manifest(&self.root_dir.join(part));
            for segment in manifest.into_iter().flat_map(|manifest| manifest.segments) {
                files.extend(segment.tombstone_file.iter().map(|name| part.join(name)));
                let dir = part.join(&segment.name);
                files.extend(segment::SEGMENT_FILES.iter().map(|name| dir.join(name)));
            }
        }
        files.into_iter().find_map(|name| {
            // An index can have many.
            ticks.look();
            let e = own_file::open_read_regular(&self.root_dir.join(&name)).err()?;
            // The writer replaces these files, and a missing one is not refused.
            (e.kind() != ErrorKind::NotFound).then(|| {
                std::io::Error::other(format!(
                    "{} cannot be read, and this search needs it: {e}",
                    name.display()
                ))
            })
        })
    }

    /// An error when it needs a stored document that cannot be read: for a snippet, `include_docs` or a
    /// text ID. Other searches are not affected.
    pub fn search(&self, req: &SearchRequest) -> std::io::Result<SearchResponse> {
        self.schema.check_customer_filter(&req.filter)?;
        whole(|| {
            if let Some(found) = self.search_private(req, false)? {
                return Ok(found);
            }
            self.maybe_refresh_reader()?;
            let s = self.snap.load();
            let keys = self.mapper.has_string_ids();
            let mut resp =
                execute_search_multi(s.segments(), s.tombstones(), &s.l0, &self.schema, req, keys)?;
            resp.include_private = req.include_private;
            Ok(resp)
        })
    }

    /// The answer of the private index, when `req` asks for that and there is one. The time of the search
    /// starts before that is looked up, as it can be opened again.
    fn search_private(
        &self,
        req: &SearchRequest,
        unclamped: bool,
    ) -> std::io::Result<Option<SearchResponse>> {
        if !req.include_private {
            return Ok(None);
        }
        let clock = req.clock();
        crate::clock::Ticks::new(&clock).look();
        let Some(engine) = self.private_engine()? else { return Ok(None) };
        let (private, primary) = if req.include_docs {
            // Of one finished write, so that hits, scores and documents agree.
            self.pin_private_pair(&engine, &clock)?
        } else {
            engine.maybe_refresh_reader()?;
            let private = engine.snap.load_full();
            (Arc::clone(&private), private)
        };
        let keys = self.mapper.has_string_ids();
        let run = |req: &SearchRequest| {
            let EngineSnapshot { segments, tombstones, l0, .. } = &*private;
            let schema = &engine.schema;
            let found = query::execute_in_time(
                segments, tombstones, l0, schema, req, keys, unclamped, &clock,
            );
            self.crash_point("before private hydration", None);
            found
        };
        Self::run_private(&primary, req, &clock, run).map(Some)
    }

    /// Runs `req` on a private view with `run`, and takes the documents of its hits from `primary`, all in the
    /// time of `clock`, which `run` uses too.
    fn run_private(
        primary: &EngineSnapshot,
        req: &SearchRequest,
        clock: &crate::clock::Clock,
        run: impl FnOnce(&SearchRequest) -> std::io::Result<SearchResponse>,
    ) -> std::io::Result<SearchResponse> {
        let allow_first = clock.used_bytes() == 0;
        let mut found = if req.include_docs {
            run(&SearchRequest { include_docs: false, ..req.clone() })?
        } else {
            // As it is: a filter can hold many thousand customers, which would be copied for each search.
            run(req)?
        };
        Self::hydrate_private_with_groups_in(
            primary,
            &mut found.hits,
            found.groups.as_deref_mut().map(Vec::as_mut_slice),
            req,
            clock,
            allow_first,
        )?;
        // A search that finds nothing can come here without a look.
        crate::clock::Ticks::new(clock).look();
        found.include_private = true;
        Ok(found)
    }

    /// Searches the index as it is now, any number of times, also from several threads. All answers come
    /// from one moment, and a live reader looks for new documents once, not for each search.
    pub fn search_now(
        &self,
    ) -> std::io::Result<impl Fn(&SearchRequest) -> std::io::Result<SearchResponse> + Sync + '_>
    {
        self.search_now_within(None)
    }

    /// As [`search_now`](Self::search_now), and fails with a timeout when `deadline`, that of the whole request,
    /// is over before the index could be looked at. Each search still has to get it in its own request.
    pub fn search_now_within(
        &self,
        deadline: Option<&Deadline>,
    ) -> std::io::Result<impl Fn(&SearchRequest) -> std::io::Result<SearchResponse> + Sync + '_>
    {
        let state = self.state_within(deadline)?;
        let keys = self.mapper.has_string_ids();
        Ok(move |req: &SearchRequest| {
            self.schema.check_customer_filter(&req.filter)?;
            whole(|| {
                if let Some((private, schema)) = state.private_for(req)? {
                    let clock = req.clock();
                    let run = |req: &SearchRequest| {
                        let EngineSnapshot { segments, tombstones, l0, .. } = &**private;
                        query::execute_in_time(
                            segments, tombstones, l0, schema, req, keys, false, &clock,
                        )
                    };
                    return Self::run_private(&state.primary, req, &clock, run);
                }
                let s = &state.primary;
                let mut resp = execute_search_multi(
                    &s.segments,
                    &s.tombstones,
                    &s.l0,
                    &self.schema,
                    req,
                    keys,
                )?;
                resp.include_private = req.include_private;
                Ok(resp)
            })
        })
    }

    /// Search without clamping `limit`/`offset` to HTTP/API DoS caps.
    pub fn search_unclamped(&self, req: &SearchRequest) -> std::io::Result<SearchResponse> {
        self.schema.check_customer_filter(&req.filter)?;
        whole(|| {
            if let Some(found) = self.search_private(req, true)? {
                return Ok(found);
            }
            self.maybe_refresh_reader()?;
            let s = self.snap.load();
            let mut resp = crate::query::execute_search_multi_unclamped(
                &s.segments,
                &s.tombstones,
                &s.l0,
                &self.schema,
                req,
                self.mapper.has_string_ids(),
            )?;
            resp.include_private = req.include_private;
            Ok(resp)
        })
    }

    /// Starts to read the hits of a search page by page, `limit` of them or all, without the limits of
    /// `search` and without the caller's string IDs. The pages after the first come from
    /// [`next_hits`](Self::next_hits), and all of them from the index as it is now. Until the last page
    /// or until it is dropped, a [`HitPages`] keeps this state of the index in memory and on disk.
    ///
    /// With `only_doc`, there is at most one hit, that document.
    pub fn first_hits(
        &self,
        req: SearchRequest,
        limit: Option<usize>,
    ) -> std::io::Result<(Vec<SearchHit>, Option<HitPages>)> {
        self.first_hits_in(self.state()?, req, limit)
    }

    /// As [`first_hits`](Self::first_hits), from a state of this index.
    pub fn first_hits_in(
        &self,
        state: IndexState,
        req: SearchRequest,
        limit: Option<usize>,
    ) -> std::io::Result<(Vec<SearchHit>, Option<HitPages>)> {
        self.schema.check_customer_filter(&req.filter)?;
        whole(|| HitPages::first(state, &self.schema, req, limit))
    }

    /// As [`first_hits_in`](Self::first_hits_in), all hits in the order of a key that is read from each hit and
    /// its document. Hits with equal keys stay in the order of the search.
    pub fn first_hits_by(
        &self,
        state: IndexState,
        req: SearchRequest,
        key: &dyn Fn(&SearchHit) -> String,
        descending: bool,
    ) -> std::io::Result<(Vec<SearchHit>, Option<HitPages>)> {
        self.schema.check_customer_filter(&req.filter)?;
        whole(|| HitPages::by_key(state, &self.schema, req, key, descending))
    }

    /// The index as it is now.
    pub fn state(&self) -> std::io::Result<IndexState> {
        self.state_within(None)
    }

    fn state_within(&self, deadline: Option<&Deadline>) -> std::io::Result<IndexState> {
        // It looks a few times at most, so without a deadline this needs no limit.
        let clock = crate::clock::Clock::new(Some(0), deadline);
        let mut pair = None;
        let mut unpaired = None;
        let private = match whole(|| {
            crate::clock::Ticks::new(&clock).look();
            let Some(engine) = self.private_engine()? else { return Ok(None) };
            match whole(|| self.pin_private_pair(&engine, &clock)) {
                Ok((private, primary)) => {
                    pair = Some(primary);
                    return Ok(Some((private, engine.schema.clone())));
                }
                Err(e) if is_search_timeout(&e) => return Err(e),
                Err(e) => {
                    unpaired = Some(match checked::known(&e) {
                        Some(why) => query::PrivateError::Damaged(why),
                        None => query::PrivateError::Unpaired(e.kind(), e.to_string()),
                    });
                }
            }
            // The other searches do not need a pair.
            engine.maybe_refresh_reader()?;
            Ok(Some((engine.snap.load_full(), engine.schema.clone())))
        }) {
            Ok(view) => Ok(view),
            Err(e) => {
                if let Some(why) = checked::known(&e) {
                    Err(query::PrivateError::Damaged(why))
                } else if self.half_published.load(Ordering::Acquire) {
                    Err(query::PrivateError::HalfPublished)
                } else {
                    return Err(e);
                }
            }
        };
        let primary = if let Some(primary) = pair {
            primary
        } else {
            whole(|| self.maybe_refresh_reader())?;
            self.snap.load_full()
        };
        Ok(IndexState { primary, private, unpaired })
    }

    /// Finds the IDs of all documents that `req` matches, `limit` of them at most when there is one. They
    /// are not ranked. Of `req`, only what decides which documents match counts: the query, its filter,
    /// excluded words and field weights, and `allow_typos`.
    pub fn search_ids(
        &self,
        req: &SearchRequest,
        limit: Option<u64>,
    ) -> std::io::Result<MatchingIds> {
        self.schema.check_customer_filter(&req.filter)?;
        let priv_eng = if req.include_private { self.private_engine()? } else { None };
        let target: &Self = priv_eng.as_deref().map_or(self, |p| p);
        whole(|| {
            target.maybe_refresh_reader()?;
            MatchingIds::find(target, req, limit)
        })
    }

    /// Like [`Self::search_ids`], returning matching IDs ranked by descending BM25F relevance
    /// together with a parallel `scores` array.
    pub fn search_ids_scored(
        &self,
        req: &SearchRequest,
        limit: Option<u64>,
    ) -> std::io::Result<MatchingIds> {
        self.schema.check_customer_filter(&req.filter)?;
        let priv_eng = if req.include_private { self.private_engine()? } else { None };
        let target: &Self = priv_eng.as_deref().map_or(self, |p| p);
        whole(|| {
            target.maybe_refresh_reader()?;
            MatchingIds::find_scored(target, req, limit)
        })
    }

    /// The hits after the last page, and how to read those after them, if there are more.
    pub fn next_hits(
        &self,
        pages: HitPages,
    ) -> std::io::Result<(Vec<SearchHit>, Option<HitPages>)> {
        whole(|| pages.next(&self.schema))
    }

    /// Completes the last word of a search while someone types it: `annual le` to `annual leave`.
    ///
    /// Only words, in that form, of documents that `filter` allows, those in most such documents
    /// first. The words before stay as typed and decide nothing. Nothing for fewer than two
    /// letters, after a space, and for a search that starts with `@field`.
    pub fn complete(&self, req: &CompleteRequest) -> std::io::Result<Completions> {
        self.schema.check_customer_filter(&req.filter)?;
        let priv_eng = if req.include_private { self.private_engine()? } else { None };
        let target: &Self = priv_eng.as_deref().map_or(self, |p| p);
        whole(|| {
            target.maybe_refresh_reader()?;
            let s = target.snap.load();
            let (schema, limit) = (&target.schema, req.limit.clamp(1, doc::MAX_COMPLETIONS));
            Ok(Completions {
                completions: query::complete(
                    &[query::Part::new(None, s.segments(), s.tombstones(), &s.l0, &req.clock())],
                    schema,
                    &req.q,
                    &req.filter,
                    limit,
                )?,
            })
        })
    }

    pub fn search_parsed(&self, query_str: &str, limit: usize) -> std::io::Result<SearchResponse> {
        let req = parse_query_for(query_str, limit, &self.mapper);
        req.check_size()
            .map_err(|why| std::io::Error::new(std::io::ErrorKind::InvalidInput, why))?;
        self.search(&req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{FieldMask, FilterSpec, QueryKind};
    use crate::parser::parse_query;
    use crate::schema::StemmerMode;
    use std::io::Write;

    /// Releases a writer parked at a manifest-hook gate when dropped, so a failing
    /// `open_read_only_live` (or any panic in the test thread) unwinds into the gate
    /// being opened instead of leaving `thread::scope` joining the parked writer forever.
    struct GateRelease(Arc<(std::sync::Mutex<(bool, bool)>, std::sync::Condvar)>);

    impl Drop for GateRelease {
        fn drop(&mut self) {
            if let Ok(mut state) = self.0 .0.lock() {
                state.1 = true;
            }
            self.0 .1.notify_all();
        }
    }

    /// The sealed hash is recomputed from the parsed fields, so a manifest only verifies if
    /// every persisted numeric field round-trips through JSON bit-exactly: the `u64`s above
    /// 2^53 (where a float64 detour would lose the low bit) and the `f32` WAL averages.
    #[test]
    fn a_sealed_manifest_round_trips_through_json_bit_exactly() {
        let avgdl = [0.1f32, 1.0 / 3.0, 123_456.79, 5.0];
        let mut manifest = EngineManifest {
            generation: 9_007_199_254_740_993,
            segments: Vec::new(),
            next_seg_id: 18_446_744_073_709_551_615,
            wal_avgdl: Some(avgdl),
            complete: Some("rows of a table".into()),
            id_key: None,
            private_companion: Some(false),
            prev_hash: 12_345_678_901_234_567_890,
            hash: 0,
        };
        let unsealed = serde_json::to_vec_pretty(&manifest).unwrap();
        manifest.hash = manifest.sealed_hash().unwrap();
        assert_eq!(manifest.hash, mapping::xxh64(&[MANIFEST_HASH_DOMAIN, &unsealed].concat()));
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let mut read_back = EngineManifest::read(Path::new("roundtrip"), &bytes).unwrap();
        assert_eq!(read_back.generation, manifest.generation);
        assert_eq!(read_back.next_seg_id, manifest.next_seg_id);
        assert_eq!(read_back.prev_hash, manifest.prev_hash);
        assert_eq!(read_back.hash, manifest.hash);
        assert_eq!(read_back.wal_avgdl.map(|v| v.map(f32::to_bits)), Some(avgdl.map(f32::to_bits)),);
        assert_eq!(read_back.sealed_hash().unwrap(), manifest.hash);
    }

    #[test]
    fn title_weighted_proximity_exact_infix_synonyms_and_shm_live_sync() {
        let dir = std::env::temp_dir().join(format!("talon_core_v1_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let docs = [
            DocInput {
                id: 1,
                tenant_id: 7,
                category: "law".into(),
                status: "active".into(),
                year: 2025,
                code: "LAW-001".into(),
                title: "Family Military Leave".into(),
                body: "Coverage for military family leave benefits and deployment leave.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 2,
                tenant_id: 7,
                category: "law".into(),
                status: "active".into(),
                year: 2025,
                code: "LAW-002".into(),
                title: "Paid Family Leave".into(),
                body: "State paid family leave insurance benefit program.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 3,
                tenant_id: 7,
                category: "form".into(),
                status: "active".into(),
                year: 2025,
                code: "FRM-003".into(),
                title: "Employee Disciplinary Warning".into(),
                body: "Formal disciplinary notice documenting coaching expectations.".into(),
                ..DocInput::default()
            },
        ];

        let schema = IndexSchema {
            synonyms: vec![vec!["writeup".into(), "disciplinary".into(), "warning".into()]].into(),
            ..IndexSchema::default()
        };
        let idx_dir = dir.join("content");
        let (writer, _) =
            TalonEngine::build_from_docs_with_schema(&docs, &idx_dir, schema, 2).unwrap();

        let r_or = writer.search_parsed("family | leave", 5).unwrap();
        assert_eq!(r_or.hits[0].id, 2, "Paid Family Leave title adjacency must rank #1");

        let r_phr = writer.search_parsed("\"family leave\"", 5).unwrap();
        assert_eq!(r_phr.hits[0].id, 2, "Paid Family Leave exact title phrase must rank #1");

        let r_syn = writer.search_parsed("writeup", 5).unwrap();
        assert_eq!(r_syn.hits.len(), 1);
        assert_eq!(r_syn.hits[0].id, 3);

        let reader = TalonEngine::open_read_only_live(&idx_dir).unwrap();
        assert!(reader.is_read_only());
        assert!(reader.upsert_live(docs[0].clone()).is_err());

        writer
            .upsert_live(DocInput {
                id: 99,
                tenant_id: 7,
                category: "law".into(),
                status: "active".into(),
                year: 2026,
                code: "LIVE-99".into(),
                title: "Quantum Compliance Act".into(),
                body: "Unique token zqxj9942 appears immediately.".into(),
                ..DocInput::default()
            })
            .unwrap();
        let r_live = reader.search_parsed("zqxj9942", 5).unwrap();
        assert_eq!(r_live.hits.len(), 1);
        assert_eq!(r_live.hits[0].id, 99);

        writer.delete_live(3).unwrap();
        let r_del = reader.search_parsed("disciplinary", 5).unwrap();
        assert!(r_del.hits.is_empty());

        let cmeta = writer.compact(2).unwrap();
        assert_eq!(cmeta.doc_count, 3);
        let r_comp = reader.search_parsed("zqxj9942", 5).unwrap();
        assert_eq!(r_comp.hits.len(), 1);
        assert_eq!(r_comp.hits[0].id, 99);

        let exact_dir = dir.join("exact_admin");
        let admin_docs = vec![
            DocInput {
                id: 10,
                tenant_id: 1,
                category: "admin".into(),
                status: "active".into(),
                year: 2026,
                code: "MCQUEEN".into(),
                title: "Handbook Policy".into(),
                body: String::new(),
                ..DocInput::default()
            },
            DocInput {
                id: 11,
                tenant_id: 1,
                category: "admin".into(),
                status: "active".into(),
                year: 2026,
                code: "SWEENEY".into(),
                title: "Handbooks Archive".into(),
                body: String::new(),
                ..DocInput::default()
            },
        ];
        let (exact_eng, _) = TalonEngine::build_from_docs_with_schema(
            &admin_docs,
            &exact_dir,
            IndexSchema { language: StemmerMode::None, ..IndexSchema::default() },
            2,
        )
        .unwrap();
        assert_eq!(exact_eng.schema().language, StemmerMode::None);
        let r_exact = exact_eng
            .search(&SearchRequest {
                query: QueryKind::Terms {
                    terms: vec!["handbook".into()],
                    require_all: false,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                limit: 10,
                need_exact_total: true,
                enable_proximity_boost: false,
                ..SearchRequest::default()
            })
            .unwrap();
        assert_eq!(r_exact.total_hits, 1);
        assert_eq!(r_exact.hits[0].id, 10);

        let r_inf = exact_eng.search_parsed("@(title,code) *ueen*", 10).unwrap();
        assert_eq!(r_inf.total_hits, 1);
        assert_eq!(r_inf.hits[0].id, 10);

        drop(reader);
        drop(writer);
        {
            let mut f = fs::OpenOptions::new().append(true).open(idx_dir.join("l0.wal")).unwrap();
            f.write_all(&[0x55, 0x00, 0x00, 0x00, 0xba, 0xad]).unwrap();
        }
        let reopened = TalonEngine::open(&idx_dir).unwrap();
        assert_eq!(reopened.search_parsed("zqxj9942", 5).unwrap().hits.len(), 1);

        // Verify torn WAL was truncated so new writes survive another restart!
        let big_id = u64::from(u32::MAX) + 77;
        reopened
            .upsert_live(DocInput {
                id: big_id,
                tenant_id: 7,
                category: "law".into(),
                status: "active".into(),
                year: 2026,
                code: "BIG-64".into(),
                title: "Snowflake Compliance Notice".into(),
                body: "Attendance verification after torn WAL recovery.".into(),
                ..DocInput::default()
            })
            .unwrap();
        assert_eq!(reopened.search_parsed("atendance~1", 5).unwrap().hits[0].id, big_id);
        drop(reopened);

        let reopened2 = TalonEngine::open(&idx_dir).unwrap();
        assert_eq!(reopened2.get_doc(big_id).unwrap().unwrap().code, "BIG-64");
        assert_eq!(reopened2.compact(2).unwrap().doc_count, 4);
        reopened2.delete_live(big_id).unwrap();
        assert!(reopened2.search_parsed("snowflake", 5).unwrap().hits.is_empty());
        assert_eq!(reopened2.compact(2).unwrap().doc_count, 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tiered_lsm_flush_ingest_durable_tombstones_and_skip_table_acl() {
        let dir = std::env::temp_dir().join(format!("talon_core_lsm_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let idx_dir = dir.join("lsm");

        // Build > 4,500 docs so skip tables (SKIP_STRIDE=32 => 4,096 docs/entry) and DocID
        // clustering contiguous ACL ranges are both exercised thoroughly.
        let initial_docs: Vec<DocInput> = (1..=4_600u64)
            .map(|i| DocInput {
                id: i,
                tenant_id: ((i % 4) + 1) as u32,
                category: if i % 2 == 0 { "policy" } else { "guide" }.into(),
                status: if i % 5 == 0 { "archived" } else { "active" }.into(),
                year: 2020 + (i % 6) as u32,
                code: format!("DOC-{i:05}"),
                title: format!("Employee Handbook {i}"),
                body: format!("Common handbook compliance section number {i}."),
                ..DocInput::default()
            })
            .collect();

        let (writer, meta0) = TalonEngine::build_from_docs_with_schema(
            &initial_docs,
            &idx_dir,
            IndexSchema::default(),
            2,
        )
        .unwrap();
        assert_eq!(meta0.doc_count, 4_600);
        assert_eq!(writer.segment_count(), 1);

        let expected_acl = initial_docs
            .iter()
            .filter(|d| d.tenant_id == 3 && d.status == "active" && d.year >= 2023)
            .count() as u64;
        let acl_req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["handbook".into()],
                require_all: false,
                field_mask: FieldMask::All,
                highlight: false,
            },
            filter: FilterSpec {
                tenant_id: Some(3),
                status: Some("active".into()),
                year_min: Some(2023),
                ..FilterSpec::default()
            },
            limit: 20,
            need_exact_total: true,
            need_facets: true,
            enable_proximity_boost: false,
            ..SearchRequest::default()
        };
        let r_acl = writer.search(&acl_req).unwrap();
        assert_eq!(r_acl.total_hits, expected_acl);
        assert_eq!(r_acl.facets.as_ref().unwrap().tenants, vec![(3, expected_acl)]);

        let reader = TalonEngine::open_read_only_live(&idx_dir).unwrap();

        // Delete one doc inside the ACL range and upsert a new doc + overwrite doc #1, then flush_l0.
        let del_id = initial_docs
            .iter()
            .find(|d| d.tenant_id == 3 && d.status == "active" && d.year >= 2023)
            .unwrap()
            .id;
        writer.delete_live(del_id).unwrap();
        writer
            .upsert_live(DocInput {
                id: 1,
                tenant_id: 3,
                category: "policy".into(),
                status: "active".into(),
                year: 2025,
                code: "DOC-00001-V2".into(),
                title: "Overwritten Handbook UniqueZephyr".into(),
                body: "Updated handbook body uniquezephyr.".into(),
                ..DocInput::default()
            })
            .unwrap();
        writer
            .upsert_live(DocInput {
                id: 9_001,
                tenant_id: 3,
                category: "guide".into(),
                status: "active".into(),
                year: 2025,
                code: "DOC-09001".into(),
                title: "Flushed Segment Handbook".into(),
                body: "Added via L0 flush uniqueflush9001.".into(),
                ..DocInput::default()
            })
            .unwrap();

        let flushed = writer.flush_l0(2).unwrap().unwrap();
        assert_eq!(flushed.doc_count, 2);
        assert_eq!(writer.segment_count(), 2);
        assert_eq!(writer.l0_len(), 0);

        // Live reader sees multi-segment flush + durable tombstones immediately via state.shm.
        assert!(reader.get_doc(del_id).unwrap().is_none());
        assert_eq!(reader.get_doc(1).unwrap().unwrap().code, "DOC-00001-V2");
        assert_eq!(reader.search_parsed("uniqueflush9001", 5).unwrap().hits[0].id, 9_001);
        let r_acl_after_flush = reader.search(&acl_req).unwrap();
        // -1 deleted, +1 doc #1 moved into tenant 3 active 2025 (if not already there), +1 doc 9001
        let doc1_was_in_acl = initial_docs[0].tenant_id == 3
            && initial_docs[0].status == "active"
            && initial_docs[0].year >= 2023;
        let expected_after_flush = expected_acl - 1 + u64::from(!doc1_was_in_acl) + 1;
        assert_eq!(r_acl_after_flush.total_hits, expected_after_flush);

        // Direct segment ingest (zero WAL/L0) superseding doc 9_001 and adding doc 9_002.
        let batch = vec![
            DocInput {
                id: 9_001,
                tenant_id: 3,
                category: "guide".into(),
                status: "active".into(),
                year: 2025,
                code: "DOC-09001-V2".into(),
                title: "Ingested Replacement Handbook".into(),
                body: "Replaced by direct segment ingest uniqueingest9001.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 9_002,
                tenant_id: 3,
                category: "policy".into(),
                status: "active".into(),
                year: 2025,
                code: "DOC-09002".into(),
                title: "Direct Ingest Handbook".into(),
                body: "Direct ingest body uniqueingest9002.".into(),
                ..DocInput::default()
            },
        ];
        writer.ingest_segment_from_docs(&batch, 2).unwrap();
        assert_eq!(writer.segment_count(), 3);
        assert!(reader.search_parsed("uniqueflush9001", 5).unwrap().hits.is_empty());
        assert_eq!(reader.search_parsed("uniqueingest9001", 5).unwrap().hits[0].id, 9_001);
        assert_eq!(reader.search(&acl_req).unwrap().total_hits, expected_after_flush + 1);

        // Reopen from disk BEFORE compact: durable tombstone files must keep deletes & overwrites intact!
        drop(reader);
        drop(writer);
        let reopened = TalonEngine::open(&idx_dir).unwrap();
        assert_eq!(reopened.segment_count(), 3);
        assert!(reopened.get_doc(del_id).unwrap().is_none());
        assert_eq!(reopened.get_doc(9_001).unwrap().unwrap().code, "DOC-09001-V2");
        assert!(reopened.search_parsed("uniqueflush9001", 5).unwrap().hits.is_empty());
        assert_eq!(reopened.search(&acl_req).unwrap().total_hits, expected_after_flush + 1);

        // Compact collapses all 3 segments into 1 clean segment with identical counts.
        let compacted = reopened.compact(2).unwrap();
        assert_eq!(reopened.segment_count(), 1);
        assert_eq!(compacted.doc_count, 4_600 - 1 + 2);
        assert_eq!(reopened.search(&acl_req).unwrap().total_hits, expected_after_flush + 1);
        assert!(reopened.get_doc(del_id).unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn safety_global_idf_strict_synonym_and_pagination_and_locks() {
        let dir = std::env::temp_dir().join(format!("talon_core_safety_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let schema = IndexSchema {
            synonyms: vec![vec!["writeup".into(), "disciplinary".into()]].into(),
            ..IndexSchema::default()
        };
        let idx_dir = dir.join("idx");

        // 1. open_or_create creates when absent; create_empty refuses when present; writer.lock enforces single writer.
        let writer = TalonEngine::open_or_create(&idx_dir, schema.clone()).unwrap();
        assert!(TalonEngine::create_empty(&idx_dir, schema.clone()).is_err());
        assert!(
            TalonEngine::open(&idx_dir).is_err(),
            "second concurrent writer must fail writer.lock"
        );
        let reader = TalonEngine::open_read_only_live(&idx_dir).unwrap();

        // 2. Build a 20-doc base segment + 2-doc flushed segment to test cross-segment global IDF parity.
        let mut base_docs = Vec::new();
        for i in 1..=20u64 {
            base_docs.push(DocInput {
                id: i,
                tenant_id: 1,
                category: "policy".into(),
                status: "active".into(),
                year: 2025,
                code: format!("BASE-{i:02}"),
                title: if i <= 2 {
                    "California Disciplinary Policy".into()
                } else {
                    "General Policy".into()
                },
                body: if i <= 2 {
                    "California disciplinary notice handbook guidance.".into()
                } else {
                    "Standard company policy manual.".into()
                },
                ..DocInput::default()
            });
        }
        writer.upsert_batch_live(base_docs).unwrap();
        writer.flush_l0(2).unwrap();

        writer
            .upsert_batch_live(vec![
                DocInput {
                    id: 101,
                    tenant_id: 1,
                    category: "policy".into(),
                    status: "active".into(),
                    year: 2025,
                    code: "FLUSH-101".into(),
                    title: "Disciplinary Guidance".into(),
                    body: "Disciplinary form without state name.".into(),
                    ..DocInput::default()
                },
                DocInput {
                    id: 102,
                    tenant_id: 1,
                    category: "policy".into(),
                    status: "active".into(),
                    year: 2025,
                    code: "FLUSH-102".into(),
                    title: "California Guidance".into(),
                    body: "California notice without warning.".into(),
                    ..DocInput::default()
                },
            ])
            .unwrap();
        writer.flush_l0(2).unwrap();
        assert_eq!(writer.segment_count(), 2);

        // 3. Strict AND with synonyms must require BOTH groups (doc 101 & 102 match only one group).
        let syn_and = reader.search_parsed("writeup AND california", 10).unwrap();
        let syn_ids: Vec<u64> = syn_and.hits.iter().map(|h| h.id).collect();
        assert_eq!(syn_ids, vec![1, 2], "synonym AND must intersect groups strictly");

        // 4. Cross-segment global IDF parity: scores for "disciplinary | california" match before & after compact!
        let pre_compact = writer.search_parsed("disciplinary | california", 10).unwrap();
        assert_eq!(pre_compact.hits.len(), 4);
        assert!(
            pre_compact.hits[0].id <= 2 && pre_compact.hits[1].id <= 2,
            "docs matching both terms in base seg must outrank single-term docs in tiny flushed seg"
        );

        // 5. offset + include_docs + get_docs + delete_batch_live
        let page2 = writer
            .search(&SearchRequest {
                query: QueryKind::Terms {
                    terms: vec!["policy".into()],
                    require_all: false,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                limit: 2,
                offset: 2,
                need_exact_total: true,
                include_docs: true,
                ..SearchRequest::default()
            })
            .unwrap();
        assert_eq!(page2.hits.len(), 2);
        assert!(page2.hits.iter().all(|h| h.doc.is_some()));
        let fetched = writer.get_docs(&[1, 101, 999_999]).unwrap();
        assert_eq!(fetched.len(), 3);
        assert_eq!(fetched[0].as_ref().map(|d| d.id), Some(1));
        assert_eq!(fetched[1].as_ref().map(|d| d.id), Some(101));
        assert!(fetched[2].is_none());

        // Compact & re-verify exact global-IDF score parity (same 22 live docs across 2 segs -> 1 seg)
        writer.compact(2).unwrap();
        let post_compact = writer.search_parsed("disciplinary | california", 10).unwrap();
        assert_eq!(post_compact.hits.len(), 4);
        assert_eq!(pre_compact.hits[0].id, post_compact.hits[0].id);
        assert!(
            (pre_compact.hits[0].score - post_compact.hits[0].score).abs() < 0.05,
            "pre={} post={}",
            pre_compact.hits[0].score,
            post_compact.hits[0].score
        );

        writer.delete_batch_live(&[101, 102]).unwrap();
        assert!(reader.get_doc(101).unwrap().is_none());
        assert!(reader.get_doc(102).unwrap().is_none());

        // 6. Malformed JSONL build must fail loudly, not produce an empty index
        let bad_jsonl = dir.join("bad.jsonl");
        let mut f = fs::File::create(&bad_jsonl).unwrap();
        writeln!(f, "{{not valid json").unwrap();
        assert!(TalonEngine::build_and_open_with_schema(
            &bad_jsonl,
            &dir.join("bad_idx"),
            IndexSchema::default(),
            2
        )
        .is_err());

        drop(reader);
        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Frozen top-k ranking golden gate across all 10 query archetypes and 3 storage layouts
    /// (single segment, multi-segment flushed, and compacted) so future optimizations cannot
    /// silently shift relevance or tie-breaking.
    #[test]
    fn golden_topk_ranking_and_multistage_parity() {
        let dir = std::env::temp_dir().join(format!("talon_core_golden_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let schema = IndexSchema {
            synonyms: vec![vec!["writeup".into(), "disciplinary".into()]].into(),
            ..IndexSchema::default()
        };

        let docs: Vec<DocInput> = vec![
            DocInput {
                id: 10,
                tenant_id: 7,
                category: "law".into(),
                status: "active".into(),
                year: 2026,
                code: "LAW-010".into(),
                title: "Paid Family Leave Act".into(),
                body: "California registered nurses qualify for paid family leave and overtime."
                    .into(),
                ..DocInput::default()
            },
            DocInput {
                id: 11,
                tenant_id: 7,
                category: "law".into(),
                status: "active".into(),
                year: 2025,
                code: "LAW-011".into(),
                title: "Family Military Leave Policy".into(),
                body: "Military family leave benefit handbook for active staff.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 12,
                tenant_id: 7,
                category: "handbook".into(),
                status: "active".into(),
                year: 2024,
                code: "MCQUEEN-012".into(),
                title: "Registered Nurse Overtime Handbook".into(),
                body: "Overtime and expense reimbursement handbook for registered nurses.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 13,
                tenant_id: 7,
                category: "form".into(),
                status: "active".into(),
                year: 2025,
                code: "FRM-013".into(),
                title: "California Disciplinary Warning".into(),
                body: "Formal subpoena response and disciplinary compliance checklist.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 14,
                tenant_id: 7,
                category: "handbook".into(),
                status: "archived".into(),
                year: 2021,
                code: "OLD-014".into(),
                title: "Legacy Overtime Handbook".into(),
                body: "Archived overtime and leave rules.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 15,
                tenant_id: 3,
                category: "handbook".into(),
                status: "active".into(),
                year: 2025,
                code: "T3-015".into(),
                title: "Tenant Three Handbook".into(),
                body: "Paid family leave rules for tenant three registered nurse teams.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 16,
                tenant_id: 7,
                category: "policy".into(),
                status: "active".into(),
                year: 2026,
                code: "POL-016".into(),
                title: "Disciplinary Coaching Guide".into(),
                body: "Coaching guide without state jurisdiction.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 17,
                tenant_id: 7,
                category: "policy".into(),
                status: "active".into(),
                year: 2025,
                code: "POL-017".into(),
                title: "Employee Attendance Policy".into(),
                body: "Attendance expectations and leave scheduling handbook.".into(),
                ..DocInput::default()
            },
        ];

        let check_golden = |eng: &TalonEngine, stage: &str, check_exact_q1_tie: bool| {
            let ids = |r: &SearchResponse| -> Vec<u64> { r.hits.iter().map(|h| h.id).collect() };
            let exact = |q: &str, lim: usize| -> SearchRequest {
                let mut req = parse_query(q, lim);
                req.need_exact_total = true;
                req
            };

            // Q1 common keyword (title+body docs 14 & 12 beat body-only doc 10; exact 14 vs 12
            // length-normalized order is pinned on single/compacted segments where avgdl is shared)
            let q1 = eng.search(&exact("overtime", 10)).unwrap();
            assert_eq!(q1.total_hits, 3, "{stage}: Q1 total");
            if check_exact_q1_tie {
                assert_eq!(ids(&q1), vec![14, 12, 10], "{stage}: Q1 order");
            } else {
                assert_eq!(ids(&q1)[2], 10, "{stage}: Q1 body-only doc stays #3");
            }

            // Q2 English stemming ("nurses" matches "nurse" & "nurses")
            let q2 = eng.search(&exact("nurses", 10)).unwrap();
            assert_eq!(q2.total_hits, 3, "{stage}: Q2 total");
            assert_eq!(ids(&q2)[0], 12, "{stage}: Q2 title+body nurse ranks #1");

            // Q3 Boolean OR + 3x title-weighted proximity: "Paid Family Leave" (10) beats "Family Military Leave" (11)
            let q3 = eng.search_parsed("family | leave", 5).unwrap();
            assert_eq!(ids(&q3)[0], 10, "{stage}: Q3 proximity #1");
            assert_eq!(ids(&q3)[1], 11, "{stage}: Q3 proximity #2");

            // Q4 exact phrase + 2.5x title-phrase boost: title phrase (10) beats body-only phrase (15)
            let q4 = eng.search_parsed("\"paid family leave\"", 5).unwrap();
            assert_eq!(ids(&q4), vec![10, 15], "{stage}: Q4 exact phrase order");

            // Q5 infix on @(title,code)
            let q5 = eng.search(&exact("@(title,code) *ueen*", 5)).unwrap();
            assert_eq!(q5.total_hits, 1, "{stage}: Q5 total");
            assert_eq!(ids(&q5), vec![12], "{stage}: Q5 infix id");

            // Q6 rare term
            let q6 = eng.search(&exact("subpoena", 5)).unwrap();
            assert_eq!(q6.total_hits, 1, "{stage}: Q6 total");
            assert_eq!(ids(&q6), vec![13], "{stage}: Q6 rare id");

            // Q7 ACL + facets
            let mut q7_req = exact("handbook", 10);
            q7_req.filter = FilterSpec {
                tenant_id: Some(7),
                status: Some("active".into()),
                year_min: Some(2023),
                ..FilterSpec::default()
            };
            q7_req.need_facets = true;
            let q7 = eng.search(&q7_req).unwrap();
            assert_eq!(q7.total_hits, 3, "{stage}: Q7 total");
            if check_exact_q1_tie {
                assert_eq!(ids(&q7), vec![12, 17, 11], "{stage}: Q7 ACL order");
            } else {
                assert_eq!(ids(&q7)[0], 12, "{stage}: Q7 title+body match stays #1");
            }
            let facets = q7.facets.as_ref().expect("facets present");
            assert_eq!(facets.statuses, vec![("active".into(), 3)], "{stage}: Q7 status facet");

            // Q8 fuzzy edit-distance 1
            let q8 = eng.search_parsed("atendance~1", 5).unwrap();
            assert_eq!(ids(&q8), vec![17], "{stage}: Q8 fuzzy id");

            // Q9 phrase + snippet highlight
            let q9 = eng
                .search(&SearchRequest {
                    query: QueryKind::Phrase {
                        terms: vec!["registered".into(), "nurse".into()],
                        slop: 0,
                        cjk_cont: Vec::new(),
                        open_start: false,
                        open_end: false,
                        field_mask: FieldMask::All,
                        highlight: true,
                    },
                    limit: 5,
                    need_exact_total: true,
                    ..SearchRequest::default()
                })
                .unwrap();
            assert_eq!(q9.total_hits, 3, "{stage}: Q9 total");
            assert_eq!(ids(&q9)[0], 12, "{stage}: Q9 title phrase #1");
            assert!(
                q9.hits.iter().all(|h| h.snippet.as_deref().is_some_and(|s| s.contains("<mark>"))),
                "{stage}: Q9 snippets highlighted"
            );

            // Q10 synonym strict AND ("writeup AND california" -> only doc 13, never 16 or 10)
            let q10 = eng.search_parsed("writeup AND california", 5).unwrap();
            assert_eq!(ids(&q10), vec![13], "{stage}: Q10 strict synonym AND");
        };

        // Stage 1: Single built segment
        let single_dir = dir.join("single");
        let (single, _) =
            TalonEngine::build_from_docs_with_schema(&docs, &single_dir, schema.clone(), 2)
                .unwrap();
        check_golden(&single, "single-segment", true);
        drop(single);

        // Stage 2: Multi-segment flushed (split 4 + 4 across 2 segments) -> global IDF must preserve exact ranking!
        let multi_dir = dir.join("multi");
        let multi = TalonEngine::create_empty(&multi_dir, schema).unwrap();
        multi.upsert_batch_live(docs[..4].to_vec()).unwrap();
        multi.flush_l0(2).unwrap();
        multi.upsert_batch_live(docs[4..].to_vec()).unwrap();
        multi.flush_l0(2).unwrap();
        assert_eq!(multi.segment_count(), 2);
        check_golden(&multi, "multi-segment", false);

        // Stage 3: Compacted back to 1 segment -> identical golden outputs!
        multi.compact(2).unwrap();
        assert_eq!(multi.segment_count(), 1);
        check_golden(&multi, "compacted", true);

        drop(multi);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn body_infix_bloom_heap_or_and_title_snippet_fallback() {
        let dir = std::env::temp_dir().join(format!("talon_core_soakfix_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let idx_dir = dir.join("idx");

        // More than 2,500 different body words (over 64 blocks), so that an infix query looks up its
        // grams' blocks instead of reading every word. 17 words match `*mmap*`: `café_mmap_utf8`
        // is indexed as three words. Two documents match only in the title or the code.
        let mut docs = Vec::with_capacity(260);
        for i in 0..250u64 {
            let mut words = Vec::with_capacity(14);
            for j in 0..12 {
                words.push(format!("tok{i}x{j}alpha"));
            }
            if i < 16 {
                words.push(format!("fastmmap{i:02}buf"));
            }
            if i == 20 {
                words.push("café_mmap_utf8".into());
            }
            docs.push(DocInput {
                id: i + 1,
                tenant_id: 1,
                category: "log".into(),
                status: "active".into(),
                year: 2026,
                code: format!("LOG-{i:04}"),
                title: format!("Entry {i}"),
                body: words.join(" "),
                ..DocInput::default()
            });
        }
        // Title-only phrase match (body has neither "pull" nor "request")
        docs.push(DocInput {
            id: 9001,
            tenant_id: 1,
            category: "pr".into(),
            status: "active".into(),
            year: 2026,
            code: "PR-9001".into(),
            title: "Review pull request workflow".into(),
            body: "Merged cleanly with all checks passing.".into(),
            ..DocInput::default()
        });
        // Code-only term match (title and body have neither "zephyr")
        docs.push(DocInput {
            id: 9002,
            tenant_id: 1,
            category: "src".into(),
            status: "active".into(),
            year: 2026,
            code: "src/zephyr_bridge.rs".into(),
            title: "Module index".into(),
            body: "Exports helper utilities.".into(),
            ..DocInput::default()
        });

        let (eng, meta) =
            TalonEngine::build_from_docs_with_schema(&docs, &idx_dir, IndexSchema::default(), 2)
                .unwrap();
        assert!(meta.unique_surfaces >= 2_500, "must cross 64-block bloom threshold");

        // 1. Body infix `*mmap*`, through the gram lookup
        let mut inf_req = parse_query("*mmap*", 50);
        inf_req.need_exact_total = true;
        let inf_res = eng.search(&inf_req).unwrap();
        assert_eq!(inf_res.total_hits, 17, "16 ASCII fastmmap + 1 UTF-8 café_mmap_utf8");
        assert!(inf_res.hits.iter().any(|h| h.id == 21), "UTF-8 token containing ASCII infix");

        // 2. A phrase only in the title is marked there, and the snippet is the start of the body
        let pr_res = eng
            .search(&SearchRequest {
                query: QueryKind::Phrase {
                    terms: vec!["pull".into(), "request".into()],
                    slop: 0,
                    cjk_cont: Vec::new(),
                    open_start: false,
                    open_end: false,
                    field_mask: FieldMask::All,
                    highlight: true,
                },
                limit: 5,
                need_exact_total: true,
                ..SearchRequest::default()
            })
            .unwrap();
        assert_eq!(pr_res.total_hits, 1);
        assert_eq!(pr_res.hits[0].id, 9001);
        let marked = |hit: &SearchHit| (hit.highlighted_title.clone(), hit.snippet.clone());
        let (title, snippet) = marked(&pr_res.hits[0]);
        assert_eq!(title.as_deref(), Some("Review <mark>pull request</mark> workflow"));
        assert_eq!(snippet.as_deref(), Some("Merged cleanly with all checks passing."));

        // 3. Code-only term hit must also fall back to highlighted `code` snippet
        let code_res = eng
            .search(&SearchRequest {
                query: QueryKind::Terms {
                    terms: vec!["zephyr".into()],
                    require_all: false,
                    field_mask: FieldMask::All,
                    highlight: true,
                },
                limit: 5,
                need_exact_total: true,
                enable_proximity_boost: false,
                ..SearchRequest::default()
            })
            .unwrap();
        assert_eq!(code_res.total_hits, 1);
        assert_eq!(code_res.hits[0].id, 9002);
        let (title, snippet) = marked(&code_res.hits[0]);
        assert_eq!(title.as_deref(), Some("Module index"));
        assert_eq!(snippet.as_deref(), Some("src/<mark>zephyr</mark>_bridge.rs"));

        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_segment_keeps_a_dictionary_learned_from_enough_documents_through_a_merge() {
        let dir = std::env::temp_dir().join(format!("talon_keep_dict_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let docs = |ids: std::ops::Range<u64>, about: &str| -> Vec<DocInput> {
            let body = |id| format!("{about} number {id} of {}, {}", id % 97, id * 7919);
            ids.map(|id| DocInput { id, body: body(id), ..DocInput::default() }).collect()
        };
        // Too few for a full sample.
        let few = docs(1..401, "A note on overtime");
        let (eng, _) =
            TalonEngine::build_from_docs_with_schema(&few, &dir, IndexSchema::default(), 2)
                .unwrap();
        let dict = |seg: usize| {
            let name = eng.snap.load().manifest_segments[seg].name.clone();
            fs::read(dir.join(name).join("docstore.dict")).unwrap()
        };
        for (from, about) in [(1_000, "An invoice for paper"), (3_000, "A recipe with beans")] {
            eng.upsert(docs(from..from + 1_000, about)).unwrap();
            eng.flush_l0(2).unwrap();
        }
        assert_eq!(eng.segment_count(), 3);
        assert_ne!(dict(1), dict(0), "learned, as the first was from too few documents");
        assert_eq!(dict(2), dict(1), "kept");
        let kept = dict(2);
        eng.compact(2).unwrap();
        assert_eq!(eng.segment_count(), 1);
        assert_eq!(
            dict(0),
            kept,
            "a merge keeps the newest dictionary, so blocks packed with it are copied"
        );
        assert_eq!(eng.get_doc(3_007).unwrap(), docs(3_007..3_008, "A recipe with beans").pop());
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delta_tombstones_small_flush_dict_inheritance_and_cross_segment_threshold_parity() {
        // 1. Unit-check SegmentTombstones across the 256-entry delta compaction threshold.
        let mut ts = SegmentTombstones::empty();
        let mut expected = RoaringBitmap::new();
        for i in (0..600u32).step_by(2).rev() {
            ts = ts.with_added(&[i]).expect("new tombstone");
            expected.insert(i);
            assert!(ts.contains(i));
            assert!(!ts.contains(i + 1));
        }
        assert!(ts.with_added(&[0, 100, 200]).is_none(), "duplicate adds must be no-op");
        assert_eq!(ts.len(), expected.len());
        assert_eq!(ts.to_roaring().as_ref(), &expected);
        let mut visited = Vec::new();
        ts.for_each_sorted(|d| {
            visited.push(d);
            true
        });
        assert_eq!(visited, expected.iter().collect::<Vec<u32>>());

        // 2. Small-flush dict inheritance + 4-segment vs compacted cross-segment threshold parity.
        let dir = std::env::temp_dir().join(format!("talon_wave2ab_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let idx_dir = dir.join("idx");

        // Build base segment with 256 docs (16 blocks >= 8 -> trains a non-empty docstore.dict).
        let make_doc = |id: u64, seg_tag: usize| {
            DocInput {
            id,
            tenant_id: (id % 4) as u32,
            category: format!("cat_{}", id % 3),
            status: "active".into(),
            year: 2020 + (id % 7) as u32,
            code: format!("POL-{seg_tag}-{id}"),
            title: if id.is_multiple_of(9) {
                "Family Medical Leave Policy Handbook".into()
            } else {
                format!("Employee Benefits Schedule {id}")
            },
            body: format!(
                "Standard eligibility policy for family medical leave reimbursement and overtime compliance section {id} wave {seg_tag}."
            ), ..DocInput::default()
        }
        };
        let base_docs: Vec<DocInput> = (1..=256).map(|id| make_doc(id, 0)).collect();
        let (eng, _) = TalonEngine::build_from_docs_with_schema(
            &base_docs,
            &idx_dir,
            IndexSchema::default(),
            2,
        )
        .unwrap();
        let base_dict_len = fs::metadata(idx_dir.join("seg_1/docstore.dict")).unwrap().len();
        assert!(base_dict_len > 0, "base segment must train docstore.dict");

        // Flush 3 small segments (< 128 docs each) -> each must inherit base docstore.dict!
        for w in 1..=3usize {
            let start = 256 + ((w - 1) * 32) as u64 + 1;
            for id in start..start + 32 {
                eng.upsert_live(make_doc(id, w)).unwrap();
            }
            // Also overwrite 10 base docs per wave to exercise live delta tombstones across flushes.
            for ov in 1..=10u64 {
                let target_id = ((w - 1) * 10) as u64 + ov;
                let mut d = make_doc(target_id, w + 10);
                d.body.push_str(" updated override clause");
                eng.upsert_live(d).unwrap();
            }
            eng.flush_l0(2).unwrap();
        }
        assert_eq!(eng.segment_count(), 4);
        let small_dict_len = fs::metadata(idx_dir.join("seg_2/docstore.dict")).unwrap().len();
        assert_eq!(small_dict_len, base_dict_len, "small flush must inherit base docstore.dict");
        assert!(eng.get_doc(260).unwrap().unwrap().body.contains("section 260"));

        // Verify 100% exact bit-for-bit parity between cross-segment threshold pruning
        // (`need_exact_total: false`) and exhaustive multi-segment search (`need_exact_total: true`)
        // across all 6 query shapes (single term, OR+prox, AND, phrase, infix, fuzzy), including
        // exact tie-breaking!
        let queries = [
            "family",
            "family | leave",
            "family leave",
            "\"family medical leave\"",
            "*reimburs*",
            "reimbursment~1",
        ];
        for q in queries {
            let mut pruned_req = parse_query(q, 10);
            pruned_req.need_exact_total = false;
            let mut exact_req = parse_query(q, 10);
            exact_req.need_exact_total = true;
            let pruned_r = eng.search(&pruned_req).unwrap();
            let exact_r = eng.search(&exact_req).unwrap();
            let p_pairs: Vec<(u64, u32)> =
                pruned_r.hits.iter().map(|h| (h.id, h.score.to_bits())).collect();
            let e_pairs: Vec<(u64, u32)> =
                exact_r.hits.iter().map(|h| (h.id, h.score.to_bits())).collect();
            assert_eq!(
                p_pairs, e_pairs,
                "seeded cross-segment threshold mismatch vs exhaustive for query {q:?}"
            );
            assert!(
                !pruned_r.hits.is_empty() && pruned_r.hits[0].score > 0.0,
                "expected positive scores for query {q:?}"
            );
        }

        // Compact to 1 segment and verify all live docs survived and title-match ranking holds!
        let pre_live = eng.meta().doc_count;
        eng.compact(2).unwrap();
        assert_eq!(eng.segment_count(), 1);
        assert_eq!(eng.meta().doc_count, pre_live);
        assert!(eng.get_doc(260).unwrap().unwrap().body.contains("section 260"));
        assert!(eng.get_doc(1).unwrap().unwrap().body.contains("updated override clause"));
        let post_fam = eng.search_parsed("family", 10).unwrap();
        assert_eq!(post_fam.hits.len(), 10);
        assert!(
            post_fam.hits.iter().all(|h| h.id.is_multiple_of(9)),
            "all top-10 family hits after compaction must be title matches: {:?}",
            post_fam.hits.iter().map(|h| h.id).collect::<Vec<_>>()
        );

        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn competitor_parity_features_end_to_end() {
        let dir =
            std::env::temp_dir().join(format!("talon_core_parity_features_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let idx_dir = dir.join("en");

        let docs = [
            DocInput {
                id: 1,
                tenant_id: 1,
                category: "policy".into(),
                status: "active".into(),
                year: 2026,
                code: "POL-ALPHA".into(),
                title: "Family Medical Policy".into(),
                body: "Employees receive paid time off and general benefits.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 2,
                tenant_id: 2,
                category: "guide".into(),
                status: "active".into(),
                year: 2024,
                code: "GDE-BETA".into(),
                title: "Annual Leave Summary".into(),
                body: "Family medical leave policy policy policy details for staff.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 3,
                tenant_id: 3,
                category: "memo".into(),
                status: "draft".into(),
                year: 2025,
                code: "MEM-GAMMA".into(),
                title: "Policy Draft Notice".into(),
                body: "Family approved extended leave guidelines without overtime.".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 4,
                tenant_id: 1,
                category: "archive".into(),
                status: "archived".into(),
                year: 2021,
                code: "ARC-DELTA".into(),
                title: "Legacy Policy".into(),
                body: "Family overtime schedule and deprecated rules.".into(),
                ..DocInput::default()
            },
        ];

        let (eng, _) = TalonEngine::build_from_docs_with_schema(
            &docs[..3],
            &idx_dir,
            IndexSchema::default(),
            2,
        )
        .unwrap();
        // Add doc 4 live into L0 to prove L0 + L1 parity for every new feature!
        eng.upsert_live(docs[3].clone()).unwrap();

        // 1. Query-time field_weights: body-heavy flips ranking over title-heavy!
        let mut fw_title = parse_query("policy", 10);
        fw_title.field_weights =
            Some(FieldWeights { title: 10.0, code: 0.0, body: 0.1, heading: 0.0 });
        let r_t = eng.search(&fw_title).unwrap();
        assert!(r_t.hits[0].id == 1 || r_t.hits[0].id == 3 || r_t.hits[0].id == 4);

        let mut fw_body_only = parse_query("policy", 10);
        fw_body_only.field_weights =
            Some(FieldWeights { title: 0.0, code: 0.0, body: 5.0, heading: 0.0 });
        let r_b = eng.search(&fw_body_only).unwrap();
        assert_eq!(r_b.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![2]);

        // 2. Prefix query (`pol*`) matches `policy` & `pol` across L1 + L0
        let r_pfx = eng.search_parsed("pol*", 10).unwrap();
        assert_eq!(r_pfx.hits.len(), 4);

        // 3. Boolean exclusion (`-term` and `NOT term`)
        let r_not1 = eng.search_parsed("family -overtime", 10).unwrap();
        let not1_ids: Vec<u64> = r_not1.hits.iter().map(|h| h.id).collect();
        assert!(not1_ids.contains(&1) && not1_ids.contains(&2));
        assert!(!not1_ids.contains(&3) && !not1_ids.contains(&4));

        let r_not2 = eng.search_parsed("policy NOT draft", 10).unwrap();
        assert!(!r_not2.hits.iter().any(|h| h.id == 3));

        // 4. Single-field scoping (@title, @code, @body)
        let r_ft = eng.search_parsed("@title policy", 10).unwrap();
        assert!(!r_ft.hits.iter().any(|h| h.id == 2), "doc 2 only has policy in body");
        assert!(r_ft.hits.iter().any(|h| h.id == 1));
        assert!(r_ft.hits.iter().any(|h| h.id == 4));

        let r_fc = eng.search_parsed("@code alpha", 10).unwrap();
        assert_eq!(r_fc.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1]);

        let r_fb = eng.search_parsed("@body policy", 10).unwrap();
        assert_eq!(r_fb.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![2]);

        // 5. Phrase slop ("family leave"~2 matches doc 2 ("family medical leave", slop 1) & doc 3 ("family approved extended leave", slop 2))
        let r_exact_p = eng.search_parsed("\"family leave\"", 10).unwrap();
        assert!(r_exact_p.hits.is_empty());
        let r_slop_1 = eng.search_parsed("\"family leave\"~1", 10).unwrap();
        assert_eq!(r_slop_1.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![2]);
        let r_slop_2 = eng.search_parsed("\"family leave\"~2", 10).unwrap();
        let slop2_ids: Vec<u64> = r_slop_2.hits.iter().map(|h| h.id).collect();
        assert!(slop2_ids.contains(&2) && slop2_ids.contains(&3));

        // 6. Richer filters (IN / NOT IN) + MatchAll (q="") + sort_by
        let mut ma_req = parse_query("", 10);
        ma_req.filter = FilterSpec {
            tenant_ids: Some(vec![1, 2]),
            exclude_statuses: Some(vec!["archived".into()]),
            ..FilterSpec::default()
        };
        ma_req.sort_by = SortBy::YearDesc;
        let r_ma = eng.search(&ma_req).unwrap();
        assert_eq!(r_ma.total_hits, 2);
        assert_eq!(r_ma.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1, 2]);

        ma_req.sort_by = SortBy::YearAsc;
        let r_ma_asc = eng.search(&ma_req).unwrap();
        assert_eq!(r_ma_asc.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![2, 1]);

        let mut sort_all = parse_query("*", 10);
        sort_all.sort_by = SortBy::IdDesc;
        let r_id_desc = eng.search(&sort_all).unwrap();
        assert_eq!(r_id_desc.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![4, 3, 2, 1]);

        // 7. Custom snippet tags & explain: true
        let mut exp_req = parse_query("family leave", 5);
        exp_req.explain = true;
        exp_req.highlight_pre = Some("<b>".into());
        exp_req.highlight_post = Some("</b>".into());
        exp_req.snippet_chars = Some(80);
        if let QueryKind::Terms { ref mut highlight, .. } = exp_req.query {
            *highlight = true;
        }
        let r_exp = eng.search(&exp_req).unwrap();
        assert!(!r_exp.hits.is_empty());
        let h0 = &r_exp.hits[0];
        let sn = h0.snippet.as_deref().unwrap_or("");
        assert!(sn.contains("<b>") && sn.contains("</b>"), "custom tags missing: {sn:?}");
        let ex = h0.explanation.as_ref().expect("explanation present");
        assert_eq!(ex.terms.len(), 2);
        assert!(ex.matched_fields.iter().any(|f| f == "title" || f == "body"));

        // 8. Multi-language Snowball stemmer (Spanish: "trabajadores" / "trabajador")
        let es_dir = dir.join("es");
        let es_schema = IndexSchema { language: StemmerMode::Spanish, ..IndexSchema::default() };
        let (es_eng, _) = TalonEngine::build_from_docs_with_schema(
            &[DocInput {
                id: 100,
                title: "Derechos de los trabajadores".into(),
                body: "Protección laboral y licencias médicas.".into(),
                ..DocInput::default()
            }],
            &es_dir,
            es_schema,
            1,
        )
        .unwrap();
        let es_res = es_eng.search_parsed("trabajador", 5).unwrap();
        assert_eq!(es_res.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![100]);

        drop(es_eng);
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn phrases_use_query_time_field_weights() {
        let dir = std::env::temp_dir().join(format!("talon_phrase_fw_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let doc = |id, title: &str, body: &str| DocInput {
            id,
            title: title.into(),
            body: body.into(),
            ..DocInput::default()
        };
        let docs = [
            doc(1, "Paid family leave", "Other words entirely."),
            doc(2, "Handbook", "Paid family leave. Then paid family leave, and paid family leave."),
            doc(3, "Paid", "The family leave office has paid family leave."),
        ];
        let build = |name: &str, docs: &[DocInput]| {
            let schema = IndexSchema::default();
            TalonEngine::build_from_docs_with_schema(docs, &dir.join(name), schema, 1).unwrap().0
        };
        let on_disk = build("disk", &docs);
        let in_memory = build("memory", &[]);
        for d in &docs {
            in_memory.upsert_live(d.clone()).unwrap();
        }
        for (place, eng) in [("disk", &on_disk), ("memory", &in_memory)] {
            for slop in [0, 2] {
                let search = |title, body, explain| {
                    let mut req = SearchRequest { limit: 10, explain, ..parse_query("", 10) };
                    req.query = QueryKind::Phrase {
                        terms: vec!["paid".into(), "family".into(), "leave".into()],
                        slop,
                        cjk_cont: Vec::new(),
                        open_start: false,
                        open_end: false,
                        field_mask: FieldMask::All,
                        highlight: false,
                    };
                    req.field_weights = Some(FieldWeights { title, code: 0.0, body, heading: 0.0 });
                    eng.search(&req).unwrap().hits
                };
                let ids = |title, body| -> Vec<u64> {
                    search(title, body, false).iter().map(|h| h.id).collect()
                };
                assert_eq!(ids(9.0, 0.1), [1, 3, 2], "{place}, slop {slop}: title counts most");
                assert_eq!(ids(0.01, 9.0), [2, 3, 1], "{place}, slop {slop}: body counts most");
                // As for words: what is only in a field of weight 0 is not found.
                assert_eq!(ids(1.0, 0.0), [1], "{place}, slop {slop}: title only");
                assert_eq!(ids(0.0, 1.0), [2, 3], "{place}, slop {slop}: body only");
                for h in search(9.0, 0.1, true) {
                    let base = h.explanation.unwrap().base_score;
                    let boost = if h.id == 1 { 2.5 } else { 1.0 };
                    assert!((h.score - base * boost).abs() < 1e-4, "{place}: {} {base}", h.score);
                }
            }
        }
        drop((on_disk, in_memory));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn panel_5adf04c_parity_dedup_tiebreak_and_cliffs() {
        let dir = std::env::temp_dir().join(format!("talon_panel_5adf04c_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        // 1. Duplicate IDs in bulk segment build/ingest deduplicate last-write-wins (no ghost copy).
        let docs_dup = vec![
            DocInput {
                id: 1,
                tenant_id: 2,
                status: "active".into(),
                year: 2024,
                title: "alpha".into(),
                body: "oldcopy".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 1,
                tenant_id: 2,
                status: "active".into(),
                year: 2024,
                title: "alpha".into(),
                body: "newcopy".into(),
                ..DocInput::default()
            },
            // Equal score to id=1, placed earlier in clustered internal order (tenant=1 < tenant=2)!
            DocInput {
                id: 2,
                tenant_id: 1,
                status: "active".into(),
                year: 2024,
                title: "alpha".into(),
                body: "newcopy".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 3,
                tenant_id: 0,
                status: String::new(),
                category: String::new(),
                year: 0,
                title: "zerodoc".into(),
                body: "alpha".into(),
                ..DocInput::default()
            },
        ];
        let schema = IndexSchema {
            synonyms: vec![vec!["warning".into(), "writeup".into()]].into(),
            ..IndexSchema::default()
        };
        let (eng, _) =
            TalonEngine::build_from_docs_with_schema(&docs_dup, &dir, schema, 2).unwrap();
        assert_eq!(eng.meta().doc_count, 3, "duplicate id=1 must be deduplicated");
        assert!(eng.search_parsed("oldcopy", 5).unwrap().hits.is_empty());

        // 2. Deterministic composite cluster-key tie-breaking across single-segment, multi-segment
        //    and pagination (`(tenant_id, status, year DESC, id)` -> tenant=1 id=2 before tenant=2 id=1).
        let r_tie = eng.search_parsed("newcopy", 1).unwrap();
        assert_eq!(
            r_tie.hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![2],
            "cluster-key tie-break puts tenant=1 id=2 before tenant=2 id=1 consistently"
        );
        let mut p2 = parse_query("newcopy", 1);
        p2.offset = 1;
        assert_eq!(eng.search(&p2).unwrap().hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1]);

        // Verify multi-segment cross-segment tie-breaking matches single-segment cluster-key order!
        eng.upsert_batch_live(vec![DocInput {
            id: 4,
            tenant_id: 1,
            status: "active".into(),
            year: 2024,
            title: "alpha".into(),
            body: "newcopy".into(),
            ..DocInput::default()
        }])
        .unwrap();
        eng.flush_l0(2).unwrap();
        let multi_tie = eng.search_parsed("newcopy", 3).unwrap();
        assert_eq!(
            multi_tie.hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![2, 4, 1],
            "multi-segment cluster-key tie-break puts tenant=1 (id=2, id=4) before tenant=2 (id=1)"
        );
        eng.delete_live(4).unwrap();
        eng.flush_l0(2).unwrap();

        // Deleting id=1 must leave zero ghost copies.
        eng.delete_live(1).unwrap();
        eng.flush_l0(2).unwrap();
        assert!(eng.get_doc(1).unwrap().is_none());
        assert_eq!(
            eng.search_parsed("newcopy", 5).unwrap().hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![2]
        );

        // 3. year==0, tenant_id==0, status=="" filter & YearAsc/YearDesc parity across L0 and L1.
        let mut f_zero = parse_query("*", 10);
        f_zero.filter.tenant_id = Some(0);
        f_zero.filter.status = Some(String::new());
        assert_eq!(
            eng.search(&f_zero).unwrap().hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![3]
        );
        let mut f_yr = parse_query("*", 10);
        f_yr.filter.year_min = Some(2023);
        assert_eq!(
            eng.search(&f_yr).unwrap().hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![2]
        );
        let mut yr_asc = parse_query("*", 10);
        yr_asc.sort_by = SortBy::YearAsc;
        assert_eq!(
            eng.search(&yr_asc).unwrap().hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![3, 2]
        );

        // 4. Synonym AND must NOT degenerate to OR in L0 OR with field_weights/single-field mask!
        eng.upsert_batch_live(vec![
            DocInput {
                id: 10,
                tenant_id: 1,
                year: 2025,
                title: "warning".into(),
                body: "leave".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 11,
                tenant_id: 1,
                year: 2025,
                title: "other".into(),
                body: "leave".into(),
                ..DocInput::default()
            },
        ])
        .unwrap();
        let mut syn_l0 = parse_query("writeup AND leave", 10);
        syn_l0.field_weights =
            Some(FieldWeights { title: 4.0, code: 1.0, body: 1.0, heading: 2.5 });
        assert_eq!(
            eng.search(&syn_l0).unwrap().hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![10]
        );
        eng.flush_l0(2).unwrap();
        assert_eq!(
            eng.search(&syn_l0).unwrap().hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![10]
        );

        // 5. Prefix/Fuzzy global IDF parity before vs after compaction across multiple segments!
        // Put "sharedterm" in two separate clean segments (seg_2 and seg_3) and verify prefix scores
        // use global DF = 2 before compaction, identical to single-segment DF = 2 after compaction.
        eng.upsert_batch_live(vec![DocInput {
            id: 20,
            tenant_id: 1,
            year: 2025,
            title: "sharedterm".into(),
            body: "sharedterm".into(),
            ..DocInput::default()
        }])
        .unwrap();
        eng.flush_l0(2).unwrap();
        eng.upsert_batch_live(vec![DocInput {
            id: 21,
            tenant_id: 1,
            year: 2025,
            title: "sharedterm".into(),
            body: "sharedterm".into(),
            ..DocInput::default()
        }])
        .unwrap();
        eng.flush_l0(2).unwrap();
        let pre_pref = eng.search_parsed("sharedt*", 10).unwrap();
        assert_eq!(pre_pref.hits.len(), 2);
        eng.compact(2).unwrap();
        let post_pref = eng.search_parsed("sharedt*", 10).unwrap();
        assert_eq!(pre_pref.hits.len(), post_pref.hits.len());
        assert!(
            (pre_pref.hits[0].score - post_pref.hits[0].score).abs() < 1e-4,
            "prefix global IDF parity: pre={} post={}",
            pre_pref.hits[0].score,
            post_pref.hits[0].score
        );

        // 6. Single-term explain decomposition: base_score == total_score, boost == 0.0.
        let mut exp_single = parse_query("newcopy", 5);
        exp_single.explain = true;
        let r_ex = eng.search(&exp_single).unwrap();
        let ex = r_ex.hits[0].explanation.as_ref().unwrap();
        assert!((ex.total_score - ex.base_score).abs() < 1e-5, "explain mismatch: {ex:?}");
        assert_eq!(ex.proximity_or_phrase_boost, 0.0);

        // 7. SegmentTombstones::with_union_bitmap exact len() with overlapping delta.
        let ts = SegmentTombstones::empty().with_added(&[1, 2, 3]).unwrap();
        let mut extra = RoaringBitmap::new();
        extra.insert(2);
        extra.insert(4);
        let merged = ts.with_union_bitmap(&extra);
        assert_eq!(merged.len(), 4);

        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mmap_perm_and_field_weights_title_pass1_parity() {
        let dir = std::env::temp_dir().join(format!("talon_perm_fw_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        // Interleaved tenants force non-monotonic clustered docids.bin that lists the ID order.
        let mut docs = Vec::new();
        for i in 1u64..=80 {
            let tenant = ((80 - i) % 5 + 1) as u32;
            let title = if i <= 30 {
                "family leave policy".to_string()
            } else if i <= 40 {
                "family policy".to_string()
            } else {
                format!("general handbook {i}")
            };
            let code = if i == 45 { "family leave".to_string() } else { format!("DOC-{i:03}") };
            let body = if i == 25 {
                // High-TF body outlier in both-title set to ensure TitlePass1 cannot stop early
                // before finding the true top-scoring doc.
                "family leave ".repeat(15)
            } else if i == 50 {
                "family leave ".repeat(20)
            } else {
                "standard family leave text".to_string()
            };
            docs.push(DocInput {
                id: i * 10,
                tenant_id: tenant,
                status: "active".into(),
                year: 2024,
                code,
                title,
                body,
                ..DocInput::default()
            });
        }

        let (eng, _) =
            TalonEngine::build_from_docs_with_schema(&docs, &dir, IndexSchema::default(), 2)
                .unwrap();
        assert!(!eng.snap.load().segments[0].docids_monotonic());
        assert_eq!(eng.get_doc(250).unwrap().unwrap().id, 250);
        assert_eq!(eng.get_doc(800).unwrap().unwrap().id, 800);
        assert!(eng.get_doc(9999).unwrap().is_none());

        // C2 match-all id_asc/id_desc by the listed ID order (wide) and narrow tenant filter.
        let mut r_asc = parse_query("*", 5);
        r_asc.sort_by = SortBy::IdAsc;
        assert_eq!(
            eng.search(&r_asc).unwrap().hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![10, 20, 30, 40, 50]
        );
        let mut r_desc = parse_query("*", 5);
        r_desc.sort_by = SortBy::IdDesc;
        assert_eq!(
            eng.search(&r_desc).unwrap().hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![800, 790, 780, 770, 760]
        );
        let mut r_narrow = parse_query("*", 3);
        r_narrow.sort_by = SortBy::IdAsc;
        r_narrow.filter.tenant_id = Some(1);
        let narrow_ids: Vec<u64> =
            eng.search(&r_narrow).unwrap().hits.iter().map(|h| h.id).collect();
        let mut expected_t1: Vec<u64> =
            docs.iter().filter(|d| d.tenant_id == 1).map(|d| d.id).collect();
        expected_t1.sort_unstable();
        assert_eq!(narrow_ids, expected_t1[..3]);

        // Verify bit-exact parity of TitlePass1 (`need_exact_total = false`) vs exhaustive Pass 2
        // (`need_exact_total = true`) across AND/OR and multiple FieldWeights profiles.
        let profiles = [
            FieldWeights { title: 4.0, code: 2.0, body: 1.0, heading: 2.5 },
            FieldWeights { title: 10.0, code: 5.0, body: 1.0, heading: 6.0 },
            FieldWeights { title: 1.0, code: 1.0, body: 10.0, heading: 1.0 },
            FieldWeights { title: 10.0, code: 0.0, body: 0.0, heading: 0.0 },
            FieldWeights { title: 1.0, code: 10.0, body: 1.0, heading: 1.0 },
        ];
        for query_str in ["family AND leave", "family | leave"] {
            for fw in profiles {
                let mut fast = parse_query(query_str, 5);
                fast.field_weights = Some(fw);
                fast.need_exact_total = false;
                let mut exact = fast.clone();
                exact.need_exact_total = true;
                let rf = eng.search(&fast).unwrap();
                let re = eng.search(&exact).unwrap();
                assert_eq!(
                    rf.hits.iter().map(|h| h.id).collect::<Vec<_>>(),
                    re.hits.iter().map(|h| h.id).collect::<Vec<_>>(),
                    "ID parity mismatch for q={query_str:?} fw={fw:?}"
                );
                for (hf, he) in rf.hits.iter().zip(re.hits.iter()) {
                    assert!(
                        (hf.score - he.score).abs() < 1e-5,
                        "score parity mismatch for q={query_str:?} fw={fw:?}: {} vs {}",
                        hf.score,
                        he.score
                    );
                }
            }
        }

        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn negative_word_checks_the_same_candidates_as_a_full_count() {
        let dir = std::env::temp_dir().join(format!("talon_negative_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let docs: Vec<_> = (1..=4096)
            .map(|id| DocInput {
                id,
                title: match (id % 3, id % 5) {
                    (0, 0) => "leave paid holiday",
                    (0, _) => "leave paid",
                    (_, 0) => "leave unpaid holiday",
                    _ => "leave unpaid",
                }
                .into(),
                ..DocInput::default()
            })
            .collect();
        let (eng, _) =
            TalonEngine::build_from_docs_with_schema(&docs, &dir, IndexSchema::default(), 2)
                .unwrap();
        eng.delete_batch_live(&[1, 2, 3]).unwrap();
        let mut req = parse_query("leave", 10);
        req.exclude_terms = vec!["paid".into()];
        let page = eng.search(&req).unwrap();
        req.need_exact_total = true;
        let counted = eng.search(&req).unwrap();
        assert_eq!(counted.total_hits, 4096 - 4096 / 3 - 2);
        let ids = |r: &SearchResponse| r.hits.iter().map(|h| (h.id, h.score)).collect::<Vec<_>>();
        assert_eq!(ids(&page), ids(&counted));
        assert_eq!(page.hits.len(), 10);
        assert!(page.hits.iter().all(|h| h.id > 3 && h.id % 3 != 0));
        req.exclude_terms.extend(["holiday".into(), "absent".into()]);
        req.need_exact_total = false;
        let page = eng.search(&req).unwrap();
        req.need_exact_total = true;
        let counted = eng.search(&req).unwrap();
        assert_eq!(
            counted.total_hits,
            (4..=4096).filter(|id| id % 3 != 0 && id % 5 != 0).count() as u64
        );
        assert_eq!(ids(&page), ids(&counted));
        assert_eq!(page.hits.len(), 10);
        assert!(page.hits.iter().all(|h| h.id > 3 && h.id % 3 != 0 && h.id % 5 != 0));
        drop(eng);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn exclusions_can_cover_a_word_alone_or_together() {
        let dir = std::env::temp_dir().join(format!("talon_same_list_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let docs: Vec<_> = (1..=10_000)
            .map(|id| DocInput {
                id,
                title: match id {
                    1..=8000 => "anchor mirror shifted broad",
                    8001..=8999 => "anchor mirror broad tail partial",
                    9000 => "anchor mirror broad tail",
                    9001 => "shifted other broad",
                    _ => "shifted other",
                }
                .into(),
                ..DocInput::default()
            })
            .collect();
        let (eng, _) =
            TalonEngine::build_from_docs_with_schema(&docs, &dir, IndexSchema::default(), 1)
                .unwrap();
        for (words, total) in [
            ("mirror other", 0),
            ("broad", 0),
            ("shifted tail", 0),
            ("shifted partial", 1),
            ("shifted other", 1000),
        ] {
            let mut req = parse_query("anchor", 10);
            req.exclude_terms = words.split_whitespace().map(String::from).collect();
            req.need_exact_total = false;
            let page = eng.search(&req).unwrap();
            req.need_exact_total = true;
            let all = eng.search(&req).unwrap();
            assert_eq!(all.total_hits, total);
            let ids =
                |r: &SearchResponse| r.hits.iter().map(|h| (h.id, h.score)).collect::<Vec<_>>();
            assert_eq!(ids(&page), ids(&all));
            if total == 0 {
                assert_eq!(page.total_hits, 0);
            }
        }
        drop(eng);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn excluded_words_leave_the_same_page_when_the_first_matches_are_far_away() {
        let dir = std::env::temp_dir().join(format!("talon_late_hits_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let docs: Vec<_> = (1..=10_000)
            .map(|id| DocInput {
                id,
                title: match id {
                    9901.. => "work",
                    _ if id % 2 == 0 => "work paid",
                    _ => "work holiday",
                }
                .into(),
                ..DocInput::default()
            })
            .collect();
        let (eng, _) =
            TalonEngine::build_from_docs_with_schema(&docs, &dir, IndexSchema::default(), 2)
                .unwrap();
        eng.delete_batch_live(&[9901]).unwrap();
        let mut req = parse_query("work", 10);
        req.exclude_terms = vec!["paid".into(), "holiday".into()];
        let page = eng.search(&req).unwrap();
        req.need_exact_total = true;
        let counted = eng.search(&req).unwrap();
        let ids = |r: &SearchResponse| r.hits.iter().map(|h| (h.id, h.score)).collect::<Vec<_>>();
        assert_eq!(ids(&page), ids(&counted));
        assert_eq!(page.hits.len(), 10);
        assert_eq!(counted.total_hits, 99);
        req.need_exact_total = false;
        req.exclude_terms.push("work".into());
        let empty = eng.search(&req).unwrap();
        assert!(empty.hits.is_empty());
        assert_eq!(empty.total_hits, 0);
        drop(eng);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pure_exclusion_filter_zero_copy_and_sparse_block_parity() {
        let dir = std::env::temp_dir().join(format!("talon_excl_fast_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        // 400 docs: half "injected", half "other", plus a rare term ("bluelake") in 3 docs
        // spanning the entire segment to exercise sparse-block broad-filter & pure-exclusion paths.
        let mut docs = Vec::with_capacity(400);
        for i in 1u64..=400 {
            let status = if i % 2 == 0 { "injected" } else { "other" };
            let category = if i % 3 == 0 { "docs" } else { "code" };
            let rare = if matches!(i, 5 | 200 | 395) { " bluelake" } else { "" };
            docs.push(DocInput {
                id: i,
                tenant_id: 1,
                category: category.into(),
                status: status.into(),
                year: 2026,
                title: format!("session {i}"),
                body: format!("worktree benchmark{rare}"),
                ..DocInput::default()
            });
        }
        let (eng, _) =
            TalonEngine::build_from_docs_with_schema(&docs, &dir, IndexSchema::default(), 2)
                .unwrap();

        // 1. Pure exclude_statuses on rare term (id=200 is injected and must be excluded).
        let mut q_rare = parse_query("bluelake", 10);
        q_rare.filter.exclude_statuses = Some(vec!["injected".into()]);
        q_rare.need_exact_total = true;
        let r_rare = eng.search(&q_rare).unwrap();
        assert_eq!(r_rare.total_hits, 2);
        let mut rare_ids: Vec<u64> = r_rare.hits.iter().map(|h| h.id).collect();
        rare_ids.sort_unstable();
        assert_eq!(rare_ids, vec![5, 395]);

        // 2. Pure exclude_statuses on common term: exact_total=false vs true + facets.
        let mut q_common = parse_query("worktree", 10);
        q_common.filter.exclude_statuses = Some(vec!["injected".into()]);
        let r_approx = eng.search(&q_common).unwrap();
        assert_eq!(r_approx.hits.len(), 10);
        assert!(r_approx.hits.iter().all(|h| h.id % 2 == 1));
        q_common.need_exact_total = true;
        q_common.need_facets = true;
        let r_exact = eng.search(&q_common).unwrap();
        assert_eq!(r_exact.total_hits, 200);
        assert_eq!(r_exact.facets.as_ref().unwrap().statuses, vec![("other".to_string(), 200)]);

        // 3. Match-all with pure exclude_statuses + live delete tombstone combined.
        eng.delete_live(5).unwrap();
        let mut q_all = parse_query("*", 5);
        q_all.filter.exclude_statuses = Some(vec!["injected".into()]);
        let r_all = eng.search(&q_all).unwrap();
        assert_eq!(r_all.total_hits, 199);
        assert_eq!(r_all.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1, 3, 7, 9, 11]);

        // 4. Positive broad filter + rare term (tests sparse-block `fbm.contains` crossover).
        let mut q_pos = parse_query("bluelake", 10);
        q_pos.filter.category = Some("code".into());
        q_pos.need_exact_total = true;
        let r_pos = eng.search(&q_pos).unwrap();
        // i=5 deleted; i=200 (200%3==2 code), i=395 (395%3==2 code)
        assert_eq!(r_pos.total_hits, 2);

        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_term_cluster_and_prefix_snippet_highlighting() {
        let dir = std::env::temp_dir().join(format!("talon_snip_multi_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let filler = "unrelated context text ".repeat(20);
        let docs = vec![DocInput {
            id: 1,
            title: "Session Notes".into(),
            body: format!(
                "Early mention of Tank alone. {filler} Later decision: Tank Dell rejected as stale during cleanup. Also worktree and worktrees stay isolated."
            ),
            ..DocInput::default()
        }];
        let (eng, _) = TalonEngine::build_from_docs_with_schema(
            &docs,
            &dir,
            IndexSchema { language: StemmerMode::None, ..IndexSchema::default() },
            1,
        )
        .unwrap();

        // 1. Multi-term Terms query must center on the densest cluster and wrap ALL matched terms.
        let mut q_multi = parse_query("Tank Dell rejected stale", 5);
        if let QueryKind::Terms { ref mut highlight, .. } = q_multi.query {
            *highlight = true;
        }
        q_multi.highlight_pre = Some(">>>".into());
        q_multi.highlight_post = Some("<<<".into());
        q_multi.snippet_chars = Some(120);
        let r_multi = eng.search(&q_multi).unwrap();
        let sn = r_multi.hits[0].snippet.as_deref().expect("multi-term snippet present");
        assert!(sn.contains(">>>Tank<<<"), "missing Tank highlight: {sn:?}");
        assert!(sn.contains(">>>Dell<<<"), "missing Dell highlight: {sn:?}");
        assert!(sn.contains(">>>rejected<<<"), "missing rejected highlight: {sn:?}");
        assert!(sn.contains(">>>stale<<<"), "missing stale highlight: {sn:?}");

        // 2. Prefix query (`worktree*`) with highlight must produce a highlighted snippet.
        let parsed_pfx = ParsedSearchRequest {
            query: "worktree*".into(),
            limit: 5,
            highlight: true,
            highlight_pre: Some(">>>".into()),
            highlight_post: Some("<<<".into()),
            ..ParsedSearchRequest::default()
        };
        let r_pfx = eng.search(&parsed_pfx.into_search_request(eng.mapper()).unwrap()).unwrap();
        let pfx_sn = r_pfx.hits[0].snippet.as_deref().expect("prefix snippet present");
        assert!(
            pfx_sn.contains(">>>worktree<<<") && pfx_sn.contains(">>>worktrees<<<"),
            "prefix highlights missing: {pfx_sn:?}"
        );

        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn phrases_and_typos_stay_in_the_field_asked_for() {
        let dir = std::env::temp_dir().join(format!("talon_scope_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let eng = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let doc = |id: u64, title: &str, code: &str, body: &str| DocInput {
            id,
            title: title.into(),
            code: code.into(),
            body: body.into(),
            ..DocInput::default()
        };
        eng.upsert_batch_live(vec![
            doc(1, "Handbook", "", "about paid family leave"),
            doc(2, "Paid family leave", "", "handbook"),
            doc(3, "Paid", "family leave", "nothing"),
            doc(4, "paid family leave", "", "paid family leave"),
            doc(5, "leave paid", "", "family"),
        ])
        .unwrap();
        for place in ["memory", "a segment"] {
            for (query, want) in [
                ("\"paid family leave\"", vec![1, 2, 4]),
                ("@title \"paid family leave\"", vec![2, 4]),
                ("@body \"paid family leave\"", vec![1, 4]),
                ("@code \"family leave\"", vec![3]),
                ("@(title,code) \"family leave\"", vec![2, 3, 4]),
                ("@title \"family paid\"~3", vec![]),
                ("@title \"paid leave\"~3", vec![2, 4]),
                ("@body \"handbook\"", vec![2]),
                ("@title handbok~1", vec![1]),
                ("@body handbok~1", vec![2]),
                ("@code ~leav", vec![3]),
                ("handbok~1", vec![1, 2]),
            ] {
                for exact in [false, true] {
                    let mut req = parse_query(query, 10);
                    req.need_exact_total = exact;
                    let found = eng.search(&req).unwrap();
                    let mut ids: Vec<u64> = found.hits.iter().map(|h| h.id).collect();
                    ids.sort_unstable();
                    assert_eq!(ids, want, "{query} in {place}, exact {exact}");
                    assert_eq!(found.total_hits as usize, want.len(), "{query} in {place}");
                }
            }
            eng.flush_l0(1).unwrap();
        }
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_the_same_in_memory_and_in_a_segment() {
        let dir = std::env::temp_dir().join(format!("talon_same_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let synonyms = vec![vec!["Road".into(), "οδος".into()]].into();
        let schema = IndexSchema { synonyms, ..IndexSchema::default() };
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let doc = |id: u64, title: &str, body: &str| DocInput {
            id,
            title: title.into(),
            body: body.into(),
            ..DocInput::default()
        };
        eng.upsert_batch_live(vec![
            doc(1, "leave", "leaving early"),
            doc(2, "ΟΔΟΣ", "ΚΑΛΟΣ"),
            doc(3, "İstanbul", "plain"),
            doc(4, "οδος", "small"),
            doc(5, "road", "works"),
        ])
        .unwrap();
        for place in ["memory", "a segment"] {
            for (query, want) in [
                // The body's word is no word of the title, though both have one stem.
                ("@title *leaving*", vec![]),
                ("@title *leav*", vec![1]),
                ("@title leaving*", vec![]),
                ("@title leav*", vec![1]),
                ("@code leaving*", vec![]),
                ("leaving*", vec![1]),
                ("*leaving*", vec![1]),
                // Every form of the last sigma.
                ("ΟΔΟΣ", vec![2, 4, 5]),
                ("ΚΑΛΟΣ", vec![2]),
                ("ΟΔΟΣ*", vec![2, 4]),
                ("*ΔΟΣ*", vec![2, 4]),
                ("ΟΔΟΣ~1", vec![2, 4]),
                ("\"ΟΔΟΣ\"", vec![2, 4]),
                ("*eav* *ΔΟΣ*", vec![]),
                ("plain -ΟΔΟΣ", vec![3]),
                ("leave | ΟΔΟΣ", vec![1, 2, 4, 5]),
                ("οδος", vec![2, 4, 5]),
                ("İstanbul", vec![3]),
                // Synonyms, whichever form the settings have.
                ("road", vec![2, 4, 5]),
            ] {
                let found = eng.search(&parse_query(query, 10)).unwrap();
                let mut ids: Vec<u64> = found.hits.iter().map(|h| h.id).collect();
                ids.sort_unstable();
                assert_eq!(ids, want, "{query} in {place}");
            }
            eng.flush_l0(1).unwrap();
        }
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    /// With title words as most of the words, and as few of them.
    #[test]
    fn substrings_find_the_same_documents_as_reading_every_word() {
        for title_every in [1usize, 7] {
            let dir = std::env::temp_dir()
                .join(format!("talon_substrings_{title_every}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let mut seed = 7u64;
            let mut word = || {
                let mut w = String::new();
                for _ in 0..4 + seed % 5 {
                    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040);
                    w.push(char::from(b'a' + ((seed >> 33) % 12) as u8));
                }
                w
            };
            let mut docs: Vec<DocInput> = (0..6000usize)
                .map(|i| DocInput {
                    id: i as u64 + 1,
                    title: if i % title_every == 0 { word() } else { String::new() },
                    body: word(),
                    ..DocInput::default()
                })
                .collect();
            docs[0].title = "zürichqxz".into();
            docs[7].title = format!("{}qxz", "k".repeat(300));
            docs[9].code = "zzyqxz".into();
            let schema = IndexSchema { language: StemmerMode::None, ..IndexSchema::default() };
            let (eng, _) =
                TalonEngine::build_from_docs_with_schema(&docs, &dir, schema, 2).unwrap();
            let four = docs[20].body[..4].to_owned();
            for needle in ["ab", "abc", four.as_str(), "aaa", "zz", "qxz", "üri"] {
                for title_only in [false, true] {
                    let field = if title_only { "@(title,code) " } else { "" };
                    let want: Vec<u64> = docs
                        .iter()
                        .filter(|d| {
                            let has = |t: &str| {
                                crate::analyzer::lowercase(t)
                                    .contains(&crate::analyzer::lowercase(needle))
                            };
                            has(&d.title) || has(&d.code) || (!title_only && has(&d.body))
                        })
                        .map(|d| d.id)
                        .collect();
                    assert!(title_only || !want.is_empty(), "{needle} is in no document");
                    let found =
                        eng.search(&parse_query(&format!("{field}*{needle}*"), 1000)).unwrap();
                    let mut got: Vec<u64> = found.hits.iter().map(|h| h.id).collect();
                    got.sort_unstable();
                    assert_eq!(got, want, "{field}*{needle}*, titles {title_every}");
                }
            }
            drop(eng);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn multi_term_infix_and_or_partial_substrings_and_field_masks() {
        let dir = std::env::temp_dir().join(format!("talon_multi_infix_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let docs = vec![
            DocInput {
                id: 1,
                title: "Acme Healthcare Group".into(),
                code: "ACCT-1".into(),
                body: "Admin contact Aaron Queen manages overtime policy".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 2,
                title: "Summit Health Partners".into(),
                code: "ACCT-2".into(),
                body: "Regional minimum wage schedule".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 3,
                title: "Northstar Care Services".into(),
                code: "ACCT-3".into(),
                body: "Aaron Smith handles benefits".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 4,
                title: "Apex Health Care Clinic".into(),
                code: "HEALTHCARE-4".into(),
                body: "Inactive archive entry".into(),
                ..DocInput::default()
            },
        ];
        let (eng, _) = TalonEngine::build_from_docs_with_schema(
            &docs,
            &dir,
            IndexSchema { language: StemmerMode::None, ..IndexSchema::default() },
            1,
        )
        .unwrap();

        // 1. Multi-term infix OR (`*overtime*|*wage*` and `*overtime* OR *wage*`)
        for q_str in ["*overtime*|*wage*", "*overtime* | *wage*", "*overtime* OR *wage*"] {
            let r = eng.search(&parse_query(q_str, 10)).unwrap();
            let mut ids: Vec<u64> = r.hits.iter().map(|h| h.id).collect();
            ids.sort_unstable();
            assert_eq!(ids, vec![1, 2], "query `{q_str}` expected [1, 2], got {ids:?}");
        }

        // 2. Multi-term infix AND (`*health* *care*` and `*health* AND *care*`)
        for q_str in ["*health* *care*", "*health* AND *care*"] {
            let r = eng.search(&parse_query(q_str, 10)).unwrap();
            let mut ids: Vec<u64> = r.hits.iter().map(|h| h.id).collect();
            ids.sort_unstable();
            assert_eq!(ids, vec![1, 4], "query `{q_str}` expected [1, 4], got {ids:?}");
        }

        // 3. Partial substrings (`*ealth* *car*` and `*aron* *ueen*`)
        let r_partial = eng.search(&parse_query("*ealth* *car*", 10)).unwrap();
        let mut partial_ids: Vec<u64> = r_partial.hits.iter().map(|h| h.id).collect();
        partial_ids.sort_unstable();
        assert_eq!(partial_ids, vec![1, 4]);

        let r_name = eng.search(&parse_query("*aron* *ueen*", 10)).unwrap();
        assert_eq!(r_name.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1]);

        // 4. Field mask (`@title *ealth* *car*`, `@(title,code) *aron* *ueen*`)
        let r_title = eng.search(&parse_query("@title *ealth* *car*", 10)).unwrap();
        let mut title_ids: Vec<u64> = r_title.hits.iter().map(|h| h.id).collect();
        title_ids.sort_unstable();
        assert_eq!(title_ids, vec![1, 4]);
        let r_tc_miss = eng.search(&parse_query("@(title,code) *aron* *ueen*", 10)).unwrap();
        assert!(r_tc_miss.hits.is_empty(), "aaron/queen only appear in body");

        // 5. Exclusion (`*health* *care* -inactive`)
        let r_excl = eng.search(&parse_query("*health* *care* -inactive", 10)).unwrap();
        assert_eq!(r_excl.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1]);

        // 6. Live L0 upsert + multi-segment parity for both infix OR and infix AND
        eng.upsert_live(DocInput {
            id: 5,
            title: "Bright Healthcare Clinic".into(),
            code: "ACCT-5".into(),
            body: "Live L0 overtime review".into(),
            ..DocInput::default()
        })
        .unwrap();
        let r_l0_and = eng.search(&parse_query("*ealth* *car*", 10)).unwrap();
        let mut l0_and_ids: Vec<u64> = r_l0_and.hits.iter().map(|h| h.id).collect();
        l0_and_ids.sort_unstable();
        assert_eq!(l0_and_ids, vec![1, 4, 5]);

        let r_l0_or = eng.search(&parse_query("*overtime*|*wage*", 10)).unwrap();
        let mut l0_or_ids: Vec<u64> = r_l0_or.hits.iter().map(|h| h.id).collect();
        l0_or_ids.sort_unstable();
        assert_eq!(l0_or_ids, vec![1, 2, 5]);

        // Flush L0 -> 2 segments and verify identical results across segments
        eng.flush_l0(1).unwrap();
        let r_multi_seg = eng.search(&parse_query("*ealth* *car*", 10)).unwrap();
        let mut ms_ids: Vec<u64> = r_multi_seg.hits.iter().map(|h| h.id).collect();
        ms_ids.sort_unstable();
        assert_eq!(ms_ids, vec![1, 4, 5]);

        // 7. Refused build_from_docs_with_schema against an already-locked index must not wipe WAL/segments.
        let blocked = TalonEngine::build_from_docs_with_schema(
            &[DocInput { id: 99, title: "Overwrite Attempt".into(), ..DocInput::default() }],
            &dir,
            IndexSchema::default(),
            1,
        );
        assert!(blocked.is_err(), "expected writer.lock to refuse concurrent build");
        assert!(eng.get_doc(1).unwrap().is_some() && eng.get_doc(99).unwrap().is_none());

        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave1b_cliffs_infix_snippets_l0_proximity_and_clean_compact() {
        let dir = std::env::temp_dir().join(format!("talon_wave1b_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema = IndexSchema::default();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();

        // 1. L0 proximity boost: adjacent title terms must outrank distant body terms BEFORE flush.
        eng.upsert_batch_live(vec![
            DocInput {
                id: 10,
                tenant_id: 1,
                category: "policy".into(),
                status: "active".into(),
                year: 2026,
                title: "Policy Overview".into(),
                body: "family benefits alpha beta gamma delta epsilon zeta eta theta leave rules"
                    .into(),
                ..DocInput::default()
            },
            DocInput {
                id: 11,
                tenant_id: 1,
                category: "policy".into(),
                status: "active".into(),
                year: 2026,
                title: "Family Leave".into(),
                body: "family leave overview".into(),
                ..DocInput::default()
            },
        ])
        .unwrap();
        let l0_prox = eng.search(&parse_query("family leave", 5)).unwrap();
        assert_eq!(
            l0_prox.hits[0].id, 11,
            "adjacent title L0 doc must rank #1 via proximity boost"
        );
        assert!(l0_prox.hits[0].score > l0_prox.hits[1].score);

        // 2. Multi-segment MatchAll tie-breaking parity + clean compact() no-op + infix snippets.
        let seg1_docs: Vec<DocInput> = (100..180)
            .map(|i| DocInput {
                id: i,
                tenant_id: (i % 3) as u32,
                category: "law".into(),
                status: "active".into(),
                year: 2025 + (i % 2) as u32,
                title: format!("Overtime Rule {i}"),
                body: format!("broadterm{i} wages and overtime compliance section {i}"),
                ..DocInput::default()
            })
            .collect();
        eng.ingest_segment_from_docs(&seg1_docs, 1).unwrap();
        let seg2_docs: Vec<DocInput> = (200..280)
            .map(|i| DocInput {
                id: i,
                tenant_id: (i % 3) as u32,
                category: "law".into(),
                status: "active".into(),
                year: 2025 + (i % 2) as u32,
                title: format!("Wage Guide {i}"),
                body: format!("broadterm{i} overtime wage rules section {i}"),
                ..DocInput::default()
            })
            .collect();
        eng.ingest_segment_from_docs(&seg2_docs, 1).unwrap();
        eng.flush_l0(1).unwrap();

        // Multi-segment MatchAll order must match post-compaction single-segment order identically.
        let before_compact_ids: Vec<u64> =
            eng.search(&parse_query("*", 25)).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(before_compact_ids.len(), 25);

        // Broad infix OR (>64 distinct terms matching *broadterm*) hits search_or_exact O(N log K) path.
        let mut broad_req = parse_query("*broadterm*", 10);
        if let QueryKind::Infix { ref mut highlight, .. } = broad_req.query {
            *highlight = true;
        }
        let broad_res = eng.search(&broad_req).unwrap();
        assert_eq!(broad_res.hits.len(), 10);
        assert!(
            broad_res.hits[0].snippet.as_deref().is_some_and(|s| s.contains("<mark>broadterm")),
            "Infix highlight must emit <mark> snippet: {:?}",
            broad_res.hits[0].snippet
        );

        // Multi-term infix OR & AND snippets (`highlight: true`).
        let mut infix_or = parse_query("*overtime*|*wage*", 5);
        if let QueryKind::InfixTerms { ref mut highlight, .. } = infix_or.query {
            *highlight = true;
        }
        let ior_res = eng.search(&infix_or).unwrap();
        assert_eq!(ior_res.hits.len(), 5);
        assert!(
            ior_res.hits.iter().all(|h| h.snippet.as_deref().is_some_and(|s| s.contains("<mark>"))),
            "InfixTerms highlight must return snippets for every hit"
        );

        // Compact down to 1 segment and confirm exact MatchAll parity + clean no-op second compact.
        eng.compact(1).unwrap();
        let after_compact_ids: Vec<u64> =
            eng.search(&parse_query("*", 25)).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(
            before_compact_ids, after_compact_ids,
            "k-way multi-segment MatchAll merge must match single-segment canonical order"
        );
        let gen_before = eng.snap.load().generation;
        eng.compact(1).unwrap();
        let gen_after = eng.snap.load().generation;
        assert_eq!(
            gen_before, gen_after,
            "compact() on already clean 1-segment index must be a no-op"
        );

        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zonemaps_keep_year_and_term_searches_exact_across_segments() {
        let dir = std::env::temp_dir().join(format!("talon_zonemap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let eng = TalonEngine::open_or_create(&dir, IndexSchema::default()).unwrap();
        // Three segments, each with its own year and its own edge word outside the others' ranges.
        for (seg, (year, edge)) in
            [(2001u32, "apple"), (2010, "mango"), (2020, "zebra")].iter().enumerate()
        {
            let docs: Vec<DocInput> = (0..20)
                .map(|i| DocInput {
                    id: (seg * 20 + i + 1) as u64,
                    year: *year,
                    status: "active".into(),
                    title: format!("sharedword {edge} {i}"),
                    body: format!("sharedword body {edge} text {i}"),
                    ..DocInput::default()
                })
                .collect();
            eng.ingest_segment_from_docs(&docs, 2).unwrap();
        }
        assert_eq!(eng.segment_count(), 3);
        // Every non-empty segment on disk says its year bounds.
        let mut bounds = Vec::new();
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let meta_path = entry.path().join("meta.json");
            if entry.file_name().to_string_lossy().starts_with("seg_") && meta_path.exists() {
                let meta: SegmentMeta =
                    serde_json::from_slice(&fs::read(meta_path).unwrap()).unwrap();
                if meta.doc_count > 0 {
                    bounds.push((meta.year_min, meta.year_max));
                    assert!(!meta.first_term.is_empty() && !meta.last_term.is_empty());
                }
            }
        }
        bounds.sort_unstable();
        assert_eq!(
            bounds,
            vec![(Some(2001), Some(2001)), (Some(2010), Some(2010)), (Some(2020), Some(2020))]
        );

        let ids_of = |req: SearchRequest| -> Vec<u64> {
            let mut ids: Vec<u64> =
                eng.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
            ids.sort_unstable();
            ids
        };
        // A year range in one segment finds only its documents, by the zonemap or not.
        let mut req = parse_query("sharedword", 100);
        req.filter.year_min = Some(2010);
        req.filter.year_max = Some(2010);
        assert_eq!(ids_of(req), (21..=40).collect::<Vec<u64>>());
        // A year range outside every segment finds nothing.
        let mut req = parse_query("sharedword", 100);
        req.filter.year_min = Some(1990);
        req.filter.year_max = Some(1999);
        assert_eq!(ids_of(req), Vec::<u64>::new());
        // One-sided ranges keep their exact meaning at the bounds.
        let mut req = parse_query("sharedword", 100);
        req.filter.year_min = Some(2020);
        assert_eq!(ids_of(req), (41..=60).collect::<Vec<u64>>());
        let mut req = parse_query("sharedword", 100);
        req.filter.year_max = Some(2001);
        assert_eq!(ids_of(req), (1..=20).collect::<Vec<u64>>());
        // Edge words are found in their own segment only; words outside every range find nothing.
        assert_eq!(ids_of(parse_query("zebra", 100)), (41..=60).collect::<Vec<u64>>());
        assert_eq!(ids_of(parse_query("apple", 100)), (1..=20).collect::<Vec<u64>>());
        assert_eq!(ids_of(parse_query("quuxle", 100)), Vec::<u64>::new());
        assert_eq!(ids_of(parse_query("zzabsent", 100)), Vec::<u64>::new());
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A year-0 document sits in no chunk year list (`DocPacker::add` lists only nonzero
    /// years; it joins the year-0 bitmap through `add_rest`), so the zonemap must still say
    /// 0 for a segment holding one. Otherwise a `year_max` below its other years would skip
    /// the segment and lose it.
    #[test]
    fn zonemap_bounds_include_year_zero_documents() {
        let dir = std::env::temp_dir().join(format!("talon_zonemap_year0_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let eng = TalonEngine::open_or_create(&dir, IndexSchema::default()).unwrap();
        let docs: Vec<DocInput> = vec![
            DocInput { id: 1, year: 0, title: "sharedword yearless".into(), ..DocInput::default() },
            DocInput { id: 2, year: 2010, title: "sharedword dated".into(), ..DocInput::default() },
        ];
        eng.ingest_segment_from_docs(&docs, 1).unwrap();
        assert_eq!(eng.segment_count(), 1);
        let mut written = Vec::new();
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir()
                && entry.file_name().to_string_lossy().starts_with("seg_")
                && path.join("meta.json").exists()
            {
                let meta: SegmentMeta =
                    serde_json::from_slice(&fs::read(path.join("meta.json")).unwrap()).unwrap();
                if meta.doc_count > 0 {
                    written.push(meta);
                }
            }
        }
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].year_min, Some(0));
        assert_eq!(written[0].year_max, Some(2010));

        // search: a year range ending below 2010 still finds the year-0 document.
        let mut req = parse_query("sharedword", 100);
        req.filter.year_max = Some(2005);
        let hits: Vec<u64> = eng.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(hits, vec![1]);
        // searchIds: the ids path skips the same way and must not lose it either.
        let mut found = eng.search_ids(&req, None).unwrap();
        let mut ids = Vec::new();
        while found.left() > 0 {
            found.read_numbers(&mut ids);
        }
        assert_eq!(ids, vec![1]);
        // And a range starting after 2010 finds nothing, in both paths.
        let mut req = parse_query("sharedword", 100);
        req.filter.year_min = Some(2011);
        assert_eq!(eng.search(&req).unwrap().total_hits, 0);
        assert_eq!(eng.search_ids(&req, None).unwrap().total(), 0);
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_of_deleted_documents_is_what_was_written_whatever_an_older_one_holds() {
        let dir = std::env::temp_dir().join(format!("talon_tombs_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let load = |bytes: &[u8]| {
            fs::write(dir.join("tomb"), bytes).unwrap();
            load_tombstone_file(&dir, Some("tomb"))
        };
        // Many documents are kept as one bit each, so the end of an older file can hold anything.
        let mut dead: RoaringBitmap = (0..10_000).collect();
        for (byte, bits) in b"TSUM1234".iter().enumerate() {
            dead.extend(
                (0..8).filter(|bit| bits >> bit & 1 == 1).map(|bit| 65_472 + byte as u32 * 8 + bit),
            );
        }
        let mut older = Vec::new();
        dead.serialize_into(&mut older).unwrap();
        assert!(older.ends_with(b"TSUM1234"));
        assert_eq!(load(&older).unwrap(), dead);

        write_tombstone_file(&dir, "tomb", &dead).unwrap();
        let written = fs::read(dir.join("tomb")).unwrap();
        assert_eq!(load(&written).unwrap(), dead);
        for left in (0..20).chain(written.len() - 20..written.len()) {
            assert!(load(&written[..left]).is_err(), "{left} of {}", written.len());
        }
        for at in (0..20).chain(written.len() - 20..written.len()) {
            let mut wrong = written.clone();
            wrong[at] ^= 1;
            assert!(load(&wrong).is_err(), "byte {at}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_private_part_that_is_a_link_is_refused() {
        let root = std::env::temp_dir().join(format!("talon_private_link_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (dir, outside) = (root.join("index"), root.join("outside"));
        fs::create_dir_all(&outside).unwrap();
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields":{"name":"title","notes":"private"}}"#).unwrap();
        drop(TalonEngine::create_empty(&dir, schema).unwrap());
        fs::remove_dir_all(dir.join("private")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("private")).unwrap();
        for opened in [TalonEngine::open(&dir), TalonEngine::open_read_only_live(&dir)] {
            assert!(opened.err().unwrap().to_string().contains("is a link"));
        }
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn in_memory_private_fields_share_id_key_for_text_ids() {
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "slug": "text_id", "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::in_memory(schema).unwrap();
        let docs = eng
            .mapper()
            .parse_docs(br#"[{"slug":"item-1","title":"Widget","notes":"secretneedle"}]"#)
            .unwrap();
        eng.upsert_batch_live(docs).unwrap();
        let pub_req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secretneedle".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            ..Default::default()
        };
        assert!(eng.search(&pub_req).unwrap().hits.is_empty());
        let priv_req = SearchRequest { include_private: true, ..pub_req };
        let resp = eng.search(&priv_req).unwrap();
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(resp.hits[0].key.as_deref(), Some("item-1"));
        assert_eq!(resp.hits[0].doc.as_ref().unwrap().title, "Widget");
    }

    #[test]
    fn include_private_hydration_uses_the_pinned_generation() {
        let dir = std::env::temp_dir().join(format!("talon_priv_pin_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let doc = |title: &str| {
            let payload = format!(r#"[{{"id":1,"title":"{title}","notes":"secretneedle"}}]"#);
            eng.mapper().parse_docs(payload.as_bytes()).unwrap()
        };
        eng.upsert_batch_live(doc("Pinned Title")).unwrap();

        // Publish a new generation between the private sub-search and hydration.
        let next = std::sync::atomic::AtomicUsize::new(0);
        let titles = ["Later Title", "Final Title"];
        let hook: maintenance::Hook = Arc::new(move |core, at, _| {
            if at != "before private hydration" {
                return;
            }
            let i = next.fetch_add(1, Ordering::Relaxed);
            if let Some(title) = titles.get(i) {
                let payload = format!(r#"[{{"id":1,"title":"{title}","notes":"secretneedle"}}]"#);
                let docs = core.mapper().parse_docs(payload.as_bytes()).unwrap();
                core.upsert_batch_live(docs).unwrap();
            }
        });
        *eng.crash_test.lock() = Some(hook);

        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secretneedle".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        let resp = eng.search(&req).unwrap();
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(
            resp.hits[0].doc.as_ref().unwrap().title,
            "Pinned Title",
            "search must hydrate from the generation pinned before the private sub-search"
        );
        let resp = eng.search_unclamped(&req).unwrap();
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(
            resp.hits[0].doc.as_ref().unwrap().title,
            "Later Title",
            "search_unclamped must hydrate from the generation pinned before the private sub-search"
        );
        *eng.crash_test.lock() = None;
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Prime a hydrated search, optionally reassign its document, then pause publication of
    /// a segment between the primary and companion. Both search methods must finish without
    /// the writer, and no completed reassignment may be rolled back by a cached response.
    #[test]
    fn include_private_pair_survives_paused_segment_ingest() {
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("talon_priv_pause_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private", "shop": "customer" },
            "require_customer_filter": true
        }))
        .unwrap();
        let writer = TalonEngine::create_empty(&dir, schema).unwrap();
        let doc = |id: u64, shop: u32, notes: &str| {
            let data = serde_json::json!([{"id":id, "shop":shop, "title":"Item", "notes":notes}]);
            writer.mapper().docs_from_value(data).unwrap()
        };
        let mut req = crate::parser::parse_query("oldterm", 10);
        req.include_private = true;
        req.include_docs = true;
        req.filter.tenant_id = Some(1);
        let mut failures = Vec::new();
        for via_reader in [false, true] {
            if via_reader && !cfg!(unix) {
                continue;
            }
            for reassign in [false, true] {
                writer.ingest_segment_from_docs(&doc(1, 1, "oldterm"), 1).unwrap();
                let reader = via_reader.then(|| TalonEngine::open_read_only_live(&dir).unwrap());
                let handle = reader.as_ref().unwrap_or(&writer);
                let primed = handle.search(&req).unwrap();
                assert_eq!(primed.hits.len(), 1);
                assert_eq!(primed.hits[0].doc.as_ref().unwrap().tenant_id, 1);
                let batch = if reassign {
                    writer.ingest_segment_from_docs(&doc(1, 2, "oldterm"), 1).unwrap();
                    // Leave the primed handle untouched until the unrelated write pauses.
                    doc(2, 2, "unrelated")
                } else {
                    doc(1, 1, "newterm")
                };
                let companion = writer.private.as_ref().unwrap().load_full();
                let (target, pause_at) = if via_reader {
                    (&companion.core, "before the manifest")
                } else {
                    (&writer.core, "after the log")
                };
                let (paused, started) = mpsc::channel();
                let (release, resume) = mpsc::channel::<()>();
                let resume = std::sync::Mutex::new(resume);
                *target.crash_test.lock() = Some(Arc::new(move |_, at, _| {
                    if at == pause_at {
                        let _ = paused.send(());
                        let _ = resume.lock().unwrap().recv_timeout(Duration::from_secs(10));
                    }
                }));
                let during = std::thread::scope(|scope| {
                    let write = scope.spawn(|| writer.ingest_segment_from_docs(&batch, 1));
                    started.recv_timeout(Duration::from_secs(5)).expect("writer never paused");
                    let (tx, rx) = mpsc::channel();
                    let req = &req;
                    scope.spawn(move || {
                        let _ = tx.send([handle.search(req), handle.search_unclamped(req)]);
                    });
                    let result = rx.recv_timeout(Duration::from_secs(2));
                    drop(release);
                    write.join().unwrap().unwrap();
                    result.expect("search waited for the paused writer")
                });
                *target.crash_test.lock() = None;
                for (method, result) in ["search", "search_unclamped"].into_iter().zip(during) {
                    if !result.is_err_and(|err| err.to_string().contains("retry the search")) {
                        failures.push((via_reader, reassign, method));
                    }
                }
                for after in [handle.search(&req), handle.search_unclamped(&req)] {
                    assert!(after.unwrap().hits.is_empty());
                }
                if reassign {
                    let mut other = req.clone();
                    other.filter.tenant_id = Some(2);
                    let found = handle.search(&other).unwrap();
                    assert_eq!(found.hits.len(), 1);
                    assert_eq!(found.hits[0].doc.as_ref().unwrap().tenant_id, 2);
                }
            }
        }
        drop(writer);
        let _ = fs::remove_dir_all(&dir);
        assert!(failures.is_empty(), "expected a retry (reader, reassigned, method): {failures:?}");
    }

    /// A live reader's no-document private searches must not refresh (or fail on) the primary:
    /// only the hydration path needs a primary snapshot.
    #[cfg(unix)]
    #[test]
    fn include_private_no_docs_search_does_not_refresh_primary() {
        let dir = std::env::temp_dir().join(format!("talon_priv_nodocs_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let writer = TalonEngine::create_empty(&dir, schema).unwrap();
        let d1 =
            writer.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"v1secret"}]"#).unwrap();
        writer.upsert_batch_live(d1).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let before = reader.version();

        let d2 =
            writer.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"v2secret"}]"#).unwrap();
        writer.upsert_batch_live(d2).unwrap();

        let req = |include_docs: bool| SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["v2secret".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs,
            include_private: true,
            ..Default::default()
        };
        assert_eq!(reader.search(&req(false)).unwrap().hits.len(), 1);
        assert_eq!(reader.version(), before, "search without documents refreshed the primary");
        assert_eq!(reader.search_unclamped(&req(false)).unwrap().hits.len(), 1);
        assert_eq!(
            reader.version(),
            before,
            "search_unclamped without documents refreshed the primary"
        );
        let with_docs = reader.search(&req(true)).unwrap();
        assert_eq!(with_docs.hits.len(), 1);
        assert!(with_docs.hits[0].doc.is_some());
        assert_ne!(reader.version(), before, "hydration path must refresh the primary");
        drop((reader, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Opens a live reader while the writer is paused between writing the new primary
    /// manifest and publishing its `state.shm` versions. The reader's primary snapshot then
    /// carries the replacement content under the old generation label; pair pinning must
    /// reject it (manifest provenance), never hydrate the removed term with the replacement
    /// title, and never block on the writer.
    #[cfg(unix)]
    #[test]
    fn include_private_reader_opened_at_manifest_hook_cannot_skew() {
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("talon_priv_manifest_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let doc = |title: &str, notes: &str| {
            let payload = format!(r#"[{{"id":1,"title":"{title}","notes":"{notes}"}}]"#);
            eng.mapper().parse_docs(payload.as_bytes()).unwrap()
        };
        eng.upsert_batch_live(doc("Old Title", "oldterm")).unwrap();
        eng.flush_l0(1).unwrap();
        let replacement = doc("Replacement Title", "newterm");

        let gate = Arc::new((std::sync::Mutex::new((false, false)), std::sync::Condvar::new()));
        let paused_once = std::sync::atomic::AtomicBool::new(false);
        let hook_gate = Arc::clone(&gate);
        let hook: maintenance::Hook = Arc::new(move |_core, at, _| {
            if at == "after the manifest" && !paused_once.swap(true, Ordering::SeqCst) {
                let mut state = hook_gate.0.lock().unwrap();
                state.0 = true;
                hook_gate.1.notify_all();
                while !state.1 {
                    state = hook_gate.1.wait(state).unwrap();
                }
            }
        });
        *eng.crash_test.lock() = Some(hook);
        let eng_ref = &eng;
        let (reader, outcomes) = std::thread::scope(|scope| {
            let _release = GateRelease(Arc::clone(&gate));
            let writer = scope.spawn(|| eng_ref.ingest_segment_from_docs(&replacement, 1));
            {
                let mut state = gate.0.lock().unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !state.0 {
                    assert!(std::time::Instant::now() < deadline, "writer never paused");
                    state = gate.1.wait_timeout(state, Duration::from_millis(100)).unwrap().0;
                }
            }
            // Opened between manifest publication and SHM publication.
            let reader = TalonEngine::open_read_only_live(&dir).unwrap();
            let req = |deadline: Option<Deadline>| SearchRequest {
                query: QueryKind::Terms {
                    terms: vec!["oldterm".into()],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                include_docs: true,
                include_private: true,
                deadline,
                ..Default::default()
            };
            // An already-expired whole-request deadline must surface as the search timeout,
            // promptly, not as a long consistency wait.
            let expired = Deadline::after(1);
            std::thread::sleep(Duration::from_millis(30));
            let started = std::time::Instant::now();
            let timed_out = reader.search(&req(Some(expired)));
            let elapsed = started.elapsed();
            let via_search = reader.search(&req(None));
            let via_unclamped = reader.search_unclamped(&req(None));
            {
                let mut state = gate.0.lock().unwrap();
                state.1 = true;
                gate.1.notify_all();
            }
            let _ = writer.join();
            (reader, (timed_out, elapsed, via_search, via_unclamped))
        });
        *eng.crash_test.lock() = None;
        let (timed_out, elapsed, via_search, via_unclamped) = outcomes;
        assert!(elapsed < Duration::from_secs(2), "expired-deadline search blocked: {elapsed:?}");
        assert!(
            is_search_timeout(timed_out.as_ref().unwrap_err()),
            "expired deadline must return the timeout error, got {timed_out:?}"
        );
        let outcomes = (via_search, via_unclamped);
        for resp in [outcomes.0, outcomes.1] {
            match resp {
                Err(_) => {}
                Ok(resp) => {
                    assert!(
                        resp.hits.iter().all(|h| {
                            h.doc.as_ref().is_none_or(|d| d.title != "Replacement Title")
                        }),
                        "reader opened at the manifest hook skewed: {resp:?}"
                    );
                }
            }
        }
        // After the write completes the pair is pinnable and the old term is gone.
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["oldterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        assert!(reader.search(&req).unwrap().hits.is_empty());
        drop((reader, eng));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A disk-backed reader with no completion stamp (companion still rebuilding) must fail
    /// closed instead of reporting a partial companion's misses as complete. Reopening with
    /// a writer rebuilds the companion and stamps it; searches then succeed.
    #[cfg(unix)]
    #[test]
    fn include_private_absent_stamp_during_rebuild_fails_closed() {
        let dir = std::env::temp_dir().join(format!("talon_priv_rebuild_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        {
            let eng = TalonEngine::create_empty(&dir, schema.clone()).unwrap();
            let docs = eng
                .mapper()
                .parse_docs(
                    br#"[{"id":1,"title":"One","notes":"firstterm"},{"id":2,"title":"Two","notes":"secondterm"}]"#,
                )
                .unwrap();
            eng.upsert_batch_live(docs).unwrap();
            eng.flush_l0(1).unwrap();
        }
        // Replace the companion with a partial one holding only doc 1, and no stamp: the
        // state a multi-batch rebuild is in between batches.
        let priv_dir = dir.join("private");
        fs::remove_dir_all(&priv_dir).unwrap();
        let mapper = DocMapper::new(&schema);
        let partial = TalonEngine::create_empty(&priv_dir, schema.full_view()).unwrap();
        let doc1 = mapper.parse_docs(br#"[{"id":1,"title":"One","notes":"firstterm"}]"#).unwrap();
        partial
            .upsert_batch_live(doc1.iter().map(|d| mapper.doc_with_private(d)).collect())
            .unwrap();
        assert!(read_private_sync(&priv_dir).is_none());
        drop(partial);

        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secondterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        assert!(
            reader.search(&req).is_err(),
            "absent stamp must fail closed, not report a partial companion's miss as complete"
        );
        assert!(reader.search_unclamped(&req).is_err());
        drop(reader);

        let rebuilt = TalonEngine::open(&dir).unwrap();
        let resp = rebuilt.search(&req).unwrap();
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(resp.hits[0].doc.as_ref().unwrap().title, "Two");
        drop(rebuilt);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Replacing the whole index directory under an open live reader must not break its
    /// private searches: detached readers keep serving their retained verified pair.
    #[cfg(unix)]
    #[test]
    fn include_private_reader_survives_directory_replacement() {
        let base = std::env::temp_dir().join(format!("talon_priv_replaced_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let make = |name: &str, title: &str, notes: &str, extra_wal: bool| {
            let eng = TalonEngine::create_empty(&base.join(name), schema.clone()).unwrap();
            let docs = eng
                .mapper()
                .parse_docs(
                    format!(r#"[{{"id":1,"title":"{title}","notes":"{notes}"}}]"#).as_bytes(),
                )
                .unwrap();
            eng.upsert_batch_live(docs).unwrap();
            eng.flush_l0(1).unwrap();
            if extra_wal {
                let docs = eng
                    .mapper()
                    .parse_docs(
                        format!(r#"[{{"id":1,"title":"{title}","notes":"{notes}"}}]"#).as_bytes(),
                    )
                    .unwrap();
                eng.upsert_batch_live(docs).unwrap();
            }
            eng
        };
        // The replacement's stamp (flushed, wal offset 0) sorts below the original reader's
        // primary version (extra WAL write after its flush).
        let old = make("index", "Earlier Title", "replacedterm", true);
        let new = make("new", "Replacement Title", "replacedterm", false);
        let stale = TalonEngine::open_read_only_live(&base.join("index")).unwrap();
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["replacedterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        let earlier = stale.search(&req).unwrap();
        assert_eq!(earlier.hits[0].doc.as_ref().unwrap().title, "Earlier Title");
        let updated = old
            .mapper()
            .parse_docs(br#"[{"id":1,"title":"Original Title","notes":"replacedterm"}]"#)
            .unwrap();
        old.upsert_batch_live(updated).unwrap();
        drop((old, new));
        let reader = TalonEngine::open_read_only_live(&base.join("index")).unwrap();
        let primed = reader.search(&req).unwrap();
        assert_eq!(primed.hits.len(), 1);
        assert_eq!(primed.hits[0].doc.as_ref().unwrap().title, "Original Title");

        fs::rename(base.join("index"), base.join("previous")).unwrap();
        fs::rename(base.join("new"), base.join("index")).unwrap();
        // Both readers lost their directory. Only one verified the final write to it.
        for result in [stale.search(&req), stale.search_unclamped(&req)] {
            let error = result.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ResourceBusy);
            assert!(error.to_string().contains("open it again and retry the search"), "{error}");
        }
        drop(stale);
        for resp in [reader.search(&req), reader.search_unclamped(&req)] {
            let resp = resp.unwrap();
            assert_eq!(resp.hits.len(), 1);
            assert_eq!(resp.hits[0].doc.as_ref().unwrap().title, "Original Title");
        }
        drop(reader);
        let _ = fs::remove_dir_all(&base);
    }

    /// The combined unprimed case: a reader opened in the manifest-before-SHM window (its
    /// primary carries replacement content under the old label), detached by replacing the
    /// directory before its first private search. With no verified pair retained it must
    /// fail closed on both hydrated paths — never serve the unverified snapshots.
    #[cfg(unix)]
    #[test]
    fn include_private_unprimed_detached_reader_fails_closed() {
        use std::time::Duration;
        let base = std::env::temp_dir().join(format!("talon_priv_detach_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let dir = base.join("index");
        let eng = TalonEngine::create_empty(&dir, schema.clone()).unwrap();
        let doc = |title: &str, notes: &str| {
            let payload = format!(r#"[{{"id":1,"title":"{title}","notes":"{notes}"}}]"#);
            eng.mapper().parse_docs(payload.as_bytes()).unwrap()
        };
        eng.upsert_batch_live(doc("Old Title", "oldterm")).unwrap();
        eng.flush_l0(1).unwrap();
        let replacement = doc("Replacement Title", "newterm");
        let other = {
            let eng2 = TalonEngine::create_empty(&base.join("new"), schema.clone()).unwrap();
            let docs = eng2
                .mapper()
                .parse_docs(br#"[{"id":9,"title":"Other","notes":"otherterm"}]"#)
                .unwrap();
            eng2.upsert_batch_live(docs).unwrap();
            eng2.flush_l0(1).unwrap();
            eng2
        };
        drop(other);

        let gate = Arc::new((std::sync::Mutex::new((false, false)), std::sync::Condvar::new()));
        let paused_once = std::sync::atomic::AtomicBool::new(false);
        let hook_gate = Arc::clone(&gate);
        let hook: maintenance::Hook = Arc::new(move |_core, at, _| {
            if at == "after the manifest" && !paused_once.swap(true, Ordering::SeqCst) {
                let mut state = hook_gate.0.lock().unwrap();
                state.0 = true;
                hook_gate.1.notify_all();
                while !state.1 {
                    state = hook_gate.1.wait(state).unwrap();
                }
            }
        });
        *eng.crash_test.lock() = Some(hook);
        let eng_ref = &eng;
        let (reader, outcomes) = std::thread::scope(|scope| {
            let _release = GateRelease(Arc::clone(&gate));
            let writer = scope.spawn(|| eng_ref.ingest_segment_from_docs(&replacement, 1));
            {
                let mut state = gate.0.lock().unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !state.0 {
                    assert!(std::time::Instant::now() < deadline, "writer never paused");
                    state = gate.1.wait_timeout(state, Duration::from_millis(100)).unwrap().0;
                }
            }
            let reader = TalonEngine::open_read_only_live(&dir).unwrap();
            let req = SearchRequest {
                query: QueryKind::Terms {
                    terms: vec!["oldterm".into()],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                include_docs: true,
                include_private: true,
                ..Default::default()
            };
            // Detach before the reader's first private search.
            fs::rename(&dir, base.join("previous")).unwrap();
            fs::rename(base.join("new"), &dir).unwrap();
            let via_search = reader.search(&req);
            let via_unclamped = reader.search_unclamped(&req);
            {
                let mut state = gate.0.lock().unwrap();
                state.1 = true;
                gate.1.notify_all();
            }
            let _ = writer.join();
            (reader, (via_search, via_unclamped))
        });
        *eng.crash_test.lock() = None;
        assert!(
            outcomes.0.is_err(),
            "unprimed detached reader must fail closed, got {:?}",
            outcomes.0.map(|r| r
                .hits
                .iter()
                .map(|h| h.doc.as_ref().map(|d| d.title.clone()))
                .collect::<Vec<_>>())
        );
        assert!(outcomes.1.is_err(), "unprimed detached reader must fail closed");
        drop((reader, eng));
        let _ = fs::remove_dir_all(&base);
    }

    /// A crash image taken after the primary WAL append but before its SHM publication
    /// (same generation, extra frames replayed) must not pair the new primary content
    /// with the old companion and stamp: both hydrated paths fail closed.
    #[test]
    fn include_private_unpublished_wal_reader_fails_closed() {
        fn copy_tree(from: &Path, to: &Path) {
            fs::create_dir_all(to).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let dest = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_tree(&entry.path(), &dest);
                } else {
                    fs::copy(entry.path(), dest).unwrap();
                }
            }
        }
        let base = std::env::temp_dir().join(format!("talon_priv_unpub_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let dir = base.join("index");
        {
            let eng = TalonEngine::create_empty(&dir, schema.clone()).unwrap();
            let docs = eng
                .mapper()
                .parse_docs(br#"[{"id":1,"title":"Old Title","notes":"oldterm"}]"#)
                .unwrap();
            eng.upsert_batch_live(docs).unwrap();
            eng.flush_l0(1).unwrap();
            eng.sync_wal().unwrap();
        }
        // Crash image: append the replacement to the WAL, then restore the published
        // labels (state.shm and all of private/) from before that write.
        let saved_shm = fs::read(dir.join("state.shm")).unwrap();
        let saved_private = base.join("saved-private");
        copy_tree(&dir.join("private"), &saved_private);
        {
            let eng = TalonEngine::open(&dir).unwrap();
            let docs = eng
                .mapper()
                .parse_docs(br#"[{"id":1,"title":"Replacement Title","notes":"newterm"}]"#)
                .unwrap();
            eng.upsert_batch_live(docs).unwrap();
        }
        fs::write(dir.join("state.shm"), saved_shm).unwrap();
        fs::remove_dir_all(dir.join("private")).unwrap();
        copy_tree(&saved_private, &dir.join("private"));
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["oldterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        // Unpublished WAL content must not pair under the old stamp, and no writer is left to publish it.
        let several = SeveralIndexes::new(vec![("a", &reader)]).unwrap();
        for refused in [reader.search(&req), several.search(&req)] {
            let error = refused.unwrap_err();
            assert_ne!(error.kind(), ErrorKind::ResourceBusy, "{error}");
            assert!(error.to_string().contains("open the index for writing once"), "{error}");
        }
        assert!(
            reader.search_unclamped(&req).is_err(),
            "unpublished WAL content must not pair under the old stamp"
        );
        drop(reader);
        let _ = fs::remove_dir_all(&base);
    }

    /// Holding the stamp mutex (as a slow `sync_wal` does during its durable stamp
    /// write) must not block a writer-handle hydrated search past its deadline: both
    /// methods return promptly while the mutex is still held.
    #[test]
    fn include_private_stamp_lock_held_search_returns_promptly() {
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("talon_priv_lock_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let docs =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"secretterm"}]"#).unwrap();
        eng.upsert_batch_live(docs).unwrap();
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secretterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        let held = eng.private_synced.lock();
        let (tx, rx) = mpsc::channel();
        let eng_ref = &eng;
        let req_ref = &req;
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _ = tx.send((eng_ref.search(req_ref), eng_ref.search_unclamped(req_ref)));
            });
            let received = rx.recv_timeout(Duration::from_secs(5));
            drop(held);
            let (via_search, via_unclamped) =
                received.expect("hydrated search blocked past 5s on the held stamp lock");
            assert!(via_search.is_err(), "held stamp lock must fail closed: {via_search:?}");
            assert!(via_unclamped.is_err(), "held stamp lock must fail closed: {via_unclamped:?}");
        });
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A transient companion sync failure during a maintenance advance must be
    /// finishable by a later successful sync, without a document write or reopen.
    #[test]
    fn include_private_pending_maintenance_advance_finishes_on_sync() {
        let dir = std::env::temp_dir().join(format!("talon_priv_pend_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let docs =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"secretterm"}]"#).unwrap();
        eng.upsert_batch_live(docs).unwrap();
        let before = eng.version();
        eng.flush_l0(1).unwrap();
        let after = eng.version();
        assert_ne!(before, after, "flush must bump the generation");
        eng.sync_wal().unwrap();
        let companion = eng.private.as_ref().unwrap().load().version();
        let after_stamp = PrivateStamp { primary: after, companion: Some(companion) };
        assert_eq!(read_private_sync(&dir.join("private")), Some(after_stamp));
        // Simulate the stamp lagging at `before` while primary published `after`.
        let lag_stamp = PrivateStamp { primary: before, companion: Some(companion) };
        *eng.private_synced.lock() = Some(lag_stamp);
        write_private_sync(&dir.join("private"), lag_stamp).unwrap();
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secretterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        assert!(eng.search(&req).is_err(), "lagging stamp must fail closed");
        // The maintenance advance fails on a transient companion sync error...
        maintenance::tests::fail_sync_after(0);
        eng.advance_private_sync(before, after);
        maintenance::tests::clear_sync_failures();
        assert_eq!(read_private_sync(&dir.join("private")), Some(lag_stamp));
        // ...and the next successful sync finishes confirming it.
        eng.sync_wal().unwrap();
        assert_eq!(
            read_private_sync(&dir.join("private")),
            Some(after_stamp),
            "successful sync must finish the pending advance"
        );
        assert_eq!(eng.search(&req).unwrap().hits.len(), 1);
        assert_eq!(eng.search_unclamped(&req).unwrap().hits.len(), 1);
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A companion-only deletion (the window inside a delete before its primary append
    /// lands) must never be certified: writer-handle searches refuse it, and a persist
    /// (`sync_wal`) in that window must not stamp the post-delete companion against the
    /// pre-delete primary for live readers either.
    #[test]
    fn include_private_companion_only_delete_never_certified_by_persist() {
        let dir = std::env::temp_dir().join(format!("talon_priv_win_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let docs =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"secretterm"}]"#).unwrap();
        eng.upsert_batch_live(docs).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secretterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        assert_eq!(reader.search(&req).unwrap().hits.len(), 1, "prime the reader");
        // The companion publishes a delete the primary has not committed.
        eng.private.as_ref().unwrap().load().delete_batch_live(&[1]).unwrap();
        assert!(eng.search(&req).is_err(), "writer search must refuse the unstamped delete");
        assert!(
            eng.search_unclamped(&req).is_err(),
            "writer search must refuse the unstamped delete"
        );
        eng.sync_wal().unwrap();
        assert!(reader.search(&req).is_err(), "persist must not certify the delete: live reader");
        assert!(
            reader.search_unclamped(&req).is_err(),
            "persist must not certify the delete: live reader"
        );
        drop((reader, eng));
        // Reopen rebuilds the companion from primary: the document is back.
        let reopened = TalonEngine::open(&dir).unwrap();
        assert_eq!(reopened.search(&req).unwrap().hits.len(), 1);
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A legacy 16-byte stamp carries no companion evidence, so a read-only open must
    /// refuse hydrated searches (a companion-only deletion may hide behind it) until a
    /// writer validates or rebuilds the companion and rewrites the stamp.
    #[test]
    fn include_private_legacy_stamp_rejects_until_writer_recovers() {
        let dir = std::env::temp_dir().join(format!("talon_priv_leg_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let docs =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"secretterm"}]"#).unwrap();
        eng.upsert_batch_live(docs).unwrap();
        let (gen, off) = eng.version();
        let mut legacy = [0u8; 16];
        legacy[..8].copy_from_slice(&gen.to_le_bytes());
        legacy[8..].copy_from_slice(&off.to_le_bytes());
        fs::write(dir.join("private").join(PRIVATE_SYNC_FILE), legacy).unwrap();
        eng.private.as_ref().unwrap().load().delete_batch_live(&[1]).unwrap();
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secretterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        drop(eng);
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        for refused in [reader.search(&req), reader.search_unclamped(&req)] {
            let error = refused.expect_err("legacy stamp must not evidence a pair");
            assert!(error.to_string().contains("open the index for writing once"), "{error}");
            assert_ne!(error.kind(), ErrorKind::ResourceBusy);
        }
        drop(reader);
        // Writer reopen rebuilds (no companion evidence to validate against) and the
        // document serves again under a current-format stamp.
        let writer = TalonEngine::open(&dir).unwrap();
        assert_eq!(writer.search(&req).unwrap().hits.len(), 1);
        drop(writer);
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        assert_eq!(reader.search(&req).unwrap().hits.len(), 1);
        drop(reader);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A log that is shorter than what was published is damage, and no write that will end soon.
    #[test]
    fn a_private_search_says_that_a_log_is_damaged() {
        let dir = std::env::temp_dir().join(format!("talon_priv_short_{}", std::process::id()));
        for log in ["l0.wal", "private/l0.wal"] {
            let _ = fs::remove_dir_all(&dir);
            let fields = serde_json::json!({ "fields": { "title": "title", "notes": "private" } });
            let eng =
                TalonEngine::create_empty(&dir, serde_json::from_value(fields).unwrap()).unwrap();
            for id in [1, 2] {
                let doc = format!(r#"[{{"id":{id},"title":"Item","notes":"secretterm"}}]"#);
                eng.upsert_batch_live(eng.mapper().parse_docs(doc.as_bytes()).unwrap()).unwrap();
            }
            drop(eng);
            let file = File::options().write(true).open(dir.join(log)).unwrap();
            file.set_len(file.metadata().unwrap().len() - 1).unwrap();
            drop(file);
            let reader = TalonEngine::open_read_only_live(&dir).unwrap();
            let several = SeveralIndexes::new(vec![("a", &reader)]).unwrap();
            let terms = vec!["secretterm".into()];
            let (require_all, field_mask) = (true, FieldMask::All);
            let req = SearchRequest {
                query: QueryKind::Terms { terms, require_all, field_mask, highlight: false },
                include_docs: true,
                include_private: true,
                ..Default::default()
            };
            for refused in
                [reader.search(&req), reader.search_unclamped(&req), several.search(&req)]
            {
                let error = refused.unwrap_err();
                assert!(is_damaged(&error), "{error}");
                let error = error.to_string();
                assert!(error.starts_with(&format!("{log} is damaged")), "{error}");
                assert_eq!(error.contains("restore a backup"), log == "l0.wal", "{error}");
            }
            if log == "private/l0.wal" {
                drop(several);
                drop(reader);
                drop(TalonEngine::open(&dir).unwrap());
                let reader = TalonEngine::open_read_only_live(&dir).unwrap();
                assert_eq!(reader.search(&req).unwrap().hits.len(), 2);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The writer deletes from the companion first, and stops before it deletes from the primary.
    #[test]
    fn a_private_search_says_that_a_writer_stopped_in_a_delete() {
        let dir = std::env::temp_dir().join(format!("talon_priv_left_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let fields = serde_json::json!({ "fields": { "title": "title", "notes": "private" } });
        let eng = TalonEngine::create_empty(&dir, serde_json::from_value(fields).unwrap()).unwrap();
        let docs = br#"[{"id":1,"title":"Item","notes":"secretterm"},{"id":2,"title":"Item","notes":"secretterm"}]"#;
        eng.upsert_batch_live(eng.mapper().parse_docs(docs).unwrap()).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let mut req = crate::parser::parse_query("secretterm", 10);
        (req.include_docs, req.include_private) = (true, true);
        eng.private.as_ref().unwrap().load().delete_live(1).unwrap();
        // The writer could still go on.
        assert_eq!(reader.search(&req).unwrap_err().kind(), ErrorKind::ResourceBusy);
        for engine in [&reader, &eng] {
            let batch = engine.search_now().unwrap();
            assert_eq!(batch(&req).unwrap_err().kind(), ErrorKind::ResourceBusy);
            // The time of the whole request is over, and another try would not get more of it.
            let over = Deadline::after(1);
            std::thread::sleep(std::time::Duration::from_millis(5));
            assert!(is_search_timeout(&engine.search_now_within(Some(&over)).err().unwrap()));
            let state = || engine.state().unwrap();
            let by_id = |hit: &SearchHit| hit.id.to_string();
            for refused in [
                engine.first_hits_in(state(), req.clone(), None),
                engine.first_hits_by(state(), req.clone(), &by_id, false),
            ] {
                assert_eq!(refused.unwrap_err().kind(), ErrorKind::ResourceBusy);
            }
            // Searches that need no document from the other index go on.
            let only_ids = SearchRequest { include_docs: false, ..req.clone() };
            assert_eq!(batch(&only_ids).unwrap().hits.len(), 1);
            assert_eq!(engine.first_hits(only_ids, None).unwrap().0.len(), 1);
            let public =
                SearchRequest { include_docs: true, ..crate::parser::parse_query("item", 10) };
            assert_eq!(batch(&public).unwrap().hits.len(), 2);
        }
        drop(eng);
        let several = SeveralIndexes::new(vec![("a", &reader)]).unwrap();
        for refused in [reader.search(&req), reader.search_unclamped(&req), several.search(&req)] {
            let error = refused.unwrap_err();
            assert_ne!(error.kind(), ErrorKind::ResourceBusy, "{error}");
            assert!(error.to_string().contains("open the index for writing once"), "{error}");
        }
        // Nothing tells whether there is a writer that could go on.
        let (lock, aside) = (dir.join("writer.lock"), dir.join("aside"));
        fs::rename(&lock, &aside).unwrap();
        fs::create_dir(&lock).unwrap();
        let error = reader.search(&req).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ResourceBusy, "{error}");
        assert!(error.to_string().contains("writer.lock"), "{error}");
        fs::remove_dir(&lock).unwrap();
        fs::rename(&aside, &lock).unwrap();
        drop(several);
        drop(reader);
        drop(TalonEngine::open(&dir).unwrap());
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        assert_eq!(reader.search(&req).unwrap().hits.len(), 2);
        drop(reader);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_live_reader_says_that_it_cannot_read_a_newer_manifest() {
        let dir = std::env::temp_dir().join(format!("talon_cut_manifest_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let eng = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let docs = |id: u64| vec![DocInput { id, title: "mug".into(), ..DocInput::default() }];
        eng.upsert_batch_live(docs(1)).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        eng.upsert_batch_live(docs(2)).unwrap();
        eng.flush_l0(1).unwrap();
        let path = dir.join("manifest.json");
        let whole = fs::read(&path).unwrap();
        fs::write(&path, &whole[..whole.len() / 2]).unwrap();
        let error = reader.search(&parse_query("mug", 10)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("manifest.json"), "{error}");
        fs::write(&path, whole).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            // The root user can read it all the same.
            if fs::read(&path).is_err() {
                let error = reader.search(&parse_query("mug", 10)).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::PermissionDenied);
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert_eq!(reader.search(&parse_query("mug", 10)).unwrap().hits.len(), 2);
        drop((reader, eng));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The same for the private index, which the other searches do not need.
    #[test]
    fn a_live_reader_says_that_it_cannot_read_a_newer_private_manifest() {
        let dir = std::env::temp_dir().join(format!("talon_cut_private_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let fields = serde_json::json!({ "fields": { "title": "title", "notes": "private" } });
        let eng = TalonEngine::create_empty(&dir, serde_json::from_value(fields).unwrap()).unwrap();
        let add = |json: &[u8]| eng.upsert_batch_live(eng.mapper().parse_docs(json).unwrap());
        add(br#"[{"id":1,"title":"Mug","notes":"old"}]"#).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        add(br#"[{"id":2,"title":"Mug","notes":"new"}]"#).unwrap();
        eng.private.as_ref().unwrap().load().flush_l0(1).unwrap();
        let path = dir.join("private").join("manifest.json");
        let whole = fs::read(&path).unwrap();
        fs::write(&path, &whole[..whole.len() / 2]).unwrap();
        let public = parse_query("mug", 10);
        let private = SearchRequest { include_private: true, ..parse_query("new", 10) };
        let batch = reader.search_now().unwrap();
        assert_eq!(batch(&public).unwrap().hits.len(), 2);
        assert!(is_damaged(&batch(&private).unwrap_err()));
        assert_eq!(reader.first_hits(public, None).unwrap().0.len(), 2);
        assert!(is_damaged(&reader.search(&private).unwrap_err()));
        drop(batch);
        drop((reader, eng));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The record is in its place when the sync of the directory fails, and then the index gets another write.
    #[test]
    fn a_record_that_failed_halfway_does_not_outlive_another_write() {
        let dir = std::env::temp_dir().join(format!("talon_half_record_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let eng = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let docs = |id: u64| vec![DocInput { id, title: "mug".into(), ..DocInput::default() }];
        eng.write_from("table");
        eng.upsert_batch_live(docs(1)).unwrap();
        // The first is that of the log.
        maintenance::tests::fail_sync_after(1);
        assert!(eng.mark_complete("table").is_err());
        maintenance::tests::clear_sync_failures();
        let on_disk = || EngineCore::read_manifest(&dir).unwrap().complete;
        assert_eq!(on_disk().as_deref(), Some("table"));
        assert!(!eng.is_complete("table"));
        eng.write_from("other");
        eng.upsert_batch_live(docs(2)).unwrap();
        assert_eq!(on_disk(), None);
        drop(eng);
        assert!(!TalonEngine::open(&dir).unwrap().is_complete("table"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// As long as the manifest cannot be replaced, there is no new record to erase. One that only failed its sync
    /// counts also when there was another before.
    #[test]
    fn a_record_that_was_not_written_does_not_stop_other_writes() {
        let dir = std::env::temp_dir().join(format!("talon_no_record_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let eng = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let docs = |id: u64| vec![DocInput { id, title: "mug".into(), ..DocInput::default() }];
        let on_disk = || EngineCore::read_manifest(&dir).unwrap().complete;
        eng.upsert_batch_live(docs(1)).unwrap();
        // The new manifest is written there first.
        let blocked = dir.join("manifest.json.tmp");
        fs::create_dir(&blocked).unwrap();
        assert!(eng.mark_complete("table").is_err());
        eng.write_from("other");
        eng.upsert_batch_live(docs(2)).unwrap();
        fs::remove_dir(&blocked).unwrap();
        assert_eq!(on_disk(), None);

        eng.write_from("first");
        eng.mark_complete("first").unwrap();
        // The first is that of the log.
        maintenance::tests::fail_sync_after(1);
        assert!(eng.mark_complete("second").is_err());
        // After a power loss the record can be that of before, which a write of the second makes wrong.
        eng.write_from("second");
        maintenance::tests::fail_sync_after(0);
        assert!(eng.upsert_batch_live(docs(3)).is_err());
        maintenance::tests::clear_sync_failures();
        assert!(eng.get_doc(3).unwrap().is_none());
        eng.mark_complete("first").unwrap();
        assert_eq!(on_disk().as_deref(), Some("first"));
        maintenance::tests::fail_sync_after(1);
        assert!(eng.mark_complete("second").is_err());
        maintenance::tests::clear_sync_failures();
        assert_eq!(on_disk().as_deref(), Some("second"));
        // A write of the source that is still recorded brings its record back.
        eng.write_from("first");
        eng.upsert_batch_live(docs(3)).unwrap();
        assert_eq!(on_disk().as_deref(), Some("first"));
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    /// After a power loss the record can be that of any change that was not synced, not only of the last.
    #[test]
    fn no_write_goes_before_a_record_that_is_sure() {
        let dir = std::env::temp_dir().join(format!("talon_unsure_record_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let eng = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let docs = |id: u64| vec![DocInput { id, title: "mug".into(), ..DocInput::default() }];
        let on_disk = || EngineCore::read_manifest(&dir).unwrap().complete;
        eng.upsert_batch_live(docs(1)).unwrap();
        for source in ["first", "second"] {
            maintenance::tests::fail_sync_after(1);
            assert!(eng.mark_complete(source).is_err());
        }
        eng.write_from("second");
        maintenance::tests::fail_sync_after(0);
        assert!(eng.delete_batch_live(&[1]).is_err());
        maintenance::tests::clear_sync_failures();
        assert!(eng.get_doc(1).unwrap().is_some());

        // Erasing it can fail halfway too, and then the same record must be written again.
        eng.mark_complete("first").unwrap();
        maintenance::tests::fail_sync_after(0);
        assert!(eng.delete_batch_live(&[1]).is_err());
        maintenance::tests::clear_sync_failures();
        assert_eq!(on_disk(), None);
        eng.mark_complete("first").unwrap();
        assert_eq!(on_disk().as_deref(), Some("first"));
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The companion's own maintenance can complete autonomously (its background
    /// flush or merge thread), publishing a new companion generation with identical
    /// documents. The stamp's companion evidence must advance at that publication
    /// point itself: afterwards, hydrated searches on both the writer and a live
    /// reader keep working with no intervening persist or document write.
    #[test]
    fn include_private_searches_survive_autonomous_companion_flush() {
        let dir = std::env::temp_dir().join(format!("talon_priv_auto_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let docs =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"secretterm"}]"#).unwrap();
        eng.upsert_batch_live(docs).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secretterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        assert_eq!(reader.search(&req).unwrap().hits.len(), 1, "prime the reader");
        // The companion flushes on its own (the completion path its background thread
        // takes), publishing a new generation with identical documents. No persist
        // and no document write follows.
        eng.private.as_ref().unwrap().load().flush_l0(1).unwrap();
        assert_eq!(eng.search(&req).unwrap().hits.len(), 1, "writer must keep serving");
        assert_eq!(eng.search_unclamped(&req).unwrap().hits.len(), 1);
        assert_eq!(reader.search(&req).unwrap().hits.len(), 1, "live reader must keep serving");
        assert_eq!(reader.search_unclamped(&req).unwrap().hits.len(), 1);
        drop((reader, eng));
        let _ = fs::remove_dir_all(&dir);
    }

    /// When the follow-on advance also fails transiently, it extends the pending
    /// entry's endpoint (keeping the original confirmed starting point) instead of
    /// dropping it: one later successful sync finishes at the extended endpoint.
    #[test]
    fn include_private_pending_advance_extends_on_second_failure() {
        let dir = std::env::temp_dir().join(format!("talon_priv_ext_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let docs =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"secretterm"}]"#).unwrap();
        eng.upsert_batch_live(docs).unwrap();
        let v1 = eng.version();
        eng.flush_l0(1).unwrap();
        let v2 = eng.version();
        let lag = PrivateStamp {
            primary: v1,
            companion: Some(eng.private.as_ref().unwrap().load().version()),
        };
        *eng.private_synced.lock() = Some(lag);
        write_private_sync(&dir.join("private"), lag).unwrap();
        maintenance::tests::fail_sync_after(0);
        eng.advance_private_sync(v1, v2);
        maintenance::tests::clear_sync_failures();
        // A second consecutive advance (endpoint v2 -> v3) fails too and must extend
        // the pending entry, not strand it at v2.
        let v3 = (v2.0 + 1, v2.1);
        maintenance::tests::fail_sync_after(0);
        eng.advance_private_sync(v2, v3);
        maintenance::tests::clear_sync_failures();
        eng.sync_wal().unwrap();
        assert_eq!(
            read_private_sync(&dir.join("private")).map(|s| s.primary),
            Some(v3),
            "successful sync must finish at the extended endpoint"
        );
        assert_eq!(
            *eng.private_synced.lock(),
            Some(read_private_sync(&dir.join("private")).unwrap())
        );
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A second consecutive content-preserving generation (a merge inside one compact,
    /// after a flush advance failed transiently) chains onto the pending advance
    /// instead of stranding it: the next persist confirms the endpoint.
    #[test]
    fn include_private_pending_advance_chains_through_merge() {
        let dir = std::env::temp_dir().join(format!("talon_priv_chain_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let doc = |id: u64, notes: &str| {
            let payload = format!(r#"[{{"id":{id},"title":"Item{id}","notes":"{notes}"}}]"#);
            eng.mapper().parse_docs(payload.as_bytes()).unwrap()
        };
        eng.upsert_batch_live(doc(1, "firstsecret")).unwrap();
        eng.flush_l0(1).unwrap();
        let v2 = eng.version();
        eng.upsert_batch_live(doc(2, "secondsecret")).unwrap();
        eng.flush_l0(1).unwrap();
        let v3 = eng.version();
        assert_ne!(v2, v3);
        // Stamp lags at v2 while primary is at v3; the v2->v3 advance fails transiently.
        let lag = PrivateStamp {
            primary: v2,
            companion: Some(eng.private.as_ref().unwrap().load().version()),
        };
        *eng.private_synced.lock() = Some(lag);
        write_private_sync(&dir.join("private"), lag).unwrap();
        maintenance::tests::fail_sync_after(0);
        eng.advance_private_sync(v2, v3);
        maintenance::tests::clear_sync_failures();
        // One compact merges (v3->v4) on top of the pending advance.
        eng.compact(1).unwrap();
        let req = |term: &str| SearchRequest {
            query: QueryKind::Terms {
                terms: vec![term.into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        assert_eq!(eng.search(&req("firstsecret")).unwrap().hits.len(), 1);
        assert_eq!(eng.search_unclamped(&req("secondsecret")).unwrap().hits.len(), 1);
        assert_eq!(
            read_private_sync(&dir.join("private")).map(|s| s.primary),
            Some(eng.version()),
            "chained advance must confirm the merge endpoint"
        );
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Power loss can keep the new primary WAL and stamp while the companion loses its
    /// last append. Reopen must rebuild the companion (the stamp's companion half no
    /// longer matches the recovered companion) instead of pairing the old companion
    /// content with the new primary document.
    #[test]
    fn include_private_reopen_rebuilds_companion_that_lost_its_last_append() {
        let dir = std::env::temp_dir().join(format!("talon_priv_lost_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let doc = |title: &str, notes: &str| {
            let payload = format!(r#"[{{"id":1,"title":"{title}","notes":"{notes}"}}]"#);
            eng.mapper().parse_docs(payload.as_bytes()).unwrap()
        };
        eng.upsert_batch_live(doc("Old Title", "oldterm")).unwrap();
        let priv_wal = dir.join("private").join("l0.wal");
        let companion_len_before = fs::metadata(&priv_wal).unwrap().len();
        eng.upsert_batch_live(doc("Replacement Title", "newterm")).unwrap();
        drop(eng);
        // The crash image: companion WAL truncated to its preceding complete write,
        // primary WAL and stamp keep the replacement.
        fs::OpenOptions::new()
            .write(true)
            .open(&priv_wal)
            .unwrap()
            .set_len(companion_len_before)
            .unwrap();
        let reopened = TalonEngine::open(&dir).unwrap();
        let req = |term: &str| SearchRequest {
            query: QueryKind::Terms {
                terms: vec![term.into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        for resp in [reopened.search(&req("oldterm")), reopened.search_unclamped(&req("oldterm"))] {
            let resp = resp.unwrap();
            assert_eq!(resp.hits.len(), 0, "removed term must not hit: {resp:?}");
        }
        for resp in [reopened.search(&req("newterm")), reopened.search_unclamped(&req("newterm"))] {
            let resp = resp.unwrap();
            assert_eq!(resp.hits.len(), 1, "rebuilt companion must find the replacement: {resp:?}");
            assert_eq!(resp.hits[0].doc.as_ref().unwrap().title, "Replacement Title");
        }
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A failed primary delete append (the second WAL append of the delete) must not let a
    /// live reader report the still-present document as a completed zero-hit result, and
    /// primary stays the commit point: the document is still there after the error and
    /// after reopening (which rebuilds the companion the failed delete touched).
    #[test]
    fn include_private_failed_delete_never_reports_missing_document() {
        let dir = std::env::temp_dir().join(format!("talon_priv_del_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let docs =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"secretterm"}]"#).unwrap();
        eng.upsert_batch_live(docs).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secretterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        assert_eq!(reader.search(&req).unwrap().hits.len(), 1, "prime the reader");
        // Writes during the delete on this thread: make_room, first append, the other
        // engine's make_room, second append. Fail the second append.
        maintenance::tests::fail_write_after(3);
        let deleted = eng.write_batch_live(vec![], &[1]);
        maintenance::tests::clear_write_failures();
        assert!(deleted.is_err(), "delete must fail on the injected second append");
        for resp in [reader.search(&req), reader.search_unclamped(&req)] {
            match resp {
                Err(_) => {}
                Ok(resp) => {
                    assert!(
                        resp.hits.iter().any(|h| h.doc.as_ref().is_some_and(|d| d.title == "Item")),
                        "failed delete reported as a completed zero-hit result: {resp:?}"
                    );
                }
            }
        }
        drop((reader, eng));
        // Primary is the commit point: the failed delete never landed there, and the
        // reopen rebuilds the companion (its version no longer matches the stamp).
        let reopened = TalonEngine::open(&dir).unwrap();
        assert_eq!(reopened.search(&req).unwrap().hits.len(), 1, "document must survive");
        assert_eq!(reopened.search_unclamped(&req).unwrap().hits.len(), 1, "document must survive");
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A live reader whose primary refresh silently failed keeps the old snapshot; pair
    /// pinning must refuse it (its version is behind the stamp) on both hydrated paths,
    /// then serve the update once the WAL is readable again.
    #[cfg(unix)]
    #[test]
    fn include_private_stale_primary_after_failed_refresh_fails_closed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("talon_priv_stale_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let doc = |title: &str, notes: &str| {
            let payload = format!(r#"[{{"id":1,"title":"{title}","notes":"{notes}"}}]"#);
            eng.mapper().parse_docs(payload.as_bytes()).unwrap()
        };
        eng.upsert_batch_live(doc("Old Title", "oldsecret")).unwrap();
        eng.flush_l0(1).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let req = |term: &str| SearchRequest {
            query: QueryKind::Terms {
                terms: vec![term.into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        assert_eq!(reader.search(&req("oldsecret")).unwrap().hits.len(), 1, "prime the reader");
        eng.upsert_batch_live(doc("New Title", "newsecret")).unwrap();
        let wal = dir.join("l0.wal");
        fs::set_permissions(&wal, fs::Permissions::from_mode(0o000)).unwrap();
        // A privileged runner (root) still reads the file; the failure cannot be induced
        // this way there (the bundle tests guard the same technique the same way).
        if fs::File::open(&wal).is_err() {
            let via_search = reader.search(&req("newsecret"));
            let via_unclamped = reader.search_unclamped(&req("newsecret"));
            let several = SeveralIndexes::new(vec![("a", &reader)]).unwrap();
            for refused in [via_search, via_unclamped, several.search(&req("newsecret"))] {
                let error = refused.expect_err("stale primary must fail closed");
                assert_ne!(error.kind(), ErrorKind::ResourceBusy, "{error}");
                assert!(error.to_string().starts_with("l0.wal cannot be read"), "{error}");
            }
        }
        fs::set_permissions(&wal, fs::Permissions::from_mode(0o644)).unwrap();
        let resp = reader.search(&req("newsecret")).unwrap();
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(resp.hits[0].doc.as_ref().unwrap().title, "New Title");
        drop((reader, eng));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_private_search_names_the_list_of_deleted_documents_that_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("talon_priv_tomb_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let fields = serde_json::json!({ "fields": { "title": "title", "notes": "private" } });
        let eng = TalonEngine::create_empty(&dir, serde_json::from_value(fields).unwrap()).unwrap();
        let docs = br#"[{"id":1,"title":"Item","notes":"secretterm"},{"id":2,"title":"Item","notes":"secretterm"}]"#;
        eng.ingest_segment_from_docs(&eng.mapper().parse_docs(docs).unwrap(), 1).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let mut req = parse_query("secretterm", 10);
        (req.include_docs, req.include_private) = (true, true);
        assert_eq!(reader.search(&req).unwrap().hits.len(), 2);
        eng.delete_live(1).unwrap();
        eng.flush_l0(1).unwrap();
        let segments = EngineCore::read_manifest(&dir).unwrap().segments;
        let name = segments.into_iter().find_map(|segment| segment.tombstone_file).unwrap();
        let allow = |mode| {
            fs::set_permissions(dir.join(&name), fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o000);
        // Root reads it all the same.
        let is_refused = fs::File::open(dir.join(&name)).is_err();
        let says_so = || {
            let error = reader.search(&req).unwrap_err();
            assert_ne!(error.kind(), ErrorKind::ResourceBusy, "{error}");
            assert!(error.to_string().starts_with(&format!("{name} cannot be read")), "{error}");
        };
        if is_refused {
            says_so();
        }
        drop(eng);
        if is_refused {
            says_so();
        }
        allow(0o644);
        assert_eq!(reader.search(&req).unwrap().hits.len(), 1);
        drop(reader);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A writer that builds the private index again deletes it first, and stops there.
    #[cfg(unix)]
    #[test]
    fn a_private_search_says_that_a_writer_stopped_in_a_rebuild() {
        let dir = std::env::temp_dir().join(format!("talon_priv_gone_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let fields = serde_json::json!({ "fields": { "title": "title", "notes": "private" } });
        let eng = TalonEngine::create_empty(&dir, serde_json::from_value(fields).unwrap()).unwrap();
        let docs = br#"[{"id":1,"title":"Item","notes":"secretterm"}]"#;
        eng.upsert_batch_live(eng.mapper().parse_docs(docs).unwrap()).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let mut req = parse_query("secretterm", 10);
        (req.include_docs, req.include_private) = (true, true);
        let manifest = fs::read(dir.join("private").join("manifest.json")).unwrap();
        fs::remove_dir_all(dir.join("private")).unwrap();
        assert_eq!(reader.search(&req).unwrap_err().kind(), ErrorKind::ResourceBusy);
        drop(eng);
        let stopped = || {
            let error = reader.search(&req).unwrap_err();
            assert!(error.to_string().contains("open the index for writing once"), "{error}");
        };
        stopped();
        // It can also stop after the manifest, and before `state.shm`.
        fs::create_dir(dir.join("private")).unwrap();
        fs::write(dir.join("private").join("manifest.json"), manifest).unwrap();
        stopped();
        drop(TalonEngine::open(&dir).unwrap());
        assert_eq!(reader.search(&req).unwrap().hits.len(), 1);
        drop(reader);
        let _ = fs::remove_dir_all(&dir);
    }

    /// When the on-disk stamp write fails after both WAL appends succeeded, the writer must
    /// trust its confirmed in-memory stamp and keep serving its own acknowledged update.
    #[test]
    fn include_private_writer_survives_failed_stamp_write() {
        let dir = std::env::temp_dir().join(format!("talon_priv_stamp_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let d1 =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"v1secret"}]"#).unwrap();
        eng.upsert_batch_live(d1).unwrap();
        let stamped = read_private_sync(&dir.join("private")).unwrap();
        // Break stamp replacement: the temp path its atomic write needs is a directory.
        fs::create_dir(dir.join("private").join("primary.sync.tmp")).unwrap();
        let d2 =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"v2secret"}]"#).unwrap();
        eng.upsert_batch_live(d2).unwrap();
        assert_eq!(
            read_private_sync(&dir.join("private")),
            Some(stamped),
            "fixture: the disk stamp must be the stale one"
        );
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["v2secret".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        for resp in [eng.search(&req), eng.search_unclamped(&req)] {
            let resp = resp.unwrap();
            assert_eq!(resp.hits.len(), 1);
            assert!(resp.hits[0].doc.is_some());
        }
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_companion_rebuilds_on_reopen_after_primary_sync_mismatch() {
        let dir = std::env::temp_dir().join(format!("talon_priv_sync_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let d1 =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"oldsecret"}]"#).unwrap();
        eng.upsert_batch_live(d1).unwrap();
        let old_ver = eng.version();
        let d1_new =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"newsecret"}]"#).unwrap();
        eng.upsert_batch_live(d1_new).unwrap();
        // Simulate a stale `private/` from before the in-place update (same doc count = 1,
        // different content and older primary.sync stamp).
        let stale_doc = eng.mapper().doc_with_private(
            &eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"oldsecret"}]"#).unwrap()
                [0],
        );
        eng.private.as_ref().unwrap().load().upsert_live(stale_doc).unwrap();
        write_private_sync(
            &dir.join("private"),
            PrivateStamp { primary: old_ver, companion: None },
        )
        .unwrap();
        drop(eng);

        let reopened = TalonEngine::open(&dir).unwrap();
        let find = |word: &str| {
            let req = SearchRequest {
                query: QueryKind::Terms {
                    terms: vec![word.into()],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                include_private: true,
                ..Default::default()
            };
            reopened.search(&req).unwrap().hits.len()
        };
        assert_eq!(find("newsecret"), 1, "reopen must rebuild private/ on primary.sync mismatch");
        assert_eq!(find("oldsecret"), 0, "stale private content must not survive reopen");
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_wal_and_flush_do_not_stamp_primary_sync_ahead_of_private() {
        let dir = std::env::temp_dir().join(format!("talon_priv_sync_lag_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let d1 =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"oldsecret"}]"#).unwrap();
        eng.upsert_batch_live(d1).unwrap();
        let old_ver = eng.version();
        let d1_new =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"newsecret"}]"#).unwrap();
        eng.upsert_batch_live(d1_new).unwrap();
        // Simulate `private/` lagging at `old_ver` while primary advanced.
        let stale_doc = eng.mapper().doc_with_private(
            &eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"oldsecret"}]"#).unwrap()
                [0],
        );
        eng.private.as_ref().unwrap().load().upsert_live(stale_doc).unwrap();
        let lag_stamp = PrivateStamp {
            primary: old_ver,
            companion: Some(eng.private.as_ref().unwrap().load().version()),
        };
        *eng.private_synced.lock() = Some(lag_stamp);
        write_private_sync(&dir.join("private"), lag_stamp).unwrap();

        eng.sync_wal().unwrap();
        assert_eq!(
            read_private_sync(&dir.join("private")),
            Some(lag_stamp),
            "sync_wal must not stamp primary.sync ahead of private_synced"
        );
        eng.flush_l0(1).unwrap();
        // The primary half must not advance past the lagging stamp. (The companion half
        // does move: the companion's own flush is a verified content-preserving
        // transition, refreshed by flush_l0's wrapper.)
        assert_eq!(
            read_private_sync(&dir.join("private")).map(|s| s.primary),
            Some(lag_stamp.primary),
            "flush_l0 must not advance primary.sync when private/ was already lagging"
        );
        drop(eng);

        let reopened = TalonEngine::open(&dir).unwrap();
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["newsecret".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_private: true,
            ..Default::default()
        };
        assert_eq!(reopened.search(&req).unwrap().hits.len(), 1);
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_include_docs_deadline_allows_single_large_doc_and_avoids_double_charge() {
        let dir = std::env::temp_dir().join(format!("talon_priv_budget_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let big = "a".repeat(8_000);
        let med = "b".repeat(2_500);
        let small = "c".repeat(900);
        let payload = format!(
            r#"[
                {{"id":1,"title":"{big}","notes":"singlelarge"}},
                {{"id":2,"title":"{med}","notes":"pairlarge"}},
                {{"id":3,"title":"{med}","notes":"pairlarge"}},
                {{"id":4,"title":"{small}","notes":"pairfit"}},
                {{"id":5,"title":"{small}","notes":"pairfit"}}
            ]"#
        );
        let docs = eng.mapper().parse_docs(payload.as_bytes()).unwrap();
        eng.upsert_batch_live(docs).unwrap();

        let make_req = |term: &str, most_bytes: usize| SearchRequest {
            query: QueryKind::Terms {
                terms: vec![term.into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: true,
            },
            include_private: true,
            include_docs: true,
            deadline: Some(Deadline::after(5_000).with_most_bytes(most_bytes)),
            ..Default::default()
        };

        // Single large doc (8 KiB) + highlight must succeed even with a 4 KiB budget.
        let one = eng.search(&make_req("singlelarge", 4_096)).unwrap();
        assert_eq!(one.hits.len(), 1);
        assert_eq!(one.hits[0].doc.as_ref().unwrap().title.len(), 8_000);

        // Two 2.5 KiB docs exceed 4 KiB and must fail with answer_too_large.
        let too_big = eng.search(&make_req("pairlarge", 4_096)).unwrap_err();
        assert!(is_answer_too_large(&too_big), "expected answer_too_large, got {too_big:?}");

        // Two 900 B docs + highlighted titles (~4.1 KiB total) must fit inside 4.5 KiB and charge
        // the exact single-pass `SearchHit::text_bytes` sum (no double-charging of non-doc bytes).
        let fit_req = make_req("pairfit", 4_500);
        let fits = eng.search(&fit_req).unwrap();
        assert_eq!(fits.hits.len(), 2);
        let expected_bytes: usize = fits.hits.iter().map(SearchHit::text_bytes).sum();
        assert_eq!(fit_req.clock().used_bytes(), expected_bytes);

        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Repeated hydrated private searches against unchanged manifest heads must not
    /// recompute their sealed hashes per request (verification runs at reload, reusing
    /// the bytes each reader verified), even when alternating between two indexes.
    /// Changed bytes are verified before use.
    #[test]
    fn include_private_repeated_search_does_not_rehash_unchanged_manifest() {
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let setup = |name: &str| {
            let dir = std::env::temp_dir()
                .join(format!("talon_priv_rehash_{name}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let eng = TalonEngine::create_empty(&dir, schema.clone()).unwrap();
            let docs = eng
                .mapper()
                .parse_docs(br#"[{"id":1,"title":"Item","notes":"secretterm"}]"#)
                .unwrap();
            eng.upsert_batch_live(docs).unwrap();
            eng.flush_l0(1).unwrap();
            eng.mark_complete(name).unwrap();
            eng.flush_l0(1).unwrap();
            let reader = TalonEngine::open_read_only_live(&dir).unwrap();
            (dir, eng, reader)
        };
        let (dir1, eng1, reader1) = setup("one");
        let (dir2, eng2, reader2) = setup("two");
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secretterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        assert_ne!(
            fs::read(dir1.join("manifest.json")).unwrap(),
            fs::read(dir2.join("manifest.json")).unwrap(),
            "the two heads must differ, or the cache test proves nothing"
        );
        assert_eq!(reader1.search(&req).unwrap().hits.len(), 1, "prime reader one");
        assert_eq!(reader2.search(&req).unwrap().hits.len(), 1, "prime reader two");
        let before = sealed_hash_calls();
        assert_eq!(reader1.search(&req).unwrap().hits.len(), 1);
        assert_eq!(reader2.search_unclamped(&req).unwrap().hits.len(), 1);
        assert_eq!(reader1.search_unclamped(&req).unwrap().hits.len(), 1);
        assert_eq!(reader2.search(&req).unwrap().hits.len(), 1);
        assert_eq!(
            sealed_hash_calls(),
            before,
            "unchanged manifest heads must not be rehashed per search"
        );
        // Changed bytes are verified before use (and the mismatch surfaces as damage).
        let mut edited: serde_json::Value =
            serde_json::from_slice(&fs::read(dir1.join("manifest.json")).unwrap()).unwrap();
        edited["next_seg_id"] =
            serde_json::Value::from(edited["next_seg_id"].as_u64().unwrap() + 1);
        fs::write(dir1.join("manifest.json"), serde_json::to_vec_pretty(&edited).unwrap()).unwrap();
        let error = reader1.search(&req).unwrap_err();
        assert!(is_damaged(&error), "changed damaged head must surface: {error}");
        assert!(sealed_hash_calls() > before, "changed bytes must be verified before use");
        drop((reader1, reader2, eng1, eng2));
        let _ = fs::remove_dir_all(&dir1);
        let _ = fs::remove_dir_all(&dir2);
    }

    /// A valid manifest padded past the verified-bytes cache limit still opens and
    /// searches; its bytes are simply not retained.
    #[test]
    fn include_private_oversized_manifest_head_is_not_cached_but_opens() {
        let dir = std::env::temp_dir().join(format!("talon_priv_pad_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let docs =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"secretterm"}]"#).unwrap();
        eng.upsert_batch_live(docs).unwrap();
        eng.flush_l0(1).unwrap();
        drop(eng);
        let mut padded = fs::read(dir.join("manifest.json")).unwrap();
        padded.extend(std::iter::repeat_n(b' ', VERIFIED_MANIFEST_LIMIT));
        fs::write(dir.join("manifest.json"), &padded).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secretterm".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        assert_eq!(reader.search(&req).unwrap().hits.len(), 1);
        assert!(reader.verified_manifest.lock().is_none(), "oversized head must not be retained");
        assert_eq!(reader.search_unclamped(&req).unwrap().hits.len(), 1);
        drop(reader);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn live_reader_reopens_private_companion_after_writer_rebuild() {
        // (damaged-head variant below)
        live_reader_reopens_private_companion_after_writer_rebuild_inner(false);
    }

    #[cfg(unix)]
    #[test]
    fn live_reader_reports_damaged_rebuilt_companion_instead_of_stale_hits() {
        live_reader_reopens_private_companion_after_writer_rebuild_inner(true);
    }

    #[cfg(unix)]
    fn live_reader_reopens_private_companion_after_writer_rebuild_inner(damaged_head: bool) {
        let dir = std::env::temp_dir().join(format!(
            "talon_priv_live_{}{}",
            if damaged_head { "damaged_" } else { "" },
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let writer = TalonEngine::create_empty(&dir, schema).unwrap();
        let d1 =
            writer.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"v1secret"}]"#).unwrap();
        writer.upsert_batch_live(d1).unwrap();

        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let search_priv = |word: &str| {
            let req = SearchRequest {
                query: QueryKind::Terms {
                    terms: vec![word.into()],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                include_private: true,
                ..Default::default()
            };
            reader.search(&req).unwrap().hits.len()
        };
        assert_eq!(search_priv("v1secret"), 1);

        // Force writer reopen to rebuild `private/` (replacing `private/state.shm`).
        write_private_sync(
            &dir.join("private"),
            PrivateStamp { primary: (999, 999), companion: None },
        )
        .unwrap();
        drop(writer);
        let writer = TalonEngine::open(&dir).unwrap();
        let d2 =
            writer.mapper().parse_docs(br#"[{"id":2,"title":"Two","notes":"v2secret"}]"#).unwrap();
        writer.upsert_batch_live(d2).unwrap();
        writer.delete_live(1).unwrap();

        if damaged_head {
            // The rebuilt companion's manifest fails its hash check: reopening it must
            // surface the damage, not fall back to the reader's old companion.
            let priv_manifest = dir.join("private").join("manifest.json");
            let mut edited: serde_json::Value =
                serde_json::from_slice(&fs::read(&priv_manifest).unwrap()).unwrap();
            edited["next_seg_id"] =
                serde_json::Value::from(edited["next_seg_id"].as_u64().unwrap() + 1);
            let edited = serde_json::to_vec_pretty(&edited).unwrap();
            let req = SearchRequest {
                query: QueryKind::Terms {
                    terms: vec!["v2secret".into()],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                include_private: true,
                ..Default::default()
            };
            let half = edited[..edited.len() / 2].to_vec();
            for damaged in [edited, half] {
                fs::write(&priv_manifest, damaged).unwrap();
                let error = reader.search(&req).unwrap_err();
                assert!(is_damaged(&error), "damaged rebuilt companion must propagate: {error}");
                let public = parse_query("two", 10);
                {
                    let batch = reader.search_now().unwrap();
                    assert_eq!(batch(&public).unwrap().hits[0].id, 2);
                    assert!(is_damaged(&batch(&req).unwrap_err()));
                }
                assert_eq!(reader.first_hits(public.clone(), None).unwrap().0[0].id, 2);
                assert!(is_damaged(&reader.first_hits(req.clone(), None).err().unwrap()));
            }
            drop((reader, writer));
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        // Already-open live reader must detect replaced `private/state.shm` and see both mutations.
        assert_eq!(search_priv("v2secret"), 1, "live reader must follow rebuilt private/");
        assert_eq!(
            search_priv("v1secret"),
            0,
            "live reader must see delete after private/ rebuild"
        );
        let comp = reader
            .complete(&CompleteRequest { include_private: true, ..CompleteRequest::new("v2sec") })
            .unwrap();
        assert!(comp.completions.iter().any(|c| c == "v2secret"), "{comp:?}");

        drop((reader, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_search_fails_closed_when_half_published_and_never_hydrates_wrong_customer() {
        let dir = std::env::temp_dir()
            .join(format!("talon_private_hydration_customer_guard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "shop": "customer", "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&dir, schema).unwrap();
        let d1 = eng
            .mapper()
            .parse_docs(br#"[{"id":1,"shop":1,"title":"Alpha","notes":"secretalpha"}]"#)
            .unwrap();
        eng.upsert_batch_live(d1).unwrap();

        // 1. Half-published writer (companion write failed) must fail closed on `include_private`.
        eng.half_published.store(true, Ordering::Release);
        let req_shop1 = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["secretalpha".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            filter: FilterSpec { tenant_id: Some(1), ..FilterSpec::default() },
            include_docs: true,
            include_private: true,
            ..Default::default()
        };
        assert!(eng.search(&req_shop1).is_err(), "half_published must fail closed");
        assert!(eng.search_unclamped(&req_shop1).is_err());
        let now_fn = eng.search_now().unwrap();
        assert!(now_fn(&req_shop1).is_err(), "private search_now must fail closed");
        let public_req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["alpha".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            filter: FilterSpec { tenant_id: Some(1), ..FilterSpec::default() },
            include_private: false,
            ..Default::default()
        };
        assert_eq!(now_fn(&public_req).unwrap().hits.len(), 1);
        drop(now_fn);
        // `state()` + `first_hits_in` / `first_hits_by` keep public queries working while
        // failing closed on `include_private: true` (including `limit == Some(0)`).
        let st = eng.state().expect("state() must stay available for public queries");
        assert_eq!(eng.first_hits_in(st.clone(), public_req.clone(), None).unwrap().0.len(), 1);
        assert_eq!(
            eng.first_hits_by(st.clone(), public_req.clone(), &|h| h.id.to_string(), false)
                .unwrap()
                .0
                .len(),
            1
        );
        assert!(eng.first_hits_in(st.clone(), req_shop1.clone(), None).is_err());
        assert!(eng.first_hits_in(st.clone(), req_shop1.clone(), Some(0)).is_err());
        assert!(eng.first_hits_by(st, req_shop1.clone(), &|h| h.id.to_string(), false).is_err());
        assert!(eng
            .complete(&CompleteRequest {
                filter: FilterSpec { tenant_id: Some(1), ..FilterSpec::default() },
                include_private: true,
                ..CompleteRequest::new("secret")
            })
            .is_err());
        eng.half_published.store(false, Ordering::Release);

        // 2. Even if primary reassigns ID 1 to shop 2 while companion still matches shop 1,
        //    neither single-index nor `SeveralIndexes` hydration may return shop 2's doc.
        let d2 = eng
            .mapper()
            .parse_docs(
                br#"[{"id":1,"shop":2,"title":"Beta Other Customer","notes":"secretbeta"}]"#,
            )
            .unwrap();
        eng.upsert_batch_live(d2).unwrap();
        let snap = eng.snap.load();
        let mut stale_hits = vec![SearchHit {
            index: None,
            id: 1,
            key: None,
            score: 1.0,
            snippet: None,
            highlighted_title: None,
            doc: None,
            explanation: None,
        }];
        EngineCore::hydrate_private_hits_in(
            &snap,
            &mut stale_hits,
            &req_shop1,
            &req_shop1.clock(),
            true,
        )
        .unwrap();
        assert!(
            stale_hits[0].doc.is_none(),
            "primary doc belonging to shop 2 must never be hydrated into shop 1's hit"
        );

        // A search without documents gets the request as it is, and not a copy of its long lists.
        let hits_only = SearchRequest { include_docs: false, ..req_shop1.clone() };
        let found = EngineCore::run_private(&snap, &hits_only, &hits_only.clock(), |req| {
            assert!(std::ptr::eq(req, &raw const hits_only));
            Ok(SearchResponse::default())
        });
        assert!(found.unwrap().include_private);

        // The companion holds ID 1 under shop 1 again, while the primary holds it under shop 2. They
        // are of different writes, so a search of several indexes does not answer from them.
        let priv_eng = eng.private.as_ref().unwrap().load();
        let stale_companion = priv_eng
            .mapper()
            .parse_docs(br#"[{"id":1,"shop":1,"title":"Alpha","notes":"secretalpha"}]"#)
            .unwrap();
        priv_eng.upsert_batch_live(stale_companion).unwrap();
        let multi = SeveralIndexes::new(vec![("a", &eng)]).unwrap();
        let error = multi.search(&req_shop1).unwrap_err();
        assert!(error.to_string().contains("retry the search"), "{error}");

        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }
}
