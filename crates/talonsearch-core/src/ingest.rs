//! Write operations that pick the storage path themselves: upsert, partial update, and sync.

use crate::doc::{DocInput, FilterSpec, QueryKind, SearchRequest, SortBy};
use crate::mapping::DocPatch;
use crate::{default_threads, invalid_input, EngineSnapshot, SegmentMeta, TalonEngine};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use std::io::{self, BufRead};
use std::sync::atomic::{AtomicU64, Ordering};

/// Batches at least this large skip the WAL and become a segment directly.
const DIRECT_SEGMENT_MIN_DOCS: usize = 4_096;
/// Direct segments are merged once this many have accumulated.
const DIRECT_SEGMENT_MERGE_AT: usize = 12;
const IMPORT_BATCH_DOCS: usize = 200_000;
const IMPORT_BATCH_BYTES: usize = 128 * 1024 * 1024;
const DELETE_CHUNK: usize = 50_000;

static NEXT_SYNC: AtomicU64 = AtomicU64::new(1);

/// Documents seen so far by an open sync.
#[derive(Debug)]
pub(crate) struct SyncState {
    token: String,
    scope: FilterSpec,
    keep: FxHashSet<u64>,
    received: usize,
    report: SyncReport,
}

/// What a sync changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct SyncReport {
    /// Documents added or changed.
    pub written: usize,
    /// Documents already stored with the same content, left alone.
    pub unchanged: usize,
    /// Documents removed because the sync did not include them.
    pub deleted: usize,
}

/// What a partial update changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateReport {
    pub updated: usize,
    /// Positions in the input whose document does not exist.
    pub missing: Vec<usize>,
}

impl TalonEngine {
    /// Two different string IDs can share a 64-bit hash. Refuse the write rather than replace the
    /// other document.
    pub(crate) fn check_key_collisions(&self, docs: &[DocInput]) -> io::Result<()> {
        if !self.mapper.has_string_ids() {
            return Ok(());
        }
        let clash = |a: &str, b: &str| {
            invalid_input(format!("IDs {a:?} and {b:?} have the same hash; change one of them"))
        };
        let mut batch: FxHashMap<u64, &str> =
            FxHashMap::with_capacity_and_hasher(docs.len(), rustc_hash::FxBuildHasher);
        for d in docs {
            if d.key.is_empty() {
                return Err(invalid_input("this index uses string IDs; the document has no key"));
            }
            if let Some(prev) = batch.insert(d.id, &d.key) {
                if prev != d.key {
                    return Err(clash(prev, &d.key));
                }
            }
        }
        let snap = self.snap.load();
        let check = |d: &DocInput| match Self::get_doc_in_snap(&snap, d.id) {
            Some(cur) if cur.key != d.key => Err(clash(&cur.key, &d.key)),
            _ => Ok(()),
        };
        if docs.len() >= 256 {
            docs.par_iter().try_for_each(check)
        } else {
            docs.iter().try_for_each(check)
        }
    }

    /// Writes documents, replacing any with the same ID. Small batches go through the WAL; large
    /// ones become a segment, and accumulated segments are merged.
    pub fn upsert(&self, docs: Vec<DocInput>) -> io::Result<usize> {
        self.ensure_writable()?;
        if docs.is_empty() {
            return Ok(0);
        }
        let _w = self.write_lock.lock();
        self.check_key_collisions(&docs)?;
        self.upsert_locked(docs, default_threads())
    }

    fn upsert_locked(&self, docs: Vec<DocInput>, threads: usize) -> io::Result<usize> {
        if docs.len() < DIRECT_SEGMENT_MIN_DOCS {
            return self.upsert_batch_locked(docs);
        }
        let n = docs.len();
        self.ingest_segment_locked(&docs, threads)?;
        drop(docs);
        if self.snap.load().segments.len() >= DIRECT_SEGMENT_MERGE_AT {
            self.compact_tiered_locked(threads)?;
        }
        Ok(n)
    }

    /// Changes only the fields present in each patch. Later patches see earlier ones.
    /// Nothing is written when any patch is invalid.
    pub fn update(&self, patches: &[DocPatch]) -> io::Result<UpdateReport> {
        self.ensure_writable()?;
        let _w = self.write_lock.lock();
        let snap = self.snap.load();
        let mut order: Vec<u64> = Vec::new();
        let mut docs: FxHashMap<u64, DocInput> = FxHashMap::default();
        let mut report = UpdateReport::default();
        for (i, p) in patches.iter().enumerate() {
            let doc = match docs.entry(p.id) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    match Self::get_doc_in_snap(&snap, p.id) {
                        Some(d) if d.key == p.key => {
                            order.push(p.id);
                            e.insert(d)
                        }
                        _ => {
                            report.missing.push(i);
                            continue;
                        }
                    }
                }
            };
            self.mapper
                .apply_patch(doc, &p.fields)
                .map_err(|e| invalid_input(format!("document {}: {e}", i + 1)))?;
            report.updated += 1;
        }
        drop(snap);
        let changed: Vec<DocInput> = order.iter().filter_map(|id| docs.remove(id)).collect();
        if !changed.is_empty() {
            self.upsert_locked(changed, default_threads())?;
        }
        Ok(report)
    }

    /// Starts a sync: after `sync_commit`, the index holds exactly the documents sent, plus any
    /// written by others in the meantime. `scope` limits which documents may be deleted. Starting
    /// a sync replaces an unfinished one.
    pub fn sync_begin(&self, scope: FilterSpec) -> io::Result<String> {
        self.ensure_writable()?;
        let token =
            format!("{:x}-{:x}", std::process::id(), NEXT_SYNC.fetch_add(1, Ordering::Relaxed));
        let _w = self.write_lock.lock();
        *self.sync.lock() = Some(SyncState {
            token: token.clone(),
            scope,
            keep: FxHashSet::default(),
            received: 0,
            report: SyncReport::default(),
        });
        Ok(token)
    }

    fn with_sync<R>(&self, token: &str, f: impl FnOnce(&mut SyncState) -> R) -> io::Result<R> {
        match self.sync.lock().as_mut() {
            Some(s) if s.token == token => Ok(f(s)),
            _ => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "sync not found: it finished, was cancelled, was replaced by a newer sync, or the server restarted; start it again",
            )),
        }
    }

    /// Adds documents to an open sync, skipping those already stored with the same content.
    pub fn sync_put(&self, token: &str, docs: Vec<DocInput>) -> io::Result<SyncReport> {
        self.ensure_writable()?;
        let _w = self.write_lock.lock();
        let scope = self.with_sync(token, |s| s.scope.clone())?;
        if let Some(d) = docs.iter().find(|d| !scope.matches_doc(d)) {
            let id = if d.key.is_empty() { d.id.to_string() } else { d.key.clone() };
            return Err(invalid_input(format!("document {id} is outside this sync's scope")));
        }
        self.check_key_collisions(&docs)?;
        let ids: Vec<u64> = docs.iter().map(|d| d.id).collect();
        let snap = self.snap.load();
        // Keep only the last copy of a repeated ID, so an older copy cannot look unchanged.
        let mut seen = FxHashSet::default();
        let mut last: Vec<DocInput> =
            docs.into_iter().rev().filter(|d| seen.insert(d.id)).collect();
        last.reverse();
        let total = last.len();
        let differs = |d: &DocInput| Self::get_doc_in_snap(&snap, d.id).as_ref() != Some(d);
        let changed: Vec<DocInput> = if total >= 256 {
            last.into_par_iter().filter(differs).collect()
        } else {
            last.into_iter().filter(|d| differs(d)).collect()
        };
        drop(snap);
        let written = changed.len();
        if written > 0 {
            self.upsert_locked(changed, default_threads())?;
        }
        self.with_sync(token, |s| {
            s.received += ids.len();
            s.keep.extend(ids);
            s.report.written += written;
            s.report.unchanged += total - written;
            s.report
        })
    }

    /// Finishes a sync by deleting documents in scope that were not sent. An empty sync is refused
    /// unless `allow_empty`, because it usually means the source query failed.
    pub fn sync_commit(&self, token: &str, allow_empty: bool) -> io::Result<SyncReport> {
        self.ensure_writable()?;
        let _w = self.write_lock.lock();
        let scope = self.with_sync(token, |s| s.scope.clone())?;
        let live = self.live_ids(&scope);
        let (stale, mut report) = self.with_sync(token, |s| {
            if s.received == 0 && !live.is_empty() && !allow_empty {
                return Err(invalid_input(format!(
                    "the sync received no documents and would delete all {}; pass `allow_empty` if that is intended",
                    live.len()
                )));
            }
            let stale: Vec<u64> = live.iter().copied().filter(|id| !s.keep.contains(id)).collect();
            Ok((stale, s.report))
        })??;
        for chunk in stale.chunks(DELETE_CHUNK) {
            self.delete_batch_locked(chunk)?;
        }
        report.deleted = stale.len();
        self.snap.load().l0.sync_wal()?;
        *self.sync.lock() = None;
        Ok(report)
    }

    /// Deletes every document.
    pub fn clear(&self) -> io::Result<usize> {
        self.ensure_writable()?;
        let _w = self.write_lock.lock();
        let live = self.live_ids(&FilterSpec::default());
        for chunk in live.chunks(DELETE_CHUNK) {
            self.delete_batch_locked(chunk)?;
        }
        self.sync_note_deleted(&live);
        Ok(live.len())
    }

    /// Drops an open sync without deleting anything. Documents already sent stay written.
    pub fn sync_abort(&self, token: &str) -> io::Result<()> {
        self.with_sync(token, |_| ())?;
        *self.sync.lock() = None;
        Ok(())
    }

    pub(crate) fn sync_note_written<'a>(&self, ids: impl IntoIterator<Item = &'a u64>) {
        if let Some(s) = self.sync.lock().as_mut() {
            s.keep.extend(ids);
        }
    }

    pub(crate) fn sync_note_deleted(&self, ids: &[u64]) {
        if let Some(s) = self.sync.lock().as_mut() {
            for id in ids {
                s.keep.remove(id);
            }
        }
    }

    fn live_ids(&self, scope: &FilterSpec) -> Vec<u64> {
        if !scope.is_empty() {
            let req = SearchRequest {
                query: QueryKind::MatchAll,
                filter: scope.clone(),
                sort_by: SortBy::IdAsc,
                limit: (self.meta().doc_count as usize + self.l0_len()).max(1),
                enable_proximity_boost: false,
                ..SearchRequest::default()
            };
            return self.search_unclamped(&req).hits.into_iter().map(|h| h.id).collect();
        }
        let snap = self.snap.load();
        let s: &EngineSnapshot = &snap;
        let mut out: Vec<u64> = s.l0.live_ids();
        for (seg, dead) in s.segments.iter().zip(&s.tombstones) {
            out.extend(
                (0..seg.meta.doc_count).filter(|&d| !dead.contains(d)).map(|d| seg.external_id(d)),
            );
        }
        out
    }

    /// Reads NDJSON documents in the caller's field names and writes them in large segments.
    /// Returns the number of lines imported.
    pub fn import_jsonl(&self, mut src: impl BufRead, threads: usize) -> io::Result<usize> {
        let mut total = 0usize;
        let mut line_no = 0usize;
        let mut line = String::new();
        let mut done = false;
        while !done {
            let mut lines: Vec<(usize, String)> = Vec::new();
            let mut bytes = 0usize;
            while lines.len() < IMPORT_BATCH_DOCS && bytes < IMPORT_BATCH_BYTES {
                line.clear();
                if src.read_line(&mut line)? == 0 {
                    done = true;
                    break;
                }
                line_no += 1;
                if !line.trim().is_empty() {
                    bytes += line.len();
                    lines.push((line_no, std::mem::take(&mut line)));
                }
            }
            let docs: Vec<DocInput> = lines
                .into_par_iter()
                .map(|(n, l)| {
                    self.mapper
                        .parse_docs(l.as_bytes())
                        .map_err(|e| invalid_input(format!("line {n}: {e}")))
                })
                .collect::<io::Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect();
            if docs.is_empty() {
                continue;
            }
            total += docs.len();
            let _w = self.write_lock.lock();
            self.check_key_collisions(&docs)?;
            let _: SegmentMeta = self.ingest_segment_locked(&docs, threads.max(1))?;
        }
        Ok(total)
    }
}
