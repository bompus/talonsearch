use crate::analyzer::{has_accents, Analyzer, WORD_RULES};
use crate::block_zstd::{Buffer, PackDict, Packer, UnpackDict, KEPT_ROOM};
use crate::checked::{is_damaged, whole, write_sums, Checked, Damaged, SegmentSums};
use crate::clock::Ticks;
use crate::codec::{
    pack_bm25f_tf, pack_bm25f_tf_3_norms, unpack_part, zstd_decompress_into, ListEncoder, B_BODY,
    B_CODE, B_TITLE,
};
use crate::dict::{build_dicts, SortedSpelling, TermDict, TermMeta};
use crate::doc::{deserialize_null_default, DocInput, FilterSpec};
use crate::forms::{NewForms, WordForms, MOST_NUMBERS};
use crate::infix::{InfixDict, HAS_ACCENTS, IN_HEADING, IN_TITLE_CODE};
use crate::keyed::{hash_of, KeyedMap, KeyedSet, KeyedState};
use crate::maintenance::with_own_threads;
use crate::mapping::{DocMapper, Places};
use crate::memtable::{canonical_key, key_without_fields, CanonicalKey};
use crate::own::file::{OwnFile, Places as OwnPlaces, Source};
use crate::own::segment::SortKeys;
use crate::own::{self, sort_key_of, Extras, SortKey, Table};
use crate::schema::IndexSchema;
use crate::source::Waves;
use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::{Deserialize, Serialize};
use std::borrow::{Borrow, Cow};
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs::{self, File};
use std::hash::{BuildHasher, Hash, Hasher};
use std::io::{self, BufRead, BufWriter, Read, Seek, Write};
use std::ops::{Deref, Range};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

mod merge_lists;
mod packed_lists;
mod stored;

pub(crate) use stored::Extra;
use stored::Rows;

use merge_lists::{MergeRoom, SegmentLists};
use packed_lists::PackedLists;

pub const DOC_STORE_BLOCK_SIZE: usize = 8;
/// Bytes of text from which the documents of a block are packed one by one, so that a small one is read
/// without its large neighbours.
const LARGE_BLOCK: usize = 1 << 20;
/// Starts a block of documents that are packed one by one, where another has the magic number of zstd.
/// Then come their number in one byte, the packed length of each and its checksum in four bytes each, and
/// the documents.
const ONE_BY_ONE_MAGIC: [u8; 4] = *b"TDS2";
/// The same without the checksums.
const ONE_BY_ONE_WITHOUT_SUMS: [u8; 4] = *b"TDS1";

/// Maximum live docs packed into one compacted segment wave (~256 MiB raw / ~400K docs).
/// Keeps compaction peak RAM strictly bounded at O(1 wave) even on 10M+ document indexes,
/// while compacting <= 400K-doc indexes into a single optimal segment.
pub const COMPACT_WAVE_MAX_DOCS: usize = 400_000;
/// So many places of documents need no look at how many are for the same ones.
const FEW_KEYS: usize = 16 * 1024;
const WAVE_TARGET_BYTES: usize = 256 * 1024 * 1024;
const TOMBSTONE_DELTA_LIMIT: usize = 256;

/// Copy-on-write per-segment tombstone set: an immutable base `RoaringBitmap` plus a small
/// sorted unique delta overlay (`<= 256` internal doc IDs). Turns sustained single-row live
/// overwrites/deletes from O(T²) full-bitmap clones into O(1) amortized writes with zero overhead
/// on clean segments (`delta.docs.is_empty()`).
#[derive(Debug, Clone)]
pub struct SegmentTombstones {
    base: Arc<RoaringBitmap>,
    delta: Arc<TombstoneDelta>,
    dirty: bool,
}

// Each change replaces the delta, even when the new IDs go into the base.
// Counts therefore belong to exactly one snapshot and its readers.
#[derive(Debug, Default)]
struct TombstoneDelta {
    docs: Vec<u32>,
    counts: [AtomicU64; 32],
}

impl Default for SegmentTombstones {
    fn default() -> Self {
        Self::empty()
    }
}

impl SegmentTombstones {
    pub fn empty() -> Self {
        Self { base: Arc::new(RoaringBitmap::new()), delta: Arc::default(), dirty: false }
    }

    pub fn from_bitmap(bm: RoaringBitmap) -> Self {
        Self { base: Arc::new(bm), delta: Arc::default(), dirty: false }
    }

    /// Zero-copy constructor from an existing shared `Arc<RoaringBitmap>` (e.g. cached pure
    /// `exclude_statuses` / `exclude_categories` bitmaps on clean segments).
    pub fn from_arc(base: Arc<RoaringBitmap>) -> Self {
        Self { base, delta: Arc::default(), dirty: false }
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
        if !self.delta.docs.is_empty() {
            combined.extend(self.delta.docs.iter().copied());
        }
        combined |= extra;
        Self { base: Arc::new(combined), delta: Arc::default(), dirty: self.dirty }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.base.is_empty() && self.delta.docs.is_empty()
    }

    #[inline]
    pub fn len(&self) -> u64 {
        self.base.len() + self.delta.docs.len() as u64
    }

    #[inline]
    pub fn contains(&self, doc: u32) -> bool {
        (!self.base.is_empty() && self.base.contains(doc))
            || (!self.delta.docs.is_empty() && self.delta.docs.binary_search(&doc).is_ok())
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
        if self.delta.docs.len() + fresh.len() <= TOMBSTONE_DELTA_LIMIT {
            let mut next_delta = Vec::with_capacity(self.delta.docs.len() + fresh.len());
            next_delta.extend_from_slice(&self.delta.docs);
            next_delta.extend_from_slice(&fresh);
            next_delta.sort_unstable();
            next_delta.dedup();
            Some(Self {
                base: Arc::clone(&self.base),
                delta: Arc::new(TombstoneDelta { docs: next_delta, ..TombstoneDelta::default() }),
                dirty: true,
            })
        } else {
            let mut merged = (*self.base).clone();
            merged.extend(self.delta.docs.iter().copied());
            merged.extend(fresh);
            Some(Self { base: Arc::new(merged), delta: Arc::default(), dirty: true })
        }
    }

    /// Materializes a single `RoaringBitmap` for durable persistence (zero-copy when `delta` is empty).
    pub fn to_roaring(&self) -> Cow<'_, RoaringBitmap> {
        if self.delta.docs.is_empty() {
            Cow::Borrowed(&self.base)
        } else {
            let mut bm = (*self.base).clone();
            bm.extend(self.delta.docs.iter().copied());
            Cow::Owned(bm)
        }
    }

    /// Visits all tombstoned internal doc IDs in strictly ascending order; stops if `f` returns `false`.
    pub fn for_each_sorted(&self, mut f: impl FnMut(u32) -> bool) {
        if self.delta.docs.is_empty() {
            for d in self.base.iter() {
                if !f(d) {
                    break;
                }
            }
            return;
        }
        if self.base.is_empty() {
            for &d in &self.delta.docs {
                if !f(d) {
                    break;
                }
            }
            return;
        }
        let mut bi = self.base.iter().peekable();
        let mut di = self.delta.docs.iter().copied().peekable();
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

    /// One slot per hash bucket. A collision replaces the old count. The term
    /// and count share an atomic word, so a reader always sees a matching pair.
    pub(crate) fn word_count(&self, term: u32, count: impl FnOnce() -> u64) -> u64 {
        let counts = &self.delta.counts;
        let slot = &counts[term as usize % counts.len()];
        let value = slot.load(Ordering::Relaxed);
        if value != 0 && (value >> 32) as u32 == term {
            return u64::from(value as u32);
        }
        let live = count();
        slot.store((u64::from(term) << 32) | live, Ordering::Relaxed);
        live
    }
}
const DOCID_MAGIC: u32 = 0x544C_4432; // "TLD2"
const DOCID_FILE_HDR: usize = 32;
const DOCID_MODE_CONSECUTIVE: u8 = 0;
const DOCID_MODE_U32_OFFSET: u8 = 1;
const DOCID_MODE_RAW_U64: u8 = 2;
/// Offsets from `min_ext_id` bitpacked at the span's width, and (when not monotonic) the
/// permutation bitpacked at `count - 1`'s width. Chosen only when smaller than mode 1.
const DOCID_MODE_PACKED: u8 = 3;

/// Bits needed for values `0..=span` (0 when `span == 0`).
fn docid_bits(span: u64) -> u32 {
    64 - span.leading_zeros()
}

/// Bytes of a packed stream: the bit stream rounded up to whole `u64` words, plus one
/// word, so an 8-byte window starting at any value's first byte stays inside the file.
fn packed_ids_len(count: usize, width: u32) -> usize {
    (count * width as usize).div_ceil(64) * 8 + 8
}

/// Writes `values` as a little-endian bit stream of `width`-bit fields.
fn write_packed<W: io::Write>(
    w: &mut W,
    values: impl Iterator<Item = u64>,
    width: u32,
) -> io::Result<()> {
    debug_assert!((1..64).contains(&width));
    let mask = (1u64 << width) - 1;
    let mut acc: u64 = 0;
    let mut nbits: u32 = 0;
    let mut written = 0usize;
    for v in values {
        acc |= (v & mask) << nbits;
        nbits += width;
        while nbits >= 8 {
            w.write_all(&[(acc & 0xff) as u8])?;
            written += 1;
            acc >>= 8;
            nbits -= 8;
        }
    }
    if nbits > 0 {
        w.write_all(&[acc as u8])?;
        written += 1;
    }
    while !written.is_multiple_of(8) {
        w.write_all(&[0])?;
        written += 1;
    }
    w.write_all(&[0; 8])?;
    Ok(())
}

/// Reads the `idx`-th `width`-bit little-endian packed value at `base`. Zero padding past
/// the end of `raw` keeps a damaged file from reading out of bounds. Callers who need
/// checksum verification read through `Checked::slice` first (see `packed_docid`).
#[inline]
fn read_packed(raw: &[u8], base: usize, width: u32, idx: usize) -> u64 {
    read_packed_bits(raw, base * 8 + idx * width as usize, width)
}

/// Reads one `width`-bit little-endian packed value starting at bit `bit` of `raw`.
#[inline]
fn read_packed_bits(raw: &[u8], bit: usize, width: u32) -> u64 {
    debug_assert!((1..64).contains(&width) || width == 0);
    if width == 0 {
        return 0;
    }
    let byte = bit >> 3;
    let mut buf = [0u8; 8];
    if byte < raw.len() {
        let avail = (raw.len() - byte).min(8);
        buf[..avail].copy_from_slice(&raw[byte..byte + avail]);
    }
    (u64::from_le_bytes(buf) >> (bit & 7)) & ((1u64 << width) - 1)
}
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

struct DocBlockCache {
    seg_id: u64,
    block_idx: usize,
    /// The document it has, in a block where they are packed one by one.
    alone: Option<usize>,
    raw: Buffer,
}

thread_local! {
    static DOC_DECODE_CACHE: RefCell<DocBlockCache> = RefCell::new(DocBlockCache {
        seg_id: 0,
        block_idx: usize::MAX,
        alone: None,
        raw: Buffer::with_capacity(32 * 1024),
    });
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentMeta {
    pub doc_count: u32,
    pub avgdl_title: f32,
    pub avgdl_code: f32,
    pub avgdl_body: f32,
    #[serde(default)]
    pub avgdl_heading: f32,
    pub unique_stems: u32,
    pub unique_surfaces: u32,
    pub docstore_block_size: u16,
    /// Size of the documents before compression.
    pub raw_bytes: u64,
    /// `WORD_RULES` of the program that built the segment. 0 when it did not say.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub word_rules: u32,
    /// Whether the segment was written with `sums.bin`, so that one without it is damaged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) has_sums: bool,
    /// How many own fields the segment has, which are in `fields.bin`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub own_fields: u32,
    /// Whether the segment says which spellings each document has (`forms`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub typed_words: bool,
    /// Zonemap: smallest `year` of the segment's documents. `None` when the segment does not say
    /// (empty, or written before format 12), and searches then never skip it on years.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year_min: Option<u32>,
    /// Zonemap: largest `year` of the segment's documents. `None` as for `year_min`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year_max: Option<u32>,
    /// Zonemap: first stem of the segment's dictionary, in dictionary order. Empty when the
    /// segment does not say, and term lookups then always run.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub first_term: String,
    /// Zonemap: last stem of the segment's dictionary. Empty as for `first_term`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_term: String,
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde passes a reference")]
const fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl SegmentMeta {
    /// Whether the segment is at least half of what a merge puts in one segment, so that merging
    /// it again gains little.
    pub(crate) const fn is_large(&self) -> bool {
        self.doc_count as usize >= COMPACT_WAVE_MAX_DOCS / 2
            || self.raw_bytes >= WAVE_TARGET_BYTES as u64 / 2
    }

    /// Average length of the title, code, body and heading.
    pub(crate) const fn avgdl(&self) -> [f32; 4] {
        [self.avgdl_title, self.avgdl_code, self.avgdl_body, self.avgdl_heading]
    }

    /// Whether no document of the segment can pass a `year` range filter: the range lies wholly
    /// below the segment's smallest year or wholly above its largest. False when the segment
    /// does not say (`None`), so a search then looks at it as before.
    pub(crate) fn years_disjoint(&self, min: Option<u32>, max: Option<u32>) -> bool {
        (min.is_some_and(|lo| self.year_max.is_some_and(|hi| hi < lo)))
            || (max.is_some_and(|hi| self.year_min.is_some_and(|lo| lo > hi)))
    }
}

#[derive(Clone, Copy, Default)]
struct ChunkPosting {
    local_doc: u32,
    pos_len: u32,
    tf_title: u32,
    tf_code: u32,
    tf_heading: u32,
}

impl ChunkPosting {
    #[inline]
    fn tf_body(self) -> u32 {
        self.pos_len - self.tf_title - self.tf_code - self.tf_heading
    }
}

/// As JSON, a document of an index without settings.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, remote = "Self")]
pub(crate) struct DocInputBorrowed<'a> {
    pub(crate) id: u64,
    #[serde(skip)]
    pub(crate) tenant_id: u32,
    #[serde(skip)]
    category: Cow<'a, str>,
    #[serde(skip)]
    status: Cow<'a, str>,
    #[serde(skip)]
    year: u32,
    #[serde(skip)]
    pub(crate) code: Cow<'a, str>,
    #[serde(default, borrow, deserialize_with = "deserialize_null_default")]
    pub(crate) title: Cow<'a, str>,
    #[serde(default, borrow, deserialize_with = "deserialize_null_default")]
    pub(crate) heading: Cow<'a, str>,
    #[serde(default, borrow, deserialize_with = "deserialize_null_default")]
    pub(crate) body: Cow<'a, str>,
    #[serde(skip)]
    pub(crate) key: Cow<'a, str>,
    #[serde(skip)]
    pub(crate) extra: Extra<'a>,
}

crate::json::only_from_an_object!(DocInputBorrowed<'de>);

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
            heading: Cow::Borrowed(&d.heading),
            body: Cow::Borrowed(&d.body),
            key: Cow::Borrowed(&d.key),
            extra: Extra::Json(Cow::Borrowed(&d.extra)),
        }
    }

    pub(crate) fn into_owned(self) -> DocInput {
        DocInput {
            id: self.id,
            tenant_id: self.tenant_id,
            category: self.category.into_owned(),
            status: self.status.into_owned(),
            year: self.year,
            code: self.code.into_owned(),
            title: self.title.into_owned(),
            heading: self.heading.into_owned(),
            body: self.body.into_owned(),
            key: self.key.into_owned(),
            extra: self.extra.into_json(),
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
            heading: Cow::Owned(d.heading),
            body: Cow::Owned(d.body),
            key: Cow::Owned(d.key),
            extra: Extra::Json(Cow::Owned(d.extra)),
        }
    }
}

/// Contiguous byte-arena open-addressed string map (`O(1)` lookup, zero per-string `String`
/// heap allocations or drops; eliminates ~1M+ `malloc`/`free` calls during segment builds).
#[derive(Debug)]
pub(crate) struct ArenaStrMap<V> {
    bytes: Vec<u8>,
    entries: Vec<(u32, u32, V)>,
    /// Power-of-two linear-probing table storing `entry_idx + 1` (`0` = empty).
    table: Vec<u32>,
    hash: KeyedState,
}

impl<V> ArenaStrMap<V> {
    pub(crate) fn with_capacity(cap_entries: usize) -> Self {
        let slots = (cap_entries.max(64) * 2).next_power_of_two();
        Self {
            bytes: Vec::with_capacity(cap_entries * 10),
            entries: Vec::with_capacity(cap_entries),
            table: vec![0u32; slots],
            hash: KeyedState::default(),
        }
    }

    #[inline]
    fn slot_of(&self, s: &[u8]) -> usize {
        hash_of(&self.hash, s) as usize & (self.table.len() - 1)
    }

    #[inline]
    pub(crate) fn get_idx(&self, s: &str) -> Option<usize> {
        let sb = s.as_bytes();
        let mask = self.table.len() - 1;
        let mut slot = self.slot_of(sb);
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
            let mut slot =
                hash_of(&self.hash, &self.bytes[st as usize..en as usize]) as usize & mask;
            while new_table[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            new_table[slot] = (idx as u32) + 1;
        }
        self.table = new_table;
    }

    #[inline]
    pub(crate) fn insert(&mut self, s: &str, val: V) -> usize {
        if (self.entries.len() + 1) * 2 >= self.table.len() {
            self.grow();
        }
        let sb = s.as_bytes();
        let mask = self.table.len() - 1;
        let mut slot = self.slot_of(sb);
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

    pub(crate) const fn len(&self) -> usize {
        self.entries.len()
    }

    /// The word at a place.
    pub(crate) fn text(&self, at: usize) -> &str {
        let (start, end, _) = self.entries[at];
        text(&self.bytes[start as usize..end as usize])
    }

    /// Whether another word may have no room, as places in `bytes` have 32 bits.
    pub(crate) const fn is_full(&self) -> bool {
        self.bytes.len() > (u32::MAX / 2) as usize
    }

    fn into_flat(self) -> (Vec<u8>, Vec<(u32, u32, V)>) {
        (self.bytes, self.entries)
    }
}

/// The stored documents of a chunk, and what filters need of them.
struct ChunkDocs {
    doc_ids: Vec<u64>,
    docstore: PackedDocs,
    docstore_blocks: Vec<(u64, u32)>,
    /// Those of the segment, which its blocks can leave out (`stored`).
    names: Arc<[u8]>,
    tenants: KeyedMap<u32, Vec<u32>>,
    statuses: KeyedMap<String, Vec<u32>>,
    categories: KeyedMap<String, Vec<u32>>,
    years: KeyedMap<u32, Vec<u32>>,
    /// The own fields, if the index has some and nothing else has them (`OwnValues`).
    own: Option<Box<Table>>,
}

/// The blocks of a chunk for `docstore.bin`. An import has the words and the lines of all chunks in memory
/// too, so these wait in a file.
#[derive(Default)]
struct PackedDocs {
    /// Those that are not in the file.
    bytes: Vec<u8>,
    /// Where the file goes, if there can be one.
    path: Option<PathBuf>,
    /// It is made when there is enough for it.
    file: Option<File>,
    in_file: u64,
}

impl PackedDocs {
    const PIECE: usize = 1 << 20;

    /// The name of the file for the chunk that begins with this document.
    fn aside(first: usize) -> String {
        format!("docstore.{first}")
    }

    fn is_aside(name: &str) -> bool {
        name.strip_prefix("docstore.").is_some_and(|first| first.parse::<usize>().is_ok())
    }

    fn len(&self) -> u64 {
        self.in_file + self.bytes.len() as u64
    }

    fn put_aside(&mut self) -> io::Result<()> {
        let Some(path) = self.path.as_ref().filter(|_| self.bytes.len() >= Self::PIECE) else {
            return Ok(());
        };
        if self.file.is_none() {
            let mut how = File::options();
            self.file = Some(how.read(true).write(true).create_new(true).open(path)?);
        }
        if let Some(file) = &mut self.file {
            file.write_all(&self.bytes)?;
        }
        self.in_file += self.bytes.len() as u64;
        self.bytes.clear();
        Ok(())
    }

    /// Writes all of them, and removes the file.
    fn move_to(self, out: &mut BufWriter<File>) -> io::Result<()> {
        if let (Some(mut file), Some(path)) = (self.file, self.path) {
            file.rewind()?;
            io::copy(&mut file, out)?;
            drop(file);
            fs::remove_file(path)?;
        }
        out.write_all(&self.bytes)
    }
}

/// The values of the own fields of the documents of a new segment, from what has read them already.
#[derive(Clone, Copy)]
struct OwnValues<'a> {
    sources: &'a [Source<'a>],
    places: OwnPlaces<'a>,
}

/// The words of a chunk of documents, or of a segment that is merged.
#[derive(Default)]
struct WordTable {
    term_bytes: Vec<u8>,
    term_spans: Vec<(u32, u32, ())>,
    surf_bytes: Vec<u8>,
    /// Of each spelling: where it is, its term, what is known of it (`infix`), and its number
    /// among those of its term.
    surf_entries: Vec<(u32, u32, (u32, u8, u16))>,
    /// Which spellings each term has, in an index that keeps them apart.
    forms: FormsOfTerms,
}

/// The spellings of each term of a table.
#[derive(Default)]
struct FormsOfTerms {
    /// The first one of each term, with `IS_TERM` when it is the only one and the same word, or
    /// `NO_FORM`.
    first: Vec<u32>,
    /// The next one of the same term after each, or `NO_FORM`.
    next: Vec<u32>,
    /// The number of each in the new segment.
    numbers: Vec<AtomicU8>,
}

const NO_FORM: u32 = u32::MAX;
const IS_TERM: u32 = 1 << 31;

impl WordTable {
    fn term_bytes(&self, lid: usize) -> &[u8] {
        let (st, en, ()) = self.term_spans[lid];
        &self.term_bytes[st as usize..en as usize]
    }

    /// Finds the spellings of each term, once all words are in.
    fn find_forms(&mut self) {
        let mut first = vec![NO_FORM; self.term_spans.len()];
        let mut next = vec![NO_FORM; self.surf_entries.len()];
        for (at, &(_, _, (term, ..))) in self.surf_entries.iter().enumerate().rev() {
            next[at] = std::mem::replace(&mut first[term as usize], at as u32);
        }
        for (term, first) in first.iter_mut().enumerate() {
            let at = *first as usize;
            if next.get(at) == Some(&NO_FORM) && self.surf_bytes(at) == self.term_bytes(term) {
                *first |= IS_TERM;
            }
        }
        let numbers = next.iter().map(|_| AtomicU8::new(0)).collect();
        self.forms = FormsOfTerms { first, next, numbers };
    }

    /// Whether the only spelling of a term is the term.
    fn is_term_alone(&self, term: u32) -> bool {
        let first = self.forms.first[term as usize];
        first != NO_FORM && first & IS_TERM != 0
    }

    /// The places of the spellings of a term.
    fn forms(&self, term: u32) -> impl Iterator<Item = u32> + '_ {
        let first = self.forms.first.get(term as usize).copied().unwrap_or(NO_FORM);
        let first = if first == NO_FORM { first } else { first & !IS_TERM };
        let some = |at: u32| (at != NO_FORM).then_some(at);
        std::iter::successors(some(first), move |&at| some(self.forms.next[at as usize]))
    }

    /// Whether the spellings of a term have numbers in the segment that they come from.
    fn has_numbers(&self, term: u32) -> bool {
        self.forms(term).any(|at| self.surf_entries[at as usize].2 .2 != 0)
    }

    fn surf_bytes(&self, at: usize) -> &[u8] {
        let (st, en, _) = self.surf_entries[at];
        &self.surf_bytes[st as usize..en as usize]
    }
}

/// How often a word is in each field of a document.
struct Counts {
    title: u32,
    code: u32,
    body: u32,
    heading: u32,
}

/// Where the postings of a new segment come from.
enum Lists<'a> {
    /// Of each chunk its first document and the postings of its words.
    Chunks(Vec<(u32, PackedLists)>),
    Segments(SegmentLists<'a>),
}

impl Lists<'_> {
    /// Calls `each` for the documents of a word in the order of the new segment, with its positions, and
    /// adds the spellings that they have to `forms`, for all and for those with the word in the title.
    /// `of_term` says where the word is in the tables. `room` is kept from one word to the next.
    /// `HAS_FORMS` says whether there are `forms`, as this should do nothing for them for each document
    /// of the other words.
    fn read<const HAS_FORMS: bool>(
        &self,
        tables: &[WordTable],
        of_term: &[WordRef],
        room: &mut MergeRoom,
        forms: Option<(&WordForms<'_>, &mut [NewForms; 2])>,
        mut each: impl FnMut(u32, Counts, &[u32]),
    ) {
        let chunks = match self {
            Self::Chunks(chunks) => chunks,
            Self::Segments(lists) => {
                return lists.read::<HAS_FORMS>(tables, of_term, room, forms, each);
            }
        };
        let mut forms = forms.filter(|_| HAS_FORMS);
        for (from, w) in of_term.iter().enumerate() {
            let (first_doc, lists) = &chunks[usize::from(w.chunk)];
            let table = &tables[usize::from(w.chunk)];
            let mut each = |p: ChunkPosting, positions: &[u32]| {
                let counts = Counts {
                    title: p.tf_title,
                    code: p.tf_code,
                    body: p.tf_body(),
                    heading: p.tf_heading,
                };
                each(first_doc + p.local_doc, counts, positions);
            };
            if let Some((words, forms)) = &mut forms {
                read_spellings(lists, table, (from, w.at), room, words, forms, each);
                continue;
            }
            // Also an index that keeps the spellings apart has one list of a word with only one.
            let list = table.forms(w.at).next().unwrap_or(w.at) as usize;
            let MergeRoom { list: room, positions, .. } = &mut *room;
            lists.read(list, room, positions, |p, positions| each(p, positions));
        }
    }

    /// Finds the most common spelling of a word, about as often as each is there.
    fn choose_usual(&self, tables: &[WordTable], of_term: &[WordRef], words: &mut WordForms<'_>) {
        let of_term = of_term.iter().enumerate();
        match self {
            Self::Chunks(chunks) => words.choose_usual(of_term.flat_map(|(from, w)| {
                let (table, lists) =
                    (&tables[usize::from(w.chunk)], &chunks[usize::from(w.chunk)].1);
                table.forms(w.at).map(move |at| {
                    (from, table.surf_entries[at as usize].2 .2, lists.size(at as usize))
                })
            })),
            Self::Segments(lists) => words.choose_usual(of_term.map(|(from, w)| {
                let first = tables[usize::from(w.chunk)].has_numbers(w.at).into();
                (from, first, lists.docs_of(*w))
            })),
        }
    }

    /// To call when a thread has read its last word.
    fn finish(&self, room: &MergeRoom) {
        if let Self::Segments(lists) = self {
            lists.finish(room);
        }
    }
}

/// Calls `each` for the documents of a word of a chunk in order, whichever of its spellings they have,
/// and adds those to `forms`.
fn read_spellings(
    lists: &PackedLists,
    table: &WordTable,
    (from, term): (usize, u32),
    room: &mut MergeRoom,
    words: &WordForms<'_>,
    forms: &mut [NewForms; 2],
    mut each: impl FnMut(ChunkPosting, &[u32]),
) {
    let MergeRoom { positions, list, together, places, of_others, .. } = room;
    // The longest list is read on its own, as most documents are in no other.
    let size = |&at: &u32| lists.size(at as usize);
    let longest = table.forms(term).max_by_key(size).unwrap_or(NO_FORM);
    let place = |at: u32| words.place(from, table.surf_entries[at as usize].2 .2);
    let others = || table.forms(term).filter(|&at| at != longest);
    places.clear();
    places.extend(others().map(place));
    together.begin(lists, others().map(|at| at as usize));
    let main = place(longest);
    let [all, titles] = forms;
    let mut end = |all: &mut NewForms, before: usize, has_usual: bool, in_title: bool| {
        if in_title {
            titles.add_as(all, before, has_usual);
        }
        all.end_doc(has_usual);
    };
    let mut next = together.doc();
    lists.read(longest as usize, list, positions, |mut posting, positions| {
        while next < posting.local_doc {
            let (before, mut has_usual) = (all.others.len(), false);
            let other = together.next(of_others, |at| has_usual |= all.add(places[at]));
            end(all, before, has_usual, other.tf_title != 0);
            each(other, of_others);
            next = together.doc();
        }
        let before = all.others.len();
        let mut has_usual = all.add(main);
        if next > posting.local_doc {
            end(all, before, has_usual, posting.tf_title != 0);
            each(posting, positions);
            return;
        }
        let other = together.next(of_others, |at| has_usual |= all.add(places[at]));
        next = together.doc();
        posting.pos_len += other.pos_len;
        posting.tf_title += other.tf_title;
        posting.tf_code += other.tf_code;
        posting.tf_heading += other.tf_heading;
        of_others.extend_from_slice(positions);
        of_others.sort_unstable();
        end(all, before, has_usual, posting.tf_title != 0);
        each(posting, of_others);
    });
    while together.doc() != u32::MAX {
        let (before, mut has_usual) = (all.others.len(), false);
        let other = together.next(of_others, |at| has_usual |= all.add(places[at]));
        end(all, before, has_usual, other.tf_title != 0);
        each(other, of_others);
    }
}

/// What a thread makes of its part of the documents.
struct ChunkOutput {
    docs: ChunkDocs,
    words: WordTable,
    postings: PackedLists,
    /// How many words the title, code, body and heading of each document have.
    lens: Vec<[u16; 4]>,
}

/// The text of a word, whose bytes come from a `str`.
fn text(word: &[u8]) -> &str {
    std::str::from_utf8(word).unwrap_or_default()
}

/// A term or spelling of a chunk, in few bytes, because a merge sorts millions of them.
#[derive(Clone, Copy, Default)]
struct WordRef {
    /// Its first 8 bytes. With the length, they are all of most words.
    prefix: u64,
    /// Its place in the chunk.
    at: u32,
    chunk: u16,
    /// At most 65,535 for longer ones.
    len: u16,
}

/// The words of all chunks, split by their hash, so that threads can take a part each.
struct WordShards<'a, F> {
    tables: &'a [WordTable],
    /// The word at a place of a chunk.
    word: F,
    /// Of each chunk, its words by shard, and where each shard ends.
    split: Vec<(Vec<WordRef>, Vec<u32>)>,
}

impl<'a, F: Fn(&'a WordTable, usize) -> &'a [u8] + Sync> WordShards<'a, F> {
    fn new(
        tables: &'a [WordTable],
        num_shards: usize,
        count: impl Fn(&WordTable) -> usize + Sync,
        word: F,
    ) -> Self {
        let split = |(chunk, ch): (usize, &'a WordTable)| {
            let shard_of = |at| {
                // The hash of a `str` of these bytes. If one shard gets all words, only that thread sorts.
                let mut hasher = FxBuildHasher.build_hasher();
                hasher.write(word(ch, at));
                hasher.write_u8(0xff);
                (hasher.finish() as usize % num_shards) as u8
            };
            let shards: Vec<u8> = (0..count(ch)).map(shard_of).collect();
            let mut next = vec![0u32; num_shards];
            for &shard in &shards {
                next[usize::from(shard)] += 1;
            }
            let mut start = 0;
            for n in &mut next {
                start += std::mem::replace(n, start);
            }
            let mut words = vec![WordRef::default(); shards.len()];
            for (at, &shard) in shards.iter().enumerate() {
                let bytes = word(ch, at);
                let mut prefix = [0; 8];
                let start = bytes.len().min(8);
                prefix[..start].copy_from_slice(&bytes[..start]);
                let place = &mut next[usize::from(shard)];
                words[*place as usize] = WordRef {
                    prefix: u64::from_be_bytes(prefix),
                    at: at as u32,
                    chunk: chunk as u16,
                    len: bytes.len().min(0xffff) as u16,
                };
                *place += 1;
            }
            (words, next)
        };
        let split = tables.par_iter().enumerate().map(split).collect();
        Self { tables, word, split }
    }

    fn word(&self, w: WordRef) -> &'a [u8] {
        (self.word)(&self.tables[usize::from(w.chunk)], w.at as usize)
    }

    /// In the order of their bytes.
    fn cmp(&self, a: WordRef, b: WordRef) -> std::cmp::Ordering {
        a.prefix.cmp(&b.prefix).then_with(|| {
            if a.len <= 8 && b.len <= 8 {
                a.len.cmp(&b.len)
            } else {
                self.word(a).cmp(self.word(b))
            }
        })
    }

    /// The words of a shard in order. Equal ones are in the order of their chunks.
    fn sorted(&self, shard: usize) -> Vec<WordRef> {
        let part = |ends: &[u32]| {
            let start = if shard == 0 { 0 } else { ends[shard - 1] };
            start as usize..ends[shard] as usize
        };
        let mut all = Vec::with_capacity(self.split.iter().map(|(_, ends)| part(ends).len()).sum());
        for (words, ends) in &self.split {
            all.extend_from_slice(&words[part(ends)]);
        }
        all.sort_unstable_by(|a, b| self.cmp(*a, *b).then_with(|| a.chunk.cmp(&b.chunk)));
        all
    }
}

struct ShardEncoded<'a> {
    metas: Vec<(&'a str, TermMeta, [u8; 4])>,
    postings: Vec<u8>,
    positions: Vec<u8>,
    title_metas: Vec<(&'a str, TermMeta)>,
    title_postings: Vec<u8>,
    title_positions: Vec<u8>,
}

type EncodedTermsResult<'a> = (Vec<(&'a str, TermMeta, [u8; 4])>, Vec<(&'a str, TermMeta)>);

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
        } else if let Ok(span) = u32::try_from(max_id - min_id) {
            // Packed offsets beat one `u32` per doc exactly when the span needs
            // fewer than 32 bits; the raw `u64` mode remains for spans past `u32`.
            if docid_bits(u64::from(span)) < 32 {
                DOCID_MODE_PACKED
            } else {
                DOCID_MODE_U32_OFFSET
            }
        } else {
            DOCID_MODE_RAW_U64
        };
        let mut w = BufWriter::with_capacity(256 * 1024, File::create(path)?);
        w.write_all(&DOCID_MAGIC.to_le_bytes())?;
        w.write_all(&doc_count.to_le_bytes())?;
        w.write_all(&[mode, u8::from(self.monotonic), 0, 0])?;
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
            DOCID_MODE_PACKED => {
                let width = docid_bits(max_id - min_id);
                write_packed(&mut w, self.ids.iter().map(|&id| id - min_id), width)?;
            }
            _ => {
                for &id in &self.ids {
                    w.write_all(&id.to_le_bytes())?;
                }
            }
        }
        if !self.monotonic {
            let mut perm: Vec<u32> = (0..doc_count).collect();
            perm.par_sort_unstable_by_key(|&internal| self.ids[internal as usize]);
            if mode == DOCID_MODE_PACKED {
                let width = docid_bits(u64::from(doc_count - 1));
                write_packed(&mut w, perm.iter().map(|&internal| u64::from(internal)), width)?;
            } else {
                for internal in perm {
                    w.write_all(&internal.to_le_bytes())?;
                }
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
    own::file::FILE,
    // Of the files above, so it comes last.
    "sums.bin",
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

/// The file in which a value-separated segment lists, for each of its documents, the retained
/// block that holds it.
pub(crate) const HANDLES_FILE: &str = "handles.bin";
/// Magic at the start of `handles.bin`.
const HANDLES_MAGIC: &[u8; 4] = b"TDH1";

/// Whether `name` is `handles.bin` or a retained value file (`values.<n>.bin`, `.dict` or
/// `.idx`) of a value-separated segment. These are not in `SEGMENT_FILES`: their number varies,
/// and `sums.bin` does not record them (see `SegmentSums::file_named`).
pub(crate) fn is_retained_file(name: &str) -> bool {
    name == HANDLES_FILE
        || name.strip_prefix("values.").is_some_and(|rest| {
            rest.rsplit_once('.').is_some_and(|(n, ext)| {
                !n.is_empty()
                    && n.bytes().all(|b| b.is_ascii_digit())
                    && matches!(ext, "bin" | "dict" | "idx")
            })
        })
}

/// Whether a file of a segment has this name, or one that an import leaves when it fails.
pub(crate) fn can_be_in_segment(name: &str) -> bool {
    SEGMENT_FILES.contains(&name) || PackedDocs::is_aside(name) || is_retained_file(name)
}

/// Whether a directory can be an unfinished or unused segment: every file in it has a segment
/// file's name, and the last one written is there only with the first.
pub(crate) fn looks_like_segment_dir(dir: &Path) -> bool {
    let Ok(files) = fs::read_dir(dir) else {
        return false;
    };
    let mut names = files.map(|f| f.map(|f| f.file_name().to_string_lossy().into_owned()));
    names.all(|n| n.is_ok_and(|n| can_be_in_segment(&n)))
        && (!dir.join("meta.json").exists() || dir.join("postings.bin").exists())
}

/// Deletes a segment, but nothing else that may be in its directory.
pub(crate) fn remove_segment_dir(dir: &Path) {
    // Someone can have moved it since it was opened, and put a link in its place.
    if dir.is_symlink() {
        return;
    }

    for file in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = file.file_name();
        let name = name.to_string_lossy();
        if PackedDocs::is_aside(&name) || is_retained_file(&name) {
            let _ = fs::remove_file(file.path());
        }
    }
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
    // The steps for all segments would start the threads of the shared pool, which stay.
    with_own_threads(1, || empty_segment(index_dir, schema))
}

fn empty_segment(index_dir: &Path, schema: &IndexSchema) -> io::Result<SegmentMeta> {
    fs::create_dir_all(index_dir)?;
    File::create(index_dir.join("postings.bin"))?;
    File::create(index_dir.join("positions.bin"))?;
    File::create(index_dir.join("title_postings.bin"))?;
    File::create(index_dir.join("title_positions.bin"))?;
    File::create(index_dir.join("docstore.bin"))?;
    DocIdWriter::new().write_to_file(&index_dir.join("docids.bin"))?;
    write_docstore_index(&index_dir.join("docstore.idx"), &[], &[])?;
    write_roaring_binary(
        &index_dir.join("roaring.bin"),
        &mut KeyedMap::default(),
        &mut KeyedMap::default(),
        &mut KeyedMap::default(),
        &mut KeyedMap::default(),
    )?;
    if !schema.fields.own.is_empty() {
        own::file::write(index_dir, schema, 0, &[], &|| Box::new(std::iter::empty()))?;
    }
    let (term_dict, infix_dict) = build_dicts(&[], &[], &[], None);
    fs::write(index_dir.join("dict.zst"), term_dict.serialize_zstd()?)?;
    fs::write(index_dir.join("infix.zst"), infix_dict.pack()?)?;
    let meta = SegmentMeta {
        doc_count: 0,
        avgdl_title: 6.0,
        avgdl_code: 3.0,
        avgdl_body: 40.0,
        avgdl_heading: 8.0,
        unique_stems: 0,
        unique_surfaces: 0,
        docstore_block_size: DOC_STORE_BLOCK_SIZE as u16,
        raw_bytes: 0,
        word_rules: WORD_RULES,
        has_sums: true,
        own_fields: schema.fields.own.len() as u32,
        typed_words: schema.typed_words_first,
        year_min: None,
        year_max: None,
        first_term: String::new(),
        last_term: String::new(),
    };
    fs::write(
        index_dir.join("meta.json"),
        serde_json::to_vec_pretty(&meta).map_err(io::Error::other)?,
    )?;
    write_sums(index_dir, &[])?;
    sync_segment_dir(index_dir, None)?;
    Ok(meta)
}

/// Bounded-RAM parallel builder from a JSONL file, plain or packed with zstd, into one or more tiered immutable segments.
/// The builder splits the input by unpacked size and document count, without temporary spill files.
pub fn build_segments_from_jsonl(
    jsonl_path: &Path,
    root_dir: &Path,
    first_seg_id: u64,
    schema: &IndexSchema,
    mapper: &DocMapper,
    num_threads: usize,
) -> io::Result<Vec<(String, SegmentMeta)>> {
    fs::create_dir_all(root_dir)?;
    // `PlainLines` only reads whole numbers as IDs and single texts.
    if !schema.fields.is_given() {
        return build_from_lines(
            &PlainLines,
            jsonl_path,
            root_dir,
            first_seg_id,
            schema,
            num_threads,
        );
    }
    let lines = Listed(mapper, Places::new(mapper));
    build_from_lines(&lines, jsonl_path, root_dir, first_seg_id, schema, num_threads)
        // The threads know no numbers of lines, and one can be ahead of the one with the first error.
        .map_err(|e| {
            // An error of the disk stays what it is.
            let is_wrong_line = e.kind() == io::ErrorKind::InvalidInput;
            is_wrong_line.then(|| lines.first_error(jsonl_path)).flatten().unwrap_or(e)
        })
}

/// How the lines of a file are read.
trait ReadLines: Sync {
    /// What decides where a document goes, before its ID.
    type Order: Copy + Ord + Send + Sync;

    /// Where the documents of a line are in it, with their IDs and what decides where they go.
    fn places(
        &self,
        line: &[u8],
        add: impl FnMut(u64, Self::Order, Range<usize>),
    ) -> io::Result<()>;

    fn read<'a>(&self, doc: &'a [u8]) -> io::Result<DocInputBorrowed<'a>>;

    /// The most documents of a wave.
    const MOST_DOCS: usize = usize::MAX;

    /// Reads a document that a later one replaces, with all checks, and gives its ID if that is a text.
    fn check(&self, doc: &[u8]) -> io::Result<String> {
        self.read(doc).map(|_| String::new())
    }
}

/// Of an index without settings: a document on each line.
struct PlainLines;

impl ReadLines for PlainLines {
    type Order = ();

    fn places(&self, line: &[u8], mut add: impl FnMut(u64, (), Range<usize>)) -> io::Result<()> {
        if !line.iter().all(|&b| b <= b' ') {
            let id = match leading_id(line) {
                Some(id) => id,
                None => serde_json::from_slice::<IdOfLine>(line).map_err(wrong_line)?.id,
            };
            add(id, (), 0..line.len());
        }
        Ok(())
    }

    fn read<'a>(&self, doc: &'a [u8]) -> io::Result<DocInputBorrowed<'a>> {
        serde_json::from_slice(doc).map_err(wrong_line)
    }
}

/// Of an index with a list of fields: a document or an array of them on each line.
struct Listed<'m>(&'m DocMapper, Places<'m>);

impl Listed<'_> {
    /// Where a document goes that `Places` cannot read, because of a number that needs a closer look.
    fn place_of(&self, text: &[u8]) -> io::Result<(u64, (u32, SortKey))> {
        let (doc, fields) = (self.read(text)?, self.0.fields());
        let own = sort_key_of(&fields.own, fields.disk_places(), &doc.extra.json());
        Ok((doc.id, (doc.tenant_id, own)))
    }

    /// The error of the first line that is wrong, which it names.
    fn first_error(&self, path: &Path) -> Option<io::Error> {
        let mut lines = io::BufReader::new(crate::source::open_unpacked(path).ok()?);
        let mut line = Vec::new();
        for number in 1.. {
            line.clear();
            let mut part = lines.by_ref().take(crate::source::LONGEST as u64 + 1);
            if part.read_until(b'\n', &mut line).ok()? == 0 {
                break;
            }
            if line.len() > crate::source::LONGEST {
                return Some(crate::invalid_input(format!(
                    "line {number}: {}",
                    crate::source::TOO_LONG
                )));
            }
            let read = std::str::from_utf8(&line).map_err(|e| e.to_string());
            let read = read.and_then(|line| match line.trim() {
                "" => Ok(()),
                line => self.0.check_line(line.as_bytes()),
            });
            if let Err(why) = read {
                return Some(crate::invalid_input(format!("line {number}: {why}")));
            }
        }
        None
    }
}

impl ReadLines for Listed<'_> {
    type Order = (u32, SortKey);

    fn places(
        &self,
        line: &[u8],
        mut add: impl FnMut(u64, Self::Order, Range<usize>),
    ) -> io::Result<()> {
        let from = line.len() - line.trim_ascii_start().len();
        let end = line.trim_ascii_end().len().max(from);
        let mut one = |at: Range<usize>| {
            let text = &line[at.clone()];
            let (id, order) = self.1.read(text).map_or_else(|| self.place_of(text), Ok)?;
            add(id, order, at);
            Ok(())
        };
        match &line[from..end] {
            [b'{', ..] => one(from..end),
            [b'[', list @ .., b']'] if !list.trim_ascii().is_empty() => {
                let mut done = Ok(());
                crate::mapping::list_items(list, |at| {
                    if done.is_ok() {
                        done = one(from + 1 + at.start..from + 1 + at.end);
                    }
                })
                .ok_or_else(|| crate::invalid_input("no list"))?;
                done
            }
            [b'[', .., b']'] => Ok(()),
            other if std::str::from_utf8(other).is_ok_and(|text| text.trim().is_empty()) => Ok(()),
            _ => Err(crate::invalid_input("no document")),
        }
    }

    fn read<'a>(&self, doc: &'a [u8]) -> io::Result<DocInputBorrowed<'a>> {
        // The table of own fields looks at their values.
        if let Some(doc) = self.0.read_text(doc, true, &mut self.1.order()) {
            return Ok(doc);
        }
        self.0.parse_one(doc).map(DocInputBorrowed::from_owned).map_err(crate::invalid_input)
    }

    // Own fields take memory beside the text, also of documents that have hardly any.
    const MOST_DOCS: usize = COMPACT_WAVE_MAX_DOCS;

    fn check(&self, doc: &[u8]) -> io::Result<String> {
        if let Some(doc) = self.0.read_text(doc, false, &mut self.1.order()) {
            return Ok(doc.key.into_owned());
        }
        self.0.parse_one(doc).map(|doc| doc.key).map_err(crate::invalid_input)
    }
}

fn build_from_lines<R: ReadLines>(
    reader: &R,
    jsonl_path: &Path,
    root_dir: &Path,
    first_seg_id: u64,
    schema: &IndexSchema,
    num_threads: usize,
) -> io::Result<Vec<(String, SegmentMeta)>> {
    let look = |lines: &[u8], at: usize| sort_keys(reader, lines, at);
    let mut waves = Waves::open(jsonl_path, WAVE_TARGET_BYTES, R::MOST_DOCS, &look)?;
    let most_threads = crate::threads_for(num_threads);
    let threads_for = |bytes: usize| (bytes / (256 * 1024)).clamp(1, most_threads);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads_for(waves.size_at_most()))
        .build()
        .map_err(io::Error::other)?;
    let mut keys = waves.advance(&pool)?;
    let threads = threads_for(waves.current().len());
    // All segments share the dictionary of the first, so that a search unpacks them with one.
    let mut dict = None;

    let mut out = Vec::new();
    loop {
        let name = format!("seg_{}", first_seg_id + out.len() as u64);
        let dir = root_dir.join(&name);
        fs::create_dir_all(&dir)?;
        let lines = waves.current();
        let learn = || {
            let block_size = DOC_STORE_BLOCK_SIZE;
            let (learned, names) = train_docstore_dict_from_jsonl(reader, lines, block_size);
            let ready = (!learned.is_empty()).then(|| PackDict::new(&learned));
            (learned, names, ready)
        };
        let (learned, sorted) =
            pool.join(|| dict.is_none().then(learn), || merge_sort_keys(reader, lines, keys));
        let (dict, names, ready) = &*dict.get_or_insert_with(|| learned.unwrap_or_default());
        let sorted = sorted?;
        let chunks = if sorted.is_empty() {
            Vec::new()
        } else {
            fs::write(dir.join("docstore.dict"), dict)?;
            split_wave(reader, lines, &sorted, schema, &pool, threads, ready.as_ref(), names, &dir)?
        };
        let raw = sorted.iter().map(|doc| doc.len() as u64).sum();
        drop(sorted);
        let write = || {
            if chunks.is_empty() {
                return build_empty_segment(&dir, schema);
            }
            finalize_chunks_to_segment(raw, &pool, threads, chunks, None, &dir, schema)
        };
        if waves.is_last() {
            drop(waves);
            out.push((name, write()?));
            return Ok(out);
        }
        let (meta, next) = pool.join(write, || waves.read_ahead(&pool));
        out.push((name, meta?));
        keys = match next? {
            Some(keys) => keys,
            None => waves.advance(&pool)?,
        };
    }
}

/// Where the documents in some lines of a wave are and what they are sorted by, in the order of the lines
/// or of the IDs.
fn sort_keys<R: ReadLines>(
    reader: &R,
    lines: &[u8],
    base: usize,
) -> io::Result<Vec<SortLineKey<R::Order>>> {
    // A place is within one wave, at most the target and one more line.
    const _: () = assert!(WAVE_TARGET_BYTES + crate::source::LONGEST <= u32::MAX as usize);
    let mut keys = Vec::with_capacity((lines.len() / 420).max(FEW_KEYS));
    let mut from = 0;
    for line in crate::source::lines_of(lines) {
        let text = line.strip_suffix(b"\n").unwrap_or(line);
        let mut done = Ok(());
        reader.places(text, |ext_id, order, at| {
            if keys.len() == keys.capacity() && done.is_ok() {
                // Many of them can be for the same few documents. Those need no memory.
                done = drop_replaced(reader, lines, &mut keys);
                if keys.len() > keys.capacity() / 2 {
                    keys.reserve(keys.capacity());
                }
            }
            keys.push(SortLineKey {
                order,
                ext_id,
                start: (from + at.start) as u32,
                end: (from + at.end) as u32,
            });
        })?;
        done?;
        from += line.len();
    }
    for key in &mut keys {
        (key.start, key.end) = (key.start + base as u32, key.end + base as u32);
    }
    Ok(keys)
}

/// Of several documents with the same ID, keeps only the last one in the file.
fn drop_replaced<R: ReadLines>(
    reader: &R,
    data: &[u8],
    keys: &mut Vec<SortLineKey<R::Order>>,
) -> io::Result<()> {
    // As most files have them.
    if keys.is_sorted_by(|a, b| a.ext_id < b.ext_id) {
        return Ok(());
    }
    keys.par_sort_unstable_by_key(|key| (key.ext_id, key.start));
    // One that is left out and wrong fails the build too, as does one that only has the same number.
    let check =
        |key: &SortLineKey<R::Order>| reader.check(&data[key.start as usize..key.end as usize]);
    keys.par_chunk_by(|a, b| a.ext_id == b.ext_id).try_for_each(|same| match same {
        [left_out @ .., last] if !left_out.is_empty() => {
            let last = check(last)?;
            left_out.par_iter().try_for_each(|key| match check(key)? {
                key if key != last => Err(crate::ingest::key_clash(&key)),
                _ => Ok(()),
            })
        }
        _ => Ok(()),
    })?;
    keys.dedup_by(|next, kept| {
        let is_same = next.ext_id == kept.ext_id;
        if is_same {
            *kept = *next;
        }
        is_same
    });
    Ok(())
}

/// Where all documents of a wave are, in the order of the segment. Of several with the same ID only the
/// last one in the file.
fn merge_sort_keys<R: ReadLines>(
    reader: &R,
    data: &[u8],
    found: Vec<io::Result<Vec<SortLineKey<R::Order>>>>,
) -> io::Result<Vec<Range<u32>>> {
    let found = found.into_iter().collect::<io::Result<Vec<_>>>()?;
    let mut keys = Vec::with_capacity(found.iter().map(Vec::len).sum());
    // Gives the memory of each back before it needs that for the next one.
    for part in found {
        keys.extend(part);
    }
    drop_replaced(reader, data, &mut keys)?;
    keys.par_sort_unstable_by_key(|k| (k.order, k.ext_id));
    // Without the rest, which takes several times as much, while the documents are read.
    Ok(keys.iter().map(|key| key.start..key.end).collect())
}

/// Splits the documents of a wave into words.
#[expect(clippy::too_many_arguments, reason = "what to split and with what")]
fn split_wave<R: ReadLines>(
    reader: &R,
    data: &[u8],
    places: &[Range<u32>],
    schema: &IndexSchema,
    pool: &rayon::ThreadPool,
    threads: usize,
    dict: Option<&PackDict>,
    names: &Arc<[u8]>,
    dir: &Path,
) -> io::Result<Vec<ChunkOutput>> {
    let chunks = partition_count(places.len(), threads, DOC_STORE_BLOCK_SIZE);
    pool.install(|| {
        let read = |&(from, to): &(usize, usize)| {
            let mut docs = places[from..to]
                .iter()
                .map(|at| reader.read(&data[at.start as usize..at.end as usize]));
            let aside = Some(dir.join(PackedDocs::aside(from)));
            process_chunk_docs(to - from, &mut docs, schema, dict, names, true, aside)
        };
        // The first error in the order of the chunks, whichever thread ends first.
        chunks.par_iter().map(read).collect::<Vec<_>>().into_iter().collect()
    })
}

/// Adds the documents without a value, which are all that no other value has.
fn add_rest<K: Default + Eq + Hash>(map: &mut KeyedMap<K, RoaringBitmap>, docs: u32) {
    let mut rest = RoaringBitmap::new();
    rest.insert_range(0..docs);
    for others in map.values() {
        rest -= others;
    }
    if !rest.is_empty() {
        map.insert(K::default(), rest);
    }
}

fn merge_filter_map<K: Eq + Hash + Clone>(
    chunks: &[ChunkDocs],
    offsets: &[u32],
    pick: impl Fn(&ChunkDocs) -> &KeyedMap<K, Vec<u32>>,
    dst: &mut KeyedMap<K, RoaringBitmap>,
) {
    for (ci, ch) in chunks.iter().enumerate() {
        let base = offsets[ci];
        for (k, docs) in pick(ch) {
            let _ = dst.entry(k.clone()).or_default().append(docs.iter().map(|&d| base + d));
        }
    }
}

/// Puts the segment together from what the threads made of their documents.
fn finalize_chunks_to_segment(
    raw_bytes: u64,
    pool: &rayon::ThreadPool,
    threads: usize,
    chunks: Vec<ChunkOutput>,
    own: Option<OwnValues<'_>>,
    index_dir: &Path,
    schema: &IndexSchema,
) -> io::Result<SegmentMeta> {
    let (mut docs, mut tables, mut lists) = (Vec::new(), Vec::new(), Vec::new());
    let mut lens = Vec::with_capacity(chunks.iter().map(|c| c.lens.len()).sum());
    for chunk in chunks {
        lists.push((lens.len() as u32, chunk.postings));
        lens.extend_from_slice(&chunk.lens);
        docs.push(chunk.docs);
        tables.push(chunk.words);
    }
    let lists = Lists::Chunks(lists);
    write_segment(raw_bytes, pool, threads, docs, own, &lens, tables, lists, index_dir, schema)
}

type SortedSpellings<'a> = Vec<SortedSpelling<'a>>;

/// The spellings of all tables in order, each once. `marks` tells what is known of one in a table
/// (`infix`), or `None` when it goes. It is
/// asked after `meanwhile` has run, beside the sorting.
fn sort_surfaces<T: Send>(
    tables: &[WordTable],
    num_s: usize,
    meanwhile: impl FnOnce() -> T + Send,
    marks: impl Fn(WordRef) -> Option<u8> + Sync,
) -> (T, SortedSpellings<'_>) {
    let sort = || {
        let shards =
            WordShards::new(tables, num_s, |table| table.surf_entries.len(), WordTable::surf_bytes);
        let sorted: Vec<_> = (0..num_s).into_par_iter().map(|shard| shards.sorted(shard)).collect();
        (shards, sorted)
    };
    let (done, (shards, sorted)) = rayon::join(meanwhile, sort);
    let dedupe = |words: Vec<WordRef>| {
        let mut out = Vec::new();
        for same in words.chunk_by(|a, b| shards.cmp(*a, *b).is_eq()) {
            let Some(marks) = same.iter().filter_map(|&w| marks(w)).reduce(|a, b| a | b) else {
                continue;
            };
            let word = text(shards.word(same[0]));
            let WordRef { chunk, at, .. } = same[0];
            let table = &tables[usize::from(chunk)];
            let term = table.term_bytes(table.surf_entries[at as usize].2 .0 as usize);
            let term = (term != word.as_bytes()).then(|| text(term));
            out.push(SortedSpelling { word, term, marks, chunk, at });
        }
        out
    };
    let deduped: Vec<Vec<_>> = sorted.into_par_iter().map(dedupe).collect();
    let mut merged = Vec::with_capacity(deduped.iter().map(Vec::len).sum());
    for shard in deduped {
        merged.extend(shard);
    }
    merged.par_sort_unstable_by(|a, b| a.word.cmp(b.word));
    (done, merged)
}

/// Writes a segment. `lens` has the word counts of the fields of each document, `tables` the words,
/// and `lists` their postings.
#[expect(clippy::too_many_arguments, reason = "the parts of a segment")]
fn write_segment(
    raw_bytes: u64,
    pool: &rayon::ThreadPool,
    threads: usize,
    mut chunks: Vec<ChunkDocs>,
    own: Option<OwnValues<'_>>,
    lens: &[[u16; 4]],
    tables: Vec<WordTable>,
    lists: Lists<'_>,
    index_dir: &Path,
    schema: &IndexSchema,
) -> io::Result<SegmentMeta> {
    let mut docids_builder = DocIdWriter::new();
    let mut global_docs = 0u32;
    let mut chunk_offsets = Vec::with_capacity(chunks.len());
    for ch in &chunks {
        chunk_offsets.push(global_docs);
        global_docs += ch.doc_ids.len() as u32;
        docids_builder.push_slice(&ch.doc_ids);
    }
    let sum = |field: usize| lens.iter().map(|len| u64::from(len[field])).sum::<u64>();
    let (sum_t, sum_c, sum_b, sum_h) = (sum(0), sum(1), sum(2), sum(3));

    // Zonemap bounds over the documents written here. Chunk year keys span the nonzero years
    // (`DocPacker::add` lists only those; year-0 documents join the year-0 bitmap in
    // `roaring.bin` through `add_rest`), so a chunk whose year lists cover fewer documents
    // than it holds has year-0 documents and 0 folds into both bounds.
    let (year_min, year_max) = chunks.iter().fold((None::<u32>, None::<u32>), |(lo, hi), ch| {
        let fold = |(lo, hi): (Option<u32>, Option<u32>), y: &u32| {
            (Some(lo.map_or(*y, |lo| lo.min(*y))), Some(hi.map_or(*y, |hi| hi.max(*y))))
        };
        let covered: usize = ch.years.values().map(Vec::len).sum();
        let (lo, hi) = ch.years.keys().fold((lo, hi), fold);
        if covered < ch.doc_ids.len() {
            fold((lo, hi), &0)
        } else {
            (lo, hi)
        }
    });

    let avgdl_title = (sum_t as f32) / (global_docs.max(1) as f32);
    let avgdl_code = (sum_c as f32) / (global_docs.max(1) as f32);
    let avgdl_body = (sum_b as f32) / (global_docs.max(1) as f32);
    let avgdl_heading = (sum_h as f32) / (global_docs.max(1) as f32);

    // Run two finalization tracks concurrently on `pool`:
    // Track A: Roaring filter merge + `docids.bin` + `docstore.bin`/`.idx` + `roaring.bin` I/O
    // Track B: the spellings, and the sharded postings and positions (`postings.bin`,
    // `positions.bin`). A build does one after the other, so that only one of the two tables of
    // sorted words is in memory. In a merge of lists, reading them tells which spellings stay.
    let num_s = (threads * 2).clamp(16, 64);
    let block_size = DOC_STORE_BLOCK_SIZE;
    let mut io_res: io::Result<()> = Ok(());
    let mut own_res: io::Result<()> = Ok(());
    let own_of_chunks: Vec<_> = chunks
        .iter_mut()
        .filter_map(|ch| Some((ch.doc_ids.len() as u32, ch.own.take()?)))
        .collect();
    let write_own = || {
        if let Some(own) = own {
            return own::file::write(index_dir, schema, global_docs, own.sources, own.places);
        }
        let tables: Vec<_> = own_of_chunks.iter().map(|(_, own)| Source::Table(own)).collect();
        let in_turn = || {
            let of_chunk = |(at, &(docs, _)): (usize, &(u32, _))| (0..docs).map(move |d| (at, d));
            Box::new(own_of_chunks.iter().enumerate().flat_map(of_chunk))
                as Box<dyn Iterator<Item = _>>
        };
        own::file::write(index_dir, schema, global_docs, &tables, &in_turn)
    };
    let mut terms_res: io::Result<EncodedTermsResult<'_>> = Ok((Vec::new(), Vec::new()));
    let mut sorted_surfaces = SortedSpellings::new();

    pool.scope(|s| {
        let tables_ref = &tables;
        let lists_ref = &lists;
        let offsets_ref = &chunk_offsets;
        let io_slot = &mut io_res;
        let terms_slot = &mut terms_res;
        let surf_slot = &mut sorted_surfaces;

        if !schema.fields.own.is_empty() {
            let (own_slot, write_own) = (&mut own_res, &write_own);
            s.spawn(move |_| *own_slot = write_own());
        }

        // Track A: Filter maps + docids + docstore + roaring writes
        s.spawn(move |_| {
            let mut tenants_bm: KeyedMap<u32, RoaringBitmap> = KeyedMap::default();
            let mut statuses_bm: KeyedMap<String, RoaringBitmap> = KeyedMap::default();
            let mut categories_bm: KeyedMap<String, RoaringBitmap> = KeyedMap::default();
            let mut years_bm: KeyedMap<u32, RoaringBitmap> = KeyedMap::default();

            rayon::scope(|rs| {
                let chunks_ref = &chunks;
                let (t_bm, st_bm, cat_bm, y_bm) =
                    (&mut tenants_bm, &mut statuses_bm, &mut categories_bm, &mut years_bm);
                rs.spawn(move |_| {
                    merge_filter_map(chunks_ref, offsets_ref, |ch| &ch.tenants, t_bm);
                });
                rs.spawn(move |_| {
                    merge_filter_map(chunks_ref, offsets_ref, |ch| &ch.statuses, st_bm);
                    add_rest(st_bm, global_docs);
                });
                rs.spawn(move |_| {
                    merge_filter_map(chunks_ref, offsets_ref, |ch| &ch.categories, cat_bm);
                    add_rest(cat_bm, global_docs);
                });
                rs.spawn(move |_| {
                    merge_filter_map(chunks_ref, offsets_ref, |ch| &ch.years, y_bm);
                    add_rest(y_bm, global_docs);
                });
            });

            *io_slot = (|| -> io::Result<()> {
                let mut docstore_writer = BufWriter::with_capacity(
                    512 * 1024,
                    File::create(index_dir.join("docstore.bin"))?,
                );
                let mut docstore_offset = 0u64;
                let mut docstore_blocks: Vec<(u64, u32)> = Vec::new();
                let names = chunks.first().map(|ch| Arc::clone(&ch.names)).unwrap_or_default();
                for ch in chunks {
                    for &(rel_off, blen) in &ch.docstore_blocks {
                        docstore_blocks.push((docstore_offset + rel_off, blen));
                    }
                    docstore_offset += ch.docstore.len();
                    ch.docstore.move_to(&mut docstore_writer)?;
                }
                docids_builder.write_to_file(&index_dir.join("docids.bin"))?;
                docstore_writer.flush()?;
                write_docstore_index(&index_dir.join("docstore.idx"), &docstore_blocks, &names)?;
                write_roaring_binary(
                    &index_dir.join("roaring.bin"),
                    &mut tenants_bm,
                    &mut statuses_bm,
                    &mut categories_bm,
                    &mut years_bm,
                )
            })();
        });

        s.spawn(move |_| {
            let encode = || {
                encode_final_sharded(
                    threads,
                    tables_ref,
                    lists_ref,
                    lens,
                    schema,
                    avgdl_title,
                    avgdl_code,
                    avgdl_body,
                    avgdl_heading,
                    index_dir,
                )
            };
            if let Lists::Segments(lists) = lists_ref {
                let marks = |w| lists.marks(tables_ref, w);
                (*terms_slot, *surf_slot) = sort_surfaces(tables_ref, num_s, encode, marks);
            } else {
                let marks = |w: WordRef| {
                    Some(tables_ref[usize::from(w.chunk)].surf_entries[w.at as usize].2 .1)
                };
                *surf_slot = sort_surfaces(tables_ref, num_s, || (), marks).1;
                *terms_slot = encode();
            }
        });
    });

    io_res?;
    own_res?;
    let (all_terms, all_title_terms) = terms_res?;

    let ((), (dict_zst, infix_zst, (unique_stems, unique_surfaces))) = pool.join(
        || drop(lists),
        || {
            let number = |table: u16, at: u32| {
                tables[usize::from(table)].forms.numbers[at as usize].load(Ordering::Relaxed)
            };
            let number = schema.typed_words_first.then_some(&number as _);
            let (term_dict, infix_dict) =
                build_dicts(&all_terms, &all_title_terms, &sorted_surfaces, number);
            let counts = (all_terms.len() as u32, infix_dict.len() as u32);
            let (dz, iz) = rayon::join(|| term_dict.serialize_zstd(), || infix_dict.pack());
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
        avgdl_heading,
        unique_stems,
        unique_surfaces,
        docstore_block_size: block_size as u16,
        raw_bytes,
        word_rules: WORD_RULES,
        has_sums: true,
        own_fields: schema.fields.own.len() as u32,
        typed_words: schema.typed_words_first,
        year_min,
        year_max,
        // `all_terms` is the sorted dictionary content, so its ends bound every stem in it.
        first_term: all_terms.first().map_or_else(String::new, |(t, _, _)| (*t).to_owned()),
        last_term: all_terms.last().map_or_else(String::new, |(t, _, _)| (*t).to_owned()),
    };
    fs::write(
        index_dir.join("meta.json"),
        serde_json::to_vec_pretty(&meta).map_err(io::Error::other)?,
    )?;
    pool.install(|| write_sums(index_dir, &sums_of_blocks(index_dir)?))?;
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
    build_segment_from_docs_with_older_dict(docs, None, index_dir, schema, num_threads, None)
}

/// Blocks of documents that a dictionary is learned from.
pub(crate) const DICT_SAMPLE_BLOCKS: usize = 96;

/// The dictionary of an existing segment.
#[derive(Debug, Clone, Copy)]
pub struct OlderDict<'a> {
    pub path: &'a Path,
    /// Whether to use it even when there are enough documents to learn a new one from. Learning takes
    /// as long as packing tens of thousands of documents, and saves little space.
    pub is_enough: bool,
}

/// Parallel segment builder that can take over an existing segment's `docstore.dict` by a hard link.
/// It does so also when `docs` has fewer than the 8 blocks that a new one is learned from.
/// `numbers` has the number of each document, if it is not the `id` there.
pub fn build_segment_from_docs_with_older_dict<D: Borrow<DocInput> + Sync>(
    docs: &[D],
    numbers: Option<&[u64]>,
    index_dir: &Path,
    schema: &IndexSchema,
    num_threads: usize,
    older_dict: Option<OlderDict<'_>>,
) -> io::Result<SegmentMeta> {
    fs::create_dir_all(index_dir)?;
    if docs.is_empty() {
        return build_empty_segment(index_dir, schema);
    }
    let threads = (docs.len() / 512).clamp(1, crate::threads_for(num_threads));
    let pool =
        rayon::ThreadPoolBuilder::new().num_threads(threads).build().map_err(io::Error::other)?;

    let number = |at: usize| numbers.map_or_else(|| docs[at].borrow().id, |of| of[at]);
    let mut seen_ids = KeyedSet::with_capacity_and_hasher(docs.len(), KeyedState::default());
    let mut newest: Vec<usize> = (0..docs.len()).rev().collect();
    let mut replaced = Vec::new();
    newest.retain(|&at| {
        let is_newest = seen_ids.insert(number(at));
        if !is_newest {
            replaced.push(at);
        }
        is_newest
    });
    drop(seen_ids);
    if schema.fields.has_text_ids() && !replaced.is_empty() {
        // Two texts can have one number. Then the older document is no version of the newer one.
        let numbered = |&at: &usize| (number(at), &*docs[at].borrow().key);
        let kept: KeyedMap<u64, &str> = newest.iter().map(numbered).collect();
        for (number, old) in replaced.iter().map(numbered) {
            if kept[&number] != old {
                return Err(crate::ingest::key_clash(old));
            }
        }
    }
    // Read once, as both the order and `fields.bin` need the values.
    let size = docs.len().div_ceil(threads);
    let place = |at: usize| (at / size, (at % size) as u32);
    let table = |docs: &[D]| {
        let (mut table, mut rows) = (Table::default(), Rows::default());
        for doc in docs {
            let doc = doc.borrow();
            let extra = Extras::read(&doc.extra);
            table.push(schema, [&doc.title, &doc.code, &doc.body, &doc.heading], &extra)?;
            table.keep_key();
            rows.add(&extra);
        }
        io::Result::Ok((table, rows))
    };
    let (tables, rows): (Vec<Table>, Vec<Rows>) = if schema.fields.own.is_empty() {
        Default::default()
    } else {
        let read =
            pool.install(|| docs.par_chunks(size).map(table).collect::<io::Result<Vec<_>>>());
        read?.into_iter().unzip()
    };
    let order = pool.install(|| {
        let key = |at: usize| {
            let (doc, (table, place)) = (docs[at].borrow(), place(at));
            let table = tables.get(table).filter(|table| table.is_ordered());
            let own = table.and_then(|table| table.sort_key(place));
            let key = own.unwrap_or_else(|| key_without_fields(doc));
            ((doc.tenant_id, key, number(at)), at)
        };
        let mut order: Vec<(CanonicalKey, usize)> = newest.into_par_iter().map(key).collect();
        order.par_sort_unstable_by_key(|&(key, _)| key);
        order
    });
    let indices: Vec<usize> = order.into_iter().map(|(_, at)| at).collect();
    let sources: Vec<Source<'_>> = tables.iter().map(Source::Table).collect();
    let places = || Box::new(indices.iter().map(|&at| place(at))) as Box<dyn Iterator<Item = _>>;
    let own = (!tables.is_empty()).then_some(OwnValues { sources: &sources, places: &places });
    let meta = build_ordered(
        indices.len(),
        indices.iter().map(|&i| est_doc_raw_bytes(docs[i].borrow()) as u64).sum(),
        |places| {
            indices[places].iter().map(|&i| {
                let mut doc = DocInputBorrowed::from_doc(docs[i].borrow());
                doc.id = number(i);
                let (of, at) = place(i);
                if let Some(row) = rows.get(of).and_then(|rows| rows.get(at as usize)) {
                    doc.extra = row;
                }
                Ok(doc)
            })
        },
        own,
        index_dir,
        schema,
        &pool,
        threads,
        older_dict,
    )?;
    drop(pool);
    Ok(meta)
}

/// Writes `docstore.dict`, learned from some of the documents or taken from an older segment, and
/// gives its bytes. Also gives the names that the blocks leave out.
fn learn_dict<'a, I>(
    total: usize,
    read: impl Fn(Range<usize>) -> I,
    index_dir: &Path,
    block_size: usize,
    older_dict: Option<OlderDict<'_>>,
) -> io::Result<(Vec<u8>, Arc<[u8]>)>
where
    I: Iterator<Item = io::Result<DocInputBorrowed<'a>>>,
{
    let names = stored::names_of(&read(0..block_size.min(total)).collect::<io::Result<Vec<_>>>()?);
    let dict_dst = index_dir.join("docstore.dict");
    // Unlink any crash-leftover hard-linked dictionary before writing so an older segment's inode
    // can never be overwritten in place.
    match fs::remove_file(&dict_dst) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let older = older_dict.and_then(|d| Some((d, fs::read(d.path).ok()?)));
    let is_enough = older.as_ref().is_some_and(|(d, bytes)| d.is_enough && !bytes.is_empty());
    let mut zstd_dict = Vec::new();
    if !is_enough {
        zstd_dict = train_docstore_dict_from_docs(total, &read, block_size, &names)?;
    }
    match older {
        Some((older, bytes)) if zstd_dict.is_empty() && !bytes.is_empty() => {
            if fs::hard_link(older.path, &dict_dst).is_err() {
                fs::write(&dict_dst, &bytes)?;
            }
            zstd_dict = bytes;
        }
        _ => fs::write(&dict_dst, &zstd_dict)?,
    }
    Ok((zstd_dict, names))
}

/// Builds a segment from `total` documents. `read` gives those at some places of the final order,
/// so that they need not be in memory all at once.
#[expect(clippy::too_many_arguments, reason = "what to build, where and with what")]
fn build_ordered<'a, I>(
    total: usize,
    raw_bytes: u64,
    read: impl Fn(Range<usize>) -> I + Sync,
    own: Option<OwnValues<'_>>,
    index_dir: &Path,
    schema: &IndexSchema,
    pool: &rayon::ThreadPool,
    threads: usize,
    older_dict: Option<OlderDict<'_>>,
) -> io::Result<SegmentMeta>
where
    I: Iterator<Item = io::Result<DocInputBorrowed<'a>>>,
{
    let block_size = DOC_STORE_BLOCK_SIZE;
    let (zstd_dict, names) = learn_dict(total, &read, index_dir, block_size, older_dict)?;
    let docstore_cdict = (!zstd_dict.is_empty()).then(|| PackDict::new(&zstd_dict));

    let ranges = partition_count(total, threads, block_size);
    let chunk_results: Vec<io::Result<ChunkOutput>> = pool.install(|| {
        ranges
            .par_iter()
            .map(|&(s, e)| {
                let dict = docstore_cdict.as_ref();
                process_chunk_docs(
                    e - s,
                    &mut read(s..e),
                    schema,
                    dict,
                    &names,
                    own.is_none(),
                    None,
                )
            })
            .collect()
    });
    let mut chunks = Vec::with_capacity(chunk_results.len());
    for res in chunk_results {
        chunks.push(res?);
    }
    finalize_chunks_to_segment(raw_bytes, pool, threads, chunks, own, index_dir, schema)
}

#[inline]
fn est_doc_raw_bytes(d: &DocInput) -> usize {
    d.title.len()
        + d.heading.len()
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
    order: CanonicalKey,
    raw_bytes: u32,
    /// Where it is: the source and its place there.
    source: u32,
    doc: u32,
}

fn texts_of(segments: &[Arc<MmapSegment>]) -> Vec<&StoredSegment> {
    segments.iter().map(|segment| &***segment).collect()
}

/// The live documents of some blocks, in their order. `own` has the own fields of the source, if they are
/// known to be right.
fn read_merge_keys(
    pool: &rayon::ThreadPool,
    schema: &IndexSchema,
    sources: &[&StoredSegment],
    source: usize,
    dead: Option<&SegmentTombstones>,
    blocks: Range<usize>,
    own: Option<&OwnFile>,
) -> io::Result<Vec<MergeKey>> {
    let seg = &sources[source];
    let own_keys = own.and_then(SortKeys::new);
    let of_block = |block: usize| {
        let base = (block * seg.docstore_block_size()) as u32;
        let is_live = |slot: usize| dead.is_none_or(|ts| !ts.contains(base + slot as u32));
        let slots = seg.slots(block);
        // Nothing is read of a block without live documents, so a damaged one does not matter.
        if !(0..slots).any(is_live) {
            return Ok(Vec::new());
        }
        let key = |slot: usize, order: CanonicalKey, raw_bytes: usize| MergeKey {
            order,
            raw_bytes: u32::try_from(raw_bytes).unwrap_or(u32::MAX),
            source: source as u32,
            doc: base + slot as u32,
        };
        if let Some(keys) = &own_keys {
            if let Some(sizes) = seg.customers_and_sizes(block)? {
                if sizes.len() != slots {
                    return Err(corrupt_block(block));
                }
                let live = sizes.into_iter().enumerate().filter(|&(slot, _)| is_live(slot));
                let key = |(slot, (customer, size)): (usize, (u32, usize))| {
                    let doc = base + slot as u32;
                    key(slot, (customer, keys.of(doc), seg.external_id(doc)), size)
                };
                return Ok(live.map(key).collect());
            }
        }
        let docs = seg.decode_stored_block(block, is_live)?;
        let places: Vec<_> = (0..slots).filter(|&slot| is_live(slot)).collect();
        if docs.len() != places.len() {
            return Err(corrupt_block(block));
        }
        let docs = docs.iter().zip(places);
        let of_doc = |(d, slot)| key(slot, canonical_key(&schema.fields, d), est_doc_raw_bytes(d));
        io::Result::Ok(docs.map(of_doc).collect::<Vec<_>>())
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
    sources: &'a [&'a StoredSegment],
    dead: &'a [SegmentTombstones],
    keys: &'a [MergeKey],
) -> impl Iterator<Item = io::Result<DocInputBorrowed<'static>>> + 'a {
    let mut wanted = vec![(u32::MAX, 0); sources.len()];
    for key in keys {
        let (first, last) = &mut wanted[key.source as usize];
        *first = key.doc.min(*first);
        *last = key.doc.max(*last);
    }
    let mut open: Vec<(usize, Vec<(u32, DocInputBorrowed<'static>)>)> =
        sources.iter().map(|_| (usize::MAX, Vec::new())).collect();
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
            let found = sources[source].read_stored_block(block, is_wanted);
            let places = (0..size).filter(|&slot| is_wanted(slot)).map(|slot| base + slot as u32);
            *docs = places.zip(found?).collect();
            *is_open = block;
        }
        let at = docs.iter().position(|(doc, _)| *doc == key.doc);
        let (_, doc) = docs.swap_remove(at.ok_or_else(|| corrupt_block(block))?);
        Ok(doc)
    })
}

/// Streaming wave-bounded compaction: reads the order of the documents from docstore blocks in
/// parallel batches, and each document again when it is written. The words come from the lists of the
/// old segments, or from the texts when those lists cannot be used. Writes each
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
    older_dict: Option<OlderDict<'_>>,
    stop: &AtomicBool,
) -> io::Result<Vec<String>> {
    let texts = texts_of(segments);
    let (lists, out) = (Some(segments), (root_dir, next_seg_id));
    into_waves(&texts, lists, tombstones, out, schema, num_threads, older_dict, stop)
}

/// The same with all words taken from the texts, for segments of any format.
pub(crate) fn rebuild_segments_into_waves(
    segments: &[&StoredSegment],
    tombstones: &[SegmentTombstones],
    root_dir: &Path,
    next_seg_id: &AtomicU64,
    schema: &IndexSchema,
    num_threads: usize,
) -> io::Result<Vec<String>> {
    let (out, never) = ((root_dir, next_seg_id), AtomicBool::new(false));
    into_waves(segments, None, tombstones, out, schema, num_threads, None, &never)
}

#[expect(clippy::too_many_arguments, reason = "the two functions above, for both kinds of source")]
fn into_waves(
    segments: &[&StoredSegment],
    lists: Option<&[Arc<MmapSegment>]>,
    tombstones: &[SegmentTombstones],
    (root_dir, next_seg_id): (&Path, &AtomicU64),
    schema: &IndexSchema,
    num_threads: usize,
    older_dict: Option<OlderDict<'_>>,
    stop: &AtomicBool,
) -> io::Result<Vec<String>> {
    const DECODE_BATCH_BLOCKS: usize = 256;

    // Without the right IDs, no list can be made again from the documents.
    segments.iter().try_for_each(|segment| segment.check_ids())?;
    // The values of own fields come from the columns. When one is damaged, they are read from the documents,
    // which makes it again.
    let own: Option<Vec<&OwnFile>> =
        lists.and_then(|lists| lists.iter().map(|segment| segment.whole_own(schema)).collect());
    let own_sources: Vec<Source<'_>> =
        own.iter().flatten().map(|own| Source::Segment(own)).collect();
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

    let threads = (est_total / 512).clamp(1, crate::threads_for(num_threads));
    let pool =
        rayon::ThreadPoolBuilder::new().num_threads(threads).build().map_err(io::Error::other)?;

    let mut wave: Vec<MergeKey> = Vec::with_capacity(est_total.min(COMPACT_WAVE_MAX_DOCS));
    let mut wave_bytes = 0usize;
    let mut emitted: Vec<String> = Vec::new();

    let flush_wave = |wave: &mut Vec<MergeKey>,
                      wave_bytes: &mut usize,
                      emitted: &mut Vec<String>,
                      span: Range<(usize, u32)>|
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
        let mut seen = KeyedSet::with_capacity_and_hasher(wave.len(), KeyedState::default());
        let mut keys: Vec<MergeKey> =
            wave.iter().rev().filter(|k| seen.insert(k.order.2)).copied().collect();
        drop(seen);
        let threads = (wave.len() / 512).clamp(1, threads);
        *wave = Vec::new();
        pool.install(|| keys.par_sort_unstable_by_key(|k| k.order));
        let places = || {
            Box::new(keys.iter().map(|key| (key.source as usize, key.doc)))
                as Box<dyn Iterator<Item = _>>
        };
        let own = own.is_some().then_some(OwnValues { sources: &own_sources, places: &places });
        let merge = || {
            let Some(lists) = lists else { return Ok(None) };
            merge_lists::build(
                lists, tombstones, &keys, own, span, &seg_dir, schema, &pool, threads, older_dict,
            )
        };
        let is_built = if let Ok(built) = catch_unwind(AssertUnwindSafe(merge)) {
            built?.is_some()
        } else {
            merge_lists::report("a list is damaged");
            false
        };
        if !is_built {
            build_ordered(
                keys.len(),
                keys.iter().map(|k| u64::from(k.raw_bytes)).sum(),
                |places| read_for_merge(segments, tombstones, &keys[places]),
                own,
                &seg_dir,
                schema,
                &pool,
                threads,
                older_dict,
            )?;
        }
        *wave_bytes = 0;
        Ok(())
    };

    let run = (|| -> io::Result<()> {
        // Where the wave begins: a source and a document there.
        let mut start = (0, 0);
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
                let own = own.as_ref().map(|own| own[seg_idx]);
                for key in read_merge_keys(&pool, schema, segments, seg_idx, dead, b..end_b, own)? {
                    wave_bytes += key.raw_bytes as usize;
                    wave.push(key);
                    if wave.len() >= COMPACT_WAVE_MAX_DOCS || wave_bytes >= WAVE_TARGET_BYTES {
                        let end = (seg_idx, key.doc + 1);
                        flush_wave(&mut wave, &mut wave_bytes, &mut emitted, start..end)?;
                        start = end;
                    }
                }
                b = end_b;
            }
        }
        let end = (segments.len(), 0);
        flush_wave(&mut wave, &mut wave_bytes, &mut emitted, start..end)?;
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
fn encode_final_sharded<'a>(
    threads: usize,
    tables: &'a [WordTable],
    source: &Lists<'_>,
    lens: &[[u16; 4]],
    schema: &IndexSchema,
    avgdl_title: f32,
    avgdl_code: f32,
    avgdl_body: f32,
    avgdl_heading: f32,
    index_dir: &Path,
) -> io::Result<EncodedTermsResult<'a>> {
    // Fine-grained sharding (4× threads, 64..=128) eliminates Zipfian tail-straggler shards where
    // several top-frequency terms collide onto a single core.
    let num_shards = (threads * 4).clamp(64, 128);

    let shards =
        WordShards::new(tables, num_shards, |table| table.term_spans.len(), WordTable::term_bytes);
    // Precompute per-document BM25F length denominators once per doc instead of per posting.
    let avg_t = avgdl_title.max(1.0);
    let avg_c = avgdl_code.max(1.0);
    let avg_b = avgdl_body.max(1.0);
    let doc_norms: Vec<[f32; 3]> = lens
        .iter()
        .map(|l| {
            [
                (1.0 - B_TITLE + B_TITLE * (f32::from(l[0]) / avg_t)).max(0.1),
                (1.0 - B_CODE + B_CODE * (f32::from(l[1]) / avg_c)).max(0.1),
                (1.0 - B_BODY + B_BODY * (f32::from(l[2]) / avg_b)).max(0.1),
            ]
        })
        .collect();
    // Each worker takes the next shard, so they are ready about in the order they are written in, and
    // few wait in memory.
    let next_shard = AtomicUsize::new(0);
    let writer = Mutex::new(ShardWriter::create(index_dir)?);
    (0..threads.min(num_shards)).into_par_iter().with_max_len(1).try_for_each(|_| {
        let mut lists = ListEncoder::default();
        // The same without what is not in a title, for Pass-1 title-first search.
        let mut title_lists = ListEncoder::default();
        let mut room = MergeRoom::default();
        let (mut words, mut forms) = (WordForms::default(), [(); 2].map(|()| NewForms::default()));
        loop {
            let shard_i = next_shard.fetch_add(1, Ordering::Relaxed);
            if shard_i >= num_shards {
                source.finish(&room);
                return Ok::<_, io::Error>(());
            }
            let mut metas = Vec::new();
            let mut title_metas = Vec::new();
            let too_long = |term: &str, len: usize| {
                let why = format!("term '{term}' postings ({len} B) exceeds 32 MiB segment limit");
                io::Error::new(io::ErrorKind::InvalidData, why)
            };

            for of_term in shards.sorted(shard_i).chunk_by(|a, b| shards.cmp(*a, *b).is_eq()) {
                let term = text(shards.word(of_term[0]));
                let mut max_tf_t = 0u8;
                let mut max_tf_c = 0u8;
                let mut max_tf_b = 0u8;
                let mut max_tf_h = 0u8;
                let has_forms = schema.typed_words_first && find_words(&mut words, tables, of_term);
                if has_forms {
                    source.choose_usual(tables, of_term, &mut words);
                    for forms in &mut forms {
                        forms.begin(words.usual);
                    }
                }
                let each = |doc: u32, tf: Counts, positions: &[u32]| {
                    max_tf_t = max_tf_t.max(tf.title.min(255) as u8);
                    max_tf_c = max_tf_c.max(tf.code.min(255) as u8);
                    max_tf_b = max_tf_b.max(tf.body.min(255) as u8);
                    let qtf = if tf.heading == 0 {
                        let n = &doc_norms[doc as usize];
                        pack_bm25f_tf_3_norms(
                            schema,
                            // As for documents in memory, and as the lengths of the fields.
                            tf.title.min(u32::from(u16::MAX)),
                            tf.code.min(u32::from(u16::MAX)),
                            tf.body.min(u32::from(u16::MAX)),
                            n[0],
                            n[1],
                            n[2],
                        )
                    } else {
                        let l = &lens[doc as usize];
                        max_tf_h = max_tf_h.max(tf.heading.min(255) as u8);
                        pack_bm25f_tf(
                            schema,
                            tf.title.min(u32::from(u16::MAX)),
                            tf.code.min(u32::from(u16::MAX)),
                            tf.body.min(u32::from(u16::MAX)),
                            tf.heading.min(u32::from(u16::MAX)),
                            f32::from(l[0]),
                            f32::from(l[1]),
                            f32::from(l[2]),
                            f32::from(l[3]),
                            avgdl_title,
                            avgdl_code,
                            avgdl_body,
                            avgdl_heading,
                        )
                    };
                    lists.push(doc, qtf, positions.iter().copied());
                    if tf.title != 0 {
                        let in_title =
                            positions.iter().copied().filter(|p| p.trailing_zeros() >= 2);
                        title_lists.push(doc, qtf, in_title);
                    }
                };
                if has_forms {
                    let forms = Some((&words, &mut forms));
                    source.read::<true>(tables, of_term, &mut room, forms, each);
                } else {
                    source.read::<false>(tables, of_term, &mut room, None, each);
                }
                // Of a word that all documents have in the same spelling, nothing is written.
                let numbers = if has_forms { forms[0].numbers(words.len()) } else { Vec::new() };
                let has_forms = numbers.iter().any(|&number| number != 0);
                if has_forms {
                    number_forms(&words, &numbers, tables, of_term);
                }
                // A search reads a word of one place from its own entry, and never looks here.
                let mut in_one_place = false;
                if let Some(meta) = lists.finish().map_err(|len| too_long(term, len))? {
                    in_one_place = meta.is_pulsed();
                    if has_forms && !in_one_place {
                        lists.append(|out| forms[0].write(&numbers, out));
                    }
                    metas.push((term, meta, [max_tf_t, max_tf_c, max_tf_b, max_tf_h]));
                }
                if let Some(meta) = title_lists.finish().map_err(|len| too_long(term, len))? {
                    if has_forms && !meta.is_pulsed() {
                        title_lists.append(|out| forms[1].write(&numbers, out));
                    }
                    if !in_one_place {
                        title_metas.push((term, meta));
                    }
                }
                forms.iter_mut().for_each(NewForms::give_back);
            }
            let (postings, positions) = lists.take();
            let (title_postings, title_positions) = title_lists.take();
            let shard = ShardEncoded {
                metas,
                postings,
                positions,
                title_metas,
                title_postings,
                title_positions,
            };
            writer.lock().add(shard_i, shard)?;
        }
    })?;
    Ok(writer.into_inner().finish())
}

/// The spellings of a word in all tables that have it. `false` when it has only one.
fn find_words<'a>(words: &mut WordForms<'a>, tables: &'a [WordTable], of_term: &[WordRef]) -> bool {
    let table = |w: &WordRef| &tables[usize::from(w.chunk)];
    if of_term.iter().all(|w| table(w).is_term_alone(w.at)) {
        return false;
    }
    let of_table = |w: &WordRef| {
        let table = table(w);
        let form = |at: u32| (table.surf_entries[at as usize].2 .2, table.surf_bytes(at as usize));
        table.forms(w.at).map(form)
    };
    words.find(of_term.iter().map(of_table))
}

/// Keeps the numbers of the spellings of a word for `infix.zst`.
fn number_forms(words: &WordForms<'_>, numbers: &[u8], tables: &[WordTable], of_term: &[WordRef]) {
    for (from, w) in of_term.iter().enumerate() {
        let table = &tables[usize::from(w.chunk)];
        for at in table.forms(w.at) {
            let form = table.surf_entries[at as usize].2 .2;
            let number = words.of(from, &[form]).next().map_or(0, |at| numbers[usize::from(at)]);
            table.forms.numbers[at as usize].store(number, Ordering::Relaxed);
        }
    }
}

/// Writes the shards of a segment one after another, in their order, as soon as each is ready.
struct ShardWriter<'a> {
    /// `postings.bin`, `positions.bin`, `title_postings.bin` and `title_positions.bin`, and how long
    /// each is.
    files: [(File, u64); 4],
    next: usize,
    /// Shards that were ready before the one that is next.
    early: BTreeMap<usize, ShardEncoded<'a>>,
    terms: Vec<(&'a str, TermMeta, [u8; 4])>,
    title_terms: Vec<(&'a str, TermMeta)>,
}

impl<'a> ShardWriter<'a> {
    fn create(index_dir: &Path) -> io::Result<Self> {
        let file = |name| io::Result::Ok((File::create(index_dir.join(name))?, 0));
        Ok(Self {
            files: [
                file("postings.bin")?,
                file("positions.bin")?,
                file("title_postings.bin")?,
                file("title_positions.bin")?,
            ],
            next: 0,
            early: BTreeMap::new(),
            terms: Vec::new(),
            title_terms: Vec::new(),
        })
    }

    fn add(&mut self, at: usize, shard: ShardEncoded<'a>) -> io::Result<()> {
        self.early.insert(at, shard);
        while let Some(shard) = self.early.remove(&self.next) {
            self.next += 1;
            let lists =
                [&shard.postings, &shard.positions, &shard.title_postings, &shard.title_positions];
            let mut starts = [0u32; 4];
            for ((start, (file, len)), bytes) in starts.iter_mut().zip(&mut self.files).zip(lists) {
                *start = *len as u32;
                *len += bytes.len() as u64;
                if *len > u64::from(u32::MAX) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "segment postings or positions exceeded 4 GiB u32 offset bound",
                    ));
                }
                file.write_all(bytes)?;
            }
            let moved = |mut meta: TermMeta, postings: u32, positions: u32| {
                if !meta.is_pulsed() {
                    meta.postings_offset += postings;
                    meta.positions_offset += positions;
                }
                meta
            };
            self.terms.extend(
                shard.metas.into_iter().map(|(t, m, tf)| (t, moved(m, starts[0], starts[1]), tf)),
            );
            self.title_terms.extend(
                shard.title_metas.into_iter().map(|(t, m)| (t, moved(m, starts[2], starts[3]))),
            );
        }
        Ok(())
    }

    fn finish(self) -> EncodedTermsResult<'a> {
        let (mut terms, mut title_terms) = (self.terms, self.title_terms);
        rayon::join(
            || terms.par_sort_unstable_by(|a, b| a.0.cmp(b.0)),
            || title_terms.par_sort_unstable_by(|a, b| a.0.cmp(b.0)),
        );
        (terms, title_terms)
    }
}

#[derive(Debug, Clone, Copy)]
struct SortLineKey<O> {
    order: O,
    ext_id: u64,
    start: u32,
    end: u32,
}

#[derive(Deserialize)]
struct IdOfLine {
    id: u64,
}

#[inline]
pub fn pack_status_key(s: &str) -> u64 {
    let b = s.as_bytes();
    if b.len() <= 8 {
        let mut buf = [0u8; 8];
        buf[..b.len()].copy_from_slice(b);
        u64::from_be_bytes(buf)
    } else {
        // It decides an order that is stored, so it is the same in every process.
        FxBuildHasher.hash_one(b) | 1
    }
}

/// The ID of a line that begins with it. Of any other line, serde reads it.
fn leading_id(line: &[u8]) -> Option<u64> {
    let digits = line.strip_prefix(br#"{"id":"#)?.trim_ascii_start();
    let end = digits.iter().position(|b| !b.is_ascii_digit())?;
    let is_whole = matches!(digits[end], b',' | b'}' | b' ');
    std::str::from_utf8(&digits[..end]).ok().filter(|_| is_whole)?.parse().ok()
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

fn wrong_line(e: serde_json::Error) -> io::Error {
    let why = format!("invalid JSONL document (expected numeric `id` and texts): {e}");
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// Packs the documents of a chunk for `docstore.bin`, in order.
struct DocPacker<'c, 'a> {
    docs: ChunkDocs,
    schema: &'c IndexSchema,
    count: usize,
    block_size: usize,
    packer: Packer<'c>,
    batch: Vec<DocInputBorrowed<'a>>,
    raw: Vec<u8>,
    scratch: Vec<u8>,
    /// Compressed bytes of the next full block, copied from a segment whose dictionary and stored
    /// names are this segment's, in place of packing the batch again. Set by a merge that keeps the
    /// block's documents together.
    verbatim: Option<Vec<u8>>,
}

impl<'c, 'a> DocPacker<'c, 'a> {
    /// For `count` documents, whose own fields are read here if `reads_own`. `aside` is where a file can hold
    /// their blocks (`PackedDocs`).
    fn new(
        count: usize,
        schema: &'c IndexSchema,
        dict: Option<&'c PackDict>,
        names: &Arc<[u8]>,
        reads_own: bool,
        aside: Option<PathBuf>,
    ) -> Self {
        let block_size = DOC_STORE_BLOCK_SIZE;
        let docs = ChunkDocs {
            doc_ids: Vec::with_capacity(count),
            docstore: PackedDocs {
                bytes: Vec::with_capacity((count * 32).min(PackedDocs::PIECE)),
                path: aside,
                ..PackedDocs::default()
            },
            docstore_blocks: Vec::with_capacity(count.div_ceil(block_size)),
            names: Arc::clone(names),
            tenants: KeyedMap::default(),
            statuses: KeyedMap::default(),
            categories: KeyedMap::default(),
            years: KeyedMap::default(),
            own: (reads_own && !schema.fields.own.is_empty()).then(Box::default),
        };
        Self {
            docs,
            schema,
            count,
            block_size,
            packer: Packer::new(dict),
            batch: Vec::with_capacity(block_size),
            raw: Vec::with_capacity(block_size * 512),
            scratch: Vec::with_capacity(block_size * 512),
            verbatim: None,
        }
    }

    /// Takes these compressed bytes as the next full block, instead of packing its documents.
    /// The caller has checked that they hold exactly those documents, in order, packed with this
    /// segment's dictionary and stored names.
    fn set_verbatim_block(&mut self, bytes: &[u8]) {
        self.verbatim = Some(bytes.to_vec());
    }

    fn add(&mut self, doc: DocInputBorrowed<'a>) -> io::Result<()> {
        let docs = &mut self.docs;
        if let Some(own) = &mut docs.own {
            let extra = doc.extra.json();
            own.push(
                self.schema,
                [&doc.title, &doc.code, &doc.body, &doc.heading],
                &Extras::read(&extra),
            )?;
        }
        let local_doc = docs.doc_ids.len() as u32;
        docs.doc_ids.push(doc.id);
        docs.tenants.entry(doc.tenant_id).or_default().push(local_doc);
        // `add_rest` adds those without a value.
        for (text, map) in
            [(&doc.status, &mut docs.statuses), (&doc.category, &mut docs.categories)]
        {
            if let Some(v) = map.get_mut(text.as_ref()) {
                v.push(local_doc);
            } else if !text.is_empty() {
                map.insert(text.as_ref().to_owned(), vec![local_doc]);
            }
        }
        if doc.year > 0 {
            docs.years.entry(doc.year).or_default().push(local_doc);
        }

        self.batch.push(doc);
        // Only the last chunk of a segment can end with a smaller block.
        if self.batch.len() == self.block_size || docs.doc_ids.len() == self.count {
            let off = docs.docstore.len();
            // A verbatim block holds a full block only; a shorter last block is packed again.
            let verbatim =
                (self.batch.len() == self.block_size).then(|| self.verbatim.take()).flatten();
            match verbatim {
                Some(bytes) => docs.docstore.bytes.extend_from_slice(&bytes),
                None => encode_doc_block_borrowed_into(
                    &mut self.packer,
                    &self.batch,
                    &docs.names,
                    &mut self.raw,
                    &mut self.scratch,
                    &mut docs.docstore.bytes,
                )?,
            }
            let packed = docs.docstore.len() - off;
            docs.docstore_blocks.push((off, u32::try_from(packed).map_err(|_| too_much_text())?));
            self.batch.clear();
            docs.docstore.put_aside()?;
        }
        Ok(())
    }
}

/// Splits the documents of a chunk into words.
fn process_chunk_docs(
    count: usize,
    docs: &mut dyn Iterator<Item = io::Result<DocInputBorrowed<'_>>>,
    schema: &IndexSchema,
    docstore_cdict: Option<&PackDict>,
    names: &Arc<[u8]>,
    reads_own: bool,
    aside: Option<PathBuf>,
) -> io::Result<ChunkOutput> {
    let keep_forms = schema.typed_words_first;
    let analyzer = Analyzer::new(schema.language);
    let mut packer = DocPacker::new(count, schema, docstore_cdict, names, reads_own, aside);
    let mut lens = Vec::with_capacity(count);

    let mut term_map: ArenaStrMap<()> = ArenaStrMap::with_capacity(4096);
    // In an index that keeps the spellings apart, each has a list of its own, and they become one when
    // the segment is written.
    let mut postings = PackedLists::default();
    // How many spellings each term has so far, and the term of each spelling.
    let (mut form_counts, mut term_of): (Vec<u16>, Vec<u32>) = (Vec::new(), Vec::new());
    // Surface -> (its list, what is known of it, number among the spellings of the term): eliminates ~99.5% of Snowball calls and all
    // per-string heap allocations during build!
    let mut surface_cache: ArenaStrMap<(u32, u8, u16)> = ArenaStrMap::with_capacity(4096);

    // Packed u64 sort key: `(list << 32) | ep` for single-register sort comparisons.
    let mut doc_term_entries: Vec<u64> = Vec::with_capacity(128);

    for doc_res in docs {
        let doc = doc_res?;

        let local_doc = lens.len() as u32;
        doc_term_entries.clear();
        let mut field_lens = [0u16; 4];

        let fields: &[(&str, u8)] = if doc.heading.is_empty() {
            &[
                (doc.title.as_ref(), IN_TITLE_CODE),
                (doc.code.as_ref(), IN_TITLE_CODE),
                (doc.body.as_ref(), 0u8),
            ]
        } else {
            &[
                (doc.title.as_ref(), IN_TITLE_CODE),
                (doc.code.as_ref(), IN_TITLE_CODE),
                (doc.body.as_ref(), 0u8),
                (doc.heading.as_ref(), IN_HEADING),
            ]
        };
        for (field_idx, &(text, of_field)) in fields.iter().enumerate() {
            if text.is_empty() {
                continue;
            }
            let mut field_len = 0u16;
            Analyzer::tokenize_raw_lower_packed(text, |surf, p, written| {
                field_len = field_len.saturating_add(1);
                let list = if let Some(entry) = surface_cache.get_mut(surf) {
                    if of_field != 0 {
                        entry.1 |= of_field;
                    }
                    if let Some(written) = written.filter(|_| entry.1 & HAS_ACCENTS == 0) {
                        entry.1 |= if has_accents(written, surf) { HAS_ACCENTS } else { 0 };
                    }
                    entry.0
                } else {
                    let tid = analyzer.with_stem_lower(surf, |stem| {
                        if let Some(id) = term_map.get_idx(stem) {
                            id as u32
                        } else {
                            term_map.insert(stem, ()) as u32
                        }
                    });
                    let (mut list, mut form) = (tid, 0);
                    if keep_forms {
                        list = term_of.len() as u32;
                        term_of.push(tid);
                        form_counts.resize(term_map.entries.len(), 0);
                        let count = &mut form_counts[tid as usize];
                        form = *count;
                        *count = (*count + 1).min(MOST_NUMBERS);
                    }
                    let accents = written.is_some_and(|written| has_accents(written, surf));
                    let marks = of_field | if accents { HAS_ACCENTS } else { 0 };
                    surface_cache.insert(surf, (list, marks, form));
                    list
                };
                let ep = (p << 2) | (field_idx as u32);
                doc_term_entries.push((u64::from(list) << 32) | u64::from(ep));
            });
            field_lens[field_idx] = field_len;
        }

        lens.push(field_lens);
        let lists = if keep_forms { surface_cache.len() } else { term_map.len() };
        while postings.len() < lists {
            postings.add_list();
        }

        doc_term_entries.sort_unstable();
        for entries in doc_term_entries.chunk_by(|a, b| a >> 32 == b >> 32) {
            postings.push((entries[0] >> 32) as usize, local_doc, entries)?;
        }

        packer.add(doc)?;
    }

    let (term_bytes, term_spans) = term_map.into_flat();
    let (surf_bytes, mut surf_entries) = surface_cache.into_flat();
    for ((.., (list, ..)), term) in surf_entries.iter_mut().zip(term_of) {
        *list = term;
    }

    let forms = FormsOfTerms::default();
    let mut words = WordTable { term_bytes, term_spans, surf_bytes, surf_entries, forms };
    if keep_forms {
        words.find_forms();
    }
    Ok(ChunkOutput { docs: packer.docs, words, postings, lens })
}

/// Trains a 32 KiB docstore Zstd dictionary from up to 96 strided blocks of in-memory docs.
fn train_docstore_dict_from_docs<'a, I>(
    total: usize,
    read: impl Fn(Range<usize>) -> I,
    block_size: usize,
    names: &[u8],
) -> io::Result<Vec<u8>>
where
    I: Iterator<Item = io::Result<DocInputBorrowed<'a>>>,
{
    let num_blocks = total / block_size;
    if num_blocks < 8 {
        return Ok(Vec::new());
    }
    let sample_count = num_blocks.min(DICT_SAMPLE_BLOCKS);
    let step = (num_blocks / sample_count).max(1);
    let mut samples: Vec<Vec<u8>> = Vec::with_capacity(sample_count);
    let mut raw_buf = Vec::with_capacity(block_size * 512);
    for s in 0..sample_count {
        let base = s * step * block_size;
        let batch = read(base..base + block_size).collect::<io::Result<Vec<_>>>()?;
        if !is_large_block(&batch) {
            stored::pack(&batch, names, &mut raw_buf);
            samples.push(raw_buf.clone());
        }
    }
    #[cfg(not(target_family = "wasm"))]
    return Ok(zstd::dict::from_samples(&samples, 32 * 1024).unwrap_or_default());
    #[cfg(target_family = "wasm")]
    return Ok(Vec::new());
}

/// Trains a 32 KiB docstore Zstd dictionary using up to 96 blocks strided evenly across the file. Also gives the
/// names that the blocks leave out.
fn train_docstore_dict_from_jsonl(
    reader: &impl ReadLines,
    data: &[u8],
    block_size: usize,
) -> (Vec<u8>, Arc<[u8]>) {
    let mut samples: Vec<Vec<u8>> = Vec::with_capacity(DICT_SAMPLE_BLOCKS);
    let mut names = Arc::default();
    let len = data.len();
    if len == 0 {
        return (Vec::new(), names);
    }
    let stride = (len / DICT_SAMPLE_BLOCKS).max(1);
    let mut raw_buf = Vec::with_capacity(block_size * 512);
    let mut batch: Vec<DocInputBorrowed<'_>> = Vec::with_capacity(block_size);

    let mut next_anchor = 0usize;
    while next_anchor < len && samples.len() < DICT_SAMPLE_BLOCKS {
        let mut pos = next_anchor;
        if pos > 0 {
            if let Some(off) = memchr::memchr(b'\n', &data[pos..]) {
                pos += off + 1;
            } else {
                pos = len;
            }
        }
        batch.clear();
        while pos < len && batch.len() < block_size {
            let end = match memchr::memchr(b'\n', &data[pos..]) {
                Some(off) => pos + off,
                None => len,
            };
            let line = &data[pos..end];
            pos = if end < len { end + 1 } else { len };
            if line.is_empty() {
                continue;
            }
            if let [b'[', rest @ ..] = line.trim_ascii() {
                if let Some(list) = rest.strip_suffix(b"]") {
                    crate::mapping::list_prefix(list, |at| {
                        let item = &list[at];
                        if !item.trim_ascii_start().starts_with(b"{") {
                            return false;
                        }
                        if let Ok(doc) = reader.read(item) {
                            batch.push(doc);
                        }
                        batch.len() < block_size
                    });
                }
            } else if let Ok(doc) = reader.read(line) {
                batch.push(doc);
            }
        }
        if next_anchor == 0 {
            names = stored::names_of(&batch);
        }
        if batch.len() == block_size && !is_large_block(&batch) {
            stored::pack(&batch, &names, &mut raw_buf);
            samples.push(raw_buf.clone());
        }
        next_anchor = (next_anchor + stride).max(pos);
    }
    let is_enough = samples.len() >= 8;
    #[cfg(not(target_family = "wasm"))]
    let dict = is_enough.then(|| zstd::dict::from_samples(&samples, 32 * 1024).ok()).flatten();
    #[cfg(target_family = "wasm")]
    let dict: Option<Vec<u8>> = None;
    (dict.unwrap_or_default(), names)
}

fn compress_raw_block_into(
    packer: &mut Packer<'_>,
    raw: &[u8],
    comp_scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    #[cfg(target_family = "wasm")]
    {
        let _ = (packer, raw, comp_scratch, out);
        unreachable!("zstd is unavailable in wasm")
    }
    #[cfg(not(target_family = "wasm"))]
    {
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
}

fn text_bytes(doc: &DocInputBorrowed<'_>) -> usize {
    let DocInputBorrowed { category, status, code, title, heading, body, key, extra, .. } = doc;
    [category, status, code, title, heading, body, key].map(|text| text.len()).iter().sum::<usize>()
        + extra.len()
}

fn is_large_block(docs: &[DocInputBorrowed<'_>]) -> bool {
    docs.iter().map(text_bytes).sum::<usize>() > LARGE_BLOCK
}

fn too_much_text() -> io::Error {
    let why = "a document, or eight that are stored together, has more than 4 GiB of text";
    io::Error::new(io::ErrorKind::InvalidInput, why)
}

fn encode_doc_block_borrowed_into(
    packer: &mut Packer<'_>,
    slice: &[DocInputBorrowed<'_>],
    names: &[u8],
    raw_buf: &mut Vec<u8>,
    comp_scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    // Lengths are stored in four bytes. What else a block has is far less than 1 MiB.
    if slice.iter().any(|doc| text_bytes(doc) > u32::MAX as usize - LARGE_BLOCK) {
        return Err(too_much_text());
    }
    if slice.len() == 1 || !is_large_block(slice) {
        stored::pack(slice, names, raw_buf);
        compress_raw_block_into(packer, raw_buf, comp_scratch, out);
        return Ok(());
    }
    out.extend(ONE_BY_ONE_MAGIC);
    out.push(slice.len() as u8);
    let lens = out.len();
    out.resize(lens + 8 * slice.len(), 0);
    for (i, doc) in slice.iter().enumerate() {
        let start = out.len();
        stored::pack(std::slice::from_ref(doc), names, raw_buf);
        compress_raw_block_into(packer, raw_buf, comp_scratch, out);
        let len = u32::try_from(out.len() - start).map_err(|_| too_much_text())?;
        let sum = crc32fast::hash(&out[start..]);
        out[lens + 8 * i..][..4].copy_from_slice(&len.to_le_bytes());
        out[lens + 8 * i + 4..][..4].copy_from_slice(&sum.to_le_bytes());
    }
    Ok(())
}

/// A block of documents that are packed one by one.
#[derive(Default)]
struct OneByOne<'a> {
    /// Everything before the documents.
    head: &'a [u8],
    docs: &'a [u8],
    has_sums: bool,
}

impl<'a> OneByOne<'a> {
    /// `None` for a block of another kind. One that says another number of documents than `slots`, if that is
    /// known, has none.
    fn of(block: &'a [u8], slots: Option<usize>) -> Option<Self> {
        let has_sums = block.starts_with(&ONE_BY_ONE_MAGIC);
        if !has_sums && !block.starts_with(&ONE_BY_ONE_WITHOUT_SUMS) {
            return None;
        }
        let count = block.get(4).map(|&n| usize::from(n));
        let count = count.filter(|&n| slots.is_none_or(|slots| slots == n)).unwrap_or(0);
        let width = if has_sums { 8 } else { 4 };
        let parts = block.split_at_checked(5 + count * width);
        Some(parts.map_or_else(Self::default, |(head, docs)| Self { head, docs, has_sums }))
    }

    /// The packed document in this slot, if it is as it was written.
    fn doc(&self, slot: usize) -> Option<&'a [u8]> {
        let width = if self.has_sums { 8 } else { 4 };
        let number = |bytes: &[u8]| Some(u32::from_le_bytes(*bytes.first_chunk()?));
        let mut start = 0;
        for (at, entry) in self.head.get(5..)?.chunks_exact(width).enumerate() {
            let len = number(entry)? as usize;
            if at == slot {
                let doc = self.docs.get(start..)?.get(..len)?;
                let is_right = !self.has_sums || number(&entry[4..])? == crc32fast::hash(doc);
                return is_right.then_some(doc);
            }
            start += len;
        }
        None
    }
}

/// What the checksum of a block is of. Documents that are packed one by one have their own, as one is
/// read without the others.
fn summed(block: &[u8]) -> &[u8] {
    OneByOne::of(block, None).filter(|docs| docs.has_sums).map_or(block, |docs| docs.head)
}

/// The checksums of the blocks in a finished `docstore.bin`.
pub(crate) fn sums_of_blocks(index_dir: &Path) -> io::Result<Vec<u32>> {
    let files = SegmentSums::none();
    let index = MmapDocstoreIndex::open(files.file(index_dir, "docstore.idx")?)?;
    let blocks = files.file(index_dir, "docstore.bin")?;
    let sum = |at: usize| {
        let place = index.get(at);
        let block = place.and_then(|(from, len)| {
            blocks.raw().get(usize::try_from(from).ok()?..)?.get(..len as usize)
        });
        let block = block.ok_or_else(|| io::Error::other("docstore.idx names no block"))?;
        Ok(crc32fast::hash(summed(block)))
    };
    (0..index.count).into_par_iter().with_min_len(256).map(sum).collect()
}

/// `String::from_utf8_lossy` looks at one byte after the other, and `from_utf8` at many.
fn text_of(bytes: &[u8]) -> Cow<'_, str> {
    std::str::from_utf8(bytes).map_or_else(|_| String::from_utf8_lossy(bytes), Cow::Borrowed)
}

/// Writes where each block of `docstore.bin` is, and the names that the blocks leave out.
fn write_docstore_index(path: &Path, blocks: &[(u64, u32)], names: &[u8]) -> io::Result<()> {
    let end_off = blocks.last().map_or(0u64, |&(off, len)| off + u64::from(len));
    if u32::try_from(end_off).is_ok() {
        let mut out = Vec::with_capacity(8 + (blocks.len() + 1) * 4 + names.len());
        out.extend_from_slice(&DOCSTORE_IDX_V2_MAGIC.to_le_bytes());
        out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
        for &(off, _) in blocks {
            out.extend_from_slice(&(off as u32).to_le_bytes());
        }
        out.extend_from_slice(&(end_off as u32).to_le_bytes());
        out.extend_from_slice(names);
        return fs::write(path, &out);
    }
    let mut out = Vec::with_capacity(8 + (blocks.len() + 1) * 8 + names.len());
    out.extend_from_slice(&DOCSTORE_IDX_V2_U64_MAGIC.to_le_bytes());
    out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
    for &(off, _) in blocks {
        out.extend_from_slice(&off.to_le_bytes());
    }
    out.extend_from_slice(&end_off.to_le_bytes());
    out.extend_from_slice(names);
    fs::write(path, &out)
}

trait RoaringKey: Ord + Hash + Sized {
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
    map: &mut KeyedMap<K, RoaringBitmap>,
) -> io::Result<()> {
    buf.extend_from_slice(&(map.len() as u32).to_le_bytes());
    // In a fixed order, not that of the hash table.
    let mut sorted: Vec<_> = map.iter_mut().collect();
    sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));
    for (k, bm) in sorted {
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
    is_wanted: bool,
    doc_count: u32,
) -> io::Result<KeyedMap<K, RoaringBitmap>> {
    let n = read_u32_checked(buf, cur)? as usize;
    // Each has two lengths, or a number and a length. A damaged count must not reserve gigabytes.
    let most = (buf.len() - *cur) / 8;
    let mut m = KeyedMap::with_capacity_and_hasher(n.min(most), KeyedState::default());
    for _ in 0..n {
        let k = K::read_key(buf, cur)?;
        let sz = read_u32_checked(buf, cur)? as usize;
        let slice = buf.get(*cur..*cur + sz).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "roaring bitmap truncated")
        })?;
        if is_wanted {
            let bm = RoaringBitmap::deserialize_from(slice)?;
            if bm.max().is_some_and(|max| max >= doc_count) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "roaring bitmap contains a document ID past doc_count",
                ));
            }
            m.insert(k, bm);
        }
        *cur += sz;
    }
    Ok(m)
}

const ROARING_ZSTD_MAGIC: u32 = 0x5452_4232; // "TRB2"

fn write_roaring_binary(
    path: &Path,
    tenants: &mut KeyedMap<u32, RoaringBitmap>,
    statuses: &mut KeyedMap<String, RoaringBitmap>,
    categories: &mut KeyedMap<String, RoaringBitmap>,
    years: &mut KeyedMap<u32, RoaringBitmap>,
) -> io::Result<()> {
    #[cfg(target_family = "wasm")]
    {
        let _ = (path, tenants, statuses, categories, years);
        Err(io::Error::new(io::ErrorKind::Unsupported, "zstd is unavailable in wasm"))
    }
    #[cfg(not(target_family = "wasm"))]
    {
        let mut raw = Vec::with_capacity(64 * 1024);
        write_roaring_map(&mut raw, tenants)?;
        write_roaring_map(&mut raw, statuses)?;
        write_roaring_map(&mut raw, categories)?;
        write_roaring_map(&mut raw, years)?;
        let comp = zstd::bulk::compress(&raw, 3)?;
        let mut out = Vec::with_capacity(4 + comp.len());
        out.extend_from_slice(&ROARING_ZSTD_MAGIC.to_le_bytes());
        out.extend_from_slice(&comp);
        fs::write(path, &out)
    }
}

/// Compact per-segment customer runs decoded from `roaring.bin`'s leading `tenants` map without
/// populating `roaring_lazy` or deserializing `statuses`, `categories`, or `years`.
#[derive(Debug)]
pub(crate) enum TenantRuns {
    One(u32),
    Runs(Vec<(u32, u32, u32)>),
}

/// Lazily loaded Roaring filter/facet bitmap maps decoded from `roaring.bin` on first use.
#[derive(Debug, Default)]
pub struct RoaringMaps {
    pub tenants: KeyedMap<u32, RoaringBitmap>,
    pub statuses: KeyedMap<String, RoaringBitmap>,
    pub categories: KeyedMap<String, RoaringBitmap>,
    pub years: KeyedMap<u32, RoaringBitmap>,
}

#[cfg(test)]
thread_local! {
    static ROARING_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STORED_DOC_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_roaring_decodes() {
    ROARING_DECODES.set(0);
}

#[cfg(test)]
pub(crate) fn roaring_decodes() -> usize {
    ROARING_DECODES.get()
}

#[cfg(test)]
pub(crate) fn reset_stored_doc_decodes() {
    STORED_DOC_DECODES.set(0);
}

#[cfg(test)]
pub(crate) fn stored_doc_decodes() -> usize {
    STORED_DOC_DECODES.get()
}

fn read_roaring(file: &Checked, with_categories: bool, doc_count: u32) -> io::Result<RoaringMaps> {
    decode_roaring_slice(file.all()?, with_categories, doc_count)
}

fn decode_roaring_slice(
    file_bytes: &[u8],
    with_categories: bool,
    doc_count: u32,
) -> io::Result<RoaringMaps> {
    #[cfg(test)]
    ROARING_DECODES.set(ROARING_DECODES.get() + 1);
    if file_bytes.len() < 4
        || u32::from_le_bytes(file_bytes[0..4].try_into().unwrap()) != ROARING_ZSTD_MAGIC
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad roaring.bin magic"));
    }
    let raw = unpack_part(&file_bytes[4..])?;
    let mut c = 0usize;
    let tenants = read_roaring_map(&raw, &mut c, true, doc_count)?;
    let statuses = read_roaring_map(&raw, &mut c, true, doc_count)?;
    let categories = read_roaring_map(&raw, &mut c, with_categories, doc_count)?;
    let years = read_roaring_map(&raw, &mut c, true, doc_count)?;
    Ok(RoaringMaps { tenants, statuses, categories, years })
}

/// How many sort keys a segment takes from its stored documents before it reads `roaring.bin` to
/// make `SortRuns`. That takes as long as some hundred keys, so a program that opens an index for
/// a few searches is better off without.
const KEYS_UNPACKED: u32 = 256;

/// With at most so many years in a segment, the one of a document is found by asking each.
const FEW_YEARS: usize = 256;

/// The customer of every document and its `SortKey`. Documents that have the same follow each other in a
/// segment, so this holds only the first document of each run, with the values.
struct SortRuns {
    firsts: Vec<u32>,
    keys: Vec<(u32, SortKey)>,
    /// How many parts of each `SortKey` are right. The customers always are.
    parts: usize,
}

impl SortRuns {
    /// `None` when there are so many runs that they would take over half a byte per document and a few
    /// KiB, or when a document has no value or more than one. In a small segment nearly every document
    /// starts a run. With own fields, whose columns are quick to read, the customers are kept then, and the
    /// first part of the keys if that has few runs.
    fn new(maps: &RoaringMaps, own: Option<&OwnFile>, docs: u32) -> Option<Self> {
        let tenants = Self::runs(&maps.tenants, docs, |&t| t)?;
        let Some(own) = own else {
            let statuses = Self::runs(&maps.statuses, docs, |s| pack_status_key(s))?;
            let years = Self::runs(&maps.years, docs, |&y| u64::from(u32::MAX - y))?;
            return Self::join(&tenants, &statuses, &years, docs);
        };
        let of = |part| own::segment::sort_runs(own, part, Self::most(docs));
        let one = of(0);
        let with = |parts, one: &[_], two: &[_]| {
            Some(Self { parts, ..Self::join(&tenants, one, two, docs)? })
        };
        let whole = one.as_ref().and_then(|one| with(2, one, &of(1)?));
        let first = || one.as_ref().and_then(|one| with(1, one, &[(0, 0)]));
        whole.or_else(first).or_else(|| with(0, &[(0, 0)], &[(0, 0)]))
    }

    fn join(
        mut tenants: &[(u32, u32)],
        mut one: &[(u32, u64)],
        mut two: &[(u32, u64)],
        docs: u32,
    ) -> Option<Self> {
        let (mut firsts, mut keys) = (Vec::new(), Vec::new());
        loop {
            let (tenant, a, b) = (tenants.first()?, one.first()?, two.first()?);
            if firsts.len() == Self::most(docs) {
                return None;
            }
            firsts.push(tenant.0.max(a.0).max(b.0));
            keys.push((tenant.1, [a.1, b.1]));
            let ends = [
                tenants.get(1).map_or(u32::MAX, |run| run.0),
                one.get(1).map_or(u32::MAX, |run| run.0),
                two.get(1).map_or(u32::MAX, |run| run.0),
            ];
            let end = ends[0].min(ends[1]).min(ends[2]);
            if end == u32::MAX {
                firsts.shrink_to_fit();
                keys.shrink_to_fit();
                return Some(Self { firsts, keys, parts: 2 });
            }
            tenants = &tenants[usize::from(ends[0] == end)..];
            one = &one[usize::from(ends[1] == end)..];
            two = &two[usize::from(ends[2] == end)..];
        }
    }

    const fn most(docs: u32) -> usize {
        docs as usize / 64 + 1024
    }

    fn runs<K, V>(
        map: &KeyedMap<K, RoaringBitmap>,
        docs: u32,
        value: impl Fn(&K) -> V,
    ) -> Option<Vec<(u32, V)>> {
        let most = Self::most(docs);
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
        crate::sort::unstable_by(&mut found, |a, b| a.0.start().cmp(b.0.start()));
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

    /// The customer and key of a document, and the first document after it that starts another run.
    fn run(&self, doc: u32) -> ((u32, SortKey), u32) {
        let next = self.firsts.partition_point(|&first| first <= doc);
        (self.keys[next - 1], self.firsts.get(next).copied().unwrap_or(u32::MAX))
    }
}

/// Documents that one block can have. It says how many in a byte.
const MOST_IN_BLOCK: usize = u8::MAX as usize;

struct MmapDocstoreIndex {
    file: Checked,
    is_u64: bool,
    count: usize,
    names: Arc<[u8]>,
}

impl MmapDocstoreIndex {
    fn open(file: Checked) -> io::Result<Self> {
        file.try_slice(0, 8)?;
        let mmap = file.raw();
        if mmap.len() < 8 {
            return Err(file.why("truncated docstore.idx").into());
        }
        let magic = u32::from_le_bytes(mmap[0..4].try_into().unwrap());
        let count = u32::from_le_bytes(mmap[4..8].try_into().unwrap()) as usize;
        let is_u64 = match magic {
            DOCSTORE_IDX_V2_MAGIC => false,
            DOCSTORE_IDX_V2_U64_MAGIC => true,
            _ => return Err(file.why("bad docstore.idx magic").into()),
        };
        let end = 8 + (count + 1) * if is_u64 { 8 } else { 4 };
        let Some(len) = mmap.len().checked_sub(end) else {
            return Err(file.why("truncated docstore.idx").into());
        };
        let names = file.try_slice(end, len)?.into();
        Ok(Self { file, is_u64, count, names })
    }

    #[inline]
    fn get(&self, block_idx: usize) -> Option<(u64, u32)> {
        if block_idx >= self.count {
            return None;
        }
        let width = if self.is_u64 { 8 } else { 4 };
        let ends = self.file.try_slice(8 + block_idx * width, 2 * width).ok()?;
        let (from, to) = ends.split_at(width);
        let (from, to) = if self.is_u64 {
            (u64::from_le_bytes(from.try_into().ok()?), u64::from_le_bytes(to.try_into().ok()?))
        } else {
            let end = |b: &[u8]| Some(u64::from(u32::from_le_bytes(b.try_into().ok()?)));
            (end(from)?, end(to)?)
        };
        Some((from, u32::try_from(to.checked_sub(from)?).ok()?))
    }
}

/// One retained source segment's stored documents, hardlinked into a value-separated segment
/// as `values.<n>.bin` with its `docstore.idx` and dictionary beside it.
struct RetainedFile {
    bin: Checked,
    idx: MmapDocstoreIndex,
    doc_count: u32,
    block_size: usize,
    dict_file: Option<Checked>,
    ddict_lazy: OnceLock<Option<UnpackDict>>,
}

impl RetainedFile {
    fn packed_block(&self, block_idx: usize) -> Option<&[u8]> {
        let (off, len) = self.idx.get(block_idx)?;
        self.bin.raw().get(usize::try_from(off).ok()?..)?.get(..len as usize)
    }

    fn slots(&self, block_idx: usize) -> usize {
        self.block_size.min((self.doc_count as usize).saturating_sub(block_idx * self.block_size))
    }

    #[inline]
    fn ddict(&self) -> Option<&UnpackDict> {
        self.ddict_lazy
            .get_or_init(|| {
                let bytes = |file: &Checked| file.all().map_or_else(|_| Vec::new(), <[u8]>::to_vec);
                self.dict_file.as_ref().map(|f| UnpackDict::new(&bytes(f)))
            })
            .as_ref()
    }
}

/// How many bits a value in `0..count` needs; 0 when there is only one possible value.
#[inline]
const fn bits_for(count: u64) -> u32 {
    if count <= 1 {
        0
    } else {
        64 - (count - 1).leading_zeros()
    }
}

/// The per-document handles of a value-separated segment: `handles.bin` packs, for each
/// document in order, which retained file, block and slot in that block holds it, in
/// `file_bits + block_bits + slot_bits` bits (≈20 for the segments merges make).
struct Handles {
    file: Checked,
    retained: Vec<RetainedFile>,
    file_bits: u32,
    block_bits: u32,
    slot_bits: u32,
    /// Offset of the packed handles in `file`.
    data_at: usize,
}

impl Handles {
    /// `(retained file, block there, slot there)` of a document, or `None` when it is out of range.
    fn of(&self, doc: usize) -> Option<(usize, usize, usize)> {
        let total = self.file_bits + self.block_bits + self.slot_bits;
        let raw = self.file.raw();
        let bit = self.data_at * 8 + doc * total as usize;
        let mut window = [0u8; 8];
        let at = bit / 8;
        let avail = raw.len().checked_sub(at)?.min(8);
        window[..avail].copy_from_slice(&raw[at..at + avail]);
        let value = u64::from_le_bytes(window) >> (bit & 7);
        let slot = (value & ((1u64 << self.slot_bits) - 1)) as usize;
        let block = ((value >> self.slot_bits) & ((1u64 << self.block_bits) - 1)) as usize;
        let file = ((value >> (self.slot_bits + self.block_bits)) & ((1u64 << self.file_bits) - 1))
            as usize;
        (file < self.retained.len()).then_some((file, block, slot))
    }
}

struct FilterMapCache {
    /// So few entries that filters with the same hash do no harm, and each segment looks here in each search.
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
    if let Some(ref idf) = f.id_filter {
        b += std::mem::size_of::<crate::doc::IdFilter>();
        for v in [&idf.ids, &idf.exclude_ids].into_iter().flatten() {
            b += v.len() * std::mem::size_of::<u64>();
        }
        for v in [&idf.id_keys, &idf.exclude_id_keys].into_iter().flatten() {
            b += v.len() * std::mem::size_of::<String>();
            for s in v {
                b += s.len();
            }
        }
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
    let mut total = b + f.own.iter().map(own::OwnFilter::size).sum::<usize>();
    if let Some(ref groups) = f.any {
        total += std::mem::size_of::<Vec<Vec<FilterSpec>>>()
            + groups.len() * std::mem::size_of::<Vec<FilterSpec>>();
        for group in groups.iter() {
            for branch in group {
                total += filter_spec_approx_bytes(branch);
            }
        }
    }
    total
}

fn canonicalize_filter_key(filter: &FilterSpec) -> Cow<'_, FilterSpec> {
    let needs_u32 = filter.tenant_ids.as_ref().is_some_and(|v| !v.is_sorted());
    let needs_id = filter.id_filter.as_deref().is_some_and(|idf| {
        [&idf.ids, &idf.exclude_ids]
            .into_iter()
            .any(|opt| opt.as_ref().is_some_and(|v| !v.is_sorted()))
            || [&idf.id_keys, &idf.exclude_id_keys]
                .into_iter()
                .any(|opt| opt.as_ref().is_some_and(|v| !v.is_sorted()))
    });
    let needs_str = [
        &filter.statuses,
        &filter.exclude_statuses,
        &filter.categories,
        &filter.exclude_categories,
    ]
    .into_iter()
    .any(|opt| opt.as_ref().is_some_and(|v| !v.is_sorted()));
    if !needs_u32 && !needs_id && !needs_str {
        return Cow::Borrowed(filter);
    }
    let mut c = filter.clone();
    if let Some(ref mut v) = c.tenant_ids {
        crate::sort::unstable(v);
        v.dedup();
    }
    if let Some(ref mut idf) = c.id_filter {
        for v in [&mut idf.ids, &mut idf.exclude_ids].into_iter().flatten() {
            v.sort_unstable();
            v.dedup();
        }
        for v in [&mut idf.id_keys, &mut idf.exclude_id_keys].into_iter().flatten() {
            v.sort_unstable();
            v.dedup();
        }
    }
    for v in
        [&mut c.statuses, &mut c.exclude_statuses, &mut c.categories, &mut c.exclude_categories]
            .into_iter()
            .flatten()
    {
        crate::sort::unstable(v);
        v.dedup();
    }
    Cow::Owned(c)
}

/// Immutable memory-mapped TalonSearch segment (Segment Format v2.3).
pub struct MmapSegment {
    stored: StoredSegment,
    pub(crate) postings: Checked,
    pub(crate) positions: Checked,
    pub(crate) title_postings: Checked,
    pub(crate) title_positions: Checked,
    /// These two are errors if their first part is damaged.
    dict: Result<TermDict, Damaged>,
    infix: Result<InfixDict, Damaged>,
    roaring_file: Checked,
    roaring_lazy: OnceLock<RoaringMaps>,
    /// Why `roaring_lazy` is empty, if the file cannot be read.
    roaring_damage: OnceLock<Damaged>,
    #[cfg(test)]
    roaring_decodes: std::sync::atomic::AtomicUsize,
    sort_runs: OnceLock<Option<SortRuns>>,
    /// How many sort keys came from stored documents while `sort_runs` was not made.
    keys_unpacked: AtomicU32,
    filter_cache: RwLock<FilterMapCache>,
    /// The own fields, if the index has some, or why they cannot be read.
    own: Option<Box<Result<OwnFile, Damaged>>>,
}

/// The documents of a segment and their IDs, without the words that a search needs. `export` reads
/// them in formats that a search cannot use, so they can be opened by themselves.
pub struct StoredSegment {
    seg_id: u64,
    /// The name of its folder.
    name: String,
    pub meta: SegmentMeta,
    docstore: Checked,
    docids: Checked,
    docids_mode: u8,
    /// Packed offset width when `docids_mode` is `DOCID_MODE_PACKED`, else 0.
    docids_bits: u32,
    /// Packed permutation width when `docids_mode` is `DOCID_MODE_PACKED`, else 0.
    docids_perm_bits: u32,
    docids_monotonic: bool,
    /// Where the documents are listed in the order of their IDs, when that is another order.
    docids_perm_offset: usize,
    /// Set once the ID permutation has been checked on this mapping.
    docids_perm_checked: AtomicBool,
    pub min_ext_id: u64,
    pub max_ext_id: u64,
    docstore_idx: MmapDocstoreIndex,
    docstore_dict_file: Option<Checked>,
    docstore_ddict_lazy: OnceLock<Option<UnpackDict>>,
    /// The retained blocks its documents live in, when a merge separated values from this segment.
    handles: Option<Arc<Handles>>,
    /// Set once a damaged part was read.
    damaged: Arc<OnceLock<Damaged>>,
    /// Segments of earlier versions have no checksums.
    has_sums: bool,
}

impl Deref for MmapSegment {
    type Target = StoredSegment;

    #[inline]
    fn deref(&self) -> &StoredSegment {
        &self.stored
    }
}

impl fmt::Debug for StoredSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredSegment").field("meta", &self.meta).finish_non_exhaustive()
    }
}

impl fmt::Debug for MmapSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MmapSegment").field("meta", &self.meta).finish_non_exhaustive()
    }
}

impl MmapSegment {
    pub fn open(index_dir: &Path) -> io::Result<Self> {
        let sums = StoredSegment::open_sums(index_dir)?;
        let stored = StoredSegment::open_with(index_dir, &sums)?;
        let format = stored.meta.word_rules;
        if format != WORD_RULES {
            // `StoredSegment::open` has refused a newer one.
            let index = crate::quoted(index_dir.parent().unwrap_or(index_dir));
            let why = format!(
                "the index has format {format}, and this version of TalonSearch searches only format {WORD_RULES}; `talonsearch upgrade {index}` builds it again from its own texts, and so does `upgrade` in the library of a program"
            );
            return Err(io::Error::new(io::ErrorKind::InvalidData, why));
        }
        stored.check_sums(&sums)?;
        let open = |name| sums.file(index_dir, name);
        let (postings, positions) = (open("postings.bin")?, open("positions.bin")?);
        let title_postings = open("title_postings.bin")?;
        let title_positions = open("title_positions.bin")?;
        #[cfg(all(unix, not(target_family = "wasm")))]
        for file in [&postings, &positions, &title_postings, &title_positions] {
            file.advise_random();
        }

        // Keep open fds / mmaps for lazy files so live readers survive compaction unlinking old dirs.
        let (dict_file, infix_file) = (open("dict.zst")?, open("infix.zst")?);
        // Searches that need no words go on without them, and so does a merge.
        let dict = TermDict::open(dict_file).map_err(|e| sums.told("dict.zst", &e)).map(|mut d| {
            d.set_term_range(&stored.meta.first_term, &stored.meta.last_term);
            d
        });
        let infix = InfixDict::open(infix_file).map_err(|e| sums.told("infix.zst", &e));
        let roaring_file = open("roaring.bin")?;
        let (own_fields, docs) = (stored.meta.own_fields as usize, stored.meta.doc_count);
        let fields = (own_fields > 0).then(|| open(own::file::FILE)).transpose()?;
        let own = fields.map(|file| Box::new(OwnFile::open(file, own_fields, docs)));

        Ok(Self {
            stored,
            postings,
            positions,
            title_postings,
            title_positions,
            dict,
            infix,
            roaring_file,
            roaring_lazy: OnceLock::new(),
            roaring_damage: OnceLock::new(),
            #[cfg(test)]
            roaring_decodes: std::sync::atomic::AtomicUsize::new(0),
            sort_runs: OnceLock::new(),
            keys_unpacked: AtomicU32::new(0),
            filter_cache: RwLock::new(FilterMapCache {
                map: FxHashMap::default(),
                order: VecDeque::with_capacity(FILTER_CACHE_CAP),
                total_bytes: 0,
            }),
            own,
        })
    }

    /// Opens an immutable segment directly from verified byte slices inside an in-memory bundle.
    /// Works identically on native targets and `wasm32` with zero disk I/O or `mmap`.
    pub(crate) fn open_from_bytes(
        name: String,
        data: Arc<Vec<u8>>,
        entries: &FxHashMap<String, Range<usize>>,
    ) -> io::Result<Self> {
        let damaged: Arc<OnceLock<Damaged>> = Arc::default();
        let open_opt = |file_name: &'static str| -> io::Result<Checked> {
            let Some(range) = entries.get(file_name).cloned() else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("bundle is missing `{file_name}`"),
                ));
            };
            Ok(Checked::from_bytes(
                Arc::clone(&data),
                range,
                name.clone(),
                file_name,
                Arc::clone(&damaged),
            ))
        };
        let open_req = |file_name: &'static str| -> io::Result<Checked> {
            open_opt(file_name).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
                } else {
                    e
                }
            })
        };
        let open_dyn = |_: &str| -> io::Result<Checked> {
            Err(io::Error::new(io::ErrorKind::NotFound, "a bundle holds no retained value files"))
        };
        let stored = StoredSegment::open_with_loader(
            name.clone(),
            Arc::clone(&damaged),
            true,
            &open_opt,
            &open_req,
            &open_dyn,
        )?;
        let format = stored.meta.word_rules;
        if format != WORD_RULES {
            let why = if format > WORD_RULES {
                format!(
                    "bundle was made by a later version of TalonSearch (format {format}); this build supports format {WORD_RULES}"
                )
            } else {
                format!(
                    "bundle has format {format}, and this version of TalonSearch searches only format {WORD_RULES}; rebuild the bundle"
                )
            };
            return Err(io::Error::new(io::ErrorKind::InvalidData, why));
        }
        stored.validate_docids_perm()?;
        let (postings, positions) = (open_req("postings.bin")?, open_req("positions.bin")?);
        let title_postings = open_req("title_postings.bin")?;
        let title_positions = open_req("title_positions.bin")?;
        let mut dict = TermDict::open(open_req("dict.zst")?)?;
        dict.set_term_range(&stored.meta.first_term, &stored.meta.last_term);
        let infix = InfixDict::open(open_req("infix.zst")?)?;
        let roaring_file = open_req("roaring.bin")?;
        let (own_fields, docs) = (stored.meta.own_fields as usize, stored.meta.doc_count);
        let own = if own_fields > 0 {
            let file = open_req(own::file::FILE)?;
            let parsed = OwnFile::open(file, own_fields, docs).map_err(io::Error::from)?;
            Some(Box::new(Ok(parsed)))
        } else {
            None
        };
        Ok(Self {
            stored,
            postings,
            positions,
            title_postings,
            title_positions,
            dict: Ok(dict),
            infix: Ok(infix),
            roaring_file,
            roaring_lazy: OnceLock::new(),
            roaring_damage: OnceLock::new(),
            #[cfg(test)]
            roaring_decodes: std::sync::atomic::AtomicUsize::new(0),
            sort_runs: OnceLock::new(),
            keys_unpacked: AtomicU32::new(0),
            filter_cache: RwLock::new(FilterMapCache {
                map: FxHashMap::default(),
                order: VecDeque::with_capacity(FILTER_CACHE_CAP),
                total_bytes: 0,
            }),
            own,
        })
    }

    /// Whether this segment carries a `docstore.dict` file.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) const fn has_docstore_dict(&self) -> bool {
        self.stored.docstore_dict_file.is_some()
    }

    /// Whether this segment contains any live (non-tombstoned) external numeric ID strictly
    /// greater than `limit`.
    pub(crate) fn has_live_id_above(&self, limit: u64, dead: &SegmentTombstones) -> bool {
        if self.meta.doc_count == 0 {
            return false;
        }
        if dead.is_empty() {
            if self.max_ext_id > limit {
                return true;
            }
            return match self.docids_mode {
                DOCID_MODE_CONSECUTIVE => self
                    .min_ext_id
                    .checked_add(u64::from(self.meta.doc_count - 1))
                    .is_none_or(|max| max > limit),
                DOCID_MODE_U32_OFFSET => {
                    if self.min_ext_id.saturating_add(u64::from(u32::MAX)) <= limit {
                        false
                    } else {
                        (0..self.meta.doc_count).any(|d| self.external_id(d) > limit)
                    }
                }
                _ => (0..self.meta.doc_count).any(|d| self.external_id(d) > limit),
            };
        }
        match self.docids_mode {
            DOCID_MODE_CONSECUTIVE => {
                if self
                    .min_ext_id
                    .checked_add(u64::from(self.meta.doc_count - 1))
                    .is_some_and(|max| max <= limit)
                {
                    return false;
                }
                let first_above = if self.min_ext_id > limit {
                    0
                } else {
                    (limit - self.min_ext_id).saturating_add(1).min(u64::from(self.meta.doc_count))
                        as u32
                };
                (first_above..self.meta.doc_count).any(|d| !dead.contains(d))
            }
            DOCID_MODE_U32_OFFSET => {
                if self.min_ext_id.saturating_add(u64::from(u32::MAX)) <= limit {
                    false
                } else {
                    (0..self.meta.doc_count)
                        .any(|d| !dead.contains(d) && self.external_id(d) > limit)
                }
            }
            _ => (0..self.meta.doc_count).any(|d| !dead.contains(d) && self.external_id(d) > limit),
        }
    }

    /// Returns every segment file in bundle order for direct streaming bundle export without
    /// re-indexing or buffering all segment files simultaneously in RAM.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn verified_bundle_sources(
        &self,
    ) -> io::Result<Vec<crate::bundle::BundleSource<'_>>> {
        use crate::bundle::BundleSource;

        if let Some(why) = self.damaged.get() {
            return Err(why.clone().into());
        }
        if !self.has_sums {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cannot fast-export a segment without recorded checksums",
            ));
        }
        if self.has_docstore_dict() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "segments with docstore.dict must rebuild from live documents for bundle export",
            ));
        }
        self.stored.check_found()?;
        let mut files = Vec::with_capacity(SEGMENT_FILES.len());
        files.push(BundleSource::Checked(&self.postings));
        files.push(BundleSource::Checked(&self.positions));
        files.push(BundleSource::Checked(&self.title_postings));
        files.push(BundleSource::Checked(&self.title_positions));
        files.push(BundleSource::Checked(&self.stored.docstore));
        files.push(BundleSource::Checked(&self.stored.docstore_idx.file));
        files.push(BundleSource::Checked(&self.stored.docids));
        files.push(BundleSource::Checked(&self.roaring_file));
        let dict = self.dict.as_ref().map_err(|why| io::Error::from(why.clone()))?;
        files.push(BundleSource::Checked(dict.file()));
        let infix = self.infix.as_ref().map_err(|why| io::Error::from(why.clone()))?;
        files.push(BundleSource::Checked(infix.file()));
        let meta_bytes = serde_json::to_vec(&self.stored.meta).map_err(io::Error::other)?;
        files.push(BundleSource::Bytes("meta.json", meta_bytes));
        if let Some(own) = self.own.as_deref() {
            let own = own.as_ref().map_err(|why| io::Error::from(why.clone()))?;
            files.push(BundleSource::Checked(own.file()));
        }
        Ok(files)
    }

    /// The words of the documents. Ends the request when they cannot be read.
    #[inline]
    pub fn dict(&self) -> &TermDict {
        self.dict.as_ref().unwrap_or_else(|why| why.clone().stop())
    }

    /// Whether a merge would make files again that are damaged, or that nothing can check. Reads all of
    /// those which it can make.
    pub(crate) fn wants_merge(&self) -> bool {
        let lists = [
            &self.postings,
            &self.positions,
            &self.title_postings,
            &self.title_positions,
            &self.roaring_file,
        ];
        !self.has_sums
            || self.damaged.get().is_some()
            || self.dict.as_ref().map_or(true, |d| !d.is_whole())
            || self.infix.as_ref().map_or(true, |i| !i.is_whole())
            || self.check_own().is_err()
            || lists.into_iter().any(|file| file.all().is_err())
    }

    /// The values of the own fields, if the index has some. Ends the request when they cannot be read.
    pub(crate) fn own(&self) -> Option<&OwnFile> {
        let own = self.own.as_deref()?;
        Some(own.as_ref().unwrap_or_else(|why| why.clone().stop()))
    }

    /// The own fields, if this index has some and all of them are known to be as they were written.
    fn whole_own(&self, schema: &IndexSchema) -> Option<&OwnFile> {
        let own = self.own.as_deref()?.as_ref().ok()?;
        (self.has_sums && own.check().is_ok() && own.fits(schema)).then_some(own)
    }

    /// Reads all values of own fields.
    pub(crate) fn check_own(&self) -> Result<(), Damaged> {
        match self.own.as_deref() {
            Some(Ok(own)) => own.check(),
            Some(Err(why)) => Err(why.clone()),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    pub(crate) fn roaring_decodes(&self) -> usize {
        self.roaring_decodes.load(Ordering::Relaxed)
    }

    fn decode_roaring(&self, with_categories: bool) -> io::Result<RoaringMaps> {
        #[cfg(test)]
        self.roaring_decodes.fetch_add(1, Ordering::Relaxed);
        read_roaring(&self.roaring_file, with_categories, self.meta.doc_count)
    }

    /// Decodes only the leading `tenants` map of `roaring.bin` into compact sorted
    /// `(start, end_inclusive, tenant_id)` runs without initializing `roaring_lazy` or
    /// deserializing `statuses`, `categories`, or `years`.
    ///
    /// Returns `None` if `*remaining_runs == 0`, if `roaring.bin` cannot be verified or decoded,
    /// or if the segment exceeds `*remaining_runs`.
    pub(crate) fn decode_tenant_runs(
        &self,
        remaining_runs: &mut usize,
        ticks: &Ticks<'_>,
    ) -> Option<TenantRuns> {
        let budget = *remaining_runs;
        if budget == 0 {
            return None;
        }
        ticks.look();
        let file_bytes = self.roaring_file.all().ok()?;
        #[cfg(test)]
        {
            self.roaring_decodes.fetch_add(1, Ordering::Relaxed);
            ROARING_DECODES.set(ROARING_DECODES.get() + 1);
        }
        if file_bytes.len() < 4
            || u32::from_le_bytes(file_bytes[0..4].try_into().unwrap()) != ROARING_ZSTD_MAGIC
        {
            return None;
        }
        let raw = unpack_part(&file_bytes[4..]).ok()?;
        let mut c = 0usize;
        let n = read_u32_checked(&raw, &mut c).ok()? as usize;
        let doc_count = self.meta.doc_count;
        if n == 0 {
            return (doc_count == 0).then_some(TenantRuns::One(0));
        }
        if n > budget {
            return None;
        }
        if n == 1 {
            let tenant = u32::read_key(&raw, &mut c).ok()?;
            let sz = read_u32_checked(&raw, &mut c).ok()? as usize;
            let slice = raw.get(c..c.checked_add(sz)?)?;
            let bm = RoaringBitmap::deserialize_from(slice).ok()?;
            if bm.max().is_some_and(|max| max >= doc_count) {
                return None;
            }
            if bm.len() == u64::from(doc_count) {
                return Some(TenantRuns::One(tenant));
            }
            let mut runs = Vec::new();
            let mut it = bm.iter();
            while let Some(range) = it.next_range() {
                ticks.tick(1);
                if runs.len() >= budget {
                    return None;
                }
                runs.push((*range.start(), *range.end(), tenant));
            }
            *remaining_runs = budget.saturating_sub(runs.len());
            return Some(TenantRuns::Runs(runs));
        }
        let most = (raw.len().saturating_sub(c)) / 8;
        let mut runs = Vec::with_capacity(n.min(most));
        for _ in 0..n {
            ticks.tick(1);
            let tenant = u32::read_key(&raw, &mut c).ok()?;
            let sz = read_u32_checked(&raw, &mut c).ok()? as usize;
            let end = c.checked_add(sz)?;
            let slice = raw.get(c..end)?;
            c = end;
            let bm = RoaringBitmap::deserialize_from(slice).ok()?;
            if bm.max().is_some_and(|max| max >= doc_count) {
                return None;
            }
            let mut it = bm.iter();
            while let Some(range) = it.next_range() {
                ticks.tick(1);
                if runs.len() >= budget {
                    return None;
                }
                runs.push((*range.start(), *range.end(), tenant));
            }
        }
        crate::sort::unstable_by(&mut runs, |a, b| a.0.cmp(&b.0));
        *remaining_runs = budget.saturating_sub(runs.len());
        Some(TenantRuns::Runs(runs))
    }

    /// Lazily decodes `roaring.bin` on first filtered, faceted, or year-sorted query (0 ms / 0 B
    /// overhead on unfiltered cold CLI queries).
    #[inline]
    pub fn roaring(&self) -> &RoaringMaps {
        self.roaring_lazy.get_or_init(|| {
            self.decode_roaring(true).unwrap_or_else(|err| {
                let _ = self.roaring_damage.set(self.roaring_file.told(&err));
                RoaringMaps::default()
            })
        })
    }

    /// For whatever needs `roaring`. Without the bitmaps, a filter would find nothing, or leave out nothing.
    pub(crate) fn check_roaring(&self) -> io::Result<()> {
        self.roaring();
        match self.roaring_damage.get() {
            Some(why) => Err(why.clone().into()),
            None => Ok(()),
        }
    }

    /// An error when a filter needs the bitmaps or doc IDs and they cannot be read.
    pub(crate) fn check_filter(&self, filter: &FilterSpec) -> io::Result<()> {
        if filter.needs_roaring() {
            self.check_roaring()?;
        }
        if filter.has_ids() {
            self.check_ids()?;
        }
        Ok(())
    }

    /// The own fields, when some of them order the documents.
    fn own_order(&self) -> Option<&OwnFile> {
        self.own().filter(|own| own.is_ordered())
    }

    /// The year of each of these documents, for a search that sorts by it and so needs the bitmaps anyway.
    pub(crate) fn years(
        &self,
        docs: impl ExactSizeIterator<Item = u32> + Clone,
        ticks: &Ticks<'_>,
    ) -> Vec<u32> {
        let maps = self.roaring();
        if self.own_order().is_none() {
            let count = self.meta.doc_count;
            if let Some(runs) = self.sort_runs.get_or_init(|| SortRuns::new(maps, None, count)) {
                let year = |doc| u32::MAX - runs.run(doc).0 .1[1] as u32;
                return docs.map(year).collect();
            }
        }
        if maps.years.len() <= FEW_YEARS {
            let has = |doc| maps.years.iter().find(|(_, of_year)| of_year.contains(doc));
            return docs.map(|doc| has(doc).map_or(0, |(&year, _)| year)).collect();
        }
        // There can be as many years as documents, so they are read once for all of `docs`.
        let wanted: RoaringBitmap = docs.clone().collect();
        let mut found: FxHashMap<u32, u32> = FxHashMap::default();
        for (&year, of_year) in &maps.years {
            if found.len() == docs.len() {
                break;
            }
            ticks.tick(1);
            if !of_year.is_disjoint(&wanted) {
                for doc in of_year & &wanted {
                    found.entry(doc).or_insert(year);
                }
            }
        }
        docs.map(|doc| found.get(&doc).copied().unwrap_or(0)).collect()
    }

    /// Where a document goes among those with equal scores. The documents from there up to the number that
    /// comes with it differ only in their ID. When `allow_build_runs` is `false`, segments reuse
    /// already-initialized `sort_runs` or read stored documents directly without building `SortRuns`
    /// or decoding cold `roaring.bin`.
    pub(crate) fn canonical_key_with(
        &self,
        internal_doc: u32,
        allow_build_runs: bool,
        ticks: Option<&Ticks<'_>>,
    ) -> (CanonicalKey, u32) {
        let docs = self.meta.doc_count;
        let runs = match (self.sort_runs.get(), self.roaring_lazy.get()) {
            (Some(runs), _) => runs.as_ref(),
            (None, _) if !allow_build_runs => None,
            (None, Some(maps)) => {
                let new = || SortRuns::new(maps, self.own_order(), docs);
                self.sort_runs.get_or_init(new).as_ref()
            }
            (None, None) if self.keys_unpacked.fetch_add(1, Ordering::Relaxed) < KEYS_UNPACKED => {
                None
            }
            // The runs do not need the bitmaps to stay in memory.
            (None, None) => {
                let new = || {
                    let maps = self.decode_roaring(false).ok()?;
                    SortRuns::new(&maps, self.own_order(), docs)
                };
                self.sort_runs.get_or_init(new).as_ref()
            }
        };
        let ext_id = self.external_id(internal_doc);
        let run = runs.map(|runs| (runs.run(internal_doc), runs.parts));
        if let Some((((tenant, place), alike_to), 2)) = run {
            return ((tenant, place, ext_id), alike_to);
        }
        if let (Some((((tenant, [text, _]), _), 1)), Some(own)) = (run, self.own_order()) {
            if let Some(place) = own::segment::sort_key_after_text(own, text, internal_doc) {
                return ((tenant, place, ext_id), 0);
            }
        }
        let own = self.own_order().and_then(SortKeys::new).map(|keys| keys.of(internal_doc));
        if let (Some((((tenant, _), _), _)), Some(place)) = (run, own) {
            return ((tenant, place, ext_id), 0);
        }
        if let Some(ticks) = ticks {
            ticks.look();
        }
        let year_key = |year: u32| u64::from(u32::MAX - year);
        let (tenant, place) = self.get_doc_by_internal_id(internal_doc).map_or_else(
            // The bitmaps say the same of a document that cannot be read.
            |_| {
                let maps = self.roaring();
                let tenant = maps.tenants.iter().find(|(_, docs)| docs.contains(internal_doc));
                let status = maps.statuses.iter().find(|(_, docs)| docs.contains(internal_doc));
                let status = pack_status_key(status.map_or("", |(s, _)| s));
                let year = maps.years.iter().find(|(_, docs)| docs.contains(internal_doc));
                (tenant.map_or(0, |(&t, _)| t), [status, year_key(year.map_or(0, |(&y, _)| y))])
            },
            |d| (d.tenant_id, key_without_fields(&d)),
        );
        ((tenant, own.unwrap_or(place), ext_id), 0)
    }

    /// Returns already-loaded roaring bitmaps without decompressing `roaring.bin` on cold segments.
    #[inline]
    pub(crate) fn roaring_if_loaded(&self) -> Option<&RoaringMaps> {
        self.roaring_lazy.get()
    }

    /// Whether precomputed `SortRuns` are already cached on this segment (giving O(log runs)
    /// customer lookup with zero extra allocation).
    #[inline]
    pub(crate) fn has_sort_runs(&self) -> bool {
        matches!(self.sort_runs.get(), Some(Some(_)))
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn sort_runs_initialized(&self) -> bool {
        self.sort_runs.get().is_some()
    }

    /// Returns the `tenant_id` of `internal_doc` without allocating per-customer lookup tables:
    /// uses cached `SortRuns` when available, otherwise reads only the `CUSTOMER` column from the
    /// stored document block (falling back to scanning `roaring.tenants` with clock ticks if the
    /// docstore block cannot be read).
    pub(crate) fn customer_of_internal_id(&self, internal_doc: u32, ticks: &Ticks<'_>) -> u32 {
        if let Some(Some(runs)) = self.sort_runs.get() {
            return runs.run(internal_doc).0 .0;
        }
        ticks.look();
        self.customer_by_internal_id(internal_doc).unwrap_or_else(|_| {
            let maps = self.roaring();
            for (&tenant, docs) in &maps.tenants {
                ticks.tick(1);
                if docs.contains(internal_doc) {
                    return tenant;
                }
            }
            0
        })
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

    /// The spellings. Ends the request when they cannot be read.
    pub fn infix(&self) -> &InfixDict {
        self.infix.as_ref().unwrap_or_else(|why| why.clone().stop())
    }

    /// Resolves the compact title-only `TermMeta` for `(tid, full_meta)`, returning `None` if the
    /// term never occurs in `title`.
    #[inline]
    pub fn resolve_title_meta(&self, tid: u32, full_meta: TermMeta) -> Option<TermMeta> {
        if full_meta.is_pulsed() {
            ((full_meta.pulsed_tf() & 2) != 0).then_some(full_meta)
        } else {
            self.dict().lookup_title_meta(tid)
        }
    }
}

#[derive(Deserialize)]
struct Format {
    #[serde(default)]
    word_rules: u32,
}

/// The format of a segment, unless its `meta.json` is damaged.
pub(crate) fn format_of(index_dir: &Path) -> Option<u32> {
    let meta = SegmentSums::open(index_dir).ok()?.file(index_dir, "meta.json").ok()?;
    serde_json::from_slice::<Format>(meta.all().ok()?).ok().map(|format| format.word_rules)
}

/// Whether the segment says that its format came after this program.
pub(crate) fn is_of_later_version(index_dir: &Path) -> bool {
    // Not compared with checksums, which a later version may have in another form.
    let meta = crate::own_file::read_regular(&index_dir.join("meta.json")).ok();
    let format = meta.and_then(|meta| serde_json::from_slice::<Format>(&meta).ok());
    format.is_some_and(|format| format.word_rules > WORD_RULES)
}

impl StoredSegment {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Opens a segment of this format or an older one.
    pub fn open(index_dir: &Path) -> io::Result<Self> {
        let sums = Self::open_sums(index_dir)?;
        let segment = Self::open_with(index_dir, &sums)?;
        segment.check_sums(&sums)?;
        segment.validate_docids_perm()?;
        Ok(segment)
    }

    /// `open` for whoever wants all documents that are left. Without right checksums, it goes on and says why
    /// they are not there.
    pub(crate) fn open_what_is_left(
        index_dir: &Path,
    ) -> io::Result<(Self, SegmentSums, Option<io::Error>)> {
        Self::reject_later_version(index_dir)?;
        let (sums, why) = match SegmentSums::open(index_dir) {
            Err(e) if is_damaged(&e) || e.kind() == io::ErrorKind::InvalidData => {
                (SegmentSums::unknown(index_dir), Some(e))
            }
            sums => (sums?, None),
        };
        let segment = Self::open_with(index_dir, &sums)?;
        let why = why.or_else(|| segment.check_sums(&sums).err());
        Ok((segment, sums, why))
    }

    /// An error if the segment was written with checksums and has none.
    fn check_sums(&self, sums: &SegmentSums) -> io::Result<()> {
        if self.meta.has_sums && !sums.are_there() {
            return Err(sums.missing().into());
        }
        Ok(())
    }

    /// Whether everything that is read of it is compared with checksums.
    pub(crate) const fn has_sums(&self) -> bool {
        self.has_sums
    }

    fn reject_later_version(index_dir: &Path) -> io::Result<()> {
        if is_of_later_version(index_dir) {
            let why = format!(
                "the index was made by a later version of TalonSearch, and this one reads no format after {WORD_RULES}; use the version that made it, or a later one"
            );
            return Err(io::Error::new(io::ErrorKind::InvalidData, why));
        }
        Ok(())
    }

    /// The checksums of a segment that this version can read, as a later one may have them in another form.
    fn open_sums(index_dir: &Path) -> io::Result<SegmentSums> {
        Self::reject_later_version(index_dir)?;
        SegmentSums::open(index_dir)
    }

    fn open_with(index_dir: &Path, sums: &SegmentSums) -> io::Result<Self> {
        let open = |name| sums.file(index_dir, name);
        let open_dyn = |name: &str| sums.file_named(index_dir, name);
        Self::open_with_loader(
            index_dir.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            sums.damaged(),
            sums.are_there(),
            &open,
            &open,
            &open_dyn,
        )
    }

    fn open_with_loader(
        name: String,
        damaged: Arc<OnceLock<Damaged>>,
        has_sums: bool,
        open_opt: &dyn Fn(&'static str) -> io::Result<Checked>,
        open_req: &dyn Fn(&'static str) -> io::Result<Checked>,
        open_dyn: &dyn Fn(&str) -> io::Result<Checked>,
    ) -> io::Result<Self> {
        let meta_file = open_req("meta.json")?;
        let meta: SegmentMeta =
            serde_json::from_slice(meta_file.all()?).map_err(|e| meta_file.why(e))?;

        // Open files stay readable for a reader after a merge has deleted them.
        let (docstore, docids) = (open_req("docstore.bin")?, open_req("docids.bin")?);
        #[cfg(all(unix, not(target_family = "wasm")))]
        for file in [&docstore, &docids] {
            file.advise_random();
        }

        let docids_mmap = docids.raw();
        docids.try_slice(0, DOCID_FILE_HDR)?;
        if docids_mmap.len() < DOCID_FILE_HDR
            || u32::from_le_bytes(docids_mmap[0..4].try_into().unwrap()) != DOCID_MAGIC
        {
            return Err(docids.why("bad docids.bin magic").into());
        }
        let docids_count = u32::from_le_bytes(docids_mmap[4..8].try_into().unwrap()) as usize;
        let docids_mode = docids_mmap[8];
        let docids_monotonic = docids_mmap[9] != 0;
        let min_ext_id = u64::from_le_bytes(docids_mmap[12..20].try_into().unwrap());
        let max_ext_id = u64::from_le_bytes(docids_mmap[20..28].try_into().unwrap());
        if docids_count > 0 && min_ext_id > max_ext_id {
            return Err(docids.why("bad docids.bin min/max id range").into());
        }
        let docids_bits = if docids_mode == DOCID_MODE_PACKED && docids_count > 0 {
            docid_bits(max_ext_id - min_ext_id)
        } else {
            0
        };
        let docids_perm_bits = if docids_mode == DOCID_MODE_PACKED && docids_count > 1 {
            docid_bits((docids_count - 1) as u64)
        } else {
            0
        };
        let needed_docids_len = match docids_mode {
            DOCID_MODE_CONSECUTIVE => DOCID_FILE_HDR,
            DOCID_MODE_U32_OFFSET => DOCID_FILE_HDR + docids_count * 4,
            DOCID_MODE_RAW_U64 => DOCID_FILE_HDR + docids_count * 8,
            DOCID_MODE_PACKED => DOCID_FILE_HDR + packed_ids_len(docids_count, docids_bits),
            _ => return Err(docids.why("bad docids.bin mode").into()),
        };
        let order_len = if docids_monotonic {
            0
        } else if docids_mode == DOCID_MODE_PACKED {
            packed_ids_len(docids_count, docids_perm_bits)
        } else {
            docids_count * 4
        };
        if docids_mmap.len() < needed_docids_len + order_len
            || docids_count != meta.doc_count as usize
        {
            return Err(docids.why("truncated docids.bin").into());
        }

        let docstore_dict_file = match open_opt("docstore.dict") {
            Ok(file) => (!file.is_empty()).then_some(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let docstore_idx = MmapDocstoreIndex::open(open_req("docstore.idx")?)?;
        // Searches make room for as many documents as this says. IDs that follow each other are not in the file,
        // so only the blocks show that there are so many.
        let of_block = match meta.docstore_block_size {
            0 => DOC_STORE_BLOCK_SIZE,
            size => usize::from(size).min(MOST_IN_BLOCK),
        };
        if docids_count.div_ceil(of_block) > docstore_idx.count {
            return Err(docstore_idx.file.why("it has too few blocks for the documents").into());
        }
        // Opened like the retained files, not through `sums`: most segments have no handles
        // at all, and a missing file there is not damage.
        let handles = match open_dyn(HANDLES_FILE) {
            Ok(file) if !file.is_empty() => {
                Some(Arc::new(Self::open_handles(file, meta.doc_count as usize, open_dyn)?))
            }
            Ok(_) => None,
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };

        Ok(Self {
            seg_id: NEXT_SEGMENT_ID.fetch_add(1, Ordering::Relaxed),
            name,
            meta,
            docstore,
            docids,
            docids_mode,
            docids_bits,
            docids_perm_bits,
            docids_monotonic,
            docids_perm_offset: needed_docids_len,
            docids_perm_checked: AtomicBool::new(docids_monotonic),
            min_ext_id,
            max_ext_id,
            docstore_idx,
            docstore_dict_file,
            docstore_ddict_lazy: OnceLock::new(),
            handles,
            damaged,
            has_sums,
        })
    }

    /// Opens `handles.bin` and the retained files it names. Layout: magic, file count, the
    /// three field widths, the document count, one (documents, block size, has dictionary)
    /// record per retained file, then the packed handles.
    fn open_handles(
        file: Checked,
        doc_count: usize,
        open_dyn: &dyn Fn(&str) -> io::Result<Checked>,
    ) -> io::Result<Handles> {
        let bad =
            |what: &str| -> io::Error { file.why(format!("bad {HANDLES_FILE}: {what}")).into() };
        let raw = file.raw();
        let word = |at: usize| -> io::Result<u32> {
            raw.get(at..at + 4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
                .ok_or_else(|| bad("truncated header"))
        };
        if raw.get(0..4) != Some(HANDLES_MAGIC) {
            return Err(bad("bad magic"));
        }
        let (file_count, file_bits, block_bits, slot_bits, handles_docs) =
            (word(4)?, word(8)?, word(12)?, word(16)?, word(20)?);
        if handles_docs as usize != doc_count || file_count == 0 || file_count > 1024 {
            return Err(bad("document or file count does not fit"));
        }
        let total_bits = file_bits + block_bits + slot_bits;
        if total_bits == 0 || total_bits > 32 || (1u64 << file_bits) < u64::from(file_count) {
            return Err(bad("handle widths do not fit"));
        }
        let data_at = 24 + 12 * file_count as usize;
        let want = data_at + (doc_count * total_bits as usize).div_ceil(8);
        if raw.len() < want {
            return Err(bad("truncated handles"));
        }
        let mut retained = Vec::with_capacity(file_count as usize);
        for i in 0..file_count as usize {
            let at = 24 + 12 * i;
            let (docs, block_size, has_dict) = (word(at)?, word(at + 4)?, word(at + 8)?);
            let bin = open_dyn(&format!("values.{i}.bin"))?;
            let idx = MmapDocstoreIndex::open(open_dyn(&format!("values.{i}.idx"))?)?;
            let dict_file = if has_dict != 0 {
                match open_dyn(&format!("values.{i}.dict")) {
                    Ok(f) if !f.is_empty() => Some(f),
                    Ok(_) => None,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e),
                }
            } else {
                None
            };
            retained.push(RetainedFile {
                bin,
                idx,
                doc_count: docs,
                block_size: block_size.max(1) as usize,
                dict_file,
                ddict_lazy: OnceLock::new(),
            });
        }
        Ok(Handles { file, retained, file_bits, block_bits, slot_bits, data_at })
    }

    /// Whether this segment's documents live in retained blocks of earlier segments.
    pub(crate) const fn has_handles(&self) -> bool {
        self.handles.is_some()
    }

    /// `(retained file, block there, slot there)` of a document of a value-separated segment.
    pub(crate) fn handle_of(&self, doc: usize) -> Option<(usize, usize, usize)> {
        self.handles.as_ref().and_then(|h| h.of(doc))
    }

    #[inline]
    fn docstore_ddict(&self) -> Option<&UnpackDict> {
        self.docstore_ddict_lazy
            .get_or_init(|| {
                // Without the right one, no document can be unpacked.
                let bytes = |file: &Checked| file.all().map_or_else(|_| Vec::new(), <[u8]>::to_vec);
                self.docstore_dict_file.as_ref().map(|f| UnpackDict::new(&bytes(f)))
            })
            .as_ref()
    }

    /// An error if a file was found to be damaged, at the latest when the segment was opened.
    pub(crate) fn check_found(&self) -> io::Result<()> {
        self.damaged.get().map_or(Ok(()), |why| Err(why.clone().into()))
    }

    /// Whether there is a dictionary that documents can be packed with.
    pub(crate) fn has_right_docstore_dict(&self) -> bool {
        self.docstore_dict_file.as_ref().is_some_and(|file| file.all().is_ok())
    }

    /// Validates that every permutation entry in a non-monotonic `docids.bin` is `< doc_count`.
    /// Cached per opened mapping so repeated `check_ids()` calls stay O(1).
    fn validate_docids_perm(&self) -> io::Result<()> {
        if self.docids_monotonic || self.docids_perm_checked.load(Ordering::Acquire) {
            return Ok(());
        }
        let order_len = if self.docids_mode == DOCID_MODE_PACKED {
            packed_ids_len(self.meta.doc_count as usize, self.docids_perm_bits)
        } else {
            (self.meta.doc_count as usize) * 4
        };
        let perm = self.docids.try_slice(self.docids_perm_offset, order_len)?;
        if self.docids_mode == DOCID_MODE_PACKED {
            for rank in 0..self.meta.doc_count as usize {
                let doc = read_packed(perm, 0, self.docids_perm_bits, rank);
                if doc >= u64::from(self.meta.doc_count) {
                    return Err(self
                        .docids
                        .why("docids.bin permutation entry out of range")
                        .into());
                }
            }
        } else {
            for &chunk in perm.as_chunks::<4>().0 {
                let doc = u32::from_le_bytes(chunk);
                if doc >= self.meta.doc_count {
                    return Err(self
                        .docids
                        .why("docids.bin permutation entry out of range")
                        .into());
                }
            }
        }
        self.docids_perm_checked.store(true, Ordering::Release);
        Ok(())
    }

    /// Checks the IDs of all documents, for whatever cannot stop in the middle.
    pub(crate) fn check_ids(&self) -> io::Result<()> {
        self.docids.all().map(drop)?;
        self.validate_docids_perm()
    }

    #[inline]
    pub const fn docids_monotonic(&self) -> bool {
        self.docids_monotonic
    }

    /// The `idx`-th packed docid value at `base`, checksum-verified like `external_id`'s
    /// other modes: a damaged byte in the touched range ends the request as damaged.
    #[inline]
    fn packed_docid(&self, base: usize, width: u32, idx: usize) -> u64 {
        if width == 0 {
            return 0;
        }
        // The 8-byte window at the value's first byte holds all its bits (width <= 32
        // and the stream is padded for this; see `packed_ids_len`).
        let bit = base * 8 + idx * width as usize;
        let word = u64::from_le_bytes(self.docids.number(bit >> 3));
        (word >> (bit & 7)) & ((1u64 << width) - 1)
    }

    /// The document with the `rank`-th smallest ID. Only for a segment that is not `docids_monotonic`.
    #[inline]
    pub fn doc_at_id_rank(&self, rank: usize) -> u32 {
        let doc = if self.docids_mode == DOCID_MODE_PACKED {
            self.packed_docid(self.docids_perm_offset, self.docids_perm_bits, rank) as u32
        } else {
            let p = self.docids_perm_offset + rank * 4;
            u32::from_le_bytes(self.docids.number(p))
        };
        if doc >= self.meta.doc_count {
            self.docids.why("docids.bin permutation entry out of range").stop();
        }
        doc
    }

    #[inline]
    pub fn may_contain_ext_id(&self, id: u64) -> bool {
        self.meta.doc_count > 0 && id >= self.min_ext_id && id <= self.max_ext_id
    }

    /// O(1) (~1 ns) external ID lookup directly from mmap with zero decompression.
    #[inline]
    pub fn external_id(&self, internal_doc: u32) -> u64 {
        match self.docids_mode {
            DOCID_MODE_CONSECUTIVE => self.min_ext_id.wrapping_add(u64::from(internal_doc)),
            DOCID_MODE_U32_OFFSET => {
                let p = DOCID_FILE_HDR + (internal_doc as usize) * 4;
                let rel = u32::from_le_bytes(self.docids.number(p));
                self.min_ext_id + u64::from(rel)
            }
            DOCID_MODE_PACKED => {
                let rel =
                    self.packed_docid(DOCID_FILE_HDR, self.docids_bits, internal_doc as usize);
                self.min_ext_id + rel
            }
            _ => {
                let p = DOCID_FILE_HDR + (internal_doc as usize) * 8;
                u64::from_le_bytes(self.docids.number(p))
            }
        }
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
        if from >= to {
            return;
        }
        let ids = &ids[from..to];
        if self.docids_mode == DOCID_MODE_CONSECUTIVE || ids.len() < n / 16 {
            for &(id, caller) in ids {
                if let Some(internal) = self.find_internal_id_by_ext_id(id) {
                    found(caller, internal);
                }
            }
            return;
        }
        let at = |rank: usize| {
            let internal =
                if self.docids_monotonic { rank as u32 } else { self.doc_at_id_rank(rank) };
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

    /// Returns the sub-slice of sorted `ids` falling within `[self.min_ext_id, self.max_ext_id]`.
    #[inline]
    pub(crate) fn clip_sorted_ids<'a>(&self, ids: &'a [u64]) -> &'a [u64] {
        if self.meta.doc_count == 0 || ids.is_empty() {
            return &[];
        }
        let from = ids.partition_point(|&id| id < self.min_ext_id);
        let to = from + ids[from..].partition_point(|&id| id <= self.max_ext_id);
        &ids[from..to]
    }

    /// Visits the internal doc ordinal of every external ID in `clipped` present in this segment.
    /// Precondition: `clipped` is sorted ascending, non-empty, and every entry lies in
    /// `[self.min_ext_id, self.max_ext_id]`, with `self.meta.doc_count > 0`.
    pub(crate) fn for_each_sorted_in_range(
        &self,
        clipped: &[u64],
        ticks: &Ticks<'_>,
        mut found: impl FnMut(u32),
    ) {
        let n = self.meta.doc_count as usize;
        if n == 0 || clipped.is_empty() {
            return;
        }
        if self.docids_mode == DOCID_MODE_CONSECUTIVE {
            let mut prev = None;
            for &ext_id in clipped {
                ticks.tick(1);
                if prev == Some(ext_id) {
                    continue;
                }
                prev = Some(ext_id);
                if let Some(off) = ext_id.checked_sub(self.min_ext_id) {
                    if off < u64::from(self.meta.doc_count) {
                        found(off as u32);
                    }
                }
            }
            return;
        }
        let at = |rank: usize| {
            let internal =
                if self.docids_monotonic { rank as u32 } else { self.doc_at_id_rank(rank) };
            (self.external_id(internal), internal)
        };
        let first = clipped[0];
        ticks.tick(1);
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            let (m_ext, m_doc) = at(mid);
            match m_ext.cmp(&first) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    found(m_doc);
                    lo = mid + 1;
                    break;
                }
            }
        }
        let mut prev = first;
        for &ext_id in &clipped[1..] {
            ticks.tick(1);
            if ext_id == prev {
                continue;
            }
            prev = ext_id;
            if lo >= n {
                break;
            }
            let (lo_ext, lo_doc) = at(lo);
            match lo_ext.cmp(&ext_id) {
                std::cmp::Ordering::Equal => {
                    found(lo_doc);
                    lo += 1;
                    continue;
                }
                std::cmp::Ordering::Greater => continue,
                std::cmp::Ordering::Less => {}
            }
            // Gallop exponentially from `lo` to bracket `ext_id` in `(lo, bound)`.
            let mut step = 1usize;
            let mut probe = lo + 1;
            let mut bound = n;
            let mut matched = false;
            while probe < n {
                let (p_ext, p_doc) = at(probe);
                match p_ext.cmp(&ext_id) {
                    std::cmp::Ordering::Less => {
                        lo = probe;
                        step = step.saturating_mul(2);
                        probe = lo.saturating_add(step);
                    }
                    std::cmp::Ordering::Equal => {
                        found(p_doc);
                        lo = probe + 1;
                        matched = true;
                        break;
                    }
                    std::cmp::Ordering::Greater => {
                        bound = probe;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
            let (mut left, mut right) = (lo + 1, bound);
            while left < right {
                let mid = left + ((right - left) >> 1);
                let (m_ext, m_doc) = at(mid);
                match m_ext.cmp(&ext_id) {
                    std::cmp::Ordering::Less => left = mid + 1,
                    std::cmp::Ordering::Greater => right = mid,
                    std::cmp::Ordering::Equal => {
                        found(m_doc);
                        left = mid + 1;
                        break;
                    }
                }
            }
            lo = left;
        }
    }

    /// Visits the internal doc ordinal of every external ID in `ids` present in this segment.
    /// When `ids_sorted` is true, clips to `[self.min_ext_id, self.max_ext_id]` in O(log |ids|)
    /// and uses monotonic galloping search without rescanning `ids.is_sorted()`.
    pub(crate) fn for_each_internal_id(
        &self,
        ids: &[u64],
        ids_sorted: bool,
        ticks: &Ticks<'_>,
        mut found: impl FnMut(u32),
    ) {
        if self.meta.doc_count == 0 || ids.is_empty() {
            return;
        }
        if ids_sorted {
            let clipped = self.clip_sorted_ids(ids);
            if !clipped.is_empty() {
                self.for_each_sorted_in_range(clipped, ticks, found);
            }
            return;
        }
        for &ext_id in ids {
            ticks.tick(1);
            if let Some(doc) = self.find_internal_id_by_ext_id(ext_id) {
                found(doc);
            }
        }
    }

    /// Resolves an external `u64` ID to its L1 internal doc ordinal in O(1) when consecutive or
    /// O(log N) with a binary search.
    pub fn find_internal_id_by_ext_id(&self, ext_id: u64) -> Option<u32> {
        if !self.may_contain_ext_id(ext_id) {
            return None;
        }
        if self.docids_mode == DOCID_MODE_CONSECUTIVE {
            let off = ext_id - self.min_ext_id;
            return (off < u64::from(self.meta.doc_count)).then_some(off as u32);
        }
        let (mut lo, mut hi) = (0, self.meta.doc_count as usize);
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            let internal =
                if self.docids_monotonic { mid as u32 } else { self.doc_at_id_rank(mid) };
            match self.external_id(internal).cmp(&ext_id) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(internal),
            }
        }
        None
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

    /// Fetches a stored document in L1 by internal doc ordinal (decoding only the target slot).
    pub fn get_doc_by_internal_id(&self, internal_doc: u32) -> io::Result<DocInput> {
        #[cfg(test)]
        STORED_DOC_DECODES.set(STORED_DOC_DECODES.get() + 1);
        let bs = self.docstore_block_size();
        let doc_idx = internal_doc as usize;
        let block_idx = doc_idx / bs;
        let slot = doc_idx % bs;
        let ext_id = whole(|| Ok(self.external_id(internal_doc)))?;
        if self.handles.is_some() {
            return self
                .with_handle_doc_raw(doc_idx, |raw, at, retained| {
                    stored::document(raw, &retained.idx.names, at, ext_id)
                })
                .ok_or_else(|| self.doc_damaged(block_idx, slot));
        }
        self.with_docstore_block_raw(block_idx, slot, |raw, at| {
            stored::document(raw, &self.docstore_idx.names, at, ext_id)
        })
    }

    /// The customer (`tenant_id`) of a document, without reading or allocating any other field.
    pub(crate) fn customer_by_internal_id(&self, internal_doc: u32) -> io::Result<u32> {
        #[cfg(test)]
        STORED_DOC_DECODES.set(STORED_DOC_DECODES.get() + 1);
        let bs = self.docstore_block_size();
        let doc_idx = internal_doc as usize;
        if self.handles.is_some() {
            return self
                .with_handle_doc_raw(doc_idx, |raw, at, _| stored::customer(raw, at))
                .ok_or_else(|| self.doc_damaged(doc_idx / bs, doc_idx % bs));
        }
        self.with_docstore_block_raw(doc_idx / bs, doc_idx % bs, stored::customer)
    }

    /// The caller's string ID of a document, without reading the rest of it.
    pub fn key_by_internal_id(&self, internal_doc: u32) -> io::Result<String> {
        let bs = self.docstore_block_size();
        let doc_idx = internal_doc as usize;
        if self.handles.is_some() {
            return self
                .with_handle_doc_raw(doc_idx, |raw, at, _| stored::key(raw, at))
                .ok_or_else(|| self.doc_damaged(doc_idx / bs, doc_idx % bs));
        }
        self.with_docstore_block_raw(doc_idx / bs, doc_idx % bs, stored::key)
    }

    /// How many documents a block has. Only the last one can have fewer than the others.
    fn slots(&self, block_idx: usize) -> usize {
        let size = self.docstore_block_size();
        size.min((self.meta.doc_count as usize).saturating_sub(block_idx * size))
    }

    /// The bytes of `docstore.dict`, or none when the segment has none.
    fn docstore_dict_bytes(&self) -> &[u8] {
        self.docstore_dict_file.as_ref().map_or(&[], |file| file.raw())
    }

    pub(crate) fn packed_block(&self, block_idx: usize) -> Option<&[u8]> {
        if self.handles.is_some() {
            // Blocks of a value-separated segment are groups of another segment's documents;
            // they have no packed block of their own.
            return None;
        }
        let (off, len) = self.docstore_idx.get(block_idx)?;
        let block = self.docstore.raw().get(usize::try_from(off).ok()?..)?.get(..len as usize)?;
        self.docstore.is_right_block(block_idx, summed(block)).then_some(block)
    }

    /// Calls `f` with the unpacked block that has the document in `slot`, and with its place there. An
    /// error, never "not there", when the block is damaged.
    fn with_docstore_block_raw<R>(
        &self,
        block_idx: usize,
        slot: usize,
        f: impl FnOnce(&[u8], usize) -> Option<R>,
    ) -> io::Result<R> {
        self.unpack_docstore_block(block_idx, slot, f)
            .ok_or_else(|| self.doc_damaged(block_idx, slot))
    }

    /// The error for a document whose stored text cannot be read.
    fn doc_damaged(&self, block_idx: usize, slot: usize) -> io::Error {
        // All of these files are small, and without one of them no block can be read.
        let others = [self.docstore_dict_file.as_ref(), Some(&self.docstore_idx.file)];
        if let Some(why) = others.into_iter().flatten().find_map(|file| file.all().err()) {
            return why.into();
        }
        let doc = (block_idx * self.docstore_block_size() + slot) as u32;
        let id = if doc < self.meta.doc_count { self.external_id(doc) } else { 0 };
        let name = &self.name;
        let why = format!(
            "the stored text of document {id} cannot be read: block {block_idx} of {name}/docstore.bin is damaged; write the document again, or restore the index from a backup"
        );
        Damaged::new(why).into()
    }

    /// Calls `f` with the unpacked retained block that holds `internal_doc`, with its place
    /// there and the retained file it came from. `None` when the handle or block is damaged.
    fn with_handle_doc_raw<R>(
        &self,
        internal_doc: usize,
        f: impl FnOnce(&[u8], usize, &RetainedFile) -> Option<R>,
    ) -> Option<R> {
        let handles = self.handles.as_ref()?;
        let (file_id, block_idx, slot) = handles.of(internal_doc)?;
        let retained = &handles.retained[file_id];
        let mut comp = retained.packed_block(block_idx)?;
        let (mut alone, mut at) = (None, slot);
        if let Some(docs) = OneByOne::of(comp, Some(retained.slots(block_idx))) {
            comp = docs.doc(slot)?;
            (alone, at) = (Some(slot), 0);
        }
        // The cache key packs the retained file under the block: segments with handles have
        // at most 1024 retained files (checked where handles are opened).
        let key_block = (block_idx << 10) | file_id;
        let seg_id = self.seg_id;
        DOC_DECODE_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            let is_open =
                (cache.seg_id, cache.block_idx, cache.alone) == (seg_id, key_block, alone);
            let is_there = is_open || zstd_decompress_into(comp, retained.ddict(), &mut cache.raw);
            (cache.seg_id, cache.alone) = (seg_id, alone);
            cache.block_idx = if is_there { key_block } else { usize::MAX };
            let found = if is_there { f(&cache.raw, at, retained) } else { None };
            if cache.raw.capacity() > KEPT_ROOM {
                (cache.raw, cache.block_idx) = (Buffer::default(), usize::MAX);
            }
            found
        })
    }

    fn unpack_docstore_block<R>(
        &self,
        block_idx: usize,
        slot: usize,
        f: impl FnOnce(&[u8], usize) -> Option<R>,
    ) -> Option<R> {
        let mut comp = self.packed_block(block_idx)?;
        let (mut alone, mut at) = (None, slot);
        if let Some(docs) = OneByOne::of(comp, Some(self.slots(block_idx))) {
            comp = docs.doc(slot)?;
            (alone, at) = (Some(slot), 0);
        }
        let seg_id = self.seg_id;
        DOC_DECODE_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            let is_open =
                (cache.seg_id, cache.block_idx, cache.alone) == (seg_id, block_idx, alone);
            let is_there =
                is_open || zstd_decompress_into(comp, self.docstore_ddict(), &mut cache.raw);
            (cache.seg_id, cache.alone) = (seg_id, alone);
            cache.block_idx = if is_there { block_idx } else { usize::MAX };
            let found = if is_there { f(&cache.raw, at) } else { None };
            if cache.raw.capacity() > KEPT_ROOM {
                (cache.raw, cache.block_idx) = (Buffer::default(), usize::MAX);
            }
            found
        })
    }

    /// The documents of a block that can only be unpacked together, by their places in it, and how many
    /// bytes they take then. One that does not say how many is taken for a large one.
    pub(crate) fn unpacked_sizes(&self, block_idx: usize) -> Vec<(Range<usize>, usize)> {
        let size = |packed: &[u8]| {
            #[cfg(not(target_family = "wasm"))]
            let size = zstd::zstd_safe::get_frame_content_size(packed).ok().flatten();
            #[cfg(target_family = "wasm")]
            let size: Option<u64> = {
                let _ = packed;
                None
            };
            size.and_then(|size| usize::try_from(size).ok()).unwrap_or(LARGE_BLOCK)
        };
        let (slots, block) = (self.slots(block_idx), self.packed_block(block_idx).unwrap_or(&[]));
        let Some(docs) = OneByOne::of(block, Some(slots)) else {
            return vec![(0..slots, size(block))];
        };
        let of_doc = |slot| (slot..slot + 1, docs.doc(slot).map_or(LARGE_BLOCK, size));
        (0..slots).map(of_doc).collect()
    }

    /// The customer and the `est_doc_raw_bytes` of each document of a block, without a copy of its texts. `None`
    /// when they are packed one by one.
    fn customers_and_sizes(&self, block: usize) -> io::Result<Option<Vec<(u32, usize)>>> {
        if self.handles.is_some() {
            let base = block * self.docstore_block_size();
            let mut out = Vec::with_capacity(self.slots(block));
            for slot in 0..self.slots(block) {
                let one = self.with_handle_doc_raw(base + slot, |raw, at, retained| {
                    stored::customers_and_sizes(raw, &retained.idx.names)?.into_iter().nth(at)
                });
                match one {
                    Some(v) => out.push(v),
                    None => return Ok(None),
                }
            }
            return Ok(Some(out));
        }
        let packed = self.packed_block(block);
        if packed.is_some_and(|b| OneByOne::of(b, Some(self.slots(block))).is_some()) {
            return Ok(None);
        }
        let read = |raw: &[u8], _| stored::customers_and_sizes(raw, &self.docstore_idx.names);
        self.with_docstore_block_raw(block, 0, read).map(Some)
    }

    /// The documents of a block whose place in it is `live`.
    pub(crate) fn decode_stored_block(
        &self,
        block_idx: usize,
        live: impl Fn(usize) -> bool,
    ) -> io::Result<Vec<DocInput>> {
        let docs = self.read_stored_block(block_idx, live)?;
        Ok(docs.into_iter().map(DocInputBorrowed::into_owned).collect())
    }

    /// The same as a merge writes them again.
    fn read_stored_block(
        &self,
        block_idx: usize,
        live: impl Fn(usize) -> bool,
    ) -> io::Result<Vec<DocInputBorrowed<'static>>> {
        let base_doc = (block_idx * self.docstore_block_size()) as u32;
        let slots = self.slots(block_idx);
        if self.handles.is_some()
            || self.packed_block(block_idx).is_some_and(|b| OneByOne::of(b, Some(slots)).is_some())
        {
            let live = (0..slots).filter(|&slot| live(slot));
            let read = |slot| self.get_doc_by_internal_id(base_doc + slot as u32);
            return live.map(|slot| read(slot).map(DocInputBorrowed::from_owned)).collect();
        }
        self.with_docstore_block_raw(block_idx, 0, |raw, _| {
            if stored::block_count(raw)? > slots {
                return None;
            }
            let id = |slot| self.external_id(base_doc + slot as u32);
            stored::documents(raw, &self.docstore_idx.names, live, id)
        })
    }

    /// Calls `f` with the title, code, body and heading of a document, without a copy of them.
    pub(crate) fn with_stored_texts<R>(
        &self,
        internal_doc: u32,
        f: impl FnOnce(&str, &str, &str, &str) -> R,
    ) -> io::Result<R> {
        let block_size = self.docstore_block_size();
        let doc = internal_doc as usize;
        if self.handles.is_some() {
            return self
                .with_handle_doc_raw(doc, |raw, at, _| {
                    let (title, code, heading) = stored::title_code_and_heading(raw, at)?;
                    Some(f(title, code, stored::body(raw, at)?, heading))
                })
                .ok_or_else(|| self.doc_damaged(doc / block_size, doc % block_size));
        }
        self.with_docstore_block_raw(doc / block_size, doc % block_size, |raw, at| {
            let (title, code, heading) = stored::title_code_and_heading(raw, at)?;
            Some(f(title, code, stored::body(raw, at)?, heading))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_segment_from_docs, build_segment_from_docs_with_older_dict,
        build_segments_from_jsonl, compact_segments_into_waves, merge_lists, read_merge_keys,
        ArenaStrMap, MergeKey, MmapSegment, OlderDict, OneByOne, SegmentTombstones,
        DOC_DECODE_CACHE, KEPT_ROOM,
    };
    use crate::checked::whole;
    use crate::clock::{Clock, Deadline, Ticks};
    use crate::{DocInput, IndexSchema};
    use roaring::RoaringBitmap;
    use std::collections::{BTreeMap, HashMap};
    use std::ops::Range;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};

    #[test]
    fn packed_docids_roundtrip_offsets_and_permutation() {
        use super::{
            docid_bits, packed_ids_len, read_packed, DocIdWriter, DOCID_FILE_HDR, DOCID_MODE_PACKED,
        };
        // Shuffled ids spanning about 100_000 (17 bits), so the writer must pack.
        let ids: Vec<u64> = (0..1000u64).map(|i| 5000 + (i * 101) % 100_001).collect();
        let min_id = *ids.iter().min().unwrap();
        let max_id = *ids.iter().max().unwrap();
        let mut writer = DocIdWriter::new();
        writer.push_slice(&ids);
        let dir = std::env::temp_dir().join(format!("talon-docids-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("docids.bin");
        writer.write_to_file(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(bytes[8], DOCID_MODE_PACKED, "mode byte");
        let width = docid_bits(max_id - min_id);
        assert!((1..32).contains(&width), "span width {width} must pack");
        for (internal, &id) in ids.iter().enumerate() {
            let rel = read_packed(&bytes, DOCID_FILE_HDR, width, internal);
            assert_eq!(min_id + rel, id, "offset at {internal}");
        }
        // The permutation follows the packed offsets; rank order must sort the ids.
        let perm_base = DOCID_FILE_HDR + packed_ids_len(ids.len(), width);
        let perm_width = docid_bits((ids.len() - 1) as u64);
        let mut ranked: Vec<u64> = (0..ids.len())
            .map(|rank| ids[read_packed(&bytes, perm_base, perm_width, rank) as usize])
            .collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ranked, sorted);
        ranked.dedup();
        assert_eq!(ranked.len(), sorted.len());
    }

    #[test]
    fn a_word_count_belongs_to_its_term_and_deletion_snapshot() {
        let dead = SegmentTombstones::from_bitmap((0..20).collect());
        let reader = dead.clone();
        assert_eq!(dead.word_count(0, || 42), 42);
        assert_eq!(reader.word_count(0, || unreachable!()), 42);
        assert_eq!(dead.word_count(64, || 7), 7);
        assert_eq!(dead.word_count(0, || 42), 42);
        let changed = dead.with_added(&[20]).unwrap();
        assert_eq!(changed.word_count(0, || 41), 41);
        let merged = changed.with_added(&(21..300).collect::<Vec<_>>()).unwrap();
        assert_eq!(merged.word_count(0, || 2), 2);
        let excluded = dead.with_union_bitmap(&[21].into_iter().collect());
        assert_eq!(excluded.word_count(0, || 40), 40);
        assert_eq!(reader.word_count(0, || unreachable!()), 42);
    }

    #[cfg(unix)]
    #[test]
    fn deletes_no_segment_through_a_link() {
        let root = std::env::temp_dir().join(format!("talon_seg_link_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("theirs")).unwrap();
        std::fs::write(root.join("theirs/meta.json"), "{}").unwrap();
        std::os::unix::fs::symlink("theirs", root.join("seg_1")).unwrap();
        super::remove_segment_dir(&root.join("seg_1"));
        assert!(root.join("theirs/meta.json").exists());
        super::remove_segment_dir(&root.join("theirs"));
        assert!(!root.join("theirs").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Such as one of a full disk, which a wrong line further on has nothing to do with.
    #[test]
    fn an_error_of_the_disk_is_not_taken_for_one_of_a_line() {
        let dir = std::env::temp_dir().join(format!("talon_disk_error_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lines = dir.join("in.jsonl");
        std::fs::write(&lines, "{\"id\":1}\n{\"id\":\"x\"}\n").unwrap();
        let schema: IndexSchema = serde_json::from_str(r#"{"fields":{"name":"title"}}"#).unwrap();
        let mapper = crate::DocMapper::new(&schema);
        let build = || {
            build_segments_from_jsonl(&lines, &dir.join("index"), 1, &schema, &mapper, 2)
                .unwrap_err()
        };
        assert!(build().to_string().starts_with("line 2: "));
        // A file where the folder of the segment goes.
        std::fs::remove_dir_all(dir.join("index")).unwrap();
        std::fs::create_dir(dir.join("index")).unwrap();
        std::fs::write(dir.join("index/seg_1"), "").unwrap();
        assert_eq!(build().kind(), std::io::ErrorKind::AlreadyExists);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_table_of_words_has_an_order_of_its_own() {
        let places = || {
            let mut words = ArenaStrMap::with_capacity(64);
            (0..60).for_each(|n| {
                words.insert(&format!("word{n}"), ());
            });
            assert!((0..60).all(|n| words.get_idx(&format!("word{n}")) == Some(n)));
            words.table
        };
        assert_ne!(places(), places());
    }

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
    fn the_number_of_threads_does_not_change_the_files() {
        // Many words are equal in their first 8 bytes, or as long as that, or cut there in a letter.
        let word = |n: u64| {
            let start = ["equallyy", "running", "éééé", "aéééé", "a"][(n % 5) as usize];
            let end = char::from_digit((n / 5 % 36) as u32, 36).unwrap();
            let number = if n % 3 == 0 { (n * n % 5003).to_string() } else { String::new() };
            format!("{start}{end}{number}")
        };
        let words = |from: u64| (from..from + 9).map(word).collect::<Vec<_>>().join(" ");
        let docs: Vec<DocInput> = (1..=2500)
            .map(|id| DocInput {
                id,
                title: word(id * 7),
                body: words(id * 5),
                ..Default::default()
            })
            .collect();
        let build = |threads| {
            let dir = new_dir(&format!("threads_{threads}"));
            build_segment_from_docs(&docs, &dir, &IndexSchema::default(), threads).unwrap();
            let files = files_of(&dir);
            std::fs::remove_dir_all(&dir).unwrap();
            files
        };
        let (one, four) = (build(1), build(4));
        assert!(one.len() > 8);
        assert_same_files(&one, &four, "threads");
    }

    fn new_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("talon_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    type Files = BTreeMap<String, Vec<u8>>;

    fn files_of(dir: &Path) -> Files {
        let read = |file: PathBuf| {
            let name = file.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(file).unwrap())
        };
        std::fs::read_dir(dir).unwrap().map(|file| read(file.unwrap().path())).collect()
    }

    fn assert_same_files(want: &Files, got: &Files, case: &str) {
        assert_eq!(want.keys().collect::<Vec<_>>(), got.keys().collect::<Vec<_>>(), "{case}");
        for (name, bytes) in want {
            assert!(*bytes == got[name], "{case}: {name} differs");
        }
    }

    /// Segments with random documents, where later ones replace or delete some of the earlier ones.
    struct Sources {
        dir: PathBuf,
        segments: Vec<Arc<MmapSegment>>,
        dead: Vec<SegmentTombstones>,
        /// The documents that a merge keeps.
        live: Vec<DocInput>,
        schema: IndexSchema,
    }

    impl Drop for Sources {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn random_sources(name: &str, seed: u64, typed_words_first: bool) -> Sources {
        let schema = IndexSchema { typed_words_first, ..IndexSchema::default() };
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut below = move |n: u64| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
            (state >> 33) % n
        };
        let dir = new_dir(&format!("{name}_{seed}"));
        let mut segments = Vec::new();
        let mut places: Vec<HashMap<u64, u32>> = Vec::new();
        let mut live: BTreeMap<u64, DocInput> = BTreeMap::new();
        let mut dead: Vec<RoaringBitmap> = Vec::new();
        // Around the 128 documents of a block, and more.
        let sizes = [1, 9, 127, 128, 129, 300, 700];
        let (count, words) = (1 + below(4), [3, 40, 3000][below(3) as usize]);
        for at in 0..count {
            let size = sizes[below(7) as usize];
            let ids = [size + 5, size * 3][below(2) as usize];
            let mut docs = BTreeMap::new();
            for _ in 0..size {
                let mut text = |most: u64| {
                    let count = below(most + 1);
                    let word = |_| {
                        // Two are written with accents in some places only.
                        let start =
                            ["run", "Rún", "Running", "runs", "runner", "équipé", "equipe", "x"];
                        let word = start[below(8) as usize];
                        // Some are in every document, others in one.
                        match below(5) {
                            0 => word.to_owned(),
                            // Two spellings of one term.
                            1 => {
                                let number = below(words).to_string();
                                let letters = number.bytes().map(|n| char::from(n - b'0' + b'j'));
                                let end = ["", "s"][below(2) as usize];
                                format!("ta{}k{end}", letters.collect::<String>())
                            }
                            _ => format!("{word}{}", below(words)),
                        }
                    };
                    (0..count).map(word).collect::<Vec<_>>().join(" ")
                };
                let (title, code, body) = (text(3), text(1), text(12));
                let id = 1 + below(ids);
                let doc = DocInput {
                    id,
                    tenant_id: below(3) as u32,
                    status: ["", "active", "a long status"][below(3) as usize].into(),
                    category: ["a", "b"][below(2) as usize].into(),
                    year: 2000 + below(4) as u32,
                    title,
                    code,
                    body,
                    ..DocInput::default()
                };
                docs.insert(id, doc);
            }
            let gone: Vec<u64> = live.keys().copied().filter(|_| below(9) == 0).collect();
            for id in docs.keys().chain(&gone) {
                live.remove(id);
                for (places, dead) in places.iter().zip(&mut dead) {
                    dead.extend(places.get(id));
                }
            }
            let of_segment: Vec<DocInput> = docs.values().cloned().collect();
            let path = dir.join(format!("seg_{at}"));
            build_segment_from_docs(&of_segment, &path, &schema, 1).unwrap();
            let segment = MmapSegment::open(&path).unwrap();
            places
                .push((0..of_segment.len() as u32).map(|n| (segment.external_id(n), n)).collect());
            segments.push(Arc::new(segment));
            dead.push(RoaringBitmap::new());
            live.extend(docs);
        }
        let dead = dead.into_iter().map(SegmentTombstones::from_bitmap).collect();
        Sources { dir, segments, dead, live: live.into_values().collect(), schema }
    }

    /// The files of a build from the documents that stay, and of a merge from the word lists if that
    /// is possible.
    fn build_and_merge(sources: &Sources) -> (Files, Option<Files>) {
        build_and_merge_each(sources, &[]).remove(0)
    }

    /// The same for each new segment, when one ends before each of `ends`, places among the documents
    /// that stay.
    fn build_and_merge_each(sources: &Sources, ends: &[usize]) -> Vec<(Files, Option<Files>)> {
        let schema = &sources.schema;
        let (built, merged) = (sources.dir.join("built"), sources.dir.join("merged"));
        let (segments, dead) = (&sources.segments, &sources.dead);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(3).build().unwrap();
        let mut keys = Vec::new();
        for (at, segment) in segments.iter().enumerate() {
            let blocks = 0..segment.docstore_block_count();
            let texts = super::texts_of(segments);
            let dead = Some(&dead[at]);
            keys.extend(read_merge_keys(&pool, schema, &texts, at, dead, blocks, None).unwrap());
        }
        assert_eq!(keys.len(), sources.live.len());
        let (mut first, mut start) = (0, (0, 0));
        let new_segment = |&end: &usize| {
            let mut keys = keys[std::mem::replace(&mut first, end)..end].to_vec();
            let next = |key: &MergeKey| (key.source as usize, key.doc + 1);
            let is_last = end == sources.live.len();
            let to = if is_last { (segments.len(), 0) } else { keys.last().map_or(start, next) };
            let span = std::mem::replace(&mut start, to)..to;
            let live = &sources.live;
            let at = |key: &MergeKey| live.binary_search_by_key(&key.order.2, |d| d.id).unwrap();
            let docs: Vec<_> = keys.iter().map(|key| live[at(key)].clone()).collect();
            for dir in [&built, &merged] {
                let _ = std::fs::remove_dir_all(dir);
                std::fs::create_dir_all(dir).unwrap();
            }
            build_segment_from_docs(&docs, &built, schema, 1).unwrap();
            keys.sort_unstable_by_key(|k| k.order);
            let meta = merge_lists::build(
                segments, dead, &keys, None, span, &merged, schema, &pool, 3, None,
            );
            (files_of(&built), meta.unwrap().map(|_| files_of(&merged)))
        };
        ends.iter().chain([&sources.live.len()]).map(new_segment).collect()
    }

    #[test]
    fn a_merge_of_word_lists_gives_the_files_of_a_build() {
        let merge = |seed| {
            let sources = random_sources("merge", seed, seed % 3 != 0);
            let mut is_from_lists = false;
            if !sources.live.is_empty() {
                // Every other time into three segments.
                let docs = sources.live.len();
                let mut ends = Vec::new();
                if seed % 2 == 0 && docs > 2 {
                    let first = 1 + seed as usize * 7 % (docs - 2);
                    ends = vec![first, first + 1 + seed as usize % (docs - first - 1)];
                }
                let all: u32 = sources.segments.iter().map(|segment| segment.meta.doc_count).sum();
                for (built, merged) in build_and_merge_each(&sources, &ends) {
                    is_from_lists = merged.is_some();
                    let few_go = all as usize - docs <= docs / 2;
                    assert!(!ends.is_empty() || is_from_lists == few_go, "seed {seed}");
                    if let Some(merged) = merged {
                        assert_same_files(&built, &merged, &format!("seed {seed}, {ends:?}"));
                    }
                }
            }
            is_from_lists
        };
        let seeds_to_try =
            std::env::var("TALONSEARCH_MERGE_SEEDS").map_or(100, |n| n.parse().unwrap());
        let next = AtomicU64::new(1);
        let some = || {
            let seeds = std::iter::repeat_with(|| next.fetch_add(1, Ordering::Relaxed));
            seeds.take_while(|&seed| seed <= seeds_to_try).filter(|&seed| merge(seed)).count()
        };
        // Not on threads of Rayon, which begin the next seed while they wait for a build.
        let merges: usize = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8).map(|_| scope.spawn(some)).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).sum()
        });
        assert!(merges as u64 > seeds_to_try / 2, "{merges}");
    }

    /// A merge as the engine does it, of the segments as they are on disk now.
    fn merge_again(sources: &Sources) -> Files {
        let open = |at| MmapSegment::open(&sources.dir.join(format!("seg_{at}"))).unwrap();
        let segments: Vec<_> = (0..sources.dead.len()).map(|at| Arc::new(open(at))).collect();
        let root = sources.dir.join("new");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let names = compact_segments_into_waves(
            &segments,
            &sources.dead,
            &root,
            &AtomicU64::new(1),
            &sources.schema,
            2,
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(names.len(), 1);
        files_of(&root.join(&names[0]))
    }

    fn sources_with(name: &str, docs: Range<usize>, typed: bool) -> (Sources, Files) {
        let mut all = (1..99).map(|seed| random_sources(name, seed, typed));
        let is_wanted =
            |s: &Sources| docs.contains(&s.live.len()) && build_and_merge(s).1.is_some();
        let sources = all.find(is_wanted).unwrap();
        let built = files_of(&sources.dir.join("built"));
        (sources, built)
    }

    #[test]
    fn a_merge_repairs_damaged_word_lists() {
        for file in ["postings.bin", "positions.bin", "dict.zst", "infix.zst"] {
            let (mut sources, built) = sources_with("damaged", 500..9999, true);
            // Windows refuses to overwrite a file while a memory mapping of it is open.
            sources.segments.clear();
            for at in 0..sources.dead.len() {
                let path = sources.dir.join(format!("seg_{at}")).join(file);
                let mut bytes = std::fs::read(&path).unwrap();
                // The header of the dictionary is checked when a segment is opened.
                let from = bytes.len() / 2;
                bytes[from..].fill(0xff);
                std::fs::write(&path, bytes).unwrap();
            }
            assert_same_files(&built, &merge_again(&sources), file);
        }
    }

    #[test]
    fn a_merge_copies_blocks_packed_with_the_older_dictionary() {
        let schema = IndexSchema::default();
        let dir = new_dir("copyblock");
        let docs = |from: u64, count: u64| -> Vec<DocInput> {
            (from..from + count)
                .map(|id| DocInput {
                    id,
                    title: format!("title number {id}"),
                    body: format!("the body of document {id} has some words to pack into blocks"),
                    ..DocInput::default()
                })
                .collect()
        };
        let (a_docs, b_docs) = (docs(1, 80), docs(81, 40));
        let path_a = dir.join("seg_1");
        build_segment_from_docs(&a_docs, &path_a, &schema, 1).unwrap();
        let path_b = dir.join("seg_2");
        build_segment_from_docs_with_older_dict(
            &b_docs,
            None,
            &path_b,
            &schema,
            1,
            Some(OlderDict { path: &path_a.join("docstore.dict"), is_enough: true }),
        )
        .unwrap();
        let segments: Vec<_> = [&path_a, &path_b]
            .into_iter()
            .map(|path| Arc::new(MmapSegment::open(path).unwrap()))
            .collect();
        let dead: Vec<_> =
            segments.iter().map(|_| SegmentTombstones::from_bitmap(RoaringBitmap::new())).collect();
        let texts = super::texts_of(&segments);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let mut keys = Vec::new();
        for (at, segment) in segments.iter().enumerate() {
            keys.extend(
                read_merge_keys(
                    &pool,
                    &schema,
                    &texts,
                    at,
                    Some(&dead[at]),
                    0..segment.docstore_block_count(),
                    None,
                )
                .unwrap(),
            );
        }
        keys.sort_unstable_by_key(|k| k.order);
        let merged_dir = dir.join("merged");
        std::fs::create_dir_all(&merged_dir).unwrap();
        let meta = merge_lists::build(
            &segments,
            &dead,
            &keys,
            None,
            (0, 0)..(2, 0),
            &merged_dir,
            &schema,
            &pool,
            2,
            Some(OlderDict { path: &path_a.join("docstore.dict"), is_enough: false }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(meta.doc_count, 120);
        let merged = MmapSegment::open(&merged_dir).unwrap();
        // A merge with an older dictionary now separates values instead: the sources' blocks
        // are retained and addressed by handle, so the merged segment packs no block itself.
        // (Verbatim block copies remain the fallback path's mechanism.)
        assert!(merged.has_handles(), "the merge should separate values");
        assert_eq!(merged.packed_block(0), None);
        for (at, doc) in a_docs.iter().chain(&b_docs).enumerate() {
            let got = merged.get_doc_by_internal_id(at as u32).unwrap();
            assert_eq!(
                (got.id, got.title.as_ref(), got.body.as_ref()),
                (doc.id, doc.title.as_str(), doc.body.as_str()),
                "document {at}"
            );
        }
    }

    #[test]
    fn a_value_separated_merge_keeps_its_documents_after_the_sources_go() {
        let schema = IndexSchema::default();
        let dir = new_dir("valuesep");
        let docs = |from: u64, count: u64| -> Vec<DocInput> {
            (from..from + count)
                .map(|id| DocInput {
                    id,
                    title: format!("title number {id}"),
                    body: format!("the body of document {id} has some words to retain in blocks"),
                    status: "active".into(),
                    category: "guide".into(),
                    year: 2024,
                    ..DocInput::default()
                })
                .collect()
        };
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let merge_into = |segments: &[Arc<MmapSegment>],
                          dead: &[SegmentTombstones],
                          older: &Path,
                          out: &Path| {
            let texts = super::texts_of(segments);
            let mut keys = Vec::new();
            for (at, segment) in segments.iter().enumerate() {
                keys.extend(
                    read_merge_keys(
                        &pool,
                        &schema,
                        &texts,
                        at,
                        Some(&dead[at]),
                        0..segment.docstore_block_count(),
                        None,
                    )
                    .unwrap(),
                );
            }
            keys.sort_unstable_by_key(|k| k.order);
            std::fs::create_dir_all(out).unwrap();
            merge_lists::build(
                segments,
                dead,
                &keys,
                None,
                (0, 0)..(segments.len(), 0),
                out,
                &schema,
                &pool,
                2,
                Some(OlderDict { path: older, is_enough: false }),
            )
            .unwrap()
            .unwrap()
        };
        let check_all = |seg: &MmapSegment, want: &[DocInput]| {
            assert_eq!(seg.meta.doc_count as usize, want.len());
            for (at, doc) in want.iter().enumerate() {
                let got = seg.get_doc_by_internal_id(at as u32).unwrap();
                assert_eq!(
                    (got.id, got.title.as_ref(), got.body.as_ref(), got.status.as_ref(), got.year),
                    (doc.id, doc.title.as_str(), doc.body.as_str(), doc.status.as_str(), doc.year),
                    "document {at}"
                );
            }
        };
        let (a_docs, b_docs, c_docs) = (docs(1, 200), docs(201, 200), docs(401, 200));
        let path_a = dir.join("seg_1");
        build_segment_from_docs(&a_docs, &path_a, &schema, 1).unwrap();
        let path_b = dir.join("seg_2");
        build_segment_from_docs_with_older_dict(
            &b_docs,
            None,
            &path_b,
            &schema,
            1,
            Some(OlderDict { path: &path_a.join("docstore.dict"), is_enough: true }),
        )
        .unwrap();
        let path_c = dir.join("seg_3");
        build_segment_from_docs_with_older_dict(
            &c_docs,
            None,
            &path_c,
            &schema,
            1,
            Some(OlderDict { path: &path_a.join("docstore.dict"), is_enough: true }),
        )
        .unwrap();
        let open = |p: &Path| Arc::new(MmapSegment::open(p).unwrap());
        let dead2: Vec<_> =
            (0..2).map(|_| SegmentTombstones::from_bitmap(RoaringBitmap::new())).collect();
        let merged_dir = dir.join("merged");
        let first = vec![open(&path_a), open(&path_b)];
        merge_into(&first, &dead2, &path_a.join("docstore.dict"), &merged_dir);
        let mut want: Vec<_> = a_docs.iter().chain(&b_docs).cloned().collect();
        let merged = open(&merged_dir);
        assert!(merged.has_handles());
        check_all(&merged, &want);
        drop(first);
        drop(merged);
        // The retained blocks are hardlinks in the merged segment: deleting the sources'
        // directories, as publishing a manifest does, leaves every document readable. A stop
        // before publishing instead leaves the sources untouched (the links are only added).
        std::fs::remove_dir_all(&path_a).unwrap();
        std::fs::remove_dir_all(&path_b).unwrap();
        let merged = open(&merged_dir);
        check_all(&merged, &want);
        // A second merge resolves handles through the first segment's, transitively.
        let dead2: Vec<_> =
            (0..2).map(|_| SegmentTombstones::from_bitmap(RoaringBitmap::new())).collect();
        let second = vec![merged, open(&path_c)];
        let merged2_dir = dir.join("merged2");
        merge_into(&second, &dead2, &merged_dir.join("docstore.dict"), &merged2_dir);
        want.extend(c_docs.iter().cloned());
        let merged2 = open(&merged2_dir);
        assert!(merged2.has_handles());
        check_all(&merged2, &want);
        drop(second);
        std::fs::remove_dir_all(&merged_dir).unwrap();
        std::fs::remove_dir_all(&path_c).unwrap();
        check_all(&open(&merged2_dir), &want);
        // A merge abandoned before any manifest names it (a stop halfway) leaves only
        // unreferenced links: deleting its directory leaves the sources readable.
        let abandoned_dir = dir.join("abandoned");
        let ab_docs = docs(601, 40);
        let path_d = dir.join("seg_4");
        build_segment_from_docs(&ab_docs, &path_d, &schema, 1).unwrap();
        let pair = vec![open(&merged2_dir), open(&path_d)];
        let dead2: Vec<_> =
            (0..2).map(|_| SegmentTombstones::from_bitmap(RoaringBitmap::new())).collect();
        merge_into(&pair, &dead2, &merged2_dir.join("docstore.dict"), &abandoned_dir);
        drop(pair);
        super::remove_segment_dir(&abandoned_dir);
        check_all(&open(&merged2_dir), &want);
        check_all(&open(&path_d), &ab_docs);
    }

    #[test]
    fn a_merge_with_a_fifth_gone_rewrites_the_values_again() {
        // The garbage collection of retained blocks: past the live-ratio line a merge packs
        // the live documents again and the retained files go with the old segments.
        let schema = IndexSchema::default();
        let dir = new_dir("valuesgc");
        let docs = |from: u64, count: u64| -> Vec<DocInput> {
            (from..from + count)
                .map(|id| DocInput {
                    id,
                    title: format!("title number {id}"),
                    body: format!("the body of document {id} has some words to retain in blocks"),
                    status: "active".into(),
                    category: "guide".into(),
                    year: 2024,
                    ..DocInput::default()
                })
                .collect()
        };
        let (a_docs, b_docs) = (docs(1, 200), docs(201, 200));
        let path_a = dir.join("seg_1");
        build_segment_from_docs(&a_docs, &path_a, &schema, 1).unwrap();
        let path_b = dir.join("seg_2");
        build_segment_from_docs_with_older_dict(
            &b_docs,
            None,
            &path_b,
            &schema,
            1,
            Some(OlderDict { path: &path_a.join("docstore.dict"), is_enough: true }),
        )
        .unwrap();
        let segments: Vec<_> = [&path_a, &path_b]
            .into_iter()
            .map(|p| Arc::new(MmapSegment::open(p).unwrap()))
            .collect();
        let gone: RoaringBitmap = (100..200).collect();
        let dead = vec![
            SegmentTombstones::from_bitmap(RoaringBitmap::new()),
            SegmentTombstones::from_bitmap(gone),
        ];
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let texts = super::texts_of(&segments);
        let mut keys = Vec::new();
        for (at, segment) in segments.iter().enumerate() {
            keys.extend(
                read_merge_keys(
                    &pool,
                    &schema,
                    &texts,
                    at,
                    Some(&dead[at]),
                    0..segment.docstore_block_count(),
                    None,
                )
                .unwrap(),
            );
        }
        keys.sort_unstable_by_key(|k| k.order);
        let merged_dir = dir.join("merged");
        std::fs::create_dir_all(&merged_dir).unwrap();
        let meta = merge_lists::build(
            &segments,
            &dead,
            &keys,
            None,
            (0, 0)..(2, 0),
            &merged_dir,
            &schema,
            &pool,
            2,
            Some(OlderDict { path: &path_a.join("docstore.dict"), is_enough: false }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(meta.doc_count, 300);
        let merged = MmapSegment::open(&merged_dir).unwrap();
        assert!(!merged.has_handles(), "a fifth gone must materialize the values");
        assert!(!merged_dir.join("handles.bin").exists());
        let want: Vec<_> = a_docs.iter().chain(&b_docs[..100]).collect();
        for (at, doc) in want.iter().enumerate() {
            let got = merged.get_doc_by_internal_id(at as u32).unwrap();
            assert_eq!((got.id, got.title.as_ref()), (doc.id, doc.title.as_str()), "document {at}");
        }
    }

    #[test]
    fn a_merge_notices_one_wrong_byte_in_a_list() {
        let (mut sources, built) = sources_with("byte", 100..300, true);
        // Windows refuses to overwrite a file while a memory mapping of it is open.
        sources.segments.clear();
        for file in ["postings.bin", "positions.bin", "infix.zst"] {
            let path = sources.dir.join("seg_0").join(file);
            let right = std::fs::read(&path).unwrap();
            // A segment with another header is not opened.
            let start = if file == "infix.zst" { 40 + 4 * parts_of(&right) } else { 0 };
            for at in (start..right.len()).step_by(right.len() / 60 + 1) {
                let mut bytes = right.clone();
                bytes[at] ^= 1;
                std::fs::write(&path, bytes).unwrap();
                assert_same_files(&built, &merge_again(&sources), &format!("{file} at {at}"));
            }
            std::fs::write(&path, right).unwrap();
        }
    }

    #[test]
    fn a_merge_keeps_the_length_of_a_document_that_repeats_a_word() {
        let mut sources = random_sources("repeats", 1, true);
        let doc = |id, body: String| DocInput { id, body, ..DocInput::default() };
        let of_segment = [doc(9000, "again ".repeat(70_000)), doc(9001, "again once".into())];
        let path = sources.dir.join(format!("seg_{}", sources.segments.len()));
        build_segment_from_docs(&of_segment, &path, &sources.schema, 1).unwrap();
        sources.segments.push(Arc::new(MmapSegment::open(&path).unwrap()));
        sources.dead.push(SegmentTombstones::empty());
        sources.live.extend(of_segment);
        let (built, from_lists) = build_and_merge(&sources);
        assert!(from_lists.is_some(), "the lists have all 70,000 places");
        assert_same_files(&built, &merge_again(&sources), "a repeated word");
    }

    #[test]
    fn a_segment_with_the_words_of_another_version_is_refused() {
        let (sources, _) = sources_with("rules", 0..10, false);
        let dir = sources.dir.join("seg_0");
        std::fs::remove_file(dir.join("sums.bin")).unwrap();
        let meta = std::fs::read_to_string(dir.join("meta.json")).unwrap();
        let ours = format!("\"word_rules\": {}", super::WORD_RULES);
        let newer = format!("\"word_rules\": {}", super::WORD_RULES + 1);
        // The first versions did not write one.
        for other in ["\"word_rules\": 1", &newer, "\"word\": 0"] {
            assert!(meta.contains(&ours));
            std::fs::write(dir.join("meta.json"), meta.replace(&ours, other)).unwrap();
            let refused = MmapSegment::open(&dir).unwrap_err();
            assert_eq!(refused.kind(), std::io::ErrorKind::InvalidData);
            let way = if other == newer { "or a later one" } else { "`talonsearch upgrade '" };
            assert!(refused.to_string().contains(way), "{refused}");
        }
    }

    #[test]
    fn threads_that_load_words_at_the_same_time_all_get_them() {
        let (dir, _) = segment_with_many_words("words_at_once");
        // None stands for all words.
        let load = |seg: &MmapSegment, letter: Option<u8>| {
            let words = words_of(seg, letter);
            (words.len(), words)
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

    /// How many parts the bytes of `infix.zst` have.
    fn parts_of(infix: &[u8]) -> usize {
        (u32::from_le_bytes(infix[8..12].try_into().unwrap()) as usize).div_ceil(256)
    }

    /// The spellings that start with a letter, or all.
    fn words_of(seg: &MmapSegment, letter: Option<u8>) -> Vec<Vec<u8>> {
        let infix = seg.infix();
        let blocks = letter.map_or(0..infix.block_count(), |l| infix.blocks_with_prefix(&[l]));
        let mut words = Vec::new();
        for block in blocks {
            infix.for_each_in_block(block, 0..usize::MAX, |word, _| {
                if letter.is_none_or(|l| word[0] == l) {
                    words.push(word.to_vec());
                }
            });
        }
        words
    }

    /// All documents can have a year of their own, and a search can ask for the years of many.
    #[test]
    fn the_years_of_many_documents_are_read_once() {
        const DOCS: u32 = 2_000;
        let dir = std::env::temp_dir().join(format!("talon_years_{}", std::process::id()));
        let year = |id: u64| 1 + (id * 7 % u64::from(DOCS)) as u32;
        let doc = |id| DocInput { id, year: year(id), ..Default::default() };
        let docs: Vec<_> = (0..u64::from(DOCS)).map(doc).collect();
        build_segment_from_docs(&docs, &dir, &IndexSchema::default(), 1).unwrap();
        let segment = MmapSegment::open(&dir).unwrap();
        for step in [1, 2, 900] {
            let asked: Vec<u32> = (0..DOCS).rev().step_by(step).collect();
            let (deadline, looks) = Deadline::at_look(u64::MAX);
            let found = segment
                .years(asked.iter().copied(), &Ticks::new(&Clock::new(None, Some(&deadline))));
            let of = |&n: &u32| year(segment.external_id(n));
            assert_eq!(found, asked.iter().map(of).collect::<Vec<_>>());
            let looks = looks.count.load(std::sync::atomic::Ordering::Relaxed);
            assert!((3..=u64::from(DOCS) + 1).contains(&looks), "{looks} looks");
        }
        drop(segment);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn words_that_could_not_be_read_are_read_again() {
        let (dir, path) = segment_with_many_words("words_again");
        let clock = Clock::new(Some(0), None);
        let right = std::fs::read(&path).unwrap();
        let seg = MmapSegment::open(&dir).unwrap();
        // In place, because the segment has the file mapped.
        let overwrite = |bytes: &[u8]| {
            let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            std::io::Write::write_all(&mut file, bytes).unwrap();
        };
        let mut broken = right.clone();
        let start = 40 + 4 * parts_of(&right);
        broken[start..].fill(0xff);
        overwrite(&broken);
        for letter in [None, Some(b'c')] {
            assert!(whole(|| Ok(words_of(&seg, letter))).is_err());
        }
        assert!(whole(|| Ok(seg.infix().blocks_with(b"abc", false, &Ticks::new(&clock)))).is_err());
        overwrite(&right);
        assert!(words_of(&seg, None).len() > 20_000 && words_of(&seg, Some(b'c')).len() > 500);
        assert_ne!(seg.infix().blocks_with(b"abc", false, &Ticks::new(&clock)).len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_small_document_is_read_without_its_large_neighbours() {
        let dir = std::env::temp_dir().join(format!("talon_neighbours_{}", std::process::id()));
        // One large document in the first block. The second is as small as most, and the third ends early.
        let body = |id: u64| format!("text {id} ").repeat(if id == 3 { 500_000 } else { 9 });
        let docs: Vec<_> =
            (1..=19).map(|id| DocInput { id, body: body(id), ..Default::default() }).collect();
        build_segment_from_docs(&docs, &dir, &IndexSchema::default(), 1).unwrap();
        let segment = MmapSegment::open(&dir).unwrap();
        let blocks: Vec<_> = (0..3).map(|b| segment.packed_block(b).unwrap()).collect();
        assert_eq!(
            blocks.iter().map(|b| OneByOne::of(b, None).is_some()).collect::<Vec<_>>(),
            [true, false, false]
        );
        for id in [1, 3, 2, 8, 9, 3, 19, 17] {
            assert_eq!(segment.get_doc_by_internal_id(id - 1).unwrap(), docs[id as usize - 1]);
            let unpacked = DOC_DECODE_CACHE.with_borrow(|cache| cache.raw.len());
            assert!(id == 3 || unpacked < 2_000, "{id}: {unpacked}");
        }
        for block in 0..3 {
            let of_block = &docs[block * 8..docs.len().min(block * 8 + 8)];
            assert_eq!(segment.decode_stored_block(block, |_| true).unwrap(), of_block);
            let last = segment.decode_stored_block(block, |slot| slot == 2).unwrap();
            assert_eq!(last, of_block[2..3]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_thread_keeps_the_room_of_a_rare_large_block() {
        let dir = std::env::temp_dir().join(format!("talon_large_block_{}", std::process::id()));
        // The first two unpack to 5.6 MB each.
        let body = |id: u64| format!("text {id} ").repeat(if id <= 2 { 800_000 } else { 1 });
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

    /// Equal scores are put in order by it, so it must not unpack a document for each hit.
    #[test]
    fn the_place_of_a_document_with_a_value_of_its_own_is_not_read_from_its_text() {
        let dir = std::env::temp_dir().join(format!("talon_own_places_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fields = serde_json::json!({ "shop": "customer", "title": "title", "n": "number" });
        let schema: IndexSchema =
            serde_json::from_value(serde_json::json!({ "fields": fields })).unwrap();
        let engine = crate::TalonEngine::create_empty(&dir, schema).unwrap();
        let doc = |id| serde_json::json!({ "id": id, "shop": id % 3, "title": "x", "n": id * 7 });
        let docs: Vec<_> = (0..5_000).map(doc).collect();
        let docs = engine.mapper().docs_from_value(docs.into()).unwrap();
        engine.upsert(docs.clone()).unwrap();
        engine.flush_l0(1).unwrap();
        let snap = engine.snap.load_full();
        let segment = &snap.segments[0];
        for _ in 0..2 {
            for place in 0..5_000 {
                let doc = &docs[segment.external_id(place) as usize];
                let wanted = crate::memtable::canonical_key(&engine.schema().fields, doc);
                assert_eq!(segment.canonical_key_with(place, true, None).0, wanted);
            }
        }
        let runs = segment.sort_runs.get().unwrap().as_ref().unwrap();
        assert_eq!((runs.parts, runs.keys.len()), (1, 3));
        drop((snap, engine));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
