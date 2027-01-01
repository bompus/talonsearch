//! Builds an index of an earlier format again, from the texts that it has itself.
//!
//! New segments are written beside the old ones, and one rename of the manifest puts them in their place,
//! as when segments are merged. So a stop at any point leaves the old index or the new one. What the log
//! has and what else is known of the index stay as they are.
//!
//! All that it changes on the disk, in this order, and what is certain before. The lock of the writer is
//! held from the start, and the path is absolute. Before all of it, `state.shm` tells others how long the log
//! is, if it told them less. All of that was read and synced. A disk that failed can still lose the end of it,
//! which then is refused as damage and not overlooked.
//!
//! 1. Deletes segments, deletions and logs that the manifest does not name, of an attempt that was stopped.
//!    Every document and all of the log could be read, so nothing in them can be missed.
//! 2. Writes the log to a new file, and renames it over the old one. What is written was checked in memory.
//!    It lacks only what comes after the last whole write, which opening an index leaves out too: a write that
//!    was stopped, or that a power loss has spoiled. A break in what others were told of, before good writes, or
//!    where it cannot be told, was refused.
//! 3. Writes new segments in new folders. The room was there. They are deleted again after an error.
//! 4. Renames a new manifest over the old one. The new segments are whole, on the disk, and have as many
//!    documents as the old ones, whose texts were checked once more while they were copied. The log, which
//!    has the newer versions of some, is on the disk.
//! 5. Opens the index as always, which deletes the old segments. The new manifest is on the disk.

use crate::analyzer::WORD_RULES;
use crate::checked::whole;
use crate::maintenance::{is_named, remove_unused, Built};
use crate::memtable::{read_logged, read_wal, say_cut, whole_writes, LOG_AGAIN};
use crate::segment::{format_of, rebuild_segments_into_waves, SegmentTombstones, StoredSegment};
use crate::shm::{ShmReader, ShmWriter};
use crate::{
    default_threads, own_file, sync_dir, EngineCore, EngineManifest, IndexSchema, ManifestSegment,
    StoredDocs, TalonEngine,
};
use parking_lot::Mutex;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Has to stay free besides the room for the new index.
const SPARE_BYTES: u64 = 64_000_000;
/// So many damaged documents are named in an error.
const MOST_NAMED: usize = 20;

/// What `TalonEngine::upgrade` found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Upgrade {
    /// The format that the index had. The one of this version when there was nothing to do.
    pub from: u32,
    pub to: u32,
    pub documents: usize,
}

impl Upgrade {
    /// Whether the index was built again.
    pub const fn was_needed(&self) -> bool {
        self.from != self.to
    }
}

impl TalonEngine {
    /// Builds an index of an earlier format again from the texts that it has itself, so that this version
    /// can open it. Takes about as long as to import the documents, and needs room for a second index
    /// meanwhile. Does nothing to an index that this version can open already.
    ///
    /// Until the new index is whole, the old one stays as it is, also when this is stopped or the disk is
    /// full. A damaged document is an error that names it, and nothing is changed. Lists for searches are made
    /// again, so damage in them is only said on stderr. Fails with `WouldBlock` while another program has the
    /// index open for writing. Programs that read it keep what they have.
    pub fn upgrade(root_dir: &Path) -> io::Result<Upgrade> {
        Self::open_upgraded(root_dir, |_| ()).map(|(_, upgrade)| upgrade)
    }

    /// Whether an earlier version made the index, so that it has to be built again before it can be opened.
    pub fn is_outdated(root_dir: &Path) -> io::Result<bool> {
        let manifest = EngineCore::read_manifest(root_dir)?;
        Ok(oldest_format(root_dir, &manifest) < WORD_RULES)
    }

    /// The settings that an index was made with, also of an earlier format. Reads nothing else of it.
    pub fn settings_of(root_dir: &Path) -> io::Result<IndexSchema> {
        EngineCore::read_schema(root_dir)
    }

    /// `upgrade`, and `open` in the same step. Calls `begins` before it builds the index again.
    pub fn open_upgraded(
        root_dir: &Path,
        begins: impl FnOnce(&Upgrade),
    ) -> io::Result<(Self, Upgrade)> {
        // The caller can go to another directory in `begins`, where the same path is another index.
        let root_dir = &std::path::absolute(root_dir)?;
        if !root_dir.join("manifest.json").exists() {
            let why = format!("there is no index in '{}'", root_dir.display());
            return Err(io::Error::new(ErrorKind::NotFound, why));
        }
        let lock = EngineCore::acquire_writer_lock(root_dir)?;
        let manifest = EngineCore::read_manifest(root_dir)?;
        let from = oldest_format(root_dir, &manifest);
        let mut upgrade = Upgrade { from: from.min(WORD_RULES), to: WORD_RULES, documents: 0 };
        if upgrade.was_needed() {
            own_file::check_regular_if_present(&root_dir.join("state.shm"))?;
            own_file::check_regular_if_present(&root_dir.join("l0.wal"))?;
            tell_length(root_dir, manifest.generation)?;
            at_step("told", root_dir);
            let stored = StoredDocs::open_locked(root_dir)?;
            upgrade.documents = stored.len();
            begins(&upgrade);
            build_again(root_dir, manifest, &stored)?;
        }
        let engine = Self::open_with_held_lock(root_dir, Some(lock))?;
        upgrade.documents = engine.sizes().documents;
        Ok((engine, upgrade))
    }
}

fn oldest_format(root_dir: &Path, manifest: &EngineManifest) -> u32 {
    let formats = manifest.segments.iter().filter_map(|s| format_of(&root_dir.join(&s.name)));
    formats.min().unwrap_or(WORD_RULES)
}

/// `TalonEngine::open_upgraded` for a server or a command, which says on stderr what it does. `who` begins
/// each line, such as `talonsearchd: index 'notes'`. Builds one index at a time, as each takes much memory
/// and all processors.
pub fn open_upgraded_aloud(root_dir: &Path, who: &str) -> io::Result<TalonEngine> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock();
    let begun = std::cell::Cell::new(None);
    let begins = |upgrade: &Upgrade| {
        crate::log!(
            "{who} was made by an earlier version (format {}); building it again from its own texts, {} documents. It can be searched after that",
            upgrade.from,
            upgrade.documents
        );
        begun.set(Some(Instant::now()));
    };
    let (engine, _) = TalonEngine::open_upgraded(root_dir, begins)?;
    if let Some(begun) = begun.get() {
        crate::log!("{who} was built again in {:.1} seconds", begun.elapsed().as_secs_f64());
    }
    Ok(engine)
}

/// The caller holds the lock of the index.
fn build_again(root_dir: &Path, manifest: EngineManifest, stored: &StoredDocs) -> io::Result<()> {
    refuse_damage(stored)?;
    // Of an attempt that was stopped, which can take as much room as the index.
    remove_unused(root_dir, |name| is_named(&manifest.segments, name));
    refuse_without_room(root_dir, &manifest, free_space(root_dir))?;
    for damaged in stored.damaged_lists() {
        crate::log!("talonsearch: {damaged}; the upgrade makes them again from the texts");
    }
    // Some old segments have an earlier version of what is in the log. They are not taken over, so the
    // log has to be on the disk before those segments go.
    save_log(root_dir, manifest.generation)?;
    at_step("ready", root_dir);
    // Opened again, so that all that is copied is checked again: a part is checked only once, and what the
    // disk damages after that would get a right checksum.
    let stored = StoredDocs::open_locked(root_dir)?;
    refuse(stored.problems().to_vec())?;
    let segments: Vec<&StoredSegment> = stored.segments().iter().map(|(s, _)| s).collect();
    let dead: Vec<SegmentTombstones> =
        stored.segments().iter().map(|(_, d)| SegmentTombstones::from_bitmap(d.clone())).collect();
    let live: usize =
        segments.iter().zip(&dead).map(|(s, d)| s.meta.doc_count as usize - d.len() as usize).sum();
    let next_seg_id = AtomicU64::new(manifest.effective_next_seg_id());
    let (schema, threads) = (stored.schema(), default_threads());
    let names = whole(|| {
        rebuild_segments_into_waves(&segments, &dead, root_dir, &next_seg_id, schema, threads)
    })
    .map_err(|e| {
        let why = format!("the index could not be built again and stays as it is: {e}");
        io::Error::new(e.kind(), why)
    })?;
    let mut built = Built::open(root_dir, names)?;
    let has: usize = built.segments.iter().map(|(_, s)| s.meta.doc_count as usize).sum();
    if has != live {
        let why =
            format!("the new index has {has} documents in place of {live}, so the old one stays");
        return Err(io::Error::other(why));
    }
    at_step("built", root_dir);
    let segments = built.segments.iter().map(|(name, _)| name.clone());
    let segments = segments.map(|name| ManifestSegment { name, tombstone_file: None }).collect();
    let generation = manifest.generation + 1;
    // The old manifest's hash is the chain head this generation builds on: 0 for an index of an
    // earlier format, whose manifests had no hash, so the chain starts at the upgrade.
    let prev_hash = manifest.hash;
    let next = EngineManifest {
        generation,
        segments,
        next_seg_id: next_seg_id.load(Ordering::Relaxed),
        // Words can be counted otherwise now. Without this, the averages of the segments apply.
        wal_avgdl: None,
        ..manifest
    };
    let written = EngineCore::write_manifest_atomic(root_dir, &next, prev_hash);
    // It may be in place all the same, if only the sync after it failed.
    if written.is_ok()
        || !EngineCore::read_manifest(root_dir).is_ok_and(|m| m.generation != generation)
    {
        built.keep();
    }
    written?;
    at_step("placed", root_dir);
    Ok(())
}

/// What the log has, and how much of that others know of. Fails if any of it is damaged.
fn read_whole_log(root_dir: &Path, generation: u64) -> io::Result<(Vec<u8>, Option<u64>)> {
    let shm = ShmReader::open(&root_dir.join("state.shm")).ok().map(|shm| shm.snapshot_versions());
    let sure = shm.and_then(|(of, offset)| (of == generation).then_some(offset));
    let raw = read_wal(&root_dir.join("l0.wal"), 0, u64::MAX)?;
    refuse(read_logged(&raw, sure).problems)?;
    Ok((raw, sure))
}

/// Tells others how long the log is, if a power loss has taken some of that. An export would miss the last
/// documents until the index is built, as it cannot tell them from a write that goes on.
fn tell_length(root_dir: &Path, generation: u64) -> io::Result<()> {
    let (raw, sure) = read_whole_log(root_dir, generation)?;
    let len = whole_writes(&raw) as u64;
    if sure.is_some_and(|sure| sure < len) {
        // Another power loss must not leave others with a length that the log does not have.
        own_file::open_or_create(&root_dir.join("l0.wal"))?.sync_all()?;
        ShmWriter::open_or_create(&root_dir.join("state.shm"), generation, len)?;
    }
    Ok(())
}

/// Writes the log to a new file and puts that in its place. A disk that failed before can say that a sync of
/// the old one worked although a part is lost.
fn save_log(root_dir: &Path, generation: u64) -> io::Result<()> {
    let (place, new) = (root_dir.join("l0.wal"), root_dir.join(LOG_AGAIN));
    // The bytes that are written, and not those that were read before.
    let (raw, _) = read_whole_log(root_dir, generation)?;
    if raw.is_empty() {
        return Ok(());
    }
    // As when an index is opened, which keeps no more.
    let len = whole_writes(&raw);
    say_cut(&place, (raw.len() - len) as u64);
    let written = (|| {
        let mut file = own_file::create_anew(&new)?;
        file.write_all(&raw[..len])?;
        file.sync_all()?;
        drop(file);
        at_step("log", root_dir);
        fs::rename(&new, &place)
    })();
    written.inspect_err(|_| {
        let _ = fs::remove_file(&new);
    })?;
    sync_dir(root_dir)
}

/// The new segments take about as much room as the old ones, which stay until those are whole.
fn refuse_without_room(
    root_dir: &Path,
    manifest: &EngineManifest,
    free: Option<u64>,
) -> io::Result<()> {
    let mut takes = 0;
    for segment in &manifest.segments {
        for file in fs::read_dir(root_dir.join(&segment.name))? {
            takes += file?.metadata()?.len();
        }
    }
    let deletions =
        manifest.segments.iter().filter_map(|segment| segment.tombstone_file.as_deref());
    for file in deletions.chain(["l0.wal"]) {
        match fs::metadata(root_dir.join(file)) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            found => takes += found?.len(),
        }
    }
    let needs = takes + takes / 4 + SPARE_BYTES;
    // Where the system does not say how much is free, a full disk stops it later, and the old index stays.
    let Some(free) = free.filter(|free| *free < needs) else { return Ok(()) };
    let mb = |bytes: u64| bytes.div_ceil(1_000_000);
    let why = format!(
        "there is not enough room on the disk to build the index again: it needs {} MB, as the old index of {} MB stays until the new one is whole, and {} MB are free in {}. Nothing was changed",
        mb(needs),
        mb(takes),
        free / 1_000_000,
        root_dir.display()
    );
    Err(io::Error::new(ErrorKind::StorageFull, why))
}

/// The bytes that this user can still write to the disk with this directory.
#[cfg(unix)]
#[expect(unsafe_code, reason = "the standard library cannot tell how much of a disk is free")]
fn free_space(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    fn wide(n: impl Into<u64>) -> u64 {
        n.into()
    }
    let dir = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut disk = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path ends with a zero, and `disk` is only read when the system has filled it.
    let disk = unsafe {
        if libc::statvfs(dir.as_ptr(), disk.as_mut_ptr()) != 0 {
            return None;
        }
        disk.assume_init()
    };
    wide(disk.f_bavail).checked_mul(wide(disk.f_frsize))
}

#[cfg(windows)]
#[expect(unsafe_code, reason = "the standard library cannot tell how much of a disk is free")]
fn free_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            to_user: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    let dir: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    // SAFETY: the path ends with a zero, and the system takes null for what is not asked for.
    let is_known = unsafe {
        GetDiskFreeSpaceExW(dir.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (is_known != 0).then_some(free)
}

#[cfg(not(any(unix, windows)))]
fn free_space(_: &Path) -> Option<u64> {
    None
}

/// Reads all documents, and names those that cannot be read.
fn refuse_damage(stored: &StoredDocs) -> io::Result<()> {
    let mut damage = stored.problems().to_vec();
    let mut more = 0;
    stored.each(|doc| {
        if let Err(e) = doc {
            if damage.len() < MOST_NAMED {
                damage.push(e.to_string());
            } else {
                more += 1;
            }
        }
        Ok(())
    })?;
    if more > 0 {
        damage.push(format!("and {more} more"));
    }
    refuse(damage)
}

/// An error that names the damage, if there is any.
fn refuse(damage: Vec<String>) -> io::Result<()> {
    if damage.is_empty() {
        return Ok(());
    }
    let why = format!(
        "the index is damaged, or may be, so it was not built again and stays as it is:\n  {}\nRestore a backup, or get the documents that are whole with `talonsearch export` and make a new index of them",
        damage.join("\n  ")
    );
    Err(io::Error::new(ErrorKind::InvalidData, why))
}

/// Lets a test look at the files here, as a power cut would leave them.
#[cfg_attr(not(test), expect(clippy::missing_const_for_fn, reason = "only tests use it"))]
fn at_step(step: &str, root_dir: &Path) {
    #[cfg(test)]
    tests::AT_STEP.with_borrow(|look| look(step, root_dir));
    #[cfg(not(test))]
    let _ = (step, root_dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::sums_of_blocks;
    use crate::DocInput;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    type Look = Box<dyn Fn(&str, &Path)>;
    thread_local! {
        pub(super) static AT_STEP: RefCell<Look> = RefCell::new(Box::new(|_, _| ()));
    }

    use crate::test_dir::TempDir;

    fn copy(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let to = to.join(entry.file_name());
            if entry.path().is_dir() {
                copy(&entry.path(), &to);
            } else {
                fs::copy(entry.path(), to).unwrap();
            }
        }
    }

    fn formats() -> Vec<PathBuf> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/formats");
        let found = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
        // `1` is from before the list of fields; `2` has text IDs from before per-index keys.
        found.filter(|path| path.is_dir() && !path.ends_with("1") && !path.ends_with("2")).collect()
    }

    #[test]
    fn an_index_from_before_the_list_of_fields_says_how_to_move_it() {
        type Way = fn(&Path) -> io::Result<()>;
        let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/formats/1/index");
        let dir = TempDir::of("up", "before_the_list", true);
        let old = dir.0.join("old");
        copy(&from, &old);
        assert!(TalonEngine::is_outdated(&old).unwrap());
        let ways: [(&str, Way); 7] = [
            ("open", |dir| TalonEngine::open(dir).map(|_| ())),
            ("open or create", |dir| {
                TalonEngine::open_or_create(dir, IndexSchema::default()).map(|_| ())
            }),
            ("read live", |dir| TalonEngine::open_read_only_live(dir).map(|_| ())),
            ("settings", |dir| TalonEngine::settings_of(dir).map(|_| ())),
            ("upgrade", |dir| TalonEngine::upgrade(dir).map(|_| ())),
            ("open upgraded", |dir| open_upgraded_aloud(dir, "test").map(|_| ())),
            ("export", |dir| StoredDocs::open(dir).map(|_| ())),
        ];
        for (name, way) in ways {
            let error = way(&old).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{name}");
            let error = error.to_string();
            for part in [
                &crate::quoted(&old),
                "before the format of TalonSearch changed",
                "`talonsearch export` of the version that made it",
                "`talonsearch import` of this version",
                "`talonsearch sync --rebuild`",
            ] {
                assert!(error.contains(part), "{name}: {error}");
            }
        }
        // It is as it was, for the version that can export it.
        for file in files(&from) {
            let (from, old) = (from.join(&file), old.join(&file));
            if from.is_file() {
                assert_eq!(fs::read(from).unwrap(), fs::read(old).unwrap(), "{file}");
            } else {
                assert_eq!(files(&from), files(&old));
            }
        }
        for file in ["schema.json", "manifest.json", "l0.wal"] {
            let read = |dir: &Path| fs::read(dir.join(file)).unwrap();
            assert_eq!(read(&from), read(&old), "{file}");
        }
    }

    fn documents(dir: &Path) -> Vec<DocInput> {
        let stored = StoredDocs::open(dir).unwrap();
        assert_eq!(stored.problems(), [""; 0]);
        let mut docs = Vec::new();
        stored
            .each(|doc| {
                docs.push(doc?);
                Ok(())
            })
            .unwrap();
        docs.sort_by_key(|doc| doc.id);
        docs
    }

    /// The names of all files, without those that only a running program needs.
    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("seg_") || n.starts_with("tomb_"))
            .collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn an_index_of_every_earlier_format_is_built_again_with_all_it_had() {
        let all = formats();
        let prev = (WORD_RULES - 1).to_string();
        assert!(
            all.iter().any(|p| p.file_name().is_some_and(|n| n == prev.as_str())),
            "missing format fixture tests/formats/{prev} for WORD_RULES={WORD_RULES}"
        );
        for format in all {
            let dir = TempDir::of("up", "formats", true);
            let old = dir.0.join("old");
            copy(&format.join("index"), &old);
            // What a followed table has given it, which must not be read again.
            let manifest = fs::read_to_string(old.join("manifest.json")).unwrap();
            let manifest = manifest.replacen('{', "{\"complete\": \"rows of a table\",", 1);
            fs::write(old.join("manifest.json"), manifest).unwrap();
            let want = documents(&old);
            assert!(want.len() > 50);
            let refused = TalonEngine::open(&old).unwrap_err().to_string();
            assert!(refused.contains("`talonsearch upgrade '"), "{refused}");

            let mut told = None;
            let (eng, upgrade) = TalonEngine::open_upgraded(&old, |u| told = Some(*u)).unwrap();
            assert_eq!(told, Some(upgrade));
            assert!(upgrade.was_needed() && upgrade.documents == want.len(), "{upgrade:?}");
            assert!(eng.is_complete("rows of a table"));
            assert_eq!(documents(&old), want);
            // The rebuilt index is sealed: its manifest carries a chain hash over the
            // (hashless) manifest it replaced, so the chain starts at the upgrade.
            let sealed: serde_json::Value =
                serde_json::from_slice(&fs::read(old.join("manifest.json")).unwrap()).unwrap();
            assert_ne!(sealed["hash"].as_u64().unwrap_or(0), 0, "upgraded manifest is sealed");
            // The same as an index that gets these documents now.
            let fresh =
                TalonEngine::create_empty(&dir.0.join("new"), eng.schema().clone()).unwrap();
            let mut copy = want.clone();
            if let Some(key) = fresh.mapper().id_key() {
                for doc in &mut copy {
                    doc.id = key.number_of(&doc.key);
                }
            }
            fresh.upsert(copy).unwrap();
            fresh.compact(2).unwrap();
            eng.compact(2).unwrap();
            for query in
                ["creme jose", "\"creme brulee\"", "bru*", "*ûlé*", "creme -journal", "œuf"]
            {
                let [a, b] = [&eng, &fresh].map(|e| {
                    let found = e.search_parsed(query, 100).unwrap();
                    let hits = found.hits.into_iter().map(|h| (h.id, h.score.to_bits()));
                    (found.total_hits, hits.collect::<Vec<_>>())
                });
                assert_eq!(a, b, "{query}");
                assert!(a.0 > 0, "{query}");
            }
            drop(eng);
            let again = TalonEngine::upgrade(&old).unwrap();
            assert!(!again.was_needed() && again.documents == want.len(), "{again:?}");
        }
    }

    /// Where each change in a log begins, and where the log ends.
    fn frames(log: &[u8]) -> Vec<usize> {
        let mut at = vec![0];
        while let Some(len) = log[at[at.len() - 1]..].first_chunk::<4>() {
            at.push(at[at.len() - 1] + 9 + u32::from_le_bytes(*len) as usize);
        }
        at
    }

    /// Makes `state.shm` say that so many bytes of the log were there for others, as after a power loss.
    fn publish(root_dir: &Path, len: usize) {
        let mut state = fs::read(root_dir.join("state.shm")).unwrap();
        state[16..24].copy_from_slice(&(len as u64).to_le_bytes());
        fs::write(root_dir.join("state.shm"), state).unwrap();
    }

    /// Every file, without the one that programs share.
    fn all_bytes(root_dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut all = Vec::new();
        for path in fs::read_dir(root_dir).unwrap().map(|e| e.unwrap().path()) {
            if path.is_dir() {
                all.extend(all_bytes(&path));
            } else if !path.ends_with("writer.lock") {
                all.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
        all.sort_unstable();
        all
    }

    /// Whatever `state.shm` says, and wherever the damage is.
    #[test]
    fn a_log_with_damage_inside_is_not_written_to() {
        for format in formats() {
            let whole = fs::read(format.join("index/l0.wal")).unwrap();
            let at = frames(&whole);
            assert!(at.len() > 6 && at[at.len() - 1] == whole.len());
            let hurt = at.len() / 2;
            for (what, byte) in [("a text", at[hurt] + 30), ("a length", at[hurt] + 1)] {
                for published in [Some(at[1]), Some(at[hurt]), Some(whole.len()), None] {
                    let what = format!("{what}, {published:?}");
                    let dir = TempDir::of("up", "inside", true);
                    copy(&format.join("index"), &dir.0);
                    let mut log = whole.clone();
                    log[byte] ^= 1;
                    fs::write(dir.0.join("l0.wal"), log).unwrap();
                    match published {
                        Some(len) => publish(&dir.0, len),
                        None => fs::remove_file(dir.0.join("state.shm")).unwrap(),
                    }
                    // Of an earlier attempt. Nothing is deleted from an index that is damaged.
                    fs::create_dir(dir.0.join("seg_99")).unwrap();
                    let before = all_bytes(&dir.0);
                    let error = TalonEngine::upgrade(&dir.0).unwrap_err().to_string();
                    assert!(error.contains("l0.wal") && error.contains("stays"), "{what}: {error}");
                    assert!(all_bytes(&dir.0) == before, "{what}");
                    assert!(dir.0.join("seg_99").exists(), "{what}");
                }
            }
        }
    }

    /// The log becomes unreadable after the first look at it.
    #[test]
    fn a_log_that_is_damaged_meanwhile_is_not_cut() {
        for format in formats() {
            let dir = TempDir::of("up", "meanwhile", true);
            copy(&format.join("index"), &dir.0);
            let place = dir.0.join("l0.wal");
            let mut log = fs::read(&place).unwrap();
            let second = frames(&log)[2];
            log[second + 30] ^= 1;
            let (to, hurt) = (place.clone(), log.clone());
            let error = TalonEngine::open_upgraded(&dir.0, move |_| fs::write(to, hurt).unwrap());
            let error = error.unwrap_err().to_string();
            assert!(error.contains("l0.wal") && error.contains("stays"), "{error}");
            assert!(fs::read(&place).unwrap() == log);
        }
    }

    #[test]
    fn an_export_meanwhile_has_every_document_after_a_power_loss() {
        for format in formats() {
            let dir = TempDir::of("up", "export", true);
            copy(&format.join("index"), &dir.0);
            let want = documents(&dir.0);
            let ends = frames(&fs::read(dir.0.join("l0.wal")).unwrap());
            publish(&dir.0, ends[ends.len() - 2]);
            let seen = Rc::new(RefCell::new(Vec::new()));
            let to = Rc::clone(&seen);
            AT_STEP.set(Box::new(move |step, root| {
                to.borrow_mut().push((step.to_owned(), documents(root)));
            }));
            TalonEngine::upgrade(&dir.0).unwrap();
            AT_STEP.set(Box::new(|_, _| ()));
            assert_eq!(seen.borrow()[0].0, "told");
            for (step, docs) in seen.take() {
                assert_eq!(docs, want, "{step}");
            }
        }
    }

    /// Looks at the files as they are at each step, also with half of the new ones, and goes on from
    /// there as the next start would.
    #[test]
    fn a_stop_at_any_step_leaves_the_old_index_or_the_new_one() {
        // Also when a write was stopped halfway, and after a power loss that took what others know.
        let of = ["whole", "stopped", "lagging", "lagging and stopped"];
        for (format, log) in formats().iter().flat_map(|f| of.map(|log| (f, log))) {
            let dir = TempDir::of("up", "stops", true);
            let old = dir.0.join("old");
            copy(&format.join("index"), &old);
            let want = documents(&old);
            let had = files(&old);
            let mut bytes = fs::read(old.join("l0.wal")).unwrap();
            if log.starts_with("lagging") {
                publish(&old, frames(&bytes)[1]);
            }
            if log.ends_with("stopped") {
                bytes.extend([200, 0, 0, 0, 1, 2, 3, 4, 1, b'{']);
                fs::write(old.join("l0.wal"), bytes).unwrap();
            }
            let stops = Rc::new(RefCell::new(Vec::new()));
            let (seen, at) = (Rc::clone(&stops), dir.0.clone());
            AT_STEP.set(Box::new(move |step, root| {
                let to = at.join(format!("at_{step}"));
                copy(root, &to);
                seen.borrow_mut().push((step.to_owned(), to));
            }));
            TalonEngine::upgrade(&old).unwrap();
            AT_STEP.set(Box::new(|_, _| ()));
            let mut stops = stops.take();
            assert_eq!(stops.len(), 5);
            // A segment is written file by file, and each of them from its start.
            let built = stops[3].1.clone();
            let new = files(&built).into_iter().find(|name| !had.contains(name)).unwrap();
            for n in 0..8 {
                let to = dir.0.join(format!("part_{n}"));
                copy(&built, &to);
                let parts = fs::read_dir(to.join(&new)).unwrap().map(|e| e.unwrap().path());
                for (i, file) in parts.enumerate() {
                    // The one that says that the segment is whole is written last.
                    if file.ends_with("meta.json") || i % 8 > n {
                        fs::remove_file(file).unwrap();
                    } else if i % 8 == n {
                        let bytes = fs::read(&file).unwrap();
                        fs::write(&file, &bytes[..bytes.len() / 2]).unwrap();
                    }
                }
                stops.push(("built".to_owned(), to));
            }
            for (step, stopped) in stops {
                assert_eq!(documents(&stopped), want, "{step}");
                let upgrade = TalonEngine::upgrade(&stopped).unwrap();
                assert_eq!(upgrade.was_needed(), step != "placed", "{step}");
                assert_eq!(documents(&stopped), want, "{step}");
                // Nothing of the attempt is left, and nothing of the old index.
                assert_eq!(files(&stopped).len(), 1, "{step} {:?}", files(&stopped));
                assert!(!stopped.join("l0.wal.again.tmp").exists(), "{step}");
            }
        }
    }

    #[test]
    fn a_damaged_index_or_one_in_use_stays_as_it_is() {
        for format in formats() {
            let dir = TempDir::of("up", "damaged", true);
            let old = dir.0.join("old");
            copy(&format.join("index"), &old);
            let (had, manifest) = (files(&old), fs::read(old.join("manifest.json")).unwrap());

            let lock = EngineCore::acquire_writer_lock(&old).unwrap();
            assert_eq!(TalonEngine::upgrade(&old).unwrap_err().kind(), ErrorKind::WouldBlock);
            drop(lock);

            let segment = old.join(&had[0]).join("docstore.bin");
            let whole = fs::read(&segment).unwrap();
            let mut bytes = whole.clone();
            let middle = bytes.len() / 2;
            bytes[middle..middle + 9].fill(0xff);
            fs::write(&segment, bytes).unwrap();
            let error = TalonEngine::upgrade(&old).unwrap_err().to_string();
            assert!(error.contains("cannot be read: block") && error.contains("stays"), "{error}");
            assert_eq!(
                (files(&old), fs::read(old.join("manifest.json")).unwrap()),
                (had, manifest)
            );

            fs::write(&segment, whole).unwrap();
            // Without `state.shm`, a broken end of the log can be a loss.
            let (state, log) = (old.join("state.shm"), old.join("l0.wal"));
            let (had_state, had_log) = (fs::read(&state).unwrap(), fs::read(&log).unwrap());
            fs::remove_file(&state).unwrap();
            fs::write(&log, &had_log[..had_log.len() - 3]).unwrap();
            let error = TalonEngine::upgrade(&old).unwrap_err().to_string();
            assert!(error.contains("cannot be told") && error.contains("stays"), "{error}");
            fs::write(&log, had_log).unwrap();
            fs::write(&state, had_state).unwrap();

            assert!(TalonEngine::upgrade(&old).unwrap().was_needed());
        }
    }

    #[test]
    fn a_full_disk_is_found_out_before_anything_is_written() {
        let dir = TempDir::of("up", "room", true);
        copy(&formats()[0].join("index"), &dir.0);
        let manifest = EngineCore::read_manifest(&dir.0).unwrap();
        assert!(free_space(&dir.0).is_some_and(|free| free > 0));
        let error = refuse_without_room(&dir.0, &manifest, Some(50_000_000)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::StorageFull);
        assert!(error.to_string().contains("needs 65 MB"), "{error}");
        assert!(error.to_string().contains("50 MB are free"), "{error}");
        // The log is written anew beside the old one.
        fs::write(dir.0.join("l0.wal"), vec![0; 150_000_000]).unwrap();
        let mut takes = 0;
        for (path, bytes) in all_bytes(&dir.0) {
            let is_shared =
                ["manifest.json", "schema.json", "state.shm"].iter().any(|n| path.ends_with(n));
            takes += if is_shared { 0 } else { bytes.len() as u64 };
        }
        let needs = takes + takes / 4 + SPARE_BYTES;
        refuse_without_room(&dir.0, &manifest, Some(needs)).unwrap();
        assert!(refuse_without_room(&dir.0, &manifest, Some(needs - 1)).is_err());
        for enough in [Some(1 << 30), None] {
            refuse_without_room(&dir.0, &manifest, enough).unwrap();
        }
    }

    /// Makes an index of this version one of format 1, with checksums, as a later version will find this one.
    fn make_old(root_dir: &Path) {
        for name in files(root_dir).into_iter().filter(|name| name.starts_with("seg_")) {
            let dir = root_dir.join(name);
            let text = fs::read_to_string(dir.join("meta.json")).unwrap();
            let ours = format!("\"word_rules\": {WORD_RULES}");
            assert!(text.contains(&ours));
            fs::write(dir.join("meta.json"), text.replace(&ours, "\"word_rules\": 1")).unwrap();
            crate::checked::write_sums(&dir, &sums_of_blocks(&dir).unwrap()).unwrap();
        }
    }

    #[test]
    fn a_wrong_byte_refuses_the_upgrade_unless_the_file_is_made_anew() {
        let dir = TempDir::of("up", "sums", true);
        let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
        let doc = |id| DocInput {
            id,
            title: format!("title {id}"),
            body: format!("all of them have this and {}", id * 7919),
            ..DocInput::default()
        };
        eng.upsert((1..=500).map(doc).collect()).unwrap();
        eng.flush_l0(2).unwrap();
        drop(eng);
        make_old(&dir.0);
        let segment = dir.0.join(&files(&dir.0)[0]);
        let want = documents(&dir.0);
        let (mut tried, mut remade) = (0, 0);
        for file in fs::read_dir(&segment).unwrap().map(|e| e.unwrap().path()) {
            let whole = fs::read(&file).unwrap();
            if whole.is_empty() {
                continue;
            }
            let mut wrong = whole.clone();
            wrong[whole.len() / 2] ^= 1;
            fs::write(&file, wrong).unwrap();
            let name = file.file_name().unwrap().to_str().unwrap();
            let is_read = name.starts_with("doc") || ["meta.json", "sums.bin"].contains(&name);
            if !is_read {
                // The new lists are those of an index without damage.
                let other = TempDir::of("up", "lists", true);
                copy(&dir.0, &other.0);
                let eng = TalonEngine::open_upgraded(&other.0, |_| ()).unwrap().0;
                assert_eq!(documents(&other.0), want, "{name}");
                assert_eq!(eng.search_parsed("have", 5).unwrap().total_hits, 500, "{name}");
                assert_eq!(eng.search_parsed("\"title 77\"", 5).unwrap().total_hits, 1, "{name}");
                fs::write(&file, whole).unwrap();
                remade += 1;
                continue;
            }
            let error = TalonEngine::upgrade(&dir.0).unwrap_err().to_string();
            // Without these two, nobody knows that the index is old, and opening it says why.
            let is_known = !["meta.json", "sums.bin"].contains(&name);
            assert!(error.contains(name), "{name}: {error}");
            assert_eq!(error.contains("stays"), is_known, "{name}: {error}");
            fs::write(&file, whole).unwrap();
            tried += 1;
        }
        assert!(tried >= 5 && remade >= 5, "{tried} {remade}");
        assert_eq!(TalonEngine::upgrade(&dir.0).unwrap().documents, 500);
    }

    /// Damage that the disk makes after the check must not get a right checksum in the new index.
    #[cfg(unix)]
    #[test]
    fn what_is_copied_is_checked_again() {
        use std::os::unix::fs::FileExt;
        for name in ["docstore.bin", "docids.bin"] {
            let dir = TempDir::of("up", "again", true);
            let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
            let doc =
                |id: u64| DocInput { id: id * 7, title: format!("t{id}"), ..DocInput::default() };
            eng.upsert((1..=900).map(doc).collect()).unwrap();
            eng.flush_l0(1).unwrap();
            drop(eng);
            make_old(&dir.0);
            let file = dir.0.join(&files(&dir.0)[0]).join(name);
            let flip = move || {
                let file = fs::File::options().read(true).write(true).open(&file).unwrap();
                let mut byte = [0];
                file.read_exact_at(&mut byte, 60).unwrap();
                file.write_all_at(&[byte[0] ^ 1], 60).unwrap();
            };
            let again = flip.clone();
            AT_STEP.set(Box::new(move |step, _| {
                if step == "ready" {
                    flip();
                }
            }));
            let had = files(&dir.0);
            let error = TalonEngine::upgrade(&dir.0).unwrap_err().to_string();
            AT_STEP.set(Box::new(|_, _| ()));
            assert!(error.contains(name) && error.contains("stays"), "{name}: {error}");
            assert_eq!(files(&dir.0), had, "{name}");
            again();
            assert_eq!(TalonEngine::upgrade(&dir.0).unwrap().documents, 900, "{name}");
        }
    }

    /// The text of a field with HTML is what a reader saw, and can look like HTML itself.
    #[test]
    fn a_text_that_looks_like_html_is_not_cleaned_again() {
        let dir = TempDir::of("up", "html", true);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title", "body": "html"}}"#).unwrap();
        let eng = TalonEngine::create_empty(&dir.0, schema).unwrap();
        let page = br#"{"id": 1, "body": "<p>write &lt;b&gt;bold&lt;/b&gt; &amp;amp; go</p>"}"#;
        eng.upsert(eng.mapper().parse_docs(page).unwrap()).unwrap();
        eng.flush_l0(1).unwrap();
        drop(eng);
        let want = documents(&dir.0);
        assert_eq!(want[0].body, "write <b>bold</b> &amp; go");
        make_old(&dir.0);
        assert!(TalonEngine::upgrade(&dir.0).unwrap().was_needed());
        assert_eq!(documents(&dir.0), want);
    }
}
