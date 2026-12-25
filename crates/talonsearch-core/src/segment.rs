use crate::analyzer::Analyzer;
use crate::block_zstd::{Buffer, PackDict, Packer, UnpackDict, KEPT_ROOM};
use crate::codec::{
    encode_posting_list_flat, pack_bm25f_tf, read_varint, write_varint, zstd_decompress_into,
    EncodeScratch,
};
use crate::dict::{build_dicts, FrontCodedStrings, InfixDict, TermDict, TermMeta};
use crate::doc::{deserialize_null_default, DocInput, FilterSpec};
use crate::memtable::{canonical_key, CanonicalKey};
use crate::schema::IndexSchema;
#[cfg(unix)]
use memmap2::Advice;
use memmap2::Mmap;
use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::{Deserialize, Serialize};
use std::borrow::{Borrow, Cow};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::fs::{self, File};
use std::hash::{BuildHasher, Hash};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};

pub const DOC_STORE_BLOCK_SIZE: usize = 8;

const fn default_segment_docstore_block_size() -> u16 {
    DOC_STORE_BLOCK_SIZE as u16
}
/// Maximum live docs packed into one compacted segment wave (~256 MiB raw / ~400K docs).
/// Keeps compaction peak RAM strictly bounded at O(1 wave) even on 10M+ document indexes,
/// while compacting <= 400K-doc indexes into a single optimal segment.
pub const COMPACT_WAVE_MAX_DOCS: usize = 400_000;
const WAVE_TARGET_BYTES: usize = 256 * 1024 * 1024;
const TOMBSTONE_DELTA_LIMIT: usize = 256;

/// Copy-on-write per-segment tombstone set: an immutable base `RoaringBitmap` plus a small
/// sorted unique delta overlay (`<= 256` internal doc IDs). Turns sustained single-row live
/// overwrites/deletes from O(T²) full-bitmap clones into O(1) amortized writes with zero overhead
/// on clean segments (`delta.is_empty()`).
#[derive(Debug, Clone)]
pub struct SegmentTombstones {
    base: Arc<RoaringBitmap>,
    delta: Arc<Vec<u32>>,
    dirty: bool,
}

impl Default for SegmentTombstones {
    fn default() -> Self {
        Self::empty()
    }
}

impl SegmentTombstones {
    pub fn empty() -> Self {
        Self { base: Arc::new(RoaringBitmap::new()), delta: Arc::new(Vec::new()), dirty: false }
    }

    pub fn from_bitmap(bm: RoaringBitmap) -> Self {
        Self { base: Arc::new(bm), delta: Arc::new(Vec::new()), dirty: false }
    }

    /// Zero-copy constructor from an existing shared `Arc<RoaringBitmap>` (e.g. cached pure
    /// `exclude_statuses` / `exclude_categories` bitmaps on clean segments).
    pub fn from_arc(base: Arc<RoaringBitmap>) -> Self {
        Self { base, delta: Arc::new(Vec::new()), dirty: false }
    }

    /// Returns `true` if tombstones were added in memory since the last on-disk snapshot.
    #[inline]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// The same set, marked as saved on disk.
    #[must_use]
    pub fn persisted(&self) -> Self {
        Self { dirty: false, ..self.clone() }
    }

    /// Returns a new tombstone set combining `self` with a shared excluded-doc bitmap.
    /// Zero-copy (`Arc::clone` only) when `self` is empty.
    #[must_use]
    pub fn with_union_arc(&self, extra: &Arc<RoaringBitmap>) -> Self {
        if extra.is_empty() {
            return self.clone();
        }
        if self.is_empty() {
            return Self::from_arc(Arc::clone(extra));
        }
        self.with_union_bitmap(extra.as_ref())
    }

    /// Returns a new tombstone set combining `self` with an additional excluded-doc bitmap
    /// (used for lazy `-term` / `NOT term` exclusions without losing contiguous ACL ranges).
    #[must_use]
    pub fn with_union_bitmap(&self, extra: &RoaringBitmap) -> Self {
        if extra.is_empty() {
            return self.clone();
        }
        if self.is_empty() {
            return Self::from_bitmap(extra.clone());
        }
        let mut combined = (*self.base).clone();
        if !self.delta.is_empty() {
            combined.extend(self.delta.iter().copied());
        }
        combined |= extra;
        Self { base: Arc::new(combined), delta: Arc::new(Vec::new()), dirty: self.dirty }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.base.is_empty() && self.delta.is_empty()
    }

    #[inline]
    pub fn len(&self) -> u64 {
        self.base.len() + self.delta.len() as u64
    }

    #[inline]
    pub fn contains(&self, doc: u32) -> bool {
        (!self.base.is_empty() && self.base.contains(doc))
            || (!self.delta.is_empty() && self.delta.binary_search(&doc).is_ok())
    }

    /// Returns a new tombstone snapshot with `added` internal doc IDs inserted, or `None` if all
    /// were already present. Appends into the small delta slice until `TOMBSTONE_DELTA_LIMIT`,
    /// amortizing `RoaringBitmap` merges across 256+ writes.
    pub fn with_added(&self, added: &[u32]) -> Option<Self> {
        let mut fresh: Vec<u32> = Vec::new();
        for &d in added {
            if !self.contains(d) {
                fresh.push(d);
            }
        }
        if fresh.is_empty() {
            return None;
        }
        fresh.sort_unstable();
        fresh.dedup();
        if self.delta.len() + fresh.len() <= TOMBSTONE_DELTA_LIMIT {
            let mut next_delta = Vec::with_capacity(self.delta.len() + fresh.len());
            next_delta.extend_from_slice(&self.delta);
            next_delta.extend_from_slice(&fresh);
            next_delta.sort_unstable();
            next_delta.dedup();
            Some(Self { base: Arc::clone(&self.base), delta: Arc::new(next_delta), dirty: true })
        } else {
            let mut merged = (*self.base).clone();
            merged.extend(self.delta.iter().copied());
            merged.extend(fresh);
            Some(Self { base: Arc::new(merged), delta: Arc::new(Vec::new()), dirty: true })
        }
    }

    /// Materializes a single `RoaringBitmap` for durable persistence (zero-copy when `delta` is empty).
    pub fn to_roaring(&self) -> Cow<'_, RoaringBitmap> {
        if self.delta.is_empty() {
            Cow::Borrowed(&self.base)
        } else {
            let mut bm = (*self.base).clone();
            bm.extend(self.delta.iter().copied());
            Cow::Owned(bm)
        }
    }

    /// Visits all tombstoned internal doc IDs in strictly ascending order; stops if `f` returns `false`.
    pub fn for_each_sorted(&self, mut f: impl FnMut(u32) -> bool) {
        if self.delta.is_empty() {
            for d in self.base.iter() {
                if !f(d) {
                    break;
                }
            }
            return;
        }
        if self.base.is_empty() {
            for &d in self.delta.iter() {
                if !f(d) {
                    break;
                }
            }
            return;
        }
        let mut bi = self.base.iter().peekable();
        let mut di = self.delta.iter().copied().peekable();
        loop {
            match (bi.peek().copied(), di.peek().copied()) {
                (Some(b), Some(d)) => {
                    let next = match b.cmp(&d) {
                        std::cmp::Ordering::Less => {
                            bi.next();
                            b
                        }
                        std::cmp::Ordering::Greater => {
                            di.next();
                            d
                        }
                        std::cmp::Ordering::Equal => {
                            bi.next();
                            di.next();
                            b
                        }
                    };
                    if !f(next) {
                        break;
                    }
                }
                (Some(b), None) => {
                    bi.next();
                    if !f(b) {
                        break;
                    }
                }
                (None, Some(d)) => {
                    di.next();
                    if !f(d) {
                        break;
                    }
                }
                (None, None) => break,
            }
        }
    }
}
const DOCID_MAGIC: u32 = 0x544C_4432; // "TLD2"
const DOCID_FILE_HDR: usize = 32;
const DOCID_MODE_CONSECUTIVE: u8 = 0;
const DOCID_MODE_U32_OFFSET: u8 = 1;
const DOCID_MODE_RAW_U64: u8 = 2;
const DOCSTORE_IDX_V2_MAGIC: u32 = 0x5444_5832; // "TDX2"
const DOCSTORE_IDX_V2_U64_MAGIC: u32 = 0x5444_5833; // "TDX3"
const FILTER_CACHE_CAP: usize = 256;
const FILTER_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;

static NEXT_SEGMENT_ID: AtomicU64 = AtomicU64::new(1);

/// Cached filter resolution: empty, contiguous `[lo, hi]` docID span (8 B), positive Roaring
/// bitmap, or pure exclusion bitmap (folded zero-copy into tombstones without materializing `0..N`).
#[derive(Debug, Clone)]
pub enum CachedFilter {
    Empty,
    Range(u32, u32),
    Bitmap(Arc<RoaringBitmap>),
    Exclude(Arc<RoaringBitmap>),
}

#[cfg(target_env = "gnu")]
#[expect(unsafe_code, reason = "glibc malloc_trim returns temporary build arenas to the OS")]
fn trim_allocator() {
    extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    unsafe {
        malloc_trim(0);
    }
}

#[cfg(not(target_env = "gnu"))]
fn trim_allocator() {}

struct DocBlockCache {
    seg_id: u64,
    block_idx: usize,
    raw: Buffer,
}

thread_local! {
    static DOC_DECODE_CACHE: RefCell<DocBlockCache> = RefCell::new(DocBlockCache {
        seg_id: 0,
        block_idx: usize::MAX,
        raw: Buffer::with_capacity(32 * 1024),
    });
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentMeta {
    pub doc_count: u32,
    pub avgdl_title: f32,
    pub avgdl_code: f32,
    pub avgdl_body: f32,
    pub unique_stems: u32,
    pub unique_surfaces: u32,
    #[serde(default = "default_segment_docstore_block_size")]
    pub docstore_block_size: u16,
    /// Size of the documents before compression. 0 in segments written before it was recorded.
    #[serde(default)]
    pub raw_bytes: u64,
}

impl SegmentMeta {
    /// Whether the segment is at least half of what a merge puts in one segment, so that merging
    /// it again gains little.
    pub(crate) const fn is_large(&self) -> bool {
        self.doc_count as usize >= COMPACT_WAVE_MAX_DOCS / 2
            || self.raw_bytes >= WAVE_TARGET_BYTES as u64 / 2
    }

    /// Average length of the title, code and body.
    pub(crate) const fn avgdl(&self) -> [f32; 3] {
        [self.avgdl_title, self.avgdl_code, self.avgdl_body]
    }
}

#[derive(Clone, Copy)]
struct ChunkPosting {
    local_doc: u32,
    pos_start: u32,
    pos_len: u16,
    tf_title: u16,
    tf_code: u16,
}

impl ChunkPosting {
    #[inline]
    fn tf_body(self) -> u16 {
        self.pos_len - self.tf_title - self.tf_code
    }
}

/// The postings of one term in one chunk, packed because a build holds all of a wave's at once. Each
/// is a varint of `doc delta << 2 | in title or code << 1 | single position`, the title and code
/// counts if it has any, the number of positions if not one, and the position deltas.
#[derive(Default)]
struct PackedPostings {
    bytes: Vec<u8>,
    last_doc: u32,
}

impl PackedPostings {
    /// Adds a document, later than the ones before it. `entries` hold a position in their low half,
    /// in ascending order.
    fn push(&mut self, local_doc: u32, entries: &[u64]) {
        let entries = &entries[..entries.len().min(usize::from(u16::MAX))];
        let (mut tf_title, mut tf_code) = (0u32, 0u32);
        for &e in entries {
            match e & 3 {
                0 => tf_title += 1,
                1 => tf_code += 1,
                _ => {}
            }
        }
        let in_title_code = tf_title | tf_code != 0;
        let single = entries.len() == 1;
        write_varint(
            (local_doc - self.last_doc) << 2 | u32::from(in_title_code) << 1 | u32::from(single),
            &mut self.bytes,
        );
        self.last_doc = local_doc;
        if in_title_code {
            write_varint(tf_title, &mut self.bytes);
            write_varint(tf_code, &mut self.bytes);
        }
        if !single {
            write_varint(entries.len() as u32, &mut self.bytes);
        }
        let mut prev = 0u32;
        for &e in entries {
            write_varint(e as u32 - prev, &mut self.bytes);
            prev = e as u32;
        }
    }

    /// Calls `each` for every posting, in order, after appending its positions to `positions`.
    fn unpack(&self, positions: &mut Vec<u32>, mut each: impl FnMut(ChunkPosting)) {
        let mut cur = 0usize;
        let mut local_doc = 0u32;
        while cur < self.bytes.len() {
            let head = read_varint(&self.bytes, &mut cur);
            local_doc += head >> 2;
            let (mut tf_title, mut tf_code) = (0u16, 0u16);
            if head & 2 != 0 {
                tf_title = read_varint(&self.bytes, &mut cur) as u16;
                tf_code = read_varint(&self.bytes, &mut cur) as u16;
            }
            let pos_len = if head & 1 != 0 { 1 } else { read_varint(&self.bytes, &mut cur) as u16 };
            let pos_start = positions.len() as u32;
            let mut pos = 0u32;
            for _ in 0..pos_len {
                pos += read_varint(&self.bytes, &mut cur);
                positions.push(pos);
            }
            each(ChunkPosting { local_doc, pos_start, pos_len, tf_title, tf_code });
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocInputBorrowed<'a> {
    id: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    tenant_id: u32,
    #[serde(default, borrow, deserialize_with = "deserialize_null_default")]
    category: Cow<'a, str>,
    #[serde(default, borrow, deserialize_with = "deserialize_null_default")]
    status: Cow<'a, str>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    year: u32,
    #[serde(default, borrow, deserialize_with = "deserialize_null_default")]
    code: Cow<'a, str>,
    #[serde(default, borrow, deserialize_with = "deserialize_null_default")]
    title: Cow<'a, str>,
    #[serde(default, borrow, deserialize_with = "deserialize_null_default")]
    body: Cow<'a, str>,
    #[serde(skip)]
    key: Cow<'a, str>,
    #[serde(skip)]
    extra: Cow<'a, str>,
}

impl<'a> DocInputBorrowed<'a> {
    fn from_doc(d: &'a DocInput) -> Self {
        Self {
            id: d.id,
            tenant_id: d.tenant_id,
            category: Cow::Borrowed(&d.category),
            status: Cow::Borrowed(&d.status),
            year: d.year,
            code: Cow::Borrowed(&d.code),
            title: Cow::Borrowed(&d.title),
            body: Cow::Borrowed(&d.body),
            key: Cow::Borrowed(&d.key),
            extra: Cow::Borrowed(&d.extra),
        }
    }

    fn from_owned(d: DocInput) -> Self {
        Self {
            id: d.id,
            tenant_id: d.tenant_id,
            category: Cow::Owned(d.category),
            status: Cow::Owned(d.status),
            year: d.year,
            code: Cow::Owned(d.code),
            title: Cow::Owned(d.title),
            body: Cow::Owned(d.body),
            key: Cow::Owned(d.key),
            extra: Cow::Owned(d.extra),
        }
    }

    fn into_owned(self) -> DocInput {
        DocInput {
            id: self.id,
            tenant_id: self.tenant_id,
            category: self.category.into_owned(),
            status: self.status.into_owned(),
            year: self.year,
            code: self.code.into_owned(),
            title: self.title.into_owned(),
            body: self.body.into_owned(),
            key: self.key.into_owned(),
            extra: self.extra.into_owned(),
        }
    }
}

/// Contiguous byte-arena open-addressed string map (`O(1)` lookup, zero per-string `String`
/// heap allocations or drops; eliminates ~1M+ `malloc`/`free` calls during segment builds).
struct ArenaStrMap<V> {
    bytes: Vec<u8>,
    entries: Vec<(u32, u32, V)>,
    /// Power-of-two linear-probing table storing `entry_idx + 1` (`0` = empty).
    table: Vec<u32>,
}

impl<V> ArenaStrMap<V> {
    fn with_capacity(cap_entries: usize) -> Self {
        let slots = (cap_entries.max(64) * 2).next_power_of_two();
        Self {
            bytes: Vec::with_capacity(cap_entries * 10),
            entries: Vec::with_capacity(cap_entries),
            table: vec![0u32; slots],
        }
    }

    #[inline]
    fn hash_str(s: &[u8]) -> usize {
        FxBuildHasher.hash_one(s) as usize
    }

    #[inline]
    fn get_idx(&self, s: &str) -> Option<usize> {
        let sb = s.as_bytes();
        let mask = self.table.len() - 1;
        let mut slot = Self::hash_str(sb) & mask;
        loop {
            let v = self.table[slot];
            if v == 0 {
                return None;
            }
            let idx = (v - 1) as usize;
            let (st, en, _) = self.entries[idx];
            if &self.bytes[st as usize..en as usize] == sb {
                return Some(idx);
            }
            slot = (slot + 1) & mask;
        }
    }

    #[inline]
    fn get_mut(&mut self, s: &str) -> Option<&mut V> {
        let idx = self.get_idx(s)?;
        Some(&mut self.entries[idx].2)
    }

    fn grow(&mut self) {
        let new_len = self.table.len() * 2;
        let mask = new_len - 1;
        let mut new_table = vec![0u32; new_len];
        for (idx, &(st, en, _)) in self.entries.iter().enumerate() {
            let mut slot = Self::hash_str(&self.bytes[st as usize..en as usize]) & mask;
            while new_table[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            new_table[slot] = (idx as u32) + 1;
        }
        self.table = new_table;
    }

    #[inline]
    fn insert(&mut self, s: &str, val: V) -> usize {
        if (self.entries.len() + 1) * 2 >= self.table.len() {
            self.grow();
        }
        let sb = s.as_bytes();
        let mask = self.table.len() - 1;
        let mut slot = Self::hash_str(sb) & mask;
        while self.table[slot] != 0 {
            slot = (slot + 1) & mask;
        }
        let idx = self.entries.len();
        let st = self.bytes.len() as u32;
        self.bytes.extend_from_slice(sb);
        let en = self.bytes.len() as u32;
        self.entries.push((st, en, val));
        self.table[slot] = (idx as u32) + 1;
        idx
    }

    fn into_flat(self) -> (Vec<u8>, Vec<(u32, u32, V)>) {
        (self.bytes, self.entries)
    }
}

struct ChunkOutput {
    doc_ids: Vec<u64>,
    dl_title: Vec<u16>,
    dl_code: Vec<u16>,
    dl_body: Vec<u16>,
    docstore_bytes: Vec<u8>,
    docstore_blocks: Vec<(u64, u32)>,
    tail_docs: Vec<DocInput>,
    term_bytes: Vec<u8>,
    term_spans: Vec<(u32, u32, ())>,
    postings: Vec<PackedPostings>,
    surf_bytes: Vec<u8>,
    surf_entries: Vec<(u32, u32, (u32, bool))>,
    tenants: FxHashMap<u32, Vec<u32>>,
    statuses: FxHashMap<String, Vec<u32>>,
    categories: FxHashMap<String, Vec<u32>>,
    years: FxHashMap<u32, Vec<u32>>,
}

impl ChunkOutput {
    #[inline]
    fn term_str(&self, lid: usize) -> &str {
        let (st, en, ()) = self.term_spans[lid];
        std::str::from_utf8(&self.term_bytes[st as usize..en as usize]).unwrap_or("")
    }
}

struct ShardEncoded {
    metas: Vec<(String, TermMeta, [u8; 3])>,
    postings: Vec<u8>,
    positions: Vec<u8>,
    title_metas: Vec<(String, TermMeta)>,
    title_postings: Vec<u8>,
    title_positions: Vec<u8>,
}

type EncodedTermsResult = (Vec<(String, TermMeta, [u8; 3])>, Vec<(String, TermMeta)>);

/// Flat O(1) `docids.bin` writer: stores zero payload bytes when consecutive, `[u32]` offsets
/// relative to `min_ext_id` when span fits in `u32`, or raw `[u64]` otherwise.
struct DocIdWriter {
    ids: Vec<u64>,
    min_ext_id: u64,
    max_ext_id: u64,
    prev_ext_id: Option<u64>,
    monotonic: bool,
    consecutive: bool,
}

impl DocIdWriter {
    fn new() -> Self {
        Self {
            ids: Vec::new(),
            min_ext_id: u64::MAX,
            max_ext_id: 0,
            prev_ext_id: None,
            monotonic: true,
            consecutive: true,
        }
    }

    fn push_slice(&mut self, ids: &[u64]) {
        self.ids.reserve(ids.len());
        for &id in ids {
            self.min_ext_id = self.min_ext_id.min(id);
            self.max_ext_id = self.max_ext_id.max(id);
            if let Some(prev) = self.prev_ext_id {
                if id <= prev {
                    self.monotonic = false;
                }
                if id != prev.wrapping_add(1) {
                    self.consecutive = false;
                }
            }
            self.prev_ext_id = Some(id);
            self.ids.push(id);
        }
    }

    fn write_to_file(self, path: &Path) -> io::Result<()> {
        let doc_count = self.ids.len() as u32;
        let (min_id, max_id) =
            if doc_count == 0 { (0, 0) } else { (self.min_ext_id, self.max_ext_id) };
        let mode = if doc_count == 0 || self.consecutive {
            DOCID_MODE_CONSECUTIVE
        } else if u32::try_from(max_id - min_id).is_ok() {
            DOCID_MODE_U32_OFFSET
        } else {
            DOCID_MODE_RAW_U64
        };
        let has_perm = !self.monotonic && doc_count > 0;
        let mut w = BufWriter::with_capacity(256 * 1024, File::create(path)?);
        w.write_all(&DOCID_MAGIC.to_le_bytes())?;
        w.write_all(&doc_count.to_le_bytes())?;
        w.write_all(&[mode, u8::from(self.monotonic), u8::from(has_perm), 0])?;
        w.write_all(&min_id.to_le_bytes())?;
        w.write_all(&max_id.to_le_bytes())?;
        w.write_all(&0u32.to_le_bytes())?;
        match mode {
            DOCID_MODE_CONSECUTIVE => {}
            DOCID_MODE_U32_OFFSET => {
                for &id in &self.ids {
                    w.write_all(&((id - min_id) as u32).to_le_bytes())?;
                }
            }
            _ => {
                for &id in &self.ids {
                    w.write_all(&id.to_le_bytes())?;
                }
            }
        }
        if has_perm {
            let mut perm: Vec<u32> = (0..doc_count).collect();
            perm.par_sort_unstable_by_key(|&internal| self.ids[internal as usize]);
            for internal in perm {
                w.write_all(&internal.to_le_bytes())?;
            }
        }
        w.flush()
    }
}

pub(crate) const SEGMENT_FILES: &[&str] = &[
    "postings.bin",
    "positions.bin",
    "title_postings.bin",
    "title_positions.bin",
    "docstore.bin",
    "docstore.idx",
    "docstore.dict",
    "docids.bin",
    "roaring.bin",
    "dict.zst",
    "infix.zst",
    "meta.json",
];

/// Creates a new directory for a segment and returns its name. Skips names that are taken.
pub(crate) fn reserve_segment(root_dir: &Path, next_seg_id: &AtomicU64) -> io::Result<String> {
    loop {
        let name = format!("seg_{}", next_seg_id.fetch_add(1, Ordering::Relaxed));
        match fs::create_dir(root_dir.join(&name)) {
            Ok(()) => return Ok(name),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// Whether a directory can be an unfinished or unused segment: every file in it has a segment
/// file's name, and the last one written is there only with the first.
pub(crate) fn looks_like_segment_dir(dir: &Path) -> bool {
    let Ok(files) = fs::read_dir(dir) else {
        return false;
    };
    let mut names = files.map(|f| f.map(|f| f.file_name().to_string_lossy().into_owned()));
    names.all(|n| n.is_ok_and(|n| SEGMENT_FILES.contains(&n.as_str())))
        && (!dir.join("meta.json").exists() || dir.join("postings.bin").exists())
}

/// Deletes a segment, but nothing else that may be in its directory.
pub(crate) fn remove_segment_dir(dir: &Path) {
    // Backwards, so that what is left after a crash still looks like a segment.
    for name in SEGMENT_FILES.iter().rev() {
        let _ = fs::remove_file(dir.join(name));
    }
    let _ = fs::remove_dir(dir);
}

fn sync_one_file(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let f =
        fs::OpenOptions::new().read(true).write(true).open(path).or_else(|_| File::open(path))?;
    f.sync_data()
}

/// Persists all emitted segment files and the segment directory entry before manifest publication.
fn sync_segment_dir(index_dir: &Path, pool: Option<&rayon::ThreadPool>) -> io::Result<()> {
    if let Some(p) = pool {
        p.install(|| {
            SEGMENT_FILES.par_iter().try_for_each(|name| sync_one_file(&index_dir.join(name)))
        })?;
    } else {
        for name in SEGMENT_FILES {
            sync_one_file(&index_dir.join(name))?;
        }
    }
    crate::sync_dir(index_dir)
}

/// Build an empty immutable segment (0 documents) so an index can start empty and accept live writes / CDC.
pub fn build_empty_segment(index_dir: &Path, schema: &IndexSchema) -> io::Result<SegmentMeta> {
    fs::create_dir_all(index_dir)?;
    File::create(index_dir.join("postings.bin"))?;
    File::create(index_dir.join("positions.bin"))?;
    File::create(index_dir.join("title_postings.bin"))?;
    File::create(index_dir.join("title_positions.bin"))?;
    File::create(index_dir.join("docstore.bin"))?;
    DocIdWriter::new().write_to_file(&index_dir.join("docids.bin"))?;
    write_docstore_index(&index_dir.join("docstore.idx"), &[])?;
    write_roaring_binary(
        &index_dir.join("roaring.bin"),
        &mut FxHashMap::default(),
        &mut FxHashMap::default(),
        &mut FxHashMap::default(),
        &mut FxHashMap::default(),
    )?;
    let (term_dict, infix_dict) = build_dicts(&[], &[], &[]);
    fs::write(index_dir.join("dict.zst"), term_dict.serialize_zstd()?)?;
    fs::write(index_dir.join("infix.zst"), infix_dict.serialize_zstd()?)?;
    let meta = SegmentMeta {
        doc_count: 0,
        avgdl_title: 6.0,
        avgdl_code: 3.0,
        avgdl_body: 40.0,
        unique_stems: 0,
        unique_surfaces: 0,
        docstore_block_size: schema.normalized_docstore_block_size() as u16,
        raw_bytes: 0,
    };
    fs::write(
        index_dir.join("meta.json"),
        serde_json::to_vec_pretty(&meta).map_err(io::Error::other)?,
    )?;
    sync_segment_dir(index_dir, None)?;
    Ok(meta)
}

/// Bounded-RAM parallel builder from a JSONL file into one or more tiered immutable segments.
/// Files `<= 256 MiB` emit a single optimal segment; larger files split cleanly into aligned
/// sorted segments without temporary spill files.
pub fn build_segments_from_jsonl(
    jsonl_path: &Path,
    root_dir: &Path,
    first_seg_id: u64,
    schema: &IndexSchema,
    num_threads: usize,
) -> io::Result<Vec<(String, SegmentMeta)>> {
    fs::create_dir_all(root_dir)?;
    let file = File::open(jsonl_path)?;
    if file.metadata()?.len() == 0 {
        let name = format!("seg_{first_seg_id}");
        let meta = build_empty_segment(&root_dir.join(&name), schema)?;
        return Ok(vec![(name, meta)]);
    }
    #[expect(unsafe_code, reason = "read-only mmap of immutable input JSONL file during build")]
    let mmap = unsafe { Mmap::map(&file)? };
    let data: &[u8] = &mmap;
    let ranges = if data.len() <= WAVE_TARGET_BYTES {
        vec![(0, data.len())]
    } else {
        split_aligned_byte_ranges(data, WAVE_TARGET_BYTES, 1)
    };
    if ranges.len() == 1 {
        let seg_name = format!("seg_{first_seg_id}");
        let meta = build_segment_from_jsonl_range(
            &mmap,
            ranges[0],
            &root_dir.join(&seg_name),
            schema,
            num_threads,
            None,
            None,
        )?;
        trim_allocator();
        drop(mmap);
        return Ok(vec![(seg_name, meta)]);
    }

    // Multi-wave build: reuse ONE Rayon thread pool and ONE trained Zstd docstore dictionary
    // across all waves to eliminate 25x pool creation, 25x dictionary training, and cross-segment
    // UnpackDict L2 cache thrash on 10M+ queries.
    let threads = (WAVE_TARGET_BYTES / (256 * 1024)).clamp(1, num_threads.max(1));
    let pool =
        rayon::ThreadPoolBuilder::new().num_threads(threads).build().map_err(io::Error::other)?;
    let block_size = schema.normalized_docstore_block_size();
    let shared_dict = train_docstore_dict_from_jsonl(&data[ranges[0].0..ranges[0].1], block_size);
    let shared_cdict = (!shared_dict.is_empty()).then(|| PackDict::new(&shared_dict));
    let shared_dict_ref = Some((shared_dict.as_slice(), shared_cdict.as_ref()));

    let mut out = Vec::with_capacity(ranges.len());
    for (idx, &range) in ranges.iter().enumerate() {
        let seg_name = format!("seg_{}", first_seg_id + idx as u64);
        let meta = build_segment_from_jsonl_range(
            &mmap,
            range,
            &root_dir.join(&seg_name),
            schema,
            num_threads,
            Some((&pool, threads)),
            shared_dict_ref,
        )?;
        out.push((seg_name, meta));
        trim_allocator();
    }
    drop(mmap);
    Ok(out)
}

/// Lets the system take back the pages of a source file that a build has read. Without this they
/// count as this process's memory until the build ends.
#[cfg(target_os = "linux")]
#[expect(unsafe_code, reason = "a read-only file mapping reads the same bytes again if touched")]
fn release_source(source: &Mmap, (start, end): (usize, usize)) {
    // SAFETY: the mapping is never written, so there are no changes to lose.
    let _ = unsafe {
        source.unchecked_advise_range(memmap2::UncheckedAdvice::DontNeed, start, end - start)
    };
}

#[cfg(not(target_os = "linux"))]
fn release_source(_: &Mmap, _: (usize, usize)) {}

fn build_segment_from_jsonl_range(
    source: &Mmap,
    range: (usize, usize),
    index_dir: &Path,
    schema: &IndexSchema,
    num_threads: usize,
    shared_pool: Option<(&rayon::ThreadPool, usize)>,
    shared_dict: Option<(&[u8], Option<&PackDict>)>,
) -> io::Result<SegmentMeta> {
    let data = &source[range.0..range.1];
    fs::create_dir_all(index_dir)?;
    let owned_pool = if shared_pool.is_none() {
        let t = (data.len() / (256 * 1024)).clamp(1, num_threads.max(1));
        Some((rayon::ThreadPoolBuilder::new().num_threads(t).build().map_err(io::Error::other)?, t))
    } else {
        None
    };
    let (pool, threads) = if let Some((p, t)) = shared_pool {
        (p, t)
    } else {
        let (p, t) = owned_pool.as_ref().unwrap();
        (p, *t)
    };

    // Overlap Zstd dictionary training with Pass-1 sort-key extraction in parallel when not shared.
    let block_size = schema.normalized_docstore_block_size();
    let raw_slices = split_aligned_byte_ranges_count(data, threads, 1);
    let (owned_dict, per_slice_keys): (Vec<u8>, Vec<io::Result<Vec<SortLineKey>>>) =
        if shared_dict.is_some() {
            let keys = pool.install(|| {
                raw_slices.par_iter().map(|&(s, e)| extract_sort_keys_slice(data, s, e)).collect()
            });
            (Vec::new(), keys)
        } else {
            pool.install(|| {
                rayon::join(
                    || train_docstore_dict_from_jsonl(data, block_size),
                    || {
                        raw_slices
                            .par_iter()
                            .map(|&(s, e)| extract_sort_keys_slice(data, s, e))
                            .collect()
                    },
                )
            })
        };

    // Propagate every parse error BEFORE checking emptiness so malformed JSONL never builds empty.
    let mut validated: Vec<Vec<SortLineKey>> = Vec::with_capacity(per_slice_keys.len());
    let mut total_k = 0usize;
    for r in per_slice_keys {
        let v = r?;
        total_k += v.len();
        validated.push(v);
    }
    if total_k == 0 {
        return build_empty_segment(index_dir, schema);
    }

    let owned_cdict = if shared_dict.is_none() && !owned_dict.is_empty() {
        Some(PackDict::new(&owned_dict))
    } else {
        None
    };
    let (dict_bytes, docstore_cdict): (&[u8], Option<&PackDict>) = match shared_dict {
        Some((db, cd)) => (db, cd),
        None => (&owned_dict, owned_cdict.as_ref()),
    };
    fs::write(index_dir.join("docstore.dict"), dict_bytes)?;

    let mut all_keys: Vec<SortLineKey> = Vec::with_capacity(total_k);
    for v in validated {
        all_keys.extend(v);
    }
    // Deduplicate duplicate external IDs within the wave (last-write-wins by file order) so
    // every segment contains at most one internal ordinal per external ID.
    let mut seen_ids =
        rustc_hash::FxHashSet::with_capacity_and_hasher(all_keys.len(), FxBuildHasher);
    let mut keep = vec![false; all_keys.len()];
    let mut dup_count = 0usize;
    for i in (0..all_keys.len()).rev() {
        if seen_ids.insert(all_keys[i].ext_id) {
            keep[i] = true;
        } else {
            dup_count += 1;
            // It is left out, but a line that cannot be read still fails the build.
            parse_line(data, &all_keys[i])?;
        }
    }
    drop(seen_ids);
    if dup_count > 0 {
        let mut wi = 0usize;
        for ri in 0..all_keys.len() {
            if keep[ri] {
                all_keys[wi] = all_keys[ri];
                wi += 1;
            }
        }
        all_keys.truncate(wi);
    }
    pool.install(|| {
        all_keys.par_sort_unstable_by_key(|k| (k.tenant_id, k.status_key, k.year_rev, k.ext_id));
    });
    let key_chunks = partition_count(all_keys.len(), threads, block_size);
    let chunk_results: Vec<io::Result<ChunkOutput>> = pool.install(|| {
        key_chunks
            .par_iter()
            .map(|&(ks, ke)| {
                process_chunk_sorted_lines(data, &all_keys[ks..ke], schema, docstore_cdict)
            })
            .collect()
    });
    let mut chunks = Vec::with_capacity(chunk_results.len());
    for res in chunk_results {
        chunks.push(res?);
    }
    release_source(source, range);
    let raw = all_keys.iter().map(|k| (k.end - k.start) as u64).sum();
    drop(all_keys);
    finalize_chunks_to_segment(raw, pool, threads, chunks, docstore_cdict, index_dir, schema)
}

fn merge_filter_map<K: Eq + Hash + Clone>(
    chunks: &[ChunkOutput],
    offsets: &[u32],
    pick: impl Fn(&ChunkOutput) -> &FxHashMap<K, Vec<u32>>,
    dst: &mut FxHashMap<K, RoaringBitmap>,
) {
    for (ci, ch) in chunks.iter().enumerate() {
        let base = offsets[ci];
        for (k, docs) in pick(ch) {
            let _ = dst.entry(k.clone()).or_default().append(docs.iter().map(|&d| base + d));
        }
    }
}

fn finalize_chunks_to_segment(
    raw_bytes: u64,
    pool: &rayon::ThreadPool,
    threads: usize,
    chunks: Vec<ChunkOutput>,
    docstore_cdict: Option<&PackDict>,
    index_dir: &Path,
    schema: &IndexSchema,
) -> io::Result<SegmentMeta> {
    let mut docids_builder = DocIdWriter::new();
    let mut global_docs = 0u32;
    let mut sum_t = 0u64;
    let mut sum_c = 0u64;
    let mut sum_b = 0u64;

    let mut chunk_offsets = Vec::with_capacity(chunks.len());
    for ch in &chunks {
        chunk_offsets.push(global_docs);
        global_docs += ch.doc_ids.len() as u32;
        sum_t += ch.dl_title.iter().map(|&v| u64::from(v)).sum::<u64>();
        sum_c += ch.dl_code.iter().map(|&v| u64::from(v)).sum::<u64>();
        sum_b += ch.dl_body.iter().map(|&v| u64::from(v)).sum::<u64>();
        docids_builder.push_slice(&ch.doc_ids);
    }

    let avgdl_title = (sum_t as f32) / (global_docs.max(1) as f32);
    let avgdl_code = (sum_c as f32) / (global_docs.max(1) as f32);
    let avgdl_body = (sum_b as f32) / (global_docs.max(1) as f32);

    // Run 3 completely independent finalization tracks concurrently on `pool`:
    // Track A: Roaring filter merge + `docids.bin` + `docstore.bin`/`.idx` + `roaring.bin` I/O
    // Track B: Parallel surface hash-partition, dedup, and sort (zero serial string clones)
    // Track C: Parallel sharded postings/positions encoding (`postings.bin`, `positions.bin`)
    let num_s = (threads * 2).clamp(16, 64);
    let block_size = schema.normalized_docstore_block_size();
    let mut io_res: io::Result<()> = Ok(());
    let mut terms_res: io::Result<EncodedTermsResult> = Ok((Vec::new(), Vec::new()));
    let mut sorted_surfaces: Vec<(String, Option<String>, bool)> = Vec::new();

    pool.scope(|s| {
        let chunks_ref = &chunks;
        let offsets_ref = &chunk_offsets;
        let io_slot = &mut io_res;
        let terms_slot = &mut terms_res;
        let surf_slot = &mut sorted_surfaces;

        // Track A: Filter maps + docids + docstore + roaring writes
        s.spawn(move |_| {
            let mut tenants_bm: FxHashMap<u32, RoaringBitmap> = FxHashMap::default();
            let mut statuses_bm: FxHashMap<String, RoaringBitmap> = FxHashMap::default();
            let mut categories_bm: FxHashMap<String, RoaringBitmap> = FxHashMap::default();
            let mut years_bm: FxHashMap<u32, RoaringBitmap> = FxHashMap::default();

            rayon::scope(|rs| {
                let (t_bm, st_bm, cat_bm, y_bm) =
                    (&mut tenants_bm, &mut statuses_bm, &mut categories_bm, &mut years_bm);
                rs.spawn(move |_| {
                    merge_filter_map(chunks_ref, offsets_ref, |ch| &ch.tenants, t_bm);
                });
                rs.spawn(move |_| {
                    merge_filter_map(chunks_ref, offsets_ref, |ch| &ch.statuses, st_bm);
                });
                rs.spawn(move |_| {
                    merge_filter_map(chunks_ref, offsets_ref, |ch| &ch.categories, cat_bm);
                });
                rs.spawn(move |_| merge_filter_map(chunks_ref, offsets_ref, |ch| &ch.years, y_bm));
            });

            *io_slot = (|| -> io::Result<()> {
                let mut docstore_writer = BufWriter::with_capacity(
                    512 * 1024,
                    File::create(index_dir.join("docstore.bin"))?,
                );
                let mut docstore_offset = 0u64;
                let mut docstore_blocks: Vec<(u64, u32)> = Vec::new();
                let mut docstore_tail: Vec<&DocInput> = Vec::with_capacity(block_size);

                for ch in chunks_ref {
                    if docstore_tail.is_empty() && !ch.docstore_blocks.is_empty() {
                        for &(rel_off, blen) in &ch.docstore_blocks {
                            docstore_blocks.push((docstore_offset + rel_off, blen));
                        }
                        docstore_writer.write_all(&ch.docstore_bytes)?;
                        docstore_offset += ch.docstore_bytes.len() as u64;
                    }
                    docstore_tail.extend(ch.tail_docs.iter());
                }
                if !docstore_tail.is_empty() {
                    let mut packer = Packer::new(docstore_cdict);
                    let mut raw_buf = Vec::with_capacity(block_size * 512);
                    let mut comp_scratch = Vec::with_capacity(block_size * 512);
                    let mut block_out = Vec::with_capacity(block_size * 256);
                    let mut borrowed_slice: Vec<DocInputBorrowed<'_>> =
                        Vec::with_capacity(block_size);
                    for slice in docstore_tail.chunks(block_size) {
                        borrowed_slice.clear();
                        borrowed_slice.extend(slice.iter().map(|d| DocInputBorrowed::from_doc(d)));
                        block_out.clear();
                        encode_doc_block_borrowed_into(
                            &mut packer,
                            &borrowed_slice,
                            &mut raw_buf,
                            &mut comp_scratch,
                            &mut block_out,
                        );
                        docstore_blocks.push((docstore_offset, block_out.len() as u32));
                        docstore_writer.write_all(&block_out)?;
                        docstore_offset += block_out.len() as u64;
                    }
                }
                docids_builder.write_to_file(&index_dir.join("docids.bin"))?;
                docstore_writer.flush()?;
                write_docstore_index(&index_dir.join("docstore.idx"), &docstore_blocks)?;
                write_roaring_binary(
                    &index_dir.join("roaring.bin"),
                    &mut tenants_bm,
                    &mut statuses_bm,
                    &mut categories_bm,
                    &mut years_bm,
                )
            })();
        });

        // Track B: Fully parallel surface partition + dedup + sort (borrows `&str` until deduped!)
        s.spawn(move |_| {
            type SurfaceBucket<'a> = Vec<(&'a str, &'a str, bool)>;
            let per_chunk_buckets: Vec<Vec<SurfaceBucket<'_>>> = chunks_ref
                .par_iter()
                .map(|ch| {
                    let mut b: Vec<SurfaceBucket<'_>> = (0..num_s).map(|_| Vec::new()).collect();
                    for &(st, en, (lid, in_tc)) in &ch.surf_entries {
                        let surf = std::str::from_utf8(&ch.surf_bytes[st as usize..en as usize])
                            .unwrap_or("");
                        let h = (FxBuildHasher.hash_one(surf) as usize) % num_s;
                        b[h].push((surf, ch.term_str(lid as usize), in_tc));
                    }
                    b
                })
                .collect();

            let deduped: Vec<Vec<(String, Option<String>, bool)>> = (0..num_s)
                .into_par_iter()
                .map(|shard_i| {
                    let total_in: usize =
                        per_chunk_buckets.iter().map(|cb| cb[shard_i].len()).sum();
                    let mut items: Vec<(&str, &str, bool)> = Vec::with_capacity(total_in);
                    for cb in &per_chunk_buckets {
                        items.extend_from_slice(&cb[shard_i]);
                    }
                    items.sort_unstable_by(|a, b| a.0.cmp(b.0));
                    let mut out: Vec<(String, Option<String>, bool)> =
                        Vec::with_capacity(items.len());
                    for (surf, stem, in_tc) in items {
                        if let Some(last) = out.last_mut() {
                            if last.0 == surf {
                                last.2 |= in_tc;
                                continue;
                            }
                        }
                        let stem_opt = (stem != surf).then(|| stem.to_owned());
                        out.push((surf.to_owned(), stem_opt, in_tc));
                    }
                    out
                })
                .collect();

            let total_deduped: usize = deduped.iter().map(Vec::len).sum();
            let mut merged = Vec::with_capacity(total_deduped);
            for shard in deduped {
                merged.extend(shard);
            }
            merged.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
            *surf_slot = merged;
        });

        // Track C: Parallel sharded postings/positions encoding
        s.spawn(move |_| {
            *terms_slot = encode_final_sharded(
                threads,
                chunks_ref,
                offsets_ref,
                schema,
                avgdl_title,
                avgdl_code,
                avgdl_body,
                index_dir,
            );
        });
    });

    io_res?;
    let (all_terms, all_title_terms) = terms_res?;

    // Overlap parallel deallocation of `chunks` with `build_dicts` + `serialize_zstd` (~20 ms saved).
    let ((), (dict_zst, infix_zst, (unique_stems, unique_surfaces))) = pool.join(
        || chunks.into_par_iter().for_each(drop),
        || {
            let (term_dict, infix_dict) =
                build_dicts(&all_terms, &all_title_terms, &sorted_surfaces);
            let counts = (term_dict.num_terms() as u32, infix_dict.surface_meta.len() as u32);
            let (dz, iz) =
                rayon::join(|| term_dict.serialize_zstd(), || infix_dict.serialize_zstd());
            (dz, iz, counts)
        },
    );
    fs::write(index_dir.join("dict.zst"), dict_zst?)?;
    fs::write(index_dir.join("infix.zst"), infix_zst?)?;

    let meta = SegmentMeta {
        doc_count: global_docs,
        avgdl_title,
        avgdl_code,
        avgdl_body,
        unique_stems,
        unique_surfaces,
        docstore_block_size: block_size as u16,
        raw_bytes,
    };
    fs::write(
        index_dir.join("meta.json"),
        serde_json::to_vec_pretty(&meta).map_err(io::Error::other)?,
    )?;
    sync_segment_dir(index_dir, Some(pool))?;

    Ok(meta)
}

/// Direct in-memory parallel segment builder (zero temp JSONL serialization/re-parse).
pub fn build_segment_from_docs(
    docs: &[DocInput],
    index_dir: &Path,
    schema: &IndexSchema,
    num_threads: usize,
) -> io::Result<SegmentMeta> {
    build_segment_from_docs_with_fallback_dict(docs, index_dir, schema, num_threads, None)
}

/// Parallel segment builder that optionally inherits an existing segment's `docstore.dict` via
/// zero-copy hard link when `docs` has fewer than 8 blocks (`< 128` docs) to train its own dict.
pub fn build_segment_from_docs_with_fallback_dict<D: Borrow<DocInput> + Sync>(
    docs: &[D],
    index_dir: &Path,
    schema: &IndexSchema,
    num_threads: usize,
    fallback_dict_path: Option<&Path>,
) -> io::Result<SegmentMeta> {
    fs::create_dir_all(index_dir)?;
    if docs.is_empty() {
        return build_empty_segment(index_dir, schema);
    }
    let threads = (docs.len() / 512).clamp(1, num_threads.max(1));
    let pool =
        rayon::ThreadPoolBuilder::new().num_threads(threads).build().map_err(io::Error::other)?;

    let mut seen_ids = rustc_hash::FxHashSet::with_capacity_and_hasher(docs.len(), FxBuildHasher);
    let mut order: Vec<(u32, u64, u32, u64, usize)> = Vec::with_capacity(docs.len());
    for (idx, d) in docs.iter().map(Borrow::borrow).enumerate().rev() {
        if seen_ids.insert(d.id) {
            order.push((d.tenant_id, pack_status_key(&d.status), u32::MAX - d.year, d.id, idx));
        }
    }
    drop(seen_ids);
    pool.install(|| {
        order.par_sort_unstable_by_key(|&(t, st, yr, id, _)| (t, st, yr, id));
    });
    let indices: Vec<usize> = order.into_iter().map(|(_, _, _, _, idx)| idx).collect();
    let meta = build_ordered(
        indices.len(),
        indices.iter().map(|&i| est_doc_raw_bytes(docs[i].borrow()) as u64).sum(),
        |places| indices[places].iter().map(|&i| Ok(DocInputBorrowed::from_doc(docs[i].borrow()))),
        index_dir,
        schema,
        &pool,
        threads,
        fallback_dict_path,
    )?;
    drop(pool);
    if docs.len() >= 10_000 {
        trim_allocator();
    }
    Ok(meta)
}

/// Builds a segment from `total` documents. `read` gives those at some places of the final order,
/// so that they need not be in memory all at once.
#[expect(clippy::too_many_arguments, reason = "what to build, where and with what")]
fn build_ordered<'a, I>(
    total: usize,
    raw_bytes: u64,
    read: impl Fn(Range<usize>) -> I + Sync,
    index_dir: &Path,
    schema: &IndexSchema,
    pool: &rayon::ThreadPool,
    threads: usize,
    fallback_dict_path: Option<&Path>,
) -> io::Result<SegmentMeta>
where
    I: Iterator<Item = io::Result<DocInputBorrowed<'a>>>,
{
    let block_size = schema.normalized_docstore_block_size();
    let dict_dst = index_dir.join("docstore.dict");
    // Unlink any crash-leftover hard-linked dictionary before writing so an older segment's inode
    // can never be overwritten in place.
    let _ = fs::remove_file(&dict_dst);
    let mut zstd_dict = train_docstore_dict_from_docs(total, &read, block_size)?;
    if !zstd_dict.is_empty() {
        fs::write(&dict_dst, &zstd_dict)?;
    } else if let Some(src_path) = fallback_dict_path {
        if let Ok(inherited) = fs::read(src_path) {
            if inherited.is_empty() {
                fs::write(&dict_dst, [])?;
            } else {
                if fs::hard_link(src_path, &dict_dst).is_err() {
                    fs::write(&dict_dst, &inherited)?;
                }
                zstd_dict = inherited;
            }
        } else {
            fs::write(&dict_dst, [])?;
        }
    } else {
        fs::write(&dict_dst, [])?;
    }
    let docstore_cdict = (!zstd_dict.is_empty()).then(|| PackDict::new(&zstd_dict));

    let ranges = partition_count(total, threads, block_size);
    let chunk_results: Vec<io::Result<ChunkOutput>> = pool.install(|| {
        ranges
            .par_iter()
            .map(|&(s, e)| process_chunk_docs(e - s, read(s..e), schema, docstore_cdict.as_ref()))
            .collect()
    });
    let mut chunks = Vec::with_capacity(chunk_results.len());
    for res in chunk_results {
        chunks.push(res?);
    }
    finalize_chunks_to_segment(
        raw_bytes,
        pool,
        threads,
        chunks,
        docstore_cdict.as_ref(),
        index_dir,
        schema,
    )
}

#[inline]
fn est_doc_raw_bytes(d: &DocInput) -> usize {
    d.title.len()
        + d.code.len()
        + d.body.len()
        + d.status.len()
        + d.category.len()
        + d.key.len()
        + d.extra.len()
        + 64
}

/// What a merge needs to know of a document to put it in its place.
#[derive(Clone, Copy)]
struct MergeKey {
    tenant_id: u32,
    status_key: u64,
    year_rev: u32,
    ext_id: u64,
    raw_bytes: u32,
    /// Where it is: the source and its place there.
    source: u32,
    doc: u32,
}

/// The live documents of some blocks, in their order.
fn read_merge_keys(
    pool: &rayon::ThreadPool,
    sources: &[Arc<MmapSegment>],
    source: usize,
    dead: Option<&SegmentTombstones>,
    blocks: Range<usize>,
) -> io::Result<Vec<MergeKey>> {
    let seg = &sources[source];
    let of_block = |block: usize| {
        let base = (block * seg.docstore_block_size()) as u32;
        let is_live = |slot: usize| dead.is_none_or(|ts| !ts.contains(base + slot as u32));
        let docs = seg.decode_stored_block(block, is_live).ok_or_else(|| corrupt_block(block))?;
        let places: Vec<_> = (0..seg.docstore_block_size()).filter(|&slot| is_live(slot)).collect();
        if docs.len() > places.len() {
            return Err(corrupt_block(block));
        }
        let key = |(d, slot): (DocInput, usize)| MergeKey {
            tenant_id: d.tenant_id,
            status_key: pack_status_key(&d.status),
            year_rev: u32::MAX - d.year,
            ext_id: d.id,
            raw_bytes: est_doc_raw_bytes(&d) as u32,
            source: source as u32,
            doc: base + slot as u32,
        };
        io::Result::Ok(docs.into_iter().zip(places).map(key).collect::<Vec<_>>())
    };
    let found: Vec<_> = pool.install(|| blocks.into_par_iter().map(of_block).collect());
    let mut keys = Vec::new();
    for of_block in found {
        keys.extend(of_block?);
    }
    Ok(keys)
}

fn corrupt_block(block: usize) -> io::Error {
    let why = format!("corrupt docstore block {block} during compaction");
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// Reads documents in the order of `keys`. Those of one source are in the order they have there, so
/// one unpacked block of each is enough. Of a block, it keeps the live documents between the first
/// and the last one that `keys` has of the source, so no other part of the merge holds them too.
fn read_for_merge<'a>(
    sources: &'a [Arc<MmapSegment>],
    dead: &'a [SegmentTombstones],
    keys: &'a [MergeKey],
) -> impl Iterator<Item = io::Result<DocInputBorrowed<'static>>> + 'a {
    let mut wanted = vec![(u32::MAX, 0); sources.len()];
    for key in keys {
        let (first, last) = &mut wanted[key.source as usize];
        *first = key.doc.min(*first);
        *last = key.doc.max(*last);
    }
    let mut open: Vec<(usize, Vec<(u32, DocInput)>)> =
        vec![(usize::MAX, Vec::new()); sources.len()];
    keys.iter().map(move |key| {
        let source = key.source as usize;
        let size = sources[source].docstore_block_size();
        let block = key.doc as usize / size;
        let (is_open, docs) = &mut open[source];
        if *is_open != block {
            let (first, last) = wanted[source];
            let base = (block * size) as u32;
            let is_wanted = |slot: usize| {
                let doc = base + slot as u32;
                (first..=last).contains(&doc) && dead.get(source).is_none_or(|d| !d.contains(doc))
            };
            // Freed before the next ones are unpacked.
            *docs = Vec::new();
            let found = sources[source].decode_stored_block(block, is_wanted);
            let places = (0..size).filter(|&slot| is_wanted(slot)).map(|slot| base + slot as u32);
            *docs = places.zip(found.ok_or_else(|| corrupt_block(block))?).collect();
            *is_open = block;
        }
        let at = docs.iter().position(|(doc, _)| *doc == key.doc);
        let (_, doc) = docs.swap_remove(at.ok_or_else(|| corrupt_block(block))?);
        Ok(DocInputBorrowed::from_owned(doc))
    })
}

/// Streaming wave-bounded compaction: reads the order of the documents from docstore blocks in
/// parallel batches, and each document again when it is written. Writes each
/// compacted segment once a wave reaches `COMPACT_WAVE_MAX_DOCS` (~400K docs) or `WAVE_TARGET_BYTES`
/// (256 MiB raw). Keeps peak compaction RAM bounded at O(1 wave) even at 10M+ docs, while
/// compacting <= 400K-doc indexes into a single optimal segment. Returns the new segments' names,
/// or an error, with nothing left behind, soon after `stop` is set.
#[expect(clippy::too_many_arguments, reason = "streaming wave-bounded compaction entry point")]
pub fn compact_segments_into_waves(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    root_dir: &Path,
    next_seg_id: &AtomicU64,
    schema: &IndexSchema,
    num_threads: usize,
    fallback_dict_path: Option<&Path>,
    stop: &AtomicBool,
) -> io::Result<Vec<String>> {
    const DECODE_BATCH_BLOCKS: usize = 256;

    let est_total: usize = segments
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let dead = tombstones.get(i).map_or(0, |ts| ts.len() as usize);
            (s.meta.doc_count as usize).saturating_sub(dead)
        })
        .sum();
    let new_name = || reserve_segment(root_dir, next_seg_id);
    let empty_segment = || {
        let name = new_name()?;
        let dir = root_dir.join(&name);
        build_empty_segment(&dir, schema).inspect_err(|_| remove_segment_dir(&dir))?;
        io::Result::Ok(name)
    };

    if est_total == 0 {
        return Ok(vec![empty_segment()?]);
    }

    let decode_threads = num_threads.clamp(1, 16);
    let decode_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(decode_threads)
        .build()
        .map_err(io::Error::other)?;

    let mut wave: Vec<MergeKey> = Vec::with_capacity(est_total.min(COMPACT_WAVE_MAX_DOCS));
    let mut wave_bytes = 0usize;
    let mut emitted: Vec<String> = Vec::new();

    let flush_wave = |wave: &mut Vec<MergeKey>,
                      wave_bytes: &mut usize,
                      emitted: &mut Vec<String>|
     -> io::Result<()> {
        if wave.is_empty() {
            return Ok(());
        }
        let seg_name = new_name()?;
        let seg_dir = root_dir.join(&seg_name);
        // Listed first, so a build that fails is cleaned up too.
        emitted.push(seg_name);
        fs::create_dir_all(&seg_dir)?;
        // Of several versions of a document, the last one stays.
        let mut seen = rustc_hash::FxHashSet::with_capacity_and_hasher(wave.len(), FxBuildHasher);
        let mut keys: Vec<MergeKey> =
            wave.iter().rev().filter(|k| seen.insert(k.ext_id)).copied().collect();
        drop(seen);
        let threads = (wave.len() / 512).clamp(1, num_threads.max(1));
        let is_large = wave.len() >= 10_000;
        *wave = Vec::new();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .map_err(io::Error::other)?;
        pool.install(|| {
            keys.par_sort_unstable_by_key(|k| (k.tenant_id, k.status_key, k.year_rev, k.ext_id));
        });
        build_ordered(
            keys.len(),
            keys.iter().map(|k| u64::from(k.raw_bytes)).sum(),
            |places| read_for_merge(segments, tombstones, &keys[places]),
            &seg_dir,
            schema,
            &pool,
            threads,
            fallback_dict_path,
        )?;
        drop(pool);
        if is_large {
            trim_allocator();
        }
        *wave_bytes = 0;
        Ok(())
    };

    let run = (|| -> io::Result<()> {
        for (seg_idx, seg) in segments.iter().enumerate() {
            let dead = tombstones.get(seg_idx);
            let total_blks = seg.docstore_block_count();
            let mut b = 0usize;
            while b < total_blks {
                if stop.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "this index was closed or deleted",
                    ));
                }
                let end_b = (b + DECODE_BATCH_BLOCKS).min(total_blks);
                for key in read_merge_keys(&decode_pool, segments, seg_idx, dead, b..end_b)? {
                    wave_bytes += key.raw_bytes as usize;
                    wave.push(key);
                    if wave.len() >= COMPACT_WAVE_MAX_DOCS || wave_bytes >= WAVE_TARGET_BYTES {
                        flush_wave(&mut wave, &mut wave_bytes, &mut emitted)?;
                    }
                }
                b = end_b;
            }
        }
        flush_wave(&mut wave, &mut wave_bytes, &mut emitted)?;
        Ok(())
    })();

    if let Err(e) = run {
        for name in emitted {
            remove_segment_dir(&root_dir.join(name));
        }
        return Err(e);
    }
    if emitted.is_empty() {
        emitted.push(empty_segment()?);
    }
    Ok(emitted)
}

#[expect(clippy::too_many_arguments, reason = "unified sharded encoder pipeline")]
fn encode_final_sharded(
    threads: usize,
    chunks: &[ChunkOutput],
    offsets: &[u32],
    schema: &IndexSchema,
    avgdl_title: f32,
    avgdl_code: f32,
    avgdl_body: f32,
    index_dir: &Path,
) -> io::Result<EncodedTermsResult> {
    type TermShardBucket<'a> = Vec<(&'a str, u16, u32)>;
    // Fine-grained sharding (4× threads, 64..=128) eliminates Zipfian tail-straggler shards where
    // several top-frequency terms collide onto a single core.
    let num_shards = (threads * 4).clamp(64, 128);

    // Fully parallel hash-partition of `(term, chunk_idx, local_id)` across chunks -> shards.
    let per_chunk_shards: Vec<Vec<TermShardBucket<'_>>> = chunks
        .par_iter()
        .enumerate()
        .map(|(ci, ch)| {
            let ci16 = ci as u16;
            let mut b: Vec<TermShardBucket<'_>> = (0..num_shards).map(|_| Vec::new()).collect();
            for lid in 0..ch.term_spans.len() {
                let term = ch.term_str(lid);
                let h = (FxBuildHasher.hash_one(term) as usize) % num_shards;
                b[h].push((term, ci16, lid as u32));
            }
            b
        })
        .collect();

    let shard_results: Vec<io::Result<ShardEncoded>> = (0..num_shards)
        .into_par_iter()
        .map(|shard_i| {
            let cap: usize = per_chunk_shards.iter().map(|cb| cb[shard_i].len()).sum();
            let mut items: Vec<(&str, u16, u32)> = Vec::with_capacity(cap);
            for cb in &per_chunk_shards {
                items.extend_from_slice(&cb[shard_i]);
            }
            items.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));

            let mut local_metas = Vec::with_capacity(items.len());
            let mut local_postings = Vec::with_capacity(1 << 18);
            let mut local_positions = Vec::with_capacity(1 << 18);
            let mut local_title_metas: Vec<(String, TermMeta)> = Vec::new();
            let mut local_title_postings: Vec<u8> = Vec::new();
            let mut local_title_positions: Vec<u8> = Vec::new();
            let mut enc_scratch = EncodeScratch::default();

            let mut doc_ids_buf = Vec::with_capacity(2048);
            let mut packed_tfs_buf = Vec::with_capacity(2048);
            let mut pos_ranges_buf: Vec<(u32, u32)> = Vec::with_capacity(2048);
            let mut pos_flat_buf: Vec<u32> = Vec::with_capacity(8192);

            let mut t_doc_ids_buf: Vec<u32> = Vec::new();
            let mut t_packed_tfs_buf: Vec<u32> = Vec::new();
            let mut t_pos_ranges_buf: Vec<(u32, u32)> = Vec::new();
            let mut t_pos_flat_buf: Vec<u32> = Vec::new();

            let mut idx = 0usize;
            let n = items.len();
            while idx < n {
                let term = items[idx].0;
                let start = idx;
                idx += 1;
                while idx < n && items[idx].0 == term {
                    idx += 1;
                }

                doc_ids_buf.clear();
                packed_tfs_buf.clear();
                pos_ranges_buf.clear();
                let mut title_doc_count = 0u32;
                let mut max_tf_t = 0u8;
                let mut max_tf_c = 0u8;
                let mut max_tf_b = 0u8;
                pos_flat_buf.clear();
                for &(_, ci, lid) in &items[start..idx] {
                    let ch = &chunks[ci as usize];
                    let base = offsets[ci as usize];
                    ch.postings[lid as usize].unpack(&mut pos_flat_buf, |p| {
                        let li = p.local_doc as usize;
                        let tf_b = p.tf_body();
                        max_tf_t = max_tf_t.max(p.tf_title.min(255) as u8);
                        max_tf_c = max_tf_c.max(p.tf_code.min(255) as u8);
                        max_tf_b = max_tf_b.max(tf_b.min(255) as u8);
                        let qtf = pack_bm25f_tf(
                            schema,
                            u32::from(p.tf_title),
                            u32::from(p.tf_code),
                            u32::from(tf_b),
                            f32::from(ch.dl_title[li]),
                            f32::from(ch.dl_code[li]),
                            f32::from(ch.dl_body[li]),
                            avgdl_title,
                            avgdl_code,
                            avgdl_body,
                        );
                        if (qtf & 2) != 0 {
                            title_doc_count += 1;
                        }
                        doc_ids_buf.push(base + p.local_doc);
                        packed_tfs_buf.push(qtf);
                        pos_ranges_buf.push((p.pos_start, u32::from(p.pos_len)));
                    });
                }

                if doc_ids_buf.len() == 1 && pos_flat_buf.len() == 1 {
                    local_metas.push((
                        term.to_owned(),
                        TermMeta::new_pulsed(doc_ids_buf[0], packed_tfs_buf[0], pos_flat_buf[0]),
                        [max_tf_t, max_tf_c, max_tf_b],
                    ));
                    continue;
                }

                let df = doc_ids_buf.len() as u32;
                let p_off = local_postings.len();
                let pos_off = local_positions.len();
                let (_block_count, max_q6) = encode_posting_list_flat(
                    &doc_ids_buf,
                    &packed_tfs_buf,
                    &pos_ranges_buf,
                    &pos_flat_buf,
                    &mut local_postings,
                    &mut local_positions,
                    &mut enc_scratch,
                );
                let p_len = local_postings.len() - p_off;
                if p_len > TermMeta::MAX_POSTINGS_LEN as usize {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("term '{term}' postings ({p_len} B) exceeds 32 MiB segment limit"),
                    ));
                }
                local_metas.push((
                    term.to_owned(),
                    TermMeta::new(df, p_off as u32, pos_off as u32, p_len as u32, max_q6),
                    [max_tf_t, max_tf_c, max_tf_b],
                ));

                // Emit compact title-only posting/position list for Pass-1 title-first search.
                if title_doc_count >= 1 {
                    t_doc_ids_buf.clear();
                    t_packed_tfs_buf.clear();
                    t_pos_ranges_buf.clear();
                    t_pos_flat_buf.clear();
                    for i in 0..doc_ids_buf.len() {
                        let qtf = packed_tfs_buf[i];
                        if (qtf & 2) == 0 {
                            continue;
                        }
                        let (ps, pl) = pos_ranges_buf[i];
                        let t_start = t_pos_flat_buf.len() as u32;
                        for &ep in &pos_flat_buf[ps as usize..(ps + pl) as usize] {
                            if ep.trailing_zeros() >= 2 {
                                t_pos_flat_buf.push(ep);
                            }
                        }
                        let t_len = t_pos_flat_buf.len() as u32 - t_start;
                        if t_len > 0 {
                            t_doc_ids_buf.push(doc_ids_buf[i]);
                            t_packed_tfs_buf.push(qtf);
                            t_pos_ranges_buf.push((t_start, t_len));
                        }
                    }
                    if t_doc_ids_buf.len() == 1 && t_pos_flat_buf.len() == 1 {
                        local_title_metas.push((
                            term.to_owned(),
                            TermMeta::new_pulsed(
                                t_doc_ids_buf[0],
                                t_packed_tfs_buf[0],
                                t_pos_flat_buf[0],
                            ),
                        ));
                    } else if !t_doc_ids_buf.is_empty() {
                        let tp_off = local_title_postings.len();
                        let tpos_off = local_title_positions.len();
                        let (_t_blocks, t_max_q6) = encode_posting_list_flat(
                            &t_doc_ids_buf,
                            &t_packed_tfs_buf,
                            &t_pos_ranges_buf,
                            &t_pos_flat_buf,
                            &mut local_title_postings,
                            &mut local_title_positions,
                            &mut enc_scratch,
                        );
                        let tp_len = local_title_postings.len() - tp_off;
                        if tp_len > TermMeta::MAX_POSTINGS_LEN as usize {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("title term '{term}' postings ({tp_len} B) exceeds limit"),
                            ));
                        }
                        local_title_metas.push((
                            term.to_owned(),
                            TermMeta::new(
                                t_doc_ids_buf.len() as u32,
                                tp_off as u32,
                                tpos_off as u32,
                                tp_len as u32,
                                t_max_q6,
                            ),
                        ));
                    }
                }
            }
            Ok(ShardEncoded {
                metas: local_metas,
                postings: local_postings,
                positions: local_positions,
                title_metas: local_title_metas,
                title_postings: local_title_postings,
                title_positions: local_title_positions,
            })
        })
        .collect();
    let mut unwrapped = Vec::with_capacity(shard_results.len());
    for r in shard_results {
        unwrapped.push(r?);
    }
    stream_shards_to_disk(unwrapped, index_dir)
}

fn stream_shards_to_disk(
    mut shard_results: Vec<ShardEncoded>,
    index_dir: &Path,
) -> io::Result<EncodedTermsResult> {
    let mut p_bases = Vec::with_capacity(shard_results.len());
    let mut pos_bases = Vec::with_capacity(shard_results.len());
    let mut tp_bases = Vec::with_capacity(shard_results.len());
    let mut tpos_bases = Vec::with_capacity(shard_results.len());
    let mut p_base = 0u64;
    let mut pos_base = 0u64;
    let mut tp_base = 0u64;
    let mut tpos_base = 0u64;
    let mut total_terms = 0usize;
    let mut total_title_terms = 0usize;
    for sh in &shard_results {
        p_bases.push(p_base);
        pos_bases.push(pos_base);
        tp_bases.push(tp_base);
        tpos_bases.push(tpos_base);
        p_base += sh.postings.len() as u64;
        pos_base += sh.positions.len() as u64;
        tp_base += sh.title_postings.len() as u64;
        tpos_base += sh.title_positions.len() as u64;
        total_terms += sh.metas.len();
        total_title_terms += sh.title_metas.len();
    }
    if p_base > u64::from(u32::MAX)
        || pos_base > u64::from(u32::MAX)
        || tp_base > u64::from(u32::MAX)
        || tpos_base > u64::from(u32::MAX)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "segment postings or positions exceeded 4 GiB u32 offset bound",
        ));
    }

    // Overlap all 4 stream writes and both term-meta merge+sorts concurrently.
    let mut all_terms: Vec<(String, TermMeta, [u8; 3])> = Vec::with_capacity(total_terms);
    let mut all_title_terms: Vec<(String, TermMeta)> = Vec::with_capacity(total_title_terms);
    let mut p_res: io::Result<()> = Ok(());
    let mut pos_res: io::Result<()> = Ok(());
    let mut tp_res: io::Result<()> = Ok(());
    let mut tpos_res: io::Result<()> = Ok(());

    let metas_list: Vec<Vec<(String, TermMeta, [u8; 3])>> =
        shard_results.iter_mut().map(|sh| std::mem::take(&mut sh.metas)).collect();
    let title_metas_list: Vec<Vec<(String, TermMeta)>> =
        shard_results.iter_mut().map(|sh| std::mem::take(&mut sh.title_metas)).collect();

    rayon::scope(|s| {
        let sr = &shard_results;
        let p_slot = &mut p_res;
        let pos_slot = &mut pos_res;
        let tp_slot = &mut tp_res;
        let tpos_slot = &mut tpos_res;
        let terms_slot = &mut all_terms;
        let title_terms_slot = &mut all_title_terms;

        s.spawn(move |_| {
            *p_slot = (|| -> io::Result<()> {
                let mut w = BufWriter::with_capacity(
                    512 * 1024,
                    File::create(index_dir.join("postings.bin"))?,
                );
                for sh in sr {
                    w.write_all(&sh.postings)?;
                }
                w.flush()
            })();
        });
        s.spawn(move |_| {
            *pos_slot = (|| -> io::Result<()> {
                let mut w = BufWriter::with_capacity(
                    512 * 1024,
                    File::create(index_dir.join("positions.bin"))?,
                );
                for sh in sr {
                    w.write_all(&sh.positions)?;
                }
                w.flush()
            })();
        });
        s.spawn(move |_| {
            *tp_slot = (|| -> io::Result<()> {
                let mut w = BufWriter::with_capacity(
                    256 * 1024,
                    File::create(index_dir.join("title_postings.bin"))?,
                );
                for sh in sr {
                    w.write_all(&sh.title_postings)?;
                }
                w.flush()
            })();
        });
        s.spawn(move |_| {
            *tpos_slot = (|| -> io::Result<()> {
                let mut w = BufWriter::with_capacity(
                    256 * 1024,
                    File::create(index_dir.join("title_positions.bin"))?,
                );
                for sh in sr {
                    w.write_all(&sh.title_positions)?;
                }
                w.flush()
            })();
        });
        s.spawn(move |_| {
            for (idx, metas) in metas_list.into_iter().enumerate() {
                let pb = p_bases[idx] as u32;
                let posb = pos_bases[idx] as u32;
                for (term, mut meta, mft) in metas {
                    if !meta.is_pulsed() {
                        meta.postings_offset += pb;
                        meta.positions_offset += posb;
                    }
                    terms_slot.push((term, meta, mft));
                }
            }
            terms_slot.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
        });
        s.spawn(move |_| {
            for (idx, metas) in title_metas_list.into_iter().enumerate() {
                let tpb = tp_bases[idx] as u32;
                let tposb = tpos_bases[idx] as u32;
                for (term, mut meta) in metas {
                    if !meta.is_pulsed() {
                        meta.postings_offset += tpb;
                        meta.positions_offset += tposb;
                    }
                    title_terms_slot.push((term, meta));
                }
            }
            title_terms_slot.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
        });
    });

    p_res?;
    pos_res?;
    tp_res?;
    tpos_res?;
    Ok((all_terms, all_title_terms))
}

/// Splits `data` into byte ranges of approximately `target_bytes`, aligning every non-final
/// boundary to an exact multiple of `align_lines` non-empty lines for lockstep 16-doc compression.
fn split_aligned_byte_ranges(
    data: &[u8],
    target_bytes: usize,
    align_lines: usize,
) -> Vec<(usize, usize)> {
    let total = data.len();
    if total == 0 {
        return Vec::new();
    }
    if align_lines <= 1 {
        // O(waves) newline-aligned jump — avoids a serial full-file byte scan on multi-GB inputs.
        let mut ranges = Vec::with_capacity(total / target_bytes.max(1) + 1);
        let mut start = 0usize;
        while start < total {
            let target = start.saturating_add(target_bytes);
            if target >= total {
                ranges.push((start, total));
                break;
            }
            let end = match data[target..].iter().position(|&b| b == b'\n') {
                Some(off) => target + off + 1,
                None => total,
            };
            ranges.push((start, end));
            start = end;
        }
        return ranges;
    }
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let mut pos = 0usize;
    let mut non_empty = 0usize;
    while pos < total {
        let line_start = pos;
        pos = match data[pos..].iter().position(|&b| b == b'\n') {
            Some(off) => pos + off,
            None => total,
        };
        let has_content = pos > line_start && data[line_start..pos].iter().any(|&b| b > b' ');
        if pos < total {
            pos += 1;
        }
        if has_content {
            non_empty += 1;
            if pos - start >= target_bytes && non_empty.is_multiple_of(align_lines) && pos < total {
                ranges.push((start, pos));
                start = pos;
                non_empty = 0;
            }
        }
    }
    if start < total {
        ranges.push((start, total));
    }
    ranges
}

/// Splits `data` into up to `count` ranges aligned to multiples of `align_lines` non-empty lines.
/// Uses an O(`count`) byte-offset jump when `align_lines == 1`, avoiding a serial full-file scan.
fn split_aligned_byte_ranges_count(
    data: &[u8],
    count: usize,
    align_lines: usize,
) -> Vec<(usize, usize)> {
    let total = data.len();
    if total == 0 {
        return Vec::new();
    }
    let n = count.max(1);
    if align_lines <= 1 {
        let mut ranges = Vec::with_capacity(n);
        let mut start = 0usize;
        for i in 1..n {
            let approx = (total * i) / n;
            if approx <= start {
                continue;
            }
            if approx >= total {
                break;
            }
            let next_nl = match data[approx..].iter().position(|&b| b == b'\n') {
                Some(off) => approx + off + 1,
                None => total,
            };
            if next_nl > start {
                ranges.push((start, next_nl));
                start = next_nl;
            }
        }
        if start < total {
            ranges.push((start, total));
        }
        return ranges;
    }
    let target = (total / n).max(1);
    let mut ranges = split_aligned_byte_ranges(data, target, align_lines);
    while ranges.len() > n {
        let last = ranges.pop().unwrap();
        if let Some(prev) = ranges.last_mut() {
            prev.1 = last.1;
        }
    }
    ranges
}

#[derive(Debug, Clone, Copy)]
struct SortLineKey {
    tenant_id: u32,
    status_key: u64,
    year_rev: u32,
    ext_id: u64,
    start: usize,
    end: usize,
}

#[derive(Deserialize)]
struct SortKeyBorrowed<'a> {
    id: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    tenant_id: u32,
    #[serde(default, borrow, deserialize_with = "deserialize_null_default")]
    status: Cow<'a, str>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    year: u32,
}

#[inline]
pub fn pack_status_key(s: &str) -> u64 {
    let b = s.as_bytes();
    if b.len() <= 8 {
        let mut buf = [0u8; 8];
        buf[..b.len()].copy_from_slice(b);
        u64::from_be_bytes(buf)
    } else {
        FxBuildHasher.hash_one(b) | 1
    }
}

/// Fast zero-allocation ASCII JSON prefix scanner for `(ext_id, tenant_id, status_key, year)`.
/// Stops immediately once all 4 sort keys are found (skipping ~85% of each line's `body` text).
/// Returns `None` on escaped strings, nested structures, or missing keys so the caller falls back
/// to full `serde_json::from_slice::<SortKeyBorrowed>`.
#[inline]
fn fast_extract_sort_key(line: &[u8]) -> Option<(u64, u32, u64, u32)> {
    let n = line.len();
    let mut i = 0usize;
    while i < n && line[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= n || line[i] != b'{' {
        return None;
    }
    i += 1;
    let mut id: Option<u64> = None;
    let mut tenant_id: Option<u32> = None;
    let mut status_key: Option<u64> = None;
    let mut year: Option<u32> = None;

    while i < n {
        while i < n && (line[i].is_ascii_whitespace() || line[i] == b',') {
            i += 1;
        }
        if i >= n || line[i] == b'}' {
            break;
        }
        if line[i] != b'"' {
            return None;
        }
        i += 1;
        let kstart = i;
        while i < n && line[i] != b'"' {
            if line[i] == b'\\' {
                return None;
            }
            i += 1;
        }
        if i >= n {
            return None;
        }
        let key = &line[kstart..i];
        i += 1;
        while i < n && line[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n || line[i] != b':' {
            return None;
        }
        i += 1;
        while i < n && line[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            return None;
        }
        match key {
            b"id" => {
                let mut v = 0u64;
                let dstart = i;
                while i < n && line[i].is_ascii_digit() {
                    v = v.checked_mul(10)?.checked_add(u64::from(line[i] - b'0'))?;
                    i += 1;
                }
                if i == dstart {
                    return None;
                }
                id = Some(v);
            }
            b"tenant_id" => {
                if line[i..].starts_with(b"null") {
                    i += 4;
                    tenant_id = Some(0);
                } else {
                    let mut v = 0u32;
                    let dstart = i;
                    while i < n && line[i].is_ascii_digit() {
                        v = v.checked_mul(10)?.checked_add(u32::from(line[i] - b'0'))?;
                        i += 1;
                    }
                    if i == dstart {
                        return None;
                    }
                    tenant_id = Some(v);
                }
            }
            b"year" => {
                if line[i..].starts_with(b"null") {
                    i += 4;
                    year = Some(0);
                } else {
                    let mut v = 0u32;
                    let dstart = i;
                    while i < n && line[i].is_ascii_digit() {
                        v = v.checked_mul(10)?.checked_add(u32::from(line[i] - b'0'))?;
                        i += 1;
                    }
                    if i == dstart {
                        return None;
                    }
                    year = Some(v);
                }
            }
            b"status" => {
                if line[i..].starts_with(b"null") {
                    i += 4;
                    status_key = Some(0);
                } else if line[i] == b'"' {
                    i += 1;
                    let vstart = i;
                    while i < n && line[i] != b'"' {
                        if line[i] == b'\\' {
                            return None;
                        }
                        i += 1;
                    }
                    if i >= n {
                        return None;
                    }
                    let s = std::str::from_utf8(&line[vstart..i]).ok()?;
                    status_key = Some(pack_status_key(s));
                    i += 1;
                } else {
                    return None;
                }
            }
            _ => {
                // Skip simple string / number / literal values; bail to serde on nested objects/arrays.
                if line[i] == b'"' {
                    i += 1;
                    while i < n && line[i] != b'"' {
                        if line[i] == b'\\' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                    }
                    if i >= n {
                        return None;
                    }
                    i += 1;
                } else if line[i] == b'{' || line[i] == b'[' {
                    return None;
                } else {
                    while i < n && line[i] != b',' && line[i] != b'}' {
                        i += 1;
                    }
                }
            }
        }
        if let (Some(ext_id), Some(t), Some(sk), Some(y)) = (id, tenant_id, status_key, year) {
            return Some((ext_id, t, sk, y));
        }
    }
    None
}

fn extract_sort_keys_slice(data: &[u8], start: usize, end: usize) -> io::Result<Vec<SortLineKey>> {
    let mut keys = Vec::with_capacity(((end - start) / 420).max(64));
    let mut pos = start;
    while pos < end {
        let line_end = match data[pos..end].iter().position(|&b| b == b'\n') {
            Some(off) => pos + off,
            None => end,
        };
        let line = &data[pos..line_end];
        let next_pos = if line_end < end { line_end + 1 } else { end };
        if !line.is_empty() && !line.iter().all(|&b| b <= b' ') {
            let (ext_id, tenant_id, status_key, year) =
                if let Some(fast) = fast_extract_sort_key(line) {
                    fast
                } else {
                    let sk: SortKeyBorrowed<'_> = serde_json::from_slice(line).map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                            "invalid JSONL document (expected numeric `id` and string fields): {e}"
                        ),
                        )
                    })?;
                    (sk.id, sk.tenant_id, pack_status_key(sk.status.as_ref()), sk.year)
                };
            keys.push(SortLineKey {
                tenant_id,
                status_key,
                year_rev: u32::MAX - year,
                ext_id,
                start: pos,
                end: line_end,
            });
        }
        pos = next_pos;
    }
    Ok(keys)
}

fn partition_count(total: usize, threads: usize, align: usize) -> Vec<(usize, usize)> {
    if total == 0 {
        return Vec::new();
    }
    let n = threads.max(1);
    let raw_per = total.div_ceil(n);
    let per = raw_per.div_ceil(align) * align;
    let mut out = Vec::with_capacity(n);
    let mut s = 0usize;
    while s < total {
        let e = (s + per).min(total);
        out.push((s, e));
        s = e;
    }
    out
}

fn parse_line<'a>(data: &'a [u8], key: &SortLineKey) -> io::Result<DocInputBorrowed<'a>> {
    serde_json::from_slice(&data[key.start..key.end]).map_err(|e| {
        let why = format!("invalid JSONL document (expected numeric `id` and string fields): {e}");
        io::Error::new(io::ErrorKind::InvalidData, why)
    })
}

fn process_chunk_sorted_lines(
    data: &[u8],
    keys: &[SortLineKey],
    schema: &IndexSchema,
    docstore_cdict: Option<&PackDict>,
) -> io::Result<ChunkOutput> {
    process_chunk_docs(keys.len(), keys.iter().map(|k| parse_line(data, k)), schema, docstore_cdict)
}

fn process_chunk_docs<'a, I>(
    est_docs: usize,
    docs: I,
    schema: &IndexSchema,
    docstore_cdict: Option<&PackDict>,
) -> io::Result<ChunkOutput>
where
    I: Iterator<Item = io::Result<DocInputBorrowed<'a>>>,
{
    let analyzer = Analyzer::new(schema.stemmer);
    let est_docs = est_docs.max(64);
    let mut doc_ids = Vec::with_capacity(est_docs);
    let mut dl_title = Vec::with_capacity(est_docs);
    let mut dl_code = Vec::with_capacity(est_docs);
    let mut dl_body = Vec::with_capacity(est_docs);

    let block_size = schema.normalized_docstore_block_size();
    let mut packer = Packer::new(docstore_cdict);
    let mut docstore_bytes = Vec::with_capacity(est_docs * 32);
    let mut docstore_blocks: Vec<(u64, u32)> = Vec::with_capacity(est_docs / block_size + 1);
    let mut raw_block_buf = Vec::with_capacity(block_size * 512);
    let mut comp_scratch = Vec::with_capacity(block_size * 512);
    let mut batch: Vec<DocInputBorrowed<'_>> = Vec::with_capacity(block_size);

    let mut term_map: ArenaStrMap<()> = ArenaStrMap::with_capacity(4096);
    let mut postings: Vec<PackedPostings> = Vec::with_capacity(4096);

    // Surface -> (local_term_id, in_title_code): eliminates ~99.5% of Snowball calls and all
    // per-string heap allocations during build!
    let mut surface_cache: ArenaStrMap<(u32, bool)> = ArenaStrMap::with_capacity(4096);

    let mut tenants: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let mut statuses: FxHashMap<String, Vec<u32>> = FxHashMap::default();
    let mut categories: FxHashMap<String, Vec<u32>> = FxHashMap::default();
    let mut years: FxHashMap<u32, Vec<u32>> = FxHashMap::default();

    // Packed u64 sort key: `(tid << 32) | ep` for single-register sort comparisons.
    let mut doc_term_entries: Vec<u64> = Vec::with_capacity(128);

    for doc_res in docs {
        let doc = doc_res?;

        let local_doc = doc_ids.len() as u32;
        doc_ids.push(doc.id);
        tenants.entry(doc.tenant_id).or_default().push(local_doc);
        if let Some(v) = statuses.get_mut(doc.status.as_ref()) {
            v.push(local_doc);
        } else {
            statuses.insert(doc.status.as_ref().to_owned(), vec![local_doc]);
        }
        if let Some(v) = categories.get_mut(doc.category.as_ref()) {
            v.push(local_doc);
        } else {
            categories.insert(doc.category.as_ref().to_owned(), vec![local_doc]);
        }
        years.entry(doc.year).or_default().push(local_doc);

        doc_term_entries.clear();
        let mut field_lens = [0u16; 3];

        for (field_idx, (text, in_tc)) in
            [(doc.title.as_ref(), true), (doc.code.as_ref(), true), (doc.body.as_ref(), false)]
                .into_iter()
                .enumerate()
        {
            Analyzer::tokenize_raw_lower(text, |surf, p| {
                field_lens[field_idx] = field_lens[field_idx].saturating_add(1);
                let tid = if let Some(entry) = surface_cache.get_mut(surf) {
                    if in_tc {
                        entry.1 = true;
                    }
                    entry.0
                } else {
                    let tid = analyzer.with_stem_lower(surf, |stem| {
                        if let Some(id) = term_map.get_idx(stem) {
                            id as u32
                        } else {
                            let id = term_map.insert(stem, ()) as u32;
                            postings.push(PackedPostings::default());
                            id
                        }
                    });
                    surface_cache.insert(surf, (tid, in_tc));
                    tid
                };
                let ep = (p << 2) | (field_idx as u32);
                doc_term_entries.push((u64::from(tid) << 32) | u64::from(ep));
            });
        }

        dl_title.push(field_lens[0]);
        dl_code.push(field_lens[1]);
        dl_body.push(field_lens[2]);

        doc_term_entries.sort_unstable();
        for entries in doc_term_entries.chunk_by(|a, b| a >> 32 == b >> 32) {
            postings[(entries[0] >> 32) as usize].push(local_doc, entries);
        }

        batch.push(doc);
        if batch.len() == block_size {
            let off = docstore_bytes.len() as u64;
            encode_doc_block_borrowed_into(
                &mut packer,
                &batch,
                &mut raw_block_buf,
                &mut comp_scratch,
                &mut docstore_bytes,
            );
            docstore_blocks.push((off, (docstore_bytes.len() as u64 - off) as u32));
            batch.clear();
        }
    }

    let tail_docs: Vec<DocInput> = batch.into_iter().map(DocInputBorrowed::into_owned).collect();

    let (term_bytes, term_spans) = term_map.into_flat();
    let (surf_bytes, surf_entries) = surface_cache.into_flat();

    Ok(ChunkOutput {
        doc_ids,
        dl_title,
        dl_code,
        dl_body,
        docstore_bytes,
        docstore_blocks,
        tail_docs,
        term_bytes,
        term_spans,
        postings,
        surf_bytes,
        surf_entries,
        tenants,
        statuses,
        categories,
        years,
    })
}

/// Trains a 32 KiB docstore Zstd dictionary from up to 96 strided blocks of in-memory docs.
fn train_docstore_dict_from_docs<'a, I>(
    total: usize,
    read: impl Fn(Range<usize>) -> I,
    block_size: usize,
) -> io::Result<Vec<u8>>
where
    I: Iterator<Item = io::Result<DocInputBorrowed<'a>>>,
{
    const TARGET_SAMPLES: usize = 96;
    let num_blocks = total / block_size;
    if num_blocks < 8 {
        return Ok(Vec::new());
    }
    let sample_count = num_blocks.min(TARGET_SAMPLES);
    let step = (num_blocks / sample_count).max(1);
    let mut samples: Vec<Vec<u8>> = Vec::with_capacity(sample_count);
    let mut raw_buf = Vec::with_capacity(block_size * 512);
    for s in 0..sample_count {
        let base = s * step * block_size;
        let batch = read(base..base + block_size).collect::<io::Result<Vec<_>>>()?;
        pack_doc_block_borrowed(&batch, &mut raw_buf);
        samples.push(raw_buf.clone());
    }
    Ok(zstd::dict::from_samples(&samples, 32 * 1024).unwrap_or_default())
}

/// Trains a 32 KiB docstore Zstd dictionary using up to 96 blocks strided evenly across the file.
fn train_docstore_dict_from_jsonl(data: &[u8], block_size: usize) -> Vec<u8> {
    const TARGET_SAMPLES: usize = 96;
    let mut samples: Vec<Vec<u8>> = Vec::with_capacity(TARGET_SAMPLES);
    let len = data.len();
    if len == 0 {
        return Vec::new();
    }
    let stride = (len / TARGET_SAMPLES).max(1);
    let mut raw_buf = Vec::with_capacity(block_size * 512);
    let mut batch: Vec<DocInputBorrowed<'_>> = Vec::with_capacity(block_size);

    let mut next_anchor = 0usize;
    while next_anchor < len && samples.len() < TARGET_SAMPLES {
        let mut pos = next_anchor;
        if pos > 0 {
            if let Some(off) = data[pos..].iter().position(|&b| b == b'\n') {
                pos += off + 1;
            } else {
                pos = len;
            }
        }
        batch.clear();
        while pos < len && batch.len() < block_size {
            let end = match data[pos..].iter().position(|&b| b == b'\n') {
                Some(off) => pos + off,
                None => len,
            };
            let line = &data[pos..end];
            pos = if end < len { end + 1 } else { len };
            if line.is_empty() {
                continue;
            }
            if let Ok(doc) = serde_json::from_slice::<DocInputBorrowed<'_>>(line) {
                batch.push(doc);
            }
        }
        if batch.len() == block_size {
            pack_doc_block_borrowed(&batch, &mut raw_buf);
            samples.push(raw_buf.clone());
        }
        next_anchor = (next_anchor + stride).max(pos);
    }
    if samples.len() < 8 {
        return Vec::new();
    }
    zstd::dict::from_samples(&samples, 32 * 1024).unwrap_or_default()
}

/// Packs a docstore block column-wise (omitting redundant `u64 id` stored in `docids.bin`) with an
/// O(1) `bodies_offset` jump header at bytes `1..5` so snippet extraction skips metadata completely.
/// Blocks with string IDs or stored fields append a `key` and an `extra` column after the bodies.
fn pack_doc_block_borrowed(slice: &[DocInputBorrowed<'_>], raw: &mut Vec<u8>) {
    raw.clear();
    let cnt = slice.len();
    debug_assert!(cnt <= 127);
    raw.push(0x80 | (cnt as u8));
    raw.extend_from_slice(&0u32.to_le_bytes()); // bodies_offset placeholder
    for d in slice {
        write_varint(d.tenant_id, raw);
    }
    for d in slice {
        write_varint(d.year, raw);
    }
    for d in slice {
        let s = d.category.as_bytes();
        write_varint(s.len() as u32, raw);
        raw.extend_from_slice(s);
    }
    for d in slice {
        let s = d.status.as_bytes();
        write_varint(s.len() as u32, raw);
        raw.extend_from_slice(s);
    }
    for d in slice {
        let s = d.title.as_bytes();
        write_varint(s.len() as u32, raw);
        raw.extend_from_slice(s);
    }
    for d in slice {
        let s = d.code.as_bytes();
        write_varint(s.len() as u32, raw);
        raw.extend_from_slice(s);
    }
    let bodies_off = raw.len() as u32;
    raw[1..5].copy_from_slice(&bodies_off.to_le_bytes());
    for d in slice {
        let s = d.body.as_bytes();
        write_varint(s.len() as u32, raw);
        raw.extend_from_slice(s);
    }
    if slice.iter().any(|d| !d.key.is_empty() || !d.extra.is_empty()) {
        for s in slice.iter().map(|d| &d.key).chain(slice.iter().map(|d| &d.extra)) {
            write_varint(s.len() as u32, raw);
            raw.extend_from_slice(s.as_bytes());
        }
    }
}

fn compress_raw_block_into(
    packer: &mut Packer<'_>,
    raw: &[u8],
    comp_scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    let bound = zstd::zstd_safe::compress_bound(raw.len());
    comp_scratch.clear();
    comp_scratch.reserve(bound);
    if packer.pack(raw, comp_scratch) {
        out.extend_from_slice(comp_scratch);
        return;
    }
    let fallback = zstd::encode_all(raw, 3).unwrap();
    out.extend_from_slice(&fallback);
}

fn encode_doc_block_borrowed_into(
    packer: &mut Packer<'_>,
    slice: &[DocInputBorrowed<'_>],
    raw_buf: &mut Vec<u8>,
    comp_scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    pack_doc_block_borrowed(slice, raw_buf);
    compress_raw_block_into(packer, raw_buf, comp_scratch, out);
}

/// One column of a block, empty in the slots that are not in `live`.
fn read_col_strings(raw: &[u8], c: &mut usize, live: &[bool]) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(live.len());
    for &live in live {
        if *c >= raw.len() {
            return None;
        }
        let slen = read_varint(raw, c) as usize;
        let bytes = raw.get(*c..*c + slen)?;
        *c += slen;
        out.push(if live { String::from_utf8_lossy(bytes).into_owned() } else { String::new() });
    }
    Some(out)
}

/// The documents of a block whose slot is `live`.
fn decode_docs_from_raw(
    raw: &[u8],
    base_doc: u32,
    seg: &MmapSegment,
    live: impl Fn(usize) -> bool,
) -> Option<Vec<DocInput>> {
    if raw.len() < 5 || (raw[0] & 0x80) == 0 {
        return None;
    }
    let count = (raw[0] & 0x7f) as usize;
    let live: Vec<bool> = (0..count).map(live).collect();
    let mut c = 5usize;
    let mut tenants = Vec::with_capacity(count);
    for _ in 0..count {
        tenants.push(read_varint(raw, &mut c));
    }
    let mut years = Vec::with_capacity(count);
    for _ in 0..count {
        years.push(read_varint(raw, &mut c));
    }
    let categories = read_col_strings(raw, &mut c, &live)?;
    let statuses = read_col_strings(raw, &mut c, &live)?;
    let titles = read_col_strings(raw, &mut c, &live)?;
    let codes = read_col_strings(raw, &mut c, &live)?;
    let bodies = read_col_strings(raw, &mut c, &live)?;
    let (mut keys, mut extras) = if c < raw.len() {
        (read_col_strings(raw, &mut c, &live)?, read_col_strings(raw, &mut c, &live)?)
    } else {
        (vec![String::new(); count], vec![String::new(); count])
    };

    let mut out = Vec::with_capacity(count);
    for ((((category, status), title), code), (i, body)) in categories
        .into_iter()
        .zip(statuses)
        .zip(titles)
        .zip(codes)
        .zip(bodies.into_iter().enumerate())
    {
        if !live[i] {
            continue;
        }
        out.push(DocInput {
            id: seg.external_id(base_doc + i as u32),
            tenant_id: tenants[i],
            category,
            status,
            year: years[i],
            code,
            title,
            body,
            key: std::mem::take(&mut keys[i]),
            extra: std::mem::take(&mut extras[i]),
        });
    }
    Some(out)
}

/// Zero-allocation O(1) column-jump lookup for one document's `body` inside a decompressed block.
fn borrow_body_from_raw(raw: &[u8], target_idx: usize) -> Option<&str> {
    if raw.len() < 5 || (raw[0] & 0x80) == 0 {
        return None;
    }
    let count = (raw[0] & 0x7f) as usize;
    if target_idx >= count {
        return None;
    }
    let mut c = u32::from_le_bytes(raw[1..5].try_into().ok()?) as usize;
    for i in 0..=target_idx {
        if c >= raw.len() {
            return None;
        }
        let blen = read_varint(raw, &mut c) as usize;
        if i == target_idx {
            return std::str::from_utf8(raw.get(c..c + blen)?).ok();
        }
        c += blen;
    }
    None
}

/// One document's string ID inside a decompressed block, empty when the block has none.
fn key_from_raw(raw: &[u8], target_idx: usize) -> Option<String> {
    if raw.len() < 5 || (raw[0] & 0x80) == 0 {
        return None;
    }
    let count = (raw[0] & 0x7f) as usize;
    if target_idx >= count {
        return None;
    }
    let mut c = u32::from_le_bytes(raw[1..5].try_into().ok()?) as usize;
    read_str_col_bytes_at(raw, &mut c, count, target_idx)?; // body
    if c == raw.len() {
        return Some(String::new());
    }
    let key = read_str_col_bytes_at(raw, &mut c, count, target_idx)?;
    Some(String::from_utf8_lossy(key).into_owned())
}

fn read_varint_col_at(raw: &[u8], c: &mut usize, count: usize, target_idx: usize) -> Option<u32> {
    let mut chosen = 0u32;
    for i in 0..count {
        if *c >= raw.len() {
            return None;
        }
        let v = read_varint(raw, c);
        if i == target_idx {
            chosen = v;
        }
    }
    Some(chosen)
}

fn read_str_col_bytes_at<'a>(
    raw: &'a [u8],
    c: &mut usize,
    count: usize,
    target_idx: usize,
) -> Option<&'a [u8]> {
    let mut chosen = None;
    for i in 0..count {
        if *c >= raw.len() {
            return None;
        }
        let slen = read_varint(raw, c) as usize;
        let bytes = raw.get(*c..*c + slen)?;
        *c += slen;
        if i == target_idx {
            chosen = Some(bytes);
        }
    }
    chosen
}

/// Zero-allocation lookup for `(title, code)` inside an already-decompressed columnar block, used
/// only when a query hit had no match in `body` so snippet highlighting falls back to title/code.
fn borrow_title_and_code_from_raw(raw: &[u8], target_idx: usize) -> Option<(&str, &str)> {
    if raw.len() < 5 || (raw[0] & 0x80) == 0 {
        return None;
    }
    let count = (raw[0] & 0x7f) as usize;
    if target_idx >= count {
        return None;
    }
    let mut c = 5usize;
    let _ = read_varint_col_at(raw, &mut c, count, target_idx)?; // tenant_id
    let _ = read_varint_col_at(raw, &mut c, count, target_idx)?; // year
    let _ = read_str_col_bytes_at(raw, &mut c, count, target_idx)?; // category
    let _ = read_str_col_bytes_at(raw, &mut c, count, target_idx)?; // status
    let title = std::str::from_utf8(read_str_col_bytes_at(raw, &mut c, count, target_idx)?).ok()?;
    let code = std::str::from_utf8(read_str_col_bytes_at(raw, &mut c, count, target_idx)?).ok()?;
    Some((title, code))
}

/// Decodes only the single `target_idx` document inside a columnar docstore block (avoids
/// allocating 75 unnecessary `String`s for the other 15 documents in the block).
fn decode_single_doc_from_raw(raw: &[u8], target_idx: usize, ext_id: u64) -> Option<DocInput> {
    if raw.len() < 5 || (raw[0] & 0x80) == 0 {
        return None;
    }
    let count = (raw[0] & 0x7f) as usize;
    if target_idx >= count {
        return None;
    }
    let mut c = 5usize;
    let tenant_id = read_varint_col_at(raw, &mut c, count, target_idx)?;
    let year = read_varint_col_at(raw, &mut c, count, target_idx)?;
    let col_str = |c: &mut usize| -> Option<String> {
        Some(
            String::from_utf8_lossy(read_str_col_bytes_at(raw, c, count, target_idx)?).into_owned(),
        )
    };
    let category = col_str(&mut c)?;
    let status = col_str(&mut c)?;
    let title = col_str(&mut c)?;
    let code = col_str(&mut c)?;
    let body = col_str(&mut c)?;
    let (key, extra) = if c < raw.len() {
        (col_str(&mut c)?, col_str(&mut c)?)
    } else {
        (String::new(), String::new())
    };
    Some(DocInput { id: ext_id, tenant_id, category, status, year, code, title, body, key, extra })
}

fn write_docstore_index(path: &Path, blocks: &[(u64, u32)]) -> io::Result<()> {
    let end_off = blocks.last().map_or(0u64, |&(off, len)| off + u64::from(len));
    if u32::try_from(end_off).is_ok() {
        let mut out = Vec::with_capacity(8 + (blocks.len() + 1) * 4);
        out.extend_from_slice(&DOCSTORE_IDX_V2_MAGIC.to_le_bytes());
        out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
        for &(off, _) in blocks {
            out.extend_from_slice(&(off as u32).to_le_bytes());
        }
        out.extend_from_slice(&(end_off as u32).to_le_bytes());
        return fs::write(path, &out);
    }
    let mut out = Vec::with_capacity(8 + (blocks.len() + 1) * 8);
    out.extend_from_slice(&DOCSTORE_IDX_V2_U64_MAGIC.to_le_bytes());
    out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
    for &(off, _) in blocks {
        out.extend_from_slice(&off.to_le_bytes());
    }
    out.extend_from_slice(&end_off.to_le_bytes());
    fs::write(path, &out)
}

trait RoaringKey: Eq + Hash + Sized {
    fn write_key(&self, buf: &mut Vec<u8>);
    fn read_key(buf: &[u8], cur: &mut usize) -> io::Result<Self>;
}

fn read_u32_checked(buf: &[u8], cur: &mut usize) -> io::Result<u32> {
    let slice = buf
        .get(*cur..*cur + 4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "roaring truncated"))?;
    *cur += 4;
    Ok(u32::from_le_bytes(slice.try_into().unwrap()))
}

impl RoaringKey for u32 {
    fn write_key(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(&self.to_le_bytes());
    }
    fn read_key(buf: &[u8], cur: &mut usize) -> io::Result<Self> {
        read_u32_checked(buf, cur)
    }
}

impl RoaringKey for String {
    fn write_key(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(&(self.len() as u32).to_le_bytes());
        buf.extend_from_slice(self.as_bytes());
    }
    fn read_key(buf: &[u8], cur: &mut usize) -> io::Result<Self> {
        let klen = read_u32_checked(buf, cur)? as usize;
        let slice = buf
            .get(*cur..*cur + klen)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "roaring key truncated"))?;
        *cur += klen;
        Ok(Self::from_utf8_lossy(slice).into_owned())
    }
}

fn write_roaring_map<K: RoaringKey>(
    buf: &mut Vec<u8>,
    map: &mut FxHashMap<K, RoaringBitmap>,
) -> io::Result<()> {
    buf.extend_from_slice(&(map.len() as u32).to_le_bytes());
    for (k, bm) in map.iter_mut() {
        bm.optimize();
        k.write_key(buf);
        let sz = bm.serialized_size() as u32;
        buf.extend_from_slice(&sz.to_le_bytes());
        bm.serialize_into(&mut *buf)?;
    }
    Ok(())
}

fn read_roaring_map<K: RoaringKey>(
    buf: &[u8],
    cur: &mut usize,
) -> io::Result<FxHashMap<K, RoaringBitmap>> {
    let n = read_u32_checked(buf, cur)? as usize;
    let mut m = FxHashMap::with_capacity_and_hasher(n, FxBuildHasher);
    for _ in 0..n {
        let k = K::read_key(buf, cur)?;
        let sz = read_u32_checked(buf, cur)? as usize;
        let slice = buf.get(*cur..*cur + sz).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "roaring bitmap truncated")
        })?;
        let bm = RoaringBitmap::deserialize_from(slice)?;
        *cur += sz;
        m.insert(k, bm);
    }
    Ok(m)
}

const ROARING_ZSTD_MAGIC: u32 = 0x5452_4232; // "TRB2"

fn write_roaring_binary(
    path: &Path,
    tenants: &mut FxHashMap<u32, RoaringBitmap>,
    statuses: &mut FxHashMap<String, RoaringBitmap>,
    categories: &mut FxHashMap<String, RoaringBitmap>,
    years: &mut FxHashMap<u32, RoaringBitmap>,
) -> io::Result<()> {
    let mut raw = Vec::with_capacity(64 * 1024);
    write_roaring_map(&mut raw, tenants)?;
    write_roaring_map(&mut raw, statuses)?;
    write_roaring_map(&mut raw, categories)?;
    write_roaring_map(&mut raw, years)?;
    let comp = zstd::encode_all(raw.as_slice(), 3)?;
    let mut out = Vec::with_capacity(4 + comp.len());
    out.extend_from_slice(&ROARING_ZSTD_MAGIC.to_le_bytes());
    out.extend_from_slice(&comp);
    fs::write(path, &out)
}

/// Lazily loaded Roaring filter/facet bitmap maps decoded from `roaring.bin` on first use.
#[derive(Debug, Default)]
pub struct RoaringMaps {
    pub tenants: FxHashMap<u32, RoaringBitmap>,
    pub statuses: FxHashMap<String, RoaringBitmap>,
    pub categories: FxHashMap<String, RoaringBitmap>,
    pub years: FxHashMap<u32, RoaringBitmap>,
}

fn decode_roaring_slice(file_bytes: &[u8]) -> io::Result<RoaringMaps> {
    if file_bytes.len() < 4
        || u32::from_le_bytes(file_bytes[0..4].try_into().unwrap()) != ROARING_ZSTD_MAGIC
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad roaring.bin magic"));
    }
    let raw = zstd::decode_all(&file_bytes[4..])?;
    let mut c = 0usize;
    let tenants = read_roaring_map(&raw, &mut c)?;
    let statuses = read_roaring_map(&raw, &mut c)?;
    let categories = read_roaring_map(&raw, &mut c)?;
    let years = read_roaring_map(&raw, &mut c)?;
    Ok(RoaringMaps { tenants, statuses, categories, years })
}

/// How many sort keys a segment takes from its stored documents before it reads `roaring.bin` to
/// make `SortRuns`. That takes as long as some hundred keys, so a program that opens an index for
/// a few searches is better off without.
const KEYS_UNPACKED: u32 = 256;

/// Tenant, status and year of every document. Documents that have the same follow each other in a
/// segment, so this holds only the first document of each run, with the value.
struct SortRuns {
    tenants: Vec<(u32, u32)>,
    statuses: Vec<(u32, u64)>,
    years: Vec<(u32, u32)>,
}

impl SortRuns {
    /// `None` when there are so many runs that they would take over half a byte per document, or
    /// when a document has no value or more than one.
    fn new(maps: &RoaringMaps, docs: u32) -> Option<Self> {
        Some(Self {
            tenants: Self::runs(&maps.tenants, docs, |&t| t)?,
            statuses: Self::runs(&maps.statuses, docs, |s| pack_status_key(s))?,
            years: Self::runs(&maps.years, docs, |&y| y)?,
        })
    }

    fn runs<K, V>(
        map: &FxHashMap<K, RoaringBitmap>,
        docs: u32,
        value: impl Fn(&K) -> V,
    ) -> Option<Vec<(u32, V)>> {
        let most = docs as usize / 64 + 64;
        let mut found = Vec::new();
        for (k, bm) in map {
            let mut docs_of_k = bm.iter();
            while let Some(range) = docs_of_k.next_range() {
                if found.len() == most {
                    return None;
                }
                found.push((range, value(k)));
            }
        }
        found.sort_unstable_by_key(|(range, _)| *range.start());
        let mut next = 0;
        let mut runs = Vec::with_capacity(found.len());
        for (range, v) in found {
            if *range.start() != next {
                return None;
            }
            next = range.end() + 1;
            runs.push((*range.start(), v));
        }
        (next == docs).then_some(runs)
    }

    fn at<V: Copy>(runs: &[(u32, V)], doc: u32) -> V {
        runs[runs.partition_point(|&(first, _)| first <= doc) - 1].1
    }
}

struct MmapDocstoreIndex {
    mmap: Mmap,
    is_u64: bool,
    count: usize,
}

impl MmapDocstoreIndex {
    fn from_mmap(mmap: Mmap) -> io::Result<Self> {
        if mmap.len() < 8 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated docstore.idx"));
        }
        let magic = u32::from_le_bytes(mmap[0..4].try_into().unwrap());
        let count = u32::from_le_bytes(mmap[4..8].try_into().unwrap()) as usize;
        match magic {
            DOCSTORE_IDX_V2_MAGIC => {
                let expected = 8 + (count + 1) * 4;
                if mmap.len() < expected {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated docstore.idx v2",
                    ));
                }
                Ok(Self { mmap, is_u64: false, count })
            }
            DOCSTORE_IDX_V2_U64_MAGIC => {
                let expected = 8 + (count + 1) * 8;
                if mmap.len() < expected {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated docstore.idx v3",
                    ));
                }
                Ok(Self { mmap, is_u64: true, count })
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "bad docstore.idx magic")),
        }
    }

    #[inline]
    fn get(&self, block_idx: usize) -> Option<(u64, u32)> {
        if block_idx >= self.count {
            return None;
        }
        if self.is_u64 {
            let p = 8 + block_idx * 8;
            let s = u64::from_le_bytes(self.mmap[p..p + 8].try_into().unwrap());
            let e = u64::from_le_bytes(self.mmap[p + 8..p + 16].try_into().unwrap());
            Some((s, (e - s) as u32))
        } else {
            let p = 8 + block_idx * 4;
            let s = u32::from_le_bytes(self.mmap[p..p + 4].try_into().unwrap());
            let e = u32::from_le_bytes(self.mmap[p + 4..p + 8].try_into().unwrap());
            Some((u64::from(s), e - s))
        }
    }
}

struct FilterMapCache {
    map: FxHashMap<Arc<FilterSpec>, (CachedFilter, usize)>,
    order: VecDeque<Arc<FilterSpec>>,
    total_bytes: usize,
}

fn filter_spec_approx_bytes(f: &FilterSpec) -> usize {
    let mut b = std::mem::size_of::<FilterSpec>() + 64;
    if let Some(ref s) = f.status {
        b += s.len();
    }
    if let Some(ref c) = f.category {
        b += c.len();
    }
    if let Some(ref v) = f.tenant_ids {
        b += v.len() * std::mem::size_of::<u32>();
    }
    for v in [&f.statuses, &f.exclude_statuses, &f.categories, &f.exclude_categories]
        .into_iter()
        .flatten()
    {
        b += v.len() * std::mem::size_of::<String>();
        for s in v {
            b += s.len();
        }
    }
    b
}

fn canonicalize_filter_key(filter: &FilterSpec) -> Cow<'_, FilterSpec> {
    let needs_u32 = filter.tenant_ids.as_ref().is_some_and(|v| !v.is_sorted());
    let needs_str = [
        &filter.statuses,
        &filter.exclude_statuses,
        &filter.categories,
        &filter.exclude_categories,
    ]
    .into_iter()
    .any(|opt| opt.as_ref().is_some_and(|v| !v.is_sorted()));
    if !needs_u32 && !needs_str {
        return Cow::Borrowed(filter);
    }
    let mut c = filter.clone();
    if let Some(ref mut v) = c.tenant_ids {
        v.sort_unstable();
        v.dedup();
    }
    for v in
        [&mut c.statuses, &mut c.exclude_statuses, &mut c.categories, &mut c.exclude_categories]
            .into_iter()
            .flatten()
    {
        v.sort_unstable();
        v.dedup();
    }
    Cow::Owned(c)
}

/// Immutable memory-mapped TalonSearch segment (Segment Format v2.2).
pub struct MmapSegment {
    seg_id: u64,
    pub meta: SegmentMeta,
    pub postings_mmap: Mmap,
    pub positions_mmap: Mmap,
    pub title_postings_mmap: Mmap,
    pub title_positions_mmap: Mmap,
    pub docstore_mmap: Mmap,
    pub docids_mmap: Mmap,
    docids_mode: u8,
    docids_monotonic: bool,
    docids_perm_offset: Option<usize>,
    pub min_ext_id: u64,
    pub max_ext_id: u64,
    /// Lazily constructed sorted permutation (`4 B/doc`, 0 disk) for O(log N) reverse lookup on
    /// clustered (non-monotonic) segments. Never allocated for read-only search queries.
    ext_id_perm: OnceLock<Vec<u32>>,
    pub dict: TermDict,
    infix_file: Mutex<File>,
    infix_lazy: OnceLock<InfixDict>,
    /// For each letter from a to z, the words that start with it.
    words_from: [OnceLock<Box<FrontCodedStrings>>; 26],
    roaring_mmap: Mmap,
    roaring_lazy: OnceLock<RoaringMaps>,
    sort_runs: OnceLock<Option<SortRuns>>,
    /// How many sort keys came from stored documents while `sort_runs` was not made.
    keys_unpacked: AtomicU32,
    docstore_idx: MmapDocstoreIndex,
    docstore_dict_mmap: Option<Mmap>,
    docstore_ddict_lazy: OnceLock<Option<UnpackDict>>,
    filter_cache: RwLock<FilterMapCache>,
}

impl fmt::Debug for MmapSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MmapSegment").field("meta", &self.meta).finish_non_exhaustive()
    }
}

/// Stands in for the words of a segment that cannot be read.
static NO_WORDS: LazyLock<InfixDict> = LazyLock::new(InfixDict::empty);

impl MmapSegment {
    pub fn open(index_dir: &Path) -> io::Result<Self> {
        let meta: SegmentMeta = serde_json::from_slice(&fs::read(index_dir.join("meta.json"))?)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        #[expect(unsafe_code, reason = "read-only mmap of immutable segment files")]
        let (
            postings_mmap,
            positions_mmap,
            title_postings_mmap,
            title_positions_mmap,
            docstore_mmap,
            docids_mmap,
        ) = unsafe {
            (
                Mmap::map(&File::open(index_dir.join("postings.bin"))?)?,
                Mmap::map(&File::open(index_dir.join("positions.bin"))?)?,
                Mmap::map(&File::open(index_dir.join("title_postings.bin"))?)?,
                Mmap::map(&File::open(index_dir.join("title_positions.bin"))?)?,
                Mmap::map(&File::open(index_dir.join("docstore.bin"))?)?,
                Mmap::map(&File::open(index_dir.join("docids.bin"))?)?,
            )
        };
        #[cfg(unix)]
        {
            let _ = postings_mmap.advise(Advice::Random);
            let _ = positions_mmap.advise(Advice::Random);
            let _ = title_postings_mmap.advise(Advice::Random);
            let _ = title_positions_mmap.advise(Advice::Random);
            let _ = docstore_mmap.advise(Advice::Random);
            let _ = docids_mmap.advise(Advice::Random);
        }

        if docids_mmap.len() < DOCID_FILE_HDR
            || u32::from_le_bytes(docids_mmap[0..4].try_into().unwrap()) != DOCID_MAGIC
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad docids.bin magic"));
        }
        let docids_count = u32::from_le_bytes(docids_mmap[4..8].try_into().unwrap()) as usize;
        let docids_mode = docids_mmap[8];
        let docids_monotonic = docids_mmap[9] != 0;
        let docids_has_perm = docids_mmap[10] != 0;
        let min_ext_id = u64::from_le_bytes(docids_mmap[12..20].try_into().unwrap());
        let max_ext_id = u64::from_le_bytes(docids_mmap[20..28].try_into().unwrap());
        let needed_docids_len = match docids_mode {
            DOCID_MODE_CONSECUTIVE => DOCID_FILE_HDR,
            DOCID_MODE_U32_OFFSET => DOCID_FILE_HDR + docids_count * 4,
            DOCID_MODE_RAW_U64 => DOCID_FILE_HDR + docids_count * 8,
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "bad docids.bin mode")),
        };
        if docids_mmap.len() < needed_docids_len || docids_count != meta.doc_count as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated docids.bin"));
        }
        let docids_perm_offset = if docids_has_perm {
            let perm_end = docids_count
                .checked_mul(4)
                .and_then(|n| needed_docids_len.checked_add(n))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "docids.bin perm overflow")
                })?;
            if docids_mmap.len() < perm_end {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated docids.bin perm",
                ));
            }
            Some(needed_docids_len)
        } else {
            None
        };

        let dict = TermDict::open_file(&File::open(index_dir.join("dict.zst"))?)?;
        // Keep open fds / mmaps for lazy files so live readers survive compaction unlinking old dirs.
        let infix_file = Mutex::new(File::open(index_dir.join("infix.zst"))?);
        #[expect(unsafe_code, reason = "read-only mmap of immutable segment metadata files")]
        let (roaring_mmap, docstore_idx_mmap, docstore_dict_mmap) = unsafe {
            let rm = Mmap::map(&File::open(index_dir.join("roaring.bin"))?)?;
            let dim = Mmap::map(&File::open(index_dir.join("docstore.idx"))?)?;
            let ddm = match File::open(index_dir.join("docstore.dict")) {
                Ok(f) if f.metadata().is_ok_and(|m| m.len() > 0) => Some(Mmap::map(&f)?),
                Ok(_) => None,
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            (rm, dim, ddm)
        };
        if roaring_mmap.len() < 4
            || u32::from_le_bytes(roaring_mmap[0..4].try_into().unwrap()) != ROARING_ZSTD_MAGIC
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad roaring.bin magic"));
        }
        let docstore_idx = MmapDocstoreIndex::from_mmap(docstore_idx_mmap)?;

        Ok(Self {
            seg_id: NEXT_SEGMENT_ID.fetch_add(1, Ordering::Relaxed),
            meta,
            postings_mmap,
            positions_mmap,
            title_postings_mmap,
            title_positions_mmap,
            docstore_mmap,
            docids_mmap,
            docids_mode,
            docids_monotonic,
            docids_perm_offset,
            min_ext_id,
            max_ext_id,
            ext_id_perm: OnceLock::new(),
            dict,
            infix_file,
            infix_lazy: OnceLock::new(),
            words_from: Default::default(),
            roaring_mmap,
            roaring_lazy: OnceLock::new(),
            sort_runs: OnceLock::new(),
            keys_unpacked: AtomicU32::new(0),
            docstore_idx,
            docstore_dict_mmap,
            docstore_ddict_lazy: OnceLock::new(),
            filter_cache: RwLock::new(FilterMapCache {
                map: FxHashMap::default(),
                order: VecDeque::with_capacity(FILTER_CACHE_CAP),
                total_bytes: 0,
            }),
        })
    }

    /// Lazily decodes `roaring.bin` on first filtered, faceted, or year-sorted query (0 ms / 0 B
    /// overhead on unfiltered cold CLI queries).
    #[inline]
    pub fn roaring(&self) -> &RoaringMaps {
        self.roaring_lazy.get_or_init(|| {
            decode_roaring_slice(&self.roaring_mmap).unwrap_or_else(|err| {
                eprintln!("talonsearch: failed to decode roaring.bin: {err}");
                RoaringMaps::default()
            })
        })
    }

    /// The year of a document, for a search that sorts by it and so needs the bitmaps anyway.
    pub(crate) fn year(&self, internal_doc: u32) -> u32 {
        let maps = self.roaring();
        let runs = self.sort_runs.get_or_init(|| SortRuns::new(maps, self.meta.doc_count));
        if let Some(runs) = runs {
            return SortRuns::at(&runs.years, internal_doc);
        }
        let year = maps.years.iter().find(|(_, docs)| docs.contains(internal_doc));
        year.map_or(0, |(&y, _)| y)
    }

    /// Where a document goes among those with equal scores.
    pub(crate) fn canonical_key(&self, internal_doc: u32) -> Option<CanonicalKey> {
        let docs = self.meta.doc_count;
        let runs = match (self.sort_runs.get(), self.roaring_lazy.get()) {
            (Some(runs), _) => runs.as_ref(),
            (None, Some(maps)) => self.sort_runs.get_or_init(|| SortRuns::new(maps, docs)).as_ref(),
            (None, None) if self.keys_unpacked.fetch_add(1, Ordering::Relaxed) < KEYS_UNPACKED => {
                None
            }
            // The runs do not need the bitmaps to stay in memory.
            (None, None) => self
                .sort_runs
                .get_or_init(|| {
                    SortRuns::new(&decode_roaring_slice(&self.roaring_mmap).ok()?, docs)
                })
                .as_ref(),
        };
        let Some(runs) = runs else {
            return self.get_doc_by_internal_id(internal_doc).map(|d| canonical_key(&d));
        };
        Some((
            SortRuns::at(&runs.tenants, internal_doc),
            SortRuns::at(&runs.statuses, internal_doc),
            u32::MAX - SortRuns::at(&runs.years, internal_doc),
            self.external_id(internal_doc),
        ))
    }

    #[inline]
    fn docstore_ddict(&self) -> Option<&UnpackDict> {
        self.docstore_ddict_lazy
            .get_or_init(|| self.docstore_dict_mmap.as_ref().map(|m| UnpackDict::new(&m[..])))
            .as_ref()
    }

    /// Looks up a previously resolved filter in this segment's O(1) read-shared bounded cache.
    #[inline]
    pub fn get_cached_filter(&self, filter: &FilterSpec) -> Option<CachedFilter> {
        let key = canonicalize_filter_key(filter);
        self.filter_cache.read().map.get(key.as_ref()).map(|(v, _)| v.clone())
    }

    /// Inserts a resolved filter into this segment's entry- and byte-bounded FIFO cache.
    pub fn put_cached_filter(&self, filter: FilterSpec, entry: CachedFilter) {
        let key_cow = canonicalize_filter_key(&filter);
        let key_bytes = filter_spec_approx_bytes(key_cow.as_ref());
        let val_bytes = match &entry {
            CachedFilter::Empty | CachedFilter::Range(_, _) => 0,
            CachedFilter::Bitmap(bm) | CachedFilter::Exclude(bm) => bm.serialized_size(),
        };
        let approx_bytes = key_bytes.saturating_add(val_bytes);
        if approx_bytes > FILTER_CACHE_MAX_BYTES / 4 {
            return;
        }
        let key = Arc::new(key_cow.into_owned());
        let mut guard = self.filter_cache.write();
        if guard.map.contains_key(&key) {
            return;
        }
        while !guard.order.is_empty()
            && (guard.map.len() >= FILTER_CACHE_CAP
                || guard.total_bytes + approx_bytes > FILTER_CACHE_MAX_BYTES)
        {
            if let Some(old_key) = guard.order.pop_front() {
                if let Some((_, evicted)) = guard.map.remove(&old_key) {
                    guard.total_bytes = guard.total_bytes.saturating_sub(evicted);
                }
            }
        }
        guard.total_bytes += approx_bytes;
        guard.order.push_back(Arc::clone(&key));
        guard.map.insert(key, (entry, approx_bytes));
    }

    #[inline]
    pub const fn docids_monotonic(&self) -> bool {
        self.docids_monotonic
    }

    #[inline]
    pub fn ext_id_perm_if_loaded(&self) -> Option<&[u32]> {
        self.ext_id_perm.get().map(Vec::as_slice)
    }

    #[inline]
    pub const fn has_mmap_ext_id_perm(&self) -> bool {
        self.docids_perm_offset.is_some()
    }

    #[inline]
    pub fn mmap_ext_id_perm_at(&self, rank: usize) -> u32 {
        let base = self.docids_perm_offset.unwrap();
        let p = base + rank * 4;
        u32::from_le_bytes(self.docids_mmap[p..p + 4].try_into().unwrap())
    }

    #[inline]
    pub fn may_contain_ext_id(&self, id: u64) -> bool {
        self.meta.doc_count > 0 && id >= self.min_ext_id && id <= self.max_ext_id
    }

    /// What `read` makes of `infix.zst`, once for all threads. After an error the next call tries
    /// again, since a disk can recover and an empty list would hide documents.
    fn load_words<'a, T>(
        &self,
        kept: &'a OnceLock<T>,
        read: impl FnOnce(&File) -> io::Result<T>,
    ) -> Option<&'a T> {
        if kept.get().is_none() {
            // All readers share the position in the file.
            let file = self.infix_file.lock();
            if kept.get().is_none() {
                match (&*file).seek(SeekFrom::Start(0)).and_then(|_| read(&file)) {
                    Ok(words) => {
                        let _ = kept.set(words);
                    }
                    Err(e) => eprintln!(
                        "talonsearch: failed to load infix.zst for segment {}: {e}",
                        self.seg_id
                    ),
                }
            }
        }
        kept.get()
    }

    /// The words that start with `letter`, from a to z, and a few that do not. Without the rest of
    /// `infix.zst`, which can be a hundred times as large.
    pub(crate) fn words_from(&self, letter: u8) -> &FrontCodedStrings {
        let kept = &self.words_from[usize::from(letter - b'a')];
        let read = |file: &File| InfixDict::read_words_from(file, letter).map(Box::new);
        self.load_words(kept, read).map_or(&NO_WORDS.surfaces, |words| &**words)
    }

    /// Lazily streams `infix.zst` on the first prefix, infix or fuzzy query via open fd.
    #[inline]
    pub fn infix(&self) -> &InfixDict {
        if let Some(words) = self.infix_lazy.get() {
            return words;
        }
        self.load_words(&self.infix_lazy, |file| InfixDict::deserialize_zstd_reader(file))
            .unwrap_or(&NO_WORDS)
    }

    /// O(1) (~1 ns) external ID lookup directly from mmap with zero decompression.
    #[inline]
    pub fn external_id(&self, internal_doc: u32) -> u64 {
        match self.docids_mode {
            DOCID_MODE_CONSECUTIVE => self.min_ext_id.wrapping_add(u64::from(internal_doc)),
            DOCID_MODE_U32_OFFSET => {
                let p = DOCID_FILE_HDR + (internal_doc as usize) * 4;
                let rel = u32::from_le_bytes(self.docids_mmap[p..p + 4].try_into().unwrap());
                self.min_ext_id + u64::from(rel)
            }
            _ => {
                let p = DOCID_FILE_HDR + (internal_doc as usize) * 8;
                u64::from_le_bytes(self.docids_mmap[p..p + 8].try_into().unwrap())
            }
        }
    }

    /// The documents in the order of their IDs, for a segment that does not store that order.
    fn sorted_perm(&self) -> &[u32] {
        self.ext_id_perm.get_or_init(|| {
            let mut p: Vec<u32> = (0..self.meta.doc_count).collect();
            p.sort_unstable_by_key(|&internal| self.external_id(internal));
            p
        })
    }

    /// Finds many IDs at once. `ids` ascend, each with a number of the caller's; `found` gets that
    /// number and the document. Reads this segment's IDs in order when that takes fewer steps than
    /// a search for each.
    pub fn find_sorted(&self, ids: &[(u64, u32)], mut found: impl FnMut(u32, u32)) {
        let n = self.meta.doc_count as usize;
        if n == 0 {
            return;
        }
        let from = ids.partition_point(|&(id, _)| id < self.min_ext_id);
        let to = ids.partition_point(|&(id, _)| id <= self.max_ext_id);
        let ids = &ids[from..to];
        if self.docids_mode == DOCID_MODE_CONSECUTIVE || ids.len() < n / 16 {
            for &(id, caller) in ids {
                if let Some(internal) = self.find_internal_id_by_ext_id(id) {
                    found(caller, internal);
                }
            }
            return;
        }
        let perm = (!self.docids_monotonic && self.docids_perm_offset.is_none())
            .then(|| self.sorted_perm());
        let at = |rank: usize| {
            let internal = match perm {
                Some(p) => p[rank],
                None if self.docids_monotonic => rank as u32,
                None => self.mmap_ext_id_perm_at(rank),
            };
            (self.external_id(internal), internal)
        };
        let mut rank = 0;
        let (mut here, mut internal) = at(0);
        for &(id, caller) in ids {
            while here < id {
                rank += 1;
                if rank == n {
                    return;
                }
                (here, internal) = at(rank);
            }
            if here == id {
                found(caller, internal);
            }
        }
    }

    /// Resolves an external `u64` ID to its L1 internal doc ordinal in O(1) when consecutive or
    /// O(log N) via direct binary search (monotonic) / lazy 4 B/doc sorted permutation (clustered).
    pub fn find_internal_id_by_ext_id(&self, ext_id: u64) -> Option<u32> {
        if !self.may_contain_ext_id(ext_id) {
            return None;
        }
        if self.docids_mode == DOCID_MODE_CONSECUTIVE {
            let off = ext_id - self.min_ext_id;
            return (off < u64::from(self.meta.doc_count)).then_some(off as u32);
        }
        let n = self.meta.doc_count as usize;
        if self.docids_monotonic {
            let mut lo = 0usize;
            let mut hi = n;
            while lo < hi {
                let mid = lo + ((hi - lo) >> 1);
                let v = self.external_id(mid as u32);
                match v.cmp(&ext_id) {
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                    std::cmp::Ordering::Equal => return Some(mid as u32),
                }
            }
            return None;
        }
        if let Some(perm_base) = self.docids_perm_offset {
            let mut lo = 0usize;
            let mut hi = n;
            while lo < hi {
                let mid = lo + ((hi - lo) >> 1);
                let p = perm_base + mid * 4;
                let internal = u32::from_le_bytes(self.docids_mmap[p..p + 4].try_into().unwrap());
                let v = self.external_id(internal);
                match v.cmp(&ext_id) {
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                    std::cmp::Ordering::Equal => return Some(internal),
                }
            }
            return None;
        }
        let perm = self.sorted_perm();
        perm.binary_search_by_key(&ext_id, |&internal| self.external_id(internal))
            .ok()
            .map(|idx| perm[idx])
    }

    /// Number of compressed blocks in `docstore.bin`.
    #[inline]
    pub const fn docstore_block_count(&self) -> usize {
        self.docstore_idx.count
    }

    /// Number of docs per docstore Zstd block in this segment.
    #[inline]
    pub const fn docstore_block_size(&self) -> usize {
        let bs = self.meta.docstore_block_size as usize;
        if bs == 0 {
            DOC_STORE_BLOCK_SIZE
        } else {
            bs
        }
    }

    /// Resolves the compact title-only `TermMeta` for `(tid, full_meta)`, returning `None` if the
    /// term never occurs in `title`.
    #[inline]
    pub fn resolve_title_meta(&self, tid: u32, full_meta: TermMeta) -> Option<TermMeta> {
        if full_meta.is_pulsed() {
            ((full_meta.pulsed_tf() & 2) != 0).then_some(full_meta)
        } else {
            self.dict.lookup_title_meta(tid)
        }
    }

    /// Fetches a stored document in L1 by internal doc ordinal (decoding only the target slot).
    pub fn get_doc_by_internal_id(&self, internal_doc: u32) -> Option<DocInput> {
        let bs = self.docstore_block_size();
        let doc_idx = internal_doc as usize;
        let block_idx = doc_idx / bs;
        let slot = doc_idx % bs;
        let ext_id = self.external_id(internal_doc);
        self.with_docstore_block_raw(block_idx, |raw| decode_single_doc_from_raw(raw, slot, ext_id))
    }

    /// The caller's string ID of a document, without reading the rest of it.
    pub fn key_by_internal_id(&self, internal_doc: u32) -> Option<String> {
        let bs = self.docstore_block_size();
        let doc_idx = internal_doc as usize;
        self.with_docstore_block_raw(doc_idx / bs, |raw| key_from_raw(raw, doc_idx % bs))
    }

    fn with_docstore_block_raw<R>(
        &self,
        block_idx: usize,
        f: impl FnOnce(&[u8]) -> Option<R>,
    ) -> Option<R> {
        let (off, len) = self.docstore_idx.get(block_idx)?;
        let comp = &self.docstore_mmap[off as usize..off as usize + len as usize];
        let seg_id = self.seg_id;
        DOC_DECODE_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            let is_there = (cache.seg_id == seg_id && cache.block_idx == block_idx)
                || zstd_decompress_into(comp, self.docstore_ddict(), &mut cache.raw);
            cache.seg_id = seg_id;
            cache.block_idx = if is_there { block_idx } else { usize::MAX };
            let found = if is_there { f(&cache.raw) } else { None };
            if cache.raw.capacity() > KEPT_ROOM {
                (cache.raw, cache.block_idx) = (Buffer::default(), usize::MAX);
            }
            found
        })
    }

    /// The documents of a block whose place in it is `live`.
    fn decode_stored_block(
        &self,
        block_idx: usize,
        live: impl Fn(usize) -> bool,
    ) -> Option<Vec<DocInput>> {
        let base_doc = (block_idx * self.docstore_block_size()) as u32;
        self.with_docstore_block_raw(block_idx, |raw| {
            decode_docs_from_raw(raw, base_doc, self, live)
        })
    }

    /// Zero-allocation snippet helper: tries `try_body(body)` in O(1) first; only when `body`
    /// contains no match (a title/code-only hit) does it borrow `(title, code)` from the same
    /// cached decompressed block without re-decompressing.
    pub fn fetch_stored_snippet_with<R>(
        &self,
        internal_doc: u32,
        try_body: impl FnOnce(&str) -> Option<R>,
        fallback_tc: impl FnOnce(&str, &str, &str) -> R,
    ) -> Option<R> {
        let bs = self.docstore_block_size();
        let block_idx = (internal_doc as usize) / bs;
        let offset_in_block = (internal_doc as usize) % bs;
        self.with_docstore_block_raw(block_idx, |raw| {
            let body = borrow_body_from_raw(raw, offset_in_block)?;
            if let Some(res) = try_body(body) {
                return Some(res);
            }
            let (title, code) =
                borrow_title_and_code_from_raw(raw, offset_in_block).unwrap_or(("", ""));
            Some(fallback_tc(title, code, body))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_segment_from_docs, MmapSegment, PackedPostings, DOC_DECODE_CACHE, KEPT_ROOM,
    };
    use crate::{DocInput, IndexSchema};
    use std::path::PathBuf;
    use std::sync::Barrier;

    /// A segment with 30,000 words, in a folder of its own.
    fn segment_with_many_words(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("talon_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut seed = 1u64;
        let mut letter = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            char::from(b'a' + ((seed >> 33) % 26) as u8)
        };
        let mut word = || (0..10).map(|_| letter()).collect::<String>();
        let doc = |id| DocInput {
            id,
            body: (0..1000).map(|_| word()).collect::<Vec<_>>().join(" "),
            ..DocInput::default()
        };
        let docs: Vec<DocInput> = (1..=30).map(doc).collect();
        build_segment_from_docs(&docs, &dir, &IndexSchema::default(), 1).unwrap();
        let words = dir.join("infix.zst");
        assert!(std::fs::metadata(&words).unwrap().len() > 2 * 64 * 1024);
        (dir, words)
    }

    #[test]
    fn threads_that_load_words_at_the_same_time_all_get_them() {
        let (dir, _) = segment_with_many_words("words_at_once");
        // None stands for all words.
        let load = |seg: &MmapSegment, letter: Option<u8>| {
            let words = letter.map_or_else(|| &seg.infix().surfaces, |l| seg.words_from(l));
            (words.count, words.data.clone())
        };
        let wanted: Vec<Option<u8>> =
            (0..12).map(|i| (i % 3 != 0).then_some(b'a' + 2 * i as u8)).collect();
        let alone: Vec<_> =
            wanted.iter().map(|&l| load(&MmapSegment::open(&dir).unwrap(), l)).collect();
        assert!(alone.iter().all(|(count, _)| *count > 500));
        for round in 0..20 {
            let cold = MmapSegment::open(&dir).unwrap();
            let start = Barrier::new(wanted.len());
            let together: Vec<_> = std::thread::scope(|s| {
                let run = |&letter| {
                    let (start, cold) = (&start, &cold);
                    s.spawn(move || {
                        start.wait();
                        load(cold, letter)
                    })
                };
                let threads: Vec<_> = wanted.iter().map(run).collect();
                threads.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert!(together == alone, "round {round}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn words_that_could_not_be_read_are_read_again() {
        let (dir, words) = segment_with_many_words("words_again");
        let right = std::fs::read(&words).unwrap();
        let seg = MmapSegment::open(&dir).unwrap();
        std::fs::write(&words, b"broken").unwrap();
        assert_eq!((seg.infix().surfaces.count, seg.words_from(b'c').count), (0, 0));
        std::fs::write(&words, right).unwrap();
        assert!(seg.infix().surfaces.count > 20_000 && seg.words_from(b'c').count > 500);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn packed_postings_come_back_as_they_were() {
        let entry = |position: u32, field: u32| u64::from(position << 2 | field);
        let body = |n: u32| (0..n).map(|p| entry(p, 2)).collect::<Vec<_>>();
        let docs = [
            (0, vec![entry(0, 0)]),
            (1, vec![entry(3, 2)]),
            (2, vec![entry(0, 0), entry(0, 1), entry(0, 2), entry(40, 2), entry(1 << 29, 2)]),
            (300_000, (0..300).map(|p| entry(p, p % 2)).chain([entry(300, 0)]).collect()),
            (300_001, (0..300).map(|p| entry(p, 0)).collect()),
            (300_002, body(u32::from(u16::MAX))),
            (300_003, body(70_000)),
        ];
        let mut packed = PackedPostings::default();
        for (doc, entries) in &docs {
            packed.push(*doc, entries);
        }
        let mut positions = vec![7];
        let mut got = Vec::new();
        packed.unpack(&mut positions, |p| got.push(p));
        assert_eq!(got.len(), docs.len());
        for (p, (doc, entries)) in got.iter().zip(&docs) {
            let count = |field| entries.iter().filter(|&e| e & 3 == field).count();
            assert_eq!(p.local_doc, *doc);
            assert_eq!((usize::from(p.tf_title), usize::from(p.tf_code)), (count(0), count(1)));
            assert_eq!(usize::from(p.pos_len), entries.len().min(65_535));
            let start = p.pos_start as usize;
            let kept = &positions[start..start + usize::from(p.pos_len)];
            assert!(kept.iter().zip(entries).all(|(&k, &e)| u64::from(k) == e));
        }
    }

    #[test]
    fn no_thread_keeps_the_room_of_a_rare_large_block() {
        let dir = std::env::temp_dir().join(format!("talon_large_block_{}", std::process::id()));
        // The first of the two blocks unpacks to 5.6 MB.
        let body = |id: u64| format!("text {id} ").repeat(if id <= 8 { 100_000 } else { 1 });
        let docs: Vec<_> =
            (1..=16).map(|id| DocInput { id, body: body(id), ..Default::default() }).collect();
        build_segment_from_docs(&docs, &dir, &IndexSchema::default(), 1).unwrap();
        let segment = MmapSegment::open(&dir).unwrap();
        for id in [9, 1, 2, 10, 2, 16] {
            assert_eq!(segment.get_doc_by_internal_id(id - 1).unwrap(), docs[id as usize - 1]);
            assert!(DOC_DECODE_CACHE.with_borrow(|cache| cache.raw.capacity()) <= KEPT_ROOM);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
