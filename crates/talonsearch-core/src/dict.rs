use crate::checked::Checked;
use crate::codec::{read_varint, unpack_part, write_varint, BLOCK_LEN, TF_SAT_LUT};
use crate::infix::{NewInfixDict, Spelling};
use rayon::prelude::*;
use std::cmp::Ordering;
use std::io::{self, Read};
use std::sync::OnceLock;
#[cfg(not(target_family = "wasm"))]
use zstd::bulk::Compressor;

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
            ((self.pulsed_tf() >> 3) as u8).min(63)
        } else {
            ((self.len_and_qtf >> Self::MAX_Q6_SHIFT) & 63) as u8
        }
    }

    #[inline]
    pub fn max_score(&self, term_idf: f32, lift: u8) -> f32 {
        term_idf * TF_SAT_LUT[usize::from(self.max_q6() | lift)]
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
pub(crate) fn pack_prefix_u64(b: &[u8]) -> u64 {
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
}

impl FrontCodedStrings {
    pub(crate) fn try_from_raw(
        count: u32,
        block_offsets: Vec<u32>,
        data: Vec<u8>,
    ) -> io::Result<Self> {
        let mut fc = Self {
            count,
            block_offsets,
            data,
            first_key_u64: Vec::new(),
            last_key_u64: Vec::new(),
            block_min_len: Vec::new(),
            block_max_len: Vec::new(),
        };
        fc.try_rebuild_block_index()?;
        Ok(fc)
    }

    #[cfg(test)]
    pub(crate) fn from_raw(count: u32, block_offsets: Vec<u32>, data: Vec<u8>) -> Self {
        Self::try_from_raw(count, block_offsets, data).expect("valid front-coded strings")
    }

    /// Rebuilds the block index for freshly encoded front-coded strings.
    pub(crate) fn rebuild_block_index(&mut self) {
        self.try_rebuild_block_index().expect("valid front-coded strings");
    }

    /// Validates front-coded blocks and computes `first_key_u64`, `last_key_u64`, and length bounds.
    fn try_rebuild_block_index(&mut self) -> io::Result<()> {
        let bad =
            || io::Error::new(io::ErrorKind::InvalidData, "front-coded dictionary is damaged");
        let nb = self.num_blocks();
        if self.block_offsets.len() < nb + 1 {
            return Err(bad());
        }
        for &off in &self.block_offsets[..=nb] {
            if off as usize > self.data.len() {
                return Err(bad());
            }
        }
        self.first_key_u64 = Vec::with_capacity(nb);
        self.last_key_u64 = Vec::with_capacity(nb);
        self.block_min_len = Vec::with_capacity(nb);
        self.block_max_len = Vec::with_capacity(nb);
        for blk in 0..nb {
            let base_id = blk * FC_BLOCK;
            let blk_cnt = (self.count as usize - base_id).min(FC_BLOCK);
            let mut r = self.data.get(self.block_offsets[blk] as usize..).ok_or_else(bad)?;
            let len0 = read_varint_stream(&mut r)? as usize;
            let k0 = r.split_off(..len0).ok_or_else(bad)?;
            let p0 = pack_prefix_u64(k0);
            self.first_key_u64.push(p0);
            let mut cur_prefix = [0u8; 8];
            let n0 = len0.min(8);
            cur_prefix[..n0].copy_from_slice(&k0[..n0]);
            let mut prev_len = len0;
            let mut min_l = len0.min(255) as u8;
            let mut max_l = len0.min(255) as u8;
            for _ in 1..blk_cnt {
                let shared = read_varint_stream(&mut r)? as usize;
                let slen = read_varint_stream(&mut r)? as usize;
                if shared > prev_len {
                    return Err(bad());
                }
                let suffix = r.split_off(..slen).ok_or_else(bad)?;
                if shared < 8 {
                    let end = (shared + slen).min(8);
                    cur_prefix[shared..end].copy_from_slice(&suffix[..end - shared]);
                    cur_prefix[end..8].fill(0);
                }
                let cur_len = shared.checked_add(slen).ok_or_else(bad)?;
                prev_len = cur_len;
                let full_len = cur_len.min(255) as u8;
                min_l = min_l.min(full_len);
                max_l = max_l.max(full_len);
            }
            self.last_key_u64.push(u64::from_be_bytes(cur_prefix));
            self.block_min_len.push(min_l);
            self.block_max_len.push(max_l);
        }
        Ok(())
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

    #[inline]
    pub fn lookup(&self, key: &[u8]) -> Option<u32> {
        let nb = self.num_blocks();
        if nb == 0 {
            return None;
        }
        let key_u64 = pack_prefix_u64(key);
        let (mut lo, mut hi) = (0, nb);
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

    /// How many strings come before `key`.
    fn lower_bound(&self, key: &[u8]) -> u32 {
        let (mut lo, mut hi) = (0, self.num_blocks());
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            if self.first_key(mid) < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let Some(blk) = lo.checked_sub(1) else {
            return 0;
        };
        let mut before = (blk * FC_BLOCK) as u32;
        self.for_each_bytes_in_blocks(blk, blk + 1, 0, usize::MAX, |_, s| {
            before += u32::from(s < key);
        });
        before
    }

    /// Looks for `key` behind the first string of a block, which comes before it. Each string shares as many
    /// bytes with the one before it as it can, so most are told apart from `key` by that number alone.
    #[inline]
    fn lookup_in_block(&self, blk: usize, key: &[u8]) -> Option<u32> {
        let alike = |a: &[u8], b: &[u8]| a.iter().zip(b).take_while(|(a, b)| a == b).count();
        let blk_start = blk * FC_BLOCK;
        let blk_cnt = (self.count as usize - blk_start).min(FC_BLOCK);
        let mut c = self.block_offsets[blk] as usize;
        let len0 = read_varint(&self.data, &mut c) as usize;
        // How many bytes of `key` the last string starts with.
        let mut found = alike(&self.data[c..c + len0], key);
        c += len0;
        for slot in 1..blk_cnt {
            let shared = read_varint(&self.data, &mut c) as usize;
            let slen = read_varint(&self.data, &mut c) as usize;
            let from = c;
            c += slen;
            match shared.cmp(&found) {
                // It has the byte in which the last one is before `key`.
                Ordering::Greater => {}
                // It is after the last one in a byte that the last one has in common with `key`.
                Ordering::Less => return None,
                Ordering::Equal => {
                    let (suffix, wanted) = (&self.data[from..c], &key[found..]);
                    let more = alike(suffix, wanted);
                    match (suffix.get(more), wanted.get(more)) {
                        (None, None) => return Some((blk_start + slot) as u32),
                        (None, Some(_)) => {}
                        (Some(has), Some(wants)) if has < wants => {}
                        _ => return None,
                    }
                    found += more;
                }
            }
        }
        None
    }

    pub fn decode_block(&self, blk: usize, out_bytes: &mut Vec<u8>, out_offsets: &mut Vec<u32>) {
        let _ = self.decode_block_bounded(blk, out_bytes, out_offsets, u32::MAX as usize);
    }

    /// Decodes a block into `out_bytes`/`out_offsets` if its expanded size fits in `max_bytes`
    /// and `u32` offsets. Returns `false` without allocating if the block exceeds the budget.
    fn decode_block_bounded(
        &self,
        blk: usize,
        out_bytes: &mut Vec<u8>,
        out_offsets: &mut Vec<u32>,
        max_bytes: usize,
    ) -> bool {
        out_bytes.clear();
        out_offsets.clear();
        let blk_start = blk * FC_BLOCK;
        let blk_cnt = (self.count as usize - blk_start).min(FC_BLOCK);
        if blk_cnt == 0 {
            return true;
        }
        let max_bytes = max_bytes.min(u32::MAX as usize);
        let start = self.block_offsets[blk] as usize;
        // Fast path: when every term in the block is < 255 bytes, total decoded size is at most
        // blk_cnt * block_max_len[blk] (<= ~8 KiB), so reserve once up front with no pre-scan.
        let max_len = self.block_max_len.get(blk).copied().unwrap_or(255);
        let max_bound = blk_cnt * usize::from(max_len);
        let needs_scan = max_len == 255 || max_bound > max_bytes;
        if needs_scan {
            let mut scan = start;
            let len0 = read_varint(&self.data, &mut scan) as usize;
            if len0 > max_bytes {
                return false;
            }
            scan += len0;
            let mut total = len0;
            for _ in 1..blk_cnt {
                let shared = read_varint(&self.data, &mut scan) as usize;
                let slen = read_varint(&self.data, &mut scan) as usize;
                scan += slen;
                let Some(word_len) = shared.checked_add(slen) else {
                    return false;
                };
                let Some(next_total) = total.checked_add(word_len) else {
                    return false;
                };
                if next_total > max_bytes {
                    return false;
                }
                total = next_total;
            }
            if out_bytes.try_reserve(total).is_err() {
                return false;
            }
        } else if out_bytes.try_reserve(max_bound).is_err() {
            return false;
        }
        let mut c = start;
        let len0 = read_varint(&self.data, &mut c) as usize;
        out_offsets.push(0);
        out_bytes.extend_from_slice(&self.data[c..c + len0]);
        c += len0;
        out_offsets.push(out_bytes.len() as u32);

        for slot in 1..blk_cnt {
            let shared = read_varint(&self.data, &mut c) as usize;
            let slen = read_varint(&self.data, &mut c) as usize;
            let prev_start = out_offsets[slot - 1] as usize;
            out_bytes.extend_from_within(prev_start..prev_start + shared);
            out_bytes.extend_from_slice(&self.data[c..c + slen]);
            c += slen;
            out_offsets.push(out_bytes.len() as u32);
        }
        true
    }

    /// Decodes a single entry `target_slot` within `blk` in place into `out_bytes` so oversized
    /// front-coded blocks do not expand all 32 entries at once.
    fn decode_one(&self, blk: usize, target_slot: usize, out_bytes: &mut Vec<u8>) -> bool {
        out_bytes.clear();
        let blk_start = blk * FC_BLOCK;
        let blk_cnt = (self.count as usize - blk_start).min(FC_BLOCK);
        if target_slot >= blk_cnt {
            return false;
        }
        let mut c = self.block_offsets[blk] as usize;
        let len0 = read_varint(&self.data, &mut c) as usize;
        if out_bytes.try_reserve(len0).is_err() {
            return false;
        }
        out_bytes.extend_from_slice(&self.data[c..c + len0]);
        c += len0;
        for _ in 1..=target_slot {
            let shared = read_varint(&self.data, &mut c) as usize;
            let slen = read_varint(&self.data, &mut c) as usize;
            out_bytes.truncate(shared);
            if out_bytes.try_reserve(slen).is_err() {
                out_bytes.clear();
                return false;
            }
            out_bytes.extend_from_slice(&self.data[c..c + slen]);
            c += slen;
        }
        true
    }

    /// Scans blocks sequentially in `[blk_start..blk_end)` with a stack buffer, invoking
    /// `cb(id, key)` for every key whose byte length falls in `[min_len..=max_len]`.
    pub fn for_each_bytes_in_blocks<F>(
        &self,
        blk_start: usize,
        blk_end: usize,
        min_len: usize,
        max_len: usize,
        mut cb: F,
    ) where
        F: FnMut(u32, &[u8]),
    {
        let cb = |at: u32, key: &[u8], _| cb(at, key);
        self.for_each_shared_in_blocks(blk_start, blk_end, min_len, max_len, cb);
    }

    /// `for_each_bytes_in_blocks`, with how many bytes the key shares with the one before it in the
    /// block, whatever the length of that one.
    #[inline]
    pub(crate) fn for_each_shared_in_blocks<F>(
        &self,
        blk_start: usize,
        blk_end: usize,
        min_len: usize,
        max_len: usize,
        mut cb: F,
    ) where
        F: FnMut(u32, &[u8], usize),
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
                cb(base_id as u32, bytes, 0);
            }
            let mut cur_len = len0;
            for slot in 1..blk_cnt {
                let shared = read_varint(&self.data, &mut c) as usize;
                let slen = read_varint(&self.data, &mut c) as usize;
                let full_len = shared + slen;
                if !use_heap && full_len <= stack_buf.len() {
                    // Nearly all are short, and copying a fixed length is faster than calling
                    // `memcpy`. What it copies too much is overwritten by the next word.
                    match (stack_buf.get_mut(shared..shared + 16), self.data.get(c..c + 16)) {
                        (Some(to), Some(from)) if slen <= 16 => to.copy_from_slice(from),
                        _ => stack_buf[shared..full_len].copy_from_slice(&self.data[c..c + slen]),
                    }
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
                    cb((base_id + slot) as u32, bytes, shared);
                }
            }
        }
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
        self.try_get(table, id).unwrap_or("")
    }

    /// Returns the decoded term string, or `None` if allocating scratch space for an oversized
    /// block failed.
    #[inline]
    pub(crate) fn try_get(&mut self, table: &FrontCodedStrings, id: u32) -> Option<&str> {
        const MAX_CACHED_BLOCK_BYTES: usize = 4 * 1024 * 1024;
        let blk = (id as usize) / FC_BLOCK;
        let slot = (id as usize) % FC_BLOCK;
        if self.cached_blk != blk {
            if table.decode_block_bounded(
                blk,
                &mut self.bytes,
                &mut self.offsets,
                MAX_CACHED_BLOCK_BYTES,
            ) {
                self.cached_blk = blk;
            } else {
                self.cached_blk = usize::MAX;
                self.offsets.clear();
                if !table.decode_one(blk, slot, &mut self.bytes) {
                    return None;
                }
                return Some(std::str::from_utf8(&self.bytes).unwrap_or(""));
            }
        }
        let s = self.offsets[slot] as usize;
        let e = self.offsets[slot + 1] as usize;
        Some(std::str::from_utf8(&self.bytes[s..e]).unwrap_or(""))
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

const TERM_DICT_MAGIC: u32 = 0x544C_4E38;
const TERM_DICT_HDR: usize = 32;

fn read_u32_stream<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

pub(crate) fn read_varint_stream<R: Read>(r: &mut R) -> io::Result<u32> {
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

/// A part of a damaged file says that it has more than there is. Nothing is reserved for it.
fn too_many(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("it says that it has more {what} than it has"),
    )
}

fn read_fc(r: &mut &[u8]) -> io::Result<FrontCodedStrings> {
    let count = read_u32_stream(r)?;
    let n_off = read_u32_stream(r)? as usize;
    // Each takes a byte at least.
    if n_off > r.len() {
        return Err(too_many("blocks of words"));
    }
    let mut block_offsets = Vec::with_capacity(n_off);
    let mut acc = 0u32;
    for _ in 0..n_off {
        acc = acc
            .checked_add(read_varint_stream(r)?)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "fc offset overflow"))?;
        block_offsets.push(acc);
    }
    let dlen = read_u32_stream(r)? as usize;
    let data = r.split_off(..dlen).ok_or_else(|| too_many("letters"))?;
    // The last offset is the end of the last block.
    if (count as usize).div_ceil(FC_BLOCK) != n_off.saturating_sub(1) || count as usize > dlen {
        return Err(too_many("words"));
    }
    FrontCodedStrings::try_from_raw(count, block_offsets, data.to_vec())
}

#[derive(Debug)]
struct DictChunk {
    terms: FrontCodedStrings,
    term_metas: Vec<TermMeta>,
    term_max_field_tfs: Vec<[u8; 4]>,
}

impl DictChunk {
    fn decode_zstd(comp: &[u8], max_terms: usize, exact: bool) -> io::Result<Self> {
        let raw = unpack_part(comp)?;
        let mut r = raw.as_slice();
        let terms = read_fc(&mut r)?;
        let cnt = terms.len();
        if cnt > max_terms || (exact && cnt != max_terms) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "dict.zst chunk term count does not match chunk_terms",
            ));
        }
        if cnt > r.len() / (TermMeta::BYTES + 4) {
            return Err(too_many("words"));
        }
        let mut term_metas = Vec::with_capacity(cnt);
        let mut mbuf = [0u8; TermMeta::BYTES];
        for _ in 0..cnt {
            r.read_exact(&mut mbuf)?;
            term_metas.push(TermMeta::read_from(&mbuf));
        }
        let planes = cnt.checked_mul(4).ok_or_else(|| too_many("words"))?;
        if r.len() < planes {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "dict.zst chunk truncated in field TF planes",
            ));
        }
        let (p0, rest) = r.split_at(cnt);
        let (p1, rest) = rest.split_at(cnt);
        let (p2, rest) = rest.split_at(cnt);
        let (p3, _) = rest.split_at(cnt);
        let term_max_field_tfs = (0..cnt).map(|i| [p0[i], p1[i], p2[i], p3[i]]).collect();
        Ok(Self { terms, term_metas, term_max_field_tfs })
    }
}

/// The stems of a segment (`dict.zst`), mapped into memory. Opening it unpacks nothing: each chunk is
/// unpacked by the first search that needs it.
#[derive(Debug)]
pub struct TermDict {
    file: Checked,
    num_chunks: u32,
    chunk_terms: u32,
    chunk_offsets_start: usize,
    first_key_offsets_start: usize,
    first_keys_start: usize,
    chunks_data_start: usize,
    title_section_offset: usize,
    title_section_len: usize,
    /// The first bytes of the first word of each chunk. They tell most words apart without a look at the
    /// words themselves.
    first_key_u64: Vec<u64>,
    chunks: Vec<OnceLock<Box<DictChunk>>>,
    title_metas: OnceLock<Vec<(u32, TermMeta)>>,
    /// Zonemap bounds from the segment's `meta.json` (first and last stem), packed as by
    /// `first_key_u64` and set by [`TermDict::set_term_range`] after opening. `None` when the
    /// segment does not say, and every lookup then runs as before.
    term_range: Option<(u64, u64)>,
}

impl TermDict {
    #[cfg(not(target_family = "wasm"))]
    pub(crate) const fn file(&self) -> &Checked {
        &self.file
    }

    pub(crate) fn open(file: Checked) -> io::Result<Self> {
        let mmap = file.raw();
        if mmap.len() < TERM_DICT_HDR {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated dict.zst header"));
        }
        if u32::from_le_bytes(mmap[0..4].try_into().unwrap()) != TERM_DICT_MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad dict.zst magic"));
        }
        let num_chunks = u32::from_le_bytes(mmap[8..12].try_into().unwrap());
        let chunk_terms = u32::from_le_bytes(mmap[12..16].try_into().unwrap());
        let title_section_offset = u64::from_le_bytes(mmap[16..24].try_into().unwrap()) as usize;
        let title_section_len = u32::from_le_bytes(mmap[24..28].try_into().unwrap()) as usize;
        if chunk_terms == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "dict.zst zero chunk_terms"));
        }
        if u64::from(num_chunks)
            .checked_mul(u64::from(chunk_terms))
            .is_none_or(|n| n > u64::from(u32::MAX))
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "dict.zst term count overflow"));
        }
        let n_off = (num_chunks as usize)
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "dict.zst chunk overflow"))?;
        let chunk_offsets_start = TERM_DICT_HDR;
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
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated dict.zst directory"));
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
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated dict.zst payload"));
        }
        // Everything that was read here, and the first word of each chunk.
        file.try_slice(0, chunks_data_start)?;
        let mut chunks = Vec::with_capacity(num_chunks as usize);
        chunks.resize_with(num_chunks as usize, OnceLock::new);
        let mut dict = Self {
            file,
            num_chunks,
            chunk_terms,
            chunk_offsets_start,
            first_key_offsets_start,
            first_keys_start,
            chunks_data_start,
            title_section_offset,
            title_section_len,
            first_key_u64: Vec::new(),
            chunks,
            title_metas: OnceLock::new(),
            term_range: None,
        };
        // Every offset is at most the last one, which was looked at above.
        let offsets = &dict.file.raw()[first_key_offsets_start..first_keys_start];
        let at = |c: usize| u32::from_le_bytes(offsets[c * 4..c * 4 + 4].try_into().unwrap());
        if (0..num_chunks as usize).any(|c| at(c) > at(c + 1)) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "dict.zst keys out of order"));
        }
        dict.first_key_u64 =
            (0..num_chunks as usize).map(|c| pack_prefix_u64(dict.chunk_first_key(c))).collect();
        Ok(dict)
    }

    #[inline]
    fn chunk_first_key(&self, chunk_idx: usize) -> &[u8] {
        let (file, p) = (self.file.raw(), self.first_key_offsets_start + chunk_idx * 4);
        let s = u32::from_le_bytes(file[p..p + 4].try_into().unwrap()) as usize;
        let e = u32::from_le_bytes(file[p + 4..p + 8].try_into().unwrap()) as usize;
        &file[self.first_keys_start + s..self.first_keys_start + e]
    }

    fn read_chunk(&self, chunk_idx: usize) -> io::Result<DictChunk> {
        let (file, p) = (self.file.raw(), self.chunk_offsets_start + chunk_idx * 4);
        let s = u32::from_le_bytes(file[p..p + 4].try_into().unwrap()) as usize;
        let e = u32::from_le_bytes(file[p + 4..p + 8].try_into().unwrap()) as usize;
        let packed = self.file.try_slice(self.chunks_data_start + s, e.saturating_sub(s))?;
        let exact = chunk_idx + 1 < self.num_chunks as usize;
        DictChunk::decode_zstd(packed, self.chunk_terms as usize, exact)
            .map_err(|e| self.file.why(e).into())
    }

    /// Ends the request when the chunk is damaged. Without it, its words would look as if no document
    /// had them.
    #[inline]
    fn get_chunk(&self, chunk_idx: usize) -> &DictChunk {
        let slot = self
            .chunks
            .get(chunk_idx)
            .unwrap_or_else(|| self.file.why("term id out of range").stop());
        let read = || {
            let chunk = self.read_chunk(chunk_idx);
            Box::new(chunk.unwrap_or_else(|e| self.file.stop(&e)))
        };
        slot.get_or_init(read).as_ref()
    }

    /// Reads the whole file.
    pub(crate) fn is_whole(&self) -> bool {
        self.file.all().is_ok()
    }

    /// Unpacks all terms, in order and in parts, without keeping them.
    pub(crate) fn for_each_chunk(
        &self,
        mut each: impl FnMut(&FrontCodedStrings, &[TermMeta]),
    ) -> io::Result<()> {
        for chunk_idx in 0..self.num_chunks as usize {
            let chunk = self.read_chunk(chunk_idx)?;
            each(&chunk.terms, &chunk.term_metas);
        }
        Ok(())
    }

    #[inline]
    fn title_metas(&self) -> &[(u32, TermMeta)] {
        self.title_metas.get_or_init(|| {
            if self.title_section_len == 0 {
                return Vec::new();
            }
            let comp = self.file.slice(self.title_section_offset, self.title_section_len);
            decode_title_metas_zstd(comp).unwrap_or_else(|e| self.file.why(e).stop())
        })
    }
}

/// The stems of a segment that is being written.
#[derive(Debug)]
pub struct NewTermDict {
    terms: FrontCodedStrings,
    term_metas: Vec<TermMeta>,
    term_max_field_tfs: Vec<[u8; 4]>,
    title_metas: Vec<(u32, TermMeta)>,
}

fn decode_title_metas_zstd(comp: &[u8]) -> io::Result<Vec<(u32, TermMeta)>> {
    let raw = unpack_part(comp)?;
    let mut r = raw.as_slice();
    let title_len = read_u32_stream(&mut r)? as usize;
    if title_len > r.len() / (TermMeta::BYTES + 1) {
        return Err(too_many("words of titles"));
    }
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

/// A spelling of a new segment.
#[derive(Debug, Clone, Copy)]
pub struct SortedSpelling<'a> {
    pub word: &'a str,
    /// Its term, if that is another word.
    pub term: Option<&'a str>,
    /// What is known of it (`infix`).
    pub marks: u8,
    /// One of the tables of words that have it, and its place there.
    pub(crate) chunk: u16,
    pub(crate) at: u32,
}

/// Builds the split `NewTermDict` (stems + posting/position offsets) and `NewInfixDict` (surfaces)
/// in parallel without allocating a global `stem -> tid` HashMap, `gram_map`, or query-time block indexes.
/// `number` gives the number of a spelling among those of its term (`forms`), when they have one.
pub fn build_dicts(
    sorted_terms: &[(&str, TermMeta, [u8; 4])],
    sorted_title_terms: &[(&str, TermMeta)],
    sorted_surfaces: &[SortedSpelling<'_>],
    number: Option<&(dyn Fn(u16, u32) -> u8 + Sync)>,
) -> (NewTermDict, NewInfixDict) {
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
            while cur < num_terms && sorted_terms[cur].0 < *tname {
                cur += 1;
            }
            if cur < num_terms && sorted_terms[cur].0 == *tname {
                title_metas.push((cur as u32, *tmeta));
                cur += 1;
            }
        }
        let terms = FrontCodedStrings::build_from_sorted_for_serialize(
            sorted_terms.iter().map(|(s, _, _)| *s),
            num_terms,
        );
        NewTermDict { terms, term_metas, term_max_field_tfs, title_metas }
    };

    let build_infix = || {
        let num_surfaces = sorted_surfaces.len();
        let mut kept_surfaces: Vec<&str> = Vec::with_capacity(num_surfaces);
        let mut surface_meta: Vec<Spelling> = Vec::with_capacity(num_surfaces);
        let mut forms: Vec<u8> = Vec::new();
        let mut term_cur = 0usize;
        let n_terms = sorted_terms.len();

        for SortedSpelling { word: surf, term: stem_opt, marks, chunk, at } in sorted_surfaces {
            // Fast O(1) merge-advance when `stem_opt` is `None` (`surf == stem`, ~99% of tokens),
            // falling back to binary search only for stemmed surfaces (`Some(stem)`).
            let tid = match stem_opt {
                None => {
                    while term_cur < n_terms && sorted_terms[term_cur].0 < *surf {
                        term_cur += 1;
                    }
                    if term_cur < n_terms && sorted_terms[term_cur].0 == *surf {
                        let id = term_cur as u32;
                        term_cur += 1;
                        id
                    } else {
                        continue;
                    }
                }
                Some(stem) => {
                    if let Ok(idx) = sorted_terms.binary_search_by(|(t, _, _)| t.cmp(stem)) {
                        idx as u32
                    } else {
                        continue;
                    }
                }
            };
            kept_surfaces.push(surf);
            surface_meta.push(Spelling::new(tid, *marks));
            forms.extend(number.map(|number| number(*chunk, *at)));
        }

        NewInfixDict::new(&kept_surfaces, surface_meta, forms)
    };

    rayon::join(build_term, build_infix)
}

impl TermDict {
    /// Sets the zonemap bounds of this dictionary (its first and last stems). A lookup outside
    /// them cannot find a term, so it stops here instead of unpacking a chunk. The bounds are
    /// packed to their first eight bytes, as the chunk directory is: a packed key that differs
    /// from a bound orders as the key itself does, and one that matches a bound falls through
    /// to the full lookup, so nothing in range is ever refused here.
    pub(crate) fn set_term_range(&mut self, first: &str, last: &str) {
        if !first.is_empty() && !last.is_empty() {
            self.term_range =
                Some((pack_prefix_u64(first.as_bytes()), pack_prefix_u64(last.as_bytes())));
        }
    }

    #[inline]
    pub fn lookup_term(&self, key: &str) -> Option<(u32, TermMeta)> {
        let kb = key.as_bytes();
        if let Some((first, last)) = self.term_range {
            let packed = pack_prefix_u64(kb);
            if packed < first || packed > last {
                return None;
            }
        }
        let key_u64 = pack_prefix_u64(kb);
        let firsts = &self.first_key_u64;
        let mut before = firsts.partition_point(|&first| first <= key_u64);
        if before > 0 && firsts[before - 1] == key_u64 {
            let mut lo = firsts.partition_point(|&first| first < key_u64);
            while lo < before {
                let mid = lo + ((before - lo) >> 1);
                if self.chunk_first_key(mid) <= kb {
                    lo = mid + 1;
                } else {
                    before = mid;
                }
            }
        }
        let ci = before.checked_sub(1)?;
        let chunk = self.get_chunk(ci);
        let local_tid = chunk.terms.lookup(kb)?;
        Some((ci as u32 * self.chunk_terms + local_tid, chunk.term_metas[local_tid as usize]))
    }

    /// The ID of the first term that is not before `key`, or how many terms there are.
    pub(crate) fn lower_bound(&self, key: &[u8]) -> u32 {
        let (mut lo, mut hi) = (0, self.num_chunks as usize);
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            if self.chunk_first_key(mid) < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let Some(chunk) = lo.checked_sub(1) else {
            return 0;
        };
        chunk as u32 * self.chunk_terms + self.get_chunk(chunk).terms.lower_bound(key)
    }

    /// Whether a term is made of Chinese, Japanese or Korean characters. Keeps none of what it unpacks.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn has_cjk(&self) -> io::Result<bool> {
        // None of these characters comes before this one.
        let first = "\u{1100}".as_bytes();
        let chunks = self.num_chunks as usize;
        for at in 0..chunks {
            if at + 1 < chunks && self.chunk_first_key(at + 1) <= first {
                continue;
            }
            let terms = self.read_chunk(at)?.terms;
            let mut found = false;
            terms.for_each_bytes_in_blocks(0, terms.block_count(), 0, usize::MAX, |_, term| {
                found |= std::str::from_utf8(term)
                    .is_ok_and(|term| term.starts_with(crate::analyzer::is_cjk));
            });
            if found {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The chunk that holds a term, and where in it.
    #[inline]
    fn chunk_of(&self, tid: u32) -> (&DictChunk, usize) {
        let chunk = self.get_chunk((tid / self.chunk_terms) as usize);
        let i = (tid % self.chunk_terms) as usize;
        if i >= chunk.term_metas.len() {
            self.file.why("term id out of range").stop();
        }
        (chunk, i)
    }

    #[inline]
    pub fn term_meta(&self, tid: u32) -> TermMeta {
        let (chunk, i) = self.chunk_of(tid);
        chunk.term_metas[i]
    }

    #[inline]
    pub fn get_term_cached<'a>(&'a self, tid: u32, cache: &'a mut TermStringCache) -> &'a str {
        let ci = (tid / self.chunk_terms) as usize;
        let local = tid % self.chunk_terms;
        let chunk = self.get_chunk(ci);
        if (local as usize) >= chunk.terms.len() {
            self.file.why("term id out of range").stop();
        }
        if cache.chunk_idx != ci {
            cache.fc_cache.reset();
            cache.chunk_idx = ci;
        }
        cache
            .fc_cache
            .try_get(&chunk.terms, local)
            .unwrap_or_else(|| self.file.why("term exceeds available memory").stop())
    }

    #[inline]
    pub fn lookup_title_meta(&self, tid: u32) -> Option<TermMeta> {
        let metas = self.title_metas();
        metas.binary_search_by_key(&tid, |&(id, _)| id).ok().map(|i| metas[i].1)
    }

    /// The most often that one document has the term in its title, code, body and heading, 255 for more.
    #[inline]
    pub fn max_field_tfs(&self, tid: u32) -> [u8; 4] {
        let (chunk, i) = self.chunk_of(tid);
        chunk.term_max_field_tfs[i]
    }

    /// How many chunks are unpacked.
    #[cfg(test)]
    fn decoded_chunk_count(&self) -> usize {
        self.chunks.iter().filter(|c| c.get().is_some()).count()
    }
}

impl NewTermDict {
    /// The bytes of `dict.zst`: an uncompressed directory with the first key of each chunk, then
    /// Zstd-compressed chunks of 1,024 terms, and a Zstd frame of its own for `title_metas`.
    pub fn serialize_zstd(&self) -> io::Result<Vec<u8>> {
        let Self { terms, term_metas, term_max_field_tfs, title_metas } = self;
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

        let encode_chunk = |c: usize| {
            let start_tid = c * DICT_CHUNK_TERMS;
            let end_tid = (start_tid + DICT_CHUNK_TERMS).min(num_terms);
            let cnt = end_tid - start_tid;
            let start_blk = c * FC_BLOCKS_PER_CHUNK;
            let end_blk = (start_blk + FC_BLOCKS_PER_CHUNK).min(total_fc_blocks);
            let base_off = terms.block_offsets[start_blk];
            let end_off = terms.block_offsets[end_blk];
            let data_slice = &terms.data[base_off as usize..end_off as usize];

            let mut raw = Vec::with_capacity(
                32 + (end_blk - start_blk + 1) * 2 + data_slice.len() + cnt * (TermMeta::BYTES + 4),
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
            for plane in 0..4 {
                for mft in &term_max_field_tfs[start_tid..end_tid] {
                    raw.push(mft[plane]);
                }
            }
            raw
        };

        let comp_chunks = CheckedPacker::pack_all((0..num_chunks).into_par_iter(), encode_chunk)?;

        let mut title_raw = Vec::with_capacity(4 + title_metas.len() * (TermMeta::BYTES + 2));
        title_raw.extend_from_slice(&(title_metas.len() as u32).to_le_bytes());
        let mut prev_tid = 0u32;
        for &(tid, m) in title_metas {
            write_varint(tid - prev_tid, &mut title_raw);
            prev_tid = tid;
            m.write_to(&mut title_raw);
        }
        let title_comp = pack_checked(&title_raw)?;

        let total_chunks_bytes: usize = comp_chunks.iter().map(Vec::len).sum();
        let dir_bytes = (num_chunks + 1) * 8 + first_keys.len();
        let mut out =
            Vec::with_capacity(TERM_DICT_HDR + dir_bytes + total_chunks_bytes + title_comp.len());
        let title_section_offset = (TERM_DICT_HDR + dir_bytes + total_chunks_bytes) as u64;
        out.extend_from_slice(&TERM_DICT_MAGIC.to_le_bytes());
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
                .ok_or_else(|| io::Error::other("dict.zst exceeds 4 GiB"))?;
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
}

/// Packs words with a checksum, which zstd compares when it unpacks them, because a merge takes them
/// over. To make one takes as long as packing some kilobytes, so many parts share it.
#[cfg(not(target_family = "wasm"))]
pub(crate) struct CheckedPacker(Compressor<'static>);

#[cfg(not(target_family = "wasm"))]
impl CheckedPacker {
    pub(crate) fn new() -> io::Result<Self> {
        let mut packer = Compressor::new(DICT_ZSTD_LEVEL)?;
        packer.include_checksum(true)?;
        Ok(Self(packer))
    }

    pub(crate) fn pack(&mut self, raw: &[u8]) -> io::Result<Vec<u8>> {
        self.0.compress(raw)
    }

    /// Packs parts on several threads, and keeps their order.
    pub(crate) fn pack_all<T>(
        parts: impl IndexedParallelIterator<Item = T>,
        raw: impl Fn(T) -> Vec<u8> + Sync + Send,
    ) -> io::Result<Vec<Vec<u8>>> {
        let pack = |packer: &mut Option<Self>, part| {
            if packer.is_none() {
                *packer = Some(Self::new()?);
            }
            packer.as_mut().unwrap().pack(&raw(part))
        };
        parts.map_init(|| None, pack).collect()
    }
}

#[cfg(target_family = "wasm")]
pub(crate) struct CheckedPacker;

#[cfg(target_family = "wasm")]
impl CheckedPacker {
    pub(crate) fn new() -> io::Result<Self> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "zstd is unavailable in wasm"))
    }

    pub(crate) fn pack(&mut self, _raw: &[u8]) -> io::Result<Vec<u8>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "zstd is unavailable in wasm"))
    }

    pub(crate) fn pack_all<T>(
        _parts: impl IndexedParallelIterator<Item = T>,
        _raw: impl Fn(T) -> Vec<u8> + Sync + Send,
    ) -> io::Result<Vec<Vec<u8>>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "zstd is unavailable in wasm"))
    }
}

pub(crate) fn pack_checked(raw: &[u8]) -> io::Result<Vec<u8>> {
    CheckedPacker::new()?.pack(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lookup_unpacks_one_chunk() {
        let names: Vec<String> = (0..3500).map(|i| format!("term_{i:05}")).collect();
        let sorted_terms: Vec<(&str, TermMeta, [u8; 4])> = (0u32..)
            .zip(&names)
            .map(|(i, name)| (name.as_str(), TermMeta::new_pulsed(i, 3, i), [1, 0, 2, 0]))
            .collect();
        let (td, _) = build_dicts(&sorted_terms, &[], &[], None);
        let bytes = td.serialize_zstd().unwrap();
        let tmp = std::env::temp_dir().join(format!("talon_dict_{}.zst", std::process::id()));
        std::fs::write(&tmp, &bytes).unwrap();

        let opened = TermDict::open(Checked::unchecked(&tmp).unwrap()).unwrap();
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
        assert_eq!(opened.max_field_tfs(2500), [1, 0, 2, 0]);
        assert_eq!(opened.decoded_chunk_count(), 1);

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn looking_for_cjk_keeps_no_chunk() {
        // Khmer comes after the first of the characters that count, and is none of them.
        let khmer = (0..3500).map(|i| format!("ខ្មែរ{i:05}"));
        for (more, has) in [
            (None, false),
            (Some("\u{1100}"), true),
            (Some("東京"), true),
            (Some("\u{3ffff}"), true),
            (Some("zebra東"), false),
        ] {
            let mut names: Vec<String> = khmer.clone().chain(more.map(str::to_owned)).collect();
            names.sort();
            let terms: Vec<_> = (names.iter().enumerate())
                .map(|(i, s)| (s.as_str(), TermMeta::new_pulsed(i as u32, 1, 0), [1, 0, 0, 0]))
                .collect();
            let bytes = build_dicts(&terms, &[], &[], None).0.serialize_zstd().unwrap();
            let tmp = std::env::temp_dir().join(format!("talon_cjk_{}.zst", std::process::id()));
            std::fs::write(&tmp, &bytes).unwrap();
            let opened = TermDict::open(Checked::unchecked(&tmp).unwrap()).unwrap();
            assert_eq!(opened.has_cjk().unwrap(), has, "{more:?}");
            assert_eq!(opened.decoded_chunk_count(), 0);
            let _ = std::fs::remove_file(&tmp);
        }
    }

    #[test]
    fn every_word_and_no_neighbour_of_one_is_found() {
        let mut words = std::collections::BTreeSet::new();
        for long in [0, 1, 7, 8, 9, 127, 128, 255, 256, 300] {
            let shared = "m".repeat(long);
            for end in
                ["", "a", "ab", "abc", "abd", "b", "ba", "bab", "m", "z", "é", "\u{1}", "\u{7f}"]
            {
                words.insert(format!("{shared}{end}"));
                words.insert(format!("{shared}{end}{shared}"));
            }
        }
        words.extend((0..100).map(|n| format!("same beginning {n}")));
        let words: Vec<String> = words.into_iter().collect();
        let of = |words: &[String]| {
            let (count, offsets, data) = FrontCodedStrings::encode_sorted(words, words.len());
            FrontCodedStrings::from_raw(count, offsets, data)
        };
        let mut absent = 0;
        // So that each word is once at every place of a block.
        for skipped in 0..FC_BLOCK {
            let (words, list) = (&words[skipped..], of(&words[skipped..]));
            let mut check = |key: &[u8]| {
                let want = words.iter().position(|w| w.as_bytes() == key);
                assert_eq!(list.lookup(key), want.map(|n| n as u32), "{:?}", key.escape_ascii());
                absent += usize::from(want.is_none());
            };
            for word in words.iter().map(String::as_bytes) {
                check(word);
                for more in [0, 1, b'a', b'm', 0xff] {
                    check(&[word, &[more]].concat());
                }
                let Some((&last, shorter)) = word.split_last() else { continue };
                check(shorter);
                check(&[shorter, &[last - 1]].concat());
                check(&[shorter, &[last + 1]].concat());
                check(&[&[word[0] - 1], &word[1..]].concat());
                check(&[&[word[0] + 1], &word[1..]].concat());
            }
        }
        assert!(absent > 10_000, "{absent}");
    }

    #[test]
    fn malformed_front_coded_strings_are_rejected() {
        // Out-of-bounds block offset
        assert!(FrontCodedStrings::try_from_raw(1, vec![128, 128], vec![0x00]).is_err());
        // Prefix length exceeding data
        assert!(FrontCodedStrings::try_from_raw(1, vec![0, 1], vec![0x7f]).is_err());
        // Shared prefix exceeding prior key length
        assert!(FrontCodedStrings::try_from_raw(
            2,
            vec![0, 8],
            vec![0x01, b'a', 0xff, 0xff, 0xff, 0xff, 0x07, 0x00],
        )
        .is_err());
    }

    #[test]
    fn oversized_front_coded_block_decodes_on_demand_without_expanding_all_entries() {
        // 32 entries sharing a 200 KiB prefix expand to > 6.4 MiB (> 4 MiB cache cap) if
        // materialized together, yet must round-trip cleanly via on-demand decoding.
        let prefix = "a".repeat(200 * 1024);
        let words: Vec<String> = (0..FC_BLOCK).map(|i| format!("{prefix}{i:02}")).collect();
        let (count, offsets, data) = FrontCodedStrings::encode_sorted(&words, words.len());
        let table = FrontCodedStrings::try_from_raw(count, offsets, data).unwrap();
        let mut cache = FrontCodedBlockCache::default();
        for (i, want) in words.iter().enumerate() {
            assert_eq!(cache.get(&table, i as u32), want.as_str());
        }
        assert!(cache.bytes.capacity() < 1024 * 1024);
    }
}
