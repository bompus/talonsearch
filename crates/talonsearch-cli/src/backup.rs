//! `talonsearch backup`, `list-backups` and `restore`.
//!
//! A store holds each file once, under the SHA-256 of its content, and one list per backup. A file that
//! zstd makes a tenth smaller or more is stored packed, still under the hash of its content:
//!
//! ```text
//! files/3f/3f9a...                                a file of an index
//! files/c0/c07b....zst                            one that is packed
//! indexes/products/2026-12-22T17-00-00.000Z.json  a backup: the names, sizes and hashes of its files
//! talonsearch-backups                             makes the directory ours; locked while it is used
//! new                                             what a backup is writing
//! ```
//!
//! A segment never changes, so it is stored once however many backups have it, and every backup is
//! complete by itself. The list is written last: without it there is no backup.

use crate::config::{fail, in_use, lock, refuse_foreign, Config, IndexConfig};
use crate::db::forget_position;
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use talonsearch_core::freeze::{
    again_while_refused, check_file, create_private_dir, freeze, inspect, lock_out_writers,
    remove_copy, Frozen,
};
use talonsearch_core::own_file::open_or_create;
use talonsearch_core::{is_file_of_index, sync_dir, unpack_frames, FramePacker};

const FORMAT: u32 = 1;
/// The file that says a directory is a store.
const MARK: &str = "talonsearch-backups";
/// At the end of the name of a packed file.
const PACKED: &str = ".zst";
/// A stored file is read again when the last time was longer ago than this. That time is the
/// modification time of the file.
const CHECK_EVERY: Duration = Duration::from_hours(24);
/// How many files are restored at once.
const AT_ONCE: usize = 4;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    /// The layout of this list. A later one is refused.
    format: u32,
    /// Of `backup`, as compact JSON.
    sha256: String,
    backup: Backup,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Backup {
    pub(crate) index: String,
    /// When it was taken, in UTC. Also the name of the list.
    pub(crate) at: String,
    pub(crate) documents: usize,
    generation: u64,
    /// The build that made it.
    version: String,
    files: BTreeMap<String, StoredFile>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredFile {
    size: u64,
    sha256: String,
    /// Its size in the store, if it is packed. It can be another one by now: a later backup that finds
    /// the file damaged stores it again, perhaps with another zstd.
    #[serde(skip_serializing_if = "Option::is_none")]
    packed: Option<u64>,
}

impl StoredFile {
    fn name(&self) -> String {
        format!("{}{}", self.sha256, if self.packed.is_some() { PACKED } else { "" })
    }

    fn path(&self, root: &Path) -> PathBuf {
        root.join("files").join(&self.sha256[..2]).join(self.name())
    }

    fn stored(&self) -> u64 {
        self.packed.unwrap_or(self.size)
    }
}

impl Backup {
    /// The size of the index, and what its files take in the store, where other backups may share them.
    pub(crate) fn bytes(&self) -> (u64, u64) {
        let size = self.files.values().map(|f| f.size).fold(0, u64::saturating_add);
        // Segments can share a dictionary, which is stored once.
        let files: BTreeMap<_, _> = self.files.values().map(|f| (f.name(), f.stored())).collect();
        (size, files.into_values().fold(0, u64::saturating_add))
    }

    fn sha256(&self) -> io::Result<String> {
        let raw = serde_json::to_vec(self).map_err(io::Error::other)?;
        copy_hashed(&mut raw.as_slice(), &mut io::sink())
    }
}

/// Where backups are.
pub(crate) struct Store {
    /// May be on another disk or a network mount.
    root: PathBuf,
}

impl Store {
    pub(crate) fn new(at: &str) -> io::Result<Self> {
        if at.contains("://") {
            return Err(fail(
                "backups are in a directory; copy that to a bucket with a tool such as rclone",
            ));
        }
        Ok(Self { root: PathBuf::from(at) })
    }

    /// Keeps other backups, and so any deleting, out of the store. Makes an empty or missing
    /// directory a store, and refuses one with other files, as backups delete what they do not need.
    fn lock_for_backup(&self, data_dir: &Path) -> io::Result<File> {
        let root = &self.root;
        // Before anything is created.
        let whole = std::path::absolute(root)?;
        refuse_inside(data_dir, root, whole.ancestors().find_map(|dir| dir.canonicalize().ok()))?;
        make_dir(root)?;
        // Now that `..` can be followed.
        refuse_inside(data_dir, root, Some(whole.canonicalize()?))?;
        let mark = root.join(MARK);
        if !mark.exists() && !names_in(root)?.is_empty() {
            return Err(fail(format!(
                "{} has other files in it; give a new or an empty directory",
                root.display()
            )));
        }
        let file = private().read(true).create(true).open(mark)?;
        lock(&file, false, "another backup to this directory is running")?;
        Ok(file)
    }

    /// Keeps files from being deleted while they are read. A store without the file has none that
    /// deletes, such as a copy on a read-only disk.
    fn lock_for_restore(&self) -> io::Result<Option<File>> {
        let mark = self.root.join(MARK);
        let file = match File::open(&mark) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", mark.display()))),
        };
        lock(&file, true, "a backup to this directory is running")?;
        Ok(Some(file))
    }

    /// The directory with the lists of an index.
    fn lists(&self, index: &str) -> PathBuf {
        self.root.join("indexes").join(index)
    }

    fn list(&self, index: &str, at: &str) -> PathBuf {
        self.lists(index).join(format!("{at}.json"))
    }

    /// Creates the file that `keep` gives its name.
    fn create_new(&self) -> io::Result<File> {
        let new = self.root.join("new");
        match fs::remove_file(&new) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        private().create_new(true).open(new)
    }

    /// Writes a new file that `keep` can give its name. `like` is the one of the last backup.
    fn write_new(
        &self,
        from: &mut File,
        packer: &mut FramePacker,
        like: Option<&StoredFile>,
    ) -> io::Result<StoredFile> {
        let mut to = self.create_new()?;
        let (mut hash, mut size) = (Context::new(&SHA256), 0);
        packer.pack(from, &mut to, &mut |part| {
            hash.update(part);
            size += part.len() as u64;
        })?;
        let sha256 = hex(hash.finish().as_ref());
        let mut packed = Some(to.stream_position()?).filter(|p| size > 0 && p * 10 <= size * 9);
        if let Some(like) = like.filter(|f| f.sha256 == sha256) {
            // It is damaged or gone, and earlier backups look for it in this form.
            packed = like.packed.and(Some(to.stream_position()?));
        }
        if packed.is_none() {
            from.rewind()?;
            to.set_len(0)?;
            to.rewind()?;
            if copy_hashed(from, &mut to)? != sha256 {
                return Err(fail(
                    "a file was not the same when read again: the disk may be failing",
                ));
            }
        }
        to.sync_all()?;
        Ok(StoredFile { size, sha256, packed })
    }

    /// Gives the new file its name. A power loss can undo that until its directory is synced.
    fn keep(&self, path: &Path) -> io::Result<()> {
        make_dir(path.parent().unwrap_or(&self.root))?;
        fs::rename(self.root.join("new"), path)
    }

    /// Writes the list of a backup, all of whose files are there, so that a power loss cannot leave
    /// it without one of them.
    fn put_list(&self, list: &List) -> io::Result<()> {
        let root = &self.root;
        let backup = &list.backup;
        let files = root.join("files");
        // Also those of files that an earlier backup stored, as it may have been stopped before this.
        let mut dirs: HashSet<PathBuf> =
            backup.files.values().map(|f| files.join(&f.sha256[..2])).collect();
        dirs.insert(files);
        dirs.insert(root.clone());
        dirs.iter().try_for_each(|d| sync_dir(d))?;
        let mut new = self.create_new()?;
        new.write_all(&serde_json::to_vec(list).map_err(io::Error::other)?)?;
        new.sync_all()?;
        self.keep(&self.list(&backup.index, &backup.at))?;
        sync_dir(&self.lists(&backup.index))?;
        sync_dir(&root.join("indexes"))?;
        sync_dir(root)
    }

    /// The file as the store has it, if it is there and whole. Reads it when that has not been done for
    /// a while, or when it is packed and `like`, the one of the last backup, had another size.
    fn find(
        &self,
        sha256: &str,
        size: u64,
        like: Option<&StoredFile>,
    ) -> io::Result<Option<StoredFile>> {
        for is_packed in [true, false] {
            let mut file =
                StoredFile { size, sha256: sha256.to_owned(), packed: is_packed.then_some(0) };
            let path = file.path(&self.root);
            let Ok(m) = fs::metadata(&path) else {
                continue;
            };
            file.packed = is_packed.then_some(m.len());
            let is_known = if is_packed { like == Some(&file) } else { m.len() == size };
            if is_known && m.modified()?.elapsed().is_ok_and(|age| age < CHECK_EVERY) {
                return Ok(Some(file));
            }
            if unpack(File::open(&path)?, &file, &mut io::sink())? {
                // If this does not work, it is read again the next time.
                let _ = File::options()
                    .write(true)
                    .open(&path)
                    .and_then(|f| f.set_modified(SystemTime::now()));
                return Ok(Some(file));
            }
        }
        Ok(None)
    }

    /// When the backups of `index` were taken, oldest first.
    fn times(&self, index: &str) -> io::Result<Vec<String>> {
        let mut times = Vec::new();
        for name in names_in(&self.lists(index))? {
            if let Some(at) = name.strip_suffix(".json").filter(|at| is_time_name(at)) {
                times.push(at.to_owned());
            }
        }
        times.sort_by_cached_key(|at| moment(at));
        Ok(times)
    }

    fn read(&self, index: &str, at: &str) -> io::Result<Backup> {
        let path = self.list(index, at);
        let bad = |e: String| {
            // It can have a name from the list in it, of any length.
            let e: String = e.chars().take(200).collect();
            fail(format!("{} is not a usable backup: {e}", path.display()))
        };
        let raw = fs::read(&path)?;
        let raw: serde_json::Value =
            serde_json::from_slice(&raw).map_err(|e| bad(e.to_string()))?;
        if raw["format"].as_u64().is_some_and(|f| f > u64::from(FORMAT)) {
            return Err(bad("it was made by a later version of talonsearch".to_owned()));
        }
        let list: List = serde_json::from_value(raw).map_err(|e| bad(e.to_string()))?;
        let backup = list.backup;
        if list.format != FORMAT || list.sha256 != backup.sha256()? {
            return Err(bad("it is damaged".to_owned()));
        }
        if backup.index != index || backup.at != at {
            return Err(bad(format!("it is the one of `{}` from {}", backup.index, backup.at)));
        }
        if let Some(name) =
            ["manifest.json", "l0.wal"].iter().find(|n| !backup.files.contains_key(**n))
        {
            return Err(bad(format!("it has no {name}")));
        }
        for (name, f) in &backup.files {
            if !is_file_of_index(name) || !is_hash(&f.sha256) {
                return Err(bad(format!("it names the file {name:?}")));
            }
        }
        Ok(backup)
    }

    /// Calls `found` with the time and the backup of each of `index`, oldest first, or with why it
    /// cannot be read. One at a time, as the list of files in each can be long.
    pub(crate) fn each_backup(
        &self,
        index: &str,
        mut found: impl FnMut(&str, io::Result<Backup>),
    ) -> io::Result<()> {
        if !talonsearchd::is_valid_index_name(index) {
            return Err(fail(format!("{index:?} is not the name of an index")));
        }
        for at in self.times(index)? {
            match self.read(index, &at) {
                // Deleted a moment ago.
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                backup => found(&at, backup),
            }
        }
        Ok(())
    }

    /// Or a wrong path, or a disk that is not mounted, would look like a store without backups.
    pub(crate) fn refuse_unreadable(&self) -> io::Result<()> {
        fs::read_dir(&self.root)
            .map(drop)
            .map_err(|e| fail(format!("cannot read {}: {e}", self.root.display())))
    }

    pub(crate) fn indexes(&self) -> io::Result<Vec<String>> {
        self.refuse_unreadable()?;
        let mut names = names_in(&self.root.join("indexes"))?;
        names.retain(|n| talonsearchd::is_valid_index_name(n));
        names.sort_unstable();
        Ok(names)
    }

    /// Deletes the backups of `index` that are older than the newest `keep` with documents, then the
    /// files that no backup of any index has. Returns how many backups went. Nothing goes when any
    /// list cannot be read, since it may be the one that needs a file.
    fn prune(&self, index: &str, keep: usize) -> io::Result<usize> {
        let root = &self.root;
        let times = self.times(index)?;
        if times.len() <= keep {
            return Ok(0);
        }
        let mut old =
            times.iter().map(|at| self.read(index, at)).collect::<io::Result<Vec<_>>>()?;
        // Empty ones do not count, or those of an index that was lost and began again would push out
        // the good ones as soon as it has documents.
        let mut full = (0..old.len()).rev().filter(|&i| old[i].documents > 0);
        let Some(first) = full.nth(keep.saturating_sub(1)).filter(|&i| i > 0) else {
            return Ok(0);
        };
        let mut kept = old.split_off(first);
        for name in self.indexes()?.iter().filter(|name| *name != index) {
            for at in self.times(name)? {
                kept.push(self.read(name, &at)?);
            }
        }
        let used: HashSet<_> =
            kept.into_iter().flat_map(|b| b.files.into_values()).map(|f| f.name()).collect();
        for b in &old {
            fs::remove_file(self.list(index, &b.at))?;
        }
        // Before the files go, or a power loss could bring back a list without them.
        sync_dir(&self.lists(index))?;
        let files = root.join("files");
        for start in names_in(&files)? {
            for name in names_in(&files.join(&start))? {
                let is_ours = is_hash(name.strip_suffix(PACKED).unwrap_or(&name));
                if is_ours && name.starts_with(&start) && !used.contains(&name) {
                    fs::remove_file(files.join(&start).join(name))?;
                }
            }
        }
        Ok(old.len())
    }
}

fn refuse_inside(data_dir: &Path, root: &Path, dir: Option<PathBuf>) -> io::Result<()> {
    if dir.is_some_and(|dir| data_dir.canonicalize().is_ok_and(|d| dir.starts_with(d))) {
        return Err(fail(format!(
            "{} is inside `data_dir`; back up to another directory",
            root.display()
        )));
    }
    Ok(())
}

/// The names in a directory, or none when there is no such directory.
pub(crate) fn names_in(dir: &Path) -> io::Result<Vec<String>> {
    match fs::read_dir(dir) {
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(Vec::new())
        }
        entries => entries?.map(|e| Ok(e?.file_name().to_string_lossy().into_owned())).collect(),
    }
}

fn is_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn copy_hashed(from: &mut dyn Read, to: &mut dyn Write) -> io::Result<String> {
    let mut hash = Context::new(&SHA256);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = match from.read(&mut buf) {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            n => n?,
        };
        if n == 0 {
            return Ok(hex(hash.finish().as_ref()));
        }
        hash.update(&buf[..n]);
        to.write_all(&buf[..n])?;
    }
}

/// Writes what is in a stored file to `to`, but no more than its size. Returns whether it is whole.
fn unpack(from: File, file: &StoredFile, to: &mut dyn Write) -> io::Result<bool> {
    let mut from: Box<dyn Read> =
        if file.packed.is_some() { Box::new(unpack_frames(from)?) } else { Box::new(from) };
    let mut read = || -> io::Result<bool> {
        let mut part = from.by_ref().take(file.size);
        let is_right = copy_hashed(&mut part, to)? == file.sha256 && part.limit() == 0;
        Ok(is_right && from.read(&mut [0])? == 0)
    };
    match read() {
        // Of zstd, not of the system.
        Err(e) if e.raw_os_error().is_none() => Ok(false),
        done => done,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// For a file that only this user can read, as an index may hold anything.
pub(crate) fn private() -> OpenOptions {
    let mut o = OpenOptions::new();
    o.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o
}

/// Creates a directory and those above it, for this user only, so that they survive a power loss.
fn make_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    let above = dir.parent().unwrap_or(Path::new(""));
    make_dir(above)?;
    match create_private_dir(dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    sync_dir(if above.as_os_str().is_empty() { Path::new(".") } else { above })
}

/// The hashes of an index's segment files from its last backup, so that the next one need not read
/// them. Kept beside the index, and locked by the backup that uses it.
struct Known {
    file: File,
    files: BTreeMap<String, (String, String)>,
}

impl Known {
    fn open(cfg: &Config, idx: &IndexConfig) -> io::Result<Self> {
        let path = cfg.data_dir.join(format!(".{}.backup.json", idx.name));
        let mut file = open_or_create(&path)?;
        lock(&file, false, "another backup of it is running")?;
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;
        // Without them, or with half a file, everything is read.
        Ok(Self { file, files: serde_json::from_slice(&raw).unwrap_or_default() })
    }

    fn save(&mut self, files: &BTreeMap<String, (String, String)>) -> io::Result<()> {
        if self.files != *files {
            self.file.set_len(0)?;
            self.file.rewind()?;
            self.file.write_all(&serde_json::to_vec(files).map_err(io::Error::other)?)?;
        }
        Ok(())
    }
}

/// Changes whenever a file of a segment is another one. `None` where the system cannot tell.
fn seen_as(name: &str, path: &Path) -> io::Result<Option<String>> {
    let m = fs::metadata(path)?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&m);
    #[cfg(not(unix))]
    let inode = 0;
    if inode == 0 || !name.starts_with("seg_") {
        return Ok(None);
    }
    let changed = m.modified()?.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    Ok(Some(format!("{inode}-{changed}-{}", m.len())))
}

/// `2026-12-22T17-00-00.000Z`: sorts by time, and works as a file name everywhere.
fn time_name(at: SystemTime) -> String {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (secs, ms) = (since.as_secs(), since.subsec_millis());
    let (days, s) = (secs / 86_400, secs % 86_400);
    // Days to a date, counting years from March so that a leap day comes last.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + u64::from(month <= 2);
    let (hour, minute, second) = (s / 3600, s / 60 % 60, s % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}-{minute:02}-{second:02}.{ms:03}Z")
}

/// Reads a time in UTC such as `2026-12-22`, `2026-12-22T17:00` or the name of a list, and returns
/// the start of the list names it stands for.
fn parse_time(s: &str) -> Option<String> {
    let s = s.strip_suffix('Z').filter(|s| s.len() > 10).unwrap_or(s);
    let form = b"0000-00-00T00-00-00.000";
    let fits = matches!(s.len(), 10 | 13 | 16 | 19 | 23)
        && s.bytes().zip(form).enumerate().all(|(i, (b, f))| match f {
            b'0' => b.is_ascii_digit(),
            b'-' if i > 10 => matches!(b, b':' | b'-'),
            f => b == *f,
        });
    if !fits {
        return None;
    }
    let part = |at: usize| s.get(at..at + 2).map_or(Some(0), |p| p.parse::<u32>().ok());
    let year: u32 = s.get(..4)?.parse().ok()?;
    let days = match part(5)? {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    };
    let valid =
        (1..=days).contains(&part(8)?) && part(11)? < 24 && part(14)? < 60 && part(17)? < 60;
    valid.then(|| s.replace(':', "-"))
}

/// Also a name without milliseconds, or `prune` would delete the files of such a backup.
fn is_time_name(s: &str) -> bool {
    matches!(s.len(), 20 | 24) && parse_time(s).is_some_and(|t| s == format!("{t}Z"))
}

/// What the names of lists are compared by, as some have no milliseconds: `2026-12-22T17-00-00.000`.
fn moment(name: &str) -> String {
    let at = name.trim_end_matches('Z');
    if at.contains('.') {
        at.to_owned()
    } else {
        format!("{at}.000")
    }
}

/// What one `backup` did.
pub(crate) struct Taken {
    pub(crate) backup: Backup,
    /// Bytes that the store did not have yet.
    pub(crate) stored: u64,
    pub(crate) deleted: usize,
}

pub(crate) fn take(
    cfg: &Config,
    idx: &IndexConfig,
    store: &Store,
    keep: Option<usize>,
) -> io::Result<Taken> {
    let dir = cfg.built(idx)?.ok_or_else(|| fail("it has not been built yet"))?;
    if talonsearch_core::bundle::is_private_companion_dir(&dir) {
        return Err(fail(
            "cannot back up a `private/` companion index directly; back up its parent index instead",
        ));
    }
    let _lock = store.lock_for_backup(&cfg.data_dir)?;
    // Its lock also keeps others from `frozen_dir`, until that is gone.
    let mut known = Known::open(cfg, idx)?;
    let last = store.times(&idx.name)?.pop();
    let mut at = time_name(SystemTime::now());
    if let Some(last) = &last {
        if moment(last) > moment(&at) {
            return Err(fail(format!("the newest backup is from {last}, after {at}")));
        }
        while moment(last) == moment(&at) {
            std::thread::sleep(Duration::from_millis(1));
            at = time_name(SystemTime::now());
        }
    }
    // Beside the index, so that its files can be linked. One that was there is of a stopped backup.
    let frozen_dir = cfg.data_dir.join(format!(".{}.backup", idx.name));
    refuse_foreign(&frozen_dir)?;
    if frozen_dir.exists() {
        remove_copy(&frozen_dir)?;
    }
    let taken = freeze(&dir, &frozen_dir)
        .and_then(|frozen| copy_to_store(&dir, &frozen_dir, &frozen, store, &mut known, idx, at));
    if frozen_dir.exists() {
        // The next backup tries again.
        let _ = remove_copy(&frozen_dir);
    }
    drop(known);
    let (backup, stored) = taken?;
    // An index that was lost and began again would push out every backup that has its documents.
    let keep = keep.filter(|_| backup.documents > 0);
    let deleted = keep.map_or(Ok(0), |n| store.prune(&idx.name, n)).map_err(|e| {
        fail(format!("saved the backup {}, but could not delete old ones: {e}", backup.at))
    })?;
    Ok(Taken { backup, stored, deleted })
}

fn copy_to_store(
    dir: &Path,
    frozen_dir: &Path,
    frozen: &Frozen,
    store: &Store,
    known: &mut Known,
    idx: &IndexConfig,
    at: String,
) -> io::Result<(Backup, u64)> {
    let (mut files, mut seen, mut stored) = (BTreeMap::new(), BTreeMap::new(), 0);
    // Only tells which files the store may have already.
    let last = store.times(&idx.name)?.pop().and_then(|at| store.read(&idx.name, &at).ok());
    // The other cores are for searches. This thread reads and hashes meanwhile.
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let mut packer = FramePacker::new((cores / 4).clamp(1, 4));
    for file in &frozen.files {
        let path = frozen_dir.join(file);
        let open = || again_while_refused(|| File::open(&path));
        let name = file.to_string_lossy().replace('\\', "/");
        if !is_file_of_index(&name) {
            return Err(fail(format!(
                "{} is not a file of a standalone index; back up the parent index instead",
                dir.join(file).display()
            )));
        }
        let size = fs::metadata(&path)?.len();
        let seen_as = seen_as(&name, &path)?;
        let before = known
            .files
            .get(&name)
            .filter(|(s, h)| Some(s) == seen_as.as_ref() && is_hash(h))
            .map(|(_, h)| h.clone());
        // The last backup has checked the others.
        if before.is_none() {
            again_while_refused(|| check_file(frozen_dir, file))?;
        }
        let like = last.as_ref().and_then(|b| b.files.get(&name));
        let mut found = match &before {
            Some(hash) => store.find(hash, size, like)?,
            None => None,
        };
        // One like it is there, so hash it first: a copy of a file that the store has would need space
        // for nothing.
        if found.is_none() && like.is_some_and(|f| f.size == size) {
            let hash = copy_hashed(&mut open()?, &mut io::sink())?;
            found = store.find(&hash, size, like)?;
        }
        let is_new = found.is_none();
        let mut stored_file = match found {
            Some(file) => file,
            None => store.write_new(&mut open()?, &mut packer, like)?,
        };
        if before.is_some_and(|b| b != stored_file.sha256) {
            return Err(fail(format!(
                "{} is not what the last backup read, and nothing has written to it: the disk may be failing",
                dir.join(file).display()
            )));
        }
        if is_new {
            if let Some(same) = store.find(&stored_file.sha256, size, like)? {
                stored_file = same;
            } else {
                store.keep(&stored_file.path(&store.root))?;
                stored += stored_file.stored();
            }
        }
        if let Some(s) = seen_as {
            seen.insert(name.clone(), (s, stored_file.sha256.clone()));
        }
        files.insert(name, stored_file);
    }
    let backup = Backup {
        index: idx.name.clone(),
        at,
        documents: frozen.documents,
        generation: frozen.generation,
        version: format!("{} ({})", talonsearch_core::VERSION, talonsearch_core::GIT_SHA),
        files,
    };
    let list = List { format: FORMAT, sha256: backup.sha256()?, backup };
    store.put_list(&list)?;
    // Only saves time.
    let _ = known.save(&seen);
    Ok((list.backup, stored))
}

/// Puts the newest backup, or the newest that is not later than `at`, in place of `idx`, which it
/// leaves alone until the new files are there and right.
pub(crate) fn restore(
    cfg: &Config,
    idx: &IndexConfig,
    store: &Store,
    at: Option<&str>,
    force: bool,
) -> io::Result<Backup> {
    talonsearchd::check_alias_collision(&cfg.data_dir, &idx.name)?;
    let _index = cfg.lock(idx)?;
    let _store = store.lock_for_restore()?;
    let mut times = store.times(&idx.name)?;
    let Some(first) = times.first().cloned() else {
        return Err(fail(format!("no backup of `{}` in {}", idx.name, store.root.display())));
    };
    if let Some(at) = at {
        let wanted = parse_time(at).ok_or_else(|| {
            fail(format!("`--at` must look like 2026-12-22 or 2026-12-22T17:00, got {at:?}"))
        })?;
        // What is left out of `at` counts as the end of that day, hour or minute.
        times.retain(|t| moment(t)[..wanted.len()] <= *wanted);
    }
    let Some(at) = times.pop() else {
        return Err(fail(format!("the first backup of `{}` is from {first}", idx.name)));
    };
    let backup = store.read(&idx.name, &at)?;

    cfg.recover(idx)?;
    let dir = cfg.dir_of(idx);
    // Also one that is damaged.
    let old = if names_in(&dir)?.is_empty() {
        None
    } else {
        refuse_foreign(&dir)?;
        if !force {
            return Err(fail(format!("{} exists; use --force to replace it", dir.display())));
        }
        Some(lock_out_writers(&dir).map_err(|e| in_use(&dir, e))?)
    };
    let next = cfg.data_dir.join(format!(".{}.restore", idx.name));
    refuse_foreign(&next)?;
    if next.exists() {
        fs::remove_dir_all(&next)?;
    }
    fill(&next, store, &backup, idx).inspect_err(|_| {
        let _ = fs::remove_dir_all(&next);
    })?;
    forget_position(&cfg.data_dir, &idx.name)?;
    let others = old.is_some() && lets_others_in(&dir);
    cfg.swap_in(idx, &next, old)?;
    if others {
        talonsearch_core::log!(
            "talonsearch: only you can read the restored `{}` now; other users could read the one before. To let them in, change the access rights of {}",
            idx.name,
            dir.display()
        );
    }
    Ok(backup)
}

fn lets_others_in(dir: &Path) -> bool {
    #[cfg(unix)]
    return fs::metadata(dir).is_ok_and(|m| std::os::unix::fs::MetadataExt::mode(&m) & 0o077 != 0);
    #[cfg(not(unix))]
    {
        let _ = dir;
        false
    }
}

/// Puts the files of a backup in `next`, several at once. Stops all when one fails.
fn copy_all(next: &Path, store: &Store, backup: &Backup) -> io::Result<()> {
    let files = Mutex::new(backup.files.iter());
    let failed = OnceLock::new();
    std::thread::scope(|s| {
        for _ in 0..AT_ONCE {
            let (files, failed) = (&files, &failed);
            s.spawn(move || {
                while failed.get().is_none() {
                    let file = files.lock().unwrap_or_else(PoisonError::into_inner).next();
                    let Some((name, file)) = file else { break };
                    if let Err(e) = copy(&next.join(name), name, file, &store.root) {
                        // Only the first counts: the others stop because of it.
                        let _ = failed.set(e);
                    }
                }
            });
        }
    });
    failed.into_inner().map_or(Ok(()), Err)
}

fn copy(to: &Path, name: &str, file: &StoredFile, root: &Path) -> io::Result<()> {
    let from =
        File::open(file.path(root)).map_err(|e| fail(format!("the backup lacks {name}: {e}")))?;
    let mut out = File::create_new(to)?;
    if !unpack(from, file, &mut out)? {
        return Err(fail(format!("{name} is damaged in the backup")));
    }
    out.sync_all()
}

/// Fills a directory that only this user can enter, and that stays so. An index of an earlier format is
/// built again there.
fn fill(next: &Path, store: &Store, backup: &Backup, idx: &IndexConfig) -> io::Result<()> {
    create_private_dir(next)?;
    let mut dirs = HashSet::from([next.to_path_buf()]);
    for name in backup.files.keys() {
        let to = next.join(name);
        if let Some(parent) = to.parent().filter(|p| !dirs.contains(*p)) {
            fs::create_dir(parent)?;
            dirs.insert(parent.to_path_buf());
        }
    }
    copy_all(next, store, backup)?;
    // Also one that was damaged before it was saved.
    backup.files.keys().try_for_each(|name| check_file(next, Path::new(name)))?;
    dirs.iter().try_for_each(|d| sync_dir(d))?;
    // An earlier version made the backup.
    let is_outdated = talonsearch_core::TalonEngine::is_outdated(next)?;
    if is_outdated {
        let who = format!("talonsearch: the backup of `{}`", idx.name);
        talonsearch_core::open_upgraded_aloud(next, &who)?;
    }
    let found = inspect(next)?;
    // Which `inspect` made.
    File::options().write(true).open(next.join("state.shm"))?.sync_all()?;
    let is_same = is_outdated || found.generation == backup.generation;
    if found.documents != backup.documents || !is_same {
        return Err(fail(format!(
            "the restored index has {} documents and the backup had {}",
            found.documents, backup.documents
        )));
    }
    if let Some(changed) = found.schema.differs_in(&idx.schema) {
        return Err(fail(format!(
            "the backup was made with a different setting `{changed}`; put that setting back, or build the index again"
        )));
    }
    sync_dir(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_file_is_whole_or_refused() {
        let path = std::env::temp_dir().join(format!("talon_unpack_{}", std::process::id()));
        let raw: Vec<u8> = (0..60_000u32).flat_map(|i| (i % 977 * 7).to_le_bytes()).collect();
        let sha256 = copy_hashed(&mut raw.as_slice(), &mut io::sink()).unwrap();
        let mut packed = Vec::new();
        FramePacker::new(1).pack(&mut raw.as_slice(), &mut packed, &mut |_| ()).unwrap();
        for (stored, is_packed) in [(&packed, true), (&raw, false)] {
            let file = |size| StoredFile {
                size,
                sha256: sha256.clone(),
                packed: is_packed.then_some(stored.len() as u64),
            };
            let size = raw.len() as u64;
            let read = |bytes: &[u8], size| {
                fs::write(&path, bytes).unwrap();
                let mut out = Vec::new();
                let is_whole = unpack(File::open(&path).unwrap(), &file(size), &mut out).unwrap();
                assert!(out.len() as u64 <= size);
                assert!(!is_whole || out == raw);
                is_whole
            };
            assert!(read(stored, size));
            // A list that lies.
            for wrong in [0, 1, size - 1, size + 1, u64::MAX] {
                assert!(!read(stored, wrong), "{wrong}");
            }
            for len in (0..stored.len()).step_by(stored.len() / 100).chain([stored.len() - 1]) {
                assert!(!read(&stored[..len], size), "{len}");
            }
            for more in [&[0][..], &[7; 3], &[0; 4], &[1; 99], &stored[..5], stored] {
                assert!(!read(&[stored, more].concat(), size), "{more:?}");
            }
            let changed = (0..stored.len()).step_by(stored.len() / 300).filter(|&at| {
                let mut bytes = stored.clone();
                bytes[at] ^= 1 << (at % 8);
                read(&bytes, size)
            });
            // A bit that zstd does not look at changes nothing in the file.
            assert!(changed.count() <= usize::from(is_packed));
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_restore_goes_on_without_the_lock_only_where_there_is_none() {
        let root = std::env::temp_dir().join(format!("talon_unlocked_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let store = Store { root: root.clone() };
        assert!(store.lock_for_restore().unwrap().is_none());
        fs::write(root.join(MARK), b"").unwrap();
        assert!(store.lock_for_restore().unwrap().is_some());
        // Another failure to open it, which root has as well.
        #[cfg(unix)]
        {
            fs::remove_file(root.join(MARK)).unwrap();
            std::os::unix::fs::symlink(MARK, root.join(MARK)).unwrap();
            let error = store.lock_for_restore().unwrap_err().to_string();
            assert!(error.contains(MARK), "{error}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn times_are_names_that_sort() {
        let at = |s: u64| time_name(UNIX_EPOCH + Duration::from_millis(s * 1000 + s % 1000));
        for (secs, name) in [
            (0, "1970-01-01T00-00-00.000Z"),
            (951_782_399, "2000-02-28T23-59-59.399Z"),
            (951_782_400, "2000-02-29T00-00-00.400Z"),
            (1_798_761_599, "2026-12-31T23-59-59.599Z"),
            (1_798_761_600, "2027-01-01T00-00-00.600Z"),
            (4_107_542_400, "2100-03-01T00-00-00.400Z"),
        ] {
            assert_eq!(at(secs), name);
            assert!(is_time_name(name));
        }
        assert!(is_time_name("2026-12-22T17-00-00Z"));
    }

    #[test]
    fn a_time_is_whole_or_refused() {
        for (given, start) in [
            ("2026-12-22", "2026-12-22"),
            ("2026-12-22T17", "2026-12-22T17"),
            ("2026-12-22T17:05Z", "2026-12-22T17-05"),
            ("2026-12-22T17-05-09Z", "2026-12-22T17-05-09"),
            ("2026-12-22T17:05:09.120Z", "2026-12-22T17-05-09.120"),
        ] {
            assert_eq!(parse_time(given).as_deref(), Some(start), "{given}");
        }
        for given in [
            "",
            "Z",
            "2026",
            "2026-12",
            "2026-12-22Z",
            "2026-13-01",
            "2026-12-00",
            "2027-02-29",
            "2026-04-31",
            "2026-12-22T24",
            "2026-12-22T1",
            "2026-12-22 17:00",
            "2026-12-22T17:60",
            "2026-12-22T17:05:09.1",
            "yesterday",
            "2026-12-2é",
        ] {
            assert_eq!(parse_time(given), None, "{given}");
        }
        assert!(!is_time_name("2026-12-22T17:05:09Z"));
    }

    #[test]
    fn backup_refuses_standalone_private_companion_while_parent_backup_and_restore_work() {
        let root = std::env::temp_dir().join(format!("talon_backup_priv_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("data")).unwrap();

        let cfg_path = root.join("parent.json");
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
        let cfg = Config::load(&cfg_path).unwrap();
        let idx = cfg.index("notes").unwrap();
        let eng = cfg.open(idx).unwrap();
        let docs = eng
            .mapper()
            .parse_docs(br#"[{"id":1,"title":"Public note","secret":"private_backup_token"}]"#)
            .unwrap();
        eng.upsert_batch_live(docs).unwrap();
        eng.compact(1).unwrap();
        drop(eng);

        // Backing up and restoring the parent index with `private/` works end-to-end.
        let parent_store = Store::new(root.join("parent_backups").to_str().unwrap()).unwrap();
        let taken = take(&cfg, idx, &parent_store, None).unwrap();
        assert_eq!(taken.backup.documents, 1);
        let read_back = parent_store.read("notes", &taken.backup.at).unwrap();
        assert!(read_back.files.contains_key("private/primary.sync"));

        restore(&cfg, idx, &parent_store, None, true).unwrap();
        let restored = cfg.open(idx).unwrap();
        let pub_res: serde_json::Value = serde_json::from_slice(&talonsearch_core::command::run(
            &restored,
            restored.mapper(),
            r#"{"op":"search","q":"private_backup_token"}"#,
        ))
        .unwrap();
        assert_eq!(pub_res["search"]["total_hits"], 0);
        let priv_res: serde_json::Value = serde_json::from_slice(&talonsearch_core::command::run(
            &restored,
            restored.mapper(),
            r#"{"op":"search","q":"private_backup_token","include_private":true}"#,
        ))
        .unwrap();
        assert_eq!(priv_res["search"]["total_hits"], 1);
        drop(restored);

        // Backing up the standalone `private/` companion directory directly is refused before
        // committing any backup list into the store.
        let companion_cfg_path = root.join("companion.json");
        fs::write(
            &companion_cfg_path,
            br#"{
                "data_dir": "data/notes",
                "indexes": {
                    "private": {
                        "fields": { "title": "title", "secret": "text" }
                    }
                }
            }"#,
        )
        .unwrap();
        let companion_cfg = Config::load(&companion_cfg_path).unwrap();
        let comp_idx = companion_cfg.index("private").unwrap();
        let comp_store = Store::new(root.join("comp_backups").to_str().unwrap()).unwrap();
        let err = take(&companion_cfg, comp_idx, &comp_store, None).err().unwrap();
        assert!(err.to_string().contains("private"), "{err}");
        assert_eq!(comp_store.times("private").unwrap(), Vec::<String>::new());

        fs::remove_dir_all(&root).unwrap();
    }
}
