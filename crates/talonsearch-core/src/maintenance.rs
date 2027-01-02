//! Moves documents from memory into segments, and small segments into larger ones, while writes and
//! searches go on.
//!
//! Each job works from a snapshot and takes the write lock only to give new documents a table of
//! their own and to publish its result, after carrying over what was written in the meantime.
//!
//! Lock order: `merge_lock`, `flush_lock`, `write_lock`.

use crate::doc::DocInput;
use crate::memtable::{L0Memtable, Older, WalLog, LOG_AGAIN};
use crate::segment::{
    build_segment_from_docs_with_older_dict, compact_segments_into_waves, looks_like_segment_dir,
    remove_segment_dir, reserve_segment, MmapSegment, OlderDict, SegmentMeta, SegmentTombstones,
};
use crate::{
    aggregate_meta, default_threads, sync_dir, write_tombstone_file, EngineCore, EngineSnapshot,
    ManifestSegment,
};
use parking_lot::{Condvar, Mutex};
use roaring::RoaringBitmap;
use std::borrow::Borrow;
use std::fs;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Documents in memory start moving to a segment at this many, or at this many WAL bytes.
const FLUSH_AT_DOCS: usize = 32_768;
const FLUSH_AT_WAL_BYTES: u64 = 32 * 1024 * 1024;
/// A write waits for the documents in memory to be moved once they pass the limits this many times.
const FULL_FACTOR: usize = 8;
/// A segment with more documents learns a dictionary of its own, which then takes little of the time.
/// Smaller ones are merged sooner or later, and a merge always learns one.
const KEEP_DICT_MAX_DOCS: usize = 65_536;
/// A write waits for a merge once this many segments are due for one.
const MAX_DUE_SEGMENTS: usize = 32;
/// A background job that failed is tried again after this long, then after twice as long each time.
const RETRY_AFTER: Duration = Duration::from_secs(1);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
/// Bytes written during a flush that are small enough to carry over under the write lock.
const TAIL_UNDER_LOCK: u64 = 64 * 1024;

const WAL: &str = "l0.wal";
/// The next WAL while a flush prepares it. A flush under the write lock can overlap one that is
/// not, so it uses the second name.
const NEXT_WAL: [&str; 3] = ["l0.wal.tmp", "l0.wal.locked.tmp", LOG_AGAIN];

/// Makes the calling thread give the memory it has freed back to the system.
static SWEEP: OnceLock<extern "C" fn()> = OnceLock::new();
/// Whether threads of the shared pool have prepared documents.
pub(crate) static POOL_HAS_WRITTEN: AtomicBool = AtomicBool::new(false);

/// Says how a thread gives the memory it has freed back to the system, for an allocator that keeps it
/// for each thread. It runs after a flush, on the threads that wrote, and must not panic.
pub fn set_memory_sweep(sweep: extern "C" fn()) {
    let _ = SWEEP.set(sweep);
}

/// Nothing waits for the threads of the pool, which may be busy.
fn sweep_memory() {
    if let Some(&sweep) = SWEEP.get() {
        if POOL_HAS_WRITTEN.load(Ordering::Relaxed) {
            rayon::spawn_broadcast(move |_| sweep());
        }
        sweep();
    }
}

/// Whether a manifest with these segments names the file or directory `name`.
pub(crate) fn is_named(segments: &[ManifestSegment], name: &str) -> bool {
    segments.iter().any(|e| e.name == name || e.tombstone_file.as_deref() == Some(name))
}

/// Deletes what a stopped flush, merge or upgrade has left: segments, deletions and logs that are not
/// `used`. Only for the one that holds the lock of the index.
pub(crate) fn remove_unused(root_dir: &std::path::Path, used: impl Fn(&str) -> bool) {
    let Ok(files) = fs::read_dir(root_dir) else {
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
                // Not through a link, whose target is someone else's.
                let real = f.file_type().is_ok_and(|t| t.is_dir());
                if real && looks_like_segment_dir(&f.path()) {
                    remove_segment_dir(&f.path());
                }
            } else {
                let _ = fs::remove_file(f.path());
            }
        }
    }
}

/// Threads for filling indexes. All fills that run at the same time share them, and they end with the last one,
/// with the memory of each. Those of the shared pool would stay.
#[derive(Debug, Default)]
pub struct FillThreads(Option<Arc<rayon::ThreadPool>>);

impl FillThreads {
    /// Runs `work` there. The first call starts the threads, so call it when there is something to do, and not
    /// while a database is waited for.
    pub fn run<T: Send>(&mut self, work: impl FnOnce() -> T + Send) -> T {
        static SHARED: Mutex<Weak<rayon::ThreadPool>> = Mutex::new(Weak::new());
        if self.0.is_none() {
            let mut shared = SHARED.lock();
            self.0 = shared.upgrade().or_else(|| {
                let threads = rayon::ThreadPoolBuilder::new().num_threads(default_threads());
                let pool = Arc::new(threads.build().ok()?);
                *shared = Arc::downgrade(&pool);
                Some(pool)
            });
        }
        match &self.0 {
            Some(pool) => pool.install(work),
            None => work(),
        }
    }
}

impl Drop for FillThreads {
    /// The thread that read the documents may wait for long now, for the next time or for ever.
    fn drop(&mut self) {
        if let Some(sweep) = SWEEP.get() {
            sweep();
        }
    }
}

/// Runs `work` with threads that end after it.
pub(crate) fn with_own_threads<T: Send>(threads: usize, work: impl FnOnce() -> T + Send) -> T {
    match rayon::ThreadPoolBuilder::new().num_threads(threads).build() {
        Ok(pool) => pool.install(work),
        Err(_) => work(),
    }
}

/// A background job that runs at most once at a time.
#[derive(Default)]
struct Worker {
    state: Mutex<WorkerState>,
    /// Ends the wait before another attempt.
    wake: Condvar,
    runs: AtomicU64,
    failures: AtomicU64,
    nanos: AtomicU64,
}

/// What one kind of background job has done since the index was opened.
#[derive(Debug, Clone, Copy)]
pub struct JobStats {
    /// `flush` moves documents from memory to disk, `merge` joins segments.
    pub name: &'static str,
    /// Runs that finished and had something to do.
    pub runs: u64,
    /// Runs that failed. Each is tried again.
    pub failures: u64,
    /// Time spent in `runs`.
    pub time: Duration,
}

#[derive(Default)]
struct WorkerState {
    thread: Option<JoinHandle<()>>,
    running: bool,
    wanted: bool,
    /// The last run failed and the thread is waiting to try again. If attempts keep failing, writes
    /// do the work themselves once memory is full, so the caller sees the error.
    waiting: bool,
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
    /// The next flush moves what is in memory, however little it is.
    is_quiet: AtomicBool,
    pub(crate) next_seg_id: AtomicU64,
}

impl Maintenance {
    pub(crate) fn new(next_seg_id: u64) -> Self {
        Self { next_seg_id: AtomicU64::new(next_seg_id), ..Self::default() }
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy)]
enum Job {
    Flush,
    Merge,
}

/// Segments not yet published. Their directories are deleted unless they are kept.
pub(crate) struct Built {
    root: PathBuf,
    pub(crate) segments: Vec<(String, Arc<MmapSegment>)>,
    names: Vec<String>,
    keep: bool,
}

impl Built {
    pub(crate) fn open(root: &std::path::Path, names: Vec<String>) -> io::Result<Self> {
        let mut built = Self { root: root.to_path_buf(), segments: Vec::new(), names, keep: false };
        built.open_segments()?;
        Ok(built)
    }

    fn open_segments(&mut self) -> io::Result<()> {
        for name in &self.names {
            let seg = Arc::new(MmapSegment::open(&self.root.join(name))?);
            self.segments.push((name.clone(), seg));
        }
        Ok(())
    }

    /// Call once a manifest names the segments.
    pub(crate) const fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for Built {
    fn drop(&mut self) {
        if !self.keep {
            for name in &self.names {
                remove_segment_dir(&self.root.join(name));
            }
        }
    }
}

/// Files that nothing on disk refers to yet. They are deleted unless they are kept.
#[derive(Default)]
pub(crate) struct NewFiles(Vec<PathBuf>);

impl NewFiles {
    pub(crate) fn keep(&mut self) {
        self.0.clear();
    }
}

impl Drop for NewFiles {
    fn drop(&mut self) {
        for f in &self.0 {
            let _ = fs::remove_file(f);
        }
    }
}

/// The next WAL while a flush fills it with what was written since it began.
pub(crate) struct NextLog {
    log: WalLog,
    /// The file, until it takes the place of the current one.
    file: NewFiles,
    copied: u64,
    len: u64,
}

impl NextLog {
    /// Copies the WAL of `from` up to `upto`.
    fn extend(&mut self, from: &L0Memtable, upto: u64) -> io::Result<()> {
        if upto <= self.copied {
            return Ok(());
        }
        self.len = self.log.copy(&from.read_log(self.copied, upto)?)?;
        self.copied = upto;
        Ok(())
    }

    fn with(self, l0: impl FnOnce(WalLog) -> L0Memtable) -> Tail {
        Tail { l0: l0(self.log), file: self.file, len: self.len }
    }
}

/// The documents that stay in memory after a flush, and their WAL.
pub(crate) struct Tail {
    pub(crate) l0: L0Memtable,
    /// The WAL, until it takes the place of the current one.
    file: NewFiles,
    pub(crate) len: u64,
}

/// The parts of a snapshot that a commit replaces.
pub(crate) struct NextSegments {
    pub(crate) entries: Vec<ManifestSegment>,
    pub(crate) segments: Vec<Arc<MmapSegment>>,
    pub(crate) tombstones: Vec<SegmentTombstones>,
    pub(crate) obsolete_files: Vec<PathBuf>,
    pub(crate) obsolete_dirs: Vec<PathBuf>,
    pub(crate) written: NewFiles,
}

impl NextSegments {
    pub(crate) fn with_capacity(n: usize) -> Self {
        Self {
            entries: Vec::with_capacity(n),
            segments: Vec::with_capacity(n),
            tombstones: Vec::with_capacity(n),
            obsolete_files: Vec::new(),
            obsolete_dirs: Vec::new(),
            written: NewFiles::default(),
        }
    }

    pub(crate) fn write_tombstones(
        &mut self,
        core: &EngineCore,
        name: &str,
        dead: &RoaringBitmap,
    ) -> io::Result<()> {
        self.written.0.push(core.root_dir.join(name));
        write_tombstone_file(&core.root_dir, name, dead)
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

/// Whether a segment is worth rewriting for the space its deleted documents still take: large,
/// and at least a fifth of its documents deleted. This is the same line that keeps a segment
/// out of a merge at all (see `clean` in `merge_candidates`), applied on its own.
fn dirty_large(cur: &EngineSnapshot, i: usize) -> bool {
    let docs = u64::from(cur.segments[i].meta.doc_count);
    docs > 0 && cur.tombstones[i].len().saturating_mul(5) >= docs && cur.segments[i].meta.is_large()
}

/// Whether any segment of the snapshot is worth such a rewrite.
fn has_dirty_large(cur: &EngineSnapshot) -> bool {
    (0..cur.segments.len()).any(|i| dirty_large(cur, i))
}

/// Picks the segments worth merging, or none. Large segments with few deleted documents stay as
/// they are, wherever they are in the list, so one old segment never causes a full rewrite.
/// `flushed` is how many of the newest segments the caller has just added.
fn merge_candidates(cur: &EngineSnapshot, flushed: usize) -> Vec<usize> {
    let n = cur.segments.len();
    if n < 4 + flushed {
        // Live-ratio triggers do not wait for a fourth segment: a large segment with at least
        // a fifth of its documents deleted is rewritten on its own, so a delete-heavy index
        // with few segments still reclaims its dead space.
        return (0..n).filter(|&i| dirty_large(cur, i)).collect();
    }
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
        if clean && (cur.segments[i].meta.is_large() || dwarfs_rest) {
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

#[cfg(test)]
pub(crate) type Hook = Arc<dyn Fn(&EngineCore, &str, u64) + Send + Sync>;

impl EngineCore {
    /// Lets a test copy the index as a crash here would leave it, or write to it. `cur` is the
    /// snapshot whose WAL is in place, or `None` when that WAL has just been replaced.
    #[cfg_attr(not(test), expect(clippy::unused_self, reason = "only tests use it"))]
    #[inline]
    pub(crate) fn crash_point(&self, at: &str, cur: Option<&EngineSnapshot>) {
        #[cfg(test)]
        {
            let hook = self.crash_test.lock().clone();
            if let Some(f) = hook {
                f(self, at, cur.map_or(u64::MAX, |s| s.l0.synced_bytes()));
            }
        }
        #[cfg(not(test))]
        let _ = (at, cur);
    }

    /// Moves the documents in memory into a new segment. Writes made meanwhile stay in memory.
    pub fn flush_l0(&self, num_threads: usize) -> io::Result<Option<SegmentMeta>> {
        let meta = self.flush(num_threads).map(|(_, meta)| meta)?;
        if let Some(priv_eng) = &self.private {
            let companion_before = self.private_companion_version();
            let _ = priv_eng.load().flush_l0(num_threads)?;
            if let Some(from) = companion_before {
                self.refresh_private_companion_stamp(from);
            }
        }
        Ok(meta)
    }

    /// `flush_l0`, and whether there was anything to do.
    fn flush(&self, num_threads: usize) -> io::Result<(bool, Option<SegmentMeta>)> {
        let (left_over, worked, meta) = self.flush_next(num_threads)?;
        if !left_over {
            return Ok((worked, meta));
        }
        let (_, more, newer) = self.flush_next(num_threads)?;
        Ok((worked || more, newer.or(meta)))
    }

    /// Moves what a flush that failed has left, or else what is in memory. Also tells which.
    fn flush_next(&self, num_threads: usize) -> io::Result<(bool, bool, Option<SegmentMeta>)> {
        let flushing = self.maintenance.flush_lock.lock();
        // Checked with the lock held, so that `close` can wait for whoever passed the check.
        self.ensure_writable()?;
        let left = self.snap.load().l0.older().cloned();
        let left_over = left.is_some();
        let Some(older) = left.or_else(|| self.split_l0()) else {
            return Ok((false, false, None));
        };
        let table = Arc::clone(&older.table);
        let (worked, meta) = self.flush_older(older, num_threads)?;
        drop(flushing);
        // Freeing this many documents takes a while. Outlive the searches still reading them, so
        // that none of them has to do it.
        for _ in 0..1_000 {
            if Arc::strong_count(&table) == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(table);
        sweep_memory();
        Ok((left_over, worked, meta))
    }

    /// Lets new documents go into an empty table from now on, and returns the one before it.
    pub(crate) fn split_l0(&self) -> Option<Arc<Older>> {
        let _w = self.write_lock.lock();
        let s = self.snap.load_full();
        if s.l0.is_empty() && s.wal_offset == 0 {
            return None;
        }
        // The averages that the segments will have together with the one to be built.
        let (docs, lengths) = s.l0.fresh().lengths();
        let in_segments: f64 = s.segments.iter().map(|x| f64::from(x.meta.doc_count)).sum();
        let mut avgdl = aggregate_meta(&s.segments, &s.tombstones).avgdl();
        if docs > 0 {
            for (avg, sum) in avgdl.iter_mut().zip(lengths) {
                let all = f64::from(*avg) * in_segments + sum as f64;
                *avg = (all / (in_segments + docs as f64)) as f32;
            }
        }
        let l0 = Arc::new(s.l0.split(s.wal_offset, avgdl));
        let older = l0.older().cloned();
        self.snap.store(Arc::new(EngineSnapshot {
            generation: s.generation,
            wal_offset: s.wal_offset,
            wal_damaged: s.wal_damaged,
            wal_unpublished: s.wal_unpublished,
            manifest_segments: s.manifest_segments.clone(),
            segments: s.segments.clone(),
            tombstones: s.tombstones.clone(),
            l0,
            meta: s.meta.clone(),
        }));
        older
    }

    /// Moves the documents of `older` into a segment.
    fn flush_older(
        &self,
        older: Arc<Older>,
        num_threads: usize,
    ) -> io::Result<(bool, Option<SegmentMeta>)> {
        let is_there =
            |s: &EngineSnapshot| s.l0.older().is_some_and(|now| Arc::ptr_eq(now, &older));
        let start = {
            let _w = self.write_lock.lock();
            self.snap.load_full()
        };
        if !is_there(&start) {
            return Ok((false, None));
        }
        let built = self.build_flushed(&start, &older.table.live_docs(), num_threads)?;
        drop(start);
        self.crash_point("unlocked", None);
        let mut next = self.open_next_log(older.wal_end, NEXT_WAL[0])?;
        self.snap.load_full().l0.sync_wal()?;
        // Leaves the syncs under the write lock little to wait for. Each pass is shorter than the
        // one before, unless writes come as fast as it copies them.
        let mut before = u64::MAX;
        loop {
            let cur = self.snap.load_full();
            let left = cur.wal_offset.saturating_sub(next.copied);
            if !is_there(&cur) || left <= TAIL_UNDER_LOCK || left > before / 4 * 3 {
                break;
            }
            before = left;
            self.crash_point("carrying over", None);
            next.extend(&cur.l0, cur.wal_offset)?;
            next.log.sync()?;
            cur.l0.sync_wal()?;
        }
        let _w = self.write_lock.lock();
        let cur = self.snap.load_full();
        if !is_there(&cur) {
            // A bulk write emptied the memory itself, so everything flushed here is already in a
            // segment, possibly in a newer version.
            return Ok((false, None));
        }
        next.extend(&cur.l0, cur.wal_offset)?;
        let tail = next.with(|log| cur.l0.without_older(log));
        let gone = older.gone();
        drop(older);
        let flushed = self.publish_flushed_locked(&cur, built, tail, &gone)?;
        Ok((true, flushed))
    }

    /// `flush_l0` for callers that already hold the write lock.
    pub(crate) fn flush_l0_locked(&self, num_threads: usize) -> io::Result<()> {
        self.ensure_writable()?;
        let cur = self.snap.load_full();
        let docs = cur.l0.live_docs();
        if docs.is_empty() && cur.wal_offset == 0 {
            return Ok(());
        }
        let built = self.build_flushed(&cur, &docs, num_threads)?;
        let next = self.open_next_log(cur.wal_offset, NEXT_WAL[1])?;
        // Its averages are set when it is published, as it is empty.
        let tail = next.with(|log| L0Memtable::with_log(cur.l0.avgdl(), log));
        self.publish_flushed_locked(&cur, built, tail, &[]).map(|_| ())
    }

    fn build_flushed<D: Borrow<DocInput> + Sync>(
        &self,
        start: &EngineSnapshot,
        docs: &[D],
        threads: usize,
    ) -> io::Result<Built> {
        if docs.is_empty() {
            return Built::open(&self.root_dir, Vec::new());
        }
        self.build_segment(start, docs, threads)
    }

    /// Builds one segment from `docs`, which nothing refers to yet.
    pub(crate) fn build_segment<D: Borrow<DocInput> + Sync>(
        &self,
        cur: &EngineSnapshot,
        docs: &[D],
        threads: usize,
    ) -> io::Result<Built> {
        let name = reserve_segment(&self.root_dir, &self.maintenance.next_seg_id)?;
        let dir = self.root_dir.join(&name);
        let mut built = Built {
            root: self.root_dir.clone(),
            segments: Vec::new(),
            names: vec![name],
            keep: false,
        };
        let dict = self.newest_docstore_dict(cur);
        let dict = dict.as_ref().map(|(path, is_full)| OlderDict {
            path,
            is_enough: *is_full && docs.len() <= KEEP_DICT_MAX_DOCS,
        });
        build_segment_from_docs_with_older_dict(docs, None, &dir, &self.schema, threads, dict)?;
        built.open_segments()?;
        Ok(built)
    }

    /// Starts an empty WAL for what follows the first `from` bytes of the current one.
    fn open_next_log(&self, from: u64, name: &str) -> io::Result<NextLog> {
        let path = self.root_dir.join(name);
        let _ = fs::remove_file(&path);
        let file = NewFiles(vec![path.clone()]);
        Ok(NextLog { log: WalLog::create(&path, 0)?, file, copied: from, len: 0 })
    }

    /// Replaces the documents that `built` has by it. `gone` are those of them that a write has
    /// replaced or deleted since.
    fn publish_flushed_locked(
        &self,
        cur: &EngineSnapshot,
        mut built: Built,
        tail: Tail,
        gone: &[u64],
    ) -> io::Result<Option<SegmentMeta>> {
        // The next WAL replaces one that may already be on disk, so it must be there first.
        tail.l0.sync_wal()?;
        // Until then a crash brings back this one. It must hold every replacement of a copy that
        // the new manifest hides.
        cur.l0.sync_wal()?;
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
            let file = self.persist_kept_tombstone(next_gen, entry, ts, &mut next)?;
            next.push(entry.name.clone(), file, Arc::clone(seg), ts.persisted());
        }
        let gone = crate::segment::ids_to_find(gone.iter().copied());
        for (name, seg) in &built.segments {
            // The next WAL names these documents, so reopening the index marks them again.
            let mut dead = Vec::new();
            seg.find_sorted(&gone, |_, internal| dead.push(internal));
            let ts = SegmentTombstones::empty();
            let ts = ts.with_added(&dead).unwrap_or(ts);
            next.push(name.clone(), None, Arc::clone(seg), ts);
        }
        self.commit_generation_locked(cur, next, &mut built, Some(tail))?;
        self.advance_shared_companion_stamp((cur.generation, cur.wal_offset));
        let after = self.snap.load();
        self.advance_private_sync(
            (cur.generation, cur.wal_offset),
            (after.generation, after.wal_offset),
        );
        Ok(first)
    }

    /// Puts the next WAL in place of the current one.
    pub(crate) fn replace_wal(
        &self,
        old: &L0Memtable,
        mut tail: Tail,
    ) -> io::Result<(L0Memtable, u64)> {
        let from = &tail.file.0[0];
        tail.l0.replace_log(old, &self.root_dir.join(WAL), |place| fs::rename(from, place))?;
        tail.file.keep();
        sync_dir(&self.root_dir)?;
        Ok((tail.l0, tail.len))
    }

    /// Merges segments `picked` from `start`. The caller holds `merge_lock`.
    fn merge(
        &self,
        start: Arc<EngineSnapshot>,
        picked: &[usize],
        threads: usize,
    ) -> io::Result<()> {
        self.ensure_writable()?;
        // Opened again, so that all that is read is checked again. Searches check a part only once, and a
        // merge would give a new checksum to what the disk has damaged since.
        let open = |&i: &usize| {
            MmapSegment::open(&self.root_dir.join(&start.manifest_segments[i].name)).map(Arc::new)
        };
        let sources = picked.iter().map(open).collect::<io::Result<Vec<_>>>()?;
        sources.iter().try_for_each(|seg| seg.check_ids())?;
        let was: Vec<SegmentTombstones> =
            picked.iter().map(|&i| start.tombstones[i].clone()).collect();
        let source_names: Vec<String> =
            picked.iter().map(|&i| start.manifest_segments[i].name.clone()).collect();
        let dict = self.newest_docstore_dict(&start);
        // A merge can take long, and the snapshot would keep flushed documents in memory.
        drop(start);
        let names = compact_segments_into_waves(
            &sources,
            &was,
            &self.root_dir,
            &self.maintenance.next_seg_id,
            &self.schema,
            threads,
            dict.as_ref().map(|(path, _)| OlderDict { path, is_enough: false }),
            &self.maintenance.closing,
        )?;
        let mut built = Built::open(&self.root_dir, names)?;

        self.crash_point("unlocked", None);
        // The sources can hold the only copy on disk of a document whose replacement is still in an
        // unsynced WAL, so the WAL must be there before they go. The first call leaves the second,
        // under the lock, little to wait for.
        self.sync_wal()?;
        let _w = self.write_lock.lock();
        let cur = self.snap.load_full();
        cur.l0.sync_wal()?;
        let mut places = Vec::with_capacity(picked.len());
        for name in &source_names {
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
                        next.write_tombstones(self, &file, dead)?;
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
        self.commit_generation_locked(&cur, next, &mut built, None)?;
        self.advance_shared_companion_stamp((cur.generation, cur.wal_offset));
        let after = self.snap.load();
        self.advance_private_sync(
            (cur.generation, cur.wal_offset),
            (after.generation, after.wal_offset),
        );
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
        if !picked.is_empty() {
            self.merge(cur, &picked, num_threads)?;
        }
        if let Some(priv_eng) = &self.private {
            let companion_before = self.private_companion_version();
            let _ = priv_eng.load().compact_tiered(num_threads)?;
            if let Some(from) = companion_before {
                self.refresh_private_companion_stamp(from);
            }
        }
        if picked.is_empty() {
            return Ok(flushed);
        }
        Ok(Some(self.snap.load().meta.clone()))
    }

    /// Merges everything written before the call into as few segments as possible. Lists of words that
    /// are damaged are made again from the documents, also when there is only one segment.
    pub fn compact(&self, num_threads: usize) -> io::Result<SegmentMeta> {
        self.ensure_writable()?;
        let _m = self.maintenance.merge_lock.lock();
        self.flush_l0(num_threads)?;
        let cur = self.snap.load_full();
        // Opened again for the reason that `merge` has. If that fails, `merge` says why.
        let wants_merge = |entry: &ManifestSegment| {
            MmapSegment::open(&self.root_dir.join(&entry.name)).map_or(true, |s| s.wants_merge())
        };
        if cur.segments.len() > 1
            || !cur.tombstones.iter().all(SegmentTombstones::is_empty)
            || cur.manifest_segments.iter().any(wants_merge)
        {
            let all: Vec<usize> = (0..cur.segments.len()).collect();
            self.merge(cur, &all, num_threads)?;
        }
        if let Some(priv_eng) = &self.private {
            let companion_before = self.private_companion_version();
            let _ = priv_eng.load().compact(num_threads)?;
            if let Some(from) = companion_before {
                self.refresh_private_companion_stamp(from);
            }
        }
        Ok(self.snap.load().meta.clone())
    }

    /// Starts a flush in the background once enough is in memory.
    pub(crate) fn flush_soon_if_full(&self) {
        if l0_over(&self.snap.load(), 1) {
            self.start(Job::Flush);
        }
    }

    /// Starts a rewrite in the background when a large segment now has at least a fifth of its
    /// documents deleted. Call after publishing new tombstones: the batch that crosses that
    /// line is not in the snapshot `make_room` checked before the batch landed.
    pub(crate) fn merge_soon_if_dirty_large(&self) {
        if has_dirty_large(&self.snap.load()) {
            self.merge_soon();
        }
    }

    /// Whether a flush or a merge runs in the background. One that failed and waits to try again does not.
    pub fn is_working(&self) -> bool {
        [Job::Flush, Job::Merge].into_iter().any(|job| {
            let w = self.worker(job).state.lock();
            w.running && !w.waiting
        })
    }

    /// Starts a flush in the background of all that is in memory. For when no more writes come, so it takes its
    /// time with one thread.
    pub fn flush_soon(&self) {
        self.maintenance.is_quiet.store(true, Ordering::Relaxed);
        self.start(Job::Flush);
    }

    pub(crate) fn merge_soon(&self) {
        self.start(Job::Merge);
    }

    /// Slows writes down to the speed of the disk: does the overdue work here when the background
    /// jobs have fallen far behind or failed. Call before taking the write lock.
    pub(crate) fn make_room(&self) -> io::Result<()> {
        if cfg!(target_family = "wasm") {
            return Ok(());
        }
        #[cfg(test)]
        tests::fail_this_write()?;
        let s = self.snap.load();
        s.check_ids()?;
        let full = l0_over(&s, FULL_FACTOR);
        let many = s.segments.len() >= MAX_DUE_SEGMENTS
            && merge_candidates(&s, 1).len() >= MAX_DUE_SEGMENTS;
        // A large segment past the live-ratio line is rewritten in the background, so deletes
        // reclaim their space without waiting for a flush or an explicit compact. Landing a
        // batch re-checks through `merge_soon_if_dirty_large` after its tombstones publish;
        // this pre-batch check stays as the fallback.
        let reclaim = has_dirty_large(&s);
        drop(s);
        if reclaim && !many {
            self.merge_soon();
        }
        if full {
            self.flush_l0(default_threads())?;
        }
        if many {
            self.compact_tiered(default_threads())?;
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
        // No files and no threads there. The compiler then leaves out what only a segment needs.
        if cfg!(target_family = "wasm") {
            return;
        }
        let mut w = self.worker(job).state.lock();
        if self.maintenance.closing.load(Ordering::Acquire) {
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
        // Without a thread, the next write tries again.
        if let Ok(t) = std::thread::Builder::new().name(name.into()).spawn(move || core.work(job)) {
            w.running = true;
            if let Some(finished) = w.thread.replace(t) {
                let _ = finished.join();
            }
        }
    }

    fn work(&self, job: Job) {
        // Leave half the cores to searches and writes.
        let threads = (default_threads() / 2).max(1);
        let mut pause = RETRY_AFTER;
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
            if matches!(done, Ok(Ok(()))) {
                pause = RETRY_AFTER;
                continue;
            }
            let mut w = self.worker(job).state.lock();
            if !self.maintenance.is_closing() {
                self.worker(job).failures.fetch_add(1, Ordering::Relaxed);
                w.wanted = true;
                w.waiting = true;
                self.worker(job).wake.wait_for(&mut w, pause);
                w.waiting = false;
                pause = (pause * 2).min(MAX_RETRY_AFTER);
            }
        }
    }

    fn run(&self, job: Job, threads: usize) -> io::Result<()> {
        let started = Instant::now();
        let finished = || {
            let w = self.worker(job);
            w.runs.fetch_add(1, Ordering::Relaxed);
            w.nanos.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        };
        match job {
            Job::Flush => {
                let is_quiet = &self.maintenance.is_quiet;
                let is_full = l0_over(&self.snap.load(), 1);
                if is_full || is_quiet.load(Ordering::Relaxed) {
                    let (worked, _) = self.flush(if is_full { threads } else { 1 })?;
                    // Not before, as one that failed is tried again.
                    is_quiet.store(false, Ordering::Relaxed);
                    if worked {
                        finished();
                    }
                    self.start(Job::Merge);
                }
            }
            Job::Merge => {
                let _m = self.maintenance.merge_lock.lock();
                let cur = self.snap.load_full();
                let picked = merge_candidates(&cur, 1);
                if !picked.is_empty() {
                    self.merge(cur, &picked, threads)?;
                    finished();
                }
            }
        }
        Ok(())
    }

    pub fn background_jobs(&self) -> [JobStats; 2] {
        [("flush", Job::Flush), ("merge", Job::Merge)].map(|(name, job)| {
            let w = self.worker(job);
            JobStats {
                name,
                runs: w.runs.load(Ordering::Relaxed),
                failures: w.failures.load(Ordering::Relaxed),
                time: Duration::from_nanos(w.nanos.load(Ordering::Relaxed)),
            }
        })
    }

    /// Refuses writes from now on, and returns once nothing writes to the index's directory any
    /// more. Searches keep working. Call it before deleting the directory.
    pub fn close(&self) {
        if let Some(priv_eng) = &self.private {
            priv_eng.load().close();
        }
        self.stop_maintenance();
        // Whoever held one of these has finished. Whoever takes one later is refused.
        drop(self.maintenance.merge_lock.lock());
        drop(self.maintenance.flush_lock.lock());
        drop(self.write_lock.lock());
        // A save takes none of them, and can put a new file in the place of the log.
        self.snap.load().l0.close_log();
    }

    /// Stops the background jobs and waits for them. Work in progress is abandoned; the WAL still
    /// has the documents.
    pub(crate) fn stop_maintenance(&self) {
        if let Some(priv_eng) = &self.private {
            priv_eng.load().stop_maintenance();
        }
        self.maintenance.closing.store(true, Ordering::Release);
        for job in [Job::Flush, Job::Merge] {
            let thread = self.worker(job).state.lock().thread.take();
            self.worker(job).wake.notify_all();
            if let Some(t) = thread {
                let _ = t.join();
            }
        }
    }

    /// Waits until no background job is running. One that failed and waits to try again is not.
    #[doc(hidden)]
    pub fn wait_for_maintenance(&self) {
        while self.is_working() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Deletes segments and temporary files that a crash left behind. The caller holds the
    /// index's writer lock.
    pub(crate) fn remove_leftovers(&self) {
        let cur = self.snap.load();
        remove_unused(&self.root_dir, |name| is_named(&cur.manifest_segments, name));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::shm::ShmWriter;
    use crate::{IndexSchema, TalonEngine};
    use std::fs::File;
    use std::io::Write;
    #[cfg(unix)]
    use std::io::{Seek, SeekFrom};
    use std::path::Path;

    thread_local! {
        /// Directory syncs and `sync_wal` calls on this thread until one fails, or `None`.
        static SYNCS_LEFT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    }

    thread_local! {
        /// Runs once, just before this thread's next live reader reads the WAL.
        static BEFORE_READING_WAL: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
    }

    pub(crate) fn before_reading_wal() {
        if let Some(f) = BEFORE_READING_WAL.take() {
            f();
        }
    }

    pub(crate) fn fail_this_sync() -> bool {
        let left = SYNCS_LEFT.get();
        SYNCS_LEFT.set(left.and_then(|n| n.checked_sub(1)));
        left == Some(0)
    }

    /// Fails this thread's `after`-th next sync (0 = the next one).
    pub(crate) fn fail_sync_after(after: u32) {
        SYNCS_LEFT.set(Some(after));
    }

    pub(crate) fn clear_sync_failures() {
        SYNCS_LEFT.set(None);
    }

    thread_local! {
        /// Writes on this thread until one fails, or `None`. Making room before one counts too.
        static WRITES_LEFT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    }

    /// A full disk.
    pub(crate) fn fail_this_write() -> io::Result<()> {
        let left = WRITES_LEFT.get();
        WRITES_LEFT.set(left.and_then(|n| n.checked_sub(1)));
        if left == Some(0) {
            return Err(io::Error::from_raw_os_error(28));
        }
        Ok(())
    }

    /// Fails this thread's `after`-th next write (0 = the next one).
    pub(crate) fn fail_write_after(after: u32) {
        WRITES_LEFT.set(Some(after));
    }

    pub(crate) fn clear_write_failures() {
        WRITES_LEFT.set(None);
    }

    thread_local! {
        /// How many of this thread's next syncs of a log fail.
        static FSYNCS_FAIL: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        /// The logs that a sync failed for, by the number of the file, and how many bytes of each were on
        /// disk before. As Linux does, a later sync of such a file succeeds, and what was lost stays lost.
        /// They stay open, so that no other file gets the number of one.
        static LOST: std::cell::RefCell<Vec<(u64, u64, File)>> =
            const { std::cell::RefCell::new(Vec::new()) };
        /// The bytes of each log that a sync has put on disk.
        static ON_DISK: std::cell::RefCell<Vec<(u64, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// A disk that fails to write what a log has in memory.
    #[cfg(unix)]
    pub(crate) fn fail_this_fsync(file: &File) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let (id, len) = file.metadata().map(|m| (m.ino(), m.len()))?;
        if FSYNCS_FAIL.get() > 0 {
            FSYNCS_FAIL.set(FSYNCS_FAIL.get() - 1);
            let of_file =
                |all: &Vec<(u64, u64)>| all.iter().rfind(|(i, _)| *i == id).map_or(0, |f| f.1);
            let kept = file.try_clone()?;
            LOST.with_borrow_mut(|lost| lost.push((id, ON_DISK.with_borrow(of_file), kept)));
            return Err(io::Error::from_raw_os_error(5));
        }
        ON_DISK.with_borrow_mut(|all| all.push((id, len)));
        Ok(())
    }

    #[cfg(not(unix))]
    pub(crate) fn fail_this_fsync(_: &File) -> io::Result<()> {
        Ok(())
    }

    /// What a power loss leaves of an index, of whose log a sync has failed: a copy of its directory.
    #[cfg(unix)]
    fn after_power_loss(dir: &Path) -> Dir {
        use std::os::unix::fs::MetadataExt;
        let to = Dir(dir.with_extension("after"));
        let _ = fs::remove_dir_all(&to.0);
        copy_dir(dir, &to.0);
        let id = fs::metadata(dir.join(WAL)).unwrap().ino();
        let lost = LOST.with_borrow(|l| l.iter().find(|f| f.0 == id).map(|f| f.1));
        if let Some(on_disk) = lost {
            let log = File::options().write(true).open(to.0.join(WAL)).unwrap();
            log.set_len(on_disk).unwrap();
        }
        // The rest of what was never synced is lost too, but the name that says so.
        let _ = fs::remove_file(to.0.join("state.shm"));
        to
    }

    #[cfg(unix)]
    fn copy_dir(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for f in fs::read_dir(from).unwrap().map(|f| f.unwrap()) {
            if f.file_type().unwrap().is_dir() {
                copy_dir(&f.path(), &to.join(f.file_name()));
            } else {
                fs::copy(f.path(), to.join(f.file_name())).unwrap();
            }
        }
    }

    #[test]
    fn fills_at_the_same_time_share_their_threads() {
        let all_run = std::sync::Barrier::new(8);
        let names = Mutex::new(std::collections::HashSet::new());
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let mut threads = FillThreads::default();
                    threads.run(|| ());
                    // Each still has the threads when the last one gets them.
                    all_run.wait();
                    threads.run(|| {
                        rayon::broadcast(|_| names.lock().insert(std::thread::current().id()))
                    });
                    all_run.wait();
                });
            }
        });
        assert_eq!(names.lock().len(), default_threads());
    }

    /// After a failed sync, Linux forgets what it could not write, and says that the next one worked.
    #[cfg(unix)]
    #[test]
    fn a_sync_that_works_after_a_failed_one_has_put_everything_on_disk() {
        // How many syncs fail in a row, and whether the index is opened again before the one that works.
        for (failures, reopened) in [(1, false), (2, false), (3, false), (2, true), (4, true)] {
            let (mut eng, dir) = setup(&format!("fsync_{failures}_{reopened}"));
            eng.upsert_live(doc(2, 1)).unwrap();
            eng.sync_wal().unwrap();
            let files = || fs::read_dir(&dir.0).unwrap().map(|f| f.unwrap().path());
            let before: Vec<_> = files().collect();
            eng.upsert_live(doc(3, 1)).unwrap();
            eng.delete_live(2).unwrap();
            FSYNCS_FAIL.set(failures);
            let mut errors = 0;
            while FSYNCS_FAIL.get() > 0 {
                errors += u32::from(eng.sync_wal().is_err());
            }
            assert!(errors >= failures / 2, "{failures}: {errors}");
            eng.upsert_live(doc(4, 1)).unwrap();
            if reopened {
                drop(eng);
                // A full disk takes no new file, so none can tell of the failure.
                files().filter(|f| !before.contains(f)).for_each(|f| fs::remove_file(f).unwrap());
                eng = TalonEngine::open(&dir.0).unwrap();
            }
            eng.sync_wal().unwrap();
            let after = after_power_loss(&dir.0);
            let left = TalonEngine::open(&after.0).unwrap();
            let years = [1, 2, 3, 4].map(|id| year(&left, id));
            assert_eq!(years, [Some(1), None, Some(1), Some(1)], "{failures} {reopened}");
        }
    }

    /// While the disk fails, writes and searches go on and every save says that it did not work.
    #[cfg(unix)]
    #[test]
    fn a_disk_that_keeps_failing_is_told_until_it_works() {
        let (eng, dir) = setup("fsync_told");
        let live = TalonEngine::open_read_only_live(&dir.0).unwrap();
        for round in 0..3 {
            eng.upsert_live(doc(10 + round, 1)).unwrap();
            // The first sync of the log, and that of the new file.
            FSYNCS_FAIL.set(if round == 0 { 2 } else { 1 });
            let e = eng.sync_wal().unwrap_err().to_string();
            assert!(e.contains("could not save the log") && e.contains("tries again"), "{e}");
            assert!(!dir.0.join(LOG_AGAIN).exists());
            assert_eq!((year(&eng, 10 + round), year(&live, 10 + round)), (Some(1), Some(1)));
        }
        // A flush needs the log on disk too. It works again with the disk, and so do readers.
        FSYNCS_FAIL.set(0);
        eng.flush_l0(1).unwrap();
        eng.upsert_live(doc(20, 1)).unwrap();
        eng.sync_wal().unwrap();
        let after = TalonEngine::open(&after_power_loss(&dir.0).0).unwrap();
        for id in [10, 11, 12, 20] {
            assert_eq!([&eng, &live, &after].map(|e| year(e, id)), [Some(1); 3], "{id}");
        }
    }

    /// Some systems drop what could not be written also from what a program reads.
    #[cfg(unix)]
    #[test]
    fn a_log_that_has_lost_a_part_takes_no_writes_until_the_index_is_opened() {
        let (eng, dir) = setup("fsync_lost");
        eng.upsert_live(doc(2, 1)).unwrap();
        eng.sync_wal().unwrap();
        let on_disk = eng.snap.load().l0.synced_bytes();
        eng.upsert_live(doc(3, 1)).unwrap();
        FSYNCS_FAIL.set(2);
        assert!(eng.sync_wal().is_err());
        let mut log = File::options().write(true).open(dir.0.join(WAL)).unwrap();
        log.seek(SeekFrom::Start(on_disk)).unwrap();
        log.write_all(&[0; 30]).unwrap();
        for _ in 0..2 {
            assert!(eng.sync_wal().unwrap_err().to_string().contains("reopen the index"));
            assert!(eng
                .upsert_live(doc(4, 1))
                .unwrap_err()
                .to_string()
                .contains("reopen the index"));
        }
        drop(eng);
        let eng = TalonEngine::open(&dir.0).unwrap();
        assert_eq!([2, 3].map(|id| year(&eng, id)), [Some(1), None]);
        eng.upsert_live(doc(3, 2)).unwrap();
        eng.sync_wal().unwrap();
        let after = TalonEngine::open(&after_power_loss(&dir.0).0).unwrap();
        assert_eq!([2, 3].map(|id| year(&after, id)), [Some(1), Some(2)]);
    }

    /// The flush has to carry over what was written to the new file too.
    #[cfg(unix)]
    #[test]
    fn a_flush_goes_on_when_the_log_is_written_again_meanwhile() {
        for step in ["unlocked", "carrying over"] {
            let (eng, dir) = setup(&format!("fsync_flush_{}", step.len()));
            eng.upsert_live(doc(2, 1)).unwrap();
            let once = AtomicBool::new(false);
            let hook: Hook = Arc::new(move |eng, at, _| {
                if at == "unlocked" {
                    // More than is left for the end, so that the flush carries it over before.
                    let body = "filler ".repeat(TAIL_UNDER_LOCK as usize / 7 + 1);
                    eng.upsert_live(DocInput { body, ..doc(3, 1) }).unwrap();
                }
                if at == step && !once.swap(true, Ordering::Relaxed) {
                    eng.upsert_live(doc(4, 1)).unwrap();
                    FSYNCS_FAIL.set(1);
                    eng.sync_wal().unwrap();
                    assert_eq!(FSYNCS_FAIL.get(), 0);
                    eng.upsert_live(doc(5, 1)).unwrap();
                }
            });
            *eng.crash_test.lock() = Some(hook);
            eng.flush_l0(1).unwrap();
            *eng.crash_test.lock() = None;
            assert_eq!([1, 2, 3, 4, 5].map(|id| year(&eng, id)), [Some(1); 5], "{step}");
            drop(eng);
            let eng = TalonEngine::open(&dir.0).unwrap();
            assert_eq!([1, 2, 3, 4, 5].map(|id| year(&eng, id)), [Some(1); 5], "{step}");
        }
    }

    /// A sync that is waiting while a flush replaces the log must not put the old one back.
    #[cfg(unix)]
    #[test]
    fn a_failed_log_that_was_replaced_stays_replaced() {
        let (eng, dir) = setup("fsync_replaced");
        eng.upsert_live(doc(2, 1)).unwrap();
        let old = eng.snap.load_full();
        eng.flush_l0(1).unwrap();
        eng.upsert_live(doc(3, 1)).unwrap();
        eng.sync_wal().unwrap();
        let log = fs::read(dir.0.join(WAL)).unwrap();
        old.l0.forget_syncs();
        FSYNCS_FAIL.set(1);
        old.l0.sync_wal().unwrap();
        assert_eq!(FSYNCS_FAIL.replace(0), 0);
        assert_eq!(fs::read(dir.0.join(WAL)).unwrap(), log);
    }

    /// There may be another index at the same path by then.
    #[test]
    fn a_save_that_ends_after_the_index_was_closed_puts_no_log_in_its_place() {
        let (eng, dir) = setup("fsync_closed");
        eng.upsert_live(doc(2, 1)).unwrap();
        drop(eng);
        let eng = TalonEngine::open(&dir.0).unwrap();
        // As a save that has begun has it. The first one after an index is opened writes a new file.
        let begun = eng.snap.load_full();
        eng.close();
        drop(eng);
        fs::remove_dir_all(&dir.0).unwrap();
        let next = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
        next.upsert_live(doc(7, 1)).unwrap();
        let log = fs::read(dir.0.join(WAL)).unwrap();
        let e = begun.l0.sync_wal().unwrap_err();
        assert!(e.to_string().contains("closed"), "{e}");
        assert_eq!(fs::read(dir.0.join(WAL)).unwrap(), log);
        assert!(!dir.0.join(LOG_AGAIN).exists());
    }

    use crate::test_dir::TempDir as Dir;

    fn doc(id: u64, year: u32) -> DocInput {
        DocInput { id, year, title: "q".into(), ..DocInput::default() }
    }

    /// An index whose document 1 is in a segment.
    fn setup(name: &str) -> (TalonEngine, Dir) {
        let dir = Dir::of("unit", name, false);
        let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
        eng.ingest_segment_from_docs(&[doc(1, 1)], 1).unwrap();
        (eng, dir)
    }

    fn year(eng: &TalonEngine, id: u64) -> Option<u32> {
        eng.get_doc(id).unwrap().map(|d| d.year)
    }

    /// A large segment with a fifth of its documents deleted is rewritten on its own, without
    /// waiting for other segments to merge with; below that line it is left as it is.
    #[test]
    fn a_delete_heavy_large_segment_is_rewritten_on_its_own() {
        let dir = Dir::of("unit", "live_ratio", false);
        let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
        let docs: Vec<DocInput> = (1..=210_000).map(|id| doc(id, 2024)).collect();
        eng.ingest_segment_from_docs(&docs, 2).unwrap();
        assert_eq!(eng.segment_count(), 1);

        // A quarter deleted: past the live-ratio line.
        let dead: Vec<u64> = (1..=210_000u64).filter(|id| id % 4 == 0).collect();
        eng.delete_batch_live(&dead).unwrap();
        let generation = eng.snap.load().generation;
        eng.wait_for_maintenance();
        assert!(eng.snap.load().generation > generation, "the segment was rewritten");
        assert_eq!(eng.segment_count(), 1);
        assert_eq!(eng.meta().doc_count, 157_500);
        // The segment on disk itself holds only the live documents now: the deleted quarter
        // is physically gone, not just hidden behind tombstones.
        let seg_meta = fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.is_dir() && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("seg_"))
            })
            .unwrap()
            .join("meta.json");
        let meta: SegmentMeta = serde_json::from_slice(&fs::read(seg_meta).unwrap()).unwrap();
        assert_eq!(meta.doc_count, 157_500);
        eng.close();
    }

    #[test]
    fn a_large_segment_below_the_live_ratio_line_is_left_alone() {
        let dir = Dir::of("unit", "live_ratio_below", false);
        let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
        let docs: Vec<DocInput> = (1..=210_000).map(|id| doc(id, 2024)).collect();
        eng.ingest_segment_from_docs(&docs, 2).unwrap();
        // A tenth deleted: below the line, so no rewrite on its own.
        let dead: Vec<u64> = (1..=210_000u64).filter(|id| id % 10 == 0).collect();
        eng.delete_batch_live(&dead).unwrap();
        let generation = eng.snap.load().generation;
        eng.make_room().unwrap();
        eng.wait_for_maintenance();
        assert_eq!(eng.snap.load().generation, generation, "nothing was rewritten");
        assert_eq!(eng.meta().doc_count, 189_000);
        eng.close();
    }

    /// Its files hold texts of the old documents, and a reader would take the new index for its own.
    #[test]
    fn a_new_index_has_nothing_of_a_deleted_one_whose_files_are_left() {
        let (old, dir) = setup("remains");
        let docs: Vec<DocInput> = (1..500)
            .map(|id| DocInput { body: format!("secret number {id}"), ..doc(id, 1) })
            .collect();
        old.ingest_segment_from_docs(&docs, 1).unwrap();
        let reader = TalonEngine::open_read_only_live(&dir.0).unwrap();
        old.close();
        drop(old);
        let dict = dir.0.join("seg_1/docstore.dict");
        fs::create_dir_all(dir.0.join("seg_1")).unwrap();
        let learned =
            fs::read_dir(&dir.0).unwrap().flatten().map(|f| f.path().join("docstore.dict"));
        fs::copy(learned.into_iter().find(|f| f.exists()).unwrap(), &dict).unwrap();
        // A deletion that was stopped right after its first step.
        fs::remove_file(dir.0.join("manifest.json")).unwrap();

        let new = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
        assert!(!dict.exists());
        assert_eq!(segment_dirs(&dir.0), 1);
        new.upsert_live(doc(1, 7)).unwrap();
        assert_ne!(year(&reader, 1), Some(7));
        assert_eq!(year(&new, 1), Some(7));
    }

    /// Before anything is written, as a frozen copy shares the files of all segments.
    #[test]
    fn a_new_index_writes_to_no_file_of_a_deleted_one() {
        let (old, dir) = setup("shared");
        for id in 2..5 {
            old.ingest_segment_from_docs(&[doc(id, 1)], 1).unwrap();
        }
        old.close();
        drop(old);
        fs::remove_file(dir.0.join("manifest.json")).unwrap();
        assert!(segment_dirs(&dir.0) > 1);
        drop(TalonEngine::claim_new(&dir.0).unwrap());
        assert_eq!(segment_dirs(&dir.0), 0);

        // What cannot be deleted stops it: a file of someone else, and the state that readers look at.
        fs::create_dir(dir.0.join("seg_7")).unwrap();
        fs::write(dir.0.join("seg_7/notes.txt"), "mine").unwrap();
        let create = || TalonEngine::create_empty(&dir.0, IndexSchema::default());
        assert!(create().unwrap_err().to_string().contains("seg_7"));
        assert_eq!(fs::read(dir.0.join("seg_7/notes.txt")).unwrap(), b"mine");
        fs::remove_dir_all(dir.0.join("seg_7")).unwrap();
        fs::create_dir(dir.0.join("state.shm")).unwrap();
        assert!(create().unwrap_err().to_string().contains("state.shm"));
        assert!(!dir.0.join("manifest.json").exists());
        fs::remove_dir(dir.0.join("state.shm")).unwrap();
        create().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn deleting_a_link_to_an_index_leaves_the_index() {
        let (eng, dir) = setup("linked");
        drop(eng);
        let link = dir.0.with_extension("link");
        let _ = fs::remove_file(&link);
        for end in ["", "/", "/.", "//"] {
            std::os::unix::fs::symlink(&dir.0, &link).unwrap();
            crate::delete_index(Path::new(&format!("{}{end}", link.display()))).unwrap();
            assert!(fs::symlink_metadata(&link).is_err(), "{end}");
            let eng = TalonEngine::open(&dir.0).unwrap();
            assert_eq!(year(&eng, 1), Some(1), "{end}");
        }
        crate::delete_index(&dir.0).unwrap();
        assert!(!dir.0.exists());
    }

    fn segment_dirs(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter(|f| f.as_ref().unwrap().file_name().to_string_lossy().starts_with("seg_"))
            .count()
    }

    /// Flushes, with document 1 replaced meanwhile, and fails between the manifest and the WAL.
    fn fail_after_manifest(eng: &TalonEngine) {
        eng.upsert_live(doc(2, 1)).unwrap();
        eng.sync_wal().unwrap();
        let start = eng.snap.load_full();
        let older = eng.split_l0().unwrap();
        let built = eng.build_flushed(&start, &older.table.live_docs(), 1).unwrap();
        let mut next = eng.open_next_log(older.wal_end, NEXT_WAL[0]).unwrap();
        eng.upsert_live(doc(1, 2)).unwrap();
        let cur = eng.snap.load_full();
        next.extend(&cur.l0, cur.wal_offset).unwrap();
        next.file.0[0] = eng.root_dir.join("missing");
        let tail = next.with(|log| cur.l0.without_older(log));
        assert!(eng.publish_flushed_locked(&cur, built, tail, &older.gone()).is_err());
    }

    /// A merge drops the old copy of a replaced document, so the new one must be on disk by then.
    #[test]
    fn a_merge_puts_newer_copies_on_disk_before_it_drops_older_ones() {
        let (eng, _dir) = setup("merge_sync");
        eng.ingest_segment_from_docs(&[doc(2, 1)], 1).unwrap();
        for replaced_before in [true, false] {
            let start = eng.snap.load_full();
            eng.upsert_live(doc(1, 2)).unwrap();
            assert!(!eng.snap.load().l0.is_synced());
            let start = if replaced_before { eng.snap.load_full() } else { start };
            let all: Vec<usize> = (0..start.segments.len()).collect();
            eng.merge(start, &all, 1).unwrap();
            assert!(eng.snap.load().l0.is_synced());
        }
    }

    #[test]
    fn a_flush_puts_newer_copies_on_disk_before_it_hides_older_ones() {
        let (eng, dir) = setup("flush_sync");
        fail_after_manifest(&eng);
        assert!(eng.snap.load().l0.is_synced());
        drop(eng);
        let eng = TalonEngine::open(&dir.0).unwrap();
        assert_eq!((year(&eng, 1), year(&eng, 2)), (Some(2), Some(1)));
    }

    /// Two manifests of one generation would let a reader pair the first with the second's WAL.
    #[test]
    fn a_half_published_flush_stops_writes_until_the_index_is_reopened() {
        let (eng, dir) = setup("half");
        let live = TalonEngine::open_read_only_live(&dir.0).unwrap();
        fail_after_manifest(&eng);
        let manifest = fs::read(dir.0.join("manifest.json")).unwrap();
        assert!(eng.upsert_live(doc(3, 1)).unwrap_err().to_string().contains("reopen"));
        assert!(eng.flush_l0(1).is_err());
        assert!(eng.compact(1).is_err());
        assert_eq!(fs::read(dir.0.join("manifest.json")).unwrap(), manifest);
        assert_eq!(year(&eng, 1), Some(2));
        assert_eq!(year(&live, 1), Some(2));
        drop(eng);
        let eng = TalonEngine::open(&dir.0).unwrap();
        eng.upsert_live(doc(1, 3)).unwrap();
        assert_eq!((year(&eng, 1), year(&live, 1)), (Some(3), Some(3)));
    }

    #[test]
    fn a_failed_directory_sync_stops_writes_and_keeps_every_document() {
        for flush in [true, false] {
            for nth in 0..6 {
                let (eng, dir) = setup("dir_sync");
                eng.ingest_segment_from_docs(&[doc(2, 1)], 1).unwrap();
                eng.upsert_live(doc(1, 2)).unwrap();
                eng.sync_wal().unwrap();
                let before = fs::read(dir.0.join("manifest.json")).unwrap();
                SYNCS_LEFT.set(Some(nth));
                let res = if flush { eng.flush_l0(1).map(drop) } else { eng.compact(1).map(drop) };
                let failed = SYNCS_LEFT.take().is_none();
                assert_eq!(res.is_err(), failed, "flush {flush}, sync {nth}");
                let published = fs::read(dir.0.join("manifest.json")).unwrap() != before;
                if failed && published {
                    // A compaction can also fail in its merge, after a complete flush.
                    assert!(!flush || eng.upsert_live(doc(3, 1)).is_err());
                }
                drop(eng);
                let eng = TalonEngine::open(&dir.0).unwrap();
                assert_eq!((year(&eng, 1), year(&eng, 2)), (Some(2), Some(1)), "sync {nth}");
                eng.upsert_live(doc(1, 3)).unwrap();
                assert_eq!(year(&eng, 1), Some(3));
            }
        }
    }

    #[test]
    fn a_sync_whose_last_disk_wait_failed_can_be_committed_again() {
        let (eng, _dir) = setup("commit_again");
        eng.upsert_live(doc(2, 1)).unwrap();
        let token = eng.sync_begin(crate::FilterSpec::default()).unwrap();
        eng.sync_put(&token, vec![doc(1, 2)]).unwrap();
        SYNCS_LEFT.set(Some(0));
        assert!(eng.sync_commit(&token, false).is_err());
        // Someone else's document must survive the second commit.
        eng.upsert_live(doc(3, 1)).unwrap();
        assert!(eng.sync_put(&token, vec![doc(4, 1)]).is_err());
        let report = eng.sync_commit(&token, false).unwrap();
        assert_eq!((report.written, report.deleted), (1, 1));
        assert_eq!((year(&eng, 1), year(&eng, 2), year(&eng, 3)), (Some(2), None, Some(1)));
        assert!(eng.sync_commit(&token, false).is_err());

        // Giving up instead ends the session, and leaves what was applied.
        let token = eng.sync_begin(crate::FilterSpec::default()).unwrap();
        eng.sync_put(&token, vec![doc(1, 5)]).unwrap();
        SYNCS_LEFT.set(Some(0));
        assert!(eng.sync_commit(&token, false).is_err());
        eng.sync_abort(&token).unwrap();
        assert!(eng.sync.lock().is_none());
        assert_eq!((year(&eng, 1), year(&eng, 3)), (Some(5), None));
    }

    /// The flush starts with the averages of long documents that the merge then removes.
    #[test]
    fn a_merge_during_a_flush_leaves_the_right_averages() {
        let (eng, dir) = setup("flush_merge");
        let sized = |id, words: usize| DocInput {
            id,
            body: "leave ".to_owned() + &"filler ".repeat(words),
            ..DocInput::default()
        };
        eng.ingest_segment_from_docs(&(10..60).map(|i| sized(i, 900)).collect::<Vec<_>>(), 1)
            .unwrap();
        eng.ingest_segment_from_docs(&(60..90).map(|i| sized(i, 9)).collect::<Vec<_>>(), 1)
            .unwrap();
        eng.delete_batch_live(&(10..60).chain([1]).collect::<Vec<_>>()).unwrap();
        let hook: Hook = {
            let once = AtomicBool::new(false);
            Arc::new(move |eng, at, _| {
                if at == "unlocked" && !once.swap(true, Ordering::Relaxed) {
                    let start = eng.snap.load_full();
                    let all: Vec<usize> = (0..start.segments.len()).collect();
                    eng.merge(start, &all, 1).unwrap();
                }
            })
        };
        *eng.crash_test.lock() = Some(hook);
        eng.flush_l0(1).unwrap();
        *eng.crash_test.lock() = None;
        eng.upsert_live(sized(99, 9)).unwrap();
        let same = |e: &TalonEngine| {
            let hits = e.search_parsed("leave", 100).unwrap().hits;
            assert_eq!(hits.len(), 31);
            assert!(hits.iter().all(|h| (h.score - hits[0].score).abs() < 1e-3), "{hits:?}");
        };
        same(&eng);
        same(&TalonEngine::open_read_only_live(&dir.0).unwrap());
        drop(eng);
        same(&TalonEngine::open(&dir.0).unwrap());
    }

    /// Each fails before the batch is written or while it is.
    #[test]
    fn a_batch_that_could_not_be_written_holds_up_the_commit_until_it_is_sent_again() {
        for writes in [0, 1] {
            let (eng, _dir) = setup("failed_batch");
            eng.upsert(vec![doc(2, 1), doc(3, 1)]).unwrap();
            let put = |token: &str, docs: Vec<DocInput>, is_written: bool| {
                WRITES_LEFT.set((!is_written).then_some(writes));
                let res = eng.sync_put(token, docs);
                WRITES_LEFT.set(None);
                assert_eq!(res.is_ok(), is_written, "{res:?}");
            };
            let refused = |token: &str| {
                for allow_empty in [false, true] {
                    let error = eng.sync_commit(token, allow_empty).unwrap_err().to_string();
                    assert!(error.contains("could not be written"), "{error}");
                    let years = [1, 2, 3].map(|id| year(&eng, id).is_some());
                    assert_eq!(years, [true; 3], "after {writes} writes");
                }
            };
            // The only batch, and none of its documents is stored.
            let token = eng.sync_begin(crate::FilterSpec::default()).unwrap();
            put(&token, vec![doc(10, 1)], false);
            refused(&token);

            // One of several, with a document that is stored.
            let token = eng.sync_begin(crate::FilterSpec::default()).unwrap();
            put(&token, vec![doc(1, 2)], true);
            put(&token, vec![doc(2, 2), doc(11, 2)], false);
            refused(&token);
            put(&token, vec![doc(11, 2)], true);
            refused(&token);
            put(&token, vec![doc(2, 2), doc(11, 2)], true);
            let report = eng.sync_commit(&token, false).unwrap();
            assert_eq!((report.written, report.unchanged, report.deleted), (3, 1, 1));
            assert_eq!([1, 2, 3, 11].map(|id| year(&eng, id)), [Some(2), Some(2), None, Some(2)]);

            // What someone else has written or deleted since needs no second try.
            let token = eng.sync_begin(crate::FilterSpec::default()).unwrap();
            put(&token, vec![doc(1, 2)], true);
            put(&token, vec![doc(2, 3), doc(11, 3)], false);
            eng.upsert_live(doc(2, 4)).unwrap();
            eng.delete_live(11).unwrap();
            assert_eq!(eng.sync_commit(&token, false).unwrap().deleted, 0);
            assert_eq!([1, 2, 11].map(|id| year(&eng, id)), [Some(2), Some(4), None]);
        }
    }

    /// The commit can arrive first, from a client that did not wait for its batch.
    #[test]
    fn a_commit_during_a_batch_deletes_nothing() {
        let (eng, _dir) = setup("commit_during_batch");
        let token = eng.sync_begin(crate::FilterSpec::default()).unwrap();
        eng.sync_put(&token, vec![doc(5, 1)]).unwrap();
        let lock = eng.write_lock.lock();
        std::thread::scope(|sc| {
            let batch = sc.spawn(|| eng.sync_put(&token, vec![doc(1, 2)]));
            // It waits for the lock. As one that comes later is served first, the commit is too.
            std::thread::sleep(Duration::from_millis(100));
            let commit = eng.sync_apply_locked(&token, false);
            assert!(commit.unwrap_err().to_string().contains("still on its way"));
            drop(lock);
            batch.join().unwrap().unwrap();
        });
        assert_eq!(eng.sync_commit(&token, false).unwrap().deleted, 0);
        assert_eq!(year(&eng, 1), Some(2));
    }

    /// A client sends a batch that is refused, and a corrected one before it has the answer.
    #[test]
    fn a_refused_batch_does_not_clear_what_another_one_could_not_write() {
        let (eng, _dir) = setup("overlapping");
        eng.upsert(vec![doc(2, 1), doc(3, 1)]).unwrap();
        let scope = crate::FilterSpec { tenant_ids: Some(vec![0]), ..crate::FilterSpec::default() };
        let token = eng.sync_begin(scope).unwrap();
        eng.sync_put(&token, vec![doc(1, 2)]).unwrap();
        let other_scope = DocInput { tenant_id: 9, ..doc(4, 2) };
        let waits = || std::thread::sleep(Duration::from_millis(100));
        for is_refused_first in [true, false] {
            let lock = eng.write_lock.lock();
            let refused = || {
                let e = eng.sync_put(&token, vec![doc(2, 2), other_scope.clone()]).unwrap_err();
                assert!(e.to_string().contains("outside"), "{e}");
            };
            let failed = || {
                WRITES_LEFT.set(Some(1));
                assert!(eng.sync_put(&token, vec![doc(2, 2)]).is_err());
            };
            let order: [&(dyn Fn() + Sync); 2] =
                if is_refused_first { [&refused, &failed] } else { [&failed, &refused] };
            std::thread::scope(|sc| {
                for batch in order {
                    sc.spawn(batch);
                    waits();
                }
                drop(lock);
            });
            let error = eng.sync_commit(&token, false).unwrap_err().to_string();
            assert!(error.starts_with("1 documents"), "{error}");
        }
        eng.sync_put(&token, vec![doc(2, 2)]).unwrap();
        assert_eq!(eng.sync_commit(&token, false).unwrap().deleted, 1);
        assert_eq!([1, 2, 3].map(|id| year(&eng, id)), [Some(2), Some(2), None]);
    }

    #[test]
    fn a_held_sync_that_got_too_large_and_could_not_write_is_over() {
        let (eng, _dir) = setup("held_large");
        let large = |id| DocInput { body: "long ".repeat(60_000), ..doc(id, 1) };
        let token = eng.sync_begin_held(crate::FilterSpec::default()).unwrap();
        for id in 10..13 {
            eng.sync_put(&token, vec![large(id)]).unwrap();
        }
        // After the room for it is made.
        WRITES_LEFT.set(Some(1));
        assert!(eng.sync_put(&token, vec![large(13)]).is_err());
        WRITES_LEFT.set(None);
        // Also after the last batch is sent again: the ones before it are gone too.
        let _ = eng.sync_put(&token, vec![large(13)]);
        assert!(eng.sync_commit(&token, true).is_err());
        assert_eq!((year(&eng, 1), year(&eng, 10)), (Some(1), None));
    }

    #[test]
    fn a_commit_that_failed_halfway_goes_on_and_reports_all_of_it() {
        let (eng, _dir) = setup("half_commit");
        eng.upsert((10..2_510).map(|id| doc(id, 1)).collect()).unwrap();
        for held in [false, true] {
            let all = crate::FilterSpec::default();
            let begun = if held { eng.sync_begin_held(all) } else { eng.sync_begin(all) };
            let token = begun.unwrap();
            let year_now = if held { 3 } else { 2 };
            eng.sync_put(&token, vec![doc(1, year_now)]).unwrap();
            // Room, the held document, and one part of what has to go.
            WRITES_LEFT.set(Some(if held { 3 } else { 2 }));
            assert!(eng.sync_commit(&token, false).is_err());
            WRITES_LEFT.set(None);
            assert_eq!(eng.sizes().documents, 1_501);
            eng.upsert_live(doc(9_999, 1)).unwrap();
            let report = eng.sync_commit(&token, false).unwrap();
            assert_eq!((report.written, report.deleted), (1, 2_500), "held: {held}");
            assert_eq!((year(&eng, 1), year(&eng, 9_999)), (Some(year_now), Some(1)));
            eng.delete_live(9_999).unwrap();
            eng.upsert((10..2_510).map(|id| doc(id, 1)).collect()).unwrap();
        }
    }

    #[test]
    fn a_held_sync_that_lost_its_documents_cannot_be_committed() {
        let (eng, dir) = setup("held_lost");
        let token = eng.sync_begin_held(crate::FilterSpec::default()).unwrap();
        // Enough to become a segment of its own, which cannot be published.
        eng.sync_put(&token, (0..5_000).map(|i| doc(i, 2)).collect()).unwrap();
        let blocker = dir.0.join("manifest.json.tmp");
        fs::create_dir(&blocker).unwrap();
        assert!(eng.sync_commit(&token, false).is_err());
        fs::remove_dir(&blocker).unwrap();
        assert!(eng.sync_commit(&token, false).unwrap_err().to_string().contains("not found"));
        assert_eq!(year(&eng, 1), Some(1));
    }

    #[test]
    fn writes_queued_behind_a_failed_flush_are_refused() {
        let (eng, dir) = setup("queued");
        let lock = eng.write_lock.lock();
        std::thread::scope(|sc| {
            let writes = [
                sc.spawn(|| eng.upsert_live(doc(5, 1)).is_err()),
                sc.spawn(|| eng.delete_live(1).is_err()),
            ];
            std::thread::sleep(Duration::from_millis(50));
            eng.half_published.store(true, Ordering::Release);
            drop(lock);
            assert!(writes.into_iter().all(|w| w.join().unwrap()));
        });
        assert_eq!(fs::metadata(dir.0.join(WAL)).unwrap().len(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_does_not_follow_links() {
        let (eng, dir) = setup("links");
        let (other, other_dir) = setup("links_target");
        let target = eng.snap.load().manifest_segments[0].name.clone();
        drop((eng, other));
        for (name, to) in [("seg_900", &dir.0), ("seg_901", &other_dir.0)] {
            std::os::unix::fs::symlink(to.join(&target), dir.0.join(name)).unwrap();
        }
        for d in [&dir.0, &other_dir.0] {
            assert_eq!(year(&TalonEngine::open(d).unwrap(), 1), Some(1));
        }
        assert_eq!(year(&TalonEngine::open(&other_dir.0).unwrap(), 1), Some(1));
    }

    #[test]
    fn repeated_documents_do_not_make_a_segment_large() {
        let (eng, dir) = setup("repeated");
        let docs: Vec<DocInput> = (0..1_000).map(|year| doc(7, year)).collect();
        eng.ingest_segment_from_docs(&docs, 1).unwrap();
        let line = |n| format!("{{\"id\":7,\"title\":\"q\",\"body\":\"{n}\"}}");
        let lines = (0..1_000).map(line).collect::<Vec<_>>().join("\n");
        let path = dir.0.join("docs.jsonl");
        fs::write(&path, lines).unwrap();
        let (built, _) = TalonEngine::build_and_open_with_schema(
            &path,
            &dir.0.join("built"),
            IndexSchema::default(),
            1,
        )
        .unwrap();
        for e in [&*eng, &*built] {
            let raw = e.snap.load().segments.last().unwrap().meta.raw_bytes;
            assert!(raw > 0 && raw < 300, "{raw}");
        }
    }

    #[test]
    fn a_reader_reloads_when_the_log_it_follows_was_replaced() {
        let (eng, dir) = setup("same_generation");
        let live = TalonEngine::open_read_only_live(&dir.0).unwrap();
        eng.upsert_live(doc(1, 2)).unwrap();
        let published = eng.snap.load_full();
        eng.flush_l0(1).unwrap();
        drop(eng);
        // The writer stopped after replacing the WAL and before publishing the new generation.
        let _shm = ShmWriter::open_or_create(
            &dir.0.join("state.shm"),
            published.generation,
            published.wal_offset,
        )
        .unwrap();
        assert_eq!(year(&live, 1), Some(2));
    }

    #[test]
    fn a_reader_without_a_writer_reads_the_whole_log() {
        let (eng, dir) = setup("offline");
        eng.upsert_live(doc(1, 2)).unwrap();
        let old = eng.snap.load().wal_offset;
        eng.upsert_live(doc(1, 3)).unwrap();
        let generation = eng.snap.load().generation;
        let path = dir.0.join("state.shm");
        // The offset a power loss brought back.
        let _shm = ShmWriter::open_or_create(&path, generation, old).unwrap();
        assert_eq!(year(&TalonEngine::open_read_only_live(&dir.0).unwrap(), 1), Some(2));
        drop(eng);
        assert_eq!(year(&TalonEngine::open_read_only_live(&dir.0).unwrap(), 1), Some(3));
    }

    #[test]
    fn a_reopened_index_is_on_disk_before_it_takes_writes() {
        let (eng, dir) = setup("reopen_sync");
        eng.upsert_live(doc(1, 2)).unwrap();
        drop(eng);
        let leftover = dir.0.join(NEXT_WAL[0]);
        fs::write(&leftover, "x").unwrap();
        SYNCS_LEFT.set(Some(0));
        assert!(TalonEngine::open(&dir.0).is_err());
        assert!(leftover.exists());
        assert_eq!(year(&TalonEngine::open(&dir.0).unwrap(), 1), Some(2));
        assert!(!leftover.exists());
    }

    #[test]
    fn explanations_match_the_score_of_a_document_kept_in_memory() {
        let (eng, dir) = setup("explain");
        let long = |id| DocInput { id, body: "filler ".repeat(300), ..doc(id, 1) };
        eng.ingest_segment_from_docs(&[doc(2, 1)], 1).unwrap();
        eng.upsert_live(DocInput { body: "leave ".into(), ..doc(3, 1) }).unwrap();
        let start = eng.snap.load_full();
        eng.merge(start, &[0, 1], 1).unwrap();
        let mut next = NextSegments::with_capacity(2);
        let cur = eng.snap.load_full();
        let mut built = eng.build_segment(&cur, &[long(4), long(5)], 1).unwrap();
        let (name, seg) = built.segments[0].clone();
        next.push(name, None, seg, SegmentTombstones::empty());
        for i in 0..cur.segments.len() {
            let e = &cur.manifest_segments[i];
            next.push(
                e.name.clone(),
                None,
                Arc::clone(&cur.segments[i]),
                cur.tombstones[i].clone(),
            );
        }
        eng.commit_generation_locked(&cur, next, &mut built, None).unwrap();
        let explained = |e: &TalonEngine| {
            let req = crate::SearchRequest {
                explain: true,
                enable_proximity_boost: false,
                ..crate::parser::parse_query("leave", 5)
            };
            let hit = e.search(&req).unwrap().hits.remove(0);
            assert_eq!(hit.id, 3);
            let x = hit.explanation.unwrap();
            assert!((x.base_score - hit.score).abs() < 1e-3, "{x:?}");
            assert!(x.proximity_or_phrase_boost.abs() < 1e-3, "{x:?}");
        };
        explained(&eng);
        drop((eng, cur));
        explained(&TalonEngine::open(&dir.0).unwrap());
    }

    #[test]
    fn a_reader_ignores_bytes_the_writer_has_not_published() {
        let (eng, dir) = setup("unpublished");
        let (other, other_dir) = setup("unpublished_frame");
        other.upsert_live(doc(1, 2)).unwrap();
        let frame = fs::read(other_dir.0.join(WAL)).unwrap();
        let live = TalonEngine::open_read_only_live(&dir.0).unwrap();
        eng.upsert_live(doc(2, 1)).unwrap();
        // One whole frame of a batch whose next frame is about to fail.
        let mut wal = File::options().append(true).open(dir.0.join(WAL)).unwrap();
        wal.write_all(&frame).unwrap();
        drop(wal);
        let opened_now = TalonEngine::open_read_only_live(&dir.0).unwrap();
        for reader in [&live, &opened_now] {
            assert_eq!((year(reader, 1), year(reader, 2)), (Some(1), Some(1)));
        }
        // Windows denies `set_len` on an append-only handle; reopen with write access to truncate.
        File::options()
            .write(true)
            .open(dir.0.join(WAL))
            .unwrap()
            .set_len(eng.snap.load().wal_offset)
            .unwrap();
        eng.upsert_live(doc(1, 3)).unwrap();
        for reader in [&live, &opened_now] {
            assert_eq!(year(reader, 1), Some(3));
        }
    }

    /// The reader finds the new manifest before it is published, and by the time it reads the WAL
    /// the writer has published it and begun another batch.
    #[test]
    fn a_reader_ignores_a_batch_begun_while_it_was_loading() {
        let (eng, dir) = setup("loading");
        let (other, other_dir) = setup("loading_frame");
        other.upsert_live(doc(1, 9)).unwrap();
        let frame = fs::read(other_dir.0.join(WAL)).unwrap();
        let live = TalonEngine::open_read_only_live(&dir.0).unwrap();
        eng.upsert_live(doc(2, 1)).unwrap();
        let before = eng.snap.load_full();
        eng.flush_l0(1).unwrap();
        let after = eng.snap.load().generation;
        // Back to the moment before the flush was published.
        let shm_path = dir.0.join("state.shm");
        let shm = ShmWriter::open_or_create(&shm_path, before.generation, before.wal_offset);
        let (shm, wal) = (shm.unwrap(), dir.0.join(WAL));
        BEFORE_READING_WAL.set(Some(Box::new(move || {
            shm.publish(after, 0);
            fs::write(wal, frame).unwrap();
        })));
        assert_eq!((year(&live, 1), year(&live, 2)), (Some(1), Some(1)));
        assert!(BEFORE_READING_WAL.take().is_none());
    }

    #[test]
    fn segments_never_use_or_delete_a_directory_that_is_not_theirs() {
        let (eng, dir) = setup("foreign");
        eng.ingest_segment_from_docs(&[doc(2, 1)], 1).unwrap();
        let next = eng.maintenance.next_seg_id.load(Ordering::Relaxed);
        let notes: Vec<PathBuf> =
            (next..next + 3).map(|n| dir.0.join(format!("seg_{n}/notes.txt"))).collect();
        for f in &notes {
            fs::create_dir(f.parent().unwrap()).unwrap();
            fs::write(f, "mine").unwrap();
            fs::write(f.with_file_name("meta.json"), "mine too").unwrap();
        }
        eng.ingest_segment_from_docs(&[doc(3, 1)], 1).unwrap();
        eng.compact(1).unwrap();
        drop(eng);
        let eng = TalonEngine::open(&dir.0).unwrap();
        assert_eq!(eng.meta().doc_count, 3);
        assert!(notes.iter().all(|f| f.exists() && f.with_file_name("meta.json").exists()));
        assert_eq!(segment_dirs(&dir.0), notes.len() + 1);
    }

    #[test]
    fn failed_flushes_leave_no_segments_behind() {
        let (eng, dir) = setup("leak");
        eng.upsert_batch_live(vec![doc(1, 2), doc(2, 1)]).unwrap();
        let blocker = dir.0.join("manifest.json.tmp");
        fs::create_dir(&blocker).unwrap();
        for _ in 0..3 {
            assert!(eng.flush_l0(1).is_err());
        }
        assert!(eng.ingest_segment_from_docs(&[doc(3, 1)], 1).is_err());
        assert_eq!(segment_dirs(&dir.0), 1);
        let left: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("tomb_") || n.starts_with("l0.wal."))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        fs::remove_dir(&blocker).unwrap();
        eng.flush_l0(1).unwrap();
        assert_eq!(year(&eng, 2), Some(1));
    }

    #[test]
    fn background_jobs_count_their_runs_and_failures() {
        let (eng, dir) = setup("jobs");
        let blocker = dir.0.join("manifest.json.tmp");
        let merges = || eng.background_jobs()[1];
        // No merge can start before all the segments are there and none can be published.
        let held = eng.maintenance.merge_lock.lock();
        for id in 2..=6 {
            eng.ingest_segment_from_docs(&[doc(id, 1)], 1).unwrap();
        }
        fs::create_dir(&blocker).unwrap();
        assert_eq!((merges().name, merges().runs, merges().failures), ("merge", 0, 0));
        drop(held);
        eng.merge_soon();
        let until = |done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() {
                assert!(start.elapsed() < Duration::from_secs(20), "{:?}", merges());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        until(&|| merges().failures > 0);
        assert_eq!(merges().runs, 0);
        fs::remove_dir(&blocker).unwrap();
        until(&|| merges().runs > 0);
        assert!(merges().time > Duration::ZERO);
        assert_eq!(eng.segment_count(), 1);
    }

    /// Segments that are full by size hold fewer documents than ones full by count. Merging them
    /// again would give the same segments.
    #[test]
    fn segments_full_by_size_are_not_merged_again() {
        let (eng, dir) = setup("full");
        for id in 2..=5 {
            eng.ingest_segment_from_docs(&[doc(id, 1)], 1).unwrap();
        }
        assert_eq!(merge_candidates(&eng.snap.load(), 1).len(), 5);
        let names: Vec<String> =
            eng.snap.load().manifest_segments.iter().map(|e| e.name.clone()).collect();
        drop(eng);
        for name in names {
            let meta = dir.0.join(name).join("meta.json");
            let mut v: serde_json::Value =
                serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
            assert!(v["raw_bytes"].as_u64().unwrap() > 0);
            v["raw_bytes"] = (200u64 << 20).into();
            v["has_sums"] = false.into();
            fs::write(&meta, v.to_string()).unwrap();
            fs::remove_file(meta.with_file_name("sums.bin")).unwrap();
        }
        let eng = TalonEngine::open(&dir.0).unwrap();
        assert_eq!(merge_candidates(&eng.snap.load(), 1).len(), 0);
        eng.upsert_live(doc(9, 1)).unwrap();
        eng.compact_tiered(1).unwrap();
        assert_eq!(eng.segment_count(), 6);
    }

    /// The writer, a live reader and a reopened index must rank alike, although the average length
    /// of a document changes with every flush and merge.
    #[test]
    fn documents_in_memory_keep_their_scores_across_flushes_merges_and_reopening() {
        let (eng, dir) = setup("scores");
        let sized = |id: u64, words: usize| DocInput {
            id,
            title: "leave".into(),
            body: "leave policy ".to_owned() + &"filler ".repeat(words),
            ..DocInput::default()
        };
        let live = TalonEngine::open_read_only_live(&dir.0).unwrap();
        let ranked = |e: &TalonEngine| -> Vec<(u64, f32)> {
            e.search_parsed("leave policy", 50)
                .unwrap()
                .hits
                .iter()
                .map(|h| (h.id, h.score))
                .collect()
        };
        let hook: Hook = {
            let n = AtomicU64::new(100);
            Arc::new(move |eng, at, _| {
                if at == "unlocked" {
                    let id = n.fetch_add(1, Ordering::Relaxed);
                    eng.upsert_live(sized(id, (id as usize * 37) % 90)).unwrap();
                }
            })
        };
        *eng.crash_test.lock() = Some(hook);
        for round in 0..6usize {
            for i in 0..5usize {
                eng.upsert_live(sized((round * 10 + i) as u64 + 2, 400 >> round)).unwrap();
            }
            if round % 2 == 0 {
                eng.flush_l0(1).unwrap();
            } else {
                eng.compact(1).unwrap();
            }
            assert!(eng.l0_len() > 0);
            assert_eq!(ranked(&live), ranked(&eng), "round {round}, reader kept open");
            let opened_now = TalonEngine::open_read_only_live(&dir.0).unwrap();
            assert_eq!(ranked(&opened_now), ranked(&eng), "round {round}, reader opened now");
        }
        let before = ranked(&eng);
        assert!(before.len() > 30);
        drop(eng);
        assert_eq!(ranked(&TalonEngine::open(&dir.0).unwrap()), before);
    }

    /// Segments searched at once raise each other's cutoff. An exact count turns that off, so its
    /// hits are the ones to expect.
    #[test]
    fn segments_searched_together_find_what_each_would_alone() {
        const WORDS: [&str; 6] = ["leave", "policy", "overtime", "nurse", "shift", "filler"];
        let (eng, _dir) = setup("together");
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut below = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for seg in 0..9u64 {
            let docs: Vec<DocInput> = (0..1500)
                .map(|i| {
                    // Half of the segments hold many equal scores, and half hold few.
                    let most = if seg % 2 == 0 { 4 } else { 60 };
                    let mut text = |n: u64| {
                        (0..n).map(|_| WORDS[below(6) as usize]).collect::<Vec<_>>().join(" ")
                    };
                    let title = text(2 + i % 3);
                    let body = text(1 + i % most);
                    DocInput { id: 100 + (i * 9 + seg) * 7 % 94_500, title, body, ..doc(0, 1) }
                })
                .collect();
            eng.ingest_segment_from_docs(&docs, 1).unwrap();
        }
        assert!(eng.segment_count() >= 8);
        for q in [
            "leave policy",
            "leave | policy",
            "leave policy overtime",
            "leave | policy | overtime",
            "\"leave policy\"",
            "\"leave policy nurse\"",
            "@(title,code) leave policy",
            "leave policy -shift",
            "leave AND policy",
            "leave AND policy AND overtime",
            "\"leave leave policy\"",
            "\"leave policy\"~2",
        ] {
            for limit in [1, 7, 20, 300] {
                let ranked = |need_exact_total, bonus| -> Vec<(u64, f32, Option<String>)> {
                    let mut req = crate::SearchRequest {
                        need_exact_total,
                        enable_proximity_boost: bonus,
                        ..crate::parser::parse_query(q, limit)
                    };
                    if let crate::QueryKind::Phrase { highlight, .. } = &mut req.query {
                        *highlight = true;
                    }
                    let hits = eng.search(&req).unwrap().hits;
                    hits.into_iter().map(|h| (h.id, h.score, h.snippet)).collect()
                };
                for bonus in [true, false] {
                    let want = ranked(true, bonus);
                    assert!(!want.is_empty(), "{q}");
                    for _ in 0..20 {
                        assert_eq!(ranked(false, bonus), want, "{q}, limit {limit}, bonus {bonus}");
                    }
                }
            }
        }
    }

    #[test]
    fn replaced_and_deleted_documents_in_memory_do_not_change_the_order() {
        let of = |id: u64, body: &str| DocInput { id, body: body.into(), ..DocInput::default() };
        let (once, _once_dir) = setup("replaced_once");
        let (often, _often_dir) = setup("replaced_often");
        for n in 0..40 {
            often.upsert_live(of(2, "leave policy")).unwrap();
            often.upsert_live(of(50 + n, "leave policy")).unwrap();
            often.delete_live(50 + n).unwrap();
        }
        for eng in [&once, &often] {
            eng.upsert_live(of(2, "leave")).unwrap();
            eng.upsert_live(of(3, "overtime")).unwrap();
            eng.upsert_live(of(4, "leave overtime")).unwrap();
            eng.upsert_live(of(5, "policy")).unwrap();
        }
        for q in
            ["leave", "leave | overtime", "leave overtime", "\"leave overtime\"", "leav* | over*"]
        {
            let ranked = |e: &TalonEngine| -> Vec<(u64, f32)> {
                e.search_parsed(q, 50).unwrap().hits.iter().map(|h| (h.id, h.score)).collect()
            };
            assert!(!ranked(&once).is_empty(), "{q}");
            assert_eq!(ranked(&often), ranked(&once), "{q}");
        }
    }

    #[test]
    fn nothing_writes_to_the_directory_of_a_closed_index() {
        for round in 0..20u64 {
            let (eng, dir) = setup("closed");
            std::thread::scope(|sc| {
                for n in 0..4u64 {
                    let eng = &eng;
                    sc.spawn(move || loop {
                        let done = match n {
                            0 => eng.upsert_live(doc(2, 1)),
                            1 => eng.flush_l0(1).map(drop),
                            2 => eng.compact(1).map(drop),
                            _ => eng.ingest_segment_from_docs(&[doc(3, 1)], 1).map(drop),
                        };
                        if let Err(e) = done {
                            assert!(e.to_string().contains("closed"), "{e}");
                            break;
                        }
                    });
                }
                std::thread::sleep(Duration::from_millis(round));
                eng.close();
                fs::remove_dir_all(&dir.0).unwrap();
            });
            assert!(!dir.0.exists());
            assert_eq!(year(&eng, 1), Some(1));
        }
    }

    #[test]
    fn a_merge_does_not_hold_up_flushes() {
        let (eng, _dir) = setup("held");
        eng.ingest_segment_from_docs(&[doc(2, 1)], 1).unwrap();
        let took = Arc::new(Mutex::new(Duration::ZERO));
        let hook: Hook = {
            let (took, busy) = (Arc::clone(&took), AtomicBool::new(false));
            Arc::new(move |eng, at, _| {
                // Runs in the middle of the merge below, and not again for its own flushes.
                if at == "unlocked" && !busy.swap(true, Ordering::Relaxed) {
                    let t = Instant::now();
                    for year in 2..4 {
                        eng.upsert_live(doc(1, year)).unwrap();
                        eng.flush_l0(1).unwrap();
                    }
                    *took.lock() = t.elapsed();
                }
            })
        };
        let start = eng.snap.load_full();
        *eng.crash_test.lock() = Some(hook);
        eng.merge(start, &[0, 1], 1).unwrap();
        *eng.crash_test.lock() = None;
        let took = *took.lock();
        assert!(took > Duration::ZERO && took < Duration::from_secs(20), "{took:?}");
        assert_eq!(year(&eng, 1), Some(3));
    }

    #[test]
    fn a_flush_ends_while_writes_keep_coming() {
        let (eng, _dir) = setup("steady");
        eng.upsert_live(doc(2, 1)).unwrap();
        let batches = Arc::new(AtomicU64::new(0));
        let hook: Hook = {
            let batches = Arc::clone(&batches);
            Arc::new(move |eng, at, _| {
                if matches!(at, "unlocked" | "carrying over") {
                    let from = 10 + 1000 * batches.fetch_add(1, Ordering::Relaxed);
                    let body = "leave ".repeat(200);
                    let more = |id| DocInput { id, body: body.clone(), ..DocInput::default() };
                    eng.upsert_batch_live((from..from + 100).map(more).collect()).unwrap();
                }
            })
        };
        *eng.crash_test.lock() = Some(hook);
        eng.flush_l0(1).unwrap();
        *eng.crash_test.lock() = None;
        let batches = batches.load(Ordering::Relaxed);
        assert_eq!(batches, 2, "as much is left after the first pass, so there is no second one");
        assert_eq!(eng.snap.load().l0.len() as u64, 100 * batches);
        assert_eq!(eng.search_parsed("leave", 1000).unwrap().hits.len() as u64, 100 * batches);
    }

    /// A document of a few common words. All have fields of one length, so that the averages, and with
    /// them the scores, are the same wherever a document is.
    fn mixed(id: u64, version: u64) -> DocInput {
        const WORDS: [&str; 12] = [
            "leave", "leaves", "leaving", "family", "families", "overtime", "handbook", "nurse",
            "nurses", "payroll", "policy", "policies",
        ];
        let mut n = id * 31 + version * 7_907;
        let mut words = |count: usize| {
            let next = std::iter::repeat_with(|| {
                n = n
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                WORDS[(n >> 33) as usize % WORDS.len()]
            });
            next.take(count).collect::<Vec<_>>().join(" ")
        };
        DocInput {
            id,
            title: words(3),
            code: words(1),
            body: format!("{} v{version}", words(9)),
            // Customer 9 has only the newest.
            tenant_id: if id > 330 { 9 } else { 1 + (id % 3) as u32 },
            key: format!("k{id}"),
            status: ["open", "shut"][(id + version) as usize % 2].into(),
            category: ["a", "b", "c"][id as usize % 3].into(),
            year: 2000 + ((id + version) % 20) as u32,
            ..DocInput::default()
        }
    }

    /// Everything that reads the documents in memory, in each of its ways.
    fn answers(eng: &TalonEngine) -> Vec<String> {
        use crate::doc::{CompleteRequest, FieldWeights, SortBy};
        use crate::FilterSpec;
        let customer = FilterSpec { tenant_id: Some(2), ..FilterSpec::default() };
        let newest = FilterSpec { tenant_id: Some(9), ..FilterSpec::default() };
        let open = FilterSpec { status: Some("open".into()), ..FilterSpec::default() };
        let mut out = Vec::new();
        for q in [
            "leave",
            "family nurse",
            "family | overtime",
            "\"family leave\"",
            "\"nurse policy\"~3",
            "@title payroll",
            "@body overtime handbook",
            "@code nurse",
            "pol*",
            "*urs*",
            "handbok~1",
            "overtime -nurse",
            "leave -famil*",
            "*",
            "* -payroll",
            "v3 leave",
            "\"handbook v3\"",
            "*eav* *urs*",
            "manual nurse",
            "v2",
            "nothing",
        ] {
            for filter in [&FilterSpec::default(), &customer, &newest, &open] {
                for (sort_by, weighted, limit) in [
                    (SortBy::Relevance, false, 7),
                    (SortBy::Relevance, true, 500),
                    (SortBy::YearDesc, false, 25),
                    (SortBy::IdAsc, false, 500),
                ] {
                    let mut req = crate::parser::parse_query(q, limit);
                    req.filter = filter.clone();
                    req.sort_by = sort_by;
                    req.need_exact_total = true;
                    req.need_facets = true;
                    req.include_docs = true;
                    req.explain = true;
                    req.field_weights = weighted.then_some(FieldWeights {
                        title: 3.0,
                        code: 0.5,
                        body: 1.0,
                        heading: 2.75,
                    });
                    let found = serde_json::to_string(&eng.search(&req).unwrap()).unwrap();
                    out.push(format!("{q} {filter:?} {sort_by:?} {weighted}: {found}"));
                }
            }
        }
        let mut misspelled = crate::parser::parse_query("overtmie handbokk", 50);
        for correct in [true, false] {
            misspelled.allow_typos = correct;
            misspelled.suggest_spelling = !correct;
            out.push(serde_json::to_string(&eng.search(&misspelled).unwrap()).unwrap());
        }
        for (q, filter) in [("le", &customer), ("family nur", &open)] {
            let req = CompleteRequest { filter: filter.clone(), ..CompleteRequest::new(q) };
            out.push(format!("{q}: {:?}", eng.complete(&req).unwrap().completions));
        }
        out.extend(
            (1..=420).map(|id| format!("{id}: {:?}", eng.get_doc(id).unwrap().map(|d| d.body))),
        );
        let l0 = Arc::clone(&eng.snap.load().l0);
        let places = 0..l0.total_slots() as u32;
        let in_place = |at| (at, l0.key_at(at), l0.doc_at(at).map(|d| d.body));
        out.extend(places.map(|at| format!("{:?}", in_place(at))));
        let mut ids = l0.live_ids(&open);
        ids.sort_unstable();
        out.push(format!("{ids:?} {:?}", (eng.sizes().documents, eng.sizes().memory_documents)));
        out
    }

    fn assert_same(got: &[String], want: &[String], at: &str) {
        assert_eq!(got.len(), want.len(), "{at}");
        for (got, want) in got.iter().zip(want) {
            assert_eq!(got, want, "{at}");
        }
    }

    /// While a flush runs, and after one failed, the documents in memory are in two tables. Another
    /// index with the same writes has them in one.
    #[test]
    fn searches_find_the_same_during_a_flush() {
        let make = |name: &str| {
            let dir = Dir::of("unit", name, false);
            let schema = IndexSchema {
                synonyms: vec![vec!["manual".into(), "handbook".into(), "policy".into()]].into(),
                ..IndexSchema::default()
            };
            let eng = TalonEngine::create_empty(&dir.0, schema).unwrap();
            eng.ingest_segment_from_docs(&(1..=100).map(|id| mixed(id, 1)).collect::<Vec<_>>(), 1)
                .unwrap();
            eng.upsert_batch_live((81..=300).map(|id| mixed(id, 2)).collect()).unwrap();
            eng.delete_batch_live(&[5, 85, 290]).unwrap();
            (eng, dir)
        };
        // New ones, newer versions of some in a segment and of some in memory, and deleted ones of all.
        let write_more = |eng: &crate::EngineCore, round: u64| {
            let ids = (40..60).chain(200..240).chain(300 + 40 * round..340 + 40 * round);
            eng.upsert_batch_live(ids.map(|id| mixed(id, 3 + round)).collect()).unwrap();
            eng.upsert_live(mixed(290, 3 + round)).unwrap();
            eng.delete_batch_live(&[7, 45, 150, 151, 210, 305]).unwrap();
        };
        let ((one, _dir1), (two, dir2)) = (make("one_table"), make("two_tables"));

        // A flush that cannot open its next log leaves both tables.
        let blocker = dir2.0.join(NEXT_WAL[0]);
        fs::create_dir(&blocker).unwrap();
        assert!(two.flush_l0(1).is_err());
        assert!(two.snap.load().l0.older().is_some());
        assert_same(&answers(&two), &answers(&one), "after a flush that failed");
        write_more(&one, 0);
        write_more(&two, 0);
        assert_same(&answers(&two), &answers(&one), "after writes to both tables");
        let reader = TalonEngine::open_read_only_live(&dir2.0).unwrap();
        assert_same(&answers(&reader), &answers(&one), "in another process");
        let copy = Dir(dir2.0.with_extension("copy"));
        let _ = fs::remove_dir_all(&copy.0);
        crate::freeze::freeze(&dir2.0, &copy.0).unwrap();
        let reopened = TalonEngine::open(&copy.0).unwrap();
        assert_same(&answers(&reopened), &answers(&one), "after a crash");
        fs::remove_dir(&blocker).unwrap();

        // The next one moves both, and writes go on in each.
        let flushes = Arc::new(AtomicU64::new(0));
        let ids = |e: &TalonEngine| {
            let mut found: Vec<u64> =
                e.search_parsed("*", 1_000).unwrap().hits.iter().map(|h| h.id).collect();
            found.sort_unstable();
            found
        };
        let versions = |e: &TalonEngine| -> Vec<_> {
            (1..=420).map(|id| e.get_doc(id).unwrap().map(|d| d.body)).collect()
        };
        let hook: Hook = {
            let flushes = Arc::clone(&flushes);
            Arc::new(move |eng, at, _| {
                if at == "unlocked" {
                    write_more(eng, 1 + flushes.fetch_add(1, Ordering::Relaxed));
                }
            })
        };
        *two.crash_test.lock() = Some(hook);
        two.flush_l0(1).unwrap();
        *two.crash_test.lock() = None;
        assert_eq!(flushes.load(Ordering::Relaxed), 2);
        write_more(&one, 1);
        write_more(&one, 2);
        for e in [&two, &reader] {
            assert_eq!((ids(e), versions(e)), (ids(&one), versions(&one)));
        }
        assert!(two.snap.load().l0.older().is_none());
        two.flush_l0(1).unwrap();
        assert_eq!((two.l0_len(), fs::metadata(dir2.0.join(WAL)).unwrap().len()), (0, 0));
        drop((two, reader));
        let two = TalonEngine::open(&dir2.0).unwrap();
        assert_eq!((ids(&two), versions(&two)), (ids(&one), versions(&one)));
    }

    /// A search reads the snapshot it began with, whatever is written, flushed and published since.
    #[test]
    fn a_search_that_began_before_or_during_a_flush_finds_each_document_once() {
        let (eng, _dir) = setup("held_snapshots");
        eng.upsert_batch_live((2..=20).map(|id| doc(id, 1)).collect()).unwrap();
        let held = |s: &EngineSnapshot, want: &[(u64, u32)]| {
            let filter = crate::FilterSpec::default();
            let mut ids = s.l0.live_ids(&filter);
            ids.sort_unstable();
            assert_eq!(ids, want.iter().map(|w| w.0).collect::<Vec<_>>());
            assert_eq!((s.l0.len(), s.l0.term_df("q") as usize), (want.len(), want.len()));
            for &(id, year) in want {
                assert_eq!(s.l0.get_doc(id).map(|d| d.year), Some(year), "{id}");
            }
        };
        let before = eng.snap.load_full();
        let at_first: Vec<_> = (2..=20).map(|id| (id, 1)).collect();
        let older = eng.split_l0().unwrap();
        eng.upsert_batch_live(vec![doc(3, 2), doc(30, 2)]).unwrap();
        eng.delete_live(4).unwrap();
        held(&before, &at_first);

        let during = eng.snap.load_full();
        assert!(eng.flush_older(Arc::clone(&older), 1).unwrap().0);
        eng.upsert_batch_live(vec![doc(3, 3), doc(5, 3), doc(31, 3)]).unwrap();
        eng.delete_live(6).unwrap();
        held(&before, &at_first);
        let year = |id| if [3, 30].contains(&id) { 2 } else { 1 };
        let then: Vec<_> =
            (2..=20).chain([30]).filter(|id| *id != 4).map(|id| (id, year(id))).collect();
        held(&during, &then);

        let after = eng.snap.load_full();
        eng.flush_l0(1).unwrap();
        eng.upsert_batch_live(vec![doc(3, 4), doc(7, 4), doc(30, 4)]).unwrap();
        held(&before, &at_first);
        held(&during, &then);
        held(&after, &[(3, 3), (5, 3), (30, 2), (31, 3)]);
        assert_eq!(eng.search_parsed("q", 100).unwrap().hits.len(), 20);
    }

    #[test]
    fn searches_miss_nothing_while_the_same_documents_are_written_and_flushed() {
        let (eng, _dir) = setup("busy_flush");
        eng.upsert_batch_live((2..=60).map(|id| doc(id, 1)).collect()).unwrap();
        let done = AtomicBool::new(false);
        std::thread::scope(|sc| {
            let searches: Vec<_> = (0..3)
                .map(|n| {
                    let (eng, done) = (&eng, &done);
                    sc.spawn(move || {
                        let mut rounds = 0u64;
                        while !done.load(Ordering::Relaxed) {
                            let mut ids: Vec<u64> = eng
                                .search_parsed("q", 500)
                                .unwrap()
                                .hits
                                .iter()
                                .map(|h| h.id)
                                .collect();
                            ids.sort_unstable();
                            if ids != (1..=60).collect::<Vec<_>>() {
                                return Err(format!("search {rounds} found {ids:?}"));
                            }
                            let id = 1 + (rounds * 7 + n) % 60;
                            if eng.get_doc(id).unwrap().is_none() {
                                return Err(format!("no document {id}, round {rounds}"));
                            }
                            rounds += 1;
                        }
                        Ok(rounds)
                    })
                })
                .collect();
            let flushes = sc.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    eng.flush_l0(1).unwrap();
                }
            });
            let end = Instant::now() + Duration::from_millis(600);
            let mut version = 2;
            while Instant::now() < end && searches.iter().all(|s| !s.is_finished()) {
                for ids in [1..=20, 21..=40, 41..=60] {
                    eng.upsert_batch_live(ids.map(|id| doc(id, version)).collect()).unwrap();
                }
                version += 1;
            }
            done.store(true, Ordering::Relaxed);
            flushes.join().unwrap();
            for s in searches {
                assert!(s.join().unwrap().unwrap() > 10);
            }
        });
    }

    #[test]
    fn documents_written_while_only_deletions_are_flushed_are_found() {
        let (eng, dir) = setup("only_deletions");
        eng.delete_live(1).unwrap();
        let older = eng.split_l0().unwrap();
        eng.upsert_batch_live(vec![doc(2, 2), doc(3, 2)]).unwrap();
        let hits = eng.search_parsed("q", 10).unwrap().hits;
        assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(eng.snap.load().l0.key_at(0), Some(String::new()));
        eng.flush_older(Arc::clone(&older), 1).unwrap();
        assert_eq!((year(&eng, 1), year(&eng, 2), eng.l0_len()), (None, Some(2), 2));
        drop(eng);
        let eng = TalonEngine::open(&dir.0).unwrap();
        assert_eq!((year(&eng, 1), year(&eng, 3), eng.l0_len()), (None, Some(2), 2));
    }

    /// The manifest that a merge writes goes with a log that still has the documents being flushed.
    #[test]
    fn a_merge_during_a_flush_keeps_the_averages_of_the_log() {
        let (eng, dir) = setup("merge_averages");
        let sized = |id: u64, words: usize| DocInput {
            id,
            body: "leave ".to_owned() + &"filler ".repeat(words),
            ..DocInput::default()
        };
        eng.ingest_segment_from_docs(&(10..20).map(|i| sized(i, 5)).collect::<Vec<_>>(), 1)
            .unwrap();
        eng.upsert_batch_live((20..60).map(|i| sized(i, 300 + i as usize)).collect()).unwrap();
        let older = eng.split_l0().unwrap();
        let averages = |e: &TalonEngine| e.snap.load().l0.avgdl_at(0);
        let start = eng.snap.load_full();
        let all: Vec<usize> = (0..start.segments.len()).collect();
        eng.merge(start, &all, 1).unwrap();
        let scores = |e: &TalonEngine| -> Vec<_> {
            e.search_parsed("leave", 100)
                .unwrap()
                .hits
                .iter()
                .map(|h| (h.id, h.score.to_bits()))
                .collect()
        };
        let reader = TalonEngine::open_read_only_live(&dir.0).unwrap();
        assert_eq!((averages(&reader), scores(&reader)), (averages(&eng), scores(&eng)));
        assert_ne!(averages(&eng), eng.snap.load().l0.avgdl());
        eng.flush_older(Arc::clone(&older), 1).unwrap();
        assert_eq!(scores(&reader), scores(&eng));
    }

    /// It takes both tables, and the flush then has nothing left to do.
    #[test]
    fn a_bulk_write_during_a_flush_keeps_the_newest_versions() {
        let (eng, dir) = setup("bulk_in_flush");
        eng.upsert_batch_live((2..50).map(|id| doc(id, 1)).collect()).unwrap();
        let hook: Hook = Arc::new(move |eng, at, _| {
            if at == "unlocked" {
                eng.upsert_batch_live((10..20).map(|id| doc(id, 2)).collect()).unwrap();
                eng.delete_live(30).unwrap();
                let bulk: Vec<_> = (15..18).map(|id| doc(id, 3)).collect();
                let locked = eng.write_lock.lock();
                eng.ingest_segment_locked(&bulk, 1, None).unwrap();
                drop(locked);
                eng.upsert_live(doc(40, 4)).unwrap();
            }
        });
        *eng.crash_test.lock() = Some(hook);
        assert!(eng.flush_l0(1).unwrap().is_none());
        *eng.crash_test.lock() = None;
        let right = |eng: &TalonEngine| {
            for id in 1..50 {
                let want = match id {
                    30 => None,
                    40 => Some(4),
                    15..18 => Some(3),
                    10..20 => Some(2),
                    _ => Some(1),
                };
                assert_eq!(year(eng, id), want, "{id}");
            }
            assert_eq!(eng.search_parsed("q", 100).unwrap().hits.len(), 48);
        };
        right(&eng);
        assert_eq!(eng.l0_len(), 1);
        drop(eng);
        right(&TalonEngine::open(&dir.0).unwrap());
    }

    #[test]
    fn a_small_write_after_a_bulk_load_scores_like_the_rest() {
        let (eng, dir) = setup("bulk_scores");
        let long = |id| DocInput {
            id,
            title: "leave".into(),
            body: "leave ".to_owned() + &"filler ".repeat(400),
            ..DocInput::default()
        };
        eng.ingest_segment_from_docs(&(10..60).map(long).collect::<Vec<_>>(), 1).unwrap();
        eng.delete_live(1).unwrap();
        eng.flush_l0(1).unwrap();
        eng.ingest_segment_from_docs(&[long(60)], 1).unwrap();
        eng.upsert_live(long(61)).unwrap();
        let same = |e: &TalonEngine| {
            let hits = e.search_parsed("leave", 100).unwrap().hits;
            assert_eq!(hits.len(), 52);
            assert!(hits.iter().all(|h| (h.score - hits[0].score).abs() < 1e-3), "{hits:?}");
        };
        same(&eng);
        same(&TalonEngine::open_read_only_live(&dir.0).unwrap());
        drop(eng);
        same(&TalonEngine::open(&dir.0).unwrap());
    }

    #[test]
    fn closing_does_not_wait_for_the_next_attempt() {
        let (eng, dir) = setup("close_retry");
        fs::create_dir(dir.0.join(NEXT_WAL[0])).unwrap();
        eng.upsert_batch_live((0..FLUSH_AT_DOCS as u64).map(|i| doc(i, 1)).collect()).unwrap();
        eng.wait_for_maintenance();
        assert!(eng.maintenance.flusher.state.lock().waiting);
        let t = Instant::now();
        drop(eng);
        assert!(t.elapsed() < Duration::from_millis(800), "{:?}", t.elapsed());
    }

    #[test]
    fn a_huge_batch_never_goes_into_memory() {
        let (eng, _dir) = setup("huge");
        let docs = (0..crate::HUGE_BATCH_DOCS as u64).map(|id| DocInput { id, ..doc(0, 1) });
        eng.upsert_batch_live(docs.collect()).unwrap();
        assert_eq!(eng.snap.load().l0.total_slots(), 0);
        assert!(eng.get_doc(crate::HUGE_BATCH_DOCS as u64 - 1).unwrap().is_some());
    }

    #[test]
    fn bulk_writes_wait_for_overdue_merges() {
        let (eng, _dir) = setup("bulk");
        for id in 2..=40 {
            eng.ingest_segment_from_docs(&[doc(id, 1)], 1).unwrap();
        }
        assert!(merge_candidates(&eng.snap.load(), 1).len() <= MAX_DUE_SEGMENTS);
        assert_eq!(eng.meta().doc_count, 40);
    }

    /// What each document may look like after a power cut: its state when it was last known to be
    /// on disk, and every state since. The last one is the current state.
    type States = std::collections::BTreeMap<u64, Vec<Option<u32>>>;

    struct Copy {
        dir: Dir,
        at: String,
        power_cut: bool,
        want: States,
    }

    fn write_some(eng: &EngineCore, states: &Mutex<States>, rng: &mut u64, version: &mut u32) {
        let mut next = |n: u64| {
            *rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (*rng >> 33) % n
        };
        *version += 1;
        let ids: Vec<u64> = (0..=next(3)).map(|_| next(12)).collect();
        let delete = next(4) == 0;
        if delete {
            eng.delete_batch_live(&ids).unwrap();
        } else {
            eng.upsert_batch_live(ids.iter().map(|&id| doc(id, *version)).collect()).unwrap();
        }
        for id in ids {
            let now = (!delete).then_some(*version);
            states.lock().entry(id).or_insert_with(|| vec![None]).push(now);
        }
    }

    /// Copies the index at every step of every flush, merge and bulk write, as a stopped program
    /// and as a power cut would leave it, then opens each copy.
    #[test]
    fn a_crash_at_any_step_loses_no_document() {
        let mut copies_checked = 0;
        for seed in 1..=12u64 {
            let (eng, dir) = setup(&format!("steps_{seed}"));
            let states = Arc::new(Mutex::new(States::from([(1, vec![Some(1)])])));
            let copies: Arc<Mutex<Vec<Copy>>> = Arc::default();
            let rng = Arc::new(Mutex::new((seed, 1u32)));
            // Off during a bulk write, whose place among the other writes is only known at its end.
            let write_meanwhile = Arc::new(AtomicBool::new(true));
            let hook: Hook = {
                let write_meanwhile = Arc::clone(&write_meanwhile);
                let (states, copies, rng) =
                    (Arc::clone(&states), Arc::clone(&copies), Arc::clone(&rng));
                let root = dir.0.clone();
                Arc::new(move |eng, at, synced| {
                    if at == "unlocked" {
                        if !write_meanwhile.load(Ordering::Relaxed) {
                            return;
                        }
                        let mut r = rng.lock();
                        let (s, v) = &mut *r;
                        write_some(eng, &states, s, v);
                        return;
                    }
                    for power_cut in [false, true] {
                        let mut all = copies.lock();
                        let to = PathBuf::from(format!("{}_{}", root.display(), all.len()));
                        let _ = fs::remove_dir_all(&to);
                        copy_index(&root, &to);
                        if power_cut {
                            let wal = File::options().write(true).open(to.join(WAL)).unwrap();
                            let len = wal.metadata().unwrap().len();
                            wal.set_len(len.min(synced)).unwrap();
                        }
                        let want = states.lock().clone();
                        all.push(Copy { dir: Dir(to), at: at.into(), power_cut, want });
                    }
                })
            };
            *eng.crash_test.lock() = Some(hook);
            for step in 0..14u64 {
                {
                    let mut r = rng.lock();
                    let (s, v) = &mut *r;
                    write_some(&eng, &states, s, v);
                }
                match (seed + step * 7) % 5 {
                    0 => {
                        eng.sync_wal().unwrap();
                        for v in states.lock().values_mut() {
                            v.drain(..v.len() - 1);
                        }
                    }
                    1 | 2 => drop(eng.flush_l0(1).unwrap()),
                    3 => drop(eng.compact(1).unwrap()),
                    _ => {
                        let v = {
                            let mut r = rng.lock();
                            r.1 += 1;
                            r.1
                        };
                        let id = step % 12;
                        // Known before the call, because the copies are made during it.
                        states.lock().entry(id).or_insert_with(|| vec![None]).push(Some(v));
                        // A stopped program may not have finished this write.
                        write_meanwhile.store(false, Ordering::Relaxed);
                        eng.ingest_segment_from_docs(&[doc(id, v)], 1).unwrap();
                        write_meanwhile.store(true, Ordering::Relaxed);
                    }
                }
            }
            *eng.crash_test.lock() = None;
            for (id, v) in &*states.lock() {
                assert_eq!(year(&eng, *id), *v.last().unwrap(), "seed {seed}, document {id}");
            }
            for c in copies.lock().drain(..) {
                let eng = TalonEngine::open(&c.dir.0).unwrap();
                let mut behind = 0;
                for (id, allowed) in &c.want {
                    let got = year(&eng, *id);
                    let ctx = format!("seed {seed}, {}, power cut {}", c.at, c.power_cut);
                    assert!(allowed.contains(&got), "{ctx}: document {id} is {got:?}: {allowed:?}");
                    behind += usize::from(got != *allowed.last().unwrap());
                    let hits = eng.search_parsed("q", 100).unwrap().hits;
                    let found = hits.iter().filter(|h| h.id == *id).count();
                    assert_eq!(found, usize::from(got.is_some()), "{ctx}: hits for {id}");
                }
                assert!(c.power_cut || behind <= 1, "a stopped program lost finished writes");
                copies_checked += 1;
            }
        }
        assert!(copies_checked > 200, "{copies_checked} copies");
    }

    /// Whether the exit status is the parent's forced kill, not the child failing on its own.
    fn was_forced_kill(status: std::process::ExitStatus) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            status.signal() == Some(libc::SIGKILL)
        }
        #[cfg(not(unix))]
        {
            status.code() == Some(1)
        }
    }

    /// Kills and reaps a spawned child on drop, so no failure path leaves a parked writer.
    struct PublishChildGuard(Option<std::process::Child>);

    impl PublishChildGuard {
        fn kill_and_reap(&mut self) -> io::Result<std::process::ExitStatus> {
            let Some(mut child) = self.0.take() else {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "child already reaped"));
            };
            let killed = child.kill();
            killed.and(child.wait())
        }
    }

    impl Drop for PublishChildGuard {
        fn drop(&mut self) {
            let _ = self.kill_and_reap();
        }
    }

    /// A writer killed *inside* a merge publication loses no synced document and leaves no
    /// segment the reopened manifest does not name.
    ///
    /// The child arms the crate-private `crash_test` publish hook just before `compact`; at the
    /// `after the manifest` checkpoint it prints `AT_PUBLISH` and parks, so it cannot finish the
    /// publication before the parent's kill lands. This complements the integration-level
    /// simulation kill test, whose kill point is at a batch boundary, not inside a publication.
    #[test]
    fn a_writer_killed_at_the_manifest_checkpoint_loses_no_synced_document() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};
        use std::sync::mpsc;

        if let Some(dir) = std::env::var_os("TALON_PUBLISH_CHILD_DIR") {
            let eng = TalonEngine::open_or_create(Path::new(&dir), IndexSchema::default()).unwrap();
            let armed = Arc::new(AtomicBool::new(false));
            let fired = Arc::new(AtomicBool::new(false));
            let hook: Hook = {
                let (armed, fired) = (Arc::clone(&armed), Arc::clone(&fired));
                Arc::new(move |_eng, at, _synced| {
                    if at == "after the manifest"
                        && armed.load(Ordering::Relaxed)
                        && !fired.swap(true, Ordering::Relaxed)
                    {
                        let stdout = std::io::stdout();
                        let mut lock = stdout.lock();
                        writeln!(lock, "AT_PUBLISH {at}").unwrap();
                        lock.flush().unwrap();
                        drop(lock);
                        loop {
                            std::thread::sleep(Duration::from_secs(3600));
                        }
                    }
                })
            };
            *eng.crash_test.lock() = Some(hook);
            eng.upsert_batch_live((0..10).map(|id| doc(id, 1)).collect()).unwrap();
            eng.sync_wal().unwrap();
            eng.flush_l0(1).unwrap();
            eng.upsert_batch_live((0..6).map(|id| doc(id, 2)).collect()).unwrap();
            eng.delete_batch_live(&[7]).unwrap();
            eng.sync_wal().unwrap();
            eng.flush_l0(1).unwrap();
            eng.upsert_batch_live(vec![doc(3, 3)]).unwrap();
            eng.delete_batch_live(&[8]).unwrap();
            eng.sync_wal().unwrap();
            // Flush the pending writes first: `compact` flushes before merging, and a checkpoint
            // taken in that preliminary flush would still name every source segment.
            eng.flush_l0(1).unwrap();
            let snap = eng.snap.load();
            let sources: Vec<String> = snap
                .manifest_segments
                .iter()
                .zip(&snap.segments)
                .filter(|(_, seg)| seg.meta.doc_count > 0)
                .map(|(entry, _)| entry.name.clone())
                .collect();
            println!("SOURCES {}", sources.join(" "));
            armed.store(true, Ordering::Relaxed);
            eng.compact(2).unwrap();
            // Reached only if the checkpoint never fired; park so the parent times out, kills
            // this process, and reports the missing checkpoint instead of a false pass.
            println!("COMPACT_RETURNED_WITHOUT_CHECKPOINT");
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }

        let dir = Dir::of("unit", "publish_kill", false);
        let exe = std::env::current_exe().expect("test binary path");
        let spawned = Command::new(exe)
            .args([
                "--exact",
                "maintenance::tests::a_writer_killed_at_the_manifest_checkpoint_loses_no_synced_document",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TALON_PUBLISH_CHILD_DIR", &dir.0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn child writer");
        let mut child = PublishChildGuard(Some(spawned));
        let child_stdout = child.0.as_mut().unwrap().stdout.take().expect("child stdout");
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(child_stdout).lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let started = Instant::now();
        let mut at_publish = false;
        let mut sources: Vec<String> = Vec::new();
        while !at_publish {
            if started.elapsed() >= Duration::from_secs(60) {
                let _ = child.kill_and_reap();
                panic!("child never reached the manifest checkpoint in 60s; killed and reaped");
            }
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(line) => {
                    if let Some(list) = line.split("SOURCES ").nth(1) {
                        sources = list.split_whitespace().map(str::to_owned).collect();
                    }
                    if line.contains("AT_PUBLISH ") {
                        at_publish = true;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = child.kill_and_reap();
                    panic!("child stdout closed before the manifest checkpoint");
                }
            }
        }
        // Prove a merge publication: checkpoint manifest omits recorded sources, dirs still there.
        assert!(!sources.is_empty(), "child recorded no source segments");
        let at_kill_raw = fs::read_to_string(dir.0.join("manifest.json")).unwrap();
        let at_kill: serde_json::Value = serde_json::from_str(&at_kill_raw).unwrap();
        let named: std::collections::BTreeSet<String> = at_kill["segments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|seg| seg["name"].as_str().unwrap().to_owned())
            .collect();
        for src in &sources {
            assert!(!named.contains(src), "checkpoint manifest still names source {src}");
            assert!(dir.0.join(src).is_dir(), "source {src} gone before kill");
        }
        let kill_status = child.kill_and_reap().expect("kill and reap child writer");
        assert!(
            was_forced_kill(kill_status),
            "child exit is not the parent's kill (it may have failed on its own): {kill_status}"
        );
        loop {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(line) => assert!(
                    !line.contains("COMPACT_RETURNED_WITHOUT_CHECKPOINT"),
                    "child finished without reaching the checkpoint: {line}"
                ),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("timed out draining child output to EOF after kill")
                }
            }
        }

        let eng = TalonEngine::open(&dir.0).unwrap();
        let want: [Option<u32>; 10] =
            [Some(2), Some(2), Some(2), Some(3), Some(2), Some(2), Some(1), None, None, Some(1)];
        for (id, want) in want.iter().enumerate() {
            assert_eq!(year(&eng, id as u64), *want, "document {id} after kill at checkpoint");
        }
        let mut hit_ids: Vec<u64> =
            eng.search_parsed("q", 100).unwrap().hits.iter().map(|h| h.id).collect();
        hit_ids.sort_unstable();
        assert_eq!(hit_ids, [0, 1, 2, 3, 4, 5, 6, 9], "search hits after kill at checkpoint");
        // The merged-away source segments are reclaimed on open; what remains on disk is
        // exactly what the manifest names.
        let on_disk: std::collections::BTreeSet<String> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| {
                name.strip_prefix("seg_").is_some_and(|n| n.parse::<u64>().is_ok())
                    && dir.0.join(name).is_dir()
            })
            .collect();
        assert_eq!(on_disk, named, "on-disk segments after kill at checkpoint");
        for src in &sources {
            assert!(!dir.0.join(src).exists(), "merged-away source {src} not reclaimed on reopen");
        }
        // The reopened index still accepts writes across the same boundaries.
        eng.upsert_live(doc(3, 9)).unwrap();
        eng.flush_l0(1).unwrap();
        drop(eng);
        let eng = TalonEngine::open(&dir.0).unwrap();
        assert_eq!(year(&eng, 3), Some(9), "probe write after reopen");
    }

    fn copy_index(from: &Path, to: &Path) {
        fs::create_dir(to).unwrap();
        for f in fs::read_dir(from).unwrap().map(Result::unwrap) {
            let dst = to.join(f.file_name());
            if f.file_type().unwrap().is_dir() {
                copy_index(&f.path(), &dst);
            } else if f.file_name() != "writer.lock" {
                fs::copy(f.path(), dst).unwrap();
            }
        }
    }
}
