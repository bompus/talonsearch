use super::profile::count_doc_block;
use crate::checked::Checked;
use crate::clock::{Ticks, LONG};
use crate::codec::{
    bm25f_score_from_qtf, decode_block_docs, decode_block_tfs, extract_doc_positions, extract_long,
    idf, prepare_checked_positions, skip_entries_count, skip_table_bytes, BlockHeader,
    DecodedPosBlock, BLOCK_LEN, POS_LEN_MASK, POS_TAG_BODY_SINGLE, POS_TAG_MIXED_SINGLE,
    SKIP_ENTRY_BYTES, SKIP_STRIDE, STRIDE_HAS_TITLE, STRIDE_MAX_QTF_MASK, TF_SAT_LUT, TYPED,
    TYPED_LIFT,
};
use crate::dict::TermMeta;
use crate::forms::{Numbers, Typed};
use crate::memtable::L0Hit;
use crate::segment::MmapSegment;
use bitpacking::{BitPacker, BitPacker4x};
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
    /// The spellings that raise the score.
    pub(super) typed: Numbers,
}

impl ScoredMeta {
    /// Keep the original order of equally common terms when adding scores.
    pub(super) fn rarest_first(order: &mut [usize], metas: &[Self]) {
        crate::sort::stable_by(order, |&a, &b| metas[a].meta.df.cmp(&metas[b].meta.df));
    }

    pub(super) fn phrase_order(order: &mut [usize], metas: &[Self]) {
        crate::sort::unstable_by(order, |&a, &b| metas[a].meta.df.cmp(&metas[b].meta.df));
    }

    #[inline]
    pub(super) fn local(tid: u32, meta: TermMeta, seg_doc_count: u32) -> Self {
        let term_idf = idf(seg_doc_count.max(1), meta.df);
        Self::with_global_idf(tid, meta, term_idf)
    }

    #[inline]
    pub(super) fn with_global_idf(tid: u32, meta: TermMeta, global_idf: f32) -> Self {
        let max_score = meta.max_score(global_idf, 0);
        Self { tid, meta, term_idf: global_idf, max_score, typed: Numbers::NONE }
    }

    /// For a search that puts documents with these spellings first.
    pub(super) fn with_typed(mut self, typed: Numbers) -> Self {
        self.typed = typed;
        self.max_score = self.meta.max_score(self.term_idf, self.lift());
        self
    }

    /// What `TF_SAT_LUT` has to be read with to get the most that a document can score.
    pub(super) fn lift(&self) -> u8 {
        if self.typed == Numbers::NONE {
            0
        } else {
            TYPED_LIFT
        }
    }

    /// The same word in titles alone, whose lists are in `title_postings`. `None` when it is in no title.
    pub(super) fn in_titles(self, seg: &MmapSegment) -> Option<Self> {
        let meta = seg.resolve_title_meta(self.tid, self.meta)?;
        let title = Self::with_global_idf(self.tid, meta, self.term_idf);
        if !meta.is_pulsed() || matches!(self.typed, Numbers::NONE | Numbers::ALL) {
            return Some(title.with_typed(self.typed));
        }
        // The one title has no list that could say which spellings it has.
        let bp = BitPacker4x::new();
        let mut all = PostingCursor::new(&seg.postings, self);
        let doc = meta.pulsed_doc();
        let has = all.advance_to(bp, doc) == doc && all.current_packed_tf(bp) & TYPED != 0;
        Some(title.with_typed(if has { Numbers::ALL } else { Numbers::NONE }))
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
    pub(super) fn by_score(docs: &mut [Self], ticks: &Ticks<'_>) {
        ticks.stable_sort(docs, |a, b| {
            b.score.total_cmp(&a.score).then_with(|| a.doc_id.cmp(&b.doc_id))
        });
    }

    #[inline]
    pub(super) const fn unscored(doc_id: u32) -> Self {
        Self::with_score(doc_id, 1.0)
    }

    #[inline]
    pub(super) const fn with_score(doc_id: u32, score: f32) -> Self {
        Self { doc_id, score, body_pos: None, all_terms_matched: true }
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
    /// Read the hits of each segment in document order.
    pub(super) fn by_segment(order: &mut [usize], page: &[Self]) {
        crate::sort::unstable_by(order, |&a, &b| {
            (page[a].seg_idx, page[a].internal_doc).cmp(&(page[b].seg_idx, page[b].internal_doc))
        });
    }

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
    typed: Typed<'a>,
    /// As in [`ScoredMeta::lift`].
    pub(super) lift: u8,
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
    pub(super) fn new(postings: &'a Checked, sm: ScoredMeta) -> Self {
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
            let full = postings.slice(meta.postings_offset as usize, plen);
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
        let mut typed = Typed::new(postings, meta, sm.typed);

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
            pulsed_tf: if pulsed { pulsed_tf | typed.of(0, 0) } else { 0 },
            pulsed_pos,
            cached_pos_block: u32::MAX,
            shallow_idx: 0,
            shallow_off: 0,
            shallow_hdr: hdr,
            typed,
            lift: sm.lift(),
        }
    }

    /// The most that a document of the current block can score.
    #[inline]
    pub(super) fn block_max(&self) -> f32 {
        self.hdr.block_max_score(self.term_idf, self.lift)
    }

    /// The number of the current block.
    pub(super) const fn block(&self) -> u32 {
        self.block_idx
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
        self.hdr.last_doc >= target || self.walk_to(target)
    }

    /// Goes on block by block to the first one that ends at `target` or after it. A filter often begins far from where
    /// a jump lands, so this looks at nothing but the headers.
    fn walk_to(&mut self, target: u32) -> bool {
        if self.pulsed {
            return self.advance_block();
        }
        let (mut hdr, mut at, mut positions) = (self.hdr, self.block_offset, self.pos_offset);
        let first = self.block_idx;
        let mut idx = first;
        while hdr.last_doc < target {
            if idx + 1 >= self.block_count {
                self.exhausted = true;
                self.cur_doc = u32::MAX;
                return false;
            }
            positions += hdr.pos_payload_len() as u64;
            at += hdr.total_bytes(&self.postings_slice[at + hdr.header_bytes()..]);
            hdr = BlockHeader::read_from_inline(&self.postings_slice[at..], hdr.last_doc, false);
            idx += 1;
        }
        (self.hdr, self.block_offset, self.pos_offset, self.block_idx) = (hdr, at, positions, idx);
        self.docs_decoded = false;
        self.tfs_decoded = false;
        self.pos_in_block = 0;
        self.cur_doc = hdr.first_doc;
        if idx / SKIP_STRIDE != first / SKIP_STRIDE {
            self.next_skip_doc = skip_fdoc_at(self.skip_table, self.num_skips, idx);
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
            self.decode_tfs(bp);
        }
    }

    // Apart, so that what reads each document stays small enough to be inlined.
    #[inline(never)]
    fn decode_tfs(&mut self, bp: BitPacker4x) {
        if !self.docs_decoded {
            count_doc_block();
        }
        let payload = &self.postings_slice[self.block_offset + self.hdr.header_bytes()..];
        decode_block_tfs(bp, &self.hdr, payload, &mut self.tfs);
        self.typed.mark(self.block_idx, &mut self.tfs);
        self.tfs_decoded = true;
    }

    /// About how many documents the list has.
    pub(super) const fn documents(&self) -> u32 {
        self.block_count.saturating_mul(BLOCK_LEN as u32)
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
        positions: &Checked,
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
            prepare_checked_positions(
                positions,
                self.pos_offset,
                self.hdr.pos_byte_len,
                self.hdr.count(),
                pos_cache,
            );
            self.cached_pos_block = self.block_idx;
        }
        pos_cache.places(self.pos_in_block).len() as u32
    }

    #[expect(clippy::inline_always, reason = "its callers are the hot loops of the scorers")]
    #[inline(always)]
    pub(super) fn current_positions(
        &mut self,
        bp: BitPacker4x,
        positions: &Checked,
        pos_cache: &mut DecodedPosBlock,
        out: &mut Vec<u32>,
        ticks: &Ticks<'_>,
    ) {
        if self.pulsed {
            out.clear();
            out.push(self.pulsed_pos);
            return;
        }
        if self.cached_pos_block != self.block_idx {
            prepare_checked_positions(
                positions,
                self.pos_offset,
                self.hdr.pos_byte_len,
                self.hdr.count(),
                pos_cache,
            );
            self.cached_pos_block = self.block_idx;
        }
        if pos_cache.total_positions > LONG {
            extract_long(bp, positions.raw(), pos_cache, self.pos_in_block, out, ticks);
        } else {
            extract_doc_positions(bp, positions.raw(), pos_cache, self.pos_in_block, out);
        }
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
            if self.hdr.has_title() && self.hdr.max_qtf() > min_q6 {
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
    /// `(qtf >> 3) > min_q6`, skipping non-competitive strides, blocks, and slots without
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
                if (qtf & 2) != 0 && ((qtf % TYPED) >> 3) > min_q {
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
            return (self.block_max(), self.hdr.last_doc);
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
        (self.shallow_hdr.block_max_score(self.term_idf, self.lift), self.shallow_hdr.last_doc)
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
        Some((self.hdr.first_doc, self.hdr.last_doc, self.block_max(), self.hdr.has_title()))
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
        postings: &'a Checked,
        metas: &[ScoredMeta],
        bounds: Option<(u32, u32)>,
        bp: BitPacker4x,
    ) -> Self {
        let mk = |sm: ScoredMeta| {
            let mut c = PostingCursor::new(postings, sm);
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

/// Largest quantized TF `q6` in `0..=63` for which `eval_upper(term_idf * TF_SAT_LUT[q6 | lift]) <= threshold`.
#[inline]
pub(super) fn max_noncompetitive_q6_with(
    term_idf: f32,
    lift: u8,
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
        if eval_upper(term_idf * TF_SAT_LUT[mid | usize::from(lift)]) <= threshold {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo.saturating_sub(1) as u8
}

/// Largest quantized TF `q6` in `0..=63` whose score `term_idf * TF_SAT_LUT[q6 | lift] <= threshold`.
#[inline]
pub(super) fn threshold_max_noncompetitive_q6(term_idf: f32, lift: u8, threshold: f32) -> u8 {
    max_noncompetitive_q6_with(term_idf, lift, threshold, |s| s)
}

/// A document in a [`TopK`].
#[derive(Clone, Copy)]
pub(super) struct Kept {
    /// A lower number is a better place: the score with its bits turned, and then the document. One number
    /// is one comparison, and has no branches to guess.
    place: u64,
    body_pos: Option<u32>,
    all_terms_matched: bool,
}

impl Kept {
    #[inline]
    fn place(score: f32, doc_id: u32) -> u64 {
        u64::from(!rising(score.to_bits())) << 32 | u64::from(doc_id)
    }

    #[inline]
    fn score(place: u64) -> f32 {
        f32::from_bits(rising(!(place >> 32) as u32 ^ (1 << 31)) ^ (1 << 31))
    }
}

impl PartialEq for Kept {
    fn eq(&self, other: &Self) -> bool {
        self.place == other.place
    }
}
impl Eq for Kept {}

impl Ord for Kept {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.place.cmp(&other.place)
    }
}
impl PartialOrd for Kept {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The bits of a score so that they rise with it, as `f32::total_cmp` orders them.
#[inline]
fn rising(bits: u32) -> u32 {
    bits ^ (((bits as i32 >> 31) as u32) >> 1) ^ (1 << 31)
}

/// The best documents of a search so far.
pub(super) struct TopK {
    docs: Docs,
    len: usize,
    /// The place of the last one.
    last: u64,
}

enum Docs {
    /// In order. What a short page keeps moves few others.
    Few(Vec<Kept>),
    /// The last one on top.
    Many(BinaryHeap<Kept>),
}

impl TopK {
    pub(super) fn new(limit: usize) -> Self {
        // Bound initial reservation so unlimited scored queries do not pre-allocate a
        // corpus-sized heap per segment when few documents match.
        const INITIAL_MANY_CAPACITY: usize = 4_096;
        let docs = if limit <= 64 {
            Docs::Few(Vec::with_capacity(limit))
        } else {
            Docs::Many(BinaryHeap::with_capacity(limit.min(INITIAL_MANY_CAPACITY)))
        };
        Self { docs, len: 0, last: 0 }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    /// Adds `doc`, in place of the last one when there are `limit` already.
    fn put(&mut self, doc: Kept, limit: usize) {
        let is_full = self.len >= limit;
        self.len += usize::from(!is_full);
        let last = match &mut self.docs {
            Docs::Few(docs) => {
                if !is_full {
                    docs.push(doc);
                }
                let mut at = docs.len() - 1;
                while at > 0 && docs[at - 1].place > doc.place {
                    docs[at] = docs[at - 1];
                    at -= 1;
                }
                docs[at] = doc;
                docs.last()
            }
            Docs::Many(docs) => {
                if !is_full {
                    docs.push(doc);
                } else if let Some(mut last) = docs.peek_mut() {
                    *last = doc;
                }
                docs.peek()
            }
        };
        self.last = last.map_or(0, |last| last.place);
    }

    pub(super) fn clear(&mut self) {
        self.len = 0;
        match &mut self.docs {
            Docs::Few(docs) => docs.clear(),
            Docs::Many(docs) => docs.clear(),
        }
    }

    pub(super) fn into_sorted(self, ticks: &Ticks<'_>) -> Vec<ScoredDoc> {
        match self.docs {
            Docs::Few(docs) => docs
                .into_iter()
                .map(|d| ScoredDoc {
                    doc_id: d.place as u32,
                    score: Kept::score(d.place),
                    body_pos: d.body_pos,
                    all_terms_matched: d.all_terms_matched,
                })
                .collect(),
            Docs::Many(docs) => into_sorted_many(docs, ticks),
        }
    }
}

#[cold]
#[inline(never)]
fn into_sorted_many(docs: BinaryHeap<Kept>, ticks: &Ticks<'_>) -> Vec<ScoredDoc> {
    // Faster than to take one after the other off the heap.
    let mut docs = docs.into_vec();
    ticks.sort(&mut docs, Ord::cmp);
    let doc = |d: Kept| ScoredDoc {
        doc_id: d.place as u32,
        score: Kept::score(d.place),
        body_pos: d.body_pos,
        all_terms_matched: d.all_terms_matched,
    };
    if docs.len() > crate::clock::LONG {
        let mut out = Vec::with_capacity(docs.len());
        for (i, d) in docs.into_iter().enumerate() {
            ticks.turn(i);
            out.push(doc(d));
        }
        out
    } else {
        docs.into_iter().map(doc).collect()
    }
}

/// Keeps a document when it is one of the best `limit`. Most are not, which takes one look at the last.
#[inline]
pub(super) fn push_top_k(
    best: &mut TopK,
    threshold: &mut f32,
    limit: usize,
    doc_id: u32,
    score: f32,
    body_pos: Option<u32>,
    all_terms_matched: bool,
) {
    let place = Kept::place(score, doc_id);
    let is_kept = if best.len() < limit {
        *threshold <= 0.0 || score > *threshold
    } else {
        place < best.last
    };
    if is_kept {
        keep_top_k(best, threshold, limit, Kept { place, body_pos, all_terms_matched });
    }
}

#[inline(never)]
fn keep_top_k(best: &mut TopK, threshold: &mut f32, limit: usize, doc: Kept) {
    best.put(doc, limit);
    if best.len() == limit {
        *threshold = threshold.max(Kept::score(best.last));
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
///
/// Packs the grouped cap / bounded-reader state into the 4-byte padding next to `at_start` so
/// `Cutoff` stays 24 bytes (3 machine words) on all ungrouped hot paths.
#[derive(Clone, Copy)]
pub(super) struct Cutoff<'a> {
    pub at_start: f32,
    /// `UNBOUNDED`: ungrouped (uncapped, unbounded readers).
    /// `BOUNDED_UNCAPPED`: bounded wide-list readers only (grouped disjunctive facets; uncapped).
    /// `0..BOUNDED_UNCAPPED`: grouped candidate cap (bounded readers + max matches in segment).
    pub(super) cap: u32,
    pub live: Option<&'a SharedBest>,
    /// Every loop of a scorer asks for the score to beat, or ticks itself.
    pub ticks: &'a Ticks<'a>,
}

impl<'a> Cutoff<'a> {
    const UNBOUNDED: u32 = u32::MAX;
    const BOUNDED_UNCAPPED: u32 = u32::MAX - 1;

    /// Ungrouped cutoff (uncapped, unbounded readers).
    #[inline]
    pub(super) const fn new(
        at_start: f32,
        live: Option<&'a SharedBest>,
        ticks: &'a Ticks<'a>,
    ) -> Self {
        Self { at_start, cap: Self::UNBOUNDED, live, ticks }
    }

    /// Cutoff with optional `bounded_readers` and no candidate cap (used by ungrouped serial
    /// searches and grouped disjunctive facet sibling passes).
    #[inline]
    pub(super) const fn with_bounded(
        at_start: f32,
        bounded_readers: bool,
        ticks: &'a Ticks<'a>,
    ) -> Self {
        let cap = if bounded_readers { Self::BOUNDED_UNCAPPED } else { Self::UNBOUNDED };
        Self { at_start, cap, live: None, ticks }
    }

    /// Grouped cutoff enforcing both bounded readers and a maximum match count of `max_matches`.
    #[inline]
    pub(super) const fn capped(ticks: &'a Ticks<'a>, max_matches: u64) -> Self {
        let cap = if max_matches >= Self::BOUNDED_UNCAPPED as u64 {
            Self::BOUNDED_UNCAPPED - 1
        } else {
            max_matches as u32
        };
        Self { at_start: 0.0, cap, live: None, ticks }
    }

    /// Maximum matches a grouped search may collect in this segment (`u64::MAX` when uncapped).
    #[inline]
    pub(super) const fn max_matches(self) -> u64 {
        if self.cap >= Self::BOUNDED_UNCAPPED {
            u64::MAX
        } else {
            self.cap as u64
        }
    }

    /// Whether wide-list posting readers must stay within `GROUPED_READER_BATCH`.
    #[inline]
    pub(super) const fn bounded_readers(self) -> bool {
        self.cap != Self::UNBOUNDED
    }

    /// With no score to beat.
    pub(super) const fn open(self) -> Self {
        Self { at_start: 0.0, cap: self.cap, live: None, ticks: self.ticks }
    }

    /// The same cutoff for a segment with at most this many docs to look at.
    pub(super) fn for_docs(self, docs: u64) -> Self {
        if docs < FEW_DOCS {
            Self { at_start: self.score(), cap: self.cap, live: None, ticks: self.ticks }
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
        self.ticks.tick(1);
        self.score()
    }

    /// The same for a loop that ticks itself.
    #[inline]
    pub(super) fn score(self) -> f32 {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_holds_the_score_and_the_document_in_their_order() {
        let tiny = f32::from_bits(1);
        let mut scores = vec![0.0, tiny, f32::from_bits(2), f32::MIN_POSITIVE, 0.1, 1.0, f32::MAX];
        scores.extend([1.0f32.next_up(), 1.0f32.next_down(), f32::INFINITY, f32::NAN]);
        scores.extend(scores.clone().iter().map(|score| -score));
        let kept = |&score: &f32| {
            [0, 1, 77, u32::MAX - 1, u32::MAX].map(|doc| (score, doc, Kept::place(score, doc)))
        };
        let all: Vec<_> = scores.iter().flat_map(kept).collect();
        for &(score, doc, place) in &all {
            assert_eq!((Kept::score(place).to_bits(), place as u32), (score.to_bits(), doc));
            for &(other, other_doc, other_place) in &all {
                let want = other.total_cmp(&score).then(doc.cmp(&other_doc));
                assert_eq!(place.cmp(&other_place), want, "{score} {doc}, {other} {other_doc}");
            }
        }
    }

    /// Many equal scores, for a page that is kept in order and for one that is kept as a heap.
    #[test]
    fn the_best_documents_are_those_of_a_sorted_list() {
        for limit in [0, 1, 2, 10, 63, 64, 65, 200] {
            for docs in [0, 1, limit as u32, limit as u32 + 1, 1000] {
                let (mut best, mut threshold) = (TopK::new(limit), 0.0);
                let scores = |doc: u32| (doc.wrapping_mul(0x9E37_79B9) >> 27) as f32 / 8.0;
                let mut want = Vec::new();
                for doc in 0..docs {
                    let score = scores(doc) + 0.125;
                    push_top_k(&mut best, &mut threshold, limit, doc, score, Some(doc), true);
                    want.push((score, doc));
                }
                want.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
                want.truncate(limit);
                assert_eq!(best.len(), want.len());
                let clock = crate::clock::Clock::new(None, None);
                let ticks = Ticks::new(&clock);
                let found = best.into_sorted(&ticks).into_iter().map(|d| (d.score, d.doc_id));
                assert_eq!(found.collect::<Vec<_>>(), want, "{limit} of {docs}");
            }
        }
    }
}
