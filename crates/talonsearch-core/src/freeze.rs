//! A frozen copy of an index, taken while another process may be writing to it.

use crate::checked::check_whole;
use crate::memtable::whole_writes;
use crate::schema::IndexSchema;
use crate::segment::SEGMENT_FILES;
use crate::shm::{ShmReader, ShmWriter};
use crate::{EngineCore, EngineManifest, TalonEngine};
use std::fs;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// What [`freeze`] made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frozen {
    pub generation: u64,
    pub documents: usize,
    /// Every file of the index, relative to its directory, in order.
    pub files: Vec<PathBuf>,
}

/// Creates a directory that only this user can enter, as an index may hold anything.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg_attr(not(unix), expect(unused_mut, reason = "only Unix has a mode to set"))]
    let mut new = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut new, 0o700);
    new.create(dir)
}

/// How long a step that Windows refuses for now is tried again.
const REFUSED: Duration = Duration::from_secs(10);

/// Windows refuses a file (error 5 or 32) while the writer is deleting it, or while a virus scanner or
/// another program has it open, which mostly takes moments. Elsewhere a refusal is one of rights.
fn is_refused_for_now(e: &io::Error) -> bool {
    cfg!(windows) && (e.kind() == ErrorKind::PermissionDenied || e.raw_os_error() == Some(32))
}

/// Runs `step` again while Windows refuses it for now, so it has to be one that can be run again.
pub fn again_while_refused<T>(step: impl Fn() -> io::Result<T>) -> io::Result<T> {
    let start = Instant::now();
    loop {
        match step() {
            Err(e) if is_refused_for_now(&e) && start.elapsed() < REFUSED => {
                std::thread::sleep(Duration::from_millis(10));
            }
            done => return done,
        }
    }
}

/// Deletes a directory that [`freeze`] made.
pub fn remove_copy(copy: &Path) -> io::Result<()> {
    again_while_refused(|| fs::remove_dir_all(copy))
}

/// The refusals of one copy, with those of the private index in it.
#[derive(Default)]
struct Refusals {
    first: Option<Instant>,
    count: u32,
    /// A step was refused for as long as one may be.
    spent: bool,
}

impl Refusals {
    /// Waits for a refusal once in all, as the directory around one that stays refused is refused too.
    fn step<T>(&mut self, step: impl Fn() -> io::Result<T>) -> io::Result<T> {
        if self.spent {
            return step();
        }
        again_while_refused(step).inspect_err(|e| self.spent |= is_refused_for_now(e))
    }

    /// Whether to begin again after `e`. Large indexes get a few tries too, each of which can take long.
    fn allow(&mut self, e: &io::Error) -> bool {
        self.count += 1;
        let first = *self.first.get_or_insert_with(Instant::now);
        is_refused_for_now(e) && !self.spent && (self.count <= 5 || first.elapsed() < REFUSED)
    }
}

/// Runs `attempt` until it gives something. `None` is for an index that changed meanwhile.
fn until_it_holds_still<T>(
    refusals: &mut Refusals,
    mut attempt: impl FnMut(&mut Refusals) -> io::Result<Option<T>>,
) -> io::Result<T> {
    let mut changes = 0;
    while changes < 200 {
        match attempt(refusals) {
            Ok(Some(done)) => return Ok(done),
            Ok(None) => {
                changes += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) if refusals.allow(&e) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("the index kept changing while it was copied"))
}

/// Puts the index in `root` as it is now into the new directory `to`, and opens it there to see that
/// it is whole. Writes to `root` go on meanwhile. The files of its segments never change, so they
/// are hard links where the file system has them. Later merges in `root` do not touch those. Refuses an
/// index of an earlier format, which has to be built again first, and a `to` that is there, which it leaves
/// as it is.
pub fn freeze(root: &Path, to: &Path) -> io::Result<Frozen> {
    freeze_with(root, to, &mut Refusals::default())
}

fn refuse_outdated(root: &Path, refusals: &mut Refusals) -> io::Result<()> {
    if refusals.step(|| TalonEngine::is_outdated(root))? {
        // The error names the command that builds it again.
        TalonEngine::open_read_only_live(root)?;
    }
    Ok(())
}

fn freeze_with(root: &Path, to: &Path, refusals: &mut Refusals) -> io::Result<Frozen> {
    refuse_outdated(root, refusals)?;
    let mut ahead = None;
    until_it_holds_still(refusals, |refusals| {
        // Windows can still be deleting the last try.
        refusals.step(|| create_private_dir(to))?;
        let frozen = try_freeze(root, to, refusals, &mut ahead, None);
        if let Ok(Some(_)) = frozen {
            return frozen;
        }
        refusals.step(|| fs::remove_dir_all(to))?;
        match frozen {
            // The writer has moved on, and may have deleted a file that was about to be linked.
            Err(e) if e.kind() == ErrorKind::NotFound && root.join("manifest.json").exists() => {
                Ok(None)
            }
            frozen => frozen,
        }
    })
}

/// The generation and log length that the writer published last. Fails when Windows refuses the file for now,
/// which says nothing about the index.
fn published(root: &Path) -> io::Result<Option<(u64, u64)>> {
    match ShmReader::open(&root.join("state.shm")) {
        Ok(state) => Ok(Some(state.snapshot_versions())),
        Err(e) if is_refused_for_now(&e) => Err(e),
        Err(_) => Ok(None),
    }
}

type Manifest = (SystemTime, u64, Vec<u8>);

/// When the manifest was written, which file it is, and what it says.
fn read_manifest(root: &Path) -> io::Result<Manifest> {
    let path = root.join("manifest.json");
    let file = crate::own_file::open_read_regular(&path)?;
    let m = file.metadata()?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&m);
    #[cfg(not(unix))]
    let inode = 0;
    let bytes = crate::own_file::read_regular(&path)?;
    Ok((m.modified()?, inode, bytes))
}

/// The private index beside one that is being copied, at a moment when both had the same writes.
struct Pair {
    stamp: crate::PrivateStamp,
    /// The generation and log length of the private index.
    version: (u64, u64),
    manifest: Manifest,
    /// Kept open, so that no other file can get its number.
    _file: fs::File,
}

/// Reads which state of the private index belongs to `primary`, which is published in `root`. `None` while a
/// write is in one of the two only. Takes moments, so that it finds a gap between writes that never end.
fn pair_of(root: &Path, private: &Path, primary: (u64, u64)) -> io::Result<Option<Pair>> {
    // A refused stamp would look like one that is not there, and so like a change.
    let stamp = crate::own_file::open_read_regular(&private.join(crate::PRIVATE_SYNC_FILE));
    if let Some(e) = stamp.err().filter(is_refused_for_now) {
        return Err(e);
    }
    let Some(stamp) = crate::read_private_sync(private).filter(|s| s.primary == primary) else {
        return Ok(None);
    };
    let file = crate::own_file::open_read_regular(&private.join("manifest.json"))?;
    let manifest = read_manifest(private)?;
    let Some(version) = published(private)? else { return Ok(None) };
    // A writer that opens an index with an older stamp, which does not name that state, writes a new one.
    let is_pair = stamp.companion == Some(version)
        && published(root)? == Some(primary)
        && crate::read_private_sync(private) == Some(stamp);
    Ok(is_pair.then_some(Pair { stamp, version, manifest, _file: file }))
}

/// `None` when the writer replaced the segments or the log meanwhile. `ahead` is what was published when the
/// log was first seen to go on after that. `at` is the state to copy, when that is known.
fn try_freeze(
    root: &Path,
    to: &Path,
    refusals: &mut Refusals,
    ahead: &mut Option<(u64, u64)>,
    at: Option<&Pair>,
) -> io::Result<Option<Frozen>> {
    // Kept open, so that no other file can get its number.
    let _manifest = crate::own_file::open_read_regular(&root.join("manifest.json"))?;
    crate::own_file::check_regular_if_present(&root.join("state.shm"))?;
    crate::own_file::check_regular_if_present(&root.join("l0.wal"))?;
    let read = read_manifest(root)?;
    let raw_manifest = &read.2;
    let manifest = EngineManifest::read(root, raw_manifest)?;
    if at.is_some_and(|at| at.manifest != read) {
        return Ok(None);
    }
    let before = match at {
        Some(at) => Some(at.version),
        None => published(root)?,
    };
    // The rules of a live reader (`load_reader_snapshot`). Bytes past the published length can belong
    // to a write that is about to fail. The whole log is right when no writer is left, or when the
    // writer stands between a new manifest and publishing it, as long as neither changes meanwhile.
    // This comes before the copies, which can be large, and which each further try makes again.
    let length = match before {
        Some((generation, length)) if at.is_some() => {
            if generation != manifest.generation {
                return Ok(None);
            }
            Some(length)
        }
        Some((generation, length)) if generation == manifest.generation => {
            let goes_on = EngineCore::log_goes_on(root, length)?;
            if goes_on && !EngineCore::has_writer(root)? {
                None
            } else {
                // A writer that has just opened the index after a power loss publishes the saved writes that
                // it finds. So what follows is left out only once this writer has published something.
                if goes_on && *ahead.get_or_insert((generation, length)) == (generation, length) {
                    EngineCore::wait_for_write(root, || published(root))?;
                    return Ok(None);
                }
                Some(length)
            }
        }
        None if EngineCore::has_writer(root)? => return Ok(None),
        _ => None,
    };
    let priv_src = root.join("private");
    let has_companion = || {
        fs::symlink_metadata(&priv_src).is_ok_and(|m| m.is_dir())
            && priv_src.join("manifest.json").exists()
    };
    // With both states known before anything is copied, writes can go on during the copies. Without a writer
    // there are none, and the private index can have saved writes that were never published.
    let pair = match before {
        Some(primary) if length.is_some() && has_companion() && EngineCore::has_writer(root)? => {
            let Some(pair) = pair_of(root, &priv_src, primary)? else { return Ok(None) };
            Some(pair)
        }
        _ => None,
    };
    fs::write(to.join("manifest.json"), raw_manifest)?;
    let mut files = vec![PathBuf::from("manifest.json"), PathBuf::from("l0.wal")];
    let schema_path = root.join("schema.json");
    crate::own_file::check_regular_if_present(&schema_path)?;
    if schema_path.exists() {
        let schema_bytes = crate::own_file::read_regular(&schema_path)?;
        fs::write(to.join("schema.json"), schema_bytes)?;
        files.push("schema.json".into());
    }
    let sync_path = root.join(crate::PRIVATE_SYNC_FILE);
    crate::own_file::check_regular_if_present(&sync_path)?;
    if sync_path.exists() {
        let sync_bytes = crate::own_file::read_regular(&sync_path)?;
        fs::write(to.join(crate::PRIVATE_SYNC_FILE), sync_bytes)?;
        files.push(crate::PRIVATE_SYNC_FILE.into());
    }
    for segment in &manifest.segments {
        fs::create_dir(to.join(&segment.name))?;
        let mut parts: Vec<PathBuf> = segment.tombstone_file.iter().map(PathBuf::from).collect();
        for file in SEGMENT_FILES {
            let file = Path::new(&segment.name).join(file);
            let full = root.join(&file);
            crate::own_file::check_regular_if_present(&full)?;
            if full.exists() {
                parts.push(file);
            }
        }
        for file in parts {
            let (from, to) = (root.join(&file), to.join(&file));
            crate::own_file::check_regular_if_present(&from)?;
            fs::hard_link(&from, &to).or_else(|_| {
                let mut src = crate::own_file::open_read_regular(&from)?;
                let mut dst = crate::own_file::create_anew(&to)?;
                io::copy(&mut src, &mut dst).map(|_| ())
            })?;
            files.push(file);
        }
    }
    files.sort_unstable();

    let mut log = Vec::new();
    match crate::own_file::open_read_regular(&root.join("l0.wal")) {
        Ok(f) => f.take(length.unwrap_or(u64::MAX)).read_to_end(&mut log).map(|_| ())?,
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    // The file too: an index that was put in place of this one can have the same generation.
    if read_manifest(root)? != read || length.is_none() && published(root)? != before {
        return Ok(None);
    }
    // A writer that came meanwhile can have begun a write, and not have published anything new.
    let left = length.is_none() && before.is_none_or(|b| b.0 == manifest.generation);
    if left && EngineCore::has_writer(root)? {
        return Ok(None);
    }
    let whole = whole_writes(&log);
    // What was published is whole, also when more follows it.
    let least = before.filter(|b| b.0 == manifest.generation).map_or(0, |b| b.1);
    if (whole as u64) < least {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "l0.wal is damaged, so its newest documents are missing; restore a backup, or open the index for writing to go on without them",
        ));
    }
    // The end of a write that was cut off, which the next writer drops too.
    log.truncate(whole);
    fs::write(to.join("l0.wal"), &log)?;
    // It is read twice more, and can be large.
    drop(log);
    let has_private = EngineCore::read_schema(to)?.fields.has_private();
    let mut priv_docs = None;
    if let Some(pair) = pair {
        refuse_outdated(&priv_src, refusals)?;
        let priv_to = to.join("private");
        refusals.step(|| create_private_dir(&priv_to))?;
        let Some(frozen) = try_freeze(&priv_src, &priv_to, refusals, &mut None, Some(&pair))?
        else {
            return Ok(None);
        };
        crate::write_private_sync(&priv_to, pair.stamp)?;
        priv_docs = Some(frozen.documents);
        files.extend(frozen.files.iter().map(|f| Path::new("private").join(f)));
        let sync_rel = Path::new("private").join(crate::PRIVATE_SYNC_FILE);
        if !files.contains(&sync_rel) {
            files.push(sync_rel);
        }
        files.sort_unstable();
        // Another index can have the same numbers.
        if read_manifest(root)? != read {
            return Ok(None);
        }
    // Asked anew: a writer can have built it again during the copies, and have closed the index since.
    } else if has_companion() {
        // The stamp must cover exactly the primary version being frozen; the frozen
        // copy carries that stamp, with companion evidence established from the frozen
        // contents when the source stamp is a legacy one without any.
        // A refused stamp would look like one that is not there, and so like a change.
        let stamp = crate::own_file::open_read_regular(&priv_src.join(crate::PRIVATE_SYNC_FILE));
        if let Err(e) = stamp {
            if is_refused_for_now(&e) {
                return Err(e);
            }
        }
        let expected_sync = crate::read_private_sync(&priv_src);
        if expected_sync.map(|s| s.primary) != Some((manifest.generation, whole as u64)) {
            return Ok(None);
        }
        let expected_sync = expected_sync.unwrap();
        let priv_before = published(&priv_src)?;
        // A legacy stamp carries no companion evidence; the freeze verified this exact
        // companion snapshot (the recheck below confirms `published` did not move), so
        // the copy gets evidence established from the frozen contents instead of the
        // absent-evidence form, which hydrated reads must refuse.
        let stamp_to_write = if expected_sync.companion.is_some() {
            expected_sync
        } else if let Some(companion) = priv_before {
            crate::PrivateStamp { primary: expected_sync.primary, companion: Some(companion) }
        } else {
            return Ok(None);
        };
        let priv_frozen = freeze_with(&priv_src, &to.join("private"), refusals)?;
        priv_docs = Some(priv_frozen.documents);
        for f in priv_frozen.files {
            files.push(Path::new("private").join(f));
        }
        crate::write_private_sync(&to.join("private"), stamp_to_write)?;
        let sync_rel = Path::new("private").join(crate::PRIVATE_SYNC_FILE);
        if !files.contains(&sync_rel) {
            files.push(sync_rel);
        }
        files.sort_unstable();
        // Re-check primary, `private/` SHM, and `primary.sync` after freezing `private/` so both
        // snapshots come from one quiet moment (including same-count in-place updates).
        if read_manifest(root)? != read
            || published(root)? != before
            || published(&priv_src)? != priv_before
            || crate::read_private_sync(&priv_src) != Some(expected_sync)
        {
            return Ok(None);
        }
    } else if has_private && EngineCore::has_writer(root)? {
        // Writer is mid-rebuild of `private/`; retry once it finishes.
        return Ok(None);
    }
    let documents = inspect_inner(to, false)?.documents;
    if priv_docs.is_some_and(|n| n != documents) {
        return Ok(None);
    }
    Ok(Some(Frozen { generation: manifest.generation, documents, files }))
}

/// What is in a directory that [`freeze`] made, or a copy of one.
#[derive(Debug)]
pub struct Contents {
    pub generation: u64,
    pub documents: usize,
    pub schema: IndexSchema,
}

/// Opens every segment and reads the log, all of which must be whole. Leaves a `state.shm`, which
/// readers need.
pub fn inspect(frozen: &Path) -> io::Result<Contents> {
    inspect_inner(frozen, true)
}

fn inspect_inner(frozen: &Path, check_private_count: bool) -> io::Result<Contents> {
    let schema_check = EngineCore::read_schema(frozen)?;
    let priv_docs = if schema_check.fields.has_private() {
        let priv_dir = frozen.join("private");
        if !fs::symlink_metadata(&priv_dir).is_ok_and(|m| m.is_dir())
            || !priv_dir.join("manifest.json").exists()
        {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "private companion index is missing from frozen copy",
            ));
        }
        Some(inspect_inner(&priv_dir, true)?.documents)
    } else {
        None
    };
    let generation = EngineCore::read_manifest(frozen)?.generation;
    let log = crate::own_file::read_regular(&frozen.join("l0.wal"))?;
    let length = log.len() as u64;
    if whole_writes(&log) != log.len() {
        return Err(io::Error::new(ErrorKind::InvalidData, "l0.wal is damaged"));
    }
    drop(log);
    drop(ShmWriter::open_or_create(&frozen.join("state.shm"), generation, length)?);
    let opened = TalonEngine::open_read_only_live(frozen)?;
    // One that is cut or missing does not keep an index from being opened.
    opened.snap.load().segments.iter().try_for_each(|seg| seg.check_found())?;
    let segments = &opened.snap.load().segments;
    segments.iter().try_for_each(|segment| segment.check_own())?;
    let (documents, schema) = (opened.sizes().documents, opened.schema().clone());
    if check_private_count && priv_docs.is_some_and(|n| n != documents) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "private companion index document count does not match primary",
        ));
    }
    Ok(Contents { generation, documents, schema })
}

/// An error if `file`, one of those in [`Frozen`], is a file of a segment that has changed since it was
/// written. Reads all of it. [`inspect`] finds only what is missing or cut.
pub fn check_file(frozen: &Path, file: &Path) -> io::Result<()> {
    if let Ok(rest) = file.strip_prefix("private") {
        return check_file(&frozen.join("private"), rest);
    }
    match (file.parent(), file.file_name().and_then(|name| name.to_str())) {
        (Some(segment), Some(name)) if segment != Path::new("") => {
            check_whole(&frozen.join(segment), name)
        }
        _ => Ok(()),
    }
}

/// Keeps every writer out of the index in `root` for as long as the result is held, without opening
/// the index, which may be damaged.
pub fn lock_out_writers(root: &Path) -> io::Result<fs::File> {
    EngineCore::acquire_writer_lock(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_query;
    use crate::DocInput;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[test]
    fn only_windows_refuses_for_now() {
        let refused = |e: io::Error| is_refused_for_now(&e);
        assert_eq!(refused(ErrorKind::PermissionDenied.into()), cfg!(windows));
        assert_eq!(refused(io::Error::from_raw_os_error(32)), cfg!(windows));
        assert!(!refused(ErrorKind::InvalidInput.into()));
        assert!(!refused(ErrorKind::NotFound.into()));
        assert!(!refused(ErrorKind::AlreadyExists.into()));
    }

    #[test]
    fn a_copy_stops_after_enough_changes_and_refusals_are_not_changes() {
        let mut left = 199;
        let held = until_it_holds_still(&mut Refusals::default(), |_| {
            left -= 1;
            match left {
                0.. => Ok(None),
                -1 if cfg!(windows) => Err(ErrorKind::PermissionDenied.into()),
                _ => Ok(Some(())),
            }
        });
        held.unwrap();
        let mut tries = 0;
        let moving = until_it_holds_still::<()>(&mut Refusals::default(), |_| {
            tries += 1;
            Ok(None)
        });
        assert!(moving.unwrap_err().to_string().contains("kept changing"));
        assert_eq!(tries, 200);
    }

    /// A power loss can take the last published length back, but not the writes that were saved.
    #[test]
    fn a_copy_has_every_saved_write_or_fails() {
        let dir = std::env::temp_dir().join(format!("talon_freeze_lock_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (root, to) = (dir.join("index"), dir.join("copy"));
        let eng = TalonEngine::create_empty(&root, IndexSchema::default()).unwrap();
        eng.upsert_batch_live(vec![doc(1, 1)]).unwrap();
        let (generation, length) = eng.version();
        eng.upsert_batch_live(vec![doc(2, 1)]).unwrap();
        drop(eng);
        drop(ShmWriter::open_or_create(&root.join("state.shm"), generation, length).unwrap());
        assert_eq!(published(&root).unwrap(), Some((generation, length)));
        // Something that cannot be opened as a file is in the place of the lock.
        let (lock, aside) = (root.join("writer.lock"), dir.join("aside"));
        fs::rename(&lock, &aside).unwrap();
        fs::create_dir(&lock).unwrap();
        let error = freeze(&root, &to).unwrap_err().to_string();
        assert!(error.contains("its newest documents could be missing"), "{error}");
        assert!(!to.exists());
        for read in [
            TalonEngine::open_read_only_live(&root).map(drop),
            crate::StoredDocs::open(&root).map(drop),
        ] {
            let error = read.unwrap_err().to_string();
            assert!(error.contains("its newest documents could be missing"), "{error}");
        }
        fs::remove_dir(&lock).unwrap();
        fs::rename(&aside, &lock).unwrap();
        assert_eq!(freeze(&root, &to).unwrap().documents, 2);
        let reader = TalonEngine::open_read_only_live(&root).unwrap();
        assert!(reader.get_doc(2).unwrap().is_some());
        // An open reader goes on with what it sees published, also when the log is longer.
        let eng = TalonEngine::open(&root).unwrap();
        eng.flush_l0(1).unwrap();
        eng.upsert_batch_live(vec![doc(3, 1)]).unwrap();
        fs::rename(&lock, &aside).unwrap();
        fs::create_dir(&lock).unwrap();
        let mut log = fs::File::options().append(true).open(root.join("l0.wal")).unwrap();
        io::Write::write_all(&mut log, b"not yet published").unwrap();
        assert!(reader.get_doc(3).unwrap().is_some());
        drop((reader, eng, log));
        fs::remove_dir(&lock).unwrap();
        fs::rename(&aside, &lock).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A writer opens an index after a power loss, and publishes the writes that it finds a little later.
    #[test]
    fn a_copy_waits_for_the_writes_that_a_new_writer_finds() {
        let dir = std::env::temp_dir().join(format!("talon_freeze_found_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (root, to) = (dir.join("index"), dir.join("copy"));
        let eng = TalonEngine::create_empty(&root, IndexSchema::default()).unwrap();
        eng.upsert_batch_live(vec![doc(1, 1)]).unwrap();
        let (generation, length) = eng.version();
        eng.upsert_batch_live(vec![doc(2, 1)]).unwrap();
        let whole = eng.version().1;
        drop(eng);
        let publish = |length| {
            drop(ShmWriter::open_or_create(&root.join("state.shm"), generation, length).unwrap());
        };
        publish(length);
        let writing = lock_out_writers(&root).unwrap();
        // It never publishes them, and the copy says that it is not whole.
        assert_eq!(freeze(&root, &to).unwrap_err().kind(), ErrorKind::TimedOut);
        assert!(!to.exists());
        // So does an export, and a bundle, which a reader that is open writes too.
        let reader = TalonEngine::open_read_only_live(&root).unwrap();
        let bundled = || {
            let mut file = Vec::new();
            reader.write_bundle(&mut file).map(|stats| stats.documents)
        };
        let copied = || freeze(&root, &to).map(|copy| copy.documents);
        let exported = || crate::StoredDocs::open(&root).map(|docs| docs.len());
        let copies: [&(dyn Fn() -> io::Result<usize> + Sync); 3] = [&copied, &exported, &bundled];
        for copy in copies {
            publish(length);
            std::thread::scope(|threads| {
                threads.spawn(|| {
                    // Longer than it takes to see that an index keeps changing.
                    std::thread::sleep(Duration::from_millis(1300));
                    publish(whole);
                });
                assert_eq!(copy().unwrap(), 2);
            });
        }
        // The writer stops before it publishes them. The reader has been open since before that write.
        publish(length);
        let reader = TalonEngine::open_read_only_live(&root).unwrap();
        assert_eq!(reader.stats().unwrap().1.documents, 1);
        drop(writing);
        assert_eq!(reader.write_bundle(&mut Vec::new()).unwrap().documents, 2);
        // One that comes while a copy is read changes nothing, whatever it does.
        let shm = ShmReader::open(&root.join("state.shm")).unwrap();
        for (publishes, goes) in [(false, false), (false, true), (true, false), (true, true)] {
            publish(length);
            let saved = EngineCore::saved_writes(&root, &shm).unwrap();
            assert!(saved.is_some());
            let mut reads = 0;
            let (_, docs) = EngineCore::until_one_moment(|| {
                EngineCore::load_at_one_moment(&root, &shm, saved, |access| {
                    reads += 1;
                    let writing = lock_out_writers(&root)?;
                    if publishes {
                        publish(whole);
                    }
                    let writing = (!goes).then_some(writing);
                    let end = EngineCore::wal_end(&root, generation, access)?;
                    drop(writing);
                    Ok((generation, end))
                })
            })
            .unwrap();
            assert_eq!(docs, whole, "publishes: {publishes}, goes: {goes}");
            assert_eq!(reads, if publishes { 2 } else { 1 });
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_directory_that_is_there_is_left_as_it_is() {
        let dir = std::env::temp_dir().join(format!("talon_freeze_there_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (root, to) = (dir.join("index"), dir.join("copy"));
        fs::create_dir_all(&to).unwrap();
        fs::write(to.join("theirs"), "kept").unwrap();
        drop(TalonEngine::create_empty(&root, IndexSchema::default()).unwrap());
        assert_eq!(freeze(&root, &to).unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(to.join("theirs")).unwrap(), b"kept");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Another program has a file open that it shares with nobody.
    #[cfg(windows)]
    #[test]
    fn a_copy_waits_for_a_file_that_another_program_has_open() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("talon_freeze_open_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let root = dir.join("index");
        let eng = TalonEngine::create_empty(&root, IndexSchema::default()).unwrap();
        eng.upsert_batch_live(vec![doc(1, 1)]).unwrap();
        drop(eng);
        let alone = |path: &Path| fs::File::options().read(true).share_mode(0).open(path).unwrap();
        let after = |file: fs::File| {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                drop(file);
            })
        };
        let to = dir.join("copy");
        for file in ["manifest.json", "schema.json", "l0.wal"] {
            let _ = fs::remove_dir_all(&to);
            let held = after(alone(&root.join(file)));
            assert_eq!(freeze(&root, &to).unwrap().documents, 1, "{file}");
            held.join().unwrap();
        }
        let eng = TalonEngine::open(&root).unwrap();
        eng.flush_l0(1).unwrap();
        // Windows refuses this to a file that a writer has mapped.
        drop(eng);
        let writing = lock_out_writers(&root).unwrap();
        // What a writer published is refused for longer than an index may keep changing.
        fs::remove_dir_all(&to).unwrap();
        let held = alone(&root.join("state.shm"));
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(4));
            drop(held);
        });
        assert_eq!(freeze(&root, &to).unwrap().documents, 1);
        release.join().unwrap();
        drop(writing);
        let folders = fs::read_dir(&root).unwrap().map(|entry| entry.unwrap().path());
        let segment = folders.filter(|path| path.join("meta.json").exists()).max().unwrap();
        fs::remove_dir_all(&to).unwrap();
        // A reader that opens the copy gives up on a part sooner than this.
        let held = alone(&segment.join("postings.bin"));
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            drop(held);
        });
        assert_eq!(freeze(&root, &to).unwrap().documents, 1);
        release.join().unwrap();
        let held = after(alone(&to.join("schema.json")));
        remove_copy(&to).unwrap();
        held.join().unwrap();
        assert!(!to.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_refusal_that_lasts_is_waited_for_once() {
        let mut refusals = Refusals::default();
        let refused = || io::Result::<()>::Err(io::Error::from_raw_os_error(32));
        let start = Instant::now();
        for _ in 0..3 {
            refusals.step(refused).unwrap_err();
        }
        assert!((REFUSED..REFUSED * 2).contains(&start.elapsed()), "{:?}", start.elapsed());
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_with_a_private_index_waits_once_for_a_file_that_stays_refused() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("talon_freeze_kept_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (root, to) = (dir.join("index"), dir.join("copy"));
        let fields = serde_json::json!({ "fields": { "title": "title", "notes": "private" } });
        let schema: IndexSchema = serde_json::from_value(fields).unwrap();
        let eng = TalonEngine::create_empty(&root, schema).unwrap();
        let docs = eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"secret"}]"#);
        eng.upsert_batch_live(docs.unwrap()).unwrap();
        drop(eng);
        let alone = |file: &str| {
            let path = root.join("private").join(file);
            fs::File::options().read(true).share_mode(0).open(path).unwrap()
        };
        let held = alone("manifest.json");
        let start = Instant::now();
        assert!(is_refused_for_now(&freeze(&root, &to).unwrap_err()));
        assert!(start.elapsed() < REFUSED * 2, "{:?}", start.elapsed());
        assert!(!to.exists());
        drop(held);
        // Longer than an index may keep changing.
        let held = alone(crate::PRIVATE_SYNC_FILE);
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(4));
            drop(held);
        });
        assert_eq!(freeze(&root, &to).unwrap().documents, 1);
        release.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    fn doc(id: u64, n: u64) -> DocInput {
        DocInput {
            id,
            title: format!("round{n}"),
            body: format!("text of {id}"),
            ..DocInput::default()
        }
    }

    /// The log of the other index is longer than what the first one published, with and without a writer. Windows
    /// does not rename a folder while a reader has files of it open.
    #[cfg(unix)]
    #[test]
    fn a_bundle_of_a_replaced_index_has_the_documents_of_before() {
        for has_writer in [true, false] {
            let dir = std::env::temp_dir()
                .join(format!("talon_replaced_bundle_{has_writer}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let (root, new) = (dir.join("index"), dir.join("new"));
            for (path, documents) in [(&root, 1), (&new, 5)] {
                let eng = TalonEngine::create_empty(path, IndexSchema::default()).unwrap();
                eng.upsert_batch_live((0..documents).map(|id| doc(id, 1)).collect()).unwrap();
            }
            let reader = TalonEngine::open_read_only_live(&root).unwrap();
            fs::rename(&root, dir.join("previous")).unwrap();
            fs::rename(&new, &root).unwrap();
            let writing = has_writer.then(|| lock_out_writers(&root).unwrap());
            assert_eq!(reader.write_bundle(&mut Vec::new()).unwrap().documents, 1);
            drop((reader, writing));
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Both indexes have the same generation, and the second's log is as long as the first's.
    #[cfg(unix)]
    #[test]
    fn a_reader_does_not_mix_in_an_index_that_replaced_its_own() {
        let dir = std::env::temp_dir().join(format!("talon_replaced_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let make = |name: &str, first: u64| {
            let eng = TalonEngine::create_empty(&dir.join(name), IndexSchema::default()).unwrap();
            eng.upsert_batch_live(vec![doc(first, 1)]).unwrap();
            eng.flush_l0(1).unwrap();
            eng
        };
        let (old, new) = (make("index", 1), make("new", 3));
        let reader = TalonEngine::open_read_only_live(&dir.join("index")).unwrap();
        let ids = || {
            let mut ids: Vec<u64> =
                reader.search(&parse_query("text", 9)).unwrap().hits.iter().map(|h| h.id).collect();
            ids.sort_unstable();
            ids
        };
        assert_eq!(ids(), [1]);
        old.upsert_batch_live(vec![doc(2, 1)]).unwrap();
        new.upsert_batch_live(vec![doc(4, 1)]).unwrap();
        let versions = |name: &str| published(&dir.join(name)).unwrap().unwrap();
        assert_eq!(versions("index"), versions("new"));
        drop((old, new));
        fs::rename(dir.join("index"), dir.join("previous")).unwrap();
        assert_eq!(ids(), [1]);
        fs::rename(dir.join("new"), dir.join("index")).unwrap();
        assert_eq!(ids(), [1]);
        assert_eq!(ids(), [1]);
        let opened_again = TalonEngine::open_read_only_live(&dir.join("index")).unwrap();
        assert_eq!(opened_again.sizes().documents, 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Every write gives all documents one new title, so a copy of any moment has one title.
    #[test]
    fn a_copy_under_writes_is_one_moment() {
        let dir = std::env::temp_dir().join(format!("talon_freeze_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let root = dir.join("index");
        let eng = TalonEngine::create_empty(&root, IndexSchema::default()).unwrap();
        eng.upsert_batch_live((1..=300).map(|id| doc(id, 0)).collect()).unwrap();
        let (stop, rounds) = (AtomicBool::new(false), AtomicU64::new(0));
        std::thread::scope(|s| {
            // Also when an assertion fails, or the scope would wait for the writer for good.
            struct Stop<'a>(&'a AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            let _stop = Stop(&stop);
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let n = rounds.fetch_add(1, Ordering::Relaxed) + 1;
                    eng.upsert_batch_live((1..=300).map(|id| doc(id, n)).collect()).unwrap();
                    if n % 3 == 0 {
                        eng.flush_l0(1).unwrap();
                    }
                    if n % 7 == 0 {
                        eng.compact(1).unwrap();
                    }
                }
            });
            for i in 0..100 {
                let last = rounds.load(Ordering::Relaxed);
                while rounds.load(Ordering::Relaxed) == last {
                    std::thread::yield_now();
                }
                let to = dir.join(format!("copy{i}"));
                let frozen = freeze(&root, &to).unwrap();
                assert_eq!(frozen.documents, 300);
                #[cfg(unix)]
                assert_eq!(
                    std::os::unix::fs::PermissionsExt::mode(
                        &fs::metadata(&to).unwrap().permissions()
                    ) & 0o777,
                    0o700
                );
                let copy = TalonEngine::open(&to).unwrap();
                let any = copy.search(&parse_query("text", 1)).unwrap().hits[0].id;
                let title = copy.get_doc(any).unwrap().unwrap().title;
                let mut same = parse_query(&title, 1);
                same.need_exact_total = true;
                assert_eq!(
                    copy.search(&same).unwrap().total_hits,
                    300,
                    "copy {i} mixes {title} with others"
                );
                drop(copy);
                remove_copy(&to).unwrap();
            }
        });
        drop(eng);
        // With no writer left.
        assert_eq!(freeze(&root, &dir.join("last")).unwrap().documents, 300);
        assert_eq!(
            freeze(&dir.join("none"), &dir.join("x")).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Freezing a healthy legacy-format index (16-byte stamp, no companion evidence)
    /// produces a copy whose stamp evidence is established from the frozen contents, so
    /// hydrated searches work on the copy; a current-format stamp round-trips unchanged.
    #[test]
    fn freeze_of_legacy_stamp_establishes_companion_evidence() {
        let dir = std::env::temp_dir().join(format!("talon_freeze_leg_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let root = dir.join("index");
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&root, schema).unwrap();
        let docs =
            eng.mapper().parse_docs(br#"[{"id":1,"title":"Item","notes":"secretterm"}]"#).unwrap();
        eng.upsert_batch_live(docs).unwrap();
        let (gen, off) = eng.version();
        let mut legacy = [0u8; 16];
        legacy[..8].copy_from_slice(&gen.to_le_bytes());
        legacy[8..].copy_from_slice(&off.to_le_bytes());
        fs::write(root.join("private").join(crate::PRIVATE_SYNC_FILE), legacy).unwrap();
        drop(eng);
        let copy = dir.join("copy");
        freeze(&root, &copy).unwrap();
        let stamp = crate::read_private_sync(&copy.join("private")).unwrap();
        assert_eq!(stamp.primary, (gen, off));
        assert!(stamp.companion.is_some(), "frozen copy must carry companion evidence: {stamp:?}");
        let reader = TalonEngine::open_read_only_live(&copy).unwrap();
        let mut req = parse_query("secretterm", 10);
        req.include_private = true;
        req.include_docs = true;
        assert_eq!(reader.search(&req).unwrap().total_hits, 1);
        assert_eq!(reader.search_unclamped(&req).unwrap().total_hits, 1);
        drop(reader);
        // A current-format stamp round-trips through a second freeze unchanged.
        let copy2 = dir.join("copy2");
        freeze(&copy, &copy2).unwrap();
        assert_eq!(crate::read_private_sync(&copy2.join("private")), Some(stamp));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// After a power loss the saved writes of the private index can be more than its `state.shm` says.
    #[test]
    fn a_copy_without_a_writer_has_every_saved_write_of_the_private_index() {
        let dir = std::env::temp_dir().join(format!("talon_freeze_lost_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let root = dir.join("index");
        let fields = serde_json::json!({ "fields": { "title": "title", "notes": "private" } });
        let eng =
            TalonEngine::create_empty(&root, serde_json::from_value(fields).unwrap()).unwrap();
        let write = |word: &str| {
            let doc = format!(r#"[{{"id":1,"title":"t","notes":"{word}"}}]"#);
            eng.upsert_batch_live(eng.mapper().parse_docs(doc.as_bytes()).unwrap()).unwrap();
        };
        write("before");
        let private = root.join("private");
        let earlier = published(&private).unwrap().unwrap();
        write("after");
        drop(eng);
        let stamp = crate::read_private_sync(&private).unwrap();
        // An older stamp does not name the state of the private index.
        for (companion, lost) in [(stamp.companion, false), (stamp.companion, true), (None, false)]
        {
            crate::write_private_sync(&private, crate::PrivateStamp { companion, ..stamp })
                .unwrap();
            let state = private.join("state.shm");
            fs::remove_file(&state).unwrap();
            if !lost {
                drop(ShmWriter::open_or_create(&state, earlier.0, earlier.1).unwrap());
            }
            let to = dir.join("copy");
            freeze(&root, &to).unwrap();
            let copy = TalonEngine::open_read_only_live(&to).unwrap();
            let mut req = parse_query("after", 1);
            req.include_private = true;
            let found = copy.search(&req).unwrap().total_hits;
            assert_eq!(found, 1, "{companion:?}, lost: {lost}");
            drop(copy);
            remove_copy(&to).unwrap();
            if lost {
                drop(ShmWriter::open_or_create(&state, earlier.0, earlier.1).unwrap());
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// One that is built again begins with the same numbers, but with a shorter log.
    /// Windows does not rename a folder while a reader has files of it open.
    #[cfg(unix)]
    #[test]
    fn a_private_index_that_was_replaced_during_the_copy_is_a_change() {
        let dir = std::env::temp_dir().join(format!("talon_freeze_swap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let root = dir.join("index");
        let fields = serde_json::json!({ "fields": { "title": "title", "notes": "private" } });
        let eng =
            TalonEngine::create_empty(&root, serde_json::from_value(fields).unwrap()).unwrap();
        let private = root.join("private");
        fs::create_dir(dir.join("empty")).unwrap();
        for file in ["manifest.json", "schema.json", "l0.wal"] {
            if private.join(file).exists() {
                fs::copy(private.join(file), dir.join("empty").join(file)).unwrap();
            }
        }
        let doc = br#"[{"id":1,"title":"t","notes":"secret"}]"#;
        eng.upsert_batch_live(eng.mapper().parse_docs(doc).unwrap()).unwrap();
        let pair = pair_of(&root, &private, published(&root).unwrap().unwrap()).unwrap().unwrap();
        drop(eng);
        let copy = |to: &str| {
            fs::create_dir(dir.join(to)).unwrap();
            let refusals = &mut Refusals::default();
            try_freeze(&private, &dir.join(to), refusals, &mut None, Some(&pair))
        };
        assert_eq!(copy("one").unwrap().unwrap().documents, 1);
        fs::rename(&private, dir.join("old")).unwrap();
        fs::rename(dir.join("empty"), &private).unwrap();
        assert!(copy("two").unwrap().is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A large log takes longer to copy than the time between two writes.
    #[test]
    fn a_copy_with_a_private_index_does_not_wait_for_the_writes_to_end() {
        let dir = std::env::temp_dir().join(format!("talon_freeze_busy_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let root = dir.join("index");
        let fields = serde_json::json!({ "fields": { "title": "title", "notes": "private" } });
        let eng =
            TalonEngine::create_empty(&root, serde_json::from_value(fields).unwrap()).unwrap();
        let write = |ids: std::ops::Range<u64>, word: &str| {
            let docs: Vec<String> = ids
                .map(|id| format!(r#"{{"id":{id},"title":"{word}","notes":"secret{word}"}}"#))
                .collect();
            let docs = eng.mapper().parse_docs(format!("[{}]", docs.join(",")).as_bytes());
            eng.upsert_batch_live(docs.unwrap()).unwrap();
        };
        write(1..20_001, "old");
        let (stop, writes) = (AtomicBool::new(false), AtomicU64::new(0));
        let (done, during) = std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let n = writes.fetch_add(1, Ordering::Relaxed) + 1;
                    write(1..2, &format!("new{n}"));
                    std::thread::sleep(Duration::from_millis(2));
                }
            });
            let first = writes.load(Ordering::Relaxed);
            let done = freeze(&root, &dir.join("copy"));
            stop.store(true, Ordering::Relaxed);
            (done, writes.load(Ordering::Relaxed) - first)
        });
        assert_eq!(done.unwrap().documents, 20_000);
        assert!(during > 1, "no write came during the copy");
        let copy = TalonEngine::open_read_only_live(&dir.join("copy")).unwrap();
        let title = copy.get_doc(1).unwrap().unwrap().title;
        let mut req = parse_query(&format!("secret{title}"), 1);
        req.include_private = true;
        assert!(copy.search(&req).unwrap().total_hits > 0, "the private index has no {title}");
        drop((copy, eng));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Freezing an index with `private` fields under concurrent writes (both count-changing and
    /// same-count in-place updates) retries cleanly instead of aborting with `InvalidData` or
    /// capturing split-moment primary/`private/` pairs.
    #[test]
    fn private_freeze_retries_under_live_writes_and_in_place_updates() {
        let dir = std::env::temp_dir().join(format!("talon_freeze_priv_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let root = dir.join("index");
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "title": "title", "notes": "private" }
        }))
        .unwrap();
        let eng = TalonEngine::create_empty(&root, schema).unwrap();
        let make_batch = |round: u64| {
            let lines: Vec<String> = (1..=40)
                .map(|id| {
                    format!(r#"{{"id":{id},"title":"round{round}","notes":"secret{round}"}}"#)
                })
                .collect();
            eng.mapper().parse_docs(format!("[{}]", lines.join(",")).as_bytes()).unwrap()
        };
        eng.upsert_batch_live(make_batch(0)).unwrap();
        let (stop, rounds) = (AtomicBool::new(false), AtomicU64::new(0));
        std::thread::scope(|s| {
            struct Stop<'a>(&'a AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            let _stop = Stop(&stop);
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let n = rounds.fetch_add(1, Ordering::Relaxed) + 1;
                    // Same-count in-place update of all 40 docs.
                    eng.upsert_batch_live(make_batch(n)).unwrap();
                    // Count-changing add + delete.
                    let extra = eng
                        .mapper()
                        .parse_docs(
                            format!(r#"[{{"id":99,"title":"extra{n}","notes":"extrasec{n}"}}]"#)
                                .as_bytes(),
                        )
                        .unwrap();
                    eng.upsert_batch_live(extra).unwrap();
                    eng.delete_live(99).unwrap();
                    if n % 4 == 0 {
                        eng.flush_l0(1).unwrap();
                    }
                }
            });
            for i in 0..25 {
                let last = rounds.load(Ordering::Relaxed);
                while rounds.load(Ordering::Relaxed) == last {
                    std::thread::yield_now();
                }
                let to = dir.join(format!("copy{i}"));
                let frozen = freeze(&root, &to).unwrap();
                assert!(frozen.documents == 40 || frozen.documents == 41, "copy {i}");
                let copy = TalonEngine::open_read_only_live(&to).unwrap();
                let doc1 = copy.get_doc(1).unwrap().unwrap();
                let round_num = doc1.title.strip_prefix("round").unwrap();
                let mut priv_req = parse_query(&format!("secret{round_num}"), 50);
                priv_req.include_private = true;
                priv_req.need_exact_total = true;
                assert_eq!(
                    copy.search(&priv_req).unwrap().total_hits,
                    40,
                    "copy {i} primary title={} did not match private/ secret{round_num}",
                    doc1.title
                );
                drop(copy);
                remove_copy(&to).unwrap();
            }
        });
        drop(eng);
        fs::remove_dir_all(&dir).unwrap();
    }
}
