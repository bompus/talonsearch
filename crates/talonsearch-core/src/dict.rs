use crate::codec::{read_varint, write_varint, BLOCK_LEN, TF_SAT_LUT};
use memmap2::Mmap;
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap};
use std::cmp::Ordering;
use std::fs::File;
use std::io::{self, BufReader, Cursor, Read};
use std::sync::OnceLock;

pub const FC_BLOCK: usize = 32;
const DICT_CHUNK_TERMS: usize = 1024;
const FC_BLOCKS_PER_CHUNK: usize = DICT_CHUNK_TERMS / FC_BLOCK;
const DICT_ZSTD_LEVEL: i32 = 3;

/// Compact on-disk & in-memory term metadata (16 bytes packed — 50% lower `TermDict` RAM).
///
/// Bit layout of `len_and_qtf`:
/// - Bit 31 (`PULSED_BIT`): `1` for singleton pulsed terms (`df == 1`, `pos_len == 1`); low bits
///   store `packed_tf`, `postings_offset` stores `doc_id`, `positions_offset` stores `first_pos`.
/// - Bit 31 == `0`: non-pulsed term; bits `25..31` store `max_q6` (`0..=63`) and bits `0..25`
///   store `postings_len` (up to 32 MiB per term inside a wave-bounded segment).
#[derive(Debug, Clone, Copy)]
pub struct TermMeta {
    pub df: u32,
    pub postings_offset: u32,
    pub positions_offset: u32,
    pub len_and_qtf: u32,
}

impl TermMeta {
    pub const BYTES: usize = 16;
    const PULSED_BIT: u32 = 1 << 31;
    const MAX_Q6_SHIFT: u32 = 25;
    pub const MAX_POSTINGS_LEN: u32 = (1 << 25) - 1;

    #[inline]
    pub fn new(
        df: u32,
        postings_offset: u32,
        positions_offset: u32,
        postings_len: u32,
        max_q6: u8,
    ) -> Self {
        debug_assert!(postings_len <= Self::MAX_POSTINGS_LEN);
        let q6 = u32::from(max_q6.min(63));
        Self {
            df,
            postings_offset,
            positions_offset,
            len_and_qtf: (q6 << Self::MAX_Q6_SHIFT) | (postings_len & Self::MAX_POSTINGS_LEN),
        }
    }

    #[inline]
    pub fn is_pulsed(&self) -> bool {
        (self.len_and_qtf & Self::PULSED_BIT) != 0
    }

    #[inline]
    pub fn new_pulsed(doc_id: u32, packed_tf: u32, first_pos: u32) -> Self {
        Self {
            df: 1,
            postings_offset: doc_id,
            positions_offset: first_pos,
            len_and_qtf: Self::PULSED_BIT | (packed_tf & !Self::PULSED_BIT),
        }
    }

    #[inline]
    pub fn postings_len(&self) -> u32 {
        debug_assert!(!self.is_pulsed());
        self.len_and_qtf & Self::MAX_POSTINGS_LEN
    }

    #[inline]
    pub fn block_count(&self) -> u32 {
        if self.is_pulsed() {
            0
        } else {
            self.df.div_ceil(BLOCK_LEN as u32)
        }
    }

    #[inline]
    pub fn max_q6(&self) -> u8 {
        if self.is_pulsed() {
            ((self.pulsed_tf() >> 2) as u8).min(63)
        } else {
            ((self.len_and_qtf >> Self::MAX_Q6_SHIFT) & 63) as u8
        }
    }

    #[inline]
    pub fn max_score(&self, term_idf: f32) -> f32 {
        term_idf * TF_SAT_LUT[self.max_q6() as usize]
    }

    #[inline]
    pub fn pulsed_doc(&self) -> u32 {
        self.postings_offset
    }

    #[inline]
    pub fn pulsed_tf(&self) -> u32 {
        self.len_and_qtf & !Self::PULSED_BIT
    }

    #[inline]
    pub fn pulsed_pos(&self) -> u32 {
        self.positions_offset
    }

    #[inline]
    pub fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.df.to_le_bytes());
        out.extend_from_slice(&self.postings_offset.to_le_bytes());
        out.extend_from_slice(&self.positions_offset.to_le_bytes());
        out.extend_from_slice(&self.len_and_qtf.to_le_bytes());
    }

    #[inline]
    pub fn read_from(b: &[u8]) -> Self {
        Self {
            df: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            postings_offset: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            positions_offset: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            len_and_qtf: u32::from_le_bytes(b[12..16].try_into().unwrap()),
        }
    }
}

#[inline]
fn pack_prefix_u64(b: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    let n = b.len().min(8);
    buf[..n].copy_from_slice(&b[..n]);
    u64::from_be_bytes(buf)
}

/// Prefix-compressed (front-coded) sorted string table in 32-key restart blocks.
#[derive(Debug)]
pub struct FrontCodedStrings {
    pub count: u32,
    pub block_offsets: Vec<u32>,
    pub data: Vec<u8>,
    pub first_key_u64: Vec<u64>,
    pub last_key_u64: Vec<u64>,
    pub block_min_len: Vec<u8>,
    pub block_max_len: Vec<u8>,
    pub first_byte_blocks: [(u32, u32); 256],
    pub first_byte_min_u64: [u64; 256],
    pub first_byte_max_u64: [u64; 256],
}

impl FrontCodedStrings {
    fn from_raw(count: u32, block_offsets: Vec<u32>, data: Vec<u8>) -> Self {
        let mut fc = Self {
            count,
            block_offsets,
            data,
            first_key_u64: Vec::new(),
            last_key_u64: Vec::new(),
            block_min_len: Vec::new(),
            block_max_len: Vec::new(),
            first_byte_blocks: [(0, 0); 256],
            first_byte_min_u64: [u64::MAX; 256],
            first_byte_max_u64: [0; 256],
        };
        fc.rebuild_block_index();
        fc
    }

    /// Computes per-block `first_key_u64`, `last_key_u64`, `(min_len, max_len)`, and exact
    /// 256-entry `first_byte_blocks` + `[min_u64, max_u64]` bounds in one linear pass.
    fn rebuild_block_index(&mut self) {
        let nb = self.num_blocks();
        self.first_key_u64 = Vec::with_capacity(nb);
        self.last_key_u64 = Vec::with_capacity(nb);
        self.block_min_len = Vec::with_capacity(nb);
        self.block_max_len = Vec::with_capacity(nb);
        self.first_byte_blocks = [(0, 0); 256];
        self.first_byte_min_u64 = [u64::MAX; 256];
        self.first_byte_max_u64 = [0; 256];
        if nb == 0 {
            return;
        }

        let mut first_ge = [nb as u32; 256];
        let mut seen_fb = [false; 256];
        let mut next_byte = 0usize;
        for blk in 0..nb {
            let base_id = blk * FC_BLOCK;
            let blk_cnt = (self.count as usize - base_id).min(FC_BLOCK);
            let mut c = self.block_offsets[blk] as usize;
            let len0 = read_varint(&self.data, &mut c) as usize;
            let k0 = &self.data[c..c + len0];
            let p0 = pack_prefix_u64(k0);
            self.first_key_u64.push(p0);
            let mut cur_prefix = [0u8; 8];
            let n0 = len0.min(8);
            cur_prefix[..n0].copy_from_slice(&k0[..n0]);
            let fb = if len0 > 0 {
                let b0 = k0[0] as usize;
                seen_fb[b0] = true;
                self.first_byte_min_u64[b0] = self.first_byte_min_u64[b0].min(p0);
                self.first_byte_max_u64[b0] = self.first_byte_max_u64[b0].max(p0);
                b0
            } else {
                0
            };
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
                let suffix = &self.data[c..c + slen];
                if shared < 8 {
                    let end = (shared + slen).min(8);
                    cur_prefix[shared..end].copy_from_slice(&suffix[..end - shared]);
                    cur_prefix[end..8].fill(0);
                }
                let pk = u64::from_be_bytes(cur_prefix);
                let cur_len = shared + slen;
                if cur_len > 0 {
                    let b0 = cur_prefix[0] as usize;
                    seen_fb[b0] = true;
                    self.first_byte_min_u64[b0] = self.first_byte_min_u64[b0].min(pk);
                    self.first_byte_max_u64[b0] = self.first_byte_max_u64[b0].max(pk);
                }
                let full_len = cur_len.min(255) as u8;
                min_l = min_l.min(full_len);
                max_l = max_l.max(full_len);
                c += slen;
            }
            self.last_key_u64.push(u64::from_be_bytes(cur_prefix));
            self.block_min_len.push(min_l);
            self.block_max_len.push(max_l);
        }
        for b in 0..=255usize {
            if !seen_fb[b] {
                self.first_byte_blocks[b] = (0, 0);
                continue;
            }
            let start_blk = first_ge[b].saturating_sub(1);
            let end_blk = if b == 255 { nb as u32 } else { first_ge[b + 1] };
            self.first_byte_blocks[b] = (start_blk, end_blk);
        }
    }

    /// Fast builder for serialization-only paths (skips `rebuild_block_index()` since the table
    /// is written immediately to `dict.zst` / `infix.zst` and never queried during segment build).
    pub fn build_from_sorted_for_serialize<I, S>(iter: I, count_hint: usize) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let (count, block_offsets, data) = Self::encode_sorted(iter, count_hint);
        Self {
            count,
            block_offsets,
            data,
            first_key_u64: Vec::new(),
            last_key_u64: Vec::new(),
            block_min_len: Vec::new(),
            block_max_len: Vec::new(),
            first_byte_blocks: [(0, 0); 256],
            first_byte_min_u64: [u64::MAX; 256],
            first_byte_max_u64: [0; 256],
        }
    }

    fn encode_sorted<I, S>(iter: I, count_hint: usize) -> (u32, Vec<u32>, Vec<u8>)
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
        (count, block_offsets, data)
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

    /// Returns up to the first 8 bytes of the longest prefix guaranteed to be shared by every key
    /// in `blk` without touching `self.data` (pure register/L2 `first_key_u64` XOR + `leading_zeros`).
    #[inline]
    pub fn block_common_prefix_fast(&self, blk: usize) -> ([u8; 8], usize) {
        if blk + 1 >= self.first_key_u64.len() {
            return ([0u8; 8], 0);
        }
        let a = self.first_key_u64[blk];
        let b = self.first_key_u64[blk + 1];
        let mut cp_len = ((a ^ b).leading_zeros() / 8) as usize;
        let bytes = a.to_be_bytes();
        while cp_len > 0 && bytes[cp_len - 1] == 0 {
            cp_len -= 1;
        }
        (bytes, cp_len)
    }

    /// True if block `blk` contains at least one key whose length lies in `[min_l, max_l]`.
    #[inline]
    pub fn block_len_overlaps(&self, blk: usize, min_l: usize, max_l: usize) -> bool {
        let min_u = min_l.min(255) as u8;
        let max_u = max_l.min(255) as u8;
        max_u >= self.block_min_len[blk] && min_u <= self.block_max_len[blk]
    }

    #[inline]
    pub fn lookup(&self, key: &[u8]) -> Option<u32> {
        let nb = self.num_blocks();
        if nb == 0 {
            return None;
        }
        let key_u64 = pack_prefix_u64(key);
        let (mut lo, mut hi) = if let Some(&fb) = key.first() {
            let b = fb as usize;
            let (s, e) = self.first_byte_blocks[b];
            if s >= e
                || key_u64 < self.first_byte_min_u64[b]
                || key_u64 > self.first_byte_max_u64[b]
            {
                return None;
            }
            (s as usize, e as usize)
        } else {
            (0usize, nb)
        };
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            let ord = match self.first_key_u64[mid].cmp(&key_u64) {
                Ordering::Equal => self.first_key(mid).cmp(key),
                other => other,
            };
            match ord {
                Ordering::Less => lo = mid + 1,
                Ordering::Equal => return Some((mid * FC_BLOCK) as u32),
                Ordering::Greater => hi = mid,
            }
        }
        if lo == 0 {
            return None;
        }
        let blk = lo - 1;
        if key_u64 > self.last_key_u64[blk] {
            return None;
        }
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

    /// Collects up to `max_ids` sorted string IDs whose key starts with `prefix` in O(log B + M).
    pub fn collect_prefix_ids(&self, prefix: &[u8], max_ids: usize, out: &mut Vec<u32>) {
        out.clear();
        let nb = self.num_blocks();
        if nb == 0 || prefix.is_empty() || max_ids == 0 {
            return;
        }
        let pfx_u64 = pack_prefix_u64(prefix);
        let b = prefix[0] as usize;
        let (s, e) = self.first_byte_blocks[b];
        if s >= e {
            return;
        }
        let mut lo = s as usize;
        let mut hi = e as usize;
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            let ord = match self.first_key_u64[mid].cmp(&pfx_u64) {
                Ordering::Equal => self.first_key(mid).cmp(prefix),
                other => other,
            };
            if ord == Ordering::Less {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let start_blk = lo.saturating_sub(1).max(s as usize);
        let mut stack_buf = [0u8; 256];
        let mut heap_buf: Vec<u8> = Vec::new();
        for blk in start_blk..e as usize {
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
            let mut cur_len = len0;
            for slot in 0..blk_cnt {
                if slot > 0 {
                    let shared = read_varint(&self.data, &mut c) as usize;
                    let slen = read_varint(&self.data, &mut c) as usize;
                    let full_len = shared + slen;
                    if !use_heap && full_len <= stack_buf.len() {
                        stack_buf[shared..full_len].copy_from_slice(&self.data[c..c + slen]);
                    } else {
                        if !use_heap {
                            heap_buf.clear();
                            heap_buf.extend_from_slice(&stack_buf[..cur_len]);
                            use_heap = true;
                        }
                        heap_buf.truncate(shared);
                        heap_buf.extend_from_slice(&self.data[c..c + slen]);
                    }
                    cur_len = full_len;
                    c += slen;
                }
                let bytes = if use_heap { heap_buf.as_slice() } else { &stack_buf[..cur_len] };
                if bytes.starts_with(prefix) {
                    out.push((base_id + slot) as u32);
                    if out.len() >= max_ids {
                        return;
                    }
                } else if bytes > prefix {
                    return;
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
    pub fn reset(&mut self) {
        self.cached_blk = usize::MAX;
    }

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

/// Chunk-aware stem cache for `TermDict::get_term_cached`.
#[derive(Debug)]
pub struct TermStringCache {
    chunk_idx: usize,
    fc_cache: FrontCodedBlockCache,
}

impl Default for TermStringCache {
    fn default() -> Self {
        Self { chunk_idx: usize::MAX, fc_cache: FrontCodedBlockCache::default() }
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
pub struct BodyBlockGrams {
    keys: Vec<u32>,
    offsets: Vec<u32>,
    postings: Vec<u8>,
}

impl BodyBlockGrams {
    #[inline]
    pub fn lookup_block_bytes(&self, gram_key: u32) -> Option<&[u8]> {
        let idx = self.keys.binary_search(&gram_key).ok()?;
        let s = self.offsets[idx] as usize;
        let e = self.offsets[idx + 1] as usize;
        Some(&self.postings[s..e])
    }
}

const TERM_DICT_MAGIC: u32 = 0x544C_4E35;
const TERM_DICT_MAGIC_V6: u32 = 0x544C_4E36;
const TERM_DICT_MAGIC_V7: u32 = 0x544C_4E37;
const TERM_DICT_V7_HDR: usize = 32;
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

#[derive(Debug)]
struct DictChunk {
    terms: FrontCodedStrings,
    term_metas: Vec<TermMeta>,
    term_max_field_tfs: Vec<[u8; 3]>,
}

impl DictChunk {
    fn empty() -> Self {
        Self {
            terms: FrontCodedStrings::from_raw(0, vec![0], Vec::new()),
            term_metas: Vec::new(),
            term_max_field_tfs: Vec::new(),
        }
    }

    fn decode_zstd(comp: &[u8]) -> io::Result<Self> {
        let raw = zstd::decode_all(comp)?;
        let mut r = Cursor::new(raw.as_slice());
        let terms = read_fc_stream(&mut r)?;
        let cnt = terms.len();
        let mut term_metas = Vec::with_capacity(cnt);
        let mut mbuf = [0u8; TermMeta::BYTES];
        for _ in 0..cnt {
            r.read_exact(&mut mbuf)?;
            term_metas.push(TermMeta::read_from(&mbuf));
        }
        let mut p0 = vec![0u8; cnt];
        let mut p1 = vec![0u8; cnt];
        let mut p2 = vec![0u8; cnt];
        r.read_exact(&mut p0)?;
        r.read_exact(&mut p1)?;
        r.read_exact(&mut p2)?;
        let term_max_field_tfs = (0..cnt).map(|i| [p0[i], p1[i], p2[i]]).collect();
        Ok(Self { terms, term_metas, term_max_field_tfs })
    }
}

#[derive(Debug)]
struct LazyTermDict {
    mmap: Mmap,
    num_terms: u32,
    num_chunks: u32,
    chunk_terms: u32,
    chunk_offsets_start: usize,
    first_key_offsets_start: usize,
    first_keys_start: usize,
    chunks_data_start: usize,
    title_section_offset: usize,
    title_section_len: usize,
    chunks: Vec<OnceLock<Box<DictChunk>>>,
    title_metas: OnceLock<Vec<(u32, TermMeta)>>,
}

impl LazyTermDict {
    fn from_mmap(mmap: Mmap) -> io::Result<Self> {
        if mmap.len() < TERM_DICT_V7_HDR {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated dict.zst v7 header"));
        }
        let num_terms = u32::from_le_bytes(mmap[4..8].try_into().unwrap());
        let num_chunks = u32::from_le_bytes(mmap[8..12].try_into().unwrap());
        let chunk_terms = u32::from_le_bytes(mmap[12..16].try_into().unwrap());
        let title_section_offset = u64::from_le_bytes(mmap[16..24].try_into().unwrap()) as usize;
        let title_section_len = u32::from_le_bytes(mmap[24..28].try_into().unwrap()) as usize;
        if chunk_terms == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "dict.zst v7 zero chunk_terms"));
        }
        let n_off = (num_chunks as usize)
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "dict.zst chunk overflow"))?;
        let chunk_offsets_start = TERM_DICT_V7_HDR;
        let first_key_offsets_start = chunk_offsets_start
            .checked_add(n_off.checked_mul(4).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "dict.zst offset table overflow")
            })?)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "dict.zst header overflow")
            })?;
        let first_keys_start = first_key_offsets_start.checked_add(n_off * 4).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "dict.zst key table overflow")
        })?;
        if first_keys_start > mmap.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated dict.zst v7 directory",
            ));
        }
        let last_fk_pos = first_key_offsets_start + (num_chunks as usize) * 4;
        let first_keys_bytes_len =
            u32::from_le_bytes(mmap[last_fk_pos..last_fk_pos + 4].try_into().unwrap()) as usize;
        let chunks_data_start =
            first_keys_start.checked_add(first_keys_bytes_len).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "dict.zst chunk data offset overflow")
            })?;
        let last_ch_pos = chunk_offsets_start + (num_chunks as usize) * 4;
        let chunks_bytes_len =
            u32::from_le_bytes(mmap[last_ch_pos..last_ch_pos + 4].try_into().unwrap()) as usize;
        let chunks_end = chunks_data_start.checked_add(chunks_bytes_len).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "dict.zst chunk data end overflow")
        })?;
        let title_end = title_section_offset.checked_add(title_section_len).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "dict.zst title section overflow")
        })?;
        if chunks_end > mmap.len() || title_end > mmap.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated dict.zst v7 payload",
            ));
        }
        let mut chunks = Vec::with_capacity(num_chunks as usize);
        chunks.resize_with(num_chunks as usize, OnceLock::new);
        Ok(Self {
            mmap,
            num_terms,
            num_chunks,
            chunk_terms,
            chunk_offsets_start,
            first_key_offsets_start,
            first_keys_start,
            chunks_data_start,
            title_section_offset,
            title_section_len,
            chunks,
            title_metas: OnceLock::new(),
        })
    }

    #[inline]
    fn chunk_first_key(&self, chunk_idx: usize) -> &[u8] {
        let p = self.first_key_offsets_start + chunk_idx * 4;
        let s = u32::from_le_bytes(self.mmap[p..p + 4].try_into().unwrap()) as usize;
        let e = u32::from_le_bytes(self.mmap[p + 4..p + 8].try_into().unwrap()) as usize;
        &self.mmap[self.first_keys_start + s..self.first_keys_start + e]
    }

    #[inline]
    fn get_chunk(&self, chunk_idx: usize) -> &DictChunk {
        self.chunks[chunk_idx]
            .get_or_init(|| {
                let p = self.chunk_offsets_start + chunk_idx * 4;
                let s = u32::from_le_bytes(self.mmap[p..p + 4].try_into().unwrap()) as usize;
                let e = u32::from_le_bytes(self.mmap[p + 4..p + 8].try_into().unwrap()) as usize;
                let comp = &self.mmap[self.chunks_data_start + s..self.chunks_data_start + e];
                Box::new(DictChunk::decode_zstd(comp).unwrap_or_else(|err| {
                    eprintln!("talonsearch: failed to decode dict.zst chunk {chunk_idx}: {err}");
                    DictChunk::empty()
                }))
            })
            .as_ref()
    }

    #[inline]
    fn title_metas(&self) -> &[(u32, TermMeta)] {
        self.title_metas.get_or_init(|| {
            if self.title_section_len == 0 {
                return Vec::new();
            }
            let comp = &self.mmap
                [self.title_section_offset..self.title_section_offset + self.title_section_len];
            decode_title_metas_zstd(comp).unwrap_or_else(|err| {
                eprintln!("talonsearch: failed to decode dict.zst title_metas: {err}");
                Vec::new()
            })
        })
    }
}

#[derive(Debug)]
struct EagerTermDict {
    terms: FrontCodedStrings,
    term_metas: Vec<TermMeta>,
    term_max_field_tfs: Vec<[u8; 3]>,
    title_metas: Vec<(u32, TermMeta)>,
}

#[derive(Debug)]
enum TermDictInner {
    Eager(Box<EagerTermDict>),
    Lazy(Box<LazyTermDict>),
}

/// Core stem dictionary (`dict.zst`): mmap-backed lazy chunked v7 on disk (`O(1)` open, ~30 µs
/// per cold chunk) with transparent fallback for legacy single-stream v5/v6 segments.
#[derive(Debug)]
pub struct TermDict {
    inner: TermDictInner,
}

fn decode_title_metas_zstd(comp: &[u8]) -> io::Result<Vec<(u32, TermMeta)>> {
    let raw = zstd::decode_all(comp)?;
    let mut r = Cursor::new(raw.as_slice());
    let title_len = read_u32_stream(&mut r)? as usize;
    let mut title_metas = Vec::with_capacity(title_len);
    let mut acc_tid = 0u32;
    let mut mbuf = [0u8; TermMeta::BYTES];
    for _ in 0..title_len {
        acc_tid = acc_tid
            .checked_add(read_varint_stream(&mut r)?)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "title tid overflow"))?;
        r.read_exact(&mut mbuf)?;
        title_metas.push((acc_tid, TermMeta::read_from(&mbuf)));
    }
    Ok(title_metas)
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
    body_block_trigrams: OnceLock<BodyBlockGrams>,
    body_block_bigrams: OnceLock<BodyBlockGrams>,
}

/// Builds the split `TermDict` (stems + posting/position offsets) and `InfixDict` (surfaces + grams)
/// in parallel without allocating a global `stem -> tid` HashMap, `gram_map`, or query-time block indexes.
pub fn build_dicts(
    sorted_terms: &[(String, TermMeta, [u8; 3])],
    sorted_title_terms: &[(String, TermMeta)],
    sorted_surfaces: &[(String, Option<String>, bool)],
    min_infix_len: Option<u8>,
) -> (TermDict, InfixDict) {
    let build_term = || {
        let num_terms = sorted_terms.len();
        let mut term_metas = Vec::with_capacity(num_terms);
        let mut term_max_field_tfs = Vec::with_capacity(num_terms);
        for (_, m, mft) in sorted_terms {
            term_metas.push(*m);
            term_max_field_tfs.push(*mft);
        }
        let mut title_metas = Vec::with_capacity(sorted_title_terms.len());
        let mut cur = 0usize;
        for (tname, tmeta) in sorted_title_terms {
            while cur < num_terms && sorted_terms[cur].0.as_str() < tname.as_str() {
                cur += 1;
            }
            if cur < num_terms && sorted_terms[cur].0.as_str() == tname.as_str() {
                title_metas.push((cur as u32, *tmeta));
                cur += 1;
            }
        }
        let terms = FrontCodedStrings::build_from_sorted_for_serialize(
            sorted_terms.iter().map(|(s, _, _)| s.as_str()),
            num_terms,
        );
        TermDict {
            inner: TermDictInner::Eager(Box::new(EagerTermDict {
                terms,
                term_metas,
                term_max_field_tfs,
                title_metas,
            })),
        }
    };

    let build_infix = || {
        let num_surfaces = sorted_surfaces.len();
        let mut kept_surfaces: Vec<&str> = Vec::with_capacity(num_surfaces);
        let mut surface_meta: Vec<u32> = Vec::with_capacity(num_surfaces);
        let mut term_cur = 0usize;
        let n_terms = sorted_terms.len();

        for (surf, stem_opt, in_tc) in sorted_surfaces {
            // Fast O(1) merge-advance when `stem_opt` is `None` (`surf == stem`, ~99% of tokens),
            // falling back to binary search only for stemmed surfaces (`Some(stem)`).
            let tid = match stem_opt {
                None => {
                    while term_cur < n_terms && sorted_terms[term_cur].0.as_str() < surf.as_str() {
                        term_cur += 1;
                    }
                    if term_cur < n_terms && sorted_terms[term_cur].0.as_str() == surf.as_str() {
                        let id = term_cur as u32;
                        term_cur += 1;
                        id
                    } else {
                        continue;
                    }
                }
                Some(stem) => {
                    if let Ok(idx) =
                        sorted_terms.binary_search_by(|(t, _, _)| t.as_str().cmp(stem.as_str()))
                    {
                        idx as u32
                    } else {
                        continue;
                    }
                }
            };
            kept_surfaces.push(surf.as_str());
            surface_meta.push((tid << 1) | u32::from(*in_tc));
        }

        let build_grams = min_infix_len.is_some();
        let min_w = min_infix_len.unwrap_or(2).clamp(2, 3) as usize;

        let build_fc = || {
            FrontCodedStrings::build_from_sorted_for_serialize(
                kept_surfaces.iter().copied(),
                kept_surfaces.len(),
            )
        };
        let build_gram_index = || {
            const CHUNK: usize = 4096;
            if !build_grams || kept_surfaces.is_empty() {
                return (Vec::new(), vec![0u32], Vec::new());
            }
            // Extract packed `(gram_key << 32) | sid` pairs in parallel, sort once with
            // `par_sort_unstable`, and delta-varint encode directly (zero HashMap / HashSet).
            let chunks: Vec<Vec<u64>> = kept_surfaces
                .par_chunks(CHUNK)
                .enumerate()
                .map(|(ci, slice)| {
                    let base_sid = ci * CHUNK;
                    let mut out = Vec::with_capacity(slice.len() * 6);
                    for (j, &surf) in slice.iter().enumerate() {
                        let sid = base_sid + j;
                        if (surface_meta[sid] & 1) == 0 || surf.len() < min_w || !surf.is_ascii() {
                            continue;
                        }
                        let b = surf.as_bytes();
                        let sid64 = sid as u64;
                        for w in min_w..=3usize {
                            if b.len() >= w {
                                for st in 0..=b.len() - w {
                                    let gk = pack_gram_key(&b[st..st + w]);
                                    out.push((u64::from(gk) << 32) | sid64);
                                }
                            }
                        }
                    }
                    out
                })
                .collect();
            let total_pairs: usize = chunks.iter().map(Vec::len).sum();
            let mut pairs = Vec::with_capacity(total_pairs);
            for ch in chunks {
                pairs.extend_from_slice(&ch);
            }
            pairs.par_sort_unstable();

            let mut gram_keys = Vec::with_capacity(16_384);
            let mut gram_offsets = Vec::with_capacity(16_385);
            let mut gram_postings = Vec::with_capacity(total_pairs * 2);
            let mut idx = 0usize;
            let n = pairs.len();
            while idx < n {
                let gk = (pairs[idx] >> 32) as u32;
                gram_keys.push(gk);
                gram_offsets.push(gram_postings.len() as u32);
                let mut prev_sid = 0u32;
                let mut has_prev = false;
                while idx < n && ((pairs[idx] >> 32) as u32) == gk {
                    let sid = pairs[idx] as u32;
                    idx += 1;
                    if has_prev && sid == prev_sid {
                        continue;
                    }
                    write_varint(sid - prev_sid, &mut gram_postings);
                    prev_sid = sid;
                    has_prev = true;
                }
            }
            gram_offsets.push(gram_postings.len() as u32);
            (gram_keys, gram_offsets, gram_postings)
        };

        let (surfaces, (gram_keys, gram_offsets, gram_postings)) =
            rayon::join(build_fc, build_gram_index);

        InfixDict {
            surfaces,
            surface_meta,
            gram_keys,
            gram_offsets,
            gram_postings,
            body_block_trigrams: OnceLock::new(),
            body_block_bigrams: OnceLock::new(),
        }
    };

    rayon::join(build_term, build_infix)
}

impl TermDict {
    #[inline]
    pub fn num_terms(&self) -> usize {
        match &self.inner {
            TermDictInner::Eager(e) => e.term_metas.len(),
            TermDictInner::Lazy(l) => l.num_terms as usize,
        }
    }

    #[inline]
    pub fn lookup_term(&self, key: &str) -> Option<(u32, TermMeta)> {
        match &self.inner {
            TermDictInner::Eager(e) => {
                let tid = e.terms.lookup(key.as_bytes())?;
                Some((tid, e.term_metas[tid as usize]))
            }
            TermDictInner::Lazy(l) => {
                if l.num_chunks == 0 {
                    return None;
                }
                let kb = key.as_bytes();
                let mut lo = 0usize;
                let mut hi = l.num_chunks as usize;
                while lo < hi {
                    let mid = lo + ((hi - lo) >> 1);
                    if l.chunk_first_key(mid) <= kb {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                if lo == 0 {
                    return None;
                }
                let ci = lo - 1;
                let chunk = l.get_chunk(ci);
                let local_tid = chunk.terms.lookup(kb)?;
                let global_tid = (ci as u32) * l.chunk_terms + local_tid;
                Some((global_tid, chunk.term_metas[local_tid as usize]))
            }
        }
    }

    #[inline]
    pub fn term_meta(&self, tid: u32) -> TermMeta {
        match &self.inner {
            TermDictInner::Eager(e) => e.term_metas[tid as usize],
            TermDictInner::Lazy(l) => {
                let ci = (tid / l.chunk_terms) as usize;
                let li = (tid % l.chunk_terms) as usize;
                l.get_chunk(ci).term_metas[li]
            }
        }
    }

    #[inline]
    pub fn get_term_cached<'a>(&'a self, tid: u32, cache: &'a mut TermStringCache) -> &'a str {
        match &self.inner {
            TermDictInner::Eager(e) => cache.fc_cache.get(&e.terms, tid),
            TermDictInner::Lazy(l) => {
                let ci = (tid / l.chunk_terms) as usize;
                let li = tid % l.chunk_terms;
                if cache.chunk_idx != ci {
                    cache.fc_cache.reset();
                    cache.chunk_idx = ci;
                }
                cache.fc_cache.get(&l.get_chunk(ci).terms, li)
            }
        }
    }

    #[inline]
    pub fn lookup_title_meta(&self, tid: u32) -> Option<TermMeta> {
        let slice = match &self.inner {
            TermDictInner::Eager(e) => e.title_metas.as_slice(),
            TermDictInner::Lazy(l) => l.title_metas(),
        };
        slice.binary_search_by_key(&tid, |&(id, _)| id).ok().map(|i| slice[i].1)
    }

    #[inline]
    pub fn max_field_tfs(&self, tid: u32) -> Option<[u8; 3]> {
        match &self.inner {
            TermDictInner::Eager(e) => e.term_max_field_tfs.get(tid as usize).copied(),
            TermDictInner::Lazy(l) => {
                let ci = (tid / l.chunk_terms) as usize;
                let li = (tid % l.chunk_terms) as usize;
                l.get_chunk(ci).term_max_field_tfs.get(li).copied()
            }
        }
    }

    /// Serializes `TermDict` into block-indexed lazy-open v7 format (`TERM_DICT_MAGIC_V7`):
    /// an uncompressed chunk-first-key directory followed by independent Zstd-compressed chunks
    /// of 1,024 terms and a separate Zstd frame for `title_metas`.
    pub fn serialize_zstd(&self) -> io::Result<Vec<u8>> {
        let TermDictInner::Eager(eager) = &self.inner else {
            return Err(io::Error::other("cannot re-serialize lazy TermDict"));
        };
        let EagerTermDict { terms, term_metas, term_max_field_tfs, title_metas } = eager.as_ref();
        let num_terms = term_metas.len();
        let num_chunks = num_terms.div_ceil(DICT_CHUNK_TERMS);
        let total_fc_blocks = terms.block_offsets.len().saturating_sub(1);

        let mut first_key_offsets: Vec<u32> = Vec::with_capacity(num_chunks + 1);
        let mut first_keys: Vec<u8> = Vec::with_capacity(num_chunks * 12);
        for c in 0..num_chunks {
            first_key_offsets.push(first_keys.len() as u32);
            let mut pos = terms.block_offsets[c * FC_BLOCKS_PER_CHUNK] as usize;
            let len0 = read_varint(&terms.data, &mut pos) as usize;
            first_keys.extend_from_slice(&terms.data[pos..pos + len0]);
        }
        first_key_offsets.push(first_keys.len() as u32);

        let encode_chunk = |c: usize| -> io::Result<Vec<u8>> {
            let start_tid = c * DICT_CHUNK_TERMS;
            let end_tid = (start_tid + DICT_CHUNK_TERMS).min(num_terms);
            let cnt = end_tid - start_tid;
            let start_blk = c * FC_BLOCKS_PER_CHUNK;
            let end_blk = (start_blk + FC_BLOCKS_PER_CHUNK).min(total_fc_blocks);
            let base_off = terms.block_offsets[start_blk];
            let end_off = terms.block_offsets[end_blk];
            let data_slice = &terms.data[base_off as usize..end_off as usize];

            let mut raw = Vec::with_capacity(
                32 + (end_blk - start_blk + 1) * 2 + data_slice.len() + cnt * (TermMeta::BYTES + 3),
            );
            raw.extend_from_slice(&(cnt as u32).to_le_bytes());
            raw.extend_from_slice(&((end_blk - start_blk + 1) as u32).to_le_bytes());
            let mut prev = 0u32;
            for &off in &terms.block_offsets[start_blk..=end_blk] {
                let rel = off - base_off;
                write_varint(rel - prev, &mut raw);
                prev = rel;
            }
            raw.extend_from_slice(&(data_slice.len() as u32).to_le_bytes());
            raw.extend_from_slice(data_slice);
            for m in &term_metas[start_tid..end_tid] {
                m.write_to(&mut raw);
            }
            for plane in 0..3 {
                if term_max_field_tfs.len() == num_terms {
                    for mft in &term_max_field_tfs[start_tid..end_tid] {
                        raw.push(mft[plane]);
                    }
                } else {
                    raw.resize(raw.len() + cnt, 255);
                }
            }
            zstd::encode_all(raw.as_slice(), DICT_ZSTD_LEVEL)
        };

        let comp_chunks: Vec<Vec<u8>> = if num_chunks >= 4 {
            (0..num_chunks).into_par_iter().map(encode_chunk).collect::<io::Result<Vec<_>>>()?
        } else {
            (0..num_chunks).map(encode_chunk).collect::<io::Result<Vec<_>>>()?
        };

        let mut title_raw = Vec::with_capacity(4 + title_metas.len() * (TermMeta::BYTES + 2));
        title_raw.extend_from_slice(&(title_metas.len() as u32).to_le_bytes());
        let mut prev_tid = 0u32;
        for &(tid, m) in title_metas {
            write_varint(tid - prev_tid, &mut title_raw);
            prev_tid = tid;
            m.write_to(&mut title_raw);
        }
        let title_comp = zstd::encode_all(title_raw.as_slice(), DICT_ZSTD_LEVEL)?;

        let total_chunks_bytes: usize = comp_chunks.iter().map(Vec::len).sum();
        let dir_bytes = (num_chunks + 1) * 8 + first_keys.len();
        let mut out = Vec::with_capacity(
            TERM_DICT_V7_HDR + dir_bytes + total_chunks_bytes + title_comp.len(),
        );
        let title_section_offset = (TERM_DICT_V7_HDR + dir_bytes + total_chunks_bytes) as u64;
        out.extend_from_slice(&TERM_DICT_MAGIC_V7.to_le_bytes());
        out.extend_from_slice(&(num_terms as u32).to_le_bytes());
        out.extend_from_slice(&(num_chunks as u32).to_le_bytes());
        out.extend_from_slice(&(DICT_CHUNK_TERMS as u32).to_le_bytes());
        out.extend_from_slice(&title_section_offset.to_le_bytes());
        out.extend_from_slice(&(title_comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        let mut ch_acc = 0u32;
        for ch in &comp_chunks {
            out.extend_from_slice(&ch_acc.to_le_bytes());
            ch_acc = ch_acc
                .checked_add(ch.len() as u32)
                .ok_or_else(|| io::Error::other("dict.zst v7 exceeds 4 GiB"))?;
        }
        out.extend_from_slice(&ch_acc.to_le_bytes());
        for &fko in &first_key_offsets {
            out.extend_from_slice(&fko.to_le_bytes());
        }
        out.extend_from_slice(&first_keys);
        for ch in comp_chunks {
            out.extend_from_slice(&ch);
        }
        out.extend_from_slice(&title_comp);
        Ok(out)
    }

    /// Opens `dict.zst` via `mmap`: O(1) lazy block-indexed open for v7 (`TERM_DICT_MAGIC_V7`),
    /// with transparent fallback to eager streaming decode for legacy v5/v6 segments.
    pub fn open_file(file: &File) -> io::Result<Self> {
        #[expect(unsafe_code, reason = "read-only mmap of immutable dict.zst segment file")]
        let mmap = unsafe { Mmap::map(file)? };
        if mmap.len() >= TERM_DICT_V7_HDR
            && u32::from_le_bytes(mmap[0..4].try_into().unwrap()) == TERM_DICT_MAGIC_V7
        {
            return Ok(Self {
                inner: TermDictInner::Lazy(Box::new(LazyTermDict::from_mmap(mmap)?)),
            });
        }
        Self::deserialize_zstd_reader(Cursor::new(&mmap[..]))
    }

    pub fn deserialize_zstd_reader<R: Read>(reader: R) -> io::Result<Self> {
        let mut r = BufReader::with_capacity(64 * 1024, zstd::stream::read::Decoder::new(reader)?);
        let magic = read_u32_stream(&mut r)?;
        if magic != TERM_DICT_MAGIC && magic != TERM_DICT_MAGIC_V6 {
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
        let title_len = read_u32_stream(&mut r)? as usize;
        let mut title_metas = Vec::with_capacity(title_len);
        let mut acc_tid = 0u32;
        for _ in 0..title_len {
            acc_tid = acc_tid
                .checked_add(read_varint_stream(&mut r)?)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "title tid overflow"))?;
            r.read_exact(&mut mbuf)?;
            title_metas.push((acc_tid, TermMeta::read_from(&mbuf)));
        }
        let term_max_field_tfs = if magic == TERM_DICT_MAGIC_V6 {
            let mut p0 = vec![0u8; tm_len];
            let mut p1 = vec![0u8; tm_len];
            let mut p2 = vec![0u8; tm_len];
            r.read_exact(&mut p0)?;
            r.read_exact(&mut p1)?;
            r.read_exact(&mut p2)?;
            (0..tm_len).map(|i| [p0[i], p1[i], p2[i]]).collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            inner: TermDictInner::Eager(Box::new(EagerTermDict {
                terms,
                term_metas,
                term_max_field_tfs,
                title_metas,
            })),
        })
    }

    /// Number of v7 chunks currently decompressed in memory (`0` immediately after lazy open).
    #[cfg(test)]
    pub fn decoded_chunk_count(&self) -> usize {
        match &self.inner {
            TermDictInner::Eager(_) => 0,
            TermDictInner::Lazy(l) => l.chunks.iter().filter(|c| c.get().is_some()).count(),
        }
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
            body_block_bigrams: OnceLock::new(),
        }
    }

    /// Lazily builds and caches a delta-varint inverted index mapping every `width`-byte window (2 or 3)
    /// to the sorted `FC_BLOCK` IDs containing it (zero disk overhead, built once on first body
    /// infix query via `FrontCodedStrings::for_each_in_blocks`).
    pub fn body_block_grams(&self, width: usize) -> &BodyBlockGrams {
        let cell = if width == 2 { &self.body_block_bigrams } else { &self.body_block_trigrams };
        cell.get_or_init(|| self.build_block_grams(width))
    }

    fn build_block_grams(&self, width: usize) -> BodyBlockGrams {
        let mut gram_map: FxHashMap<u32, Vec<u32>> =
            FxHashMap::with_capacity_and_hasher(16_384, FxBuildHasher);
        self.surfaces.for_each_in_blocks(0, self.surfaces.block_count(), width, 256, |sid, s| {
            let blk = sid / (FC_BLOCK as u32);
            for w in s.as_bytes().windows(width) {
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
        BodyBlockGrams { keys, offsets, postings }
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
            body_block_bigrams: OnceLock::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_v7_dict_decodes_only_touched_chunk_on_cold_open() {
        let sorted_terms: Vec<(String, TermMeta, [u8; 3])> = (0..3500u32)
            .map(|i| (format!("term_{i:05}"), TermMeta::new_pulsed(i, 3, i), [1, 0, 2]))
            .collect();
        let (td, _) = build_dicts(&sorted_terms, &[], &[], None);
        let bytes = td.serialize_zstd().unwrap();
        let tmp = std::env::temp_dir().join(format!("talon_dict_v7_{}.zst", std::process::id()));
        std::fs::write(&tmp, &bytes).unwrap();

        let opened = TermDict::open_file(&File::open(&tmp).unwrap()).unwrap();
        assert_eq!(opened.num_terms(), 3500);
        assert_eq!(opened.decoded_chunk_count(), 0, "cold open must decode 0 chunks");

        // Key smaller than first term returns None with 0 chunks decoded.
        assert!(opened.lookup_term("aaa").is_none());
        assert_eq!(opened.decoded_chunk_count(), 0);

        // Single lookup decodes ONLY 1 of 4 chunks!
        let (tid, meta) = opened.lookup_term("term_02500").unwrap();
        assert_eq!(tid, 2500);
        assert_eq!(meta.pulsed_doc(), 2500);
        assert_eq!(opened.decoded_chunk_count(), 1, "single lookup must decode only 1 chunk");

        let mut cache = TermStringCache::default();
        assert_eq!(opened.get_term_cached(2500, &mut cache), "term_02500");
        assert_eq!(opened.max_field_tfs(2500), Some([1, 0, 2]));
        assert_eq!(opened.decoded_chunk_count(), 1);

        let _ = std::fs::remove_file(&tmp);
    }
}
