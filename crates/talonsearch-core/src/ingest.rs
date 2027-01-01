//! Write operations that pick the storage path themselves: upsert, partial update, and sync.

use crate::checked::whole;
use crate::doc::{DocInput, FilterSpec};
use crate::keyed::{KeyedMap, KeyedSet, KeyedState};
use crate::mapping::{DocPatch, DocRef, Mapped};
use crate::own::{self, Extras};
use crate::query::add_live_ids;
use crate::{default_threads, invalid_input, EngineCore, EngineManifest, EngineSnapshot};
use rayon::prelude::*;
use serde::Serialize;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Batches at least this large skip the WAL and become a segment directly.
const DIRECT_SEGMENT_MIN_DOCS: usize = 4_096;
/// Direct segments are merged once this many have accumulated.
const DIRECT_SEGMENT_MERGE_AT: usize = 12;
const DELETE_CHUNK: usize = if cfg!(test) { 1_000 } else { 50_000 };
/// Changes a held sync keeps in memory before it starts writing them.
const HELD_MAX_BYTES: usize = if cfg!(test) { 1 << 20 } else { 512 << 20 };

static NEXT_SYNC: AtomicU64 = AtomicU64::new(1);

/// Fails instead of making `out` longer than `most` bytes.
struct UpTo<'a> {
    most: usize,
    out: &'a mut Vec<u8>,
}

impl io::Write for UpTo<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.out.len().saturating_add(bytes.len()) > self.most {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.out.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Names only the ID that was to be written: the other one can belong to someone else.
pub(crate) fn key_clash(id: &str) -> io::Error {
    invalid_input(format!("the ID {id:?} has the same hash as that of another document; change it"))
}

fn sync_not_found() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "sync not found: it finished, was cancelled, was replaced by a newer sync, or the server restarted; start it again",
    )
}

/// Roughly the memory a held document takes.
fn held_size(d: &DocInput) -> usize {
    std::mem::size_of::<DocInput>()
        + d.title.len()
        + d.heading.len()
        + d.body.len()
        + d.code.len()
        + d.category.len()
        + d.status.len()
        + d.key.len()
        + d.extra.len()
}

/// Documents seen so far by an open sync.
#[derive(Debug)]
pub(crate) struct SyncState {
    token: String,
    /// Shared, as it can have a very long list.
    scope: Arc<FilterSpec>,
    keep: KeyedSet<u64>,
    /// IDs someone else wrote or deleted since the sync began. Their version is newer, so it wins.
    touched: KeyedSet<u64>,
    /// IDs of batches that could not be written. Until all of them have arrived, a commit would delete or
    /// miss documents that the source has.
    unwritten: KeyedSet<u64>,
    /// Has another owner for each batch that is on its way, whose documents the commit would miss too.
    arriving: Arc<()>,
    /// Set while this sync writes, so its own writes are not taken for someone else's.
    writing: bool,
    /// Changed documents waiting for commit, when the sync was started with `sync_begin_held`.
    held: Option<KeyedMap<u64, DocInput>>,
    held_bytes: usize,
    received: usize,
    report: SyncReport,
    /// Everything is applied, and only the wait for the disk is left.
    applied: bool,
}

/// A batch of a sync that is on its way. The sync cannot be committed until this is dropped.
#[derive(Debug)]
pub struct ArrivingBatch {
    _owner: Arc<()>,
}

/// Notes the documents of a batch as unwritten when it is dropped, also by a panic, unless they are taken
/// out before.
struct Owed<'a> {
    engine: &'a EngineCore,
    token: &'a str,
    ids: Vec<u64>,
}

impl Drop for Owed<'_> {
    fn drop(&mut self) {
        let ids = std::mem::take(&mut self.ids);
        if !ids.is_empty() {
            let _ = self.engine.with_sync(self.token, |s| s.unwritten.extend(ids));
        }
    }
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

/// Comparison result for one unique ID in a small string-ID sync batch, keeping no decoded
/// `DocInput` in memory past its single inspection.
enum SmallSyncOutcome {
    Unchanged,
    Changed,
    Error(io::Error),
}

/// Compares an incoming sync document against the stored lookup result under `scope`.
fn compare_sync_doc(
    incoming: &DocInput,
    stored: io::Result<Option<DocInput>>,
    scope: &FilterSpec,
) -> SmallSyncOutcome {
    let stored = match stored {
        // Written again, which makes it whole. With a scope, it could be someone else's.
        Err(_) if scope.is_empty() => None,
        Ok(stored) => stored,
        Err(e) => return SmallSyncOutcome::Error(e),
    };
    match stored {
        Some(cur) if cur == *incoming => SmallSyncOutcome::Unchanged,
        Some(cur) if !scope.matches_doc(&cur) => SmallSyncOutcome::Error(invalid_input(format!(
            "document {} already exists outside this sync's scope",
            if incoming.key.is_empty() { incoming.id.to_string() } else { incoming.key.clone() }
        ))),
        _ => SmallSyncOutcome::Changed,
    }
}

/// The IDs of `docs` in ascending order, each with its place in `docs`.
pub(crate) fn sorted_ids(docs: &[DocInput]) -> Vec<(u64, u32)> {
    let mut ids: Vec<(u64, u32)> = docs.iter().zip(0..).map(|(d, place)| (d.id, place)).collect();
    #[cfg(target_family = "wasm")]
    ids.sort_unstable();
    #[cfg(not(target_family = "wasm"))]
    ids.par_sort_unstable();
    ids
}

impl EngineCore {
    fn check_batch_keys(&self, docs: &[DocInput]) -> io::Result<bool> {
        let Some(id_key) = self.mapper.id_key() else {
            return Ok(false);
        };
        let mut batch: KeyedMap<u64, &str> =
            KeyedMap::with_capacity_and_hasher(docs.len(), KeyedState::default());
        for d in docs {
            if d.key.is_empty() {
                return Err(invalid_input("this index uses string IDs; the document has no key"));
            }
            if d.id != id_key.number_of(&d.key) {
                return Err(invalid_input(
                    "this index uses string IDs; the document ID does not match this index's key",
                ));
            }
            if let Some(prev) = batch.insert(d.id, &d.key) {
                if prev != d.key {
                    return Err(key_clash(&d.key));
                }
            }
        }
        Ok(true)
    }

    /// Checks stored key collisions for a small string-ID batch and computes each ID's sync
    /// comparison outcome against its last incoming copy so each stored document is decoded once
    /// and dropped immediately instead of retained across the batch.
    fn check_key_collisions_small(
        &self,
        snap: &EngineSnapshot,
        docs: &[DocInput],
        scope: &FilterSpec,
    ) -> io::Result<KeyedMap<u64, SmallSyncOutcome>> {
        if !self.check_batch_keys(docs)? {
            return Ok(KeyedMap::default());
        }
        let mut last_pos: KeyedMap<u64, usize> =
            KeyedMap::with_capacity_and_hasher(docs.len(), KeyedState::default());
        for (i, d) in docs.iter().enumerate() {
            last_pos.insert(d.id, i);
        }
        let mut outcomes: KeyedMap<u64, SmallSyncOutcome> =
            KeyedMap::with_capacity_and_hasher(last_pos.len(), KeyedState::default());
        for d in docs {
            if outcomes.contains_key(&d.id) {
                continue;
            }
            let got = Self::get_doc_in_snap(snap, d.id);
            if let Ok(Some(cur)) = &got {
                if cur.key != d.key {
                    return Err(key_clash(&d.key));
                }
            }
            let last_doc = &docs[last_pos[&d.id]];
            outcomes.insert(d.id, compare_sync_doc(last_doc, got, scope));
        }
        Ok(outcomes)
    }

    /// Two different text IDs can have the same number by chance. Refuse the write rather than replace the
    /// other document. Returns sorted `(id, pos)` pairs when computed so direct segment ingest can reuse them.
    pub(crate) fn check_key_collisions(
        &self,
        docs: &[DocInput],
    ) -> io::Result<Option<Vec<(u64, u32)>>> {
        if !self.check_batch_keys(docs)? {
            return Ok(None);
        }
        let snap = self.snap.load();
        let same = |key: Option<String>, d: &DocInput| match key {
            Some(key) if key != d.key => Err(key_clash(&d.key)),
            _ => Ok(()),
        };
        // Writing a document again is how one that cannot be read gets whole.
        let stored = |id| Self::get_doc_in_snap(&snap, id).ok().flatten().map(|d| d.key);
        if docs.len() < 256 {
            let mut checked = KeyedSet::default();
            for d in docs {
                if checked.insert(d.id) {
                    same(stored(d.id), d)?;
                }
            }
            return Ok(None);
        }
        if !snap.l0.is_empty() {
            #[cfg(target_family = "wasm")]
            docs.iter().try_for_each(|d| same(snap.l0.get_doc(d.id).map(|cur| cur.key), d))?;
            #[cfg(not(target_family = "wasm"))]
            docs.par_iter().try_for_each(|d| same(snap.l0.get_doc(d.id).map(|cur| cur.key), d))?;
        }
        let ids = sorted_ids(docs);
        #[cfg(not(target_family = "wasm"))]
        snap.segments().par_iter().zip(snap.tombstones()).try_for_each(|(seg, dead)| {
            let mut held = Vec::new();
            seg.find_sorted(&ids, |place, internal| {
                if !dead.contains(internal) {
                    held.push((internal, place));
                }
            });
            // In the order of the stored blocks, so that each is unpacked once.
            held.sort_unstable();
            held.par_chunks(1024).try_for_each(|part| {
                part.iter().try_for_each(|&(internal, place)| {
                    same(seg.key_by_internal_id(internal).ok(), &docs[place as usize])
                })
            })
        })?;
        Ok(Some(ids))
    }

    /// Writes documents, replacing any with the same ID. Small batches go through the WAL; large
    /// ones become a segment, and accumulated segments are merged.
    pub fn upsert(&self, docs: Vec<DocInput>) -> io::Result<usize> {
        self.ensure_writable()?;
        if docs.is_empty() {
            return Ok(0);
        }
        self.make_room()?;
        if docs.len() >= DIRECT_SEGMENT_MIN_DOCS && !cfg!(target_family = "wasm") {
            // Leaves little for the flush under the write lock.
            self.flush_l0(default_threads())?;
        }
        let _w = self.write_lock.lock();
        let sorted = self.check_key_collisions(&docs)?;
        self.upsert_locked(docs, default_threads(), sorted)
    }

    fn upsert_locked(
        &self,
        docs: Vec<DocInput>,
        threads: usize,
        sorted: Option<Vec<(u64, u32)>>,
    ) -> io::Result<usize> {
        if docs.len() < DIRECT_SEGMENT_MIN_DOCS || cfg!(target_family = "wasm") {
            return self.upsert_batch_locked(docs);
        }
        let n = docs.len();
        self.ingest_segment_locked(&docs, threads, sorted)?;
        drop(docs);
        if self.snap.load().segments.len() >= DIRECT_SEGMENT_MERGE_AT {
            self.merge_soon();
        }
        Ok(n)
    }

    /// Changes only the fields present in each patch. Later patches see earlier ones.
    /// Nothing is written when any patch is invalid.
    pub fn update(&self, patches: &[DocPatch]) -> io::Result<UpdateReport> {
        self.ensure_writable()?;
        self.make_room()?;
        let _w = self.write_lock.lock();
        let snap = self.snap.load();
        let mut order: Vec<u64> = Vec::new();
        let mut docs: KeyedMap<u64, DocInput> = KeyedMap::default();
        // Read each stored block once for large batches, then apply patches in input order.
        // If a block is damaged, retry in input order so an earlier invalid patch still wins.
        let mut loaded = if patches.len() >= 64 {
            let mut ids: Vec<_> = patches.iter().map(|p| p.id).collect();
            ids.sort_unstable();
            ids.dedup();
            let mut found = KeyedMap::default();
            self.each_doc(&ids, |place, doc| {
                if let Some(doc) = doc {
                    found.insert(ids[place], doc);
                }
                true
            })
            .ok()
            .map(|()| found)
        } else {
            None
        };
        let mut report = UpdateReport::default();
        for (i, p) in patches.iter().enumerate() {
            let doc = match docs.entry(p.id) {
                std::collections::hash_map::Entry::Occupied(e) if e.get().key == p.key => {
                    e.into_mut()
                }
                std::collections::hash_map::Entry::Occupied(_) => {
                    report.missing.push(i);
                    continue;
                }
                std::collections::hash_map::Entry::Vacant(e) => {
                    let stored = match &mut loaded {
                        Some(found) if found.get(&p.id).is_some_and(|d| d.key != p.key) => None,
                        Some(found) => found.remove(&p.id),
                        None => Self::get_doc_in_snap(&snap, p.id)?,
                    };
                    match stored {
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
            self.upsert_locked(changed, default_threads(), None)?;
        }
        Ok(report)
    }

    /// Starts a sync: after `sync_commit`, the index holds exactly the documents sent, plus any
    /// written by others in the meantime. `scope` limits which documents may be deleted. Starting
    /// a sync replaces an unfinished one.
    pub fn sync_begin(&self, scope: FilterSpec) -> io::Result<String> {
        self.sync_open(scope, None)
    }

    /// Like `sync_begin`, but keeps changes in memory and writes them on commit, so a source that
    /// fails partway leaves the index as it was. Past 512 MiB of changes it writes as it goes.
    pub fn sync_begin_held(&self, scope: FilterSpec) -> io::Result<String> {
        self.sync_open(scope, Some(KeyedMap::default()))
    }

    fn sync_open(
        &self,
        scope: FilterSpec,
        held: Option<KeyedMap<u64, DocInput>>,
    ) -> io::Result<String> {
        self.ensure_writable()?;
        scope.check_own_fields(&self.schema().fields.own).map_err(invalid_input)?;
        // WebAssembly has no processes, and asking for one ends the program.
        let process = if cfg!(target_family = "wasm") { 0 } else { std::process::id() };
        let token = format!("{process:x}-{:x}", NEXT_SYNC.fetch_add(1, Ordering::Relaxed));
        let _w = self.write_lock.lock();
        *self.sync.lock() = Some(SyncState {
            token: token.clone(),
            scope: Arc::new(scope),
            keep: KeyedSet::default(),
            touched: KeyedSet::default(),
            unwritten: KeyedSet::default(),
            arriving: Arc::new(()),
            writing: false,
            held,
            held_bytes: 0,
            received: 0,
            report: SyncReport::default(),
            applied: false,
        });
        Ok(token)
    }

    fn with_sync<R>(&self, token: &str, f: impl FnOnce(&mut SyncState) -> R) -> io::Result<R> {
        match self.sync.lock().as_mut() {
            Some(s) if s.token == token && !s.applied => Ok(f(s)),
            _ => Err(sync_not_found()),
        }
    }

    /// Announces a batch before it is there, for a caller that still has to receive or read it. Without
    /// this, a commit that comes meanwhile knows nothing of it. Keep it until `sync_put` has returned.
    pub fn sync_expect(&self, token: &str) -> io::Result<ArrivingBatch> {
        self.with_sync(token, |s| ArrivingBatch { _owner: Arc::clone(&s.arriving) })
    }

    /// Adds documents to an open sync, skipping those already stored with the same content. If they
    /// could not be written, the sync cannot be committed until they are sent again.
    pub fn sync_put(&self, token: &str, docs: Vec<DocInput>) -> io::Result<SyncReport> {
        // Dropped after `owed`, so that a commit always finds one of them.
        let _arriving = self.sync_expect(token)?;
        let mut owed =
            Owed { engine: self, token, ids: docs.iter().map(|d| d.id).collect::<Vec<u64>>() };
        let res = self.sync_take(token, docs, &owed.ids);
        // Refused for what they are, such as outside the scope: the caller has to change them, and may
        // leave them out. Every other error is one of this side.
        let is_refused =
            |e: &io::Error| e.kind() == io::ErrorKind::InvalidInput && e.raw_os_error().is_none();
        if res.as_ref().map_or_else(is_refused, |_| true) {
            owed.ids.clear();
        }
        res
    }

    fn sync_take(&self, token: &str, docs: Vec<DocInput>, ids: &[u64]) -> io::Result<SyncReport> {
        self.ensure_writable()?;
        self.make_room()?;
        let _w = self.write_lock.lock();
        let scope = self.with_sync(token, |s| Arc::clone(&s.scope))?;
        if let Some(d) = docs.iter().find(|d| !scope.matches_doc(d)) {
            let id = if d.key.is_empty() { d.id.to_string() } else { d.key.clone() };
            return Err(invalid_input(format!("document {id} is outside this sync's scope")));
        }
        let snap = self.snap.load();
        let mut prefetched = if self.mapper.has_string_ids() && docs.len() < 256 {
            Some(self.check_key_collisions_small(&snap, &docs, &scope)?)
        } else {
            self.check_key_collisions(&docs)?;
            None
        };
        // Keep only the last copy of a repeated ID, so an older copy cannot look unchanged.
        let mut seen = KeyedSet::default();
        let mut last: Vec<DocInput> =
            docs.into_iter().rev().filter(|d| seen.insert(d.id)).collect();
        last.reverse();
        let total = last.len();
        self.with_sync(token, |s| {
            last.retain(|d| !s.touched.contains(&d.id));
            if !self.mapper.has_string_ids() {
                return Ok(());
            }
            for d in &last {
                if let Some(h) = s.held.as_ref().and_then(|h| h.get(&d.id)) {
                    if h.key != d.key {
                        return Err(key_clash(&d.key));
                    }
                }
            }
            Ok(())
        })??;
        let apply = |d: DocInput, outcome: SmallSyncOutcome| -> Option<io::Result<DocInput>> {
            match outcome {
                SmallSyncOutcome::Unchanged => None,
                SmallSyncOutcome::Changed => Some(Ok(d)),
                SmallSyncOutcome::Error(e) => Some(Err(e)),
            }
        };
        // `None` when unchanged. A document outside the scope belongs to someone else.
        #[cfg(target_family = "wasm")]
        let mut changed: Vec<DocInput> = last
            .into_iter()
            .filter_map(|d| {
                let outcome =
                    prefetched.as_mut().and_then(|m| m.remove(&d.id)).unwrap_or_else(|| {
                        compare_sync_doc(&d, Self::get_doc_in_snap(&snap, d.id), &scope)
                    });
                apply(d, outcome)
            })
            .collect::<io::Result<_>>()?;
        #[cfg(not(target_family = "wasm"))]
        let mut changed: Vec<DocInput> = if total >= 256 {
            last.into_par_iter()
                .filter_map(|d| {
                    let outcome = compare_sync_doc(&d, Self::get_doc_in_snap(&snap, d.id), &scope);
                    apply(d, outcome)
                })
                .collect::<io::Result<_>>()?
        } else {
            last.into_iter()
                .filter_map(|d| {
                    let outcome =
                        prefetched.as_mut().and_then(|m| m.remove(&d.id)).unwrap_or_else(|| {
                            compare_sync_doc(&d, Self::get_doc_in_snap(&snap, d.id), &scope)
                        });
                    apply(d, outcome)
                })
                .collect::<io::Result<_>>()?
        };
        drop(prefetched);
        drop(snap);
        // Before they count as received: a commit deletes what was not.
        let texts_in = self.schema().fields.texts_in_filters();
        for doc in &changed {
            let texts = [&*doc.title, &doc.code, &doc.body, &doc.heading];
            own::read_new(
                &self.schema().fields.own,
                texts_in,
                texts,
                &Extras::read(&doc.extra),
                |_, _| (),
            )
            .map_err(invalid_input)?;
        }
        let written = changed.len();
        if !self.with_sync(token, |s| s.held.is_some())? {
            // Only what is written counts as received.
            self.sync_write(token, std::mem::take(&mut changed))?;
        }
        let ready = self.with_sync(token, |s| {
            s.received += ids.len();
            // A repeated ID replaces the copy held from an earlier batch, even with a document that
            // matches the index and so needs no write.
            if let Some(held) = s.held.as_mut() {
                for id in ids {
                    if let Some(old) = held.remove(id) {
                        s.held_bytes -= held_size(&old);
                        s.report.written -= 1;
                    }
                }
            }
            for id in ids {
                s.unwritten.remove(id);
            }
            s.keep.extend(ids);
            s.report.written += written;
            s.report.unchanged += total - written;
            let Some(held) = s.held.as_mut() else {
                return Vec::new();
            };
            s.held_bytes += changed.iter().map(held_size).sum::<usize>();
            held.extend(changed.into_iter().map(|d| (d.id, d)));
            if s.held_bytes > HELD_MAX_BYTES {
                s.held.take().unwrap_or_default().into_values().collect()
            } else {
                Vec::new()
            }
        })?;
        self.sync_write_held(token, ready)?;
        self.with_sync(token, |s| s.report)
    }

    /// Writes a sync's own documents, except those someone else has changed since they were
    /// received. The caller holds `write_lock`.
    fn sync_write(&self, token: &str, mut docs: Vec<DocInput>) -> io::Result<()> {
        self.with_sync(token, |s| docs.retain(|d| !s.touched.contains(&d.id)))?;
        if docs.is_empty() {
            return Ok(());
        }
        self.with_sync(token, |s| s.writing = true)?;
        let res = self.upsert_locked(docs, default_threads(), None);
        self.with_sync(token, |s| s.writing = false)?;
        res.map(|_| ())
    }

    /// Writes what a sync held. If that fails, the sync is over: its documents are gone, also those of
    /// earlier batches, so no later commit may report success.
    fn sync_write_held(&self, token: &str, mut docs: Vec<DocInput>) -> io::Result<()> {
        // They come out of a hash table.
        crate::sort::unstable_by(&mut docs, |a, b| a.id.cmp(&b.id));
        self.sync_write(token, docs).inspect_err(|_| *self.sync.lock() = None)
    }

    /// Finishes a sync by deleting documents in scope that were not sent. An empty sync is refused
    /// unless `allow_empty`, because it usually means the source query failed. So is one with a batch that
    /// could not be written. If it fails halfway, or only the wait for the disk fails, calling it again
    /// goes on.
    pub fn sync_commit(&self, token: &str, allow_empty: bool) -> io::Result<SyncReport> {
        self.ensure_writable()?;
        let applied =
            self.sync.lock().as_ref().filter(|s| s.applied && s.token == token).map(|s| s.report);
        let report = match applied {
            Some(report) => report,
            None => self.sync_apply(token, allow_empty)?,
        };
        self.sync_wal()?;
        let mut session = self.sync.lock();
        if session.as_ref().is_some_and(|s| s.token == token) {
            *session = None;
        }
        Ok(report)
    }

    /// Whether the index has ever held everything that `source` has, a name that the caller gives it.
    /// The files of the index say so, and with them any copy. A reader knows what was true when it
    /// opened the index.
    pub fn is_complete(&self, source: &str) -> bool {
        self.complete.lock().as_deref() == Some(source)
    }

    /// Records that the index holds everything that `source` has, once that survives a power loss.
    pub fn mark_complete(&self, source: &str) -> io::Result<()> {
        self.sync_wal()?;
        let _w = self.write_lock.lock();
        self.ensure_writable()?;
        if !self.is_complete(source) || self.complete_is_unsure.load(Ordering::Relaxed) {
            self.record_complete(Some(source))?;
        }
        Ok(())
    }

    /// Says that what this process writes comes from `source`. Any other write erases the record that
    /// the index holds everything a source has.
    pub fn write_from(&self, source: &str) {
        *self.writes_from.lock() = Some(source.to_owned());
    }

    /// Comes right before every change of documents, after all that may fail without one. The caller
    /// holds `write_lock`.
    pub(crate) fn before_write(&self) -> io::Result<()> {
        self.ensure_writable()?;
        self.snap.load().check_ids()?;
        let complete = self.complete.lock().clone();
        let stays = complete.filter(|source| self.writes_from.lock().as_ref() == Some(source));
        if self.complete_is_unsure.load(Ordering::Relaxed) || stays != *self.complete.lock() {
            self.record_complete(stays.as_deref())?;
        }
        Ok(())
    }

    /// The caller holds `write_lock`.
    fn record_complete(&self, source: Option<&str>) -> io::Result<()> {
        if cfg!(target_family = "wasm") {
            return Ok(());
        }
        let complete = source.map(str::to_owned);
        let manifest =
            EngineManifest { complete: complete.clone(), ..Self::read_manifest(&self.root_dir)? };
        // Same generation, amended in place: it keeps its place in the chain, resealed over the
        // same predecessor.
        let prev_hash = manifest.prev_hash;
        if let Err(e) = Self::write_manifest_atomic(&self.root_dir, &manifest, prev_hash) {
            // This can fail after the file is in its place.
            if Self::read_manifest(&self.root_dir).map_or(true, |m| m.complete == complete) {
                self.complete_is_unsure.store(true, Ordering::Relaxed);
            }
            return Err(e);
        }
        *self.complete.lock() = complete;
        self.complete_is_unsure.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn sync_apply(&self, token: &str, allow_empty: bool) -> io::Result<SyncReport> {
        self.make_room()?;
        let _w = self.write_lock.lock();
        self.sync_apply_locked(token, allow_empty)
    }

    pub(crate) fn sync_apply_locked(
        &self,
        token: &str,
        allow_empty: bool,
    ) -> io::Result<SyncReport> {
        let scope = self.with_sync(token, |s| Arc::clone(&s.scope))?;
        let live = self.live_ids(&scope)?;
        let stale = self.with_sync(token, |s| {
            if Arc::strong_count(&s.arriving) > 1 {
                return Err(io::Error::other(
                    "a batch of this sync is still on its way; commit again after its answer",
                ));
            }
            if !s.unwritten.is_empty() {
                return Err(io::Error::other(format!(
                    "{} documents of this sync could not be written; send them again and then commit, or start a new sync",
                    s.unwritten.len()
                )));
            }
            if s.received == 0 && !live.is_empty() && !allow_empty {
                return Err(invalid_input(format!(
                    "the sync received no documents and would delete all {}; pass `allow_empty` if that is intended",
                    live.len()
                )));
            }
            Ok(live.into_iter().filter(|id| !s.keep.contains(id)).collect::<Vec<u64>>())
        })??;
        if let Some(held) = self.with_sync(token, |s| s.held.take())? {
            self.sync_write_held(token, held.into_values().collect())?;
        }
        for chunk in stale.chunks(DELETE_CHUNK) {
            self.delete_batch_locked(chunk)?;
            self.with_sync(token, |s| s.report.deleted += chunk.len())?;
        }
        self.with_sync(token, |s| {
            s.applied = true;
            // Only the report is needed from here on.
            s.keep = KeyedSet::default();
            s.touched = KeyedSet::default();
            s.report
        })
    }

    /// Fetches documents by reference, checking the original ID on string-ID indexes.
    pub fn get_refs(&self, refs: &[DocRef]) -> io::Result<Vec<Option<DocInput>>> {
        let ids: Vec<u64> = refs.iter().map(|r| r.id).collect();
        let mut docs = self.get_docs(&ids)?;
        for (doc, r) in docs.iter_mut().zip(refs) {
            if doc.as_ref().is_some_and(|d| !r.names(d)) {
                *doc = None;
            }
        }
        Ok(docs)
    }

    /// Adds the documents of [`Self::get_refs`] to `out` as a JSON array, with the caller's field names.
    /// Returns false, and adds nothing, when they have more than `most` bytes of JSON together. A single
    /// document is written however large it is. Holds one document at a time besides the JSON.
    pub fn write_refs(&self, refs: &[DocRef], most: usize, out: &mut Vec<u8>) -> io::Result<bool> {
        let ids: Vec<u64> = refs.iter().map(|r| r.id).collect();
        let most = if refs.len() == 1 { usize::MAX } else { most };
        let mut json = Vec::new();
        let mut places = vec![0..0; refs.len()];
        let mut fits = true;
        self.each_doc(&ids, |place, doc| {
            let doc = doc.filter(|d| refs[place].names(d));
            let mapped =
                doc.as_ref().map(|inner| Mapped { mapper: Arc::clone(self.mapper()), inner });
            let start = json.len();
            fits = serde_json::to_writer(UpTo { most, out: &mut json }, &mapped).is_ok();
            places[place] = start..json.len();
            fits
        })?;
        if !fits {
            return Ok(false);
        }
        out.reserve(json.len() + refs.len() + 2);
        out.push(b'[');
        for (i, place) in places.into_iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            out.extend_from_slice(&json[place]);
        }
        out.push(b']');
        Ok(true)
    }

    /// Deletes documents by reference and returns how many references were accepted.
    pub fn delete_refs(&self, refs: &[DocRef]) -> io::Result<usize> {
        self.ensure_writable()?;
        if refs.is_empty() {
            return Ok(0);
        }
        self.make_room()?;
        let _w = self.write_lock.lock();
        let snap = self.snap.load();
        // One that cannot be read has the hash of that ID, and is deleted.
        let stored = |id| Self::get_doc_in_snap(&snap, id).ok().flatten();
        let ids: Vec<u64> = refs
            .iter()
            .filter(|r| r.key.is_empty() || stored(r.id).is_none_or(|d| r.names(&d)))
            .map(|r| r.id)
            .collect();
        drop(snap);
        self.delete_batch_locked(&ids)?;
        self.sync_note_deleted(&ids);
        Ok(refs.len())
    }

    /// Deletes every document.
    pub fn clear(&self) -> io::Result<usize> {
        self.ensure_writable()?;
        self.make_room()?;
        let _w = self.write_lock.lock();
        let live = self.live_ids(&FilterSpec::default())?;
        for chunk in live.chunks(DELETE_CHUNK) {
            self.delete_batch_locked(chunk)?;
        }
        self.sync_note_deleted(&live);
        Ok(live.len())
    }

    /// Drops an open sync without deleting anything. Documents already sent stay written.
    pub fn sync_abort(&self, token: &str) -> io::Result<()> {
        self.ensure_writable()?;
        // Waits for a commit in progress, which then leaves nothing to abort.
        let _w = self.write_lock.lock();
        let mut session = self.sync.lock();
        if session.take_if(|s| s.token == token).is_none() {
            return Err(sync_not_found());
        }
        Ok(())
    }

    /// Says that the caller has just read these documents from where they come from, or that they are gone
    /// there. An open sync may have read older ones, so it leaves them as the caller does. What the caller
    /// writes is known already; this is for those that it finds unchanged.
    pub fn newer_than_sync(&self, ids: impl IntoIterator<Item = u64>) {
        let _w = self.write_lock.lock();
        if let Some(s) = self.sync.lock().as_mut().filter(|s| !s.applied) {
            for id in ids {
                s.keep.insert(id);
                s.touched.insert(id);
                s.unwritten.remove(&id);
            }
        }
    }

    pub(crate) fn sync_note_written<'a>(&self, ids: impl IntoIterator<Item = &'a u64>) {
        if let Some(s) = self.sync.lock().as_mut().filter(|s| !s.writing && !s.applied) {
            for id in ids {
                s.keep.insert(*id);
                s.touched.insert(*id);
                s.unwritten.remove(id);
            }
        }
    }

    pub(crate) fn sync_note_deleted(&self, ids: &[u64]) {
        if let Some(s) = self.sync.lock().as_mut().filter(|s| !s.applied) {
            for id in ids {
                s.keep.remove(id);
                s.touched.insert(*id);
                s.unwritten.remove(id);
            }
        }
    }

    /// The IDs of the documents that `scope` allows.
    fn live_ids(&self, scope: &FilterSpec) -> io::Result<Vec<u64>> {
        let snap = self.snap.load();
        let s: &EngineSnapshot = &snap;
        let mut out: Vec<u64> = s.l0.live_ids(scope);
        whole(|| {
            for (seg, dead) in s.segments().iter().zip(s.tombstones()) {
                seg.check_filter(scope)?;
                add_live_ids(seg, dead, scope, &mut out);
            }
            Ok(out)
        })
    }
}
