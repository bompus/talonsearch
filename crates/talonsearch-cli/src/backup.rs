//! `talonsearch backup`, `list-backups` and `restore`.
//!
//! A store holds each file once, under the SHA-256 of its content, and one list per backup. A file that
//! zstd makes a tenth smaller or more is stored packed, still under the hash of its content:
//!
//! ```text
//! files/3f/3f9a...                              a file of an index
//! files/c0/c07b....zst                          one that is packed
//! indexes/products/2026-12-22T17-00-00Z.json    a backup: the names, sizes and hashes of its files
//! talonsearch-backups                           makes the directory ours; locked while it is used
//! new                                           what a backup is writing, not in a bucket
//! ```
//!
//! A segment never changes, so it is stored once however many backups have it, and every backup is
//! complete by itself. The list is written last: without it there is no backup.

use crate::config::{changed_settings, fail, in_use, lock, refuse_foreign, Config, IndexConfig};
use crate::db::forget_position;
use crate::s3::{Bucket, GONE};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use talonsearch_core::freeze::{create_private_dir, freeze, inspect, lock_out_writers, Frozen};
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

    fn key(&self) -> String {
        format!("files/{}/{}", &self.sha256[..2], self.name())
    }

    fn stored(&self) -> u64 {
        self.packed.unwrap_or(self.size)
    }
}

impl Backup {
    /// The size of the index, and what its files take in the store, where other backups may share them.
    pub(crate) fn bytes(&self) -> (u64, u64) {
        self.files.values().fold((0, 0), |(size, stored), f| {
            (u64::saturating_add(size, f.size), u64::saturating_add(stored, f.stored()))
        })
    }

    fn sha256(&self) -> io::Result<String> {
        let raw = serde_json::to_vec(self).map_err(io::Error::other)?;
        copy_hashed(&mut raw.as_slice(), &mut io::sink())
    }
}

/// Where backups are. A key names a file in it, such as `files/3f/3f9a...`.
pub(crate) struct Store {
    place: Place,
}

enum Place {
    /// May be on another disk or a network mount.
    Dir(PathBuf),
    /// Of an S3 service. Nothing in it is ever deleted.
    Bucket(Box<Bucket>),
}

/// Of a key in a directory, or of the directory itself when the key is empty.
fn path_of(root: &Path, key: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    path.extend(Path::new(key));
    path
}

fn lists_key(index: &str) -> String {
    format!("indexes/{index}")
}

fn list_key(index: &str, at: &str) -> String {
    format!("indexes/{index}/{at}.json")
}

/// What a bucket has under `files/` when a backup begins, and what that backup adds: sizes by name.
/// Empty for a directory, where a look at the file tells more.
type InBucket = BTreeMap<String, u64>;

impl Store {
    pub(crate) fn new(at: &str) -> io::Result<Self> {
        let place = match at.split_once("://") {
            None => Place::Dir(PathBuf::from(at)),
            Some(("s3", _)) => Place::Bucket(Box::new(Bucket::new(at)?)),
            Some((scheme, _)) => {
                return Err(fail(format!(
                    "`{scheme}://` is not supported; give a directory or s3://bucket/path"
                )));
            }
        };
        Ok(Self { place })
    }

    /// The directory, for what only works in one.
    pub(crate) fn dir_to_delete_in(&self) -> io::Result<&Path> {
        match &self.place {
            Place::Dir(root) => Ok(root),
            Place::Bucket(_) => Err(fail("`--keep` does not work with a bucket yet; leave it out")),
        }
    }

    /// How messages name a key, or the store itself when the key is empty.
    fn shown(&self, key: &str) -> String {
        match &self.place {
            Place::Dir(root) => path_of(root, key).display().to_string(),
            Place::Bucket(bucket) => bucket.shown(key),
        }
    }

    /// Makes an empty or missing directory a store, and refuses one with other files, as backups
    /// delete what they do not need. The lock keeps other backups, and so any deleting, out of a
    /// directory. A bucket needs none: its files have the hash of their content as names.
    fn open_for_backup(&self, data_dir: &Path) -> io::Result<(Option<File>, InBucket)> {
        let root = match &self.place {
            Place::Dir(root) => root,
            Place::Bucket(bucket) => {
                let names = bucket.names("")?;
                if names.is_empty() {
                    put(bucket, MARK, &mut io::empty())?;
                } else if !names.iter().any(|n| n == MARK) {
                    return Err(fail(format!(
                        "{} has other files in it; give a new or an empty path",
                        bucket.shown("")
                    )));
                }
                return Ok((None, bucket.sizes("files")?));
            }
        };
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
        Ok((Some(file), InBucket::new()))
    }

    /// Keeps files from being deleted while they are read. A store without the file has none that
    /// deletes, such as a copy on a read-only disk. A bucket has no lock: a file that goes missing
    /// there ends the restore.
    fn lock_for_restore(&self) -> io::Result<Option<File>> {
        let Place::Dir(root) = &self.place else {
            return Ok(None);
        };
        let Ok(file) = File::open(root.join(MARK)) else {
            return Ok(None);
        };
        lock(&file, true, "a backup to this directory is running")?;
        Ok(Some(file))
    }

    /// The names right under a key, or none when nothing is there.
    fn names(&self, key: &str) -> io::Result<Vec<String>> {
        match &self.place {
            Place::Dir(root) => names_in(&path_of(root, key)),
            Place::Bucket(bucket) => bucket.names(key),
        }
    }

    /// Gives the file `new` its key. In a directory, where `new` must be too, a power loss can undo that
    /// until the directory is synced.
    fn keep(&self, new: &Path, key: &str) -> io::Result<()> {
        match &self.place {
            Place::Dir(root) => {
                let path = path_of(root, key);
                make_dir(path.parent().unwrap_or(root))?;
                fs::rename(new, path)
            }
            Place::Bucket(bucket) => put(bucket, key, &mut File::open(new)?),
        }
    }

    /// Writes the list of a backup, all of whose files are there, so that a power loss cannot leave
    /// it without one of them.
    fn put_list(&self, list: &List) -> io::Result<()> {
        let backup = &list.backup;
        let key = list_key(&backup.index, &backup.at);
        let raw = serde_json::to_vec(list).map_err(io::Error::other)?;
        let root = match &self.place {
            Place::Dir(root) => root,
            Place::Bucket(bucket) => {
                put(bucket, &key, &mut io::Cursor::new(raw))?;
                // Without a list that can be read there is no backup.
                if self.read(&backup.index, &backup.at)?.sha256()? == list.sha256 {
                    return Ok(());
                }
                return Err(fail(format!(
                    "{} is of another backup, made in the same second; run it again",
                    bucket.shown(&key)
                )));
            }
        };
        let files = root.join("files");
        // Also those of files that an earlier backup stored, as it may have been stopped before this.
        let mut dirs: HashSet<PathBuf> =
            backup.files.values().map(|f| files.join(&f.sha256[..2])).collect();
        dirs.insert(files);
        dirs.insert(root.clone());
        dirs.iter().try_for_each(|d| sync_dir(d))?;
        let new = root.join("new");
        let mut file = create_new(&new)?;
        file.write_all(&raw)?;
        file.sync_all()?;
        self.keep(&new, &key)?;
        sync_dir(&path_of(root, &lists_key(&backup.index)))?;
        sync_dir(&root.join("indexes"))?;
        sync_dir(root)
    }

    /// The file as the store has it, if it is there and whole. In a directory, reads it when that has
    /// not been done for a while, or when it is packed and `like`, the one of the last backup, had
    /// another size. A bucket compares each file with its hash when it is sent, and has all of it or
    /// nothing, so only the size is looked at there, as another program may have copied it.
    fn find(
        &self,
        in_bucket: &InBucket,
        sha256: &str,
        size: u64,
        like: Option<&StoredFile>,
    ) -> io::Result<Option<StoredFile>> {
        for is_packed in [true, false] {
            let mut file =
                StoredFile { size, sha256: sha256.to_owned(), packed: is_packed.then_some(0) };
            let Place::Dir(root) = &self.place else {
                let Some(&stored) = in_bucket.get(&file.name()) else {
                    continue;
                };
                file.packed = is_packed.then_some(stored);
                let listed = like.filter(|f| f.name() == file.name()).map(StoredFile::stored);
                // One of a stopped backup is in no list yet.
                if stored == listed.unwrap_or(if is_packed { stored } else { size }) {
                    return Ok(Some(file));
                }
                continue;
            };
            let path = path_of(root, &file.key());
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
        for name in self.names(&lists_key(index))? {
            if let Some(at) = name.strip_suffix(".json").filter(|at| is_time_name(at)) {
                times.push(at.to_owned());
            }
        }
        times.sort_unstable();
        Ok(times)
    }

    fn read(&self, index: &str, at: &str) -> io::Result<Backup> {
        let key = list_key(index, at);
        let bad = |e: String| {
            // It can have a name from the list in it, of any length.
            let e: String = e.chars().take(200).collect();
            fail(format!("{} is not a usable backup: {e}", self.shown(&key)))
        };
        let raw = match &self.place {
            Place::Dir(root) => fs::read(path_of(root, &key))?,
            Place::Bucket(bucket) => bucket.get(&key)?,
        };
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
                // Deleted a moment ago. From a bucket, it is listed with what the service answered.
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                backup => found(&at, backup),
            }
        }
        Ok(())
    }

    /// Or a wrong path, or a disk that is not mounted, would look like a store without backups. For a
    /// bucket that shows only when all has been listed: see `refuse_nothing`.
    pub(crate) fn refuse_unreadable(&self) -> io::Result<()> {
        match &self.place {
            Place::Dir(root) => fs::read_dir(root)
                .map(drop)
                .map_err(|e| fail(format!("cannot read {}: {e}", root.display()))),
            Place::Bucket(_) => Ok(()),
        }
    }

    /// A bucket has no directories, so a path without any backup may as well be a wrong one.
    pub(crate) fn refuse_nothing(&self) -> io::Result<()> {
        let Place::Bucket(bucket) = &self.place else {
            return Ok(());
        };
        for name in self.indexes()? {
            if !self.times(&name)?.is_empty() {
                return Ok(());
            }
        }
        Err(fail(format!("no backups are at {}", bucket.shown(""))))
    }

    pub(crate) fn indexes(&self) -> io::Result<Vec<String>> {
        self.refuse_unreadable()?;
        let mut names = self.names("indexes")?;
        names.retain(|n| talonsearchd::is_valid_index_name(n));
        names.sort_unstable();
        Ok(names)
    }

    /// Deletes the backups of `index` that are older than the newest `keep` with documents, then the
    /// files that no backup of any index has. Returns how many backups went. Nothing goes when any
    /// list cannot be read, since it may be the one that needs a file.
    fn prune(&self, index: &str, keep: usize) -> io::Result<usize> {
        let root = self.dir_to_delete_in()?;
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
            fs::remove_file(path_of(root, &list_key(index, &b.at)))?;
        }
        // Before the files go, or a power loss could bring back a list without them.
        sync_dir(&path_of(root, &lists_key(index)))?;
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

/// Creates the file that `keep` gives its name.
fn create_new(new: &Path) -> io::Result<File> {
    match fs::remove_file(new) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    private().create_new(true).open(new)
}

/// Writes a new file that `keep` can give its name. `like` is the one of the last backup.
fn write_new(
    new: &Path,
    from: &mut File,
    packer: &mut FramePacker,
    like: Option<&StoredFile>,
) -> io::Result<StoredFile> {
    let mut to = create_new(new)?;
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
            return Err(fail("a file was not the same when read again: the disk may be failing"));
        }
    }
    to.sync_all()?;
    Ok(StoredFile { size, sha256, packed })
}

fn put(bucket: &Bucket, key: &str, from: &mut (impl Read + Seek)) -> io::Result<()> {
    let sha256 = copy_hashed(from, &mut io::sink())?;
    bucket.put(key, from, &sha256)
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
fn names_in(dir: &Path) -> io::Result<Vec<String>> {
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
    read_hashed(&mut hash, from, &mut |part| to.write_all(part))?;
    Ok(hex(hash.finish().as_ref()))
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

/// Reads up to the end, and gives each part to the hash and to `found`.
fn read_hashed(
    hash: &mut Context,
    from: &mut dyn Read,
    found: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = match from.read(&mut buf) {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            n => n?,
        };
        if n == 0 {
            return Ok(());
        }
        hash.update(&buf[..n]);
        found(&buf[..n])?;
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// For a file that only this user can read, as an index may hold anything.
fn private() -> OpenOptions {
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
        let mut file =
            File::options().read(true).write(true).create(true).truncate(false).open(path)?;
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

/// `2026-12-22T17-00-00Z`: sorts by time, and works as a file name everywhere.
pub(crate) fn time_name(at: SystemTime) -> String {
    let secs = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let (days, s) = (secs / 86_400, secs % 86_400);
    // Days to a date, counting years from March so that a leap day comes last.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}-{:02}-{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

/// Reads a time in UTC such as `2026-12-22`, `2026-12-22T17:00` or the name of a list, and returns
/// the start of the list names it stands for.
fn parse_time(s: &str) -> Option<String> {
    let s = s.strip_suffix('Z').filter(|s| s.len() > 10).unwrap_or(s);
    let form = b"0000-00-00T00-00-00";
    let fits = matches!(s.len(), 10 | 13 | 16 | 19)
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

fn is_time_name(s: &str) -> bool {
    s.len() == 20 && parse_time(s).is_some_and(|t| s == format!("{t}Z"))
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
    let dir = cfg.dir_of(idx);
    if !dir.join("manifest.json").exists() {
        return Err(fail("it has not been built yet"));
    }
    let (_lock, mut in_bucket) = store.open_for_backup(&cfg.data_dir)?;
    // Its lock also keeps others from `frozen_dir`, until that is gone.
    let mut known = Known::open(cfg, idx)?;
    let last = store.times(&idx.name)?.pop();
    let mut at = time_name(SystemTime::now());
    if let Some(last) = &last {
        if *last > at {
            return Err(fail(format!("the newest backup is from {last}, after {at}")));
        }
        // Names go by the second.
        while *last == at {
            std::thread::sleep(Duration::from_millis(50));
            at = time_name(SystemTime::now());
        }
    }
    // Beside the index, so that its files can be linked. One that was there is of a stopped backup.
    let frozen_dir = cfg.data_dir.join(format!(".{}.backup", idx.name));
    refuse_foreign(&frozen_dir)?;
    if frozen_dir.exists() {
        fs::remove_dir_all(&frozen_dir)?;
    }
    // Renamed into a directory, so it must be on the same disk. From here it is sent to a bucket.
    let new = match &store.place {
        Place::Dir(root) => root.join("new"),
        Place::Bucket(_) => cfg.data_dir.join(format!(".{}.backup.new", idx.name)),
    };
    let taken = freeze(&dir, &frozen_dir).and_then(|frozen| {
        let from = Source { dir: &dir, frozen_dir: &frozen_dir, frozen: &frozen, new: &new };
        copy_to_store(&from, store, &mut in_bucket, &mut known, idx, at)
    });
    if matches!(store.place, Place::Bucket(_)) {
        // The next backup replaces it.
        let _ = fs::remove_file(&new);
    }
    if frozen_dir.exists() {
        // The next backup tries again.
        let _ = fs::remove_dir_all(&frozen_dir);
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

/// What a backup copies.
struct Source<'a> {
    dir: &'a Path,
    frozen_dir: &'a Path,
    frozen: &'a Frozen,
    /// Where it writes a file before that gets its key.
    new: &'a Path,
}

fn copy_to_store(
    &Source { dir, frozen_dir, frozen, new }: &Source,
    store: &Store,
    in_bucket: &mut InBucket,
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
        let name = file.to_string_lossy().replace('\\', "/");
        let size = fs::metadata(&path)?.len();
        let seen_as = seen_as(&name, &path)?;
        let before = known
            .files
            .get(&name)
            .filter(|(s, h)| Some(s) == seen_as.as_ref() && is_hash(h))
            .map(|(_, h)| h.clone());
        let like = last.as_ref().and_then(|b| b.files.get(&name));
        let mut found = match &before {
            Some(hash) => store.find(in_bucket, hash, size, like)?,
            None => None,
        };
        // One like it is there, so hash it first: a copy of a file that the store has would need space
        // for nothing.
        if found.is_none() && like.is_some_and(|f| f.size == size) {
            let hash = copy_hashed(&mut File::open(&path)?, &mut io::sink())?;
            found = store.find(in_bucket, &hash, size, like)?;
        }
        let is_new = found.is_none();
        let mut stored_file = match found {
            Some(file) => file,
            None => write_new(new, &mut File::open(&path)?, &mut packer, like)?,
        };
        if before.is_some_and(|b| b != stored_file.sha256) {
            return Err(fail(format!(
                "{} is not what the last backup read, and nothing has written to it: the disk may be failing",
                dir.join(file).display()
            )));
        }
        if is_new {
            if let Some(same) = store.find(in_bucket, &stored_file.sha256, size, like)? {
                stored_file = same;
            } else {
                store.keep(new, &stored_file.key())?;
                if matches!(store.place, Place::Bucket(_)) {
                    in_bucket.insert(stored_file.name(), stored_file.stored());
                }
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
/// leaves alone until the new files are there and right. After a failure, what came from a bucket
/// stays beside it for the next run.
pub(crate) fn restore(
    cfg: &Config,
    idx: &IndexConfig,
    store: &Store,
    at: Option<&str>,
    force: bool,
) -> io::Result<Backup> {
    let _index = cfg.lock(idx)?;
    let _store = store.lock_for_restore()?;
    let mut times = store.times(&idx.name)?;
    let Some(first) = times.first().cloned() else {
        return Err(fail(format!("no backup of `{}` in {}", idx.name, store.shown(""))));
    };
    if let Some(at) = at {
        let wanted = parse_time(at).ok_or_else(|| {
            fail(format!("`--at` must look like 2026-12-22 or 2026-12-22T17:00, got {at:?}"))
        })?;
        // What is left out of `at` counts as the end of that day, hour or minute.
        times.retain(|t| t[..wanted.len()] <= *wanted);
    }
    let Some(at) = times.pop() else {
        return Err(fail(format!("the first backup of `{}` is from {first}", idx.name)));
    };
    let backup = store.read(&idx.name, &at).map_err(|e| match e.kind() {
        GONE => fail(format!("the backup lacks its list: {e}")),
        _ => e,
    })?;

    cfg.recover(idx)?;
    let dir = cfg.dir_of(idx);
    // Also one that is damaged.
    let exists = || names_in(&dir).map(|n| !n.is_empty());
    let old = if exists()? {
        refuse_foreign(&dir)?;
        if !force {
            return Err(fail(format!("{} exists; use --force to replace it", dir.display())));
        }
        Some(lock_out_writers(&dir).map_err(|e| in_use(&dir, e))?)
    } else {
        None
    };
    let next = cfg.data_dir.join(format!(".{}.restore", idx.name));
    refuse_foreign(&next)?;
    let goes_on = matches!(store.place, Place::Bucket(_));
    if next.exists() {
        if goes_on && is_private(&next)? {
            keep_only(&next, &backup)?;
        } else {
            fs::remove_dir_all(&next)?;
        }
    }
    let done = fill(&next, store, &backup, idx).and_then(|()| {
        if old.is_none() && exists()? {
            return Err(fail(format!("another program has created {}", dir.display())));
        }
        forget_position(&cfg.data_dir, &idx.name)?;
        let others = old.is_some() && lets_others_in(&dir);
        cfg.swap_in(idx, &next, old)?;
        if others {
            eprintln!(
                "talonsearch: only you can read the restored `{}` now; other users could read the one before. To let them in, change the access rights of {}",
                idx.name,
                dir.display()
            );
        }
        Ok(())
    });
    if done.is_err() && !goes_on {
        let _ = fs::remove_dir_all(&next);
    }
    done.map(|()| backup)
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

/// Whether only this user can enter a directory, and made it.
fn is_private(dir: &Path) -> io::Result<bool> {
    let m = fs::symlink_metadata(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if !m.is_dir() || m.mode() & 0o077 != 0 {
            return Ok(false);
        }
        // Who this user is shows in a new file. No backup has this one, so it does not stay.
        let probe = dir.join("state.shm");
        match fs::remove_file(&probe) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        Ok(File::create_new(&probe)?.metadata()?.uid() == m.uid())
    }
    #[cfg(not(unix))]
    Ok(m.is_dir())
}

/// Deletes what a stopped restore has left in `next` and `backup` does not name.
fn keep_only(next: &Path, backup: &Backup) -> io::Result<()> {
    let is_named = |name: &str, path: &Path| -> io::Result<bool> {
        let m = fs::symlink_metadata(path)?;
        // Writing to a link, or to a file with another name, would change what is elsewhere.
        #[cfg(unix)]
        let is_shared = std::os::unix::fs::MetadataExt::nlink(&m) > 1;
        #[cfg(not(unix))]
        let is_shared = false;
        Ok(backup.files.contains_key(name) && m.is_file() && !is_shared)
    };
    for name in names_in(next)? {
        let path = next.join(&name);
        if !fs::symlink_metadata(&path)?.is_dir() {
            if !is_named(&name, &path)? {
                fs::remove_file(&path)?;
            }
            continue;
        }
        for file in names_in(&path)? {
            let inner = path.join(&file);
            if !is_named(&format!("{name}/{file}"), &inner)? {
                fs::remove_file(inner)?;
            }
        }
        if names_in(&path)?.is_empty() {
            fs::remove_dir(path)?;
        }
    }
    Ok(())
}

/// Puts the files of a backup in `next`, several at once. Stops all when one fails.
fn fetch_all(next: &Path, store: &Store, backup: &Backup) -> io::Result<()> {
    let files = Mutex::new(backup.files.iter());
    let failed = OnceLock::new();
    std::thread::scope(|s| {
        for _ in 0..AT_ONCE {
            let (files, failed) = (&files, &failed);
            let place = match &store.place {
                Place::Dir(root) => Place::Dir(root.clone()),
                Place::Bucket(bucket) => Place::Bucket(Box::new(bucket.another())),
            };
            s.spawn(move || {
                while failed.get().is_none() {
                    let file = files.lock().unwrap_or_else(PoisonError::into_inner).next();
                    let Some((name, file)) = file else { break };
                    let to = next.join(name);
                    let done = match &place {
                        Place::Dir(root) => copy(&to, name, file, root),
                        Place::Bucket(bucket) => fetch(&to, name, file, bucket, failed),
                    };
                    if let Err(e) = done {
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
    let from = File::open(path_of(root, &file.key()))
        .map_err(|e| fail(format!("the backup lacks {name}: {e}")))?;
    let mut out = File::create_new(to)?;
    if !unpack(from, file, &mut out)? {
        return Err(fail(format!("{name} is damaged in the backup")));
    }
    out.sync_all()
}

/// Fetches what `to` does not have yet of a file. A packed one is unpacked when all of it is there.
fn fetch(
    to: &Path,
    name: &str,
    file: &StoredFile,
    bucket: &Bucket,
    failed: &OnceLock<io::Error>,
) -> io::Result<()> {
    let new_at = |to| File::options().read(true).write(true).create(true).truncate(false).open(to);
    let mut out = new_at(to)?;
    let go_on = || match failed.get() {
        Some(_) => Err(io::Error::other("another file could not be fetched")),
        None => Ok(()),
    };
    // What is there may be of another backup, or cut off by a power loss. Then all of it is fetched.
    for from_start in [false, true] {
        go_on()?;
        if from_start || out.metadata()?.len() > file.size {
            out.set_len(0)?;
            out.rewind()?;
        }
        let mut hash = Context::new(&SHA256);
        read_hashed(&mut hash, &mut out, &mut |_| go_on())?;
        let mut have = out.stream_position()?;
        // Also a packed one that was unpacked before.
        if have == file.size && hex(hash.clone().finish().as_ref()) == file.sha256 {
            return out.sync_all();
        }
        if have < file.stored() {
            // A packed file is smaller than it was, even if not of the size in the list.
            let done = bucket.fetch(&file.key(), file.size, &mut have, &go_on, &mut |part| {
                hash.update(part);
                out.write_all(part)
            });
            match done {
                Err(e) if e.kind() == ErrorKind::NotSeekable && !from_start => {}
                Err(e) if e.kind() == GONE => {
                    return Err(fail(format!("the backup lacks {name}: {e}")));
                }
                done => done??,
            }
        }
        let is_whole = if file.packed.is_some() {
            out.rewind()?;
            fs::remove_file(to)?;
            let packed = std::mem::replace(&mut out, new_at(to)?);
            unpack(packed, file, &mut out)?
        } else {
            have == file.size && hex(hash.finish().as_ref()) == file.sha256
        };
        if is_whole {
            return out.sync_all();
        }
    }
    // Or the next run would go on from it.
    out.set_len(0)?;
    Err(fail(format!("{name} is damaged in the backup")))
}

/// Fills a directory that only this user can enter, and that stays so.
fn fill(next: &Path, store: &Store, backup: &Backup, idx: &IndexConfig) -> io::Result<()> {
    // One that is there is of a stopped restore from a bucket.
    if !next.exists() {
        create_private_dir(next)?;
    }
    let mut dirs = HashSet::from([next.to_path_buf()]);
    for name in backup.files.keys() {
        let to = next.join(name);
        if let Some(parent) = to.parent().filter(|p| !dirs.contains(*p)) {
            if !parent.exists() {
                fs::create_dir(parent)?;
            }
            dirs.insert(parent.to_path_buf());
        }
    }
    fetch_all(next, store, backup)?;
    let found = inspect(next)?;
    // Which `inspect` made.
    File::options().write(true).open(next.join("state.shm"))?.sync_all()?;
    if (found.documents, found.generation) != (backup.documents, backup.generation) {
        return Err(fail(format!(
            "the restored index has {} documents and the backup had {}",
            found.documents, backup.documents
        )));
    }
    let changed = changed_settings(&found.schema, &idx.schema);
    if !changed.is_empty() {
        return Err(fail(format!(
            "the backup was made with a different {}; put that setting back, or build the index again",
            changed.join(", ")
        )));
    }
    dirs.iter().try_for_each(|d| sync_dir(d))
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
    fn times_are_names_that_sort() {
        let at = |s| time_name(UNIX_EPOCH + Duration::from_secs(s));
        for (secs, name) in [
            (0, "1970-01-01T00-00-00Z"),
            (951_782_399, "2000-02-28T23-59-59Z"),
            (951_782_400, "2000-02-29T00-00-00Z"),
            (1_798_761_599, "2026-12-31T23-59-59Z"),
            (1_798_761_600, "2027-01-01T00-00-00Z"),
            (4_107_542_400, "2100-03-01T00-00-00Z"),
        ] {
            assert_eq!(at(secs), name);
            assert!(is_time_name(name));
        }
    }

    #[test]
    fn a_time_is_whole_or_refused() {
        for (given, start) in [
            ("2026-12-22", "2026-12-22"),
            ("2026-12-22T17", "2026-12-22T17"),
            ("2026-12-22T17:05Z", "2026-12-22T17-05"),
            ("2026-12-22T17-05-09Z", "2026-12-22T17-05-09"),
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
            "yesterday",
            "2026-12-2é",
        ] {
            assert_eq!(parse_time(given), None, "{given}");
        }
        assert!(!is_time_name("2026-12-22T17:05:09Z"));
    }
}
