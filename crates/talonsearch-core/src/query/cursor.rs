use super::profile::count_doc_block;
use crate::codec::{
    bm25f_score_from_qtf, decode_block_docs, decode_block_tfs, extract_doc_positions, idf,
    prepare_block_positions, skip_entries_count, skip_table_bytes, BlockHeader, DecodedPosBlock,
    BLOCK_LEN, POS_LEN_MASK, POS_TAG_BODY_SINGLE, POS_TAG_MIXED_SINGLE, SKIP_ENTRY_BYTES,
    SKIP_STRIDE, STRIDE_HAS_TITLE, STRIDE_MAX_QTF_MASK, TF_SAT_LUT,
};
use crate::dict::TermMeta;
use crate::memtable::L0Hit;
use bitpacking::BitPacker4x;
use parking_lot::Mutex;
use std::cell::RefCell;
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

pub(super) struct PosScratchPool {
    pub(super) caches: [DecodedPosBlock; 4],
    pub(super) vecs: [Vec<u32>; 4],
}

impl PosScratchPool {
    pub(super) fn new() -> Self {
        Self {
            caches: std::array::from_fn(|_| DecodedPosBlock::default()),
            vecs: std::array::from_fn(|_| Vec::with_capacity(16)),
        }
    }
}

thread_local! {
    pub(super) static POS_SCRATCH: RefCell<PosScratchPool> = RefCell::new(PosScratchPool::new());
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ScoredMeta {
    pub(super) tid: u32,
    pub(super) meta: TermMeta,
    pub(super) term_idf: f32,
    pub(super) max_score: f32,
}

impl ScoredMeta {
    #[inline]
    pub(super) fn local(tid: u32, meta: TermMeta, seg_doc_count: u32) -> Self {
        let term_idf = idf(seg_doc_count.max(1), meta.df);
        Self { tid, meta, term_idf, max_score: meta.max_score(term_idf) }
    }

    #[inline]
    pub(super) fn with_global_idf(tid: u32, meta: TermMeta, global_idf: f32) -> Self {
        Self { tid, meta, term_idf: global_idf, max_score: meta.max_score(global_idf) }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ScoredDoc {
    pub(super) doc_id: u32,
    pub(super) score: f32,
    pub(super) body_pos: Option<u32>,
    pub(super) all_terms_matched: bool,
}

impl ScoredDoc {
    #[inline]
    pub(super) const fn unscored(doc_id: u32) -> Self {
        Self::with_score(doc_id, 1.0)
    }

    #[inline]
    pub(super) const fn with_score(doc_id: u32, score: f32) -> Self {
        Self { doc_id, score, body_pos: None, all_terms_matched: true }
    }
}

impl PartialEq for ScoredDoc {
    fn eq(&self, other: &Self) -> bool {
        self.doc_id == other.doc_id && self.score.to_bits() == other.score.to_bits()
    }
}
impl Eq for ScoredDoc {}

impl Ord for ScoredDoc {
    fn cmp(&self, other: &Self) -> Ordering {
        other.score.total_cmp(&self.score).then_with(|| self.doc_id.cmp(&other.doc_id))
    }
}
impl PartialOrd for ScoredDoc {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Copy)]
pub(super) struct InternalHit {
    pub(super) ext_id: u64,
    pub(super) score: f32,
    /// `usize::MAX` for L0 hits; otherwise index into `segments`.
    pub(super) seg_idx: usize,
    /// Ordinal in the segment, or slot in L0.
    pub(super) internal_doc: u32,
    pub(super) body_pos: Option<u32>,
    pub(super) sort_year: u32,
}

impl InternalHit {
    pub(super) const fn in_memory(h: L0Hit) -> Self {
        Self {
            ext_id: h.id,
            score: h.score,
            seg_idx: usize::MAX,
            internal_doc: h.slot,
            body_pos: h.body_pos,
            sort_year: h.year,
        }
    }
}

pub(super) struct PostingCursor<'a> {
    pub(super) postings_slice: &'a [u8],
    skip_table: &'a [u8],
    stride_meta: &'a [u8],
    num_skips: usize,
    next_skip_doc: u32,
    shallow_next_skip_doc: u32,
    pub(super) term_idf: f32,
    pub(super) term_max_score: f32,
    block_count: u32,
    block_idx: u32,
    pub(super) block_offset: usize,
    base_pos_offset: u64,
    pos_offset: u64,
    pub(super) hdr: BlockHeader,
    docs: [u32; BLOCK_LEN],
    tfs: [u32; BLOCK_LEN],
    docs_decoded: bool,
    tfs_decoded: bool,
    pos_in_block: usize,
    cur_doc: u32,
    pub(super) exhausted: bool,
    pulsed: bool,
    pulsed_tf: u32,
    pulsed_pos: u32,
    cached_pos_block: u32,
    shallow_idx: u32,
    shallow_off: usize,
    shallow_hdr: BlockHeader,
}

#[inline]
pub(super) fn skip_fdoc_at(skip_table: &[u8], num_skips: usize, blk_idx: u32) -> u32 {
    let next_slot = (blk_idx / SKIP_STRIDE) as usize;
    if next_slot >= num_skips {
        return u32::MAX;
    }
    let off = next_slot * SKIP_ENTRY_BYTES;
    u32::from_le_bytes(skip_table[off + 4..off + 8].try_into().unwrap())
}

impl<'a> PostingCursor<'a> {
    pub(super) fn new(postings_mmap: &'a [u8], sm: ScoredMeta) -> Self {
        let meta = sm.meta;
        let (
            postings_slice,
            skip_table,
            stride_meta,
            block_count,
            pos_offset,
            hdr,
            cur_doc,
            exhausted,
            pulsed,
            pulsed_tf,
            pulsed_pos,
        ) = if meta.is_pulsed() {
            let d = meta.pulsed_doc();
            let qtf = meta.pulsed_tf();
            (
                &[][..],
                &[][..],
                &[][..],
                0,
                0,
                BlockHeader::new_pulsed(d, qtf),
                d,
                false,
                true,
                qtf,
                meta.pulsed_pos(),
            )
        } else {
            let plen = meta.postings_len() as usize;
            let bcnt = meta.block_count();
            let full =
                &postings_mmap[meta.postings_offset as usize..meta.postings_offset as usize + plen];
            let sbytes = skip_table_bytes(bcnt);
            let split = full.len().saturating_sub(sbytes);
            let slice = &full[..split];
            let n_skips = skip_entries_count(bcnt);
            let skips = &full[split..split + n_skips * SKIP_ENTRY_BYTES];
            let smeta = &full[split + n_skips * SKIP_ENTRY_BYTES..];
            let ex = bcnt == 0;
            let h = if ex {
                BlockHeader { first_doc: u32::MAX, last_doc: u32::MAX, ..BlockHeader::default() }
            } else {
                BlockHeader::read_from(slice, 0, true)
            };
            let cd = if ex { u32::MAX } else { h.first_doc };
            (slice, skips, smeta, bcnt, u64::from(meta.positions_offset), h, cd, ex, false, 0, 0)
        };
        let num_skips = skip_table.len() / SKIP_ENTRY_BYTES;
        let first_skip = skip_fdoc_at(skip_table, num_skips, 0);

        Self {
            postings_slice,
            skip_table,
            stride_meta,
            num_skips,
            next_skip_doc: first_skip,
            shallow_next_skip_doc: first_skip,
            term_idf: sm.term_idf,
            term_max_score: sm.max_score,
            block_count,
            block_idx: 0,
            block_offset: 0,
            base_pos_offset: pos_offset,
            pos_offset,
            hdr,
            docs: [0; BLOCK_LEN],
            tfs: [0; BLOCK_LEN],
            docs_decoded: pulsed,
            tfs_decoded: pulsed,
            pos_in_block: 0,
            cur_doc,
            exhausted,
            pulsed,
            pulsed_tf,
            pulsed_pos,
            cached_pos_block: u32::MAX,
            shallow_idx: 0,
            shallow_off: 0,
            shallow_hdr: hdr,
        }
    }

    /// Binary-searches the sampled skip table (`SKIP_STRIDE = 32` blocks) to jump directly to the
    /// highest skip checkpoint `<= target` in O(log(blocks/32)). Guarded by `next_skip_doc` so
    /// 97% of adjacent block steps never touch the trailing skip-table pages.
    #[inline]
    fn skip_table_seek(&self, target: u32, from_blk: u32) -> Option<(u32, u32, usize, u64)> {
        let mut lo = (from_blk / SKIP_STRIDE) as usize;
        let mut hi = self.num_skips;
        if lo >= hi {
            return None;
        }
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            let off = mid * SKIP_ENTRY_BYTES;
            let fdoc = u32::from_le_bytes(self.skip_table[off + 4..off + 8].try_into().unwrap());
            if fdoc <= target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            return None;
        }
        let idx = lo - 1;
        let blk = ((idx as u32) + 1) * SKIP_STRIDE;
        if blk <= from_blk {
            return None;
        }
        let off = idx * SKIP_ENTRY_BYTES;
        let prev_ld = u32::from_le_bytes(self.skip_table[off..off + 4].try_into().unwrap());
        let rel_boff = u32::from_le_bytes(self.skip_table[off + 8..off + 12].try_into().unwrap());
        let rel_poff = u32::from_le_bytes(self.skip_table[off + 12..off + 16].try_into().unwrap());
        Some((blk, prev_ld, rel_boff as usize, self.base_pos_offset + u64::from(rel_poff)))
    }

    /// Advances primary block state to the block containing (or immediately after) `target`.
    #[inline]
    pub(super) fn seek_block(&mut self, target: u32) -> bool {
        if self.hdr.last_doc >= target {
            return true;
        }
        if target >= self.next_skip_doc {
            if let Some((blk, prev_ld, boff, poff)) = self.skip_table_seek(target, self.block_idx) {
                self.block_idx = blk;
                self.block_offset = boff;
                self.pos_offset = poff;
                self.hdr = BlockHeader::read_from(&self.postings_slice[boff..], prev_ld, false);
                self.docs_decoded = false;
                self.tfs_decoded = false;
                self.pos_in_block = 0;
                self.cur_doc = self.hdr.first_doc;
                self.next_skip_doc = skip_fdoc_at(self.skip_table, self.num_skips, blk);
            }
        }
        while self.hdr.last_doc < target {
            if !self.advance_block() {
                return false;
            }
        }
        true
    }

    #[inline]
    fn ensure_docs(&mut self, bp: BitPacker4x) {
        if !self.docs_decoded && !self.exhausted && !self.pulsed {
            if !self.tfs_decoded {
                count_doc_block();
            }
            let payload = &self.postings_slice[self.block_offset + self.hdr.header_bytes()..];
            decode_block_docs(bp, &self.hdr, payload, &mut self.docs);
            self.docs_decoded = true;
        }
    }

    #[inline]
    fn ensure_tfs(&mut self, bp: BitPacker4x) {
        if !self.tfs_decoded && !self.exhausted && !self.pulsed {
            if !self.docs_decoded {
                count_doc_block();
            }
            let payload = &self.postings_slice[self.block_offset + self.hdr.header_bytes()..];
            decode_block_tfs(bp, &self.hdr, payload, &mut self.tfs);
            self.tfs_decoded = true;
        }
    }

    #[inline]
    pub(super) fn current_doc(&self) -> u32 {
        self.cur_doc
    }

    #[inline]
    pub(super) fn current_packed_tf(&mut self, bp: BitPacker4x) -> u32 {
        if self.pulsed {
            return self.pulsed_tf;
        }
        self.ensure_tfs(bp);
        self.tfs[self.pos_in_block]
    }

    #[inline]
    pub(super) fn current_score(&mut self, bp: BitPacker4x) -> f32 {
        let qtf = self.current_packed_tf(bp);
        bm25f_score_from_qtf(self.term_idf, qtf)
    }

    /// Returns the exact position count for the current doc WITHOUT decoding PFOR position deltas.
    /// For `pulsed` terms or `ALL_SINGLE` blocks this is O(1) with zero `positions.bin` reads.
    #[inline]
    pub(super) fn current_pos_count(
        &mut self,
        positions_mmap: &[u8],
        pos_cache: &mut DecodedPosBlock,
    ) -> u32 {
        if self.pulsed {
            return 1;
        }
        let tag = self.hdr.pos_byte_len & !POS_LEN_MASK;
        if tag == POS_TAG_BODY_SINGLE || tag == POS_TAG_MIXED_SINGLE {
            return 1;
        }
        if self.cached_pos_block != self.block_idx {
            prepare_block_positions(
                positions_mmap,
                self.pos_offset,
                self.hdr.pos_byte_len,
                self.hdr.count(),
                pos_cache,
            );
            self.cached_pos_block = self.block_idx;
        }
        pos_cache.doc_offsets[self.pos_in_block + 1] - pos_cache.doc_offsets[self.pos_in_block]
    }

    #[inline]
    pub(super) fn current_positions(
        &mut self,
        bp: BitPacker4x,
        positions_mmap: &[u8],
        pos_cache: &mut DecodedPosBlock,
        out: &mut Vec<u32>,
    ) {
        if self.pulsed {
            out.clear();
            out.push(self.pulsed_pos);
            return;
        }
        if self.cached_pos_block != self.block_idx {
            prepare_block_positions(
                positions_mmap,
                self.pos_offset,
                self.hdr.pos_byte_len,
                self.hdr.count(),
                pos_cache,
            );
            self.cached_pos_block = self.block_idx;
        }
        extract_doc_positions(bp, positions_mmap, pos_cache, self.pos_in_block, out);
    }

    #[inline]
    pub(super) fn advance_block(&mut self) -> bool {
        if self.pulsed || self.block_idx + 1 >= self.block_count {
            self.exhausted = true;
            self.cur_doc = u32::MAX;
            return false;
        }
        let prev_last = self.hdr.last_doc;
        self.pos_offset += self.hdr.pos_payload_len() as u64;
        self.block_offset += self
            .hdr
            .total_bytes(&self.postings_slice[self.block_offset + self.hdr.header_bytes()..]);
        self.block_idx += 1;
        self.hdr =
            BlockHeader::read_from(&self.postings_slice[self.block_offset..], prev_last, false);
        self.docs_decoded = false;
        self.tfs_decoded = false;
        self.pos_in_block = 0;
        self.cur_doc = self.hdr.first_doc;
        if self.block_idx.is_multiple_of(SKIP_STRIDE) {
            self.next_skip_doc = skip_fdoc_at(self.skip_table, self.num_skips, self.block_idx);
        }
        true
    }

    /// Advances the cursor to the next block containing at least one title hit whose `max_qtf > min_q6`,
    /// skipping entire 32-block strides in O(1) via `stride_meta` without decoding docs or TFs.
    #[inline]
    pub(super) fn advance_to_title_block(&mut self, min_q6: u8) -> bool {
        while !self.exhausted {
            if self.hdr.has_title() && self.hdr.max_qtf > min_q6 {
                return true;
            }
            if self.pulsed {
                self.exhausted = true;
                self.cur_doc = u32::MAX;
                return false;
            }
            if !self.stride_meta.is_empty() {
                let mut stride = (self.block_idx / SKIP_STRIDE) as usize;
                let stride_skip =
                    |sm: u8| (sm & STRIDE_HAS_TITLE) == 0 || (sm & STRIDE_MAX_QTF_MASK) <= min_q6;
                if stride_skip(self.stride_meta[stride]) {
                    stride += 1;
                    while stride < self.stride_meta.len() && stride_skip(self.stride_meta[stride]) {
                        stride += 1;
                    }
                    if stride >= self.stride_meta.len() {
                        self.exhausted = true;
                        self.cur_doc = u32::MAX;
                        return false;
                    }
                    let idx = stride - 1;
                    let off = idx * SKIP_ENTRY_BYTES;
                    let prev_ld =
                        u32::from_le_bytes(self.skip_table[off..off + 4].try_into().unwrap());
                    let rel_boff =
                        u32::from_le_bytes(self.skip_table[off + 8..off + 12].try_into().unwrap())
                            as usize;
                    let rel_poff =
                        u32::from_le_bytes(self.skip_table[off + 12..off + 16].try_into().unwrap());
                    let blk = (stride as u32) * SKIP_STRIDE;
                    self.block_idx = blk;
                    self.block_offset = rel_boff;
                    self.pos_offset = self.base_pos_offset + u64::from(rel_poff);
                    self.hdr =
                        BlockHeader::read_from(&self.postings_slice[rel_boff..], prev_ld, false);
                    self.docs_decoded = false;
                    self.tfs_decoded = false;
                    self.pos_in_block = 0;
                    self.cur_doc = self.hdr.first_doc;
                    self.next_skip_doc = skip_fdoc_at(self.skip_table, self.num_skips, blk);
                    continue;
                }
            }
            if !self.advance_block() {
                return false;
            }
        }
        false
    }

    /// Advances to the next doc at or after `pos_in_block` that has `(qtf & 2) != 0` and
    /// `(qtf >> 2) > min_q6`, skipping non-competitive strides, blocks, and slots without
    /// decoding `docs` until a competitive title slot is found.
    #[inline]
    pub(super) fn advance_to_next_title_doc(&mut self, bp: BitPacker4x, min_q6: u8) -> u32 {
        let min_q = u32::from(min_q6);
        loop {
            if !self.advance_to_title_block(min_q6) {
                return u32::MAX;
            }
            if self.pulsed {
                return self.cur_doc;
            }
            self.ensure_tfs(bp);
            let cnt = self.hdr.count();
            while self.pos_in_block < cnt {
                let qtf = self.tfs[self.pos_in_block];
                if (qtf & 2) != 0 && (qtf >> 2) > min_q {
                    self.cur_doc = if self.hdr.is_consecutive() {
                        self.hdr.first_doc + self.pos_in_block as u32
                    } else {
                        self.ensure_docs(bp);
                        self.docs[self.pos_in_block]
                    };
                    return self.cur_doc;
                }
                self.pos_in_block += 1;
            }
            if !self.advance_block() {
                return u32::MAX;
            }
        }
    }

    /// Appends the remaining `(doc, packed frequency)` pairs, a block at a time.
    pub(super) fn drain_into(
        &mut self,
        bp: BitPacker4x,
        title_code_only: bool,
        out: &mut Vec<(u32, u32)>,
    ) {
        if self.pulsed {
            if !self.exhausted && (!title_code_only || (self.pulsed_tf & 1) != 0) {
                out.push((self.cur_doc, self.pulsed_tf));
            }
            return;
        }
        while !self.exhausted {
            if !title_code_only || self.hdr.has_title_code() {
                self.current_packed_tf(bp);
                self.ensure_docs(bp);
                let live = self.pos_in_block..self.hdr.count();
                // Write every pair and step past the wanted ones, since which docs qualify is
                // hard to predict.
                let mut at = out.len();
                out.resize(at + live.len(), (0, 0));
                for (&d, &f) in self.docs[live.clone()].iter().zip(&self.tfs[live]) {
                    out[at] = (d, f);
                    at += usize::from(!title_code_only || (f & 1) != 0);
                }
                out.truncate(at);
            }
            if !self.advance_block() {
                return;
            }
        }
    }

    #[inline]
    pub(super) fn next_doc(&mut self, bp: BitPacker4x) -> u32 {
        if self.exhausted {
            return u32::MAX;
        }
        if self.pulsed {
            self.exhausted = true;
            self.cur_doc = u32::MAX;
            return u32::MAX;
        }
        self.pos_in_block += 1;
        if self.pos_in_block >= self.hdr.count() {
            if !self.advance_block() {
                return u32::MAX;
            }
            return self.cur_doc;
        }
        self.ensure_docs(bp);
        self.cur_doc = self.docs[self.pos_in_block];
        self.cur_doc
    }

    /// How many documents of the list come before `target`. Call with rising targets.
    pub(super) fn docs_before(&mut self, bp: BitPacker4x, target: u32, df: u32) -> u32 {
        if self.advance_to(bp, target) == u32::MAX {
            return df;
        }
        self.block_idx * BLOCK_LEN as u32 + self.pos_in_block as u32
    }

    #[inline]
    pub(super) fn advance_to(&mut self, bp: BitPacker4x, target: u32) -> u32 {
        if self.exhausted || self.cur_doc >= target {
            return self.cur_doc;
        }
        if self.pulsed {
            self.exhausted = true;
            self.cur_doc = u32::MAX;
            return u32::MAX;
        }
        if !self.seek_block(target) {
            return u32::MAX;
        }
        if target <= self.hdr.first_doc && self.pos_in_block == 0 {
            self.cur_doc = self.hdr.first_doc;
            return self.cur_doc;
        }
        if self.hdr.is_consecutive() {
            let off = (target - self.hdr.first_doc) as usize;
            self.pos_in_block = off;
            self.cur_doc = target;
            return target;
        }
        self.ensure_docs(bp);
        let cnt = self.hdr.count();
        let slice = &self.docs[self.pos_in_block..cnt];
        let mut lo = 0usize;
        let mut hi = slice.len();
        if hi > 1 && slice[1] >= target {
            lo = 1;
            hi = 2;
        } else {
            let mut step = 1usize;
            while step < hi && slice[step] < target {
                lo = step;
                step <<= 1;
            }
            if step < hi {
                hi = step + 1;
            }
        }
        let off = lo + slice[lo..hi].partition_point(|&d| d < target);
        self.pos_in_block += off;
        if self.pos_in_block >= cnt {
            if !self.advance_block() {
                return u32::MAX;
            }
            self.cur_doc
        } else {
            self.cur_doc = self.docs[self.pos_in_block];
            self.cur_doc
        }
    }

    #[inline]
    pub(super) fn shallow_seek_block_max(&mut self, target_doc: u32) -> (f32, u32) {
        if self.exhausted {
            return (0.0, u32::MAX);
        }
        if self.pulsed {
            return if target_doc <= self.cur_doc {
                (self.term_max_score, self.cur_doc)
            } else {
                (0.0, u32::MAX)
            };
        }
        if target_doc <= self.hdr.last_doc {
            return (self.hdr.block_max_score(self.term_idf), self.hdr.last_doc);
        }
        if self.shallow_idx < self.block_idx {
            self.shallow_idx = self.block_idx;
            self.shallow_off = self.block_offset;
            self.shallow_hdr = self.hdr;
            self.shallow_next_skip_doc = self.next_skip_doc;
        }
        if self.shallow_hdr.last_doc < target_doc {
            if target_doc >= self.shallow_next_skip_doc {
                if let Some((blk, prev_ld, boff, _)) =
                    self.skip_table_seek(target_doc, self.shallow_idx)
                {
                    self.shallow_idx = blk;
                    self.shallow_off = boff;
                    self.shallow_hdr =
                        BlockHeader::read_from(&self.postings_slice[boff..], prev_ld, false);
                    self.shallow_next_skip_doc = skip_fdoc_at(self.skip_table, self.num_skips, blk);
                }
            }
            while self.shallow_hdr.last_doc < target_doc {
                if self.shallow_idx + 1 >= self.block_count {
                    return (0.0, u32::MAX);
                }
                let prev_last = self.shallow_hdr.last_doc;
                self.shallow_off += self.shallow_hdr.total_bytes(
                    &self.postings_slice[self.shallow_off + self.shallow_hdr.header_bytes()..],
                );
                self.shallow_idx += 1;
                self.shallow_hdr = BlockHeader::read_from(
                    &self.postings_slice[self.shallow_off..],
                    prev_last,
                    false,
                );
                if self.shallow_idx.is_multiple_of(SKIP_STRIDE) {
                    self.shallow_next_skip_doc =
                        skip_fdoc_at(self.skip_table, self.num_skips, self.shallow_idx);
                }
            }
        }
        (self.shallow_hdr.block_max_score(self.term_idf), self.shallow_hdr.last_doc)
    }

    /// The block that `shallow_seek_block_max(target_doc)` took its bound from.
    #[inline]
    pub(super) fn shallow_block(&self, target_doc: u32) -> &BlockHeader {
        if target_doc <= self.hdr.last_doc {
            &self.hdr
        } else {
            &self.shallow_hdr
        }
    }

    #[inline]
    pub(super) fn shallow_seek_block_phrase(
        &mut self,
        target_doc: u32,
    ) -> Option<(u32, u32, f32, bool)> {
        if self.exhausted {
            return None;
        }
        if self.pulsed {
            return (target_doc <= self.cur_doc).then_some((
                self.cur_doc,
                self.cur_doc,
                self.term_max_score,
                self.hdr.has_title(),
            ));
        }
        if !self.seek_block(target_doc) {
            return None;
        }
        Some((
            self.hdr.first_doc,
            self.hdr.last_doc,
            self.hdr.block_max_score(self.term_idf),
            self.hdr.has_title(),
        ))
    }
}

/// Small-vector stack buffer for posting cursors: avoids `Vec<PostingCursor>` heap allocation
/// (`2–3 KiB` alloc+free per query) on the common 2-term and 3-term phrase/conjunction paths.
#[expect(
    clippy::large_enum_variant,
    reason = "intentional stack storage for hot 2- and 3-term queries"
)]
pub(super) enum CursorBuf<'a> {
    Two([PostingCursor<'a>; 2]),
    Three([PostingCursor<'a>; 3]),
    Many(Vec<PostingCursor<'a>>),
}

impl<'a> CursorBuf<'a> {
    pub(super) fn from_metas(
        postings_mmap: &'a [u8],
        metas: &[ScoredMeta],
        bounds: Option<(u32, u32)>,
        bp: BitPacker4x,
    ) -> Self {
        let mk = |sm: ScoredMeta| {
            let mut c = PostingCursor::new(postings_mmap, sm);
            if let Some((lo, _)) = bounds {
                c.advance_to(bp, lo);
            }
            c
        };
        match metas {
            [m0, m1] => Self::Two([mk(*m0), mk(*m1)]),
            [m0, m1, m2] => Self::Three([mk(*m0), mk(*m1), mk(*m2)]),
            _ => Self::Many(metas.iter().map(|&sm| mk(sm)).collect()),
        }
    }

    #[inline]
    pub(super) fn as_mut_slice(&mut self) -> &mut [PostingCursor<'a>] {
        match self {
            Self::Two(arr) => arr,
            Self::Three(arr) => arr,
            Self::Many(vec) => vec,
        }
    }
}

/// Largest quantized TF `q6` in `0..=63` for which `eval_upper(term_idf * TF_SAT_LUT[q6]) <= threshold`.
#[inline]
pub(super) fn max_noncompetitive_q6_with(
    term_idf: f32,
    threshold: f32,
    eval_upper: impl Fn(f32) -> f32,
) -> u8 {
    if threshold <= 0.0 || term_idf <= 0.0 {
        return 0;
    }
    let mut lo = 0usize;
    let mut hi = 64usize;
    while lo < hi {
        let mid = usize::midpoint(lo, hi);
        if eval_upper(term_idf * TF_SAT_LUT[mid]) <= threshold {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo.saturating_sub(1) as u8
}

/// Largest quantized TF `q6` in `0..=63` whose score `term_idf * TF_SAT_LUT[q6] <= threshold`.
#[inline]
pub(super) fn threshold_max_noncompetitive_q6(term_idf: f32, threshold: f32) -> u8 {
    max_noncompetitive_q6_with(term_idf, threshold, |s| s)
}

#[inline]
pub(super) fn push_top_k(
    heap: &mut BinaryHeap<ScoredDoc>,
    threshold: &mut f32,
    limit: usize,
    doc_id: u32,
    score: f32,
    body_pos: Option<u32>,
    all_terms_matched: bool,
) {
    if limit == 0 {
        return;
    }
    if heap.len() < limit {
        if *threshold > 0.0 && score <= *threshold {
            return;
        }
        heap.push(ScoredDoc { doc_id, score, body_pos, all_terms_matched });
        if heap.len() == limit {
            *threshold = threshold.max(heap.peek().unwrap().score);
        }
    } else {
        let mut replaced = false;
        if let Some(mut top) = heap.peek_mut() {
            if score > top.score || (score.to_bits() == top.score.to_bits() && doc_id < top.doc_id)
            {
                *top = ScoredDoc { doc_id, score, body_pos, all_terms_matched };
                replaced = true;
            }
        }
        if replaced {
            *threshold = threshold.max(heap.peek().unwrap().score);
        }
    }
}

/// Keeps a value that all threads read apart from one they write, so that writes do not slow reads.
#[repr(align(128))]
struct Apart<T>(T);

/// The best scores of segments that are searched at the same time.
pub(super) struct SharedBest {
    limit: usize,
    /// Bits of the `limit`-th best score so far, or 0. More bits mean a higher score.
    last: Apart<AtomicU32>,
    scores: Apart<Mutex<BinaryHeap<Reverse<u32>>>>,
}

impl SharedBest {
    pub(super) fn new(limit: usize) -> Self {
        Self { limit, last: Apart(AtomicU32::new(0)), scores: Apart(Mutex::new(BinaryHeap::new())) }
    }

    /// For a segment that knows it holds `limit` docs with at least this score.
    pub(super) fn raise(&self, score: f32) {
        if score > 0.0 {
            self.last.0.fetch_max(score.to_bits(), AtomicOrdering::Relaxed);
        }
    }

    fn offer(&self, score: f32) {
        let bits = score.to_bits();
        if score <= 0.0 || self.limit == 0 || bits <= self.last.0.load(AtomicOrdering::Relaxed) {
            return;
        }
        let mut scores = self.scores.0.lock();
        if scores.len() < self.limit {
            scores.push(Reverse(bits));
        } else if let Some(mut last) = scores.peek_mut() {
            if bits > last.0 {
                *last = Reverse(bits);
            }
        }
        if scores.len() == self.limit {
            if let Some(&Reverse(last)) = scores.peek() {
                self.last.0.fetch_max(last, AtomicOrdering::Relaxed);
            }
        }
    }
}

/// With fewer docs than this to look at in a segment, sharing the cutoff costs more than it saves.
const FEW_DOCS: u64 = if cfg!(test) { 1 } else { 16_384 };

/// The score a doc has to beat, from outside the segment being searched.
#[derive(Clone, Copy)]
pub(super) struct Cutoff<'a> {
    pub at_start: f32,
    pub live: Option<&'a SharedBest>,
}

impl Cutoff<'_> {
    pub(super) const NONE: Self = Self { at_start: 0.0, live: None };

    /// The same cutoff for a segment with at most this many docs to look at.
    pub(super) fn for_docs(self, docs: u64) -> Self {
        if docs < FEW_DOCS {
            Self { at_start: self.now(), live: None }
        } else {
            self
        }
    }

    /// The same cutoff for reading the lists of these words.
    pub(super) fn for_lists(self, metas: &[ScoredMeta]) -> Self {
        self.for_docs(metas.iter().map(|sm| u64::from(sm.meta.df)).sum())
    }

    /// Just under the last of the best scores, because an equal doc of another segment can rank
    /// first.
    #[inline]
    pub(super) fn now(self) -> f32 {
        self.live.map_or(self.at_start, |l| {
            let last = f32::from_bits(l.last.0.load(AtomicOrdering::Relaxed));
            self.at_start.max(just_below(last))
        })
    }

    /// Counts a doc of this segment towards the cutoff of all of them. Never offer a doc twice:
    /// the cutoff would then stand for fewer docs than were asked for.
    #[inline]
    pub(super) fn offer(self, score: f32) {
        if let Some(live) = self.live {
            live.offer(score);
        }
    }
}

/// A cutoff slightly under `score`. A score or bound that is a sum of several terms can round a few
/// steps lower than an equal one summed in another order, and must not be cut for that.
#[inline]
pub(super) fn just_below(score: f32) -> f32 {
    f32::from_bits(score.to_bits().saturating_sub(64))
}

/// The highest score that `terms` contributions with this exact sum can round to. Scores add them up
/// one by one in single precision, and each step can round up by half of `f32::EPSILON`.
#[inline]
pub(super) fn sum_bound(sum: f64, terms: usize) -> f32 {
    (sum * (terms as f64).mul_add(f64::from(f32::EPSILON), 1.0)) as f32
}

pub(super) fn drain_heap_sorted(heap: BinaryHeap<ScoredDoc>) -> Vec<ScoredDoc> {
    let mut ranked: Vec<ScoredDoc> = heap.into_vec();
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.doc_id.cmp(&b.doc_id)));
    ranked
}
