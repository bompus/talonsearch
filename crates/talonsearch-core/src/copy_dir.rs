//! The directory of a copy of another server's index.
//!
//! Live readers open it like any other: a manifest, segments, a log and `state.shm`. [`CopyDir`] is
//! what a writer is elsewhere. It holds the writer's lock, but takes no documents, only files and log
//! bytes that the leader has.
//!
//! Generations and segments have numbers of their own here, never the leader's. So an index that the
//! leader has built again, restored or reopened after a power cut is the next generation like any
//! other, and two segments of the leader that have had the same name cannot be mixed up. What is here
//! already is found by its checksums.
//!
//! A new state changes three things: segments, deletions and log. The manifest names the first two, and
//! its generation is in the name of the log (`log_path`), so one rename replaces all of them. Stopping
//! at any point leaves the state before or after it.

use crate::checked::{whole_files, Damaged};
use crate::copies::{file_sum, segment_sums, CopyFile, CopySegment, CopyState, Frames};
use crate::freeze::create_private_dir;
use crate::memtable::{sync_log, whole_writes};
use crate::segment::{looks_like_segment_dir, remove_segment_dir, reserve_segment, MmapSegment};
use crate::shm::ShmWriter;
use crate::{
    delete_index, foreign_file, is_index_file, is_segment_name, load_tombstone_file, log_path,
    sync_dir, EngineCore, EngineManifest, IndexSchema, ManifestSegment,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Gives the log of a copy the name that a writer uses, when the directory of a copy is opened to write
/// to it. The caller holds the writer's lock.
pub(crate) fn take_over(root: &Path) -> io::Result<()> {
    let own = own_log(root, EngineCore::read_manifest(root)?.generation);
    remove_logs_of_copies(root, &own)?;
    // Not `log_path`, for which a log that cannot be looked at is none.
    if own.try_exists()? {
        fs::rename(own, root.join("l0.wal"))?;
    }
    Ok(())
}

/// The log of a copy with this generation.
fn own_log(root: &Path, generation: u64) -> PathBuf {
    root.join(format!("l0_{generation}.wal"))
}

/// Deletes the logs that are named after a generation, except `keep`. One that a copy had only begun
/// would be taken for the log of the index as soon as that reaches its generation.
pub(crate) fn remove_logs_of_copies(root: &Path, keep: &Path) -> io::Result<()> {
    for f in fs::read_dir(root)? {
        let f = f?;
        let name = f.file_name();
        if name.to_str().is_some_and(|n| n.starts_with("l0_") && is_index_file(n)) {
            let path = f.path();
            if path != keep {
                remove_if_there(&path)?;
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
thread_local! {
    static NO_CHOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Gives `new` the group of `old`.
#[cfg(unix)]
fn take_group(new: &Path, old: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::{chown, MetadataExt};
    if fs::metadata(new)?.gid() == old.gid() {
        return Ok(());
    }
    #[cfg(test)]
    if NO_CHOWN.get() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    chown(new, None, Some(old.gid()))
}

/// Lets what is made in a new folder have the group that it would have in the old one. The folder stays
/// closed to that group.
#[cfg(unix)]
fn prepare_group(new: &Path, old: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    const FILES_GET_THE_GROUP: u32 = 0o2000;
    let old = fs::metadata(old)?;
    take_group(new, &old)?;
    let passed_on = old.permissions().mode() & FILES_GET_THE_GROUP;
    fs::set_permissions(new, fs::Permissions::from_mode(0o700 | passed_on))
}

#[cfg(not(unix))]
fn prepare_group(_: &Path, _: &Path) -> io::Result<()> {
    Ok(())
}

/// Opens `new` to those that can enter `old`. The rights of a folder are for its group, so without the same
/// group it stays closed.
#[cfg(unix)]
fn take_rights(new: &Path, old: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let was = fs::metadata(old)?;
    if let Err(e) = take_group(new, &was) {
        crate::log!(
            "talonsearch: only the user of this program can open {} now, as its new folder could not get the group {} of the old one: {e}. Give it the group and the rights by hand",
            old.display(),
            was.gid()
        );
        return Ok(());
    }
    fs::set_permissions(new, was.permissions())
}

/// Waits until the files of a segment are on disk. All at once, as the disk then waits once for many.
fn sync_files(dir: &Path, files: &[CopyFile]) -> io::Result<()> {
    #[cfg(all(test, unix))]
    crate::maintenance::tests::fail_this_fsync(&File::open(dir.join("meta.json"))?)?;
    let sync = |f: &CopyFile| File::options().write(true).open(dir.join(&f.name))?.sync_data();
    std::thread::scope(|s| {
        let start = |f| std::thread::Builder::new().spawn_scoped(s, move || sync(f));
        let all: Vec<_> = files.iter().map(|f| (f, start(f))).collect();
        all.into_iter().try_for_each(|(f, one)| match one {
            Ok(one) => {
                one.join().unwrap_or_else(|_| Err(io::Error::other("a file could not be synced")))
            }
            // There is no thread for it.
            Err(_) => sync(f),
        })
    })?;
    sync_dir(dir)
}

/// Refuses a segment with a file that was damaged at the leader: its checksum is right for what was sent, but
/// not for what was once written. Segments of earlier versions do not say what that was.
fn is_as_written(dir: &Path, sent: &CopySegment) -> io::Result<()> {
    for (name, size, sum) in whole_files(dir)?.into_iter().flatten() {
        if !sent.files.iter().any(|f| f.name == name && (f.size, f.sum) == (size, sum)) {
            let why = format!("{}/{name} is damaged at the leader", sent.name);
            return Err(Damaged::new(why).into());
        }
    }
    Ok(())
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// A log that grows by what the leader sends.
struct CopyLog {
    /// The leader's number for it, or `None` when it was here before this process.
    id: Option<u64>,
    file: File,
    /// Whole frames in the file. The last ones can be of a write whose end has not arrived.
    len: u64,
    frames: Frames,
}

impl CopyLog {
    /// Goes on after the first `len` bytes of `path`.
    fn open(path: &Path, id: Option<u64>, len: u64) -> io::Result<Self> {
        let mut file = OpenOptions::new().create(true).write(true).truncate(false).open(path)?;
        file.set_len(len)?;
        file.seek(SeekFrom::Start(len))?;
        Ok(Self { id, file, len, frames: Frames::default() })
    }

    /// How many bytes of the leader's log have arrived.
    fn received(&self) -> u64 {
        self.len + self.frames.left() as u64
    }

    /// Writes the whole frames, or on an error leaves the file as it was.
    fn add(&mut self, part: &[u8]) -> io::Result<()> {
        let (file, len) = (&mut self.file, &mut self.len);
        let added = self.frames.add(part, |whole| {
            file.write_all(whole)?;
            *len += whole.len() as u64;
            Ok(())
        });
        if added.is_err() {
            self.undo()?;
        }
        added
    }

    /// Forgets the start of a frame, and what a failed write may have left.
    fn undo(&mut self) -> io::Result<()> {
        self.frames.clear();
        self.file.set_len(self.len)?;
        self.file.seek(SeekFrom::Start(self.len)).map(drop)
    }

    /// Whether everything up to `len` is here and whole.
    fn is_whole(&mut self, len: u64) -> io::Result<()> {
        if self.len == len && self.frames.left() == 0 {
            return Ok(());
        }
        self.undo()?;
        Err(io::Error::new(ErrorKind::InvalidData, "the log arrived damaged"))
    }
}

/// A file that has to come from the leader.
#[derive(Debug, Clone)]
pub struct Fetch {
    /// Its name at the leader, relative to the index.
    pub name: String,
    pub size: u64,
    sum: u64,
    /// Made only of names that this program knows, never of one that was sent.
    path: PathBuf,
}

impl Fetch {
    /// How much of it is here already, from an attempt that was cut off.
    pub fn received(&self) -> u64 {
        fs::metadata(&self.path).map_or(0, |m| m.len())
    }

    /// Opens the file to write the rest of it.
    pub fn open(&self) -> io::Result<File> {
        OpenOptions::new().create(true).append(true).open(&self.path)
    }

    /// Checks the whole file. A damaged one is deleted.
    pub fn finish(&self) -> io::Result<()> {
        if file_sum(&self.path)? == (self.size, self.sum) {
            return Ok(());
        }
        fs::remove_file(&self.path)?;
        Err(io::Error::new(ErrorKind::InvalidData, format!("{} arrived damaged", self.name)))
    }
}

/// How to get from what is here to a state of the leader.
pub struct CopyPlan {
    state: CopyState,
    entries: Vec<ManifestSegment>,
    /// The files that are not here yet.
    pub missing: Vec<Fetch>,
    /// The new log, or `None` while the one that is here goes on.
    log: Option<CopyLog>,
}

impl std::fmt::Debug for CopyPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CopyPlan").field("missing", &self.missing).finish_non_exhaustive()
    }
}

impl CopyPlan {
    pub const fn state(&self) -> &CopyState {
        &self.state
    }

    /// Bytes that still have to come, the log included.
    pub fn bytes_missing(&self) -> u64 {
        let files = self.missing.iter().map(|f| f.size.saturating_sub(f.received()));
        files.fold(self.log_missing().map_or(0, |(_, n)| n), u64::saturating_add)
    }

    /// Where the new log goes on and how many bytes are missing, or `None` when it is all here.
    pub fn log_missing(&self) -> Option<(u64, u64)> {
        let received = self.log.as_ref()?.received();
        let left = self.state.log_len.saturating_sub(received);
        (left > 0).then_some((received, left))
    }

    pub fn add_log(&mut self, part: &[u8]) -> io::Result<()> {
        self.log.as_mut().map_or(Ok(()), |log| log.add(part))
    }

    /// Whether the log that is here goes on. It must be published as far as that of the new state before
    /// `finish`.
    pub const fn keeps_log(&self) -> bool {
        self.log.is_none()
    }
}

/// A copy's directory, open to change it.
pub struct CopyDir {
    root: PathBuf,
    /// Keeps out writers and other copies.
    _lock: File,
    /// `None` until there is a first state.
    shm: Option<ShmWriter>,
    /// 0 until there is a first state.
    generation: u64,
    entries: Vec<ManifestSegment>,
    next_seg_id: AtomicU64,
    log: Option<CopyLog>,
    /// How much of the log readers may use.
    published: u64,
    /// The checksums of segments that are here.
    sums: FxHashMap<String, Vec<CopyFile>>,
    /// A manifest may be on disk that the fields above do not know. Nothing may be deleted, planned or
    /// published before `load` has read it.
    unsure: bool,
}

impl std::fmt::Debug for CopyDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CopyDir").field("root", &self.root).finish_non_exhaustive()
    }
}

impl CopyDir {
    /// Opens a directory that has a copy or an index, or makes an empty one. What it has can be read as
    /// soon as this returns, however long ago the leader was seen.
    pub fn open(root: &Path) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        // Before anything in it is deleted.
        if let Some(file) = foreign_file(root, true)? {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!("{} is not part of an index; move it away", file.display()),
            ));
        }
        let lock = EngineCore::acquire_writer_lock(root)?;
        let mut dir = Self {
            root: root.to_path_buf(),
            _lock: lock,
            shm: None,
            generation: 0,
            entries: Vec::new(),
            next_seg_id: AtomicU64::new(1),
            log: None,
            published: 0,
            sums: FxHashMap::default(),
            unsure: true,
        };
        dir.load()?;
        Ok(dir)
    }

    /// The same for a copy that will take the place of the one in `old`. Only this user can enter it until
    /// `move_to`, as the one that it replaces may be closed to others.
    pub fn open_private(root: &Path, old: &Path) -> io::Result<Self> {
        match create_private_dir(root) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
            // Again with `move_to`, which says it when this does not work.
            Ok(()) => drop(prepare_group(root, old)),
            Err(_) => {}
        }
        Self::open(root)
    }

    /// Takes up what is on disk, unless that is known.
    fn load(&mut self) -> io::Result<()> {
        if !self.unsure {
            return Ok(());
        }
        let manifest = match EngineCore::read_manifest(&self.root) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.unsure = false;
                return Ok(());
            }
            m => m?,
        };
        let path = log_path(&self.root, manifest.generation);
        let raw = match fs::read(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            raw => raw?,
        };
        // Also what was not published yet: each whole write is one that the leader had.
        let len = whole_writes(&raw) as u64;
        drop(raw);
        self.log = Some(CopyLog::open(&path, None, len)?);
        // The rename may not have reached the disk yet, and what it replaced is about to go.
        sync_dir(&self.root)?;
        self.shm = Some(ShmWriter::open_or_create(
            &self.root.join("state.shm"),
            manifest.generation,
            len,
        )?);
        self.published = len;
        self.generation = manifest.generation;
        self.next_seg_id = AtomicU64::new(
            manifest.effective_next_seg_id().max(self.next_seg_id.load(Ordering::Relaxed)),
        );
        self.entries = manifest.segments;
        self.unsure = false;
        Ok(())
    }

    /// Whether there is anything to search.
    pub const fn has_state(&self) -> bool {
        self.generation > 0
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn schema(&self) -> io::Result<IndexSchema> {
        EngineCore::read_schema(&self.root)
    }

    /// The leader's number of the log that is followed, and how much of it is here.
    pub fn log_position(&self) -> Option<(u64, u64)> {
        let log = self.log.as_ref().filter(|_| !self.unsure)?;
        Some((log.id?, log.received()))
    }

    /// How much of the log readers may use.
    pub const fn published(&self) -> u64 {
        self.published
    }

    /// Adds bytes of the log. Readers do not see them before `publish`.
    pub fn add_log(&mut self, part: &[u8]) -> io::Result<()> {
        self.log.as_mut().map_or(Ok(()), |log| log.add(part))
    }

    /// Lets readers use the log up to `len`, where a write of the leader ends.
    pub fn publish(&mut self, len: u64) -> io::Result<()> {
        if let (Some(log), Some(shm)) = (&mut self.log, &self.shm) {
            log.is_whole(len)?;
            shm.publish_wal_offset(len);
            self.published = len;
        }
        Ok(())
    }

    fn sums_of(&mut self, name: &str) -> io::Result<&[CopyFile]> {
        if !self.sums.contains_key(name) {
            let sums = segment_sums(&self.root.join(name))?;
            self.sums.insert(name.to_owned(), sums);
        }
        Ok(&self.sums[name])
    }

    /// The segments among `here` that no reader uses, by their `meta.json`. It is fetched first, and so
    /// tells what an unfinished segment is going to be.
    fn unfinished(&self, here: &[String]) -> FxHashMap<(u64, u64), Vec<String>> {
        let mut found: FxHashMap<_, Vec<String>> = FxHashMap::default();
        for name in here.iter().filter(|n| !self.is_used(n)) {
            if let Ok(meta) = file_sum(&self.root.join(name).join("meta.json")) {
                found.entry(meta).or_default().push(name.clone());
            }
        }
        found
    }

    /// Whether readers use the segment.
    fn is_used(&self, name: &str) -> bool {
        self.entries.iter().any(|e| e.name == name)
    }

    /// Finds a segment that readers use already. Reads only files of the right size.
    fn find_used(&mut self, files: &[CopyFile], here: &[String]) -> io::Result<Option<String>> {
        for name in here {
            let dir = self.root.join(name);
            let has_size =
                |f: &CopyFile| fs::metadata(dir.join(&f.name)).is_ok_and(|m| m.len() == f.size);
            let may_be = match self.sums.get(name) {
                Some(known) => known == files,
                None => files.iter().all(has_size),
            };
            if self.is_used(name) && may_be && self.sums_of(name)? == files {
                return Ok(Some(name.clone()));
            }
        }
        Ok(None)
    }

    /// Whether a file has to be fetched. Deletes one that is another.
    fn is_missing(path: &Path, f: &CopyFile) -> io::Result<bool> {
        match fs::metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
            Ok(m) if m.len() < f.size => return Ok(true),
            Ok(m) if m.len() == f.size && file_sum(path)? == (f.size, f.sum) => return Ok(false),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        fs::remove_file(path)?;
        Ok(true)
    }

    /// Finds out what is missing for `state`. Nothing that readers use changes.
    pub fn plan(&mut self, state: CopyState) -> io::Result<CopyPlan> {
        state.check()?;
        self.load()?;
        let mut here = Vec::new();
        for e in fs::read_dir(&self.root)? {
            here.extend(e?.file_name().into_string().ok().filter(|n| is_segment_name(n)));
        }
        let mut unfinished = self.unfinished(&here);
        let mut entries = Vec::with_capacity(state.segments.len());
        let mut missing = Vec::new();
        for s in &state.segments {
            let mut found = self.find_used(&s.files, &here)?;
            if found.is_none() {
                let meta = s.files.iter().find(|f| f.name == "meta.json");
                found = meta.and_then(|m| unfinished.get_mut(&(m.size, m.sum))?.pop());
            }
            let name = match found {
                Some(name) => name,
                None => reserve_segment(&self.root, &self.next_seg_id)?,
            };
            here.retain(|n| *n != name);
            if !self.is_used(&name) {
                let dir = self.root.join(&name);
                // So that what a stopped copy leaves looks like a segment, whose last file is this one.
                OpenOptions::new().create(true).append(true).open(dir.join("postings.bin"))?;
                for file in fs::read_dir(&dir)? {
                    let file = file?;
                    if !s.files.iter().any(|f| file.file_name() == *f.name) {
                        fs::remove_file(file.path())?;
                    }
                }
                let mut files: Vec<&CopyFile> = s.files.iter().collect();
                files.sort_by_key(|f| f.name != "meta.json");
                for f in files {
                    let path = dir.join(&f.name);
                    if Self::is_missing(&path, f)? {
                        missing.push(Fetch {
                            name: format!("{}/{}", s.name, f.name),
                            size: f.size,
                            sum: f.sum,
                            path,
                        });
                    }
                }
            }
            let tombstone_file = match &s.deleted {
                None => None,
                Some(d) => {
                    let old = self.entries.iter().find(|e| e.name == name);
                    let old = old.and_then(|e| e.tombstone_file.clone());
                    let same = |t: &String| {
                        file_sum(&self.root.join(t)).is_ok_and(|s| s == (d.size, d.sum))
                    };
                    Some(old.filter(same).map_or_else(
                        || {
                            let new = format!("tomb_{}_{name}.roar", self.generation + 1);
                            let path = self.root.join(&new);
                            if Self::is_missing(&path, d)? {
                                let (size, sum) = (d.size, d.sum);
                                missing.push(Fetch { name: d.name.clone(), size, sum, path });
                            }
                            io::Result::Ok(new)
                        },
                        Ok,
                    )?)
                }
            };
            entries.push(ManifestSegment { name, tombstone_file });
        }
        // Of an earlier plan that was given up.
        for name in here.iter().filter(|n| !self.is_used(n)) {
            remove_segment_dir(&self.root.join(name));
        }
        let same_log = self.log.as_ref().is_some_and(|l| l.id == Some(state.log));
        let log = if same_log {
            None
        } else {
            let path = own_log(&self.root, self.generation + 1);
            // Not emptied: it can be a link to the log that readers use, from a `finish` that failed.
            remove_if_there(&path)?;
            Some(CopyLog::open(&path, Some(state.log), 0)?)
        };
        Ok(CopyPlan { state, entries, missing, log })
    }

    /// Puts the new state in place, once everything that was missing is here.
    ///
    /// A file whose sync fails is not used again. The system may have dropped what it could not write, and
    /// would say of the next sync that it worked.
    pub fn finish(&mut self, mut plan: CopyPlan) -> io::Result<()> {
        let generation = self.generation + 1;
        // Read as a reader will, so that a bad file is found while the old state is still there.
        for (entry, sent) in plan.entries.iter().zip(&plan.state.segments) {
            let dir = self.root.join(&entry.name);
            if !self.is_used(&entry.name) {
                sync_files(&dir, &sent.files).inspect_err(|_| remove_segment_dir(&dir))?;
                is_as_written(&dir, sent)?;
                MmapSegment::open(&dir).map_err(|e| {
                    let why = "a segment arrived whole but cannot be read, so the leader may run another version";
                    io::Error::new(e.kind(), format!("{why}: {e}"))
                })?;
                self.sums.insert(entry.name.clone(), sent.files.clone());
            }
            if let Some(name) = &entry.tombstone_file {
                load_tombstone_file(&self.root, Some(name))?;
                let path = self.root.join(name);
                let is_used = self.entries.iter().any(|e| e.tombstone_file.as_ref() == Some(name));
                if !is_used {
                    sync_log(&File::options().write(true).open(&path)?).inspect_err(|_| {
                        let _ = fs::remove_file(&path);
                    })?;
                }
            }
        }
        let path = own_log(&self.root, generation);
        let mut new_log = plan.log.take();
        let len = if let Some(log) = &mut new_log {
            log.is_whole(plan.state.log_len)?;
            sync_log(&log.file)?;
            log.len
        } else {
            // The log goes on, and both states share it. The deletions of the new one can be those of
            // writes up to here.
            if self.published < plan.state.log_len {
                return Err(io::Error::other("the log is not as far as the new state"));
            }
            // It has the new version of documents that the new state deletes.
            if let Err(e) = self.log.as_ref().map_or(Ok(()), |log| sync_log(&log.file)) {
                self.forget_log();
                return Err(e);
            }
            if let Some(log) = self.log.as_mut().filter(|l| l.received() > self.published) {
                log.len = self.published;
                log.undo()?;
            }
            let old = log_path(&self.root, self.generation);
            remove_if_there(&path)?;
            if fs::hard_link(&old, &path).is_err() {
                fs::copy(&old, &path)?;
                sync_log(&File::options().write(true).open(&path)?)?;
                let id = Some(plan.state.log);
                new_log = Some(CopyLog::open(&path, id, self.published)?);
            }
            self.published
        };
        if self.generation == 0 {
            EngineCore::write_schema(&self.root, &plan.state.schema)?;
        }
        // The files must have their names before the manifest does.
        sync_dir(&self.root)?;
        let shm = match self.shm.take() {
            Some(shm) => shm,
            None => ShmWriter::open_or_create(&self.root.join("state.shm"), 0, 0)?,
        };
        let shm = self.shm.insert(shm);
        // An error can come before or after the new manifest is in place.
        self.unsure = true;
        EngineCore::write_manifest_atomic(
            &self.root,
            &EngineManifest {
                generation,
                segments: plan.entries.clone(),
                next_seg_id: self.next_seg_id.load(Ordering::Relaxed),
                wal_avgdl: Some(plan.state.avgdl),
                complete: None,
            },
        )?;
        shm.publish(generation, len);
        if let Some(log) = new_log {
            self.log = Some(log);
        }
        self.published = len;
        self.generation = generation;
        self.entries = plan.entries;
        self.unsure = false;
        self.remove_unused();
        Ok(())
    }

    /// Stops using the log that is followed, whose next state then comes with a new one.
    pub const fn forget_log(&mut self) {
        if let Some(log) = &mut self.log {
            log.id = None;
        }
    }

    /// Deletes what the state in place does not need, or nothing when the disk does not say which state
    /// that is.
    pub fn remove_unused(&mut self) {
        if self.load().is_err() {
            return;
        }
        let mut used: FxHashSet<&str> = FxHashSet::default();
        for e in &self.entries {
            used.extend([e.name.as_str()]);
            used.extend(e.tombstone_file.as_deref());
        }
        self.sums.retain(|name, _| used.contains(name.as_str()));
        // Both, when it is not certain which of them is there.
        let logs = [own_log(&self.root, self.generation), log_path(&self.root, self.generation)];
        for f in fs::read_dir(&self.root).into_iter().flatten().flatten() {
            let (name, path) = (f.file_name(), f.path());
            let Some(name) = name.to_str().filter(|n| is_index_file(n) && !used.contains(n)) else {
                continue;
            };
            if is_segment_name(name) {
                if f.file_type().is_ok_and(|t| t.is_dir()) && looks_like_segment_dir(&path) {
                    remove_segment_dir(&path);
                }
            } else if name.starts_with("tomb_") || name.starts_with("l0") && !logs.contains(&path) {
                let _ = fs::remove_file(path);
            }
        }
    }

    /// Where a copy with other settings is made before it takes the place of the one in `root`, and where
    /// that one goes for a moment. No index of a server has such a name.
    pub fn beside(root: &Path) -> io::Result<(PathBuf, PathBuf)> {
        let root = std::path::absolute(root)?;
        let name = root.file_name().unwrap_or_default().to_string_lossy();
        let with = |end| root.with_file_name(format!(".{name}.{end}"));
        Ok((with("copy"), with("copied")))
    }

    /// Puts this copy in the place of the one in `to`, which goes aside for the moment. A stop
    /// halfway leaves the old one there, and [`CopyDir::recover`] puts it back. After an error the old
    /// one is still in place.
    pub fn move_to(&mut self, to: &Path) -> io::Result<()> {
        let aside = &Self::beside(to)?.1;
        if let Some(file) = foreign_file(to, true)? {
            return Err(io::Error::other(format!("{} is not part of an index", file.display())));
        }
        // One that could not be deleted the last time.
        Self::recover(to)?;
        #[cfg(unix)]
        take_rights(&self.root, to)?;
        fs::rename(to, aside)?;
        if let Err(e) = fs::rename(&self.root, to) {
            fs::rename(aside, to)?;
            return Err(e);
        }
        // From here on this is the copy in place, and the rest can wait for the next move or start. A
        // power cut can undo the renames until they are synced, and then the old one is needed.
        self.root = to.to_path_buf();
        let _ = Self::recover(to);
        Ok(())
    }

    /// Finishes or undoes a `move_to` that was stopped. Call it before an index in `to` is opened or
    /// made, also by a server that has no copies any more.
    pub fn recover(to: &Path) -> io::Result<()> {
        let aside = &Self::beside(to)?.1;
        if !aside.exists() {
            return Ok(());
        }
        if to.join("manifest.json").exists() {
            to.parent().map_or(Ok(()), sync_dir)?;
            return fs::remove_dir_all(aside);
        }
        if !aside.join("manifest.json").exists() {
            return Ok(());
        }
        fs::rename(aside, to)?;
        to.parent().map_or(Ok(()), sync_dir)
    }

    /// Deletes a copy that was never put in place.
    pub fn delete(self) -> io::Result<()> {
        let root = self.root.clone();
        drop(self);
        delete_index(&root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maintenance::tests::fail_sync_after;
    use crate::parser::parse_query;
    use crate::segment::SEGMENT_FILES;
    use crate::{DocInput, StoredDocs, TalonEngine, KEEP_FOR};
    use std::time::Duration;

    const COPY: u64 = 7;
    const WORDS: [&str; 5] = ["mug", "plate", "spoon", "kettle", "pan"];

    type Change = Box<dyn Fn(&mut CopyState)>;

    /// What happened, the log, the header's generation and length, and what is there then if that is certain.
    type Cut<'a> = (&'a str, &'a [u8], Option<(u64, u64)>, Option<&'a str>);

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("talon_copy_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn copy_all(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for f in fs::read_dir(from).unwrap().map(Result::unwrap) {
            if f.path().is_dir() {
                copy_all(&f.path(), &to.join(f.file_name()));
            } else {
                fs::copy(f.path(), to.join(f.file_name())).unwrap();
            }
        }
    }

    fn doc(id: u64, round: u64) -> DocInput {
        let word = |n: u64| WORDS[(n % 5) as usize];
        DocInput {
            id,
            title: format!("{} {}", word(id), word(round)),
            body: format!("round{round} {}", word(id / 5 + round)).repeat((id % 3 + 1) as usize),
            year: 2000 + round as u32,
            ..DocInput::default()
        }
    }

    fn docs(ids: std::ops::Range<u64>, round: u64) -> Vec<DocInput> {
        ids.map(|id| doc(id, round)).collect()
    }

    /// Every document, and what searches find with which scores.
    fn content(eng: &TalonEngine) -> String {
        let docs = eng.get_docs(&(0..1000).collect::<Vec<_>>()).unwrap();
        let hits: Vec<_> = WORDS
            .iter()
            .map(|w| {
                let mut req = parse_query(w, 1000);
                req.need_exact_total = true;
                let r = eng.search(&req).unwrap();
                (r.total_hits, r.hits.iter().map(|h| (h.id, h.score)).collect::<Vec<_>>())
            })
            .collect();
        format!("{docs:?} {hits:?}")
    }

    /// Brings `copy` to where `leader` is. Stops after `steps` steps, each of which is something that
    /// arrives or is changed, and then returns false.
    fn pull(leader: &TalonEngine, copy: &mut CopyDir, steps: &mut usize) -> io::Result<bool> {
        let mut step = || {
            *steps = steps.saturating_sub(1);
            *steps > 0
        };
        let state = leader.copy_state(COPY, KEEP_FOR)?.unwrap();
        let mut plan = copy.plan(state)?;
        for f in plan.missing.clone() {
            f.open()?;
            while f.received() < f.size {
                if !step() {
                    return Ok(false);
                }
                let mut part = Vec::new();
                leader.copy_file(COPY, &f.name, f.received(), 2_000, &mut part)?;
                f.open()?.write_all(&part)?;
            }
            f.finish()?;
        }
        while let Some((from, left)) = plan.log_missing() {
            if !step() {
                return Ok(false);
            }
            let mut part = Vec::new();
            let log = plan.state().log;
            leader.copy_log(COPY, log, from, left.min(900) as usize, &mut part)?;
            plan.add_log(&part)?;
        }
        if plan.keeps_log() {
            let len = plan.state().log_len;
            let (log, from) = copy.log_position().unwrap();
            let mut part = Vec::new();
            leader.copy_log(COPY, log, from, (len - from) as usize, &mut part)?;
            copy.add_log(&part)?;
            copy.publish(len)?;
        }
        if !step() {
            return Ok(false);
        }
        copy.finish(plan)?;
        leader.copy_done(COPY)?;
        Ok(true)
    }

    /// Changes that a copy has to follow, by turns.
    fn change(leader: TalonEngine, root: &Path, round: u64) -> TalonEngine {
        match round % 7 {
            0 => drop(leader.upsert_batch_live(docs(0..40, round)).unwrap()),
            1 => drop(leader.flush_l0(1).unwrap()),
            2 => {
                leader.delete_batch_live(&(10..20).collect::<Vec<_>>()).unwrap();
                leader.upsert_batch_live(docs(30..60, round)).unwrap();
            }
            3 => drop(leader.ingest_segment_from_docs(&docs(50..90, round), 1).unwrap()),
            4 => {
                leader.upsert_batch_live(docs(85..95, round)).unwrap();
                leader.flush_l0(1).unwrap();
                leader.upsert_batch_live(docs(0..3, round)).unwrap();
            }
            5 => drop(leader.compact(1).unwrap()),
            // Built again, with the same names, generations and lengths as before.
            _ => {
                drop(leader);
                fs::remove_dir_all(root).unwrap();
                let new = TalonEngine::create_empty(root, IndexSchema::default()).unwrap();
                new.upsert_batch_live(docs(0..40, round)).unwrap();
                return new;
            }
        }
        leader
    }

    #[test]
    fn a_copy_stopped_at_any_step_is_whole_and_goes_on() {
        let dir = scratch("steps");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        let mut leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        let mut before: Option<String> = None;
        let (mut reader, mut stops) = (None, 0);
        for round in 0..21 {
            leader = change(leader, &at, round);
            let wanted = content(&leader);
            for stop in 1.. {
                let mut copy = CopyDir::open(&to).unwrap();
                let done = pull(&leader, &mut copy, &mut { stop }).unwrap();
                if copy.has_state() {
                    let reader = reader
                        .get_or_insert_with(|| TalonEngine::open_read_only_live(&to).unwrap());
                    let wanted = if done { Some(&wanted) } else { before.as_ref() };
                    assert_eq!(Some(&content(reader)), wanted, "round {round}, stopped at {stop}");
                    let new = TalonEngine::open_read_only_live(&to).unwrap();
                    assert_eq!(Some(&content(&new)), wanted, "round {round}, stopped at {stop}");
                }
                if done {
                    break;
                }
                stops += 1;
            }
            before = Some(wanted);
        }
        assert!(stops > 60, "{stops}");
        // Nothing is left of what was replaced, and the directory can become the one of a writer.
        assert_eq!(foreign_file(&to, false).unwrap(), None);
        drop(reader);
        let was = content(&leader);
        let writer = TalonEngine::open(&to).unwrap();
        assert_eq!(content(&writer), was);
        writer.upsert_live(doc(500, 1)).unwrap();
        writer.flush_l0(1).unwrap();
        drop(writer);
        assert!(TalonEngine::open(&to).unwrap().get_doc(500).unwrap().is_some());
        assert_eq!(fs::read_dir(&to).unwrap().count(), {
            let segments = EngineCore::read_manifest(&to).unwrap().segments;
            5 + segments.len() + segments.iter().filter(|s| s.tombstone_file.is_some()).count()
        });
    }

    #[test]
    fn an_error_while_the_state_changes_leaves_the_old_or_the_new_one() {
        let dir = scratch("errors");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        let mut leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        let mut copy = CopyDir::open(&to).unwrap();
        assert!(pull(&leader, &mut copy, &mut { usize::MAX }).unwrap());
        let reader = TalonEngine::open_read_only_live(&to).unwrap();
        let mut before = content(&leader);
        let mut failures = 0;
        for round in 0..14 {
            leader = change(leader, &at, round);
            let wanted = content(&leader);
            for n in 0.. {
                fail_sync_after(Some(n));
                let done = pull(&leader, &mut copy, &mut { usize::MAX });
                fail_sync_after(None);
                if done.is_ok() {
                    break;
                }
                failures += 1;
                // The disk goes on failing, and what is not needed is deleted for its space.
                for again in [Some(0), None] {
                    fail_sync_after(again);
                    copy.remove_unused();
                    fail_sync_after(None);
                    for reader in [&reader, &TalonEngine::open_read_only_live(&to).unwrap()] {
                        let got = content(reader);
                        assert!(got == before || got == wanted, "round {round}, sync {n}");
                    }
                }
            }
            assert_eq!(content(&reader), wanted, "round {round}");
            before = wanted;
        }
        assert!(failures > 20, "{failures}");
    }

    #[test]
    fn files_stay_for_a_copy_but_not_for_long_and_not_too_many() {
        let dir = scratch("keep");
        let at = dir.0.join("leader");
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.ingest_segment_from_docs(&docs(0..50, 1), 1).unwrap();
        leader.upsert_batch_live(docs(60..70, 1)).unwrap();
        let read = |copy: u64, state: &CopyState| -> io::Result<()> {
            for s in &state.segments {
                for f in &s.files {
                    let mut raw = Vec::new();
                    let name = format!("{}/{}", s.name, f.name);
                    leader.copy_file(copy, &name, 0, usize::MAX, &mut raw)?;
                    assert_eq!(raw.len() as u64, f.size);
                }
            }
            let mut raw = Vec::new();
            let (len, _) = leader.copy_log(copy, state.log, 0, usize::MAX, &mut raw)?;
            assert_eq!(len, Some(state.log_len));
            assert_eq!(whole_writes(&raw) as u64, state.log_len);
            Ok(())
        };
        let state = leader.copy_state(1, KEEP_FOR).unwrap().unwrap();
        leader.compact(1).unwrap();
        // The merge has replaced both the segment and the log.
        assert!(leader.copies().1 > 0);
        read(1, &state).unwrap();
        leader.forget_idle_copies(KEEP_FOR);
        read(1, &state).unwrap();
        // A second copy that starts later does not need them.
        leader.copy_state(2, KEEP_FOR).unwrap().unwrap();
        leader.copy_done(1).unwrap();
        assert_eq!(leader.copies(), (2, 0));
        assert_eq!(read(1, &state).unwrap_err().kind(), ErrorKind::NotFound);

        // A copy that is gone.
        let state = leader.copy_state(1, KEEP_FOR).unwrap().unwrap();
        leader.upsert_batch_live(docs(0..5, 2)).unwrap();
        leader.compact(1).unwrap();
        read(1, &state).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        leader.forget_idle_copies(Duration::from_millis(1));
        assert_eq!(leader.copies(), (0, 0));
        assert_eq!(read(1, &state).unwrap_err().kind(), ErrorKind::NotFound);

        // One that is slow, while merges replace more than may be kept.
        let state = leader.copy_state(1, KEEP_FOR).unwrap().unwrap();
        let mut most = 0;
        for round in 0..60 {
            leader.upsert_batch_live(docs(0..300, round)).unwrap();
            leader.compact(1).unwrap();
            most = most.max(leader.copies().1);
        }
        assert!((40_000..=64 * 1024).contains(&most), "{most}");
        assert_eq!(read(1, &state).unwrap_err().kind(), ErrorKind::NotFound);
        assert!(leader.copies().1 <= 64 * 1024);
    }

    /// The log goes on after a copy has asked, and its file is kept whole.
    #[test]
    fn a_replaced_log_counts_once_and_with_all_it_has() {
        let dir = scratch("keep_log");
        let at = dir.0.join("leader");
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        let len = || fs::metadata(at.join("l0.wal")).unwrap().len();
        // The first copy asks while the log is empty.
        leader.copy_state(1, KEEP_FOR).unwrap().unwrap();
        leader.upsert_batch_live(docs(0..50, 1)).unwrap();
        leader.copy_state(2, KEEP_FOR).unwrap().unwrap();
        leader.upsert_batch_live(docs(50..99, 1)).unwrap();
        // This log is still that of the index.
        assert_eq!(leader.copies(), (2, 0));
        let log = len();
        assert!(log > 10_000);
        leader.flush_l0(1).unwrap();
        // With it the files of the first, empty segment.
        let kept = leader.copies().1;
        assert!((log..log + 2_000).contains(&kept), "{log}, {kept}");

        // One log alone can be too much, and then nothing stays of it.
        leader.copy_done(1).unwrap();
        leader.copy_done(2).unwrap();
        let state = leader.copy_state(1, KEEP_FOR).unwrap().unwrap();
        assert_eq!(state.log_len, 0);
        for round in 0..9 {
            leader.upsert_batch_live(docs(0..99, round)).unwrap();
        }
        assert!(len() > 64 * 1024 && state.bytes().unwrap() < 64 * 1024);
        leader.flush_l0(1).unwrap();
        assert_eq!(leader.copies().1, 0);
        let gone = leader.copy_log(1, state.log, 0, 10, &mut Vec::new()).unwrap();
        assert_eq!(gone.0, None);
    }

    #[test]
    fn what_no_leader_has_is_refused_before_anything_is_written() {
        let dir = scratch("untrusted");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.ingest_segment_from_docs(&docs(0..50, 1), 1).unwrap();
        leader.delete_live(1).unwrap();
        leader.flush_l0(1).unwrap();
        let good = leader.copy_state(COPY, KEEP_FOR).unwrap().unwrap();
        assert!(good.segments[0].deleted.is_some());
        let mut copy = CopyDir::open(&to).unwrap();
        let files = |dir: &Path| fs::read_dir(dir).unwrap().count();
        let before = files(&to);
        let mut bad: Vec<Change> = Vec::new();
        for name in ["../x", "seg_1/..", "seg_", "seg_1/../../x", "/etc", "", "seg_1\0", "seg_١"] {
            bad.push(Box::new(move |s| name.clone_into(&mut s.segments[0].name)));
            bad.push(Box::new(move |s| name.clone_into(&mut s.segments[0].files[0].name)));
            bad.push(Box::new(move |s| {
                name.clone_into(&mut s.segments[0].deleted.as_mut().unwrap().name);
            }));
        }
        bad.push(Box::new(|s| s.segments[0].files[0].name = "manifest.json".into()));
        bad.push(Box::new(|s| s.segments[0].files[0] = s.segments[0].files[1].clone()));
        bad.push(Box::new(|s| s.segments.push(s.segments[0].clone())));
        bad.push(Box::new(|s| s.segments[0].files.retain(|f| f.name != "meta.json")));
        bad.push(Box::new(|s| s.segments[0].files.iter_mut().for_each(|f| f.size = u64::MAX / 2)));
        bad.push(Box::new(|s| {
            let one = s.segments[0].clone();
            s.segments = (1..=4097)
                .map(|n| CopySegment { name: format!("seg_{n}"), ..one.clone() })
                .collect();
        }));
        bad.push(Box::new(|s| s.log_len = u64::MAX));
        bad.push(Box::new(|s| s.avgdl[1] = f32::INFINITY));
        bad.push(Box::new(|s| s.schema.stored = vec![String::new()]));
        for (i, change) in bad.iter().enumerate() {
            let mut state = good.clone();
            change(&mut state);
            assert_eq!(copy.plan(state).unwrap_err().kind(), ErrorKind::InvalidData, "{i}");
            assert_eq!(files(&to), before, "{i}");
        }
        // One wrong byte.
        let plan = copy.plan(good.clone()).unwrap();
        for f in &plan.missing {
            let mut raw = Vec::new();
            leader.copy_file(COPY, &f.name, 0, usize::MAX, &mut raw).unwrap();
            let mut wrong = raw.clone();
            if let Some(b) = wrong.last_mut() {
                *b ^= 1;
                f.open().unwrap().write_all(&wrong).unwrap();
                f.finish().unwrap_err();
            }
            f.open().unwrap().write_all(&raw).unwrap();
            f.finish().unwrap();
        }
        copy.finish(plan).unwrap();
        assert!(!to.join("seg_1").join("x").exists() && !dir.0.join("x").exists());
        // The log, too.
        leader.upsert_batch_live(docs(0..3, 5)).unwrap();
        let (log, from) = copy.log_position().unwrap();
        let mut raw = Vec::new();
        let (len, _) = leader.copy_log(COPY, log, from, 1 << 20, &mut raw).unwrap();
        let mut wrong = raw.clone();
        wrong[40] ^= 1;
        // Found as soon as the entry is there, and nothing of it stays.
        let damaged = copy.add_log(&wrong).unwrap_err();
        assert!(damaged.to_string().contains("damaged log"), "{damaged}");
        assert_eq!(copy.log_position().unwrap(), (log, from));
        for never_whole in [&u32::MAX.to_le_bytes()[..], &(600u32 << 20).to_le_bytes()] {
            assert_eq!(copy.add_log(never_whole).unwrap_err().kind(), ErrorKind::InvalidData);
        }
        // Whole, but it is not all.
        copy.add_log(&raw[..raw.len() - 1]).unwrap();
        copy.publish(len.unwrap()).unwrap_err();
        let (_, again) = copy.log_position().unwrap();
        copy.add_log(&raw[(again - from) as usize..]).unwrap();
        copy.publish(len.unwrap()).unwrap();
        let reader = TalonEngine::open_read_only_live(&to).unwrap();
        assert_eq!(content(&reader), content(&leader));
        // The leader gives nothing but files of the index.
        for name in
            ["writer.lock", "manifest.json", "../leader/manifest.json", "seg_1", "seg_1/../x"]
        {
            let got = leader.copy_file(COPY, name, 0, 10, &mut Vec::new());
            assert_eq!(got.unwrap_err().kind(), ErrorKind::NotFound, "{name}");
        }
    }

    #[test]
    fn a_new_plan_leaves_the_log_that_readers_use() {
        let dir = scratch("linked");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.ingest_segment_from_docs(&docs(20..30, 1), 1).unwrap();
        leader.ingest_segment_from_docs(&docs(30..40, 1), 1).unwrap();
        leader.upsert_batch_live(docs(0..9, 1)).unwrap();
        let mut copy = CopyDir::open(&to).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        // Another list of segments with the same log. It fails when that already has its next name.
        let state = leader.copy_state(COPY, KEEP_FOR).unwrap().unwrap();
        let plan = copy.plan(state).unwrap();
        fail_sync_after(Some(0));
        copy.finish(plan).unwrap_err();
        fail_sync_after(None);
        assert!(to.join("l0_2.wal").exists());
        let before = content(&leader);
        leader.upsert_batch_live(docs(0..5, 2)).unwrap();
        leader.flush_l0(1).unwrap();
        assert!(!pull(&leader, &mut copy, &mut { 2 }).unwrap());
        assert_eq!(content(&TalonEngine::open_read_only_live(&to).unwrap()), before);

        // Whole frames, but of a write whose end has not arrived.
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        let before = content(&leader);
        leader.upsert_batch_live(docs(0..5, 3)).unwrap();
        let mut raw = Vec::new();
        let (log, from) = copy.log_position().unwrap();
        leader.copy_log(COPY, log, from, 1 << 20, &mut raw).unwrap();
        copy.add_log(&raw[..raw.len() - 1]).unwrap();
        assert!(copy.log.as_ref().unwrap().len > copy.published());
        drop(copy);
        // Whoever opens it next: a reader, a backup, or a server that this copy becomes the leader of.
        assert_eq!(content(&TalonEngine::open_read_only_live(&to).unwrap()), before);
        let (saved, promoted) = (dir.0.join("saved"), dir.0.join("promoted"));
        crate::freeze::freeze(&to, &saved).unwrap();
        assert_eq!(content(&TalonEngine::open(&saved).unwrap()), before);
        copy_all(&to, &promoted);
        assert_eq!(content(&TalonEngine::open(&promoted).unwrap()), before);
        drop(CopyDir::open(&to).unwrap());
        assert_eq!(content(&TalonEngine::open_read_only_live(&to).unwrap()), before);
    }

    #[test]
    fn a_segment_of_the_same_size_and_name_is_another() {
        let dir = scratch("same_size");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        let build = |title: &str| {
            let _ = fs::remove_dir_all(&at);
            let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
            let one = DocInput { id: 1, title: title.into(), ..DocInput::default() };
            leader.ingest_segment_from_docs(&[one], 1).unwrap();
            leader
        };
        let sizes = |eng: &TalonEngine| {
            let state = eng.copy_state(COPY, KEEP_FOR).unwrap().unwrap();
            let s = &state.segments[0];
            (s.name.clone(), s.files.iter().map(|f| f.size).collect::<Vec<_>>())
        };
        let mut copy = CopyDir::open(&to).unwrap();
        let first = build("mug");
        let was = sizes(&first);
        pull(&first, &mut copy, &mut { usize::MAX }).unwrap();
        let reader = TalonEngine::open_read_only_live(&to).unwrap();
        assert_eq!(reader.get_doc(1).unwrap().unwrap().title, "mug");
        drop(first);
        let second = build("cup");
        assert_eq!(sizes(&second), was);
        pull(&second, &mut copy, &mut { usize::MAX }).unwrap();
        assert_eq!(reader.get_doc(1).unwrap().unwrap().title, "cup");
    }

    /// The checksums are right, so the leader has them like this. Not even one of its searches may have
    /// found out.
    #[test]
    fn a_state_that_does_not_open_never_replaces_one_that_does() {
        let dir = scratch("not_open");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.ingest_segment_from_docs(&docs(0..20, 1), 1).unwrap();
        let mut copy = CopyDir::open(&to).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        let before = content(&leader);
        let reader = TalonEngine::open_read_only_live(&to).unwrap();
        leader.upsert_batch_live(docs(10..40, 2)).unwrap();
        leader.flush_l0(1).unwrap();
        let entries = EngineCore::read_manifest(&at).unwrap().segments;
        let last = at.join(&entries.last().unwrap().name);
        let tomb = at.join(entries[0].tombstone_file.as_ref().unwrap());
        let mut files: Vec<_> = SEGMENT_FILES.iter().map(|f| last.join(f)).collect();
        files.retain(|f| fs::metadata(f).is_ok_and(|m| m.len() > 0));
        assert!(files.len() > 8);
        for file in files.into_iter().chain([tomb]) {
            let right = fs::read(&file).unwrap();
            let mut wrong = right.clone();
            wrong[right.len() / 2] ^= 1;
            fs::write(&file, wrong).unwrap();
            // Another process of the leader, which reads its files anew.
            leader.copies_forget_sums();
            pull(&leader, &mut copy, &mut { usize::MAX }).unwrap_err();
            copy.remove_unused();
            assert_eq!(content(&reader), before, "{}", file.display());
            let new = TalonEngine::open_read_only_live(&to).unwrap();
            assert_eq!(content(&new), before, "{}", file.display());
            fs::write(&file, right).unwrap();
        }
        leader.copies_forget_sums();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        assert_eq!(content(&reader), content(&leader));
    }

    /// The index has other settings now. Its copy is made beside the old one and takes its place.
    #[test]
    fn a_copy_is_in_place_once_it_has_the_name_whatever_happens_to_the_old_one() {
        let dir = scratch("in_place");
        let (to, next, aside) =
            (dir.0.join("copy"), dir.0.join(".copy.copy"), dir.0.join(".copy.copied"));
        let leader = |n: u64| {
            let schema =
                IndexSchema { docstore_block_size: 4 << (n % 3), ..IndexSchema::default() };
            let at = dir.0.join(format!("leader{n}"));
            let leader = TalonEngine::create_empty(&at, schema).unwrap();
            leader.ingest_segment_from_docs(&docs(0..20, n), 1).unwrap();
            leader.upsert_batch_live(docs(20..30, n)).unwrap();
            leader
        };
        let mut copy = CopyDir::open(&to).unwrap();
        pull(&leader(0), &mut copy, &mut { usize::MAX }).unwrap();
        for n in 1..=4 {
            let leader = leader(n);
            let mut new = CopyDir::open(&next).unwrap();
            pull(&leader, &mut new, &mut { usize::MAX }).unwrap();
            // The sync after the renames fails, or the old directory cannot be deleted.
            let segment = to.join(&copy.entries[0].name);
            #[cfg(unix)]
            let set_mode = |path: &Path, mode| {
                fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))
            };
            if n % 2 == 0 {
                // The first one belongs to deleting what the round before has left, if anything: to root
                // a mode means nothing.
                fail_sync_after(Some(u32::from(aside.exists())));
            } else {
                #[cfg(unix)]
                set_mode(&segment, 0o500).unwrap();
            }
            let moved = new.move_to(&to);
            fail_sync_after(None);
            #[cfg(unix)]
            if n % 2 == 1 {
                let _ = set_mode(&aside.join(segment.file_name().unwrap()), 0o700);
            }
            moved.unwrap();
            assert_eq!(new.root(), to);
            copy = new;
            // It goes on where it is now.
            leader.upsert_batch_live(docs(5..25, n + 1)).unwrap();
            leader.flush_l0(1).unwrap();
            pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
            let reader = TalonEngine::open_read_only_live(&to).unwrap();
            assert_eq!(content(&reader), content(&leader), "{n}");
            assert!(!next.exists());
        }
        drop(copy);
        CopyDir::recover(&to).unwrap();
        assert!(!aside.exists());

        // Stopped between the two renames, and then opened by what is no copy any more.
        fs::rename(&to, &aside).unwrap();
        let refused = TalonEngine::open_or_create(&to, IndexSchema::default()).unwrap_err();
        assert!(refused.to_string().contains("was being replaced"), "{refused}");
        assert!(!to.exists());
        CopyDir::recover(&to).unwrap();
        assert!(TalonEngine::open(&to).unwrap().get_doc(5).unwrap().is_some());
    }

    /// A power cut can take the end of the log, what `state.shm` says about it, or a part of either.
    #[test]
    fn a_copy_that_lost_its_last_moments_starts_and_gets_them_again() {
        let dir = scratch("power_cut");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.ingest_segment_from_docs(&docs(0..20, 1), 1).unwrap();
        leader.upsert_batch_live(docs(10..30, 2)).unwrap();
        let mut copy = CopyDir::open(&to).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        let (generation, earlier) = (copy.generation, copy.published());
        let then = content(&leader);
        leader.upsert_batch_live(docs(25..40, 3)).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        // The log goes on, in the next generation.
        assert_eq!((copy.generation, copy.published() > earlier), (generation + 1, true));
        let (last, now) = (copy.published(), content(&leader));
        drop(copy);
        let (log, shm) = (log_path(&to, generation + 1), to.join("state.shm"));
        let (whole, header) = (fs::read(&log).unwrap(), fs::read(&shm).unwrap());
        let half = (last - 9) as usize;
        let zeros = [&whole[..half], &vec![0; whole.len() - half][..]].concat();
        let cuts: [Cut<'_>; 7] = [
            (
                "the header is older than the log",
                &whole,
                Some((generation + 1, earlier)),
                Some(&now),
            ),
            ("it is of the state before", &whole, Some((generation, earlier)), Some(&now)),
            ("it is empty", &whole, None, Some(&now)),
            (
                "the log is shorter",
                &whole[..earlier as usize],
                Some((generation + 1, last)),
                Some(&then),
            ),
            // Whole entries, but not all of the last write.
            ("the log ends in an entry", &whole[..half], Some((generation + 1, last)), Some(&then)),
            ("its end was never written", &zeros, Some((generation + 1, last)), Some(&then)),
            ("the log is gone", &[], Some((generation + 1, last)), None),
        ];
        for (what, log_bytes, versions, want) in cuts {
            fs::write(&log, log_bytes).unwrap();
            fs::write(&shm, &header).unwrap();
            match versions {
                Some((g, n)) => drop(ShmWriter::open_or_create(&shm, g, n).unwrap()),
                None => fs::write(&shm, [0; 64]).unwrap(),
            }
            let mut copy = CopyDir::open(&to).unwrap();
            let reader = TalonEngine::open_read_only_live(&to).unwrap();
            let shown = content(&reader);
            assert!(want.is_none_or(|want| shown == want), "{what}");
            assert!(reader.get_doc(5).unwrap().is_some(), "{what}");
            // The leader has all of it. Only the log comes again.
            let state = leader.copy_state(COPY, KEEP_FOR).unwrap().unwrap();
            assert!(copy.plan(state).unwrap().missing.is_empty(), "{what}");
            pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
            assert_eq!(content(&reader), now, "{what}");
            // Back to the files from before.
            drop((reader, copy));
            let left = EngineCore::read_manifest(&to).unwrap();
            fs::remove_file(log_path(&to, left.generation)).unwrap();
            let back = EngineManifest { generation: generation + 1, ..left };
            EngineCore::write_manifest_atomic(&to, &back).unwrap();
        }
    }

    #[test]
    fn a_leader_that_goes_back_to_a_backup_is_followed_there() {
        let dir = scratch("restored");
        let (at, to, saved) = (dir.0.join("leader"), dir.0.join("copy"), dir.0.join("saved"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.ingest_segment_from_docs(&docs(0..20, 1), 1).unwrap();
        leader.upsert_batch_live(docs(15..30, 2)).unwrap();
        crate::freeze::freeze(&at, &saved).unwrap();
        let then = content(&leader);
        leader.upsert_batch_live(docs(0..40, 3)).unwrap();
        leader.compact(1).unwrap();
        leader.delete_live(3).unwrap();
        let mut copy = CopyDir::open(&to).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        let reader = TalonEngine::open_read_only_live(&to).unwrap();
        assert_eq!(content(&reader), content(&leader));
        drop(leader);
        fs::remove_dir_all(&at).unwrap();
        fs::rename(&saved, &at).unwrap();
        let leader = TalonEngine::open(&at).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        assert_eq!(content(&reader), then);
        assert_eq!(content(&leader), then);
        leader.upsert_batch_live(docs(28..45, 4)).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        assert_eq!(content(&reader), content(&leader));
    }

    /// A power cut can take the last writes of a leader, but not of its copy.
    #[test]
    fn a_leader_with_a_shorter_log_is_followed_back() {
        let dir = scratch("shorter");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.upsert_batch_live(docs(0..5, 1)).unwrap();
        let short = fs::metadata(at.join("l0.wal")).unwrap().len();
        leader.upsert_batch_live(docs(5..9, 1)).unwrap();
        let mut copy = CopyDir::open(&to).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        let reader = TalonEngine::open_read_only_live(&to).unwrap();
        assert!(reader.get_doc(8).unwrap().is_some());
        drop(leader);
        File::options().write(true).open(at.join("l0.wal")).unwrap().set_len(short).unwrap();
        let leader = TalonEngine::open(&at).unwrap();
        // As long as before, with other documents.
        leader.upsert_batch_live(docs(15..19, 1)).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        assert!(reader.get_doc(8).unwrap().is_none() && reader.get_doc(18).unwrap().is_some());
        assert_eq!(content(&reader), content(&leader));
    }

    #[test]
    fn waiting_ends_with_a_write() {
        let dir = scratch("wait");
        let leader = TalonEngine::create_empty(&dir.0.join("a"), IndexSchema::default()).unwrap();
        let far = std::time::Instant::now() + Duration::from_secs(60);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let mut seen = leader.copy_position();
                let mut woken = 0;
                while seen.log_len == 0 || seen.generation < 3 {
                    leader.wait_for_news(seen, far);
                    let now = leader.copy_position();
                    assert_ne!(now, seen);
                    (seen, woken) = (now, woken + 1);
                }
                woken
            });
            for i in 0..2000 {
                leader.upsert_live(doc(i, 1)).unwrap();
            }
            leader.flush_l0(1).unwrap();
            leader.compact(1).unwrap();
            leader.ingest_segment_from_docs(&docs(0..9, 2), 1).unwrap();
            leader.upsert_live(doc(1, 3)).unwrap();
            assert!(waiter.join().unwrap() >= 1);
        });
        assert!(far.saturating_duration_since(std::time::Instant::now()) > Duration::from_secs(30));
    }

    #[cfg(unix)]
    #[test]
    fn a_new_directory_is_open_to_no_more_users_than_the_old_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("rights");
        let (at, to, next) = (dir.0.join("leader"), dir.0.join("copy"), dir.0.join(".copy.copy"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.upsert_batch_live(docs(0..9, 1)).unwrap();
        let mode = |dir: &Path| fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        pull(&leader, &mut CopyDir::open(&to).unwrap(), &mut { usize::MAX }).unwrap();
        for wanted in [0o700, 0o750, 0o755] {
            fs::set_permissions(&to, fs::Permissions::from_mode(wanted)).unwrap();
            let mut copy = CopyDir::open_private(&next, &to).unwrap();
            assert_eq!(mode(&next), 0o700);
            pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
            assert_eq!(mode(&next), 0o700);
            copy.move_to(&to).unwrap();
            assert_eq!(mode(&to), wanted);
        }
    }

    /// A folder that is made gets the group of this process, or of the folder that it is in.
    #[cfg(unix)]
    #[test]
    fn a_new_directory_is_open_to_the_group_of_the_old_one_and_to_no_other() {
        use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
        #[expect(
            unsafe_code,
            reason = "the standard library does not tell the groups of a process"
        )]
        // SAFETY: the system writes at most as many numbers as there is room for.
        let groups = unsafe {
            let mut groups = vec![0; 256];
            let n = libc::getgroups(256, groups.as_mut_ptr());
            groups.truncate(usize::try_from(n).unwrap());
            groups
        };
        let dir = scratch("group");
        let ours = fs::metadata(&dir.0).unwrap().gid();
        let Some(other) = groups.into_iter().find(|g| *g != ours) else {
            return println!("this user is in one group only, so there is nothing to see");
        };
        let (at, to, next) = (dir.0.join("leader"), dir.0.join("copy"), dir.0.join(".copy.copy"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.ingest_segment_from_docs(&docs(0..9, 1), 1).unwrap();
        pull(&leader, &mut CopyDir::open(&to).unwrap(), &mut { usize::MAX }).unwrap();
        chown(&to, None, Some(other)).unwrap();
        let rights = |dir: &Path| {
            let m = fs::metadata(dir).unwrap();
            (m.gid(), m.permissions().mode() & 0o7777)
        };
        // With the second one, what is made in the folder gets its group too.
        for wanted in [0o750, 0o2750] {
            fs::set_permissions(&to, fs::Permissions::from_mode(wanted)).unwrap();
            let mut copy = CopyDir::open_private(&next, &to).unwrap();
            pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
            assert_eq!(rights(&next).1 & 0o777, 0o700);
            copy.move_to(&to).unwrap();
            assert_eq!(rights(&to), (other, wanted));
            for file in fs::read_dir(&to).unwrap().map(|f| f.unwrap().path()) {
                assert_eq!(rights(&file).0 == other, wanted == 0o2750, "{}", file.display());
            }
        }
        // Rather to nobody than to the wrong ones.
        let mut copy = CopyDir::open_private(&next, &to).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        chown(&next, None, Some(ours)).unwrap();
        NO_CHOWN.set(true);
        copy.move_to(&to).unwrap();
        NO_CHOWN.set(false);
        assert_eq!((rights(&to).0, rights(&to).1 & 0o777), (ours, 0o700));
        assert_eq!(content(&TalonEngine::open_read_only_live(&to).unwrap()), content(&leader));
    }

    /// Both hold the same log, one from before a write and one from after it.
    #[test]
    fn each_of_two_copies_gets_the_log_that_it_was_promised() {
        for order in [[1, 2], [2, 1]] {
            let dir = scratch(&format!("two_{}", order[0]));
            let leader = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
            // So that the first one is the first in the list, too.
            for copy in order {
                leader.copy_log(copy, 0, 0, 0, &mut Vec::new()).unwrap();
            }
            let short = leader.copy_state(1, KEEP_FOR).unwrap().unwrap();
            leader.upsert_batch_live(docs(0..9, 1)).unwrap();
            let long = leader.copy_state(2, KEEP_FOR).unwrap().unwrap();
            assert!(short.log == long.log && short.log_len < long.log_len);
            leader.upsert_batch_live(docs(0..9, 2)).unwrap();
            leader.flush_l0(1).unwrap();
            for (copy, state) in [(1, &short), (2, &long)] {
                let mut raw = Vec::new();
                let (len, _) = leader.copy_log(copy, state.log, 0, 1 << 20, &mut raw).unwrap();
                assert_eq!((len, raw.len() as u64), (Some(state.log_len), state.log_len));
            }
            // One that was promised nothing has to ask for a state.
            let (len, _) = leader.copy_log(3, long.log, 0, 1 << 20, &mut Vec::new()).unwrap();
            assert_eq!(len, None);
        }
    }

    /// Linux may say of the next sync that it worked, although what the failed one had to write is lost.
    #[cfg(unix)]
    #[test]
    fn a_file_whose_sync_failed_is_made_again() {
        use crate::maintenance::tests::{fail_fsync_after, has_lost};
        for merged in [false, true] {
            for n in 0.. {
                let dir = scratch(&format!("fsync_{merged}"));
                let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
                let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
                leader.ingest_segment_from_docs(&docs(0..30, 1), 1).unwrap();
                leader.upsert_batch_live(docs(20..40, 2)).unwrap();
                let mut copy = CopyDir::open(&to).unwrap();
                pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
                leader.upsert_batch_live(docs(10..25, 3)).unwrap();
                if merged {
                    leader.compact(1).unwrap();
                    leader.upsert_batch_live(docs(5..15, 4)).unwrap();
                } else {
                    leader.ingest_segment_from_docs(&docs(35..45, 4), 1).unwrap();
                }
                fail_fsync_after(Some(n));
                let first = pull(&leader, &mut copy, &mut { usize::MAX });
                if fail_fsync_after(None) {
                    first.unwrap();
                    assert!(n > 1, "no sync failed");
                    break;
                }
                first.unwrap_err();
                // It is stopped, and the server takes the writes.
                let promoted = dir.0.join("promoted");
                drop(copy);
                fs::rename(&to, &promoted).unwrap();
                copy_all(&promoted, &to);
                let new = TalonEngine::open(&promoted).unwrap();
                new.upsert_live(doc(1, 5)).unwrap();
                new.sync_wal().unwrap();
                assert!(!has_lost(&promoted.join("l0.wal")), "sync {n}");
                drop(new);
                // It goes on in the same process.
                fs::remove_dir_all(&to).unwrap();
                let mut copy = CopyDir::open(&to).unwrap();
                pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
                leader.upsert_batch_live(docs(0..8, 6)).unwrap();
                fail_fsync_after(Some(n));
                let _ = pull(&leader, &mut copy, &mut { usize::MAX });
                fail_fsync_after(None);
                pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
                let mut files = vec![log_path(&to, copy.generation)];
                for e in &copy.entries {
                    files.push(to.join(&e.name).join("meta.json"));
                    files.extend(e.tombstone_file.iter().map(|t| to.join(t)));
                }
                for f in files {
                    assert!(!has_lost(&f), "{} after sync {n}", f.display());
                }
                let shown = TalonEngine::open_read_only_live(&to).unwrap();
                assert_eq!(content(&shown), content(&leader));
            }
        }
    }

    /// The disk of the leader fails to save its log, which then goes on in another file.
    #[cfg(unix)]
    #[test]
    fn a_copy_follows_a_log_that_was_written_again() {
        use crate::maintenance::tests::fail_fsync_after;
        let dir = scratch("again");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.upsert_batch_live(docs(0..20, 1)).unwrap();
        let mut copy = CopyDir::open(&to).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        let reader = TalonEngine::open_read_only_live(&to).unwrap();
        for round in 2..6 {
            let position = copy.log_position().unwrap();
            leader.upsert_batch_live(docs(round..round + 9, round)).unwrap();
            fail_fsync_after(Some(0));
            leader.sync_wal().unwrap();
            assert!(!fail_fsync_after(None));
            leader.upsert_batch_live(docs(round + 5..round + 12, round + 10)).unwrap();
            if round > 3 {
                leader.flush_l0(1).unwrap();
            }
            pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
            assert_eq!(content(&reader), content(&leader), "round {round}");
            if round <= 3 {
                assert_eq!(copy.log_position().unwrap().0, position.0, "it is another log");
            }
        }
    }

    /// A copy has a log with a name of its own.
    #[test]
    fn an_export_of_a_copy_has_what_is_only_in_its_log() {
        let dir = scratch("exported");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.ingest_segment_from_docs(&docs(0..20, 1), 1).unwrap();
        leader.upsert_batch_live(docs(10..30, 2)).unwrap();
        let mut copy = CopyDir::open(&to).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        let exported = |dir: &Path| {
            let stored = StoredDocs::open(dir).unwrap();
            assert_eq!(stored.problems(), [""; 0]);
            let mut all = Vec::new();
            stored.each(|doc| doc.map(|doc| all.push(doc))).unwrap();
            all.sort_unstable_by_key(|doc| doc.id);
            all
        };
        assert_eq!(exported(&to), exported(&at));
        assert_eq!(exported(&to)[25], doc(25, 2));
        drop(copy);
        assert_eq!(exported(&to).len(), 30);
    }

    /// Every way to read a folder goes through one of these: servers, programs in process, SQLite, backups and
    /// exports.
    #[test]
    fn all_that_read_an_index_know_the_log_of_a_copy() {
        let dir = scratch("readers");
        let (at, to, saved) = (dir.0.join("leader"), dir.0.join("copy"), dir.0.join("saved"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.upsert_batch_live(docs(0..9, 1)).unwrap();
        let mut copy = CopyDir::open(&to).unwrap();
        pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
        assert!(!to.join("l0.wal").exists());
        let reader = TalonEngine::open_read_only_live(&to).unwrap();
        assert_eq!(reader.sizes().documents, 9);
        assert_eq!(crate::freeze::freeze(&to, &saved).unwrap().documents, 9);
        assert_eq!(crate::freeze::inspect(&saved).unwrap().documents, 9);
        assert_eq!(StoredDocs::open(&to).unwrap().len(), 9);
        drop((copy, reader));
        assert_eq!(TalonEngine::open_or_create(&to, IndexSchema::default()).unwrap().l0_len(), 9);
    }

    #[test]
    fn one_copy_more_than_an_index_can_have_is_told_so() {
        let dir = scratch("many");
        let leader = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
        for copy in 0..256 {
            leader.copy_state(copy, KEEP_FOR).unwrap();
        }
        let e = leader.copy_state(256, KEEP_FOR).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::ResourceBusy);
        assert!(e.to_string().contains("256 copies follow this index already"), "{e}");
        leader.copy_state(7, KEEP_FOR).unwrap();
        leader.forget_idle_copies(Duration::ZERO);
        leader.copy_state(256, KEEP_FOR).unwrap();
    }

    /// Stopped after each step of the first copy, before there is anything to search.
    #[test]
    fn a_new_index_has_nothing_of_a_first_copy_that_was_stopped() {
        let dir = scratch("begun");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
        leader.ingest_segment_from_docs(&docs(0..20, 1), 1).unwrap();
        leader.upsert_batch_live(docs(10..30, 2)).unwrap();
        for stop in 1.. {
            let _ = fs::remove_dir_all(&to);
            let mut copy = CopyDir::open(&to).unwrap();
            if pull(&leader, &mut copy, &mut { stop }).unwrap() {
                assert!(stop > 5);
                break;
            }
            drop(copy);
            for _ in 0..2 {
                let new = TalonEngine::open_or_create(&to, IndexSchema::default()).unwrap();
                assert_eq!(new.sizes().documents, 0, "stopped at step {stop}");
            }
        }
    }

    /// A copy is stopped at each step of the next state, and then its server takes the writes.
    #[test]
    fn a_new_leader_keeps_its_writes_whatever_the_copy_was_doing() {
        let dir = scratch("promoted");
        let (at, to) = (dir.0.join("leader"), dir.0.join("copy"));
        for stop in 1.. {
            for d in [&at, &to] {
                let _ = fs::remove_dir_all(d);
            }
            let leader = TalonEngine::create_empty(&at, IndexSchema::default()).unwrap();
            leader.upsert_batch_live(docs(0..30, 1)).unwrap();
            let mut copy = CopyDir::open(&to).unwrap();
            pull(&leader, &mut copy, &mut { usize::MAX }).unwrap();
            leader.flush_l0(1).unwrap();
            leader.upsert_batch_live(docs(20..40, 2)).unwrap();
            let done = pull(&leader, &mut copy, &mut { stop }).unwrap();
            drop(copy);
            let mut now = TalonEngine::open(&to).unwrap();
            for round in 3..6 {
                now.upsert_batch_live(docs(0..20, round)).unwrap();
                now.flush_l0(1).unwrap();
                now.upsert_batch_live(docs(10..25, round + 10)).unwrap();
                let wanted = content(&now);
                assert_eq!(content(&TalonEngine::open_read_only_live(&to).unwrap()), wanted);
                drop(now);
                now = TalonEngine::open(&to).unwrap();
                assert_eq!(content(&now), wanted, "stopped at step {stop}, round {round}");
            }
            if done {
                break;
            }
        }
    }
}
