//! Single-file read-only binary bundles (`.tsb`) for browser and embedded distribution.
//!
//! Layout (all integers little-endian):
//! - `0..8`:   magic `b"TSBUNDLE"`
//! - `8..12`:  format version (`u32`, currently `1`)
//! - `12..16`: flags (`u32`, currently `0`)
//! - `16..20`: TOC byte length (`u32`, at most 16 MiB)
//! - `20..24`: CRC-32 of TOC bytes (`u32`)
//! - `24..24 + toc_len`: UTF-8 JSON [`BundleToc`] (schema, optional `id_key`, whether there are
//!   Chinese, Japanese or Korean words, and segment entries)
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
use crate::analyzer::{is_cjk, WORD_RULES};
#[cfg(not(target_family = "wasm"))]
use crate::checked::Checked;
#[cfg(not(target_family = "wasm"))]
use crate::segment::{build_empty_segment, build_segment_from_docs_with_older_dict};
#[cfg(not(target_family = "wasm"))]
use crate::{default_threads, freeze, DocInput, StoredDocs};
#[cfg(not(target_family = "wasm"))]
use std::fs;
#[cfg(not(target_family = "wasm"))]
use std::io::{BufWriter, Read, Seek, Write};
#[cfg(not(target_family = "wasm"))]
use std::sync::atomic::{AtomicU64, Ordering};

/// Magic bytes at the start of every `.tsb` bundle.
pub const BUNDLE_MAGIC: [u8; 8] = *b"TSBUNDLE";
/// Current binary bundle container version.
pub const BUNDLE_VERSION: u32 = 1;
const BUNDLE_FLAGS: u32 = 0;
const HEADER_BYTES: usize = 24;
const MAX_TOC_BYTES: usize = 16 * 1024 * 1024;
#[cfg(not(target_family = "wasm"))]
const STREAM_BUF_BYTES: usize = 64 * 1024;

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
    /// Whether the words of the documents or the synonyms have Chinese, Japanese or Korean characters, so
    /// that a page loads an engine that can search them. A bundle that does not say may have some.
    #[serde(default = "may_have_cjk")]
    cjk: bool,
    entries: Vec<BundleEntry>,
}

const fn may_have_cjk() -> bool {
    true
}

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg.into())
}

/// Returns `true` when `dir` is (or was frozen from) an internal `<index>/private` companion
/// index rather than a standalone public index.
#[cfg(not(target_family = "wasm"))]
pub fn is_private_companion_dir(dir: &Path) -> bool {
    if dir.join(crate::PRIVATE_SYNC_FILE).exists() || dir.join("primary.sync.tmp").exists() {
        return true;
    }
    if dir.join("manifest.json").exists()
        && EngineCore::read_manifest(dir).is_ok_and(|m| m.private_companion == Some(true))
    {
        return true;
    }
    let abs = if dir.as_os_str().is_empty() {
        std::env::current_dir().ok()
    } else {
        std::path::absolute(dir).ok()
    };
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
pub fn is_private_companion_dir(_dir: &Path) -> bool {
    false
}

#[cfg(not(target_family = "wasm"))]
fn require_non_empty_source_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "source index directory path must not be empty",
        ));
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
fn reject_private(
    schema: &IndexSchema,
    dir: Option<&Path>,
    private_companion: Option<bool>,
) -> io::Result<()> {
    if schema.fields.has_private() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "cannot create a browser bundle from an index with `private` fields; remove `private` fields from the schema first",
        ));
    }
    if private_companion == Some(true) || dir.is_some_and(is_private_companion_dir) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "cannot create a browser bundle from a `private/` companion index directory",
        ));
    }
    if private_companion != Some(false) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "cannot create a browser bundle from an index without public provenance in manifest.json; rebuild the public index with this version first",
        ));
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
fn reject_private_dir(index_dir: &Path) -> io::Result<()> {
    require_non_empty_source_dir(index_dir)?;
    if is_private_companion_dir(index_dir) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "cannot create a browser bundle from a `private/` companion index directory",
        ));
    }
    let manifest = EngineCore::read_manifest(index_dir)?;
    let schema = EngineCore::read_schema(index_dir)?;
    reject_private(&schema, Some(index_dir), manifest.private_companion)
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
pub(crate) enum BundleSource<'a> {
    Checked(&'a Checked),
    Bytes(&'static str, Vec<u8>),
    /// An on-disk file. When `remove_after_stream` is `Some(path)`, the file belongs to a private
    /// temporary build directory and is unlinked immediately after its handle is dropped and its
    /// streamed bytes pass verification so its disk space does not coexist with the full output.
    File {
        name: &'static str,
        file: fs::File,
        remove_after_stream: Option<PathBuf>,
    },
}

#[cfg(not(target_family = "wasm"))]
struct HashingWriter<'a, W: Write> {
    inner: &'a mut W,
    hasher: crc32fast::Hasher,
    written: u64,
}

#[cfg(not(target_family = "wasm"))]
impl<'a, W: Write> HashingWriter<'a, W> {
    fn new(inner: &'a mut W) -> Self {
        Self { inner, hasher: crc32fast::Hasher::new(), written: 0 }
    }
}

#[cfg(not(target_family = "wasm"))]
impl<W: Write> Write for HashingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written = self
            .written
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::other("bundle payload size overflow"))?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(not(target_family = "wasm"))]
fn write_bundle_sources(
    schema: &IndexSchema,
    id_key: Option<IdKey>,
    cjk: bool,
    mut sources: Vec<BundleSource<'_>>,
    documents: usize,
    out: &mut impl Write,
) -> io::Result<BundleStats> {
    reject_private(schema, None, Some(false))?;
    if schema.fields.has_text_ids() && id_key.is_none() {
        return Err(invalid_data("index with `text_id` is missing its `id_key`"));
    }
    let mut entries = Vec::with_capacity(sources.len());
    let mut offset = 0u64;
    let mut scan_buf: Vec<u8> = Vec::new();
    for source in &mut sources {
        let (name, len, crc32) = match source {
            BundleSource::Checked(file) => {
                let (len, crc32) = file.verify_and_crc32()?;
                (file.name(), len, crc32)
            }
            BundleSource::Bytes(name, bytes) => (*name, bytes.len() as u64, crc32fast::hash(bytes)),
            BundleSource::File { name, file, .. } => {
                if scan_buf.is_empty() {
                    scan_buf.resize(STREAM_BUF_BYTES, 0);
                }
                let mut hasher = crc32fast::Hasher::new();
                let mut len = 0u64;
                loop {
                    let n = file.read(&mut scan_buf)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&scan_buf[..n]);
                    len = len
                        .checked_add(n as u64)
                        .ok_or_else(|| io::Error::other("bundle payload size overflow"))?;
                }
                (*name, len, hasher.finalize())
            }
        };
        entries.push(BundleEntry { name: name.to_owned(), offset, len, crc32 });
        offset = offset
            .checked_add(len)
            .ok_or_else(|| io::Error::other("bundle payload size overflow"))?;
    }
    drop(scan_buf);

    let toc = BundleToc {
        schema: schema.clone(),
        id_key: schema.fields.has_text_ids().then_some(id_key).flatten(),
        cjk: cjk || schema.synonyms.groups().concat().iter().any(|word| word.contains(is_cjk)),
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

    let mut block_buf = Vec::new();
    for (source, entry) in sources.into_iter().zip(&toc.entries) {
        match source {
            BundleSource::Checked(file) => {
                file.stream_verified(entry.len, entry.crc32, &mut block_buf, out)?;
            }
            BundleSource::Bytes(_, bytes) => {
                out.write_all(&bytes)?;
            }
            BundleSource::File { name, mut file, remove_after_stream } => {
                file.rewind()?;
                let mut hw = HashingWriter::new(out);
                let copied = {
                    let mut limited = file.take(entry.len.saturating_add(1));
                    io::copy(&mut limited, &mut hw)?
                };
                if copied != entry.len
                    || hw.written != entry.len
                    || hw.hasher.finalize() != entry.crc32
                {
                    return Err(invalid_data(format!(
                        "bundle source file `{name}` changed while writing bundle"
                    )));
                }
                if let Some(path) = remove_after_stream {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }

    let total = (HEADER_BYTES as u64)
        .checked_add(u64::from(toc_len))
        .and_then(|n| n.checked_add(offset))
        .ok_or_else(|| io::Error::other("bundle total size overflow"))?;
    Ok(BundleStats { documents, bytes: total })
}

#[cfg(not(target_family = "wasm"))]
fn write_segment_dir(
    schema: &IndexSchema,
    id_key: Option<IdKey>,
    seg_dir: &Path,
    documents: usize,
    unlink_consumed: bool,
    out: &mut impl Write,
) -> io::Result<BundleStats> {
    let cjk = crate::checked::whole(|| MmapSegment::open(seg_dir)?.dict().has_cjk())?;
    let mut sources = Vec::with_capacity(SEGMENT_FILES.len());
    for &name in SEGMENT_FILES {
        let path = seg_dir.join(name);
        if name == "sums.bin" {
            if unlink_consumed {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        match fs::File::open(&path) {
            Ok(file) => sources.push(BundleSource::File {
                name,
                file,
                remove_after_stream: unlink_consumed.then_some(path),
            }),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    write_bundle_sources(schema, id_key, cjk, sources, documents, out)
}

#[cfg(not(target_family = "wasm"))]
fn write_single_segment_bundle(
    schema: &IndexSchema,
    id_key: Option<IdKey>,
    docs: Vec<DocInput>,
    threads: usize,
    out: &mut impl Write,
) -> io::Result<BundleStats> {
    reject_private(schema, None, Some(false))?;
    if schema.fields.has_text_ids() && id_key.is_none() {
        return Err(invalid_data("index with `text_id` is missing its `id_key`"));
    }
    let temp = TempDir::create()?;
    let seg_dir = temp.0.join("seg");
    let doc_count = docs.len();
    if docs.is_empty() {
        build_empty_segment(&seg_dir, schema)?;
    } else {
        let numbers: Option<Vec<u64>> =
            id_key.map(|key| docs.iter().map(|doc| key.number_of(&doc.key)).collect());
        build_segment_from_docs_with_older_dict(
            &docs,
            numbers.as_deref(),
            &seg_dir,
            schema,
            threads.max(1),
            None,
        )?;
    }
    drop(docs);
    write_segment_dir(schema, id_key, &seg_dir, doc_count, true, out)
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
    reject_private_dir(index_dir)?;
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
        let manifest = EngineCore::read_manifest(index_dir)?;
        let schema = stored.schema().clone();
        reject_private(&schema, Some(index_dir), manifest.private_companion)?;
        let mapper = EngineCore::read_mapper(index_dir, &schema)?;
        let bundle_key = fresh_bundle_key(&schema, mapper.id_key());
        let mut docs = Vec::with_capacity(stored.len());
        stored.each(|doc| {
            docs.push(doc?);
            Ok(())
        })?;
        write_single_segment_bundle(&schema, bundle_key, docs, default_threads(), out)
    })
}

/// Writes a single-file read-only browser bundle from any on-disk index directory to a new file
/// at `path`. Refuses existing files/symlinks, private indexes/companions, and any path inside
/// `index_dir`.
#[cfg(not(target_family = "wasm"))]
pub fn write_bundle_file_from_dir(index_dir: &Path, path: &Path) -> io::Result<BundleStats> {
    reject_private_dir(index_dir)?;
    write_new_bundle_file(path, Some(index_dir), |writer| write_bundle_from_dir(index_dir, writer))
}

/// Validates that `dest` is a new file path outside `source_dir`, stages into a sibling `.part`
/// file, flushes and syncs it, and publishes exclusively without ever overwriting an existing
/// file, directory, or symlink.
#[cfg(not(target_family = "wasm"))]
fn write_new_bundle_file(
    dest: &Path,
    source_dir: Option<&Path>,
    write: impl FnOnce(&mut BufWriter<fs::File>) -> io::Result<BundleStats>,
) -> io::Result<BundleStats> {
    static PART_SEQ: AtomicU64 = AtomicU64::new(0);
    let file_name = dest.file_name().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} is not a valid bundle file path", dest.display()),
        )
    })?;
    let dest_parent =
        dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let parent_canon = fs::canonicalize(dest_parent)?;
    let final_dest = parent_canon.join(file_name);

    if let Some(src) = source_dir {
        require_non_empty_source_dir(src)?;
        let source_canon = fs::canonicalize(src)?;
        let inside_source = parent_canon.starts_with(&source_canon)
            || (fs::symlink_metadata(&final_dest).is_ok_and(|m| m.file_type().is_symlink())
                && fs::canonicalize(&final_dest).is_ok_and(|t| t.starts_with(&source_canon)));
        if inside_source {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "cannot write a browser bundle inside the source index directory '{}'",
                    src.display()
                ),
            ));
        }
    }

    let exists_err = || {
        io::Error::new(
            ErrorKind::AlreadyExists,
            format!(
                "{} already exists; bundle export is create-only — write to a new path or remove the existing file first",
                dest.display()
            ),
        )
    };
    match fs::symlink_metadata(&final_dest) {
        Ok(_) => return Err(exists_err()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let name = file_name.to_string_lossy();
    let pid = std::process::id();
    let (part, file) = loop {
        let n = PART_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent_canon.join(format!(".{name}.{pid}-{n}.part"));
        match fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    };

    let result = (|| {
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        let stats = write(&mut writer)?;
        writer.flush()?;
        let file = writer.into_inner().map_err(io::IntoInnerError::into_error)?;
        file.sync_all()?;
        drop(file);
        match fs::hard_link(&part, &final_dest) {
            Ok(()) => {
                let _ = fs::remove_file(&part);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Err(exists_err()),
            Err(e) if matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::PermissionDenied) => {
                // Fallback for filesystems without hard links: claim exclusively before rename.
                fs::OpenOptions::new().write(true).create_new(true).open(&final_dest).map_err(
                    |err| if err.kind() == ErrorKind::AlreadyExists { exists_err() } else { err },
                )?;
                if let Err(rename_err) = fs::rename(&part, &final_dest) {
                    let _ = fs::remove_file(&final_dest);
                    return Err(rename_err);
                }
            }
            Err(e) => return Err(e),
        }
        // A failed export leaves no file, so that it can be tried again.
        crate::sync_dir(&parent_canon).inspect_err(|_| {
            let _ = fs::remove_file(&final_dest);
        })?;
        Ok(stats)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

impl EngineCore {
    /// Writes a self-contained single-file read-only bundle of all live documents in this index.
    /// Does not mutate the index; works on both read-write and read-only handles.
    #[cfg(not(target_family = "wasm"))]
    pub fn write_bundle(&self, out: &mut impl Write) -> io::Result<BundleStats> {
        let source_dir = (!self.root_dir.as_os_str().is_empty()).then_some(self.root_dir.as_path());
        reject_private(&self.schema, source_dir, self.private_companion)?;
        crate::checked::whole(|| {
            self.refresh_reader_strict()?;
            let snap = self.snap.load();
            if snap.wal_damaged {
                return Err(invalid_data(
                    "cannot build a bundle from a damaged index: published WAL could not be replayed in full",
                ));
            }
            if !self.schema.fields.has_text_ids()
                && snap.l0.is_empty()
                && snap.segments.len() == 1
                && snap.tombstones[0].is_empty()
                && snap.segments[0].meta.word_rules == WORD_RULES
                && snap.segments[0].has_sums()
                && !snap.segments[0].has_docstore_dict()
            {
                let sources = snap.segments[0].verified_bundle_sources()?;
                return write_bundle_sources(
                    &self.schema,
                    None,
                    snap.segments[0].dict().has_cjk()?,
                    sources,
                    snap.meta.doc_count as usize,
                    out,
                );
            }
            let bundle_key = fresh_bundle_key(&self.schema, self.mapper.id_key());
            let docs = collect_live_docs(&snap)?;
            write_single_segment_bundle(&self.schema, bundle_key, docs, default_threads(), out)
        })
    }

    /// Writes a self-contained single-file read-only bundle to a new file at `path`.
    /// Create-only: refuses existing files/symlinks and any destination inside this index's
    /// directory. Stages to a sibling `.part` file, flushes and syncs it, and publishes
    /// exclusively so an existing file is never overwritten or truncated.
    #[cfg(not(target_family = "wasm"))]
    pub fn write_bundle_file(&self, path: &Path) -> io::Result<BundleStats> {
        let source_dir = (!self.root_dir.as_os_str().is_empty()).then_some(self.root_dir.as_path());
        reject_private(&self.schema, source_dir, self.private_companion)?;
        write_new_bundle_file(path, source_dir, |writer| self.write_bundle(writer))
    }
}

impl TalonEngine {
    /// Opens a read-only in-memory engine backed directly by a single-file `.tsb` bundle.
    /// Works identically on native targets and `wasm32` with zero disk I/O and zero re-indexing.
    pub fn from_bundle(bytes: Vec<u8>) -> io::Result<Self> {
        if !crate::HAS_SEGMENTS {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this engine cannot open bundles; talonsearch-bundle.wasm and talonsearch-bundle-en.wasm can",
            ));
        }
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
        if !crate::HAS_CJK && toc.cjk {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this bundle has Chinese, Japanese or Korean text, which this engine cannot search; talonsearch-bundle.wasm can",
            ));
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

        let data = Arc::new(bytes);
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
            wal_damaged: false,
            wal_unpublished: false,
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
            private_companion: Some(false),
            maintenance: Maintenance::new(1),
            half_published: AtomicBool::new(false),
            complete: Mutex::new(None),
            complete_is_unsure: AtomicBool::new(false),
            writes_from: Mutex::new(None),
            private: None,
            private_synced: Arc::new(Mutex::new(None)),
            parent_stamp: Mutex::new(None),
            private_sync_pending: Mutex::new(None),
            verified_manifest: Mutex::new(None),
            pinned_private_pair: Mutex::new(None),
            #[cfg(test)]
            crash_test: Mutex::new(None),
            me: Weak::clone(me),
        });
        Ok(Self { core })
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::{write_segment_dir, HEADER_BYTES};
    use crate::segment::build_segment_from_docs;
    use crate::{DocInput, IndexSchema, TalonEngine};
    use std::fs;
    use std::io::{self, ErrorKind, Seek, SeekFrom, Write};
    use std::sync::{Arc, Barrier};

    #[test]
    fn from_bundle_reuses_input_vec_without_copying() {
        let dir =
            std::env::temp_dir().join(format!("talon_bundle_zero_copy_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let eng = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        eng.upsert_batch_live(vec![
            DocInput {
                id: 1,
                title: "Zero copy lantern".into(),
                body: "Direct Arc<Vec<u8>> backing".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 2,
                title: "Camp kettle".into(),
                body: "No second allocation".into(),
                ..DocInput::default()
            },
        ])
        .unwrap();
        let mut bytes = Vec::new();
        eng.write_bundle(&mut bytes).unwrap();
        drop(eng);
        let _ = fs::remove_dir_all(&dir);

        let toc_len = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        let payload_start = HEADER_BYTES + toc_len;
        let orig_ptr = bytes.as_ptr();

        let loaded = TalonEngine::from_bundle(bytes).unwrap();
        let snap = loaded.core.snap.load();
        assert_eq!(snap.segments[0].postings.backing_as_ptr(), Some(orig_ptr));
        assert_eq!(
            snap.segments[0].postings.raw().as_ptr() as usize,
            orig_ptr as usize + payload_start
        );
        assert_eq!(loaded.search_parsed("lantern", 10).unwrap().hits[0].id, 1);
    }

    #[test]
    fn an_export_that_a_power_loss_could_undo_fails_and_can_be_repeated() {
        let dir = std::env::temp_dir().join(format!("talon_bundle_sync_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let eng = TalonEngine::create_empty(&dir.join("index"), IndexSchema::default()).unwrap();
        eng.upsert_batch_live(vec![DocInput { id: 1, ..DocInput::default() }]).unwrap();
        let out = dir.join("out");
        fs::create_dir(&out).unwrap();
        let file = out.join("site.tsb");
        // All is written, so that only the sync of the folder is left to fail.
        let error = super::write_new_bundle_file(&file, None, |writer| {
            let stats = eng.write_bundle(writer);
            crate::maintenance::tests::fail_sync_after(0);
            stats
        })
        .unwrap_err();
        crate::maintenance::tests::clear_sync_failures();
        assert_eq!(error.to_string(), "injected");
        assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
        eng.write_bundle_file(&file).unwrap();
        assert!(file.exists());
        drop(eng);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn streaming_write_segment_dir_rejects_concurrent_truncation_extension_and_mutation() {
        struct MutateAfterHeader<F: FnOnce()> {
            buf: Vec<u8>,
            writes: usize,
            hook: Option<F>,
        }

        impl<F: FnOnce()> Write for MutateAfterHeader<F> {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.buf.extend_from_slice(data);
                self.writes += 1;
                // Write 1 is the 24-byte header, write 2 is the TOC; trigger right before Pass 2.
                if self.writes == 2 {
                    if let Some(hook) = self.hook.take() {
                        hook();
                    }
                }
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir =
            std::env::temp_dir().join(format!("talon_bundle_stream_mut_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let seg_dir = dir.join("seg");
        let schema = IndexSchema::default();
        let docs = vec![
            DocInput {
                id: 1,
                title: "Enamel kettle".into(),
                body: "Streaming bundle verification".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 2,
                title: "Camp lantern".into(),
                body: "Detects mid-stream changes".into(),
                ..DocInput::default()
            },
        ];
        build_segment_from_docs(&docs, &seg_dir, &schema, 1).unwrap();

        // Clean streaming write produces a valid bundle that opens and searches cleanly, and
        // leaves source files intact when `unlink_consumed` is false.
        let mut clean = Vec::new();
        let stats =
            write_segment_dir(&schema, None, &seg_dir, docs.len(), false, &mut clean).unwrap();
        assert_eq!(stats.documents, 2);
        assert_eq!(stats.bytes as usize, clean.len());
        assert!(seg_dir.join("postings.bin").exists());
        let opened = TalonEngine::from_bundle(clean).unwrap();
        assert_eq!(opened.search_parsed("kettle", 10).unwrap().hits[0].id, 1);

        let postings_path = seg_dir.join("postings.bin");
        let orig_postings = fs::read(&postings_path).unwrap();
        assert_ne!(orig_postings.len(), 0);

        // 1. In-place byte flip between Pass 1 and Pass 2 -> CRC-32 mismatch.
        let p = postings_path.clone();
        let orig = orig_postings.clone();
        let mut w = MutateAfterHeader {
            buf: Vec::new(),
            writes: 0,
            hook: Some(move || {
                let mut f = fs::OpenOptions::new().read(true).write(true).open(&p).unwrap();
                f.seek(SeekFrom::Start(0)).unwrap();
                f.write_all(&[orig[0] ^ 0x01]).unwrap();
            }),
        };
        let err =
            write_segment_dir(&schema, None, &seg_dir, docs.len(), false, &mut w).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
        fs::write(&postings_path, &orig_postings).unwrap();

        // 2. In-place truncation between Pass 1 and Pass 2 -> byte-count mismatch.
        let p = postings_path.clone();
        let new_len = orig_postings.len() as u64 - 1;
        let mut w = MutateAfterHeader {
            buf: Vec::new(),
            writes: 0,
            hook: Some(move || {
                let f = fs::OpenOptions::new().write(true).open(&p).unwrap();
                f.set_len(new_len).unwrap();
            }),
        };
        let err =
            write_segment_dir(&schema, None, &seg_dir, docs.len(), false, &mut w).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
        fs::write(&postings_path, &orig_postings).unwrap();

        // 3. In-place extension between Pass 1 and Pass 2 -> byte-count mismatch.
        let p = postings_path.clone();
        let mut w = MutateAfterHeader {
            buf: Vec::new(),
            writes: 0,
            hook: Some(move || {
                let mut f = fs::OpenOptions::new().append(true).open(&p).unwrap();
                f.write_all(&[0xaa]).unwrap();
            }),
        };
        let err =
            write_segment_dir(&schema, None, &seg_dir, docs.len(), false, &mut w).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");

        // 4. Fast-path mmap mutation between Pass 1 and Pass 2 -> damaged error.
        let fast_dir = dir.join("fast_idx");
        let fast_eng = TalonEngine::create_empty(&fast_dir, IndexSchema::default()).unwrap();
        fast_eng.upsert_batch_live(docs).unwrap();
        fast_eng.compact(1).unwrap();
        let fast_postings = fs::read_dir(&fast_dir)
            .unwrap()
            .map(|e| e.unwrap().path().join("postings.bin"))
            .find(|p| p.is_file())
            .unwrap();
        let fast_orig = fs::read(&fast_postings).unwrap();
        let mut w = MutateAfterHeader {
            buf: Vec::new(),
            writes: 0,
            hook: Some(move || {
                let mut f =
                    fs::OpenOptions::new().read(true).write(true).open(&fast_postings).unwrap();
                f.seek(SeekFrom::Start(0)).unwrap();
                f.write_all(&[fast_orig[0] ^ 0x01]).unwrap();
            }),
        };
        let err = fast_eng.write_bundle(&mut w).unwrap_err();
        assert!(crate::is_damaged(&err), "expected damaged error, got: {err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_private_temp_segment_unlinks_files_progressively() {
        struct UnlinkObserver {
            buf: Vec<u8>,
            first_file: std::path::PathBuf,
            saw_first_present_during_write: bool,
            saw_first_unlinked_during_write: bool,
        }

        impl Write for UnlinkObserver {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.buf.extend_from_slice(data);
                if self.first_file.exists() {
                    self.saw_first_present_during_write = true;
                } else {
                    self.saw_first_unlinked_during_write = true;
                }
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = std::env::temp_dir()
            .join(format!("talon_bundle_progressive_unlink_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let seg_dir = dir.join("seg");
        let schema = IndexSchema::default();
        let docs = vec![
            DocInput {
                id: 1,
                title: "Progressive cleanup kettle".into(),
                body: "Unlink private temp files as soon as each file is streamed".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 2,
                title: "Camp stove".into(),
                body: "Reclaim disk space before output finishes".into(),
                ..DocInput::default()
            },
        ];
        build_segment_from_docs(&docs, &seg_dir, &schema, 1).unwrap();
        assert!(seg_dir.join("postings.bin").exists());
        assert!(seg_dir.join("sums.bin").exists());

        let mut observer = UnlinkObserver {
            buf: Vec::new(),
            first_file: seg_dir.join("postings.bin"),
            saw_first_present_during_write: false,
            saw_first_unlinked_during_write: false,
        };
        let stats =
            write_segment_dir(&schema, None, &seg_dir, docs.len(), true, &mut observer).unwrap();
        assert_eq!(stats.documents, 2);
        assert_eq!(stats.bytes as usize, observer.buf.len());
        assert!(
            observer.saw_first_present_during_write,
            "expected postings.bin to exist while header/early payload was written"
        );
        assert!(
            observer.saw_first_unlinked_during_write,
            "expected postings.bin to be unlinked before later segment files finished streaming"
        );
        assert_eq!(
            fs::read_dir(&seg_dir).unwrap().count(),
            0,
            "every private temp segment file (including sums.bin) should be unlinked once streamed"
        );

        let opened = TalonEngine::from_bundle(observer.buf).unwrap();
        assert_eq!(opened.search_parsed("kettle", 10).unwrap().hits[0].id, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_bundle_file_writers_never_clobber_each_other() {
        let dir = std::env::temp_dir().join(format!("talon_bundle_race_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let eng =
            Arc::new(TalonEngine::create_empty(&dir.join("idx"), IndexSchema::default()).unwrap());
        eng.upsert_live(DocInput {
            id: 1,
            title: "Concurrent race test".into(),
            ..DocInput::default()
        })
        .unwrap();

        let target = dir.join("race.tsb");
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let eng = Arc::clone(&eng);
            let target = target.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                eng.write_bundle_file(&target)
            }));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let ok_count = results.iter().filter(|r| r.is_ok()).count();
        let exists_count = results
            .iter()
            .filter(|r| r.as_ref().is_err_and(|e| e.kind() == ErrorKind::AlreadyExists))
            .count();
        assert_eq!(ok_count, 1, "expected exactly one winner: {results:?}");
        assert_eq!(exists_count, 1, "expected one AlreadyExists loser: {results:?}");

        let loaded = TalonEngine::from_bundle(fs::read(&target).unwrap()).unwrap();
        assert_eq!(loaded.sizes().documents, 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
