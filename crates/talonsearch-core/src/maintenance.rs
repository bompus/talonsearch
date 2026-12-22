//! Moves documents from memory into segments, and small segments into larger ones, while writes and
//! searches go on.
//!
//! Each job works from a snapshot and takes the write lock only to copy the documents in memory
//! and to publish its result, after carrying over what was written in the meantime.
//!
//! Lock order: `merge_lock`, `flush_lock`, `write_lock`.

use crate::doc::DocInput;
use crate::memtable::L0Memtable;
use crate::segment::{
    build_segment_from_docs_with_fallback_dict, compact_segments_into_waves, remove_segment_dir,
    MmapSegment, SegmentMeta, SegmentTombstones, COMPACT_WAVE_MAX_DOCS,
};
use crate::{
    default_threads, sync_dir, write_tombstone_file, EngineCore, EngineSnapshot, ManifestSegment,
};
use parking_lot::Mutex;
use roaring::RoaringBitmap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Documents in memory start moving to a segment at this many, or at this many WAL bytes.
const FLUSH_AT_DOCS: usize = 32_768;
const FLUSH_AT_WAL_BYTES: u64 = 32 * 1024 * 1024;
/// A write waits for the documents in memory to be moved once they pass the limits this many times.
const FULL_FACTOR: usize = 8;
/// A write waits for a merge once this many segments are due for one.
const MAX_DUE_SEGMENTS: usize = 32;
/// A background job that failed is not tried again sooner than this.
const RETRY_AFTER: Duration = Duration::from_secs(1);
/// Bytes written during a flush that are small enough to carry over under the write lock.
const TAIL_UNDER_LOCK: u64 = 64 * 1024;

const WAL: &str = "l0.wal";
/// The next WAL while a flush prepares it. A flush under the write lock can overlap one that is
/// not, so it uses the second name.
const NEXT_WAL: [&str; 2] = ["l0.wal.tmp", "l0.wal.locked.tmp"];

/// A background job that runs at most once at a time.
#[derive(Default)]
struct Worker {
    state: Mutex<WorkerState>,
}

#[derive(Default)]
struct WorkerState {
    thread: Option<JoinHandle<()>>,
    running: bool,
    wanted: bool,
    /// Set after a failed run, to the time of the next attempt. If attempts keep failing, writes do
    /// the work themselves once memory is full, so the caller sees the error.
    retry_at: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Maintenance {
    /// Held by whatever removes segments, for as long as it reads them.
    merge_lock: Mutex<()>,
    /// Held while the documents in memory are being moved.
    flush_lock: Mutex<()>,
    flusher: Worker,
    merger: Worker,
    closing: AtomicBool,
    pub(crate) next_seg_id: AtomicU64,
}

impl Maintenance {
    pub(crate) fn new(next_seg_id: u64) -> Self {
        Self { next_seg_id: AtomicU64::new(next_seg_id), ..Self::default() }
    }
}

#[derive(Clone, Copy)]
enum Job {
    Flush,
    Merge,
}

/// Segments built but not yet published. Their directories are deleted unless they are kept.
struct Built {
    root: PathBuf,
    segments: Vec<(String, Arc<MmapSegment>)>,
    names: Vec<String>,
    keep: bool,
}

impl Built {
    fn open(root: &std::path::Path, names: Vec<String>) -> io::Result<Self> {
        let mut built = Self { root: root.to_path_buf(), segments: Vec::new(), names, keep: false };
        for name in &built.names {
            let seg = Arc::new(MmapSegment::open(&root.join(name))?);
            built.segments.push((name.clone(), seg));
        }
        Ok(built)
    }
}

impl Drop for Built {
    fn drop(&mut self) {
        if !self.keep {
            for name in &self.names {
                let _ = fs::remove_dir_all(self.root.join(name));
            }
        }
    }
}

/// The next memtable and its WAL, filled with what is written while a flush runs.
pub(crate) struct Tail {
    l0: L0Memtable,
    path: PathBuf,
    source: File,
    copied: u64,
    len: u64,
    ids: Vec<u64>,
}

/// The parts of a snapshot that a commit replaces.
pub(crate) struct NextSegments {
    pub(crate) entries: Vec<ManifestSegment>,
    pub(crate) segments: Vec<Arc<MmapSegment>>,
    pub(crate) tombstones: Vec<SegmentTombstones>,
    pub(crate) obsolete_files: Vec<PathBuf>,
    pub(crate) obsolete_dirs: Vec<PathBuf>,
}

impl NextSegments {
    pub(crate) fn with_capacity(n: usize) -> Self {
        Self {
            entries: Vec::with_capacity(n),
            segments: Vec::with_capacity(n),
            tombstones: Vec::with_capacity(n),
            obsolete_files: Vec::new(),
            obsolete_dirs: Vec::new(),
        }
    }

    pub(crate) fn push(
        &mut self,
        name: String,
        tombstone_file: Option<String>,
        segment: Arc<MmapSegment>,
        tombstones: SegmentTombstones,
    ) {
        self.entries.push(ManifestSegment { name, tombstone_file });
        self.segments.push(segment);
        self.tombstones.push(tombstones);
    }

    pub(crate) fn retire(&mut self, core: &EngineCore, entry: &ManifestSegment) {
        self.obsolete_dirs.push(core.root_dir.join(&entry.name));
        if let Some(tf) = &entry.tombstone_file {
            self.obsolete_files.push(core.root_dir.join(tf));
        }
    }
}

const fn over(docs: usize, slots: usize, wal: u64, factor: usize) -> bool {
    docs >= FLUSH_AT_DOCS * factor
        || slots >= FLUSH_AT_DOCS * factor
        || wal >= FLUSH_AT_WAL_BYTES * factor as u64
}

fn l0_over(s: &EngineSnapshot, factor: usize) -> bool {
    over(s.l0.len(), s.l0.total_slots(), s.wal_offset, factor)
}

/// Picks the segments worth merging, or none. Large segments with few deleted documents stay as
/// they are, wherever they are in the list, so one old segment never causes a full rewrite.
/// `flushed` is how many of the newest segments the caller has just added.
fn merge_candidates(cur: &EngineSnapshot, flushed: usize) -> Vec<usize> {
    let n = cur.segments.len();
    if n < 4 + flushed {
        return Vec::new();
    }
    let full = (COMPACT_WAVE_MAX_DOCS as u64) / 2;
    let mut rest: u64 = cur.segments.iter().map(|s| u64::from(s.meta.doc_count)).sum();
    let mut picked = Vec::new();
    let mut any_dirty = false;
    for i in 0..n {
        let docs = u64::from(cur.segments[i].meta.doc_count);
        let after = rest.saturating_sub(docs);
        let clean = docs > 0 && cur.tombstones[i].len().saturating_mul(5) < docs;
        any_dirty |= !clean && docs > 0;
        let dwarfs_rest =
            picked.is_empty() && i + 2 + flushed < n && docs >= after.saturating_mul(4);
        if clean && (docs >= full || dwarfs_rest) {
            rest = after;
        } else {
            picked.push(i);
        }
    }
    if picked.len() < n && picked.len() < 4 + flushed && !any_dirty {
        picked.clear();
    }
    picked
}

impl EngineCore {
    /// Moves the documents in memory into a new segment. Writes made meanwhile stay in memory.
    pub fn flush_l0(&self, num_threads: usize) -> io::Result<Option<SegmentMeta>> {
        self.ensure_writable()?;
        let _f = self.maintenance.flush_lock.lock();
        let (start, docs, source) = {
            let _w = self.write_lock.lock();
            let s = self.snap.load_full();
            let docs = s.l0.snapshot_live_docs();
            // Opened here, so it stays this WAL even if a bulk write replaces the file.
            (s, docs, self.open_wal()?)
        };
        if docs.is_empty() && start.wal_offset == 0 {
            return Ok(None);
        }
        let built = self.build_flushed(&start, &docs, num_threads)?;
        drop(docs);
        let mut tail = self.open_tail(&start, source, NEXT_WAL[0])?;
        // Each pass is shorter than the one before unless writes outrun it.
        for _ in 0..8 {
            let cur = self.snap.load_full();
            if !Arc::ptr_eq(&cur.l0, &start.l0)
                || cur.wal_offset.saturating_sub(tail.copied) <= TAIL_UNDER_LOCK
            {
                break;
            }
            self.extend_tail(&mut tail, cur.wal_offset, &start)?;
            tail.l0.sync_wal()?;
        }
        let w = self.write_lock.lock();
        let cur = self.snap.load_full();
        if !Arc::ptr_eq(&cur.l0, &start.l0) {
            // A bulk write emptied the memory itself, so everything flushed here is already in a
            // segment, possibly in a newer version.
            return Ok(None);
        }
        self.extend_tail(&mut tail, cur.wal_offset, &start)?;
        let flushed = self.publish_flushed_locked(&cur, built, tail)?;
        drop(w);
        // Freeing this many documents takes a while. Outlive the searches still reading them, so
        // that none of them has to do it.
        let old = Arc::clone(&start.l0);
        drop((start, cur));
        for _ in 0..1_000 {
            if Arc::strong_count(&old) == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(flushed)
    }

    /// `flush_l0` for callers that already hold the write lock.
    pub(crate) fn flush_l0_locked(&self, num_threads: usize) -> io::Result<()> {
        let cur = self.snap.load_full();
        let docs = cur.l0.snapshot_live_docs();
        if docs.is_empty() && cur.wal_offset == 0 {
            return Ok(());
        }
        let built = self.build_flushed(&cur, &docs, num_threads)?;
        let tail = self.open_tail(&cur, self.open_wal()?, NEXT_WAL[1])?;
        self.publish_flushed_locked(&cur, built, tail).map(|_| ())
    }

    fn build_flushed(
        &self,
        start: &EngineSnapshot,
        docs: &[DocInput],
        threads: usize,
    ) -> io::Result<Built> {
        if docs.is_empty() {
            return Built::open(&self.root_dir, Vec::new());
        }
        let name = self.next_segment_name();
        let dict = self.newest_docstore_dict_path(start);
        build_segment_from_docs_with_fallback_dict(
            docs,
            &self.root_dir.join(&name),
            &self.schema,
            threads,
            dict.as_deref(),
        )?;
        Built::open(&self.root_dir, vec![name])
    }

    fn open_wal(&self) -> io::Result<File> {
        File::open(self.root_dir.join(WAL))
    }

    /// Starts an empty memtable that takes over from the end of `source`, the WAL of `start`.
    fn open_tail(&self, start: &EngineSnapshot, source: File, name: &str) -> io::Result<Tail> {
        let path = self.root_dir.join(name);
        let _ = fs::remove_file(&path);
        let (l0, _, _) = L0Memtable::open_with_mode(
            Some(&path),
            true,
            &self.schema,
            start.meta.avgdl_title,
            start.meta.avgdl_code,
            start.meta.avgdl_body,
        )?;
        Ok(Tail { l0, path, source, copied: start.wal_offset, len: 0, ids: Vec::new() })
    }

    fn extend_tail(&self, tail: &mut Tail, upto: u64, start: &EngineSnapshot) -> io::Result<()> {
        if upto <= tail.copied {
            return Ok(());
        }
        let mut raw = vec![0u8; (upto - tail.copied) as usize];
        tail.source.seek(SeekFrom::Start(tail.copied))?;
        tail.source.read_exact(&mut raw)?;
        let m = &start.meta;
        let (len, ids) = tail.l0.append_frames(
            &raw,
            &self.schema,
            [m.avgdl_title, m.avgdl_code, m.avgdl_body],
        )?;
        tail.copied = upto;
        tail.len = len;
        tail.ids.extend(ids);
        Ok(())
    }

    fn publish_flushed_locked(
        &self,
        cur: &EngineSnapshot,
        mut built: Built,
        tail: Tail,
    ) -> io::Result<Option<SegmentMeta>> {
        // The next WAL replaces one that may already be on disk, so it must be there first.
        tail.l0.sync_wal()?;
        let next_gen = cur.generation + 1;
        let mut next = NextSegments::with_capacity(cur.segments.len() + 1);
        let first = built.segments.first().map(|(_, seg)| seg.meta.clone());
        let drop_empty =
            first.is_some() && cur.segments.len() == 1 && cur.segments[0].meta.doc_count == 0;
        for ((entry, seg), ts) in
            cur.manifest_segments.iter().zip(&cur.segments).zip(&cur.tombstones)
        {
            if drop_empty {
                next.retire(self, entry);
                continue;
            }
            let file =
                self.persist_kept_tombstone(next_gen, entry, ts, &mut next.obsolete_files)?;
            next.push(entry.name.clone(), file, Arc::clone(seg), ts.persisted());
        }
        for (name, seg) in &built.segments {
            // The next WAL names these documents, so reopening the index marks them again.
            let dead: Vec<u32> =
                tail.ids.iter().filter_map(|&id| seg.find_internal_id_by_ext_id(id)).collect();
            let ts = SegmentTombstones::empty();
            let ts = ts.with_added(&dead).unwrap_or(ts);
            next.push(name.clone(), None, Arc::clone(seg), ts);
        }
        built.keep = true;
        self.commit_generation_locked(cur, next, Some(tail))?;
        Ok(first)
    }

    /// Puts the next WAL in place of the current one.
    pub(crate) fn replace_wal(&self, tail: Tail) -> io::Result<(L0Memtable, u64)> {
        fs::rename(&tail.path, self.root_dir.join(WAL))?;
        sync_dir(&self.root_dir);
        Ok((tail.l0, tail.len))
    }

    /// Merges segments `picked` from `start`. The caller holds `merge_lock`.
    fn merge(&self, start: &EngineSnapshot, picked: &[usize], threads: usize) -> io::Result<()> {
        let sources: Vec<Arc<MmapSegment>> =
            picked.iter().map(|&i| Arc::clone(&start.segments[i])).collect();
        let was: Vec<SegmentTombstones> =
            picked.iter().map(|&i| start.tombstones[i].clone()).collect();
        let names = compact_segments_into_waves(
            &sources,
            &was,
            &self.root_dir,
            &self.maintenance.next_seg_id,
            &self.schema,
            threads,
            self.newest_docstore_dict_path(start).as_deref(),
            &self.maintenance.closing,
        )?;
        let mut built = Built::open(&self.root_dir, names)?;

        // The sources can hold the only copy on disk of a document whose replacement is still in an
        // unsynced WAL, so the WAL must be there before they go. The first call leaves the second,
        // under the lock, little to wait for.
        self.sync_wal()?;
        let _w = self.write_lock.lock();
        let cur = self.snap.load_full();
        cur.l0.sync_wal()?;
        let mut places = Vec::with_capacity(picked.len());
        for &i in picked {
            let name = &start.manifest_segments[i].name;
            match cur.manifest_segments.iter().position(|e| e.name == *name) {
                Some(at) => places.push(at),
                // Only the empty segment of a new index is ever dropped without `merge_lock`.
                None => return Ok(()),
            }
        }
        // Carry over what was replaced or deleted during the merge.
        let mut late = vec![RoaringBitmap::new(); built.segments.len()];
        for ((seg, was), &at) in sources.iter().zip(&was).zip(&places) {
            let now = &cur.tombstones[at];
            if now.len() == was.len() {
                continue;
            }
            now.for_each_sorted(|d| {
                if !was.contains(d) {
                    let id = seg.external_id(d);
                    for ((_, new), dead) in built.segments.iter().zip(&mut late) {
                        if let Some(x) = new.find_internal_id_by_ext_id(id) {
                            dead.insert(x);
                        }
                    }
                }
                true
            });
        }
        let next_gen = cur.generation + 1;
        let mut next = NextSegments::with_capacity(cur.segments.len() + built.segments.len());
        let first = places.iter().copied().min().unwrap_or(0);
        for i in 0..cur.segments.len() {
            if i == first {
                for ((name, seg), dead) in built.segments.iter().zip(&late) {
                    // An earlier flush may have dropped these from the WAL, so save them now.
                    let file = if dead.is_empty() {
                        None
                    } else {
                        let file = format!("tomb_{next_gen}_{name}.roar");
                        write_tombstone_file(&self.root_dir, &file, dead)?;
                        Some(file)
                    };
                    let ts = SegmentTombstones::from_bitmap(dead.clone());
                    next.push(name.clone(), file, Arc::clone(seg), ts);
                }
            }
            let entry = &cur.manifest_segments[i];
            if places.contains(&i) {
                next.retire(self, entry);
            } else {
                // The WAL still names whatever these files lack.
                next.push(
                    entry.name.clone(),
                    entry.tombstone_file.clone(),
                    Arc::clone(&cur.segments[i]),
                    cur.tombstones[i].clone(),
                );
            }
        }
        built.keep = true;
        self.commit_generation_locked(&cur, next, None)?;
        Ok(())
    }

    /// Moves the documents in memory into a segment, then merges small segments when at least four
    /// have accumulated. Returns the new segment's metadata.
    pub fn compact_tiered(&self, num_threads: usize) -> io::Result<Option<SegmentMeta>> {
        self.ensure_writable()?;
        let _m = self.maintenance.merge_lock.lock();
        let flushed = self.flush_l0(num_threads)?;
        let cur = self.snap.load_full();
        let picked = merge_candidates(&cur, usize::from(flushed.is_some()));
        if picked.is_empty() {
            return Ok(flushed);
        }
        self.merge(&cur, &picked, num_threads)?;
        Ok(Some(self.snap.load().meta.clone()))
    }

    /// Merges everything written before the call into as few segments as possible.
    pub fn compact(&self, num_threads: usize) -> io::Result<SegmentMeta> {
        self.ensure_writable()?;
        let _m = self.maintenance.merge_lock.lock();
        self.flush_l0(num_threads)?;
        let cur = self.snap.load_full();
        if cur.segments.len() > 1 || !cur.tombstones.iter().all(SegmentTombstones::is_empty) {
            let all: Vec<usize> = (0..cur.segments.len()).collect();
            self.merge(&cur, &all, num_threads)?;
        }
        Ok(self.snap.load().meta.clone())
    }

    pub(crate) fn next_segment_name(&self) -> String {
        format!("seg_{}", self.maintenance.next_seg_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Starts a flush in the background once enough is in memory.
    pub(crate) fn flush_soon_if_full(&self) {
        if l0_over(&self.snap.load(), 1) {
            self.start(Job::Flush);
        }
    }

    pub(crate) fn merge_soon(&self) {
        self.start(Job::Merge);
    }

    /// Slows writes down to the speed of the disk: does the overdue work here when the background
    /// jobs have fallen far behind or failed. Call before taking the write lock.
    pub(crate) fn make_room(&self) -> io::Result<()> {
        let s = self.snap.load();
        let full = l0_over(&s, FULL_FACTOR);
        let many = s.segments.len() >= MAX_DUE_SEGMENTS
            && merge_candidates(&s, 1).len() >= MAX_DUE_SEGMENTS;
        drop(s);
        if full {
            self.flush_l0(default_threads())?;
            self.maintenance.flusher.state.lock().retry_at = None;
        }
        if many {
            self.compact_tiered(default_threads())?;
            self.maintenance.merger.state.lock().retry_at = None;
        }
        Ok(())
    }

    const fn worker(&self, job: Job) -> &Worker {
        match job {
            Job::Flush => &self.maintenance.flusher,
            Job::Merge => &self.maintenance.merger,
        }
    }

    fn start(&self, job: Job) {
        let mut w = self.worker(job).state.lock();
        if w.retry_at.is_some_and(|t| Instant::now() < t)
            || self.maintenance.closing.load(Ordering::Acquire)
        {
            return;
        }
        w.wanted = true;
        if w.running {
            return;
        }
        let Some(core) = self.me.upgrade() else {
            return;
        };
        let name = match job {
            Job::Flush => "talon-flush",
            Job::Merge => "talon-merge",
        };
        match std::thread::Builder::new().name(name.into()).spawn(move || core.work(job)) {
            Ok(t) => {
                w.running = true;
                if let Some(finished) = w.thread.replace(t) {
                    let _ = finished.join();
                }
            }
            Err(_) => w.retry_at = Some(Instant::now() + RETRY_AFTER),
        }
    }

    fn work(&self, job: Job) {
        // Leave half the cores to searches and writes.
        let threads = (default_threads() / 2).max(1);
        loop {
            {
                let mut w = self.worker(job).state.lock();
                if !w.wanted || self.maintenance.closing.load(Ordering::Acquire) {
                    w.running = false;
                    return;
                }
                w.wanted = false;
            }
            let done = catch_unwind(AssertUnwindSafe(|| self.run(job, threads)));
            let mut w = self.worker(job).state.lock();
            if matches!(done, Ok(Ok(()))) {
                w.retry_at = None;
            } else {
                w.retry_at = Some(Instant::now() + RETRY_AFTER);
                w.running = false;
                return;
            }
        }
    }

    fn run(&self, job: Job, threads: usize) -> io::Result<()> {
        match job {
            Job::Flush => {
                if l0_over(&self.snap.load(), 1) {
                    self.flush_l0(threads)?;
                    self.start(Job::Merge);
                }
            }
            Job::Merge => {
                let _m = self.maintenance.merge_lock.lock();
                let cur = self.snap.load_full();
                let picked = merge_candidates(&cur, 1);
                if !picked.is_empty() {
                    self.merge(&cur, &picked, threads)?;
                }
            }
        }
        Ok(())
    }

    /// Stops the background jobs and waits for them. A merge in progress is abandoned.
    pub(crate) fn stop_maintenance(&self) {
        self.maintenance.closing.store(true, Ordering::Release);
        for job in [Job::Flush, Job::Merge] {
            let thread = self.worker(job).state.lock().thread.take();
            if let Some(t) = thread {
                let _ = t.join();
            }
        }
    }

    /// Waits until no background job is running or due.
    #[doc(hidden)]
    pub fn wait_for_maintenance(&self) {
        for job in [Job::Flush, Job::Merge] {
            while self.worker(job).state.lock().running {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// Deletes segments and temporary files that a crash left behind. The caller holds the
    /// index's writer lock.
    pub(crate) fn remove_leftovers(&self) {
        let cur = self.snap.load();
        let used = |name: &str| {
            cur.manifest_segments
                .iter()
                .any(|e| e.name == name || e.tombstone_file.as_deref() == Some(name))
        };
        let Ok(files) = fs::read_dir(&self.root_dir) else {
            return;
        };
        for f in files.flatten() {
            let name = f.file_name();
            let Some(name) = name.to_str().filter(|n| crate::is_index_file(n)) else {
                continue;
            };
            let ours =
                name.starts_with("seg_") || name.starts_with("tomb_") || NEXT_WAL.contains(&name);
            if ours && !used(name) {
                // Only the files a segment is made of, in case the name is someone else's.
                if name.starts_with("seg_") {
                    remove_segment_dir(&f.path());
                } else {
                    let _ = fs::remove_file(f.path());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IndexSchema, TalonEngine};

    /// A merge drops the old copy of a replaced document, so the new one must be on disk by then.
    #[test]
    fn a_merge_puts_newer_copies_on_disk_before_it_drops_older_ones() {
        let dir = std::env::temp_dir().join(format!("talon_merge_sync_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let eng = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let doc = |id, year| DocInput { id, year, title: "q".into(), ..DocInput::default() };
        eng.ingest_segment_from_docs(&[doc(1, 1)], 1).unwrap();
        eng.ingest_segment_from_docs(&[doc(2, 1)], 1).unwrap();
        for replaced_before in [true, false] {
            let start = eng.snap.load_full();
            eng.upsert_live(doc(1, 2)).unwrap();
            assert!(!eng.snap.load().l0.is_synced());
            let start = if replaced_before { eng.snap.load_full() } else { start };
            let all: Vec<usize> = (0..start.segments.len()).collect();
            eng.merge(&start, &all, 1).unwrap();
            assert!(eng.snap.load().l0.is_synced());
        }
        drop(eng);
        fs::remove_dir_all(&dir).unwrap();
    }
}
