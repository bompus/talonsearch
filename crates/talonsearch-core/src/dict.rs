use crate::codec::{read_varint, write_varint};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use std::cmp::Ordering;
use std::io::{self, BufReader, Read};
use std::sync::OnceLock;

pub const FC_BLOCK: usize = 32;
const DICT_ZSTD_LEVEL: i32 = 3;

/// Compact on-disk & in-memory term metadata (32 bytes packed, holding contiguous `positions_offset`).
#[derive(Debug, Clone, Copy)]
pub struct TermMeta {
    pub df: u32,
    pub postings_offset: u64,
    pub positions_offset: u64,
    pub postings_len: u32,
    pub block_count: u32,
    pub max_score: f32,
}

impl TermMeta {
    pub const BYTES: usize = 32;

    #[inline]
    pub fn is_pulsed(&self) -> bool {
        self.df == 1 && self.block_count == 0
    }

    #[inline]
    pub fn new_pulsed(doc_id: u32, packed_tf: u32, first_pos: u32, max_score: f32) -> Self {
        Self {
            df: 1,
            postings_offset: u64::from(doc_id) | (u64::from(packed_tf) << 32),
            positions_offset: 0,
            postings_len: first_pos,
            block_count: 0,
            max_score,
        }
    }

    #[inline]
    pub fn pulsed_doc(&self) -> u32 {
        self.postings_offset as u32
    }

    #[inline]
    pub fn pulsed_tf(&self) -> u32 {
        (self.postings_offset >> 32) as u32
    }

    #[inline]
    pub fn pulsed_pos(&self) -> u32 {
        self.postings_len
    }

    #[inline]
    pub fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.df.to_le_bytes());
        out.extend_from_slice(&self.postings_offset.to_le_bytes());
        out.extend_from_slice(&self.positions_offset.to_le_bytes());
        out.extend_from_slice(&self.postings_len.to_le_bytes());
        out.extend_from_slice(&self.block_count.to_le_bytes());
        out.extend_from_slice(&self.max_score.to_le_bytes());
    }

    #[inline]
    pub fn read_from(b: &[u8]) -> Self {
        Self {
            df: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            postings_offset: u64::from_le_bytes(b[4..12].try_into().unwrap()),
            positions_offset: u64::from_le_bytes(b[12..20].try_into().unwrap()),
            postings_len: u32::from_le_bytes(b[20..24].try_into().unwrap()),
            block_count: u32::from_le_bytes(b[24..28].try_into().unwrap()),
            max_score: f32::from_le_bytes(b[28..32].try_into().unwrap()),
        }
    }
}

/// Prefix-compressed (front-coded) sorted string table in 32-key restart blocks.
#[derive(Debug)]
pub struct FrontCodedStrings {
    pub count: u32,
    pub block_offsets: Vec<u32>,
    pub data: Vec<u8>,
    pub block_min_len: Vec<u8>,
    pub block_max_len: Vec<u8>,
    pub first_byte_blocks: [(u32, u32); 256],
}

impl FrontCodedStrings {
    fn from_raw(count: u32, block_offsets: Vec<u32>, data: Vec<u8>) -> Self {
        let mut fc = Self {
            count,
            block_offsets,
            data,
            block_min_len: Vec::new(),
            block_max_len: Vec::new(),
            first_byte_blocks: [(0, 0); 256],
        };
        fc.rebuild_block_index();
        fc
    }

    /// Computes per-block `(min_len, max_len)` and 256-entry `first_byte_blocks` in one linear pass.
    fn rebuild_block_index(&mut self) {
        let nb = self.num_blocks();
        self.block_min_len = Vec::with_capacity(nb);
        self.block_max_len = Vec::with_capacity(nb);
        self.first_byte_blocks = [(0, 0); 256];
        if nb == 0 {
            return;
        }

        // Single linear pass: compute per-block `(min_len, max_len)` and exact `[lo, hi)` block
        // spans per first byte (`first_byte_blocks`) without 512 binary searches.
        let mut first_ge = [nb as u32; 256];
        let mut next_byte = 0usize;
        for blk in 0..nb {
            let base_id = blk * FC_BLOCK;
            let blk_cnt = (self.count as usize - base_id).min(FC_BLOCK);
            let mut c = self.block_offsets[blk] as usize;
            let len0 = read_varint(&self.data, &mut c) as usize;
            let fb = if len0 > 0 { self.data[c] as usize } else { 0 };
            while next_byte <= fb {
                first_ge[next_byte] = blk as u32;
                next_byte += 1;
            }
            let mut min_l = len0.min(255) as u8;
            let mut max_l = len0.min(255) as u8;
            c += len0;
            for _ in 1..blk_cnt {
                let shared = read_varint(&self.data, &mut c) as usize;
                let slen = read_varint(&self.data, &mut c) as usize;
                let full_len = (shared + slen).min(255) as u8;
                min_l = min_l.min(full_len);
                max_l = max_l.max(full_len);
                c += slen;
            }
            self.block_min_len.push(min_l);
            self.block_max_len.push(max_l);
        }
        for b in 0..=255usize {
            let start_blk = first_ge[b].saturating_sub(1);
            let end_blk = if b == 255 { nb as u32 } else { first_ge[b + 1] };
            self.first_byte_blocks[b] = (start_blk, end_blk);
        }
    }

    pub fn build_from_sorted<I, S>(iter: I, count_hint: usize) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let est_blocks = count_hint.div_ceil(FC_BLOCK);
        let mut block_offsets = Vec::with_capacity(est_blocks + 1);
        let mut data = Vec::with_capacity(count_hint * 6);
        let mut prev: Vec<u8> = Vec::with_capacity(64);
        let mut count = 0u32;

        for s in iter {
            let b = s.as_ref().as_bytes();
            let slot = (count as usize) % FC_BLOCK;
            if slot == 0 {
                block_offsets.push(data.len() as u32);
                write_varint(b.len() as u32, &mut data);
                data.extend_from_slice(b);
            } else {
                let max_shared = prev.len().min(b.len());
                let mut shared = 0usize;
                while shared < max_shared && prev[shared] == b[shared] {
                    shared += 1;
                }
                let suffix = &b[shared..];
                write_varint(shared as u32, &mut data);
                write_varint(suffix.len() as u32, &mut data);
                data.extend_from_slice(suffix);
            }
            prev.clear();
            prev.extend_from_slice(b);
            count += 1;
        }
        block_offsets.push(data.len() as u32);

        Self::from_raw(count, block_offsets, data)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.count as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    fn num_blocks(&self) -> usize {
        self.block_offsets.len().saturating_sub(1)
    }

    #[inline]
    fn first_key(&self, blk: usize) -> &[u8] {
        let mut c = self.block_offsets[blk] as usize;
        let len = read_varint(&self.data, &mut c) as usize;
        &self.data[c..c + len]
    }

    /// Returns the longest byte prefix guaranteed to be shared by every key in `blk`.
    /// Because keys are sorted lexicographically, every key in `blk` lies in
    /// `[first_key(blk), first_key(blk + 1))`, so the common prefix of those two boundaries
    /// is an exact prefix of all keys in `blk` (empty for the final block).
    #[inline]
    pub fn block_common_prefix(&self, blk: usize) -> &[u8] {
        if blk + 1 >= self.num_blocks() {
            return &[];
        }
        let a = self.first_key(blk);
        let b = self.first_key(blk + 1);
        let max_len = a.len().min(b.len());
        let mut i = 0usize;
        while i < max_len && a[i] == b[i] {
            i += 1;
        }
        &a[..i]
    }

    #[inline]
    pub fn lookup(&self, key: &[u8]) -> Option<u32> {
        let nb = self.num_blocks();
        if nb == 0 {
            return None;
        }
        let (mut lo, mut hi) = if let Some(&fb) = key.first() {
            let (s, e) = self.first_byte_blocks[fb as usize];
            (s as usize, e as usize)
        } else {
            (0usize, nb)
        };
        if lo >= hi {
            return None;
        }
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            match self.first_key(mid).cmp(key) {
                Ordering::Less => lo = mid + 1,
                Ordering::Equal => return Some((mid * FC_BLOCK) as u32),
                Ordering::Greater => hi = mid,
            }
        }
        if lo == 0 {
            return None;
        }
        let blk = lo - 1;
        let klen = key.len().min(255) as u8;
        if klen < self.block_min_len[blk] || klen > self.block_max_len[blk] {
            return None;
        }
        self.lookup_in_block(blk, key)
    }

    #[inline]
    fn lookup_in_block(&self, blk: usize, key: &[u8]) -> Option<u32> {
        let blk_start = blk * FC_BLOCK;
        let blk_cnt = (self.count as usize - blk_start).min(FC_BLOCK);

        let mut c = self.block_offsets[blk] as usize;
        let len0 = read_varint(&self.data, &mut c) as usize;
        let key0 = &self.data[c..c + len0];
        c += len0;

        let mut stack_buf = [0u8; 256];
        if len0 <= stack_buf.len() {
            stack_buf[..len0].copy_from_slice(key0);
            for slot in 1..blk_cnt {
                let shared = read_varint(&self.data, &mut c) as usize;
                let slen = read_varint(&self.data, &mut c) as usize;
                let suffix = &self.data[c..c + slen];
                c += slen;
                if shared + slen > stack_buf.len() {
                    return self.lookup_block_heap(blk, blk_cnt, key);
                }
                stack_buf[shared..shared + slen].copy_from_slice(suffix);
                let cur_len = shared + slen;
                match stack_buf[..cur_len].cmp(key) {
                    Ordering::Equal => return Some((blk_start + slot) as u32),
                    Ordering::Greater => return None,
                    Ordering::Less => {}
                }
            }
            return None;
        }
        self.lookup_block_heap(blk, blk_cnt, key)
    }

    #[cold]
    fn lookup_block_heap(&self, blk: usize, blk_cnt: usize, key: &[u8]) -> Option<u32> {
        let blk_start = blk * FC_BLOCK;
        let mut c = self.block_offsets[blk] as usize;
        let len0 = read_varint(&self.data, &mut c) as usize;
        let mut buf = Vec::with_capacity(len0.max(256));
        buf.extend_from_slice(&self.data[c..c + len0]);
        c += len0;
        for slot in 1..blk_cnt {
            let shared = read_varint(&self.data, &mut c) as usize;
            let slen = read_varint(&self.data, &mut c) as usize;
            buf.truncate(shared);
            buf.extend_from_slice(&self.data[c..c + slen]);
            c += slen;
            match buf.as_slice().cmp(key) {
                Ordering::Equal => return Some((blk_start + slot) as u32),
                Ordering::Greater => return None,
                Ordering::Less => {}
            }
        }
        None
    }

    pub fn decode_block(&self, blk: usize, out_bytes: &mut Vec<u8>, out_offsets: &mut Vec<u32>) {
        out_bytes.clear();
        out_offsets.clear();
        let blk_start = blk * FC_BLOCK;
        let blk_cnt = (self.count as usize - blk_start).min(FC_BLOCK);
        if blk_cnt == 0 {
            return;
        }
        let mut c = self.block_offsets[blk] as usize;
        let len0 = read_varint(&self.data, &mut c) as usize;
        out_offsets.push(0);
        out_bytes.extend_from_slice(&self.data[c..c + len0]);
        c += len0;
        out_offsets.push(out_bytes.len() as u32);

        for slot in 1..blk_cnt {
            let shared = read_varint(&self.data, &mut c) as usize;
            let slen = read_varint(&self.data, &mut c) as usize;
            let prev_start = out_offsets[slot - 1] as usize;
            out_bytes.reserve(shared + slen);
            out_bytes.extend_from_within(prev_start..prev_start + shared);
            out_bytes.extend_from_slice(&self.data[c..c + slen]);
            c += slen;
            out_offsets.push(out_bytes.len() as u32);
        }
    }

    /// Scans blocks sequentially in `[blk_start..blk_end)` with a stack buffer, invoking
    /// `cb(id, key)` for every key whose byte length falls in `[min_len..=max_len]`.
    pub fn for_each_in_blocks<F>(
        &self,
        blk_start: usize,
        blk_end: usize,
        min_len: usize,
        max_len: usize,
        mut cb: F,
    ) where
        F: FnMut(u32, &str),
    {
        let mut stack_buf = [0u8; 256];
        let mut heap_buf: Vec<u8> = Vec::new();
        let min_u8 = min_len.min(255) as u8;
        let max_u8 = max_len.min(255) as u8;
        for blk in blk_start..blk_end.min(self.num_blocks()) {
            if self.block_max_len[blk] < min_u8
                || (max_len < 255 && self.block_min_len[blk] > max_u8)
            {
                continue;
            }
            let base_id = blk * FC_BLOCK;
            let blk_cnt = (self.count as usize - base_id).min(FC_BLOCK);
            let mut c = self.block_offsets[blk] as usize;
            let len0 = read_varint(&self.data, &mut c) as usize;
            let mut use_heap = len0 > stack_buf.len();
            if use_heap {
                heap_buf.clear();
                heap_buf.extend_from_slice(&self.data[c..c + len0]);
            } else {
                stack_buf[..len0].copy_from_slice(&self.data[c..c + len0]);
            }
            c += len0;
            if (min_len..=max_len).contains(&len0) {
                let bytes = if use_heap { heap_buf.as_slice() } else { &stack_buf[..len0] };
                if let Ok(s) = std::str::from_utf8(bytes) {
                    cb(base_id as u32, s);
                }
            }
            let mut cur_len = len0;
            for slot in 1..blk_cnt {
                let shared = read_varint(&self.data, &mut c) as usize;
                let slen = read_varint(&self.data, &mut c) as usize;
                let full_len = shared + slen;
                if !use_heap && full_len <= stack_buf.len() {
                    stack_buf[shared..full_len].copy_from_slice(&self.data[c..c + slen]);
                    cur_len = full_len;
                } else {
                    if !use_heap {
                        heap_buf.clear();
                        heap_buf.extend_from_slice(&stack_buf[..cur_len]);
                        use_heap = true;
                    }
                    heap_buf.truncate(shared);
                    heap_buf.extend_from_slice(&self.data[c..c + slen]);
                    cur_len = full_len;
                }
                c += slen;
                if (min_len..=max_len).contains(&full_len) {
                    let bytes = if use_heap { heap_buf.as_slice() } else { &stack_buf[..full_len] };
                    if let Ok(s) = std::str::from_utf8(bytes) {
                        cb((base_id + slot) as u32, s);
                    }
                }
            }
        }
    }

    /// Returns the half-open block range `[lo, hi)` that may contain keys starting with `first_byte`.
    #[inline]
    pub fn block_range_for_first_byte(&self, first_byte: u8) -> (usize, usize) {
        let (lo, hi) = self.first_byte_blocks[first_byte as usize];
        (lo as usize, hi as usize)
    }

    /// Returns the half-open block range `[lo, hi)` that may contain keys starting with `prefix`.
    /// O(log B) binary search over block first-keys (used for 2/3-byte fuzzy prefix pruning).
    #[inline]
    pub fn block_range_for_prefix(&self, prefix: &[u8]) -> (usize, usize) {
        let nb = self.num_blocks();
        if nb == 0 || prefix.is_empty() {
            return (0, nb);
        }
        let (b_lo, b_hi) = self.block_range_for_first_byte(prefix[0]);
        if prefix.len() == 1 || b_lo >= b_hi {
            return (b_lo, b_hi);
        }
        // Lower bound: first block whose `first_key >= prefix`, minus 1 (a matching key can sit in
        // the tail of the preceding block).
        let mut lo = b_lo;
        let mut hi = b_hi;
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            if self.first_key(mid) < prefix {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let start = lo.saturating_sub(1).max(b_lo);
        // Upper bound: first block whose `first_key` is strictly greater than all strings with `prefix`.
        let mut lo2 = start;
        let mut hi2 = b_hi;
        while lo2 < hi2 {
            let mid = lo2 + ((hi2 - lo2) >> 1);
            let fk = self.first_key(mid);
            if fk.starts_with(prefix) || fk < prefix {
                lo2 = mid + 1;
            } else {
                hi2 = mid;
            }
        }
        (start, lo2)
    }

    #[inline]
    pub fn block_count(&self) -> usize {
        self.num_blocks()
    }
}

#[derive(Debug)]
pub struct FrontCodedBlockCache {
    cached_blk: usize,
    bytes: Vec<u8>,
    offsets: Vec<u32>,
}

impl Default for FrontCodedBlockCache {
    fn default() -> Self {
        Self {
            cached_blk: usize::MAX,
            bytes: Vec::with_capacity(512),
            offsets: Vec::with_capacity(FC_BLOCK + 1),
        }
    }
}

impl FrontCodedBlockCache {
    #[inline]
    pub fn get(&mut self, table: &FrontCodedStrings, id: u32) -> &str {
        let blk = (id as usize) / FC_BLOCK;
        let slot = (id as usize) % FC_BLOCK;
        if self.cached_blk != blk {
            table.decode_block(blk, &mut self.bytes, &mut self.offsets);
            self.cached_blk = blk;
        }
        let s = self.offsets[slot] as usize;
        let e = self.offsets[slot + 1] as usize;
        std::str::from_utf8(&self.bytes[s..e]).unwrap_or("")
    }
}

#[inline]
pub fn pack_gram_key(s: &[u8]) -> u32 {
    match s.len() {
        2 => u32::from_le_bytes([s[0], s[1], 0, 2]),
        3 => u32::from_le_bytes([s[0], s[1], s[2], 3]),
        _ => 0,
    }
}

/// Lazy in-memory block-level delta-varint 3-gram inverted index over all `surfaces` (`FC_BLOCK`
/// IDs instead of surface IDs). Zero bytes on disk; built once on the first `FieldMask::All`
/// infix query of length >= 3 so arbitrary substring search skips >99.9% of surface blocks.
#[derive(Debug)]
pub struct BodyBlockTrigrams {
    keys: Vec<u32>,
    offsets: Vec<u32>,
    postings: Vec<u8>,
}

impl BodyBlockTrigrams {
    #[inline]
    pub fn lookup_block_bytes(&self, gram_key: u32) -> Option<&[u8]> {
        let idx = self.keys.binary_search(&gram_key).ok()?;
        let s = self.offsets[idx] as usize;
        let e = self.offsets[idx + 1] as usize;
        Some(&self.postings[s..e])
    }
}

const TERM_DICT_MAGIC: u32 = 0x544C_4E34;
const INFIX_DICT_MAGIC: u32 = 0x544C_4935;

fn write_fc(buf: &mut Vec<u8>, fc: &FrontCodedStrings) {
    buf.extend_from_slice(&fc.count.to_le_bytes());
    buf.extend_from_slice(&(fc.block_offsets.len() as u32).to_le_bytes());
    let mut prev = 0u32;
    for &off in &fc.block_offsets {
        write_varint(off - prev, buf);
        prev = off;
    }
    buf.extend_from_slice(&(fc.data.len() as u32).to_le_bytes());
    buf.extend_from_slice(&fc.data);
}

fn read_u32_stream<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_varint_stream<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut result = 0u32;
    let mut shift = 0u32;
    let mut byte = [0u8; 1];
    loop {
        r.read_exact(&mut byte)?;
        let b = byte[0];
        if shift >= 35 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "varint overflow"));
        }
        result |= u32::from(b & 0x7f) << shift;
        if b < 0x80 {
            return Ok(result);
        }
        shift += 7;
    }
}

fn read_fc_stream<R: Read>(r: &mut R) -> io::Result<FrontCodedStrings> {
    let count = read_u32_stream(r)?;
    let n_off = read_u32_stream(r)? as usize;
    let mut block_offsets = Vec::with_capacity(n_off);
    let mut acc = 0u32;
    for _ in 0..n_off {
        acc = acc
            .checked_add(read_varint_stream(r)?)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "fc offset overflow"))?;
        block_offsets.push(acc);
    }
    let dlen = read_u32_stream(r)? as usize;
    let mut data = vec![0u8; dlen];
    r.read_exact(&mut data)?;
    Ok(FrontCodedStrings::from_raw(count, block_offsets, data))
}

/// Core stem dictionary loaded eagerly on segment open (`dict.zst`).
#[derive(Debug)]
pub struct TermDict {
    pub terms: FrontCodedStrings,
    pub term_metas: Vec<TermMeta>,
}

/// Surface forms and delta-varint n-gram infix index loaded lazily on first infix/fuzzy query (`infix.zst`).
#[derive(Debug)]
pub struct InfixDict {
    pub surfaces: FrontCodedStrings,
    pub surface_meta: Vec<u32>,
    pub gram_keys: Vec<u32>,
    /// Byte offsets into `gram_postings` (`len == gram_keys.len() + 1`).
    pub gram_offsets: Vec<u32>,
    /// Delta-varint encoded sorted surface IDs per gram (3–4× lower RSS than `Vec<u32>`).
    pub gram_postings: Vec<u8>,
    /// Lazy block-level 3-gram inverted index over all surfaces (zero disk cost; built once on
    /// the first `FieldMask::All` infix query of length >= 3).
    body_block_trigrams: OnceLock<BodyBlockTrigrams>,
}

/// Builds the split `TermDict` (stems + posting/position offsets) and `InfixDict` (surfaces + grams).
pub fn build_dicts(
    sorted_terms: &[(String, TermMeta)],
    sorted_surfaces: &[(String, String, bool)],
    min_infix_len: Option<u8>,
) -> (TermDict, InfixDict) {
    let num_terms = sorted_terms.len();
    let mut term_metas = Vec::with_capacity(num_terms);
    let mut stem_to_id: FxHashMap<&str, u32> =
        FxHashMap::with_capacity_and_hasher(num_terms, FxBuildHasher);

    for (i, (t, m)) in sorted_terms.iter().enumerate() {
        term_metas.push(*m);
        stem_to_id.insert(t.as_str(), i as u32);
    }
    let terms = FrontCodedStrings::build_from_sorted(
        sorted_terms.iter().map(|(s, _)| s.as_str()),
        num_terms,
    );

    let num_surfaces = sorted_surfaces.len();
    let mut kept_surfaces: Vec<&str> = Vec::with_capacity(num_surfaces);
    let mut surface_meta = Vec::with_capacity(num_surfaces);

    let build_grams = min_infix_len.is_some();
    let min_w = min_infix_len.unwrap_or(2).clamp(2, 3) as usize;
    let mut gram_map: FxHashMap<u32, Vec<u32>> =
        FxHashMap::with_capacity_and_hasher(if build_grams { 16_384 } else { 0 }, FxBuildHasher);
    let mut seen_grams: FxHashSet<u32> = FxHashSet::default();

    for (surf, stem, in_tc) in sorted_surfaces {
        let Some(&tid) = stem_to_id.get(stem.as_str()) else {
            continue;
        };
        let sid = surface_meta.len() as u32;
        kept_surfaces.push(surf.as_str());
        surface_meta.push((tid << 1) | u32::from(*in_tc));

        if build_grams && *in_tc && surf.len() >= min_w && surf.is_ascii() {
            let b = surf.as_bytes();
            seen_grams.clear();
            for w in min_w..=3usize {
                if b.len() >= w {
                    for st in 0..=b.len() - w {
                        let gk = pack_gram_key(&b[st..st + w]);
                        if seen_grams.insert(gk) {
                            gram_map.entry(gk).or_default().push(sid);
                        }
                    }
                }
            }
        }
    }
    let surfaces = FrontCodedStrings::build_from_sorted(kept_surfaces, surface_meta.len());

    let mut gram_entries: Vec<(u32, Vec<u32>)> = gram_map.into_iter().collect();
    gram_entries.sort_unstable_by_key(|(k, _)| *k);

    let total_gram_postings: usize = gram_entries.iter().map(|(_, v)| v.len()).sum();
    let mut gram_keys = Vec::with_capacity(gram_entries.len());
    let mut gram_offsets = Vec::with_capacity(gram_entries.len() + 1);
    let mut gram_postings = Vec::with_capacity(total_gram_postings * 2);

    for (k, v) in gram_entries {
        gram_keys.push(k);
        gram_offsets.push(gram_postings.len() as u32);
        let mut prev_sid = 0u32;
        for sid in v {
            write_varint(sid - prev_sid, &mut gram_postings);
            prev_sid = sid;
        }
    }
    gram_offsets.push(gram_postings.len() as u32);

    (
        TermDict { terms, term_metas },
        InfixDict {
            surfaces,
            surface_meta,
            gram_keys,
            gram_offsets,
            gram_postings,
            body_block_trigrams: OnceLock::new(),
        },
    )
}

impl TermDict {
    #[inline]
    pub fn num_terms(&self) -> usize {
        self.term_metas.len()
    }

    #[inline]
    pub fn lookup_term(&self, key: &str) -> Option<(u32, TermMeta)> {
        let tid = self.terms.lookup(key.as_bytes())?;
        Some((tid, self.term_metas[tid as usize]))
    }

    pub fn serialize_zstd(&self) -> io::Result<Vec<u8>> {
        let mut raw = Vec::with_capacity(
            32 + self.terms.data.len()
                + self.terms.block_offsets.len() * 2
                + self.term_metas.len() * TermMeta::BYTES,
        );
        raw.extend_from_slice(&TERM_DICT_MAGIC.to_le_bytes());
        write_fc(&mut raw, &self.terms);
        raw.extend_from_slice(&(self.term_metas.len() as u32).to_le_bytes());
        for m in &self.term_metas {
            m.write_to(&mut raw);
        }
        zstd::encode_all(raw.as_slice(), DICT_ZSTD_LEVEL)
    }

    pub fn deserialize_zstd_reader<R: Read>(reader: R) -> io::Result<Self> {
        let mut r = BufReader::with_capacity(64 * 1024, zstd::stream::read::Decoder::new(reader)?);
        let magic = read_u32_stream(&mut r)?;
        if magic != TERM_DICT_MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad dict.zst magic"));
        }
        let terms = read_fc_stream(&mut r)?;
        let tm_len = read_u32_stream(&mut r)? as usize;
        let mut term_metas = Vec::with_capacity(tm_len);
        let mut mbuf = [0u8; TermMeta::BYTES];
        for _ in 0..tm_len {
            r.read_exact(&mut mbuf)?;
            term_metas.push(TermMeta::read_from(&mbuf));
        }
        Ok(Self { terms, term_metas })
    }
}

impl InfixDict {
    pub fn empty() -> Self {
        Self {
            surfaces: FrontCodedStrings::from_raw(0, vec![0], Vec::new()),
            surface_meta: Vec::new(),
            gram_keys: Vec::new(),
            gram_offsets: vec![0],
            gram_postings: Vec::new(),
            body_block_trigrams: OnceLock::new(),
        }
    }

    /// Lazily builds and caches a delta-varint 3-gram inverted index mapping every 3-byte window
    /// to the sorted `FC_BLOCK` IDs containing it (zero disk overhead, built once on first body
    /// infix query via `FrontCodedStrings::for_each_in_blocks`).
    pub fn body_block_trigrams(&self) -> &BodyBlockTrigrams {
        self.body_block_trigrams.get_or_init(|| {
            let mut gram_map: FxHashMap<u32, Vec<u32>> =
                FxHashMap::with_capacity_and_hasher(16_384, FxBuildHasher);
            self.surfaces.for_each_in_blocks(0, self.surfaces.block_count(), 3, 256, |sid, s| {
                let blk = sid / (FC_BLOCK as u32);
                for w in s.as_bytes().windows(3) {
                    let gk = pack_gram_key(w);
                    let list = gram_map.entry(gk).or_default();
                    if list.last().copied() != Some(blk) {
                        list.push(blk);
                    }
                }
            });
            let mut entries: Vec<(u32, Vec<u32>)> = gram_map.into_iter().collect();
            entries.sort_unstable_by_key(|(k, _)| *k);
            let total_posts: usize = entries.iter().map(|(_, v)| v.len()).sum();
            let mut keys = Vec::with_capacity(entries.len());
            let mut offsets = Vec::with_capacity(entries.len() + 1);
            let mut postings = Vec::with_capacity(total_posts * 2);
            for (k, v) in entries {
                keys.push(k);
                offsets.push(postings.len() as u32);
                let mut prev = 0u32;
                for blk in v {
                    write_varint(blk - prev, &mut postings);
                    prev = blk;
                }
            }
            offsets.push(postings.len() as u32);
            BodyBlockTrigrams { keys, offsets, postings }
        })
    }

    #[inline]
    pub fn surface_term_id(&self, sid: u32) -> u32 {
        self.surface_meta[sid as usize] >> 1
    }

    #[inline]
    pub fn surface_in_title_code(&self, sid: u32) -> bool {
        (self.surface_meta[sid as usize] & 1) != 0
    }

    /// Returns the raw delta-varint encoded posting bytes for `gram_key`.
    #[inline]
    pub fn lookup_gram_bytes(&self, gram_key: u32) -> Option<&[u8]> {
        let idx = self.gram_keys.binary_search(&gram_key).ok()?;
        let s = self.gram_offsets[idx] as usize;
        let e = self.gram_offsets[idx + 1] as usize;
        Some(&self.gram_postings[s..e])
    }

    /// Decodes a delta-varint gram posting slice into sorted surface IDs.
    #[inline]
    pub fn decode_gram_slice(bytes: &[u8], out: &mut Vec<u32>) {
        out.clear();
        let mut c = 0usize;
        let mut acc = 0u32;
        while c < bytes.len() {
            acc += read_varint(bytes, &mut c);
            out.push(acc);
        }
    }

    pub fn serialize_zstd(&self) -> io::Result<Vec<u8>> {
        let mut raw = Vec::with_capacity(
            32 + self.surfaces.data.len()
                + self.surfaces.block_offsets.len() * 2
                + self.surface_meta.len() * 4
                + self.gram_keys.len() * 8
                + self.gram_postings.len(),
        );
        raw.extend_from_slice(&INFIX_DICT_MAGIC.to_le_bytes());
        write_fc(&mut raw, &self.surfaces);
        raw.extend_from_slice(&(self.surface_meta.len() as u32).to_le_bytes());
        let mut prev_sm = 0i64;
        for &sm in &self.surface_meta {
            let delta = i64::from(sm) - prev_sm;
            let mut zz = ((delta << 1) ^ (delta >> 63)) as u64;
            while zz >= 0x80 {
                raw.push(((zz as u8) & 0x7f) | 0x80);
                zz >>= 7;
            }
            raw.push(zz as u8);
            prev_sm = i64::from(sm);
        }

        raw.extend_from_slice(&(self.gram_keys.len() as u32).to_le_bytes());
        let mut prev_gk = 0u32;
        for &gk in &self.gram_keys {
            write_varint(gk - prev_gk, &mut raw);
            prev_gk = gk;
        }
        for i in 0..self.gram_keys.len() {
            let s = self.gram_offsets[i];
            let e = self.gram_offsets[i + 1];
            write_varint(e - s, &mut raw);
        }
        raw.extend_from_slice(&(self.gram_postings.len() as u32).to_le_bytes());
        raw.extend_from_slice(&self.gram_postings);
        zstd::encode_all(raw.as_slice(), DICT_ZSTD_LEVEL)
    }

    pub fn deserialize_zstd_reader<R: Read>(reader: R) -> io::Result<Self> {
        let mut r = BufReader::with_capacity(64 * 1024, zstd::stream::read::Decoder::new(reader)?);
        let magic = read_u32_stream(&mut r)?;
        if magic != INFIX_DICT_MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad infix.zst magic"));
        }
        let surfaces = read_fc_stream(&mut r)?;
        let sm_len = read_u32_stream(&mut r)? as usize;
        let mut surface_meta = Vec::with_capacity(sm_len);
        let mut acc_sm = 0i64;
        let mut byte = [0u8; 1];
        for _ in 0..sm_len {
            let mut zz = 0u64;
            let mut shift = 0u32;
            loop {
                r.read_exact(&mut byte)?;
                let b = byte[0];
                if shift >= 64 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "zigzag overflow"));
                }
                zz |= u64::from(b & 0x7f) << shift;
                if b < 0x80 {
                    break;
                }
                shift += 7;
            }
            let delta = ((zz >> 1) as i64) ^ (-((zz & 1) as i64));
            acc_sm += delta;
            surface_meta.push(acc_sm as u32);
        }

        let n_grams = read_u32_stream(&mut r)? as usize;
        let mut gram_keys = Vec::with_capacity(n_grams);
        let mut acc_gk = 0u32;
        for _ in 0..n_grams {
            acc_gk = acc_gk
                .checked_add(read_varint_stream(&mut r)?)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "gram key overflow"))?;
            gram_keys.push(acc_gk);
        }
        let mut gram_offsets = Vec::with_capacity(n_grams + 1);
        let mut acc_off = 0u32;
        gram_offsets.push(0);
        for _ in 0..n_grams {
            acc_off = acc_off
                .checked_add(read_varint_stream(&mut r)?)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "gram off overflow"))?;
            gram_offsets.push(acc_off);
        }
        let gp_len = read_u32_stream(&mut r)? as usize;
        let mut gram_postings = vec![0u8; gp_len];
        r.read_exact(&mut gram_postings)?;

        Ok(Self {
            surfaces,
            surface_meta,
            gram_keys,
            gram_offsets,
            gram_postings,
            body_block_trigrams: OnceLock::new(),
        })
    }
}
