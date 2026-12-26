//! What a leader does for copies of its index on other servers: it says which files the index has now,
//! with their checksums, and keeps those that a copy is fetching for a while after a merge or a flush
//! has replaced them.
//!
//! Copies only read, and nothing here waits for one. Without a copy, a commit takes one free lock.

use crate::mapping::xxh64;
use crate::memtable::{whole_frames, WAL_FRAME_HEAD};
use crate::schema::IndexSchema;
use crate::segment::{remove_segment_dir, SEGMENT_FILES};
use crate::{is_segment_name, log_path, EngineCore, EngineSnapshot, ManifestSegment};
use parking_lot::{Condvar, Mutex};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{fence, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Raise it with every change after which an earlier version cannot read a file of an index, or this
/// file's types. A copy refuses a leader with another number.
pub const COPY_FORMAT: u32 = 1;

/// Files are kept this long after a copy has last asked for one. Longer than a copy may take for one
/// answer.
pub const KEEP_FOR: Duration = Duration::from_secs(120);
/// Replaced files that are kept may take this much, or as much as the index if that is more.
const KEEP_BYTES: u64 = if cfg!(test) { 64 * 1024 } else { 1 << 30 };
const MAX_COPIES: usize = 256;
/// More than an index of a billion documents has, whose large segments have 400,000. A copy makes a
/// directory for each before it fetches the first file.
const MAX_SEGMENTS: usize = 4096;
const SUM_BLOCK: usize = 1 << 20;
/// More than any log grows to. A copy reads a log into memory.
const MAX_LOG_BYTES: u64 = 4 << 30;
/// More than one document takes, which has to fit into a request of 64 MiB. A copy keeps an entry in
/// memory until it is whole.
const MAX_ENTRY_BYTES: usize = if cfg!(test) { 1 << 20 } else { 512 << 20 };

/// A file, its size and its [`file_sum`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyFile {
    pub name: String,
    pub size: u64,
    pub sum: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopySegment {
    pub name: String,
    /// The names have no directory.
    pub files: Vec<CopyFile>,
    /// Which of its documents are deleted.
    pub deleted: Option<CopyFile>,
}

/// An index at one moment. Together with the first `log_len` bytes of the log, the files hold every
/// document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopyState {
    /// Only tells whether the leader has moved on. It starts again when an index is built again.
    pub generation: u64,
    pub schema: IndexSchema,
    pub segments: Vec<CopySegment>,
    pub avgdl: [f32; 3],
    /// A new random number for every log, also when a leader opens the index again, or when documents
    /// come in without the log. Two logs with the same number start with the same bytes.
    pub log: u64,
    pub log_len: u64,
}

fn untrusted(what: impl std::fmt::Display) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, format!("the leader sent {what}"))
}

impl CopyState {
    /// Refuses what no index has. A copy calls it before it uses any of this.
    pub(crate) fn check(&self) -> io::Result<()> {
        let mut seen = FxHashSet::default();
        if self.segments.len() > MAX_SEGMENTS {
            return Err(untrusted(format_args!("{} segments", self.segments.len())));
        }
        for s in &self.segments {
            if !is_segment_name(&s.name) || !seen.insert(&s.name) {
                return Err(untrusted(format_args!("a segment named {:?}", short(&s.name))));
            }
            for (i, f) in s.files.iter().enumerate() {
                let known = SEGMENT_FILES.contains(&f.name.as_str());
                if !known || s.files[..i].iter().any(|g| g.name == f.name) {
                    return Err(untrusted(format_args!("a file named {:?}", short(&f.name))));
                }
            }
            if !s.files.iter().any(|f| f.name == "meta.json") {
                return Err(untrusted("a segment without meta.json"));
            }
            if let Some(d) = &s.deleted {
                if !is_tombstone_name(&d.name) {
                    return Err(untrusted(format_args!("a file named {:?}", short(&d.name))));
                }
            }
        }
        if self.log_len > MAX_LOG_BYTES {
            return Err(untrusted(format_args!("a log of {} bytes", self.log_len)));
        }
        if self.bytes().is_none() {
            return Err(untrusted("sizes that add up to more than any disk has"));
        }
        if !self.avgdl.iter().all(|a| a.is_finite() && *a >= 0.0) {
            return Err(untrusted("an average length that is no length"));
        }
        self.schema.validate().map_err(untrusted)
    }

    fn files(&self) -> impl Iterator<Item = &CopyFile> {
        self.segments.iter().flat_map(|s| s.files.iter().chain(&s.deleted))
    }

    /// What the files take on disk, or `None` for a sum past any number.
    pub fn bytes(&self) -> Option<u64> {
        self.files().map(|f| f.size).try_fold(self.log_len, u64::checked_add)
    }
}

/// The start of a text that may be long.
fn short(s: &str) -> String {
    s.chars().take(80).collect()
}

fn is_tombstone_name(name: &str) -> bool {
    name.starts_with("tomb_") && !name.contains(".tmp") && crate::is_index_file(name)
}

/// The size of a file, and an XXH64 of the XXH64s of its blocks of 1 MiB. It finds damage and tells
/// files apart. It does not stand up to someone who makes two files with the same sum on purpose.
pub(crate) fn file_sum(path: &Path) -> io::Result<(u64, u64)> {
    let mut file = File::open(path)?;
    let mut block = vec![0; file.metadata()?.len().clamp(1, SUM_BLOCK as u64) as usize];
    let (mut size, mut sums) = (0, Vec::new());
    loop {
        let mut n = 0;
        while n < block.len() {
            match file.read(&mut block[n..]) {
                Ok(0) => break,
                Ok(more) => n += more,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if n == 0 {
            return Ok((size, xxh64(&sums)));
        }
        size += n as u64;
        sums.extend(xxh64(&block[..n]).to_le_bytes());
    }
}

/// The files of a segment, with their sums.
pub(crate) fn segment_sums(dir: &Path) -> io::Result<Vec<CopyFile>> {
    let mut files = Vec::with_capacity(SEGMENT_FILES.len());
    for name in SEGMENT_FILES {
        match file_sum(&dir.join(name)) {
            Ok((size, sum)) => files.push(CopyFile { name: (*name).to_owned(), size, sum }),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(files)
}

/// Fills `buf` from `offset` on, without moving a position that others may use.
fn read_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(file, buf, offset);
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, offset);
        match n {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Files that a commit has replaced.
pub(crate) struct Replaced {
    /// The generation without them.
    generation: u64,
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
    bytes: u64,
}

impl Replaced {
    fn remove(self) {
        for f in self.files {
            let _ = fs::remove_file(f);
        }
        for d in self.dirs {
            remove_segment_dir(&d);
        }
    }
}

fn size_of(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |m| m.len())
}

/// The log of one state. The open file outlives the flush that replaces it.
#[derive(Clone)]
struct Log {
    id: u64,
    file: Arc<File>,
}

/// The state that a copy is fetching.
struct Kept {
    generation: u64,
    bytes: u64,
    log: Log,
    log_len: u64,
}

struct Holder {
    /// A number that the copy has chosen.
    id: u64,
    seen: Instant,
    kept: Option<Kept>,
}

#[derive(Default)]
struct State {
    holders: Vec<Holder>,
    replaced: Vec<Replaced>,
    log: Option<Log>,
    /// Of files that are part of the index, by the name of the segment or file. Names are not used
    /// again while the index is open.
    sums: FxHashMap<String, Vec<CopyFile>>,
}

impl State {
    fn kept(&self) -> impl Iterator<Item = &Kept> {
        self.holders.iter().filter_map(|h| h.kept.as_ref())
    }

    /// What is kept on disk only for copies. A log that was replaced is there with all it got until then,
    /// however much of it a copy has asked for.
    fn kept_bytes(&self) -> u64 {
        let now = self.log.as_ref().map(|l| l.id);
        let mut logs: Vec<&Log> =
            self.kept().map(|k| &k.log).filter(|l| Some(l.id) != now).collect();
        logs.sort_unstable_by_key(|l| l.id);
        logs.dedup_by_key(|l| l.id);
        let logs = logs.iter().map(|l| l.file.metadata().map_or(0, |m| m.len()));
        self.replaced.iter().map(|r| r.bytes).chain(logs).sum()
    }

    /// Drops the states of the slowest copies while too much is kept, and returns what nobody needs any
    /// more.
    fn free(&mut self) -> Vec<Replaced> {
        loop {
            let oldest = self.kept().map(|k| k.generation).min();
            let (gone, still) = std::mem::take(&mut self.replaced)
                .into_iter()
                .partition(|r| oldest.is_none_or(|o| r.generation <= o));
            self.replaced = still;
            let limit = self.kept().map(|k| k.bytes).max().unwrap_or(0).max(KEEP_BYTES);
            let Some(oldest) = oldest.filter(|_| self.kept_bytes() > limit) else {
                return gone;
            };
            // Their files go back, and the next round lets them go.
            self.replaced.extend(gone);
            for h in &mut self.holders {
                h.kept.take_if(|k| k.generation == oldest);
            }
        }
    }

    fn holder(&mut self, id: u64) -> io::Result<&mut Holder> {
        let at = match self.holders.iter().position(|h| h.id == id) {
            Some(at) => at,
            None if self.holders.len() >= MAX_COPIES => {
                return Err(io::Error::other(format!("{MAX_COPIES} copies follow this index")));
            }
            None => {
                self.holders.push(Holder { id, seen: Instant::now(), kept: None });
                self.holders.len() - 1
            }
        };
        self.holders[at].seen = Instant::now();
        Ok(&mut self.holders[at])
    }
}

/// The copies of an index. Lock order: `write_lock`, then `state`.
#[derive(Default)]
pub(crate) struct Copies {
    state: Mutex<State>,
    /// Threads that wait for `changed`.
    waiting: AtomicUsize,
    turn: Mutex<()>,
    changed: Condvar,
}

impl Copies {
    /// Deletes what a commit has replaced, now or once no copy needs it. The snapshot without these files
    /// is in place, so a copy that asks from now on does not get them. `log` is the one that goes on.
    pub(crate) fn discard(
        &self,
        generation: u64,
        log: u64,
        files: Vec<PathBuf>,
        dirs: Vec<PathBuf>,
    ) {
        let mut replaced = Replaced { generation, files, dirs, bytes: 0 };
        let mut state = self.state.lock();
        state.log.take_if(|l| l.id != log);
        if state.kept().next().is_none() {
            drop(state);
            return replaced.remove();
        }
        let in_dirs = replaced.dirs.iter().flat_map(|d| SEGMENT_FILES.iter().map(|f| d.join(f)));
        replaced.bytes = replaced.files.iter().cloned().chain(in_dirs).map(|p| size_of(&p)).sum();
        state.replaced.push(replaced);
        let gone = state.free();
        drop(state);
        gone.into_iter().for_each(Replaced::remove);
    }

    /// Wakes the copies that wait for a write. Costs a write nothing while none does.
    pub(crate) fn news(&self) {
        // With the one in `wait`: either this sees the thread, or that sees the new snapshot.
        fence(Ordering::SeqCst);
        if self.waiting.load(Ordering::Relaxed) > 0 {
            drop(self.turn.lock());
            self.changed.notify_all();
        }
    }
}

/// How far a leader's index is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyPosition {
    pub generation: u64,
    pub log: u64,
    pub log_len: u64,
}

impl EngineCore {
    /// The index as it is now. Its files stay for the copy `holder` until that asks for a newer state,
    /// calls `copy_done`, has not asked for anything for [`KEEP_FOR`], or too much would be kept. `None`
    /// when reading all files for their sums takes longer than `at_most`: ask again, and it goes on.
    pub fn copy_state(&self, holder: u64, at_most: Duration) -> io::Result<Option<CopyState>> {
        let started = Instant::now();
        let (mut out, entries) = self.hold_state(holder)?;
        let mut names = FxHashSet::default();
        for ManifestSegment { name, tombstone_file } in &entries {
            names.extend([name.as_str()]);
            names.extend(tombstone_file.as_deref());
        }
        self.copies.state.lock().sums.retain(|n, _| names.contains(n.as_str()));
        let sums = |name: &str| -> io::Result<Option<Vec<CopyFile>>> {
            if let Some(known) = self.copies.state.lock().sums.get(name) {
                return Ok(Some(known.clone()));
            }
            if started.elapsed() > at_most {
                return Ok(None);
            }
            let path = self.root_dir.join(name);
            let sums = if is_segment_name(name) {
                segment_sums(&path)?
            } else {
                let (size, sum) = file_sum(&path)?;
                vec![CopyFile { name: name.to_owned(), size, sum }]
            };
            self.copies.state.lock().sums.insert(name.to_owned(), sums.clone());
            Ok(Some(sums))
        };
        for ManifestSegment { name, tombstone_file } in &entries {
            let Some(files) = sums(name)? else { return Ok(None) };
            let deleted = match tombstone_file {
                None => None,
                Some(t) => match sums(t)? {
                    None => return Ok(None),
                    Some(mut one) => one.pop(),
                },
            };
            out.segments.push(CopySegment { name: name.clone(), files, deleted });
        }
        let mut state = self.copies.state.lock();
        if let Some(kept) = &mut state.holder(holder)?.kept {
            kept.bytes = out.bytes().unwrap_or(u64::MAX);
        }
        Ok(Some(out))
    }

    /// The state without its segments, whose names and tombstone files come beside it.
    fn hold_state(&self, holder: u64) -> io::Result<(CopyState, Vec<ManifestSegment>)> {
        for _ in 0..400 {
            self.ensure_writable()?;
            let mut state = self.copies.state.lock();
            // Read with the lock held: a commit after this finds that its files are needed.
            let s = self.snap.load_full();
            if let Some(log) = self.open_copy_log(&mut state, &s)? {
                let id = log.id;
                let generation = s.generation;
                state.holder(holder)?.kept =
                    Some(Kept { generation, bytes: 0, log, log_len: s.wal_offset });
                let gone = state.free();
                drop(state);
                gone.into_iter().for_each(Replaced::remove);
                let out = CopyState {
                    generation,
                    schema: self.schema.clone(),
                    segments: Vec::with_capacity(s.segments.len()),
                    avgdl: s.l0.wal_avgdl(),
                    log: id,
                    log_len: s.wal_offset,
                };
                return Ok((out, s.manifest_segments.clone()));
            }
            drop(state);
            // A commit has replaced the manifest and is about to publish the snapshot.
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(io::Error::new(ErrorKind::WouldBlock, "the index kept changing"))
    }

    /// The log of `s`, or `None` when another may already have its name.
    fn open_copy_log(&self, state: &mut State, s: &EngineSnapshot) -> io::Result<Option<Log>> {
        let id = s.l0.log_id();
        if let Some(log) = state.log.as_ref().filter(|l| l.id == id) {
            return Ok(Some(log.clone()));
        }
        let file = File::open(log_path(&self.root_dir, s.generation))?;
        // The writer replaces the manifest first.
        if Self::read_manifest(&self.root_dir)?.generation != s.generation {
            return Ok(None);
        }
        let log = Log { id, file: Arc::new(file) };
        state.log = Some(log.clone());
        Ok(Some(log))
    }

    /// Adds up to `most` bytes of a file from [`copy_state`](Self::copy_state) to `out`. `NotFound` when
    /// it is no longer kept, and for any other name.
    pub fn copy_file(
        &self,
        holder: u64,
        name: &str,
        from: u64,
        most: usize,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        let is_known =
            is_tombstone_name(name) || name.contains('/') && crate::is_file_of_index(name);
        if !is_known {
            return Err(ErrorKind::NotFound.into());
        }
        self.copies.state.lock().holder(holder)?;
        let file = File::open(self.root_dir.join(name))?;
        let left = file.metadata()?.len().saturating_sub(from);
        read_part(&file, from, left.min(most as u64) as usize, out)
    }

    /// Adds up to `most` bytes of a log to `out`. Returns how long that log is and where the leader is
    /// now, or `None` for the length when the log is gone.
    pub fn copy_log(
        &self,
        holder: u64,
        log: u64,
        from: u64,
        most: usize,
        out: &mut Vec<u8>,
    ) -> io::Result<(Option<u64>, CopyPosition)> {
        let mut state = self.copies.state.lock();
        state.holder(holder)?;
        let s = self.snap.load_full();
        let now =
            CopyPosition { generation: s.generation, log: s.l0.log_id(), log_len: s.wal_offset };
        let found = if log == now.log {
            self.open_copy_log(&mut state, &s)?.map(|l| (l.file, now.log_len))
        } else {
            let kept = state.holder(holder)?.kept.as_ref().filter(|k| k.log.id == log);
            kept.map(|k| (Arc::clone(&k.log.file), k.log_len))
        };
        drop(state);
        let Some((file, len)) = found else {
            return Ok((None, now));
        };
        let left = len.saturating_sub(from);
        read_part(&file, from, left.min(most as u64) as usize, out)?;
        Ok((Some(len), now))
    }

    /// The copy has all that it asked for.
    pub fn copy_done(&self, holder: u64) -> io::Result<()> {
        let mut state = self.copies.state.lock();
        state.holder(holder)?.kept = None;
        let gone = state.free();
        drop(state);
        gone.into_iter().for_each(Replaced::remove);
        Ok(())
    }

    pub fn copy_position(&self) -> CopyPosition {
        let s = self.snap.load();
        CopyPosition { generation: s.generation, log: s.l0.log_id(), log_len: s.wal_offset }
    }

    /// Returns once the index is somewhere else than at `seen`, or was closed, or at `until`.
    pub fn wait_for_news(&self, seen: CopyPosition, until: Instant) {
        self.copies.waiting.fetch_add(1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        let mut turn = self.copies.turn.lock();
        while self.copy_position() == seen && !self.maintenance.is_closing() {
            if self.copies.changed.wait_until(&mut turn, until).timed_out() {
                break;
            }
        }
        drop(turn);
        self.copies.waiting.fetch_sub(1, Ordering::Relaxed);
    }

    /// Lets go of what is kept for copies that no longer ask. Call it every few seconds.
    pub fn forget_idle_copies(&self, idle: Duration) {
        let mut state = self.copies.state.lock();
        state.holders.retain(|h| h.seen.elapsed() < idle);
        let now = self.snap.load().l0.log_id();
        // Or the disk could not have the space of a log that a flush has replaced.
        state.log.take_if(|l| l.id != now);
        let gone = state.free();
        drop(state);
        gone.into_iter().for_each(Replaced::remove);
    }

    #[cfg(test)]
    pub(crate) fn copies_forget_sums(&self) {
        self.copies.state.lock().sums.clear();
    }

    /// How many copies follow this index, and how many bytes of replaced files are kept for them.
    pub fn copies(&self) -> (usize, u64) {
        let state = self.copies.state.lock();
        (state.holders.len(), state.kept_bytes())
    }
}

fn read_part(file: &File, from: u64, n: usize, out: &mut Vec<u8>) -> io::Result<()> {
    let start = out.len();
    out.resize(start + n, 0);
    read_at(file, &mut out[start..], from)
}

/// Bytes of a log that arrive in parts, and how much of them is whole.
#[derive(Default)]
pub(crate) struct Frames {
    start: Vec<u8>,
    /// All bytes that were added.
    added: u64,
}

impl Frames {
    /// Adds a part, and gives `write` all the whole frames.
    pub(crate) fn add(
        &mut self,
        part: &[u8],
        write: impl FnOnce(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        self.added += part.len() as u64;
        self.start.extend_from_slice(part);
        let whole = whole_frames(&self.start);
        if whole > 0 {
            write(&self.start[..whole])?;
            self.start.drain(..whole);
        }
        if self.added > MAX_LOG_BYTES {
            return Err(untrusted("a log without an end"));
        }
        // Would be gone if it was whole and right. Waiting for more would not help.
        if let Some(len) = self.start.first_chunk().map(|n| u32::from_le_bytes(*n) as usize) {
            if len > MAX_ENTRY_BYTES || self.start.len() >= WAL_FRAME_HEAD + len {
                return Err(untrusted("a damaged log"));
            }
        }
        Ok(())
    }

    /// The start of a frame that is not whole yet.
    pub(crate) fn left(&self) -> usize {
        self.start.len()
    }

    pub(crate) fn clear(&mut self) {
        self.start = Vec::new();
    }
}
