//! Single-file read-only binary bundles (`.tsb`) for browser and embedded distribution.
//!
//! Layout (all integers little-endian):
//! - `0..8`:   magic `b"TSBUNDLE"`
//! - `8..12`:  format version (`u32`, currently `1`)
//! - `12..16`: flags (`u32`, currently `0`)
//! - `16..20`: TOC byte length (`u32`, at most 16 MiB)
//! - `20..24`: CRC-32 of TOC bytes (`u32`)
//! - `24..24 + toc_len`: UTF-8 JSON [`BundleToc`] (schema, optional `id_key`, and segment entries)
//! - `24 + toc_len..`: contiguous raw bytes of the single compacted segment's files
//!
//! Every entry carries its own CRC-32 checked on [`TalonEngine::from_bundle`], so truncated or
//! corrupted downloads fail cleanly with [`io::ErrorKind::InvalidData`].

use crate::id_key::IdKey;
use crate::maintenance::Maintenance;
use crate::memtable::L0Memtable;
use crate::schema::IndexSchema;
use crate::segment::{MmapSegment, SegmentTombstones, SEGMENT_FILES};
use crate::{aggregate_meta, DocMapper, EngineCore, EngineSnapshot, TalonEngine};
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};

#[cfg(not(target_family = "wasm"))]
use crate::analyzer::WORD_RULES;
#[cfg(not(target_family = "wasm"))]
use crate::segment::{build_empty_segment, build_segment_from_docs_with_older_dict};
#[cfg(not(target_family = "wasm"))]
use crate::{default_threads, freeze, DocInput, StoredDocs};
#[cfg(not(target_family = "wasm"))]
use std::fs;
#[cfg(not(target_family = "wasm"))]
use std::io::{BufWriter, Write};
#[cfg(not(target_family = "wasm"))]
use std::sync::atomic::{AtomicU64, Ordering};

/// Magic bytes at the start of every `.tsb` bundle.
pub const BUNDLE_MAGIC: [u8; 8] = *b"TSBUNDLE";
/// Current binary bundle container version.
pub const BUNDLE_VERSION: u32 = 1;
const BUNDLE_FLAGS: u32 = 0;
const HEADER_BYTES: usize = 24;
const MAX_TOC_BYTES: usize = 16 * 1024 * 1024;

/// Summary returned when writing a bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleStats {
    /// Live documents packed into the bundle.
    pub documents: usize,
    /// Total bytes written to the bundle file or stream.
    pub bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct BundleEntry {
    name: String,
    offset: u64,
    len: u64,
    crc32: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct BundleToc {
    schema: IndexSchema,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id_key: Option<IdKey>,
    entries: Vec<BundleEntry>,
}

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg.into())
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn is_private_companion_dir(dir: &Path) -> bool {
    if dir.as_os_str().is_empty() {
        return false;
    }
    if dir.join(crate::PRIVATE_SYNC_FILE).exists() || dir.join("primary.sync.tmp").exists() {
        return true;
    }
    if dir.join("manifest.json").exists()
        && EngineCore::read_manifest(dir).is_ok_and(|m| m.private_companion)
    {
        return true;
    }
    let abs = std::path::absolute(dir).ok();
    let check = abs.as_deref().unwrap_or(dir);
    if check.file_name().and_then(|n| n.to_str()) == Some("private") {
        if let Some(parent) = check.parent() {
            if parent.join("schema.json").exists()
                && EngineCore::read_schema(parent).map_or(true, |s| s.fields.has_private())
            {
                return true;
            }
        }
    }
    false
}

#[cfg(target_family = "wasm")]
pub(crate) fn is_private_companion_dir(_dir: &Path) -> bool {
    false
}

#[cfg(not(target_family = "wasm"))]
fn reject_private(schema: &IndexSchema, dir: Option<&Path>, is_companion: bool) -> io::Result<()> {
    if schema.fields.has_private() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "cannot create a browser bundle from an index with `private` fields; remove `private` fields from the schema first",
        ));
    }
    if is_companion || dir.is_some_and(is_private_companion_dir) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "cannot create a browser bundle from a `private/` companion index directory",
        ));
    }
    Ok(())
}

/// Generates a fresh, independent `IdKey` for a `text_id` bundle so the source index's private
/// manifest key is never disclosed in a published `.tsb` file.
#[cfg(not(target_family = "wasm"))]
fn fresh_bundle_key(schema: &IndexSchema, source: Option<IdKey>) -> Option<IdKey> {
    if !schema.fields.has_text_ids() {
        return None;
    }
    loop {
        let key = IdKey::random();
        if Some(key) != source {
            return Some(key);
        }
    }
}

/// Removes a temporary directory when dropped.
#[cfg(not(target_family = "wasm"))]
struct TempDir(PathBuf);

#[cfg(not(target_family = "wasm"))]
impl TempDir {
    fn create() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..1024 {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("talon_bundle_{pid}_{n}"));
            match freeze::create_private_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("could not create a temporary directory for bundle build"))
    }
}

#[cfg(not(target_family = "wasm"))]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(not(target_family = "wasm"))]
fn write_segment_files(
    schema: &IndexSchema,
    id_key: Option<IdKey>,
    files: Vec<(&'static str, Vec<u8>)>,
    documents: usize,
    out: &mut impl Write,
) -> io::Result<BundleStats> {
    reject_private(schema, None, false)?;
    if schema.fields.has_text_ids() && id_key.is_none() {
        return Err(invalid_data("index with `text_id` is missing its `id_key`"));
    }
    let mut entries = Vec::with_capacity(files.len());
    let mut offset = 0u64;
    for (name, bytes) in &files {
        let len = bytes.len() as u64;
        entries.push(BundleEntry {
            name: (*name).to_owned(),
            offset,
            len,
            crc32: crc32fast::hash(bytes),
        });
        offset = offset
            .checked_add(len)
            .ok_or_else(|| io::Error::other("bundle payload size overflow"))?;
    }
    let toc = BundleToc {
        schema: schema.clone(),
        id_key: schema.fields.has_text_ids().then_some(id_key).flatten(),
        entries,
    };
    let toc_bytes = serde_json::to_vec(&toc).map_err(io::Error::other)?;
    if toc_bytes.len() > MAX_TOC_BYTES {
        return Err(io::Error::other("bundle table of contents exceeds 16 MiB limit"));
    }
    let toc_len = u32::try_from(toc_bytes.len()).map_err(io::Error::other)?;
    let toc_crc = crc32fast::hash(&toc_bytes);

    let mut header = [0u8; HEADER_BYTES];
    header[0..8].copy_from_slice(&BUNDLE_MAGIC);
    header[8..12].copy_from_slice(&BUNDLE_VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&BUNDLE_FLAGS.to_le_bytes());
    header[16..20].copy_from_slice(&toc_len.to_le_bytes());
    header[20..24].copy_from_slice(&toc_crc.to_le_bytes());

    out.write_all(&header)?;
    out.write_all(&toc_bytes)?;
    for (_, bytes) in &files {
        out.write_all(bytes)?;
    }
    let total = (HEADER_BYTES as u64)
        .checked_add(u64::from(toc_len))
        .and_then(|n| n.checked_add(offset))
        .ok_or_else(|| io::Error::other("bundle total size overflow"))?;
    Ok(BundleStats { documents, bytes: total })
}

#[cfg(not(target_family = "wasm"))]
fn build_single_segment_files(
    schema: &IndexSchema,
    id_key: Option<IdKey>,
    docs: &[DocInput],
    threads: usize,
) -> io::Result<Vec<(&'static str, Vec<u8>)>> {
    let temp = TempDir::create()?;
    let seg_dir = temp.0.join("seg");
    if docs.is_empty() {
        build_empty_segment(&seg_dir, schema)?;
    } else {
        let numbers: Option<Vec<u64>> =
            id_key.map(|key| docs.iter().map(|doc| key.number_of(&doc.key)).collect());
        build_segment_from_docs_with_older_dict(
            docs,
            numbers.as_deref(),
            &seg_dir,
            schema,
            threads.max(1),
            None,
        )?;
    }
    let mut files = Vec::with_capacity(SEGMENT_FILES.len());
    for &name in SEGMENT_FILES {
        if name == "sums.bin" {
            continue;
        }
        let path = seg_dir.join(name);
        match fs::read(&path) {
            Ok(bytes) => files.push((name, bytes)),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(files)
}

#[cfg(not(target_family = "wasm"))]
fn collect_live_docs(snap: &EngineSnapshot) -> io::Result<Vec<DocInput>> {
    let mut docs = Vec::with_capacity(snap.meta.doc_count as usize + snap.l0.len());
    for (seg, dead) in snap.segments.iter().zip(&snap.tombstones) {
        let bs = seg.docstore_block_size();
        let blocks = (seg.meta.doc_count as usize).div_ceil(bs);
        for block in 0..blocks {
            let first = (block * bs) as u32;
            let end = ((block + 1) * bs).min(seg.meta.doc_count as usize) as u32;
            if (first..end).all(|d| dead.contains(d)) {
                continue;
            }
            let block_docs =
                seg.decode_stored_block(block, |slot| !dead.contains(first + slot as u32))?;
            docs.extend(block_docs);
        }
    }
    for doc in snap.l0.live_docs() {
        docs.push((*doc).clone());
    }
    Ok(docs)
}

/// Writes a single-file read-only browser bundle from any on-disk index directory (whether or not
/// a writer or server is currently open on it). Does not modify the source index.
#[cfg(not(target_family = "wasm"))]
pub fn write_bundle_from_dir(index_dir: &Path, out: &mut impl Write) -> io::Result<BundleStats> {
    if is_private_companion_dir(index_dir) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "cannot create a browser bundle from a `private/` companion index directory",
        ));
    }
    if TalonEngine::is_outdated(index_dir)? {
        let quoted = crate::quoted(index_dir);
        return Err(invalid_data(format!(
            "the index in {quoted} has an older format; run `talonsearch upgrade {quoted}` first"
        )));
    }
    if index_dir.join("state.shm").exists() {
        let eng = TalonEngine::open_read_only_live(index_dir)?;
        return eng.write_bundle(out);
    }
    crate::checked::whole(|| {
        let stored = StoredDocs::open(index_dir)?;
        if !stored.problems().is_empty() {
            return Err(invalid_data(format!(
                "cannot build a bundle from a damaged index: {}",
                stored.problems().join("; ")
            )));
        }
        let schema = stored.schema().clone();
        reject_private(&schema, Some(index_dir), false)?;
        let mapper = EngineCore::read_mapper(index_dir, &schema)?;
        let bundle_key = fresh_bundle_key(&schema, mapper.id_key());
        let mut docs = Vec::with_capacity(stored.len());
        stored.each(|doc| {
            docs.push(doc?);
            Ok(())
        })?;
        let files = build_single_segment_files(&schema, bundle_key, &docs, default_threads())?;
        write_segment_files(&schema, bundle_key, files, docs.len(), out)
    })
}

/// Computes the permission bits to apply to a replacement staging file before renaming over an
/// existing destination.
///
/// - When either the existing destination or the staged file has an extended POSIX ACL (where the
///   Unix group bits act as the ACL mask rather than owning-group permissions), the replacement
///   stays strictly owner-only (`0o600`).
/// - When the staging file's `gid` differs from the existing file's `gid`, group bits are stripped
///   so the staging directory's default group never gains access to a group-restricted file (e.g.
///   `0640` -> `0600`).
#[cfg(any(unix, test))]
pub(crate) const fn effective_replacement_mode(
    existing_mode: u32,
    existing_gid: u32,
    staged_gid: u32,
    has_acl: bool,
) -> u32 {
    if has_acl {
        return 0o600;
    }
    let mode = existing_mode & 0o777;
    if staged_gid == existing_gid {
        mode
    } else {
        mode & 0o707
    }
}

#[cfg(all(unix, not(target_family = "wasm")))]
#[derive(Debug, Clone, Copy)]
struct ExistingPerms {
    mode: u32,
    gid: u32,
    has_acl: bool,
}

#[cfg(all(unix, not(target_family = "wasm")))]
fn path_has_extended_acl(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        // Fail closed if the ACL xattr cannot be read.
        crate::rights::has_access_list(path).unwrap_or(true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

/// A sibling `.part` file staged beside a resolved bundle destination.
///
/// When replacing an existing file on Unix, the staging file is always created owner-only
/// (`0o600`) before any bytes are written. Calling [`StagedFile::finish`] checks `gid` and
/// extended POSIX ACLs before restoring any permission bits and syncs the file prior to atomic
/// rename onto [`StagedFile::dest`].
#[cfg(not(target_family = "wasm"))]
#[derive(Debug)]
pub struct StagedFile {
    /// Path of the temporary `.part` staging file.
    pub path: PathBuf,
    /// Resolved final destination path (following any existing symlink to its target file's own
    /// directory so a replacement never writes into a shared directory beside a link).
    pub dest: PathBuf,
    #[cfg(unix)]
    existing: Option<ExistingPerms>,
}

#[cfg(not(target_family = "wasm"))]
impl StagedFile {
    /// Finalizes replacement permissions on Unix (keeping the file `0o600` if either the original
    /// destination or the staged file has an extended POSIX ACL, and keeping group bits only when
    /// the staged file's `gid` matches the existing destination's `gid`) and syncs `file` to disk.
    pub fn finish(&self, file: fs::File) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(existing) = self.existing {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let staged_gid = file.metadata()?.gid();
            let has_acl = existing.has_acl || path_has_extended_acl(&self.path);
            let mode = effective_replacement_mode(existing.mode, existing.gid, staged_gid, has_acl);
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        file.sync_all()
    }
}

/// Creates a unique sibling staging `.part` file beside `dest` before writing bundle bytes.
///
/// If `dest` is a symlink, it is resolved with [`fs::canonicalize`] so staging and atomic rename
/// happen inside the target file's own directory (refusing dangling symlinks and non-regular
/// targets). On Unix, when replacing an existing file, the staging file is created owner-only
/// (`0o600`) before any bytes are written, and [`StagedFile::finish`] restores safe replacement
/// permissions immediately prior to rename. Brand-new destinations keep default permissions under
/// the caller's umask.
#[cfg(not(target_family = "wasm"))]
pub fn create_staged_file(dest: &Path) -> io::Result<(StagedFile, fs::File)> {
    static PART_SEQ: AtomicU64 = AtomicU64::new(0);
    let (final_dest, existing_meta) = match fs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = fs::canonicalize(dest)?;
            let target_meta = fs::metadata(&target)?;
            if !target_meta.is_file() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("{} is not a regular file", dest.display()),
                ));
            }
            (target, Some(target_meta))
        }
        Ok(meta) if !meta.is_file() => {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("{} is not a regular file", dest.display()),
            ));
        }
        Ok(meta) => (dest.to_path_buf(), Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => (dest.to_path_buf(), None),
        Err(e) => return Err(e),
    };
    let parent =
        final_dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let name = final_dest.file_name().unwrap_or_default().to_string_lossy();
    let pid = std::process::id();
    #[cfg(unix)]
    let existing = existing_meta.map(|m| {
        use std::os::unix::fs::MetadataExt;
        ExistingPerms {
            mode: m.mode() & 0o777,
            gid: m.gid(),
            has_acl: path_has_extended_acl(&final_dest),
        }
    });
    #[cfg(not(unix))]
    let _ = existing_meta;
    loop {
        let n = PART_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.{pid}-{n}.part"));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if existing.is_some() {
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                let staged = StagedFile {
                    path: candidate,
                    dest: final_dest,
                    #[cfg(unix)]
                    existing,
                };
                return Ok((staged, file));
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

impl EngineCore {
    /// Writes a self-contained single-file read-only bundle of all live documents in this index.
    /// Does not mutate the index; works on both read-write and read-only handles.
    #[cfg(not(target_family = "wasm"))]
    pub fn write_bundle(&self, out: &mut impl Write) -> io::Result<BundleStats> {
        reject_private(&self.schema, Some(&self.root_dir), self.is_private_companion)?;
        crate::checked::whole(|| {
            self.maybe_refresh_reader()?;
            let snap = self.snap.load();
            if !self.schema.fields.has_text_ids()
                && snap.l0.is_empty()
                && snap.segments.len() == 1
                && snap.tombstones[0].is_empty()
                && snap.segments[0].meta.word_rules == WORD_RULES
                && snap.segments[0].has_sums()
                && !snap.segments[0].has_docstore_dict()
            {
                let files = snap.segments[0].verified_bundle_files()?;
                return write_segment_files(
                    &self.schema,
                    None,
                    files,
                    snap.meta.doc_count as usize,
                    out,
                );
            }
            let bundle_key = fresh_bundle_key(&self.schema, self.mapper.id_key());
            let docs = collect_live_docs(&snap)?;
            let files =
                build_single_segment_files(&self.schema, bundle_key, &docs, default_threads())?;
            write_segment_files(&self.schema, bundle_key, files, docs.len(), out)
        })
    }

    /// Writes a self-contained single-file read-only bundle to `path` atomically.
    /// Stages to a sibling temp file (preserving restricted Unix permissions when replacing an
    /// existing file), flushes and syncs it, and renames it into place only on success so an
    /// existing file at `path` is never truncated on error.
    #[cfg(not(target_family = "wasm"))]
    pub fn write_bundle_file(&self, path: &Path) -> io::Result<BundleStats> {
        reject_private(&self.schema, Some(&self.root_dir), self.is_private_companion)?;
        let (staged, file) = create_staged_file(path)?;
        let parent = staged
            .dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let result = (|| {
            let mut writer = BufWriter::with_capacity(256 * 1024, file);
            let stats = self.write_bundle(&mut writer)?;
            writer.flush()?;
            let file = writer.into_inner().map_err(io::IntoInnerError::into_error)?;
            staged.finish(file)?;
            fs::rename(&staged.path, &staged.dest)?;
            let _ = crate::sync_dir(parent);
            Ok(stats)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&staged.path);
        }
        result
    }
}

impl TalonEngine {
    /// Opens a read-only in-memory engine backed directly by a single-file `.tsb` bundle.
    /// Works identically on native targets and `wasm32` with zero disk I/O and zero re-indexing.
    pub fn from_bundle(bytes: Vec<u8>) -> io::Result<Self> {
        if bytes.len() < HEADER_BYTES {
            return Err(invalid_data("bundle is truncated (shorter than 24-byte header)"));
        }
        if bytes[0..8] != BUNDLE_MAGIC {
            return Err(invalid_data("not a TalonSearch bundle (bad magic header)"));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != BUNDLE_VERSION {
            let why = if version > BUNDLE_VERSION {
                format!(
                    "bundle format version {version} is newer than this build (supports version {BUNDLE_VERSION})"
                )
            } else {
                format!(
                    "bundle format version {version} is unsupported (expected version {BUNDLE_VERSION})"
                )
            };
            return Err(invalid_data(why));
        }
        let flags = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        if flags != BUNDLE_FLAGS {
            return Err(invalid_data(format!("bundle has unsupported flags: 0x{flags:08x}")));
        }
        let toc_len = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        if toc_len > MAX_TOC_BYTES {
            return Err(invalid_data("bundle table of contents exceeds maximum size"));
        }
        let toc_crc = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
        let payload_start = HEADER_BYTES
            .checked_add(toc_len)
            .ok_or_else(|| invalid_data("bundle table of contents length overflow"))?;
        if payload_start > bytes.len() {
            return Err(invalid_data("bundle is truncated inside its table of contents"));
        }
        let toc_bytes = &bytes[HEADER_BYTES..payload_start];
        if crc32fast::hash(toc_bytes) != toc_crc {
            return Err(invalid_data("bundle table of contents checksum mismatch"));
        }
        let toc: BundleToc = serde_json::from_slice(toc_bytes)
            .map_err(|e| invalid_data(format!("invalid bundle table of contents: {e}")))?;
        if toc.schema.fields.has_private() {
            return Err(invalid_data(
                "bundle schema declares `private` fields, which are not allowed in read-only browser bundles",
            ));
        }
        if toc.schema.fields.has_text_ids() && toc.id_key.is_none() {
            return Err(invalid_data("bundle with `text_id` is missing `id_key`"));
        }
        if toc.entries.is_empty() {
            return Err(invalid_data("bundle contains no segment files"));
        }

        let mut ranges: FxHashMap<String, Range<usize>> =
            FxHashMap::with_capacity_and_hasher(toc.entries.len(), FxBuildHasher);
        let mut max_end = payload_start;
        for entry in toc.entries {
            if entry.name == "sums.bin" || !SEGMENT_FILES.contains(&entry.name.as_str()) {
                return Err(invalid_data(format!(
                    "bundle contains unknown segment entry {:?}",
                    entry.name
                )));
            }
            let off = usize::try_from(entry.offset)
                .map_err(|_| invalid_data("bundle entry offset overflow"))?;
            let len = usize::try_from(entry.len)
                .map_err(|_| invalid_data("bundle entry length overflow"))?;
            let start = payload_start
                .checked_add(off)
                .ok_or_else(|| invalid_data("bundle entry offset overflow"))?;
            let end = start
                .checked_add(len)
                .ok_or_else(|| invalid_data("bundle entry range overflow"))?;
            let slice = bytes.get(start..end).ok_or_else(|| {
                invalid_data(format!(
                    "bundle is truncated in `{}` (expected {len} bytes)",
                    entry.name
                ))
            })?;
            if crc32fast::hash(slice) != entry.crc32 {
                return Err(invalid_data(format!(
                    "bundle entry `{}` failed checksum verification",
                    entry.name
                )));
            }
            if ranges.insert(entry.name.clone(), start..end).is_some() {
                return Err(invalid_data(format!("bundle has duplicate entry `{}`", entry.name)));
            }
            max_end = max_end.max(end);
        }
        if max_end != bytes.len() {
            return Err(invalid_data("bundle has unexpected trailing bytes"));
        }

        let data: Arc<[u8]> = Arc::from(bytes);
        let (segments, tombstones, meta) = crate::checked::whole(|| {
            let seg = Arc::new(MmapSegment::open_from_bytes("bundle".to_owned(), data, &ranges)?);
            let segments = vec![seg];
            let tombstones = vec![SegmentTombstones::empty()];
            let meta = aggregate_meta(&segments, &tombstones);
            Ok((segments, tombstones, meta))
        })?;
        let (l0, _, wal_offset) =
            L0Memtable::open_with_mode(None, true, 0, &toc.schema, meta.avgdl())?;
        let snapshot = EngineSnapshot {
            generation: 1,
            wal_offset,
            manifest_segments: Vec::new(),
            segments,
            tombstones,
            l0: Arc::new(l0),
            meta,
        };
        let id_key = if toc.schema.fields.has_text_ids() { toc.id_key } else { None };
        let mapper = Arc::new(DocMapper::with_key(&toc.schema, id_key));
        let core = Arc::new_cyclic(|me| EngineCore {
            root_dir: PathBuf::new(),
            mapper,
            sync: Mutex::new(None),
            schema: toc.schema,
            snap: ArcSwap::from_pointee(snapshot),
            write_lock: Mutex::new(()),
            _writer_flock: None,
            shm_writer: None,
            shm_reader: None,
            read_only_bundle: true,
            is_private_companion: false,
            maintenance: Maintenance::new(1),
            half_published: AtomicBool::new(false),
            complete: Mutex::new(None),
            writes_from: Mutex::new(None),
            private: None,
            private_synced: Mutex::new(None),
            #[cfg(test)]
            crash_test: Mutex::new(None),
            me: Weak::clone(me),
        });
        Ok(Self { core })
    }
}

#[cfg(test)]
mod tests {
    use super::effective_replacement_mode;

    #[test]
    fn effective_replacement_mode_strips_group_bits_on_gid_mismatch_and_acls() {
        // Matching gid without extended ACL preserves mode bits cleanly.
        assert_eq!(effective_replacement_mode(0o600, 1000, 1000, false), 0o600);
        assert_eq!(effective_replacement_mode(0o640, 1000, 1000, false), 0o640);
        assert_eq!(effective_replacement_mode(0o644, 1000, 1000, false), 0o644);
        assert_eq!(effective_replacement_mode(0o100_640, 1000, 1000, false), 0o640);

        // Mismatched gid strips group bits so a different default group never gains read access.
        assert_eq!(effective_replacement_mode(0o600, 1000, 2000, false), 0o600);
        assert_eq!(effective_replacement_mode(0o640, 1000, 2000, false), 0o600);
        assert_eq!(effective_replacement_mode(0o660, 1000, 2000, false), 0o600);
        assert_eq!(effective_replacement_mode(0o644, 1000, 2000, false), 0o604);

        // Any extended POSIX ACL keeps the replacement strictly owner-only (0600), because Unix
        // group bits represent the ACL mask rather than owning-group permissions.
        assert_eq!(effective_replacement_mode(0o640, 1000, 1000, true), 0o600);
        assert_eq!(effective_replacement_mode(0o644, 1000, 1000, true), 0o600);
        assert_eq!(effective_replacement_mode(0o660, 1000, 2000, true), 0o600);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replacing_file_with_extended_posix_acl_stays_owner_only() {
        use crate::{DocInput, IndexSchema, TalonEngine};
        use std::fs;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        const NOBODY: u32 = 65_534;
        const NO_ID: u32 = u32::MAX;

        let dir = std::env::temp_dir().join(format!("talon_bundle_acl_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let eng = TalonEngine::create_empty(&dir.join("idx"), IndexSchema::default()).unwrap();
        eng.upsert_live(DocInput { id: 1, title: "ACL bundle".into(), ..DocInput::default() })
            .unwrap();

        let dest = dir.join("acl.tsb");
        fs::write(&dest, b"placeholder").unwrap();
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o600)).unwrap();

        // Write an extended POSIX ACL granting read to one named user (nobody) while the owning
        // group has 0 permissions; the Unix group bits become the ACL mask (`040` -> mode `0640`).
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (1u16, 6u16, NO_ID), // ACL_USER_OBJ: rw-
            (2, 4, NOBODY),      // ACL_USER(nobody): r--
            (4, 0, NO_ID),       // ACL_GROUP_OBJ: ---
            (16, 4, NO_ID),      // ACL_MASK: r--
            (32, 0, NO_ID),      // ACL_OTHER: ---
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        let c_dest = std::ffi::CString::new(dest.as_os_str().as_bytes()).unwrap();
        #[expect(unsafe_code, reason = "set a POSIX ACL in test to verify fail-closed replacement")]
        let rc = unsafe {
            libc::setxattr(
                c_dest.as_ptr(),
                c"system.posix_acl_access".as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        if rc != 0 {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        // Confirm stat() now reports group bits `040` (the ACL mask) on the original file.
        assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o640);

        // Replacing `dest` must NOT copy `0640` onto the new file without the ACL; it must stay 0600.
        eng.write_bundle_file(&dest).unwrap();
        let final_mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            final_mode, 0o600,
            "replacing a file with an extended POSIX ACL must stay 0600, got {final_mode:o}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
