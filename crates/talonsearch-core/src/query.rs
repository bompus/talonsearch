use crate::analyzer::{
    damerau_levenshtein_bounded, highlight_snippet_at_pos, highlight_snippet_opt, Analyzer,
};
use crate::codec::{
    bm25f_score_from_qtf, decode_block_docs, decode_block_tfs, extract_doc_positions, idf,
    prepare_block_positions, skip_entries_count, skip_table_bytes, BlockHeader, DecodedPosBlock,
    BLOCK_LEN, SKIP_ENTRY_BYTES, SKIP_STRIDE, STRIDE_HAS_TITLE, STRIDE_HAS_TITLE_CODE,
    STRIDE_MAX_QTF_MASK, TF_SAT_LUT,
};
use crate::dict::{pack_gram_key, FrontCodedBlockCache, InfixDict, TermMeta};
use crate::doc::{
    FacetCounts, FieldMask, FilterSpec, QueryKind, SearchHit, SearchRequest, SearchResponse,
};
use crate::memtable::{
    best_weighted_proximity_masked, has_pair_at_delta, match_exact_phrase, L0Memtable,
};
use crate::schema::IndexSchema;
use crate::segment::{CachedFilter, MmapSegment, SegmentTombstones};
use bitpacking::{BitPacker, BitPacker4x};
use roaring::RoaringBitmap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;

struct PosScratchPool {
    caches: [DecodedPosBlock; 4],
    vecs: [Vec<u32>; 4],
}

impl PosScratchPool {
    fn new() -> Self {
        Self {
            caches: std::array::from_fn(|_| DecodedPosBlock::default()),
            vecs: std::array::from_fn(|_| Vec::with_capacity(16)),
        }
    }
}

thread_local! {
    static POS_SCRATCH: RefCell<PosScratchPool> = RefCell::new(PosScratchPool::new());
}

#[derive(Debug, Clone, Copy)]
struct ScoredMeta {
    meta: TermMeta,
    term_idf: f32,
    max_score: f32,
}

impl ScoredMeta {
    #[inline]
    fn local(meta: TermMeta, seg_doc_count: u32) -> Self {
        Self { meta, term_idf: idf(seg_doc_count.max(1), meta.df), max_score: meta.max_score }
    }

    #[inline]
    fn with_global_idf(meta: TermMeta, seg_doc_count: u32, global_idf: f32) -> Self {
        let local_idf = idf(seg_doc_count.max(1), meta.df);
        let max_score = if local_idf > 0.0 {
            meta.max_score * (global_idf / local_idf)
        } else {
            meta.max_score
        };
        Self { meta, term_idf: global_idf, max_score }
    }
}

#[derive(Debug, Clone, Copy)]
struct ScoredDoc {
    doc_id: u32,
    score: f32,
    body_pos: Option<u32>,
    all_terms_matched: bool,
    /// Bitwise AND of matched terms' `(in_title << 1) | in_title_code` flags (0..=3).
    field_flags: u8,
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

struct InternalHit {
    ext_id: u64,
    score: f32,
    /// `usize::MAX` for L0 hits; otherwise index into `segments`.
    seg_idx: usize,
    internal_doc: u32,
    body_pos: Option<u32>,
}

struct PostingCursor<'a> {
    postings_slice: &'a [u8],
    skip_table: &'a [u8],
    stride_meta: &'a [u8],
    num_skips: usize,
    next_skip_doc: u32,
    shallow_next_skip_doc: u32,
    term_idf: f32,
    term_max_score: f32,
    block_count: u32,
    block_idx: u32,
    block_offset: usize,
    base_pos_offset: u64,
    pos_offset: u64,
    hdr: BlockHeader,
    docs: [u32; BLOCK_LEN],
    tfs: [u32; BLOCK_LEN],
    docs_decoded: bool,
    tfs_decoded: bool,
    pos_in_block: usize,
    cur_doc: u32,
    exhausted: bool,
    pulsed: bool,
    pulsed_tf: u32,
    pulsed_pos: u32,
    cached_pos_block: u32,
    shallow_idx: u32,
    shallow_off: usize,
    shallow_hdr: BlockHeader,
}

#[inline]
fn skip_fdoc_at(skip_table: &[u8], num_skips: usize, blk_idx: u32) -> u32 {
    let next_slot = (blk_idx / SKIP_STRIDE) as usize;
    if next_slot >= num_skips {
        return u32::MAX;
    }
    let off = next_slot * SKIP_ENTRY_BYTES;
    u32::from_le_bytes(skip_table[off + 4..off + 8].try_into().unwrap())
}

impl<'a> PostingCursor<'a> {
    fn new(postings_mmap: &'a [u8], sm: ScoredMeta) -> Self {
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
            let full = &postings_mmap[meta.postings_offset as usize
                ..meta.postings_offset as usize + meta.postings_len as usize];
            let sbytes = skip_table_bytes(meta.block_count);
            let split = full.len().saturating_sub(sbytes);
            let slice = &full[..split];
            let n_skips = skip_entries_count(meta.block_count);
            let skips = &full[split..split + n_skips * SKIP_ENTRY_BYTES];
            let smeta = &full[split + n_skips * SKIP_ENTRY_BYTES..];
            let ex = meta.block_count == 0;
            let h = if ex {
                BlockHeader { first_doc: u32::MAX, last_doc: u32::MAX, ..BlockHeader::default() }
            } else {
                BlockHeader::read_from(slice, 0, true)
            };
            let cd = if ex { u32::MAX } else { h.first_doc };
            (slice, skips, smeta, meta.block_count, meta.positions_offset, h, cd, ex, false, 0, 0)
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
    fn seek_block(&mut self, target: u32) -> bool {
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
            let payload = &self.postings_slice[self.block_offset + self.hdr.header_bytes()..];
            decode_block_docs(bp, &self.hdr, payload, &mut self.docs);
            self.docs_decoded = true;
        }
    }

    #[inline]
    fn ensure_tfs(&mut self, bp: BitPacker4x) {
        if !self.tfs_decoded && !self.exhausted && !self.pulsed {
            let payload = &self.postings_slice[self.block_offset + self.hdr.header_bytes()..];
            decode_block_tfs(bp, &self.hdr, payload, &mut self.tfs);
            self.tfs_decoded = true;
        }
    }

    #[inline]
    fn current_doc(&self) -> u32 {
        self.cur_doc
    }

    #[inline]
    fn current_packed_tf(&mut self, bp: BitPacker4x) -> u32 {
        if self.pulsed {
            return self.pulsed_tf;
        }
        self.ensure_tfs(bp);
        self.tfs[self.pos_in_block]
    }

    #[inline]
    fn current_score(&mut self, bp: BitPacker4x) -> f32 {
        let qtf = self.current_packed_tf(bp);
        bm25f_score_from_qtf(self.term_idf, qtf)
    }

    #[inline]
    fn current_positions(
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
    fn advance_block(&mut self) -> bool {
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
    fn advance_to_title_block(&mut self, min_q6: u8) -> bool {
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
    fn advance_to_next_title_doc(&mut self, bp: BitPacker4x, min_q6: u8) -> u32 {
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

    #[inline]
    fn next_doc(&mut self, bp: BitPacker4x) -> u32 {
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

    #[inline]
    fn advance_to(&mut self, bp: BitPacker4x, target: u32) -> u32 {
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
    fn shallow_seek_block_max(&mut self, target_doc: u32) -> (f32, u32) {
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

    #[inline]
    fn shallow_seek_block_phrase(&mut self, target_doc: u32) -> Option<(u32, u32, f32, bool)> {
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

/// Smallest-bitmap-first filter intersection (cached per segment in `resolve_filter_cached`).
pub fn build_filter_bitmap<'a>(
    seg: &'a MmapSegment,
    filter: &FilterSpec,
) -> Option<Cow<'a, RoaringBitmap>> {
    if filter.is_empty() {
        return None;
    }
    let mut borrowed: Vec<&'a RoaringBitmap> = Vec::with_capacity(4);
    if let Some(t) = filter.tenant_id {
        match seg.tenants.get(&t) {
            Some(bm) => borrowed.push(bm),
            None => return Some(Cow::Owned(RoaringBitmap::new())),
        }
    }
    if let Some(ref s) = filter.status {
        match seg.statuses.get(s) {
            Some(bm) => borrowed.push(bm),
            None => return Some(Cow::Owned(RoaringBitmap::new())),
        }
    }
    if let Some(ref c) = filter.category {
        match seg.categories.get(c) {
            Some(bm) => borrowed.push(bm),
            None => return Some(Cow::Owned(RoaringBitmap::new())),
        }
    }

    let mut has_year = filter.year_min.is_some() || filter.year_max.is_some();
    let ymin = filter.year_min.unwrap_or(0);
    let ymax = filter.year_max.unwrap_or(u32::MAX);
    if has_year && ymin > ymax {
        return Some(Cow::Owned(RoaringBitmap::new()));
    }
    if has_year && ymin == ymax {
        match seg.years.get(&ymin) {
            Some(bm) => borrowed.push(bm),
            None => return Some(Cow::Owned(RoaringBitmap::new())),
        }
        has_year = false;
    }

    if borrowed.is_empty() {
        if !has_year {
            return None;
        }
        let mut acc = RoaringBitmap::new();
        for (&y, bm) in &seg.years {
            if y >= ymin && y <= ymax {
                acc |= bm;
            }
        }
        return Some(Cow::Owned(acc));
    }

    if !has_year && borrowed.len() == 1 {
        return Some(Cow::Borrowed(borrowed[0]));
    }

    borrowed.sort_unstable_by_key(|bm| bm.len());
    let mut acc = borrowed[0].clone();
    for bm in &borrowed[1..] {
        acc &= *bm;
        if acc.is_empty() {
            return Some(Cow::Owned(acc));
        }
    }

    if has_year {
        let mut inc_cnt = 0usize;
        let mut exc_cnt = 0usize;
        for &y in seg.years.keys() {
            if y >= ymin && y <= ymax {
                inc_cnt += 1;
            } else {
                exc_cnt += 1;
            }
        }
        if inc_cnt == 0 {
            acc.clear();
        } else if exc_cnt <= inc_cnt {
            for (&y, bm) in &seg.years {
                if y < ymin || y > ymax {
                    acc -= bm;
                }
            }
        } else {
            let mut filtered = RoaringBitmap::new();
            for (&y, bm) in &seg.years {
                if y >= ymin && y <= ymax {
                    filtered |= &acc & bm;
                }
            }
            acc = filtered;
        }
    }
    Some(Cow::Owned(acc))
}

/// Resolves a filter via the segment's byte-bounded FIFO cache. Contiguous ACL filters store only
/// an 8-byte `CachedFilter::Range(lo, hi)` (zero bitmap retention).
fn resolve_filter_cached(seg: &MmapSegment, filter: &FilterSpec) -> Option<CachedFilter> {
    if filter.is_empty() {
        return None;
    }
    if let Some(hit) = seg.get_cached_filter(filter) {
        return Some(hit);
    }
    let bm = build_filter_bitmap(seg, filter)?;
    let entry = if bm.is_empty() {
        CachedFilter::Empty
    } else if let (Some(lo), Some(hi)) = (bm.min(), bm.max()) {
        if u64::from(hi - lo) + 1 == bm.len() {
            CachedFilter::Range(lo, hi)
        } else {
            CachedFilter::Bitmap(Arc::new(bm.into_owned()))
        }
    } else {
        CachedFilter::Empty
    };
    seg.put_cached_filter(filter.clone(), entry.clone());
    Some(entry)
}

#[inline]
fn filter_doc_bounds(
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    if let Some(r) = filter_range {
        return Some(r);
    }
    filter_bm.and_then(|bm| Some((bm.min()?, bm.max()?)))
}

#[inline]
fn doc_passes_filter(
    doc: u32,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    has_tombstones: bool,
    tombstones: &SegmentTombstones,
) -> bool {
    if let Some((lo, hi)) = filter_range {
        if doc < lo || doc > hi {
            return false;
        }
    } else if let Some(bm) = filter_bm {
        if !bm.contains(doc) {
            return false;
        }
    }
    !has_tombstones || !tombstones.contains(doc)
}

/// Computes a tie-safe lower bound (1 ULP below the `k`-th highest score) across hits collected
/// from earlier segments, or `0.0` until at least `k` hits exist. Exact score ties stay strictly
/// above this bound so cross-segment `ext_id ASC` tie-breaking remains identical.
#[inline]
fn cross_segment_threshold(all_hits: &[InternalHit], k: usize) -> f32 {
    if k == 0 || all_hits.len() < k {
        return 0.0;
    }
    let mut scores: Vec<f32> = all_hits.iter().map(|h| h.score).collect();
    let idx = k - 1;
    scores.select_nth_unstable_by(idx, |a, b| b.total_cmp(a));
    let kth = scores[idx];
    if kth > 0.0 {
        f32::from_bits(kth.to_bits().saturating_sub(1))
    } else {
        0.0
    }
}

/// Computes global IDF for a stem across all segments and L0 so multi-segment scores stay
/// identical before and after flushes or compaction.
fn global_idf_for_stem(
    segments: &[Arc<MmapSegment>],
    l0: &L0Memtable,
    total_corpus_docs: u32,
    stem: &str,
) -> f32 {
    let mut gdf = l0.term_df(stem);
    for seg in segments {
        if let Some((_, m)) = seg.dict.lookup_term(stem) {
            gdf = gdf.saturating_add(m.df);
        }
    }
    let n = total_corpus_docs.max(1);
    idf(n, gdf.min(n).max(1))
}

pub fn execute_search_multi(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    schema: &IndexSchema,
    req: &SearchRequest,
) -> SearchResponse {
    if segments.is_empty() {
        return SearchResponse { hits: Vec::new(), total_hits: 0, facets: None };
    }
    let limit = req.effective_limit();
    let offset = req.effective_offset();
    let fetch_limit = limit.saturating_add(offset);
    let l0_empty = l0.is_empty();
    let single_clean = segments.len() == 1 && l0_empty;

    // Zero-allocation fast path for the hottest query shape: 1 segment, empty L0, 1 term, no
    // synonyms/highlights/docs/offset (Q1/Q2/Q6/Q7). Everything else runs through the unified
    // orchestrator below, skipping global IDF & dedup whenever `single_clean` holds.
    if single_clean && !req.include_docs && offset == 0 && schema.synonyms.is_empty() {
        if let QueryKind::Terms { terms, require_all, field_mask, highlight_body: false } =
            &req.query
        {
            if terms.len() == 1 {
                return execute_single_term_fast(
                    &segments[0],
                    &tombstones[0],
                    schema,
                    req,
                    terms[0].as_str(),
                    *require_all,
                    *field_mask,
                    limit,
                );
            }
        }
    }

    let total_corpus_docs = segments
        .iter()
        .zip(tombstones)
        .map(|(s, ts)| s.meta.doc_count.saturating_sub(ts.len() as u32))
        .sum::<u32>()
        .saturating_add(l0.len() as u32)
        .max(1);

    let bp = BitPacker4x::new();
    let analyzer = Analyzer::new(schema.stemmer);
    let mut all_hits: Vec<InternalHit> = Vec::with_capacity(fetch_limit * segments.len().min(4));
    let mut total_hits = 0u64;
    let mut merged_facets: Option<FacetCounts> = None;

    let (highlight_stems, highlight_is_phrase, want_highlight) = match &req.query {
        QueryKind::Terms { terms, require_all, field_mask, highlight_body } => {
            let mut groups: Vec<Vec<String>> = Vec::with_capacity(terms.len());
            let mut flat_stems: Vec<String> = Vec::with_capacity(terms.len());
            let mut has_syn = false;
            for t in terms {
                let lower = t.to_lowercase();
                if schema.synonyms.is_empty() {
                    let st = analyzer.stem_lower(&lower).into_owned();
                    if !flat_stems.contains(&st) {
                        flat_stems.push(st.clone());
                    }
                    groups.push(vec![st]);
                } else {
                    let expanded = schema.expand_synonyms(&lower);
                    if expanded.len() > 1 {
                        has_syn = true;
                    }
                    let mut g = Vec::with_capacity(expanded.len());
                    for e in expanded {
                        let st = analyzer.stem_lower(&e).into_owned();
                        if !g.contains(&st) {
                            g.push(st.clone());
                        }
                        if !flat_stems.contains(&st) {
                            flat_stems.push(st);
                        }
                    }
                    groups.push(g);
                }
            }
            let global_idfs: Vec<f32> = if single_clean {
                Vec::new()
            } else {
                flat_stems
                    .iter()
                    .map(|st| global_idf_for_stem(segments, l0, total_corpus_docs, st))
                    .collect()
            };

            for (seg_idx, (seg, ts)) in segments.iter().zip(tombstones).enumerate() {
                if seg.meta.doc_count == 0 {
                    continue;
                }
                let resolved = resolve_filter_cached(seg, &req.filter);
                if matches!(resolved, Some(CachedFilter::Empty)) {
                    continue;
                }
                let filter_bm = match &resolved {
                    Some(CachedFilter::Bitmap(bm)) => Some(bm.as_ref()),
                    _ => None,
                };
                let filter_range = match &resolved {
                    Some(CachedFilter::Range(lo, hi)) => Some((*lo, *hi)),
                    _ => None,
                };
                let mut facet_bm: Option<RoaringBitmap> = None;
                let (scored, seg_total) = if *require_all && has_syn && groups.len() >= 2 {
                    let local_idfs: Vec<f32>;
                    let idfs = if single_clean {
                        local_idfs = flat_stems
                            .iter()
                            .map(|st| {
                                let df = seg.dict.lookup_term(st).map_or(1, |(_, m)| m.df);
                                idf(seg.meta.doc_count.max(1), df)
                            })
                            .collect();
                        &local_idfs
                    } else {
                        &global_idfs
                    };
                    search_l1_synonym_and(
                        seg,
                        bp,
                        &groups,
                        &flat_stems,
                        idfs,
                        *field_mask,
                        filter_bm,
                        filter_range,
                        ts,
                        fetch_limit,
                        req.need_facets.then_some(&mut facet_bm),
                    )
                } else {
                    let mut metas = Vec::with_capacity(flat_stems.len());
                    for (idx, st) in flat_stems.iter().enumerate() {
                        if let Some((_, m)) = seg.dict.lookup_term(st) {
                            let sm = if single_clean {
                                ScoredMeta::local(m, seg.meta.doc_count)
                            } else {
                                ScoredMeta::with_global_idf(m, seg.meta.doc_count, global_idfs[idx])
                            };
                            metas.push(sm);
                        } else if *require_all && !has_syn {
                            metas.clear();
                            break;
                        }
                    }
                    if metas.is_empty() {
                        (Vec::new(), 0)
                    } else {
                        let seg_threshold =
                            if seg_idx > 0 && !req.need_exact_total && !req.need_facets {
                                cross_segment_threshold(&all_hits, fetch_limit)
                            } else {
                                0.0
                            };
                        search_l1_metas_scored(
                            seg,
                            bp,
                            &metas,
                            *require_all && !has_syn,
                            *field_mask,
                            filter_bm,
                            filter_range,
                            ts,
                            fetch_limit,
                            seg_threshold,
                            req.need_exact_total,
                            req.enable_proximity_boost && !has_syn,
                            req.need_facets.then_some(&mut facet_bm),
                        )
                    }
                };
                total_hits += seg_total;
                for sd in scored {
                    all_hits.push(InternalHit {
                        ext_id: seg.external_id(sd.doc_id),
                        score: sd.score,
                        seg_idx,
                        internal_doc: sd.doc_id,
                        body_pos: sd.body_pos,
                    });
                }
                if let Some(bm) = facet_bm {
                    let fc = compute_facets(seg, &bm, &req.filter);
                    merge_into_opt_facets(&mut merged_facets, fc);
                }
            }

            if !l0_empty && !flat_stems.is_empty() {
                let mut l0_fc = req.need_facets.then(FacetCounts::default);
                let (l0_hits, l0_total) = l0.search_terms(
                    &flat_stems,
                    Some(&global_idfs),
                    *require_all && !has_syn,
                    *field_mask,
                    &req.filter,
                    total_corpus_docs,
                    fetch_limit,
                    l0_fc.as_mut(),
                );
                total_hits += l0_total;
                for (ext_id, score) in l0_hits {
                    all_hits.push(InternalHit {
                        ext_id,
                        score,
                        seg_idx: usize::MAX,
                        internal_doc: 0,
                        body_pos: None,
                    });
                }
                if let Some(fc) = l0_fc {
                    merge_into_opt_facets(&mut merged_facets, fc);
                }
            }
            (flat_stems, false, *highlight_body)
        }

        QueryKind::Phrase { terms, highlight_body } => {
            let stems: Vec<String> = terms.iter().map(|t| analyzer.stem_owned(t)).collect();
            let global_idfs: Option<Vec<f32>> = if single_clean {
                None
            } else {
                Some(
                    stems
                        .iter()
                        .map(|st| global_idf_for_stem(segments, l0, total_corpus_docs, st))
                        .collect(),
                )
            };

            if !stems.is_empty() {
                for (seg_idx, (seg, ts)) in segments.iter().zip(tombstones).enumerate() {
                    if seg.meta.doc_count == 0 {
                        continue;
                    }
                    let resolved = resolve_filter_cached(seg, &req.filter);
                    if matches!(resolved, Some(CachedFilter::Empty)) {
                        continue;
                    }
                    let filter_bm = match &resolved {
                        Some(CachedFilter::Bitmap(bm)) => Some(bm.as_ref()),
                        _ => None,
                    };
                    let filter_range = match &resolved {
                        Some(CachedFilter::Range(lo, hi)) => Some((*lo, *hi)),
                        _ => None,
                    };
                    let mut facet_bm: Option<RoaringBitmap> = None;
                    let seg_threshold = if seg_idx > 0 && !req.need_exact_total && !req.need_facets
                    {
                        cross_segment_threshold(&all_hits, fetch_limit)
                    } else {
                        0.0
                    };
                    let (scored, seg_total) = search_l1_phrase_scored(
                        seg,
                        bp,
                        &stems,
                        global_idfs.as_deref(),
                        filter_bm,
                        filter_range,
                        ts,
                        fetch_limit,
                        seg_threshold,
                        req.need_exact_total,
                        req.need_facets.then_some(&mut facet_bm),
                    );
                    total_hits += seg_total;
                    for sd in scored {
                        all_hits.push(InternalHit {
                            ext_id: seg.external_id(sd.doc_id),
                            score: sd.score,
                            seg_idx,
                            internal_doc: sd.doc_id,
                            body_pos: sd.body_pos,
                        });
                    }
                    if let Some(bm) = facet_bm {
                        merge_into_opt_facets(
                            &mut merged_facets,
                            compute_facets(seg, &bm, &req.filter),
                        );
                    }
                }

                if !l0_empty {
                    let mut l0_fc = req.need_facets.then(FacetCounts::default);
                    let (l0_hits, l0_total) = l0.search_phrase(
                        &stems,
                        global_idfs.as_deref(),
                        &req.filter,
                        total_corpus_docs,
                        fetch_limit,
                        l0_fc.as_mut(),
                    );
                    total_hits += l0_total;
                    for (ext_id, score, body_pos) in l0_hits {
                        all_hits.push(InternalHit {
                            ext_id,
                            score,
                            seg_idx: usize::MAX,
                            internal_doc: 0,
                            body_pos,
                        });
                    }
                    if let Some(fc) = l0_fc {
                        merge_into_opt_facets(&mut merged_facets, fc);
                    }
                }
            }
            (stems, true, *highlight_body)
        }

        QueryKind::Infix { needle, field_mask } => {
            let lower = needle.to_lowercase();
            execute_expanded_multi(
                segments,
                tombstones,
                l0,
                bp,
                *field_mask,
                &req.filter,
                fetch_limit,
                total_corpus_docs,
                req.need_exact_total,
                req.need_facets,
                |seg| resolve_infix_tids(seg, &lower, *field_mask),
                |l0_ref, out| l0_ref.collect_infix_stems(&lower, *field_mask, out),
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
            );
            (Vec::new(), false, false)
        }

        QueryKind::Fuzzy { term, max_dist } => {
            let lower = term.to_lowercase();
            execute_expanded_multi(
                segments,
                tombstones,
                l0,
                bp,
                FieldMask::All,
                &req.filter,
                fetch_limit,
                total_corpus_docs,
                req.need_exact_total,
                req.need_facets,
                |seg| resolve_fuzzy_tids(seg, analyzer, &lower, *max_dist),
                |l0_ref, out| {
                    out.insert(analyzer.stem_lower(&lower).into_owned());
                    l0_ref.collect_fuzzy_stems(&lower, *max_dist, out);
                },
                &mut all_hits,
                &mut total_hits,
                &mut merged_facets,
            );
            (Vec::new(), false, false)
        }
    };

    if !single_clean {
        all_hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.ext_id.cmp(&b.ext_id)));
    }
    if !l0_empty && all_hits.len() > 1 {
        let mut seen = FxHashSet::default();
        all_hits.retain(|h| seen.insert(h.ext_id));
        if total_hits < all_hits.len() as u64 {
            total_hits = all_hits.len() as u64;
        }
    }

    let page: Vec<InternalHit> = if offset == 0 {
        all_hits.truncate(limit);
        all_hits
    } else {
        all_hits.into_iter().skip(offset).take(limit).collect()
    };
    let mut hits: Vec<SearchHit> = page
        .iter()
        .map(|h| SearchHit { id: h.ext_id, score: h.score, snippet: None, doc: None })
        .collect();

    // Deferred post-merge highlighting & doc hydration: touches ONLY the final `<= limit` hits,
    // sorted by `(seg_idx, internal_doc)` for Zstd docstore block-cache locality!
    if (want_highlight || req.include_docs) && !page.is_empty() {
        let mut order: Vec<usize> = (0..page.len()).collect();
        order.sort_unstable_by_key(|&i| (page[i].seg_idx, page[i].internal_doc));
        for i in order {
            let h = &page[i];
            if h.seg_idx == usize::MAX {
                if let Some(doc) = l0.get_doc(h.ext_id) {
                    if want_highlight && !highlight_stems.is_empty() {
                        hits[i].snippet = Some(render_snippet_fields(
                            &doc.title,
                            &doc.code,
                            &doc.body,
                            h.body_pos,
                            &highlight_stems,
                            highlight_is_phrase,
                            schema.stemmer,
                        ));
                    }
                    if req.include_docs {
                        hits[i].doc = Some(doc);
                    }
                }
            } else {
                let seg = &segments[h.seg_idx];
                if req.include_docs {
                    if let Some(doc) = seg.get_doc_by_internal_id(h.internal_doc) {
                        if want_highlight && !highlight_stems.is_empty() {
                            hits[i].snippet = Some(render_snippet_fields(
                                &doc.title,
                                &doc.code,
                                &doc.body,
                                h.body_pos,
                                &highlight_stems,
                                highlight_is_phrase,
                                schema.stemmer,
                            ));
                        }
                        hits[i].doc = Some(doc);
                    }
                } else if want_highlight && !highlight_stems.is_empty() {
                    hits[i].snippet = seg.fetch_stored_snippet_with(
                        h.internal_doc,
                        |body| {
                            render_snippet_body_opt(
                                body,
                                h.body_pos,
                                &highlight_stems,
                                highlight_is_phrase,
                                schema.stemmer,
                            )
                        },
                        |title, code, body| {
                            render_snippet_fallback(
                                title,
                                code,
                                body,
                                &highlight_stems,
                                highlight_is_phrase,
                                schema.stemmer,
                            )
                        },
                    );
                }
            }
        }
    }

    let facets = if req.need_facets { Some(merged_facets.unwrap_or_default()) } else { None };
    SearchResponse { hits, total_hits, facets }
}

#[inline]
fn render_snippet_body_opt(
    body: &str,
    body_pos: Option<u32>,
    stems: &[String],
    is_phrase: bool,
    stemmer: crate::schema::StemmerMode,
) -> Option<String> {
    if is_phrase {
        // Phrase queries carry exact `body_pos` whenever the phrase occurs in `body`. When `None`,
        // the phrase matched in `title`/`code`, so let the fallback highlight the exact phrase there
        // instead of settling for a single-term match in `body`.
        return body_pos.and_then(|pos| highlight_snippet_at_pos(body, pos, stems.len()));
    }
    highlight_snippet_opt(body, stems, false, stemmer)
}

#[inline]
fn render_snippet_fallback(
    title: &str,
    code: &str,
    body: &str,
    stems: &[String],
    is_phrase: bool,
    stemmer: crate::schema::StemmerMode,
) -> String {
    if let Some(s) = highlight_snippet_opt(title, stems, is_phrase, stemmer) {
        return s;
    }
    if let Some(s) = highlight_snippet_opt(code, stems, is_phrase, stemmer) {
        return s;
    }
    if is_phrase {
        if let Some(s) = highlight_snippet_opt(body, stems, true, stemmer) {
            return s;
        }
    }
    let src = if body.is_empty() { title } else { body };
    src.chars().take(180).collect()
}

#[inline]
fn render_snippet_fields(
    title: &str,
    code: &str,
    body: &str,
    body_pos: Option<u32>,
    stems: &[String],
    is_phrase: bool,
    stemmer: crate::schema::StemmerMode,
) -> String {
    render_snippet_body_opt(body, body_pos, stems, is_phrase, stemmer)
        .unwrap_or_else(|| render_snippet_fallback(title, code, body, stems, is_phrase, stemmer))
}

/// Zero-allocation fast path for single-term queries on a clean single segment (Q1/Q2/Q6/Q7).
#[expect(clippy::too_many_arguments, reason = "zero-allocation single-term fast path")]
fn execute_single_term_fast(
    seg: &MmapSegment,
    tombstones: &SegmentTombstones,
    schema: &IndexSchema,
    req: &SearchRequest,
    raw_term: &str,
    require_all: bool,
    field_mask: FieldMask,
    limit: usize,
) -> SearchResponse {
    let bp = BitPacker4x::new();
    let analyzer = Analyzer::new(schema.stemmer);
    let resolved = resolve_filter_cached(seg, &req.filter);
    if matches!(resolved, Some(CachedFilter::Empty)) || seg.meta.doc_count == 0 {
        return SearchResponse {
            hits: Vec::new(),
            total_hits: 0,
            facets: req.need_facets.then(FacetCounts::default),
        };
    }
    let filter_bm = match &resolved {
        Some(CachedFilter::Bitmap(bm)) => Some(bm.as_ref()),
        _ => None,
    };
    let filter_range = match &resolved {
        Some(CachedFilter::Range(lo, hi)) => Some((*lo, *hi)),
        _ => None,
    };
    let mut matched_bitmap_for_facets: Option<RoaringBitmap> = None;

    let lower = if raw_term.bytes().all(|b| !b.is_ascii_uppercase() && b < 0x80) {
        Cow::Borrowed(raw_term)
    } else {
        Cow::Owned(raw_term.to_lowercase())
    };
    let (hits, total_hits) = if let Some((_, meta)) =
        analyzer.with_stem_lower(&lower, |stem| seg.dict.lookup_term(stem))
    {
        let sm = ScoredMeta::local(meta, seg.meta.doc_count);
        let (scored, total) = search_l1_metas_scored(
            seg,
            bp,
            &[sm],
            require_all,
            field_mask,
            filter_bm,
            filter_range,
            tombstones,
            limit,
            0.0,
            req.need_exact_total,
            false,
            req.need_facets.then_some(&mut matched_bitmap_for_facets),
        );
        let hits = scored
            .into_iter()
            .map(|sd| SearchHit {
                id: seg.external_id(sd.doc_id),
                score: sd.score,
                snippet: None,
                doc: None,
            })
            .collect();
        (hits, total)
    } else {
        (Vec::new(), 0)
    };

    let facets = if req.need_facets {
        Some(
            matched_bitmap_for_facets
                .map_or_else(FacetCounts::default, |bm| compute_facets(seg, &bm, &req.filter)),
        )
    } else {
        None
    };
    SearchResponse { hits, total_hits, facets }
}

#[expect(clippy::too_many_arguments, reason = "shared multi-segment Infix/Fuzzy execution helper")]
fn execute_expanded_multi<FSeg, FL0>(
    segments: &[Arc<MmapSegment>],
    tombstones: &[SegmentTombstones],
    l0: &L0Memtable,
    bp: BitPacker4x,
    field_mask: FieldMask,
    filter: &FilterSpec,
    fetch_limit: usize,
    total_corpus_docs: u32,
    need_exact_total: bool,
    need_facets: bool,
    resolve_seg_tids: FSeg,
    collect_l0_stems: FL0,
    all_hits: &mut Vec<InternalHit>,
    total_hits: &mut u64,
    merged_facets: &mut Option<FacetCounts>,
) where
    FSeg: Fn(&MmapSegment) -> Vec<u32>,
    FL0: Fn(&L0Memtable, &mut FxHashSet<String>),
{
    for (seg_idx, (seg, ts)) in segments.iter().zip(tombstones).enumerate() {
        if seg.meta.doc_count == 0 {
            continue;
        }
        let resolved = resolve_filter_cached(seg, filter);
        if matches!(resolved, Some(CachedFilter::Empty)) {
            continue;
        }
        let filter_bm = match &resolved {
            Some(CachedFilter::Bitmap(bm)) => Some(bm.as_ref()),
            _ => None,
        };
        let filter_range = match &resolved {
            Some(CachedFilter::Range(lo, hi)) => Some((*lo, *hi)),
            _ => None,
        };
        let tids = resolve_seg_tids(seg);
        if tids.is_empty() {
            continue;
        }
        let metas: Vec<ScoredMeta> = tids
            .iter()
            .map(|&tid| {
                let m = seg.dict.term_metas[tid as usize];
                let gidf = idf(total_corpus_docs.max(1), m.df.max(1));
                ScoredMeta::with_global_idf(m, seg.meta.doc_count, gidf)
            })
            .collect();
        let mut facet_bm: Option<RoaringBitmap> = None;
        let seg_threshold = if seg_idx > 0 && !need_exact_total && !need_facets {
            cross_segment_threshold(all_hits, fetch_limit)
        } else {
            0.0
        };
        let (scored, seg_total) = search_l1_metas_scored(
            seg,
            bp,
            &metas,
            false,
            field_mask,
            filter_bm,
            filter_range,
            ts,
            fetch_limit,
            seg_threshold,
            need_exact_total,
            false,
            need_facets.then_some(&mut facet_bm),
        );
        *total_hits += seg_total;
        for sd in scored {
            all_hits.push(InternalHit {
                ext_id: seg.external_id(sd.doc_id),
                score: sd.score,
                seg_idx,
                internal_doc: sd.doc_id,
                body_pos: None,
            });
        }
        if let Some(bm) = facet_bm {
            merge_into_opt_facets(merged_facets, compute_facets(seg, &bm, filter));
        }
    }

    if !l0.is_empty() {
        let mut l0_stems = FxHashSet::default();
        collect_l0_stems(l0, &mut l0_stems);
        if !l0_stems.is_empty() {
            let stems_vec: Vec<String> = l0_stems.into_iter().collect();
            let mut l0_fc = need_facets.then(FacetCounts::default);
            let (l0_hits, l0_total) = l0.search_terms(
                &stems_vec,
                None,
                false,
                field_mask,
                filter,
                total_corpus_docs,
                fetch_limit,
                l0_fc.as_mut(),
            );
            *total_hits += l0_total;
            for (ext_id, score) in l0_hits {
                all_hits.push(InternalHit {
                    ext_id,
                    score,
                    seg_idx: usize::MAX,
                    internal_doc: 0,
                    body_pos: None,
                });
            }
            if let Some(fc) = l0_fc {
                merge_into_opt_facets(merged_facets, fc);
            }
        }
    }
}

fn merge_into_opt_facets(dst: &mut Option<FacetCounts>, src: FacetCounts) {
    match dst {
        Some(ref mut acc) => merge_facets(acc, src),
        None => *dst = Some(src),
    }
}

fn merge_facet_vec<K: Ord>(dst: &mut Vec<(K, u64)>, src: Vec<(K, u64)>) {
    for (k, c) in src {
        match dst.binary_search_by(|(dk, _)| dk.cmp(&k)) {
            Ok(idx) => dst[idx].1 += c,
            Err(idx) => dst.insert(idx, (k, c)),
        }
    }
}

fn merge_facets(dst: &mut FacetCounts, src: FacetCounts) {
    merge_facet_vec(&mut dst.tenants, src.tenants);
    merge_facet_vec(&mut dst.statuses, src.statuses);
    merge_facet_vec(&mut dst.categories, src.categories);
    merge_facet_vec(&mut dst.years, src.years);
}

fn count_facet<K: Clone + Ord>(
    map: &FxHashMap<K, RoaringBitmap>,
    matched: &RoaringBitmap,
) -> Vec<(K, u64)> {
    let mut out: Vec<(K, u64)> = map
        .iter()
        .filter_map(|(k, bm)| {
            let c = bm.intersection_len(matched);
            (c > 0).then(|| (k.clone(), c))
        })
        .collect();
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    out
}

fn compute_facets(seg: &MmapSegment, matched: &RoaringBitmap, filter: &FilterSpec) -> FacetCounts {
    let mlen = matched.len();
    if mlen == 0 {
        return FacetCounts::default();
    }
    let tenants = match filter.tenant_id {
        Some(t) => vec![(t, mlen)],
        None => count_facet(&seg.tenants, matched),
    };
    let statuses = match &filter.status {
        Some(s) => vec![(s.clone(), mlen)],
        None => count_facet(&seg.statuses, matched),
    };
    let categories = match &filter.category {
        Some(c) => vec![(c.clone(), mlen)],
        None => count_facet(&seg.categories, matched),
    };
    let years = match (filter.year_min, filter.year_max) {
        (Some(lo), Some(hi)) if lo == hi => vec![(lo, mlen)],
        _ => count_facet(&seg.years, matched),
    };
    FacetCounts { tenants, statuses, categories, years }
}

/// Returns true iff `prefix` can be the start of some string within OSA distance `max_dist` of `target`.
#[inline]
fn prefix_within_osa(prefix: &[u8], target: &[u8], max_dist: usize) -> bool {
    let m = prefix.len();
    if m <= max_dist {
        return true;
    }
    let tlen = target.len().min(m + max_dist).min(63);
    let mut prev2 = [0u8; 64];
    let mut prev1 = [0u8; 64];
    let mut curr = [0u8; 64];
    let md = max_dist as u8;
    for (j, slot) in prev1.iter_mut().enumerate().take(tlen + 1) {
        *slot = j.min(255) as u8;
    }
    for i in 1..=m {
        curr[0] = i.min(255) as u8;
        let mut row_min = curr[0];
        for j in 1..=tlen {
            let cost = u8::from(prefix[i - 1] != target[j - 1]);
            let mut v = (prev1[j].saturating_add(1))
                .min(curr[j - 1].saturating_add(1))
                .min(prev1[j - 1].saturating_add(cost));
            if i > 1 && j > 1 && prefix[i - 1] == target[j - 2] && prefix[i - 2] == target[j - 1] {
                v = v.min(prev2[j - 2].saturating_add(1));
            }
            curr[j] = v;
            if v < row_min {
                row_min = v;
            }
        }
        if row_min > md {
            return false;
        }
        prev2[..=tlen].copy_from_slice(&prev1[..=tlen]);
        prev1[..=tlen].copy_from_slice(&curr[..=tlen]);
    }
    true
}

fn resolve_infix_tids(seg: &MmapSegment, needle: &str, field_mask: FieldMask) -> Vec<u32> {
    let mut tids: Vec<u32> = Vec::new();
    if needle.len() < 2 {
        return tids;
    }

    let infix = seg.infix();
    if field_mask == FieldMask::TitleAndCode && needle.is_ascii() && !infix.gram_keys.is_empty() {
        let nb = needle.as_bytes();
        let w = if nb.len() >= 3 { 3 } else { 2 };
        let mut raw_lists: Vec<&[u8]> = Vec::new();
        for start in 0..=nb.len() - w {
            let gk = pack_gram_key(&nb[start..start + w]);
            if let Some(ids) = infix.lookup_gram_bytes(gk) {
                raw_lists.push(ids);
            } else {
                return tids;
            }
        }
        raw_lists.sort_unstable_by_key(|l| l.len());
        let mut first = Vec::new();
        InfixDict::decode_gram_slice(raw_lists[0], &mut first);
        let mut surf_cache = FrontCodedBlockCache::default();
        if first.len() <= 64 || raw_lists.len() == 1 {
            for &sid in &first {
                if surf_cache.get(&infix.surfaces, sid).contains(needle) {
                    tids.push(infix.surface_term_id(sid));
                }
            }
        } else {
            let mut rest_decoded: Vec<Vec<u32>> = Vec::with_capacity(raw_lists.len() - 1);
            for raw in &raw_lists[1..] {
                let mut v = Vec::new();
                InfixDict::decode_gram_slice(raw, &mut v);
                rest_decoded.push(v);
            }
            for &sid in &first {
                if rest_decoded.iter().all(|l| l.binary_search(&sid).is_ok())
                    && surf_cache.get(&infix.surfaces, sid).contains(needle)
                {
                    tids.push(infix.surface_term_id(sid));
                }
            }
        }
    } else if needle.is_ascii() && needle.len() >= 3 && infix.surfaces.block_count() >= 64 {
        // Lazy block-level 3-gram inverted index: intersects only matching FC_BLOCK IDs (~20-50 us
        // on 345k+ surfaces, zero disk overhead).
        let nb = needle.as_bytes();
        let bt = infix.body_block_trigrams();
        let mut raw_lists: Vec<&[u8]> = Vec::with_capacity(nb.len() - 2);
        for start in 0..=nb.len() - 3 {
            let gk = pack_gram_key(&nb[start..start + 3]);
            if let Some(blks) = bt.lookup_block_bytes(gk) {
                raw_lists.push(blks);
            } else {
                return tids;
            }
        }
        raw_lists.sort_unstable_by_key(|l| l.len());
        let mut cand_blocks = Vec::new();
        InfixDict::decode_gram_slice(raw_lists[0], &mut cand_blocks);
        if cand_blocks.len() > 8 && raw_lists.len() > 1 {
            let mut scratch = Vec::new();
            for raw in &raw_lists[1..] {
                InfixDict::decode_gram_slice(raw, &mut scratch);
                cand_blocks.retain(|blk| scratch.binary_search(blk).is_ok());
                if cand_blocks.len() <= 4 {
                    break;
                }
            }
        }
        let nb_len = needle.len();
        for blk in cand_blocks {
            let b = blk as usize;
            infix.surfaces.for_each_in_blocks(b, b + 1, nb_len, 256, |sid, s| {
                if field_mask == FieldMask::TitleAndCode && !infix.surface_in_title_code(sid) {
                    return;
                }
                if s.contains(needle) {
                    tids.push(infix.surface_term_id(sid));
                }
            });
        }
    } else {
        let nb_len = needle.len();
        infix.surfaces.for_each_in_blocks(
            0,
            infix.surfaces.block_count(),
            nb_len,
            256,
            |sid, s| {
                if field_mask == FieldMask::TitleAndCode && !infix.surface_in_title_code(sid) {
                    return;
                }
                if s.contains(needle) {
                    tids.push(infix.surface_term_id(sid));
                }
            },
        );
    }
    tids.sort_unstable();
    tids.dedup();
    tids
}

fn resolve_fuzzy_tids(
    seg: &MmapSegment,
    analyzer: Analyzer,
    lower: &str,
    max_dist: u8,
) -> Vec<u32> {
    let mut tids: Vec<u32> = Vec::new();

    analyzer.with_stem_lower(lower, |stem| {
        if let Some((tid, _)) = seg.dict.lookup_term(stem) {
            tids.push(tid);
        }
    });

    let infix = seg.infix();
    if infix.surfaces.is_empty() {
        return tids;
    }

    let min_l = lower.len().saturating_sub(max_dist as usize);
    let max_l = lower.len() + max_dist as usize;
    let bytes = lower.as_bytes();

    if max_dist == 1 && !bytes.is_empty() && lower.is_ascii() && infix.surfaces.len() >= 1024 {
        // Exact first-byte bucket with L2-resident 8-byte common-prefix OSA pruning (zero
        // `self.data` dereferences on skipped blocks) + stack-allocated byte-0 probes skipping
        // absent first bytes in O(1).
        let (b_lo, b_hi) = infix.surfaces.block_range_for_first_byte(bytes[0]);
        for blk in b_lo..b_hi {
            if !infix.surfaces.block_len_overlaps(blk, min_l, max_l) {
                continue;
            }
            let (cp_buf, cp_len) = infix.surfaces.block_common_prefix_fast(blk);
            if cp_len >= 2 && !prefix_within_osa(&cp_buf[..cp_len], bytes, 1) {
                continue;
            }
            infix.surfaces.for_each_in_blocks(blk, blk + 1, min_l, max_l, |sid, surf| {
                if damerau_levenshtein_bounded(lower, surf, 1).is_some() {
                    tids.push(infix.surface_term_id(sid));
                }
            });
        }

        if bytes.len() <= 63 {
            let mut sub_buf = [0u8; 64];
            let mut ins_buf = [0u8; 64];
            let blen = bytes.len();
            if blen >= 2 {
                if let Some(sid) = infix.surfaces.lookup(&bytes[1..]) {
                    tids.push(infix.surface_term_id(sid));
                }
                if bytes[0] != bytes[1] {
                    sub_buf[0] = bytes[1];
                    sub_buf[1] = bytes[0];
                    sub_buf[2..blen].copy_from_slice(&bytes[2..]);
                    if let Some(sid) = infix.surfaces.lookup(&sub_buf[..blen]) {
                        tids.push(infix.surface_term_id(sid));
                    }
                }
            }
            sub_buf[1..blen].copy_from_slice(&bytes[1..]);
            ins_buf[1..=blen].copy_from_slice(bytes);
            let fb = &infix.surfaces.first_byte_blocks;
            for c in (b'a'..=b'z').chain(b'0'..=b'9') {
                let (s, e) = fb[c as usize];
                if s >= e {
                    continue;
                }
                if c != bytes[0] {
                    sub_buf[0] = c;
                    if let Some(sid) = infix.surfaces.lookup(&sub_buf[..blen]) {
                        tids.push(infix.surface_term_id(sid));
                    }
                }
                ins_buf[0] = c;
                if let Some(sid) = infix.surfaces.lookup(&ins_buf[..=blen]) {
                    tids.push(infix.surface_term_id(sid));
                }
            }
        } else {
            let mut probe = Vec::with_capacity(bytes.len() + 1);
            if bytes.len() >= 2 {
                if let Some(sid) = infix.surfaces.lookup(&bytes[1..]) {
                    tids.push(infix.surface_term_id(sid));
                }
                if bytes[0] != bytes[1] {
                    probe.clear();
                    probe.push(bytes[1]);
                    probe.push(bytes[0]);
                    probe.extend_from_slice(&bytes[2..]);
                    if let Some(sid) = infix.surfaces.lookup(&probe) {
                        tids.push(infix.surface_term_id(sid));
                    }
                }
            }
            let fb = &infix.surfaces.first_byte_blocks;
            for c in (b'a'..=b'z').chain(b'0'..=b'9') {
                let (s, e) = fb[c as usize];
                if s >= e {
                    continue;
                }
                if c != bytes[0] {
                    probe.clear();
                    probe.push(c);
                    probe.extend_from_slice(&bytes[1..]);
                    if let Some(sid) = infix.surfaces.lookup(&probe) {
                        tids.push(infix.surface_term_id(sid));
                    }
                }
                probe.clear();
                probe.push(c);
                probe.extend_from_slice(bytes);
                if let Some(sid) = infix.surfaces.lookup(&probe) {
                    tids.push(infix.surface_term_id(sid));
                }
            }
        }
    } else if lower.is_ascii() && infix.surfaces.block_count() >= 64 {
        // Exact block-level common-prefix OSA pruning for d=2 and short d=1: skips >99% of blocks
        // without decompressing them and without extra RAM.
        let md = max_dist as usize;
        let nb = infix.surfaces.block_count();
        for blk in 0..nb {
            if !infix.surfaces.block_len_overlaps(blk, min_l, max_l) {
                continue;
            }
            let (cp_buf, cp_len) = infix.surfaces.block_common_prefix_fast(blk);
            if cp_len > 0 && !prefix_within_osa(&cp_buf[..cp_len], bytes, md) {
                continue;
            }
            infix.surfaces.for_each_in_blocks(blk, blk + 1, min_l, max_l, |sid, surf| {
                if damerau_levenshtein_bounded(lower, surf, max_dist).is_some() {
                    tids.push(infix.surface_term_id(sid));
                }
            });
        }
    } else {
        infix.surfaces.for_each_in_blocks(
            0,
            infix.surfaces.block_count(),
            min_l,
            max_l,
            |sid, surf| {
                if damerau_levenshtein_bounded(lower, surf, max_dist).is_some() {
                    tids.push(infix.surface_term_id(sid));
                }
            },
        );
    }
    tids.sort_unstable();
    tids.dedup();
    tids
}

/// Strict AND across synonym groups: every group must match at least one of its stems.
#[expect(clippy::too_many_arguments, reason = "synonym-group AND scorer")]
fn search_l1_synonym_and(
    seg: &MmapSegment,
    bp: BitPacker4x,
    groups: &[Vec<String>],
    flat_stems: &[String],
    global_idfs: &[f32],
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let has_tombstones = !tombstones.is_empty();
    let mut group_scores: Vec<FxHashMap<u32, f32>> = Vec::with_capacity(groups.len());
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let mut docs_buf = [0u32; BLOCK_LEN];
    let mut tfs_buf = [0u32; BLOCK_LEN];

    for g in groups {
        let mut gmap: FxHashMap<u32, f32> = FxHashMap::default();
        for st in g {
            let Some((_, meta)) = seg.dict.lookup_term(st) else {
                continue;
            };
            let gidf = flat_stems
                .iter()
                .position(|s| s == st)
                .map_or_else(|| idf(seg.meta.doc_count.max(1), meta.df), |i| global_idfs[i]);
            if meta.is_pulsed() {
                let d = meta.pulsed_doc();
                let qtf = meta.pulsed_tf();
                if (field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0)
                    || !doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones)
                {
                    continue;
                }
                let sc = bm25f_score_from_qtf(gidf, qtf);
                gmap.entry(d).and_modify(|e| *e = e.max(sc)).or_insert(sc);
                continue;
            }
            let slice = &seg.postings_mmap[meta.postings_offset as usize
                ..meta.postings_offset as usize + meta.postings_len as usize];
            let mut off = 0usize;
            let mut prev_last = 0u32;
            for blk_i in 0..meta.block_count {
                let hdr = BlockHeader::read_from(&slice[off..], prev_last, blk_i == 0);
                prev_last = hdr.last_doc;
                let payload = &slice[off + hdr.header_bytes()..];
                off += hdr.total_bytes(payload);
                if let Some((lo, hi)) = bounds {
                    if hdr.last_doc < lo {
                        continue;
                    }
                    if hdr.first_doc > hi {
                        break;
                    }
                }
                if field_mask == FieldMask::TitleAndCode && !hdr.has_title_code() {
                    continue;
                }
                let cnt = hdr.count();
                decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
                for i in 0..cnt {
                    let d = docs_buf[i];
                    if !doc_passes_filter(d, filter_bm, filter_range, has_tombstones, tombstones) {
                        continue;
                    }
                    let qtf = tfs_buf[i];
                    if field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0 {
                        continue;
                    }
                    let sc = bm25f_score_from_qtf(gidf, qtf);
                    gmap.entry(d).and_modify(|e| *e = e.max(sc)).or_insert(sc);
                }
            }
        }
        if gmap.is_empty() {
            return (Vec::new(), 0);
        }
        group_scores.push(gmap);
    }

    group_scores.sort_unstable_by_key(FxHashMap::len);
    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let mut total_hits = 0u64;
    let mut facet_acc = facet_bm_out.is_some().then(RoaringBitmap::new);

    for (&d, &sc0) in &group_scores[0] {
        let mut total_sc = sc0;
        let mut ok = true;
        for gm in &group_scores[1..] {
            if let Some(&sc) = gm.get(&d) {
                total_sc += sc;
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            total_hits += 1;
            if let Some(ref mut acc) = facet_acc {
                acc.insert(d);
            }
            push_top_k(&mut heap, &mut threshold, limit, d, total_sc, None, true);
        }
    }
    if let (Some(slot), Some(bm)) = (facet_bm_out, facet_acc) {
        *slot = Some(bm);
    }
    (drain_heap_sorted(heap), total_hits)
}

#[expect(clippy::too_many_arguments, reason = "internal query execution helper")]
fn search_l1_metas_scored(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    require_all: bool,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    need_exact_total: bool,
    enable_proximity_boost: bool,
    mut facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    if metas.is_empty() {
        return (Vec::new(), 0);
    }

    let inline_2_prox = enable_proximity_boost
        && metas.len() == 2
        && !need_exact_total
        && field_mask != FieldMask::TitleAndCode
        && facet_bm_out.is_none();
    let collect_limit = if enable_proximity_boost && metas.len() >= 2 && !inline_2_prox {
        limit.max(64)
    } else {
        limit
    };
    // Proximity boost can add up to `0.85 * idf_sum * 3.0` to any all-terms hit, so subtract
    // that upper bound before seeding base BMW/AND pruning (except inline 2-term OR/AND, which
    // computes exact proximity scores inline against the full `initial_threshold`).
    let base_threshold = if enable_proximity_boost
        && metas.len() >= 2
        && !inline_2_prox
        && initial_threshold > 0.0
    {
        let idf_sum: f32 = metas.iter().map(|sm| sm.term_idf).sum();
        (initial_threshold - 0.85 * idf_sum * 3.0).max(0.0)
    } else {
        initial_threshold
    };

    let (mut scored_docs, total) = if metas.len() == 1 {
        search_single_term(
            seg,
            bp,
            metas[0],
            field_mask,
            filter_bm,
            filter_range,
            tombstones,
            collect_limit,
            base_threshold,
            need_exact_total,
            &mut facet_bm_out,
        )
    } else if !require_all {
        if need_exact_total || field_mask == FieldMask::TitleAndCode || facet_bm_out.is_some() {
            search_or_exact(
                seg,
                bp,
                metas,
                field_mask,
                filter_bm,
                filter_range,
                tombstones,
                collect_limit,
                &mut facet_bm_out,
            )
        } else if metas.len() == 2 {
            // Specialized zero-allocation 2-term BMW fast path with exact inline proximity
            // scoring (single cursor pass, heap size `limit`, exact early exit on Q3).
            search_or_bmw_2(
                seg,
                bp,
                metas[0],
                metas[1],
                filter_bm,
                filter_range,
                tombstones,
                collect_limit,
                base_threshold,
                inline_2_prox,
            )
        } else {
            search_or_bmw(
                seg,
                bp,
                metas,
                filter_bm,
                filter_range,
                tombstones,
                collect_limit,
                base_threshold,
            )
        }
    } else if metas.len() == 2
        && !need_exact_total
        && field_mask != FieldMask::TitleAndCode
        && facet_bm_out.is_none()
    {
        search_and_2(
            seg,
            bp,
            metas[0],
            metas[1],
            filter_bm,
            filter_range,
            tombstones,
            collect_limit,
            base_threshold,
            inline_2_prox,
        )
    } else {
        search_and(
            seg,
            bp,
            metas,
            field_mask,
            filter_bm,
            filter_range,
            tombstones,
            collect_limit,
            base_threshold,
            need_exact_total,
            &mut facet_bm_out,
        )
    };

    // Exact title-weighted proximity boost with two-pass title-first priority, precomputed
    // `field_flags` pruning (zero TF re-decodes), and thread-local reusable position buffers.
    if enable_proximity_boost
        && !inline_2_prox
        && metas.len() >= 2
        && metas.len() <= 16
        && !scored_docs.is_empty()
    {
        let mut kth_cutoff = if scored_docs.len() >= limit {
            scored_docs[limit - 1].score.max(initial_threshold)
        } else {
            initial_threshold
        };
        let idf_sum: f32 = metas.iter().map(|sm| sm.term_idf).sum();
        let field_max_w = |flags: u8| -> f32 {
            if (flags & 2) != 0 {
                3.0
            } else if (flags & 1) != 0 {
                2.0
            } else {
                1.0
            }
        };
        let mut title_docs: Vec<(u32, usize)> = Vec::new();
        let mut other_docs: Vec<(u32, usize)> = Vec::new();
        for (i, sd) in scored_docs.iter().enumerate() {
            if !sd.all_terms_matched {
                continue;
            }
            let max_w = field_max_w(sd.field_flags);
            if sd.score + 0.85 * idf_sum * max_w < kth_cutoff {
                continue;
            }
            if (sd.field_flags & 2) != 0 {
                title_docs.push((sd.doc_id, i));
            } else {
                other_docs.push((sd.doc_id, i));
            }
        }
        if !title_docs.is_empty() || !other_docs.is_empty() {
            let mut top_scores: BinaryHeap<std::cmp::Reverse<u32>> =
                BinaryHeap::with_capacity(limit + 1);
            for sd in scored_docs.iter().take(limit) {
                top_scores.push(std::cmp::Reverse(sd.score.to_bits()));
            }
            title_docs.sort_unstable_by_key(|&(doc_id, _)| doc_id);
            other_docs.sort_unstable_by_key(|&(doc_id, _)| doc_id);

            if metas.len() == 2 {
                let (m0, m1) = if metas[0].meta.df <= metas[1].meta.df {
                    (metas[0], metas[1])
                } else {
                    (metas[1], metas[0])
                };
                POS_SCRATCH.with(|cell| {
                    let mut pool = cell.borrow_mut();
                    let PosScratchPool { caches, vecs } = &mut *pool;
                    let (caches_l, caches_r) = caches.split_at_mut(1);
                    let (vecs_l, vecs_r) = vecs.split_at_mut(1);
                    let (p0, p1) = (&mut caches_l[0], &mut caches_r[0]);
                    let (s0, s1) = (&mut vecs_l[0], &mut vecs_r[0]);
                    // Pass 1: score title-match candidates first so `kth_cutoff` rises immediately.
                    // Pass 2: skip all body/code candidates when none can beat the raised cutoff.
                    for docs in [&title_docs, &other_docs] {
                        let any_live = docs.iter().any(|&(_, sd_idx)| {
                            let sd = scored_docs[sd_idx];
                            sd.score + 0.85 * idf_sum * field_max_w(sd.field_flags) >= kth_cutoff
                        });
                        if !any_live {
                            continue;
                        }
                        let mut c0 = PostingCursor::new(&seg.postings_mmap, m0);
                        let mut c1 = PostingCursor::new(&seg.postings_mmap, m1);
                        for &(doc_id, sd_idx) in docs {
                            let sd = scored_docs[sd_idx];
                            let base_sc = sd.score;
                            let max_w = field_max_w(sd.field_flags);
                            if kth_cutoff > 0.0 && base_sc + 0.85 * idf_sum * max_w < kth_cutoff {
                                continue;
                            }
                            if c0.advance_to(bp, doc_id) != doc_id
                                || c1.advance_to(bp, doc_id) != doc_id
                            {
                                continue;
                            }
                            let both_title = (sd.field_flags & 2) != 0;
                            let both_tc = (sd.field_flags & 1) != 0;
                            let allowed_fields =
                                u8::from(both_title) | (u8::from(both_tc) << 1) | 0b100;
                            c0.current_positions(bp, &seg.positions_mmap, p0, s0);
                            c1.current_positions(bp, &seg.positions_mmap, p1, s1);
                            if let Some(wf) = best_weighted_proximity_masked(
                                &[s0.as_slice(), s1.as_slice()],
                                allowed_fields,
                            ) {
                                let new_sc = base_sc + 0.85 * idf_sum * wf;
                                scored_docs[sd_idx].score = new_sc;
                                update_kth_cutoff(
                                    &mut top_scores,
                                    &mut kth_cutoff,
                                    limit,
                                    new_sc,
                                    base_sc,
                                );
                            }
                        }
                    }
                });
            } else {
                let mut df_order = [0usize; 16];
                for (i, slot) in df_order.iter_mut().enumerate().take(metas.len()) {
                    *slot = i;
                }
                df_order[..metas.len()].sort_unstable_by_key(|&i| metas[i].meta.df);
                let mut pos_caches: Vec<DecodedPosBlock> =
                    (0..metas.len()).map(|_| DecodedPosBlock::default()).collect();
                let mut pos_scratch: Vec<Vec<u32>> =
                    (0..metas.len()).map(|_| Vec::with_capacity(8)).collect();

                for docs in [&title_docs, &other_docs] {
                    let any_live = docs.iter().any(|&(_, sd_idx)| {
                        let sd = scored_docs[sd_idx];
                        sd.score + 0.85 * idf_sum * field_max_w(sd.field_flags) >= kth_cutoff
                    });
                    if !any_live {
                        continue;
                    }
                    let mut cursors: Vec<PostingCursor<'_>> = metas
                        .iter()
                        .map(|&sm| PostingCursor::new(&seg.postings_mmap, sm))
                        .collect();
                    for &(doc_id, sd_idx) in docs {
                        let sd = scored_docs[sd_idx];
                        let base_sc = sd.score;
                        let max_w = field_max_w(sd.field_flags);
                        if kth_cutoff > 0.0 && base_sc + 0.85 * idf_sum * max_w < kth_cutoff {
                            continue;
                        }
                        let mut all_have = true;
                        for &i in &df_order[..metas.len()] {
                            if cursors[i].advance_to(bp, doc_id) != doc_id {
                                all_have = false;
                                break;
                            }
                        }
                        if !all_have {
                            continue;
                        }
                        let all_title = (sd.field_flags & 2) != 0;
                        let all_tc = (sd.field_flags & 1) != 0;
                        let allowed_fields = u8::from(all_title) | (u8::from(all_tc) << 1) | 0b100;
                        for &i in &df_order[..metas.len()] {
                            cursors[i].current_positions(
                                bp,
                                &seg.positions_mmap,
                                &mut pos_caches[i],
                                &mut pos_scratch[i],
                            );
                        }
                        let mut slices = [&[][..]; 16];
                        for (i, v) in pos_scratch.iter().enumerate() {
                            slices[i] = v.as_slice();
                        }
                        if let Some(wf) =
                            best_weighted_proximity_masked(&slices[..metas.len()], allowed_fields)
                        {
                            let new_sc = base_sc + 0.85 * idf_sum * wf;
                            scored_docs[sd_idx].score = new_sc;
                            update_kth_cutoff(
                                &mut top_scores,
                                &mut kth_cutoff,
                                limit,
                                new_sc,
                                base_sc,
                            );
                        }
                    }
                }
            }
            scored_docs
                .sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.doc_id.cmp(&b.doc_id)));
        }
        scored_docs.truncate(limit);
    }

    (scored_docs, total)
}

#[expect(clippy::too_many_arguments, reason = "internal single-term scorer")]
fn search_single_term(
    seg: &MmapSegment,
    bp: BitPacker4x,
    sm: ScoredMeta,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let meta = sm.meta;
    let term_idf = sm.term_idf;
    let has_filter = filter_bm.is_some() || filter_range.is_some();

    if meta.is_pulsed() {
        let d = meta.pulsed_doc();
        let qtf = meta.pulsed_tf();
        if (field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0)
            || !doc_passes_filter(d, filter_bm, filter_range, !tombstones.is_empty(), tombstones)
        {
            return (Vec::new(), 0);
        }
        let sc = bm25f_score_from_qtf(term_idf, qtf);
        if facet_bm_out.is_none()
            && !need_exact_total
            && initial_threshold > 0.0
            && sc <= initial_threshold
        {
            return (Vec::new(), 1);
        }
        if let Some(slot) = facet_bm_out.as_deref_mut() {
            let mut bm = RoaringBitmap::new();
            bm.insert(d);
            *slot = Some(bm);
        }
        return (
            vec![ScoredDoc {
                doc_id: d,
                score: sc,
                body_pos: None,
                all_terms_matched: true,
                field_flags: (qtf & 3) as u8,
            }],
            1,
        );
    }

    let full_slice = &seg.postings_mmap
        [meta.postings_offset as usize..meta.postings_offset as usize + meta.postings_len as usize];
    let sbytes = skip_table_bytes(meta.block_count);
    let split = full_slice.len().saturating_sub(sbytes);
    let slice = &full_slice[..split];
    let num_skips = skip_entries_count(meta.block_count);
    let skip_table = &full_slice[split..split + num_skips * SKIP_ENTRY_BYTES];
    let stride_max_qtfs = &full_slice[split + num_skips * SKIP_ENTRY_BYTES..];

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = initial_threshold;
    let mut threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
    let seeded = initial_threshold > 0.0;
    let mut docs_buf = [0u32; BLOCK_LEN];
    let mut tfs_buf = [0u32; BLOCK_LEN];
    let mut facet_acc = facet_bm_out.is_some().then(RoaringBitmap::new);
    let has_tombstones = !tombstones.is_empty();

    let fast_tomb_total = if field_mask == FieldMask::All
        && !has_filter
        && facet_acc.is_none()
        && has_tombstones
        && tombstones.len() * 8 < u64::from(meta.df)
    {
        let mut tc = PostingCursor::new(&seg.postings_mmap, sm);
        let mut dead = 0u64;
        tombstones.for_each_sorted(|td| {
            if tc.advance_to(bp, td) == td {
                dead += 1;
                true
            } else {
                !tc.exhausted
            }
        });
        Some(u64::from(meta.df).saturating_sub(dead))
    } else {
        None
    };

    let can_skip_by_score = field_mask == FieldMask::All
        && facet_acc.is_none()
        && (!need_exact_total || (!has_filter && (!has_tombstones || fast_tomb_total.is_some())));
    let mut matched_count = if let Some(exact) = fast_tomb_total {
        exact
    } else if field_mask == FieldMask::All && !has_filter && !has_tombstones {
        u64::from(meta.df)
    } else {
        0u64
    };
    if can_skip_by_score && seeded && sm.max_score <= threshold {
        return (Vec::new(), matched_count);
    }
    let count_each = fast_tomb_total.is_none()
        && (field_mask == FieldMask::TitleAndCode || has_filter || has_tombstones);

    // Contiguous-range ACL fast path: jumps directly to `lo` via skip table and scans ONLY `[lo, hi]`.
    if let Some((lo, hi)) = filter_range {
        let mut cursor = PostingCursor::new(&seg.postings_mmap, sm);
        if cursor.advance_to(bp, lo) <= hi {
            loop {
                let hdr = cursor.hdr;
                if hdr.first_doc > hi {
                    break;
                }
                if field_mask == FieldMask::TitleAndCode && !hdr.has_title_code() {
                    if hdr.last_doc >= hi || !cursor.advance_block() {
                        break;
                    }
                    continue;
                }
                let fully_inside = hdr.first_doc >= lo && hdr.last_doc <= hi;
                let non_competitive =
                    (seeded || heap.len() == limit) && hdr.block_max_score(term_idf) <= threshold;
                if fully_inside
                    && non_competitive
                    && field_mask == FieldMask::All
                    && !has_tombstones
                    && facet_acc.is_none()
                {
                    if count_each {
                        matched_count += hdr.count() as u64;
                    }
                    if hdr.last_doc >= hi || !cursor.advance_block() {
                        break;
                    }
                    continue;
                }
                let cnt = hdr.count();
                let payload = &cursor.postings_slice[cursor.block_offset + hdr.header_bytes()..];
                decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                let need_score = !(non_competitive && field_mask == FieldMask::All);
                if need_score {
                    decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
                }
                let start_i =
                    if fully_inside { 0 } else { docs_buf[..cnt].partition_point(|&d| d < lo) };
                for i in start_i..cnt {
                    let d = docs_buf[i];
                    if !fully_inside && d > hi {
                        break;
                    }
                    if need_score && field_mask == FieldMask::TitleAndCode && (tfs_buf[i] & 1) == 0
                    {
                        continue;
                    }
                    if has_tombstones && tombstones.contains(d) {
                        continue;
                    }
                    if count_each {
                        matched_count += 1;
                    }
                    if let Some(ref mut acc) = facet_acc {
                        acc.insert(d);
                    }
                    if need_score {
                        push_top_k(
                            &mut heap,
                            &mut threshold,
                            limit,
                            d,
                            bm25f_score_from_qtf(term_idf, tfs_buf[i]),
                            None,
                            true,
                        );
                    }
                }
                if can_skip_by_score && (seeded || heap.len() == limit) && sm.max_score <= threshold
                {
                    break;
                }
                if hdr.last_doc >= hi || !cursor.advance_block() {
                    break;
                }
            }
        }
        if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
            *slot = Some(bm);
        }
        return (drain_heap_sorted(heap), matched_count);
    }

    if let Some(fbm) = filter_bm {
        if fbm.len() * 2 < u64::from(meta.df) {
            let mut cursor = PostingCursor::new(&seg.postings_mmap, sm);
            for fd in fbm {
                if cursor.advance_to(bp, fd) == fd {
                    if has_tombstones && tombstones.contains(fd) {
                        continue;
                    }
                    if field_mask == FieldMask::All
                        && (seeded || heap.len() == limit)
                        && cursor.hdr.block_max_score(term_idf) <= threshold
                    {
                        matched_count += 1;
                        if let Some(ref mut acc) = facet_acc {
                            acc.insert(fd);
                        }
                        continue;
                    }
                    let qtf = cursor.current_packed_tf(bp);
                    if field_mask == FieldMask::All || (qtf & 1) != 0 {
                        matched_count += 1;
                        if let Some(ref mut acc) = facet_acc {
                            acc.insert(fd);
                        }
                        push_top_k(
                            &mut heap,
                            &mut threshold,
                            limit,
                            fd,
                            bm25f_score_from_qtf(term_idf, qtf),
                            None,
                            true,
                        );
                    }
                } else if cursor.exhausted {
                    break;
                }
            }
            if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
                *slot = Some(bm);
            }
            return (drain_heap_sorted(heap), matched_count);
        }
    }

    let mut off = 0usize;
    let mut prev_last = 0u32;
    let mut blk_i = 0u32;
    let unfiltered_fast = filter_bm.is_none()
        && field_mask == FieldMask::All
        && !has_tombstones
        && !count_each
        && facet_acc.is_none();
    while blk_i < meta.block_count {
        let has_cutoff = seeded || heap.len() == limit;
        // Exact early exit: once `limit` hits reach `sm.max_score`, no later ascending doc can win.
        if can_skip_by_score && has_cutoff && sm.max_score <= threshold {
            break;
        }
        // Stride-level Block-Max & Title/Code skipping: jump 32 blocks at a time in 1 byte compare
        // whenever no block in the stride can match or beat `threshold_q6`.
        if num_skips > 0
            && blk_i.is_multiple_of(SKIP_STRIDE)
            && ((can_skip_by_score && has_cutoff) || field_mask == FieldMask::TitleAndCode)
        {
            let cur_stride = (blk_i / SKIP_STRIDE) as usize;
            let mut next_stride = cur_stride;
            while next_stride < stride_max_qtfs.len() {
                let sm = stride_max_qtfs[next_stride];
                let skip_tc =
                    field_mask == FieldMask::TitleAndCode && (sm & STRIDE_HAS_TITLE_CODE) == 0;
                let skip_sc =
                    can_skip_by_score && has_cutoff && (sm & STRIDE_MAX_QTF_MASK) <= threshold_q6;
                if skip_tc || skip_sc {
                    next_stride += 1;
                } else {
                    break;
                }
            }
            if next_stride >= stride_max_qtfs.len() {
                break;
            }
            if next_stride > cur_stride {
                let s_off = (next_stride - 1) * SKIP_ENTRY_BYTES;
                prev_last = u32::from_le_bytes(skip_table[s_off..s_off + 4].try_into().unwrap());
                off = u32::from_le_bytes(skip_table[s_off + 8..s_off + 12].try_into().unwrap())
                    as usize;
                blk_i = (next_stride as u32) * SKIP_STRIDE;
            }
        }
        let hdr = BlockHeader::read_from(&slice[off..], prev_last, blk_i == 0);
        prev_last = hdr.last_doc;
        let payload = &slice[off + hdr.header_bytes()..];
        off += hdr.total_bytes(payload);
        blk_i += 1;

        if field_mask == FieldMask::TitleAndCode && !hdr.has_title_code() {
            continue;
        }
        let non_competitive = has_cutoff && hdr.max_qtf <= threshold_q6;
        if can_skip_by_score && non_competitive {
            continue;
        }
        if unfiltered_fast {
            let cnt = hdr.count();
            decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
            let mut docs_ready = false;
            let is_consec = hdr.is_consecutive();
            let prev_thr = threshold;
            let mut cutoff = has_cutoff;
            for (i, &qtf) in tfs_buf.iter().enumerate().take(cnt) {
                if cutoff && (qtf >> 2) <= u32::from(threshold_q6) {
                    continue;
                }
                let d = if is_consec {
                    hdr.first_doc + i as u32
                } else {
                    if !docs_ready {
                        decode_block_docs(bp, &hdr, payload, &mut docs_buf);
                        docs_ready = true;
                    }
                    docs_buf[i]
                };
                push_top_k(
                    &mut heap,
                    &mut threshold,
                    limit,
                    d,
                    bm25f_score_from_qtf(term_idf, qtf),
                    None,
                    true,
                );
                if !cutoff && heap.len() == limit {
                    cutoff = true;
                    threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                } else if threshold.to_bits() != prev_thr.to_bits() {
                    threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                }
            }
            continue;
        }
        if let Some(fbm) = filter_bm {
            let rc = fbm.range_cardinality(hdr.first_doc..=hdr.last_doc);
            if rc == 0 {
                continue;
            }
            if non_competitive
                && hdr.is_consecutive()
                && field_mask == FieldMask::All
                && !has_tombstones
                && facet_acc.is_none()
            {
                matched_count += rc;
                continue;
            }

            let cnt = hdr.count();
            decode_block_docs(bp, &hdr, payload, &mut docs_buf);
            let need_score = !(non_competitive && field_mask == FieldMask::All);
            if need_score {
                decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
            }
            let mut p = 0usize;
            for fd in fbm.range(hdr.first_doc..=hdr.last_doc) {
                while p < cnt && docs_buf[p] < fd {
                    p += 1;
                }
                if p >= cnt {
                    break;
                }
                if docs_buf[p] == fd {
                    let slot = p;
                    p += 1;
                    if need_score
                        && field_mask == FieldMask::TitleAndCode
                        && (tfs_buf[slot] & 1) == 0
                    {
                        continue;
                    }
                    if has_tombstones && tombstones.contains(fd) {
                        continue;
                    }
                    if count_each {
                        matched_count += 1;
                    }
                    if let Some(ref mut acc) = facet_acc {
                        acc.insert(fd);
                    }
                    if need_score {
                        let prev_thr = threshold;
                        push_top_k(
                            &mut heap,
                            &mut threshold,
                            limit,
                            fd,
                            bm25f_score_from_qtf(term_idf, tfs_buf[slot]),
                            None,
                            true,
                        );
                        if threshold.to_bits() != prev_thr.to_bits() {
                            threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                        }
                    }
                }
            }
            continue;
        }

        let cnt = hdr.count();
        decode_block_docs(bp, &hdr, payload, &mut docs_buf);
        let need_score = !(non_competitive && field_mask == FieldMask::All);
        if need_score {
            decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
        }
        for i in 0..cnt {
            let d = docs_buf[i];
            if need_score && field_mask == FieldMask::TitleAndCode && (tfs_buf[i] & 1) == 0 {
                continue;
            }
            if has_tombstones && tombstones.contains(d) {
                continue;
            }
            if count_each {
                matched_count += 1;
            }
            if let Some(ref mut fbm) = facet_acc {
                fbm.insert(d);
            }
            if need_score {
                let prev_thr = threshold;
                push_top_k(
                    &mut heap,
                    &mut threshold,
                    limit,
                    d,
                    bm25f_score_from_qtf(term_idf, tfs_buf[i]),
                    None,
                    true,
                );
                if threshold.to_bits() != prev_thr.to_bits() {
                    threshold_q6 = threshold_max_noncompetitive_q6(term_idf, threshold);
                }
            }
        }
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm);
    }

    (drain_heap_sorted(heap), matched_count)
}

/// Small-vector stack buffer for posting cursors: avoids `Vec<PostingCursor>` heap allocation
/// (`2–3 KiB` alloc+free per query) on the common 2-term and 3-term phrase/conjunction paths.
#[expect(
    clippy::large_enum_variant,
    reason = "intentional stack storage for hot 2- and 3-term queries"
)]
enum CursorBuf<'a> {
    Two([PostingCursor<'a>; 2]),
    Three([PostingCursor<'a>; 3]),
    Many(Vec<PostingCursor<'a>>),
}

impl<'a> CursorBuf<'a> {
    fn from_metas(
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
    fn as_mut_slice(&mut self) -> &mut [PostingCursor<'a>] {
        match self {
            Self::Two(arr) => arr,
            Self::Three(arr) => arr,
            Self::Many(vec) => vec,
        }
    }
}

/// Largest quantized TF `q6` in `0..=63` for which `eval_upper(term_idf * TF_SAT_LUT[q6]) <= threshold`.
#[inline]
fn max_noncompetitive_q6_with(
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
fn threshold_max_noncompetitive_q6(term_idf: f32, threshold: f32) -> u8 {
    max_noncompetitive_q6_with(term_idf, threshold, |s| s)
}

/// Exact title-first Pass 1 for 2-term inline-proximity OR/AND: skips body-only strides, blocks,
/// and non-title slots to evaluate all `both_title` co-occurrences first. Returns `true` when
/// `threshold > non_title_max`, proving no body/code or single-term doc can enter top-`limit`.
#[expect(clippy::too_many_arguments, reason = "shared title-first pass for 2-term OR and AND")]
fn run_title_pair_pass1(
    seg: &MmapSegment,
    bp: BitPacker4x,
    m0: ScoredMeta,
    m1: ScoredMeta,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    seeded: bool,
    prox_unit: f32,
    max_prox_3: f32,
    p0: &mut DecodedPosBlock,
    p1: &mut DecodedPosBlock,
    s0: &mut Vec<u32>,
    s1: &mut Vec<u32>,
    heap: &mut BinaryHeap<ScoredDoc>,
    threshold: &mut f32,
    eval_count: &mut u64,
) -> bool {
    let (rare, common) = if m0.meta.df <= m1.meta.df { (m0, m1) } else { (m1, m0) };
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let mut c0 = PostingCursor::new(&seg.postings_mmap, rare);
    let mut c1 = PostingCursor::new(&seg.postings_mmap, common);
    if let Some((lo, _)) = bounds {
        c0.advance_to(bp, lo);
        c1.advance_to(bp, lo);
    }
    let has_tombstones = !tombstones.is_empty();
    let max_pair = c0.term_max_score + c1.term_max_score + max_prox_3;
    let non_title_max = c0.term_max_score + c1.term_max_score + prox_unit * 2.0;
    let mut min_q0 = if seeded {
        max_noncompetitive_q6_with(c0.term_idf, *threshold, |s| s + c1.term_max_score + max_prox_3)
    } else {
        0
    };
    let mut min_q1 = if seeded {
        max_noncompetitive_q6_with(c1.term_idf, *threshold, |s| c0.term_max_score + s + max_prox_3)
    } else {
        0
    };

    loop {
        let has_cutoff = seeded || heap.len() == limit;
        if has_cutoff && max_pair <= *threshold {
            break;
        }
        let target = c0.advance_to_next_title_doc(bp, min_q0);
        if target == u32::MAX || target > hi_bound {
            break;
        }
        if let Some(fbm) = filter_bm {
            if !fbm.contains(target) {
                match fbm.range(target..=hi_bound).next() {
                    Some(next_f) => {
                        c0.advance_to(bp, next_f);
                        continue;
                    }
                    None => break,
                }
            }
        }
        if has_cutoff {
            let (bm1, end1) = c1.shallow_seek_block_max(target);
            if end1 == u32::MAX {
                break;
            }
            let bm0 = c0.hdr.block_max_score(c0.term_idf);
            if bm0 + bm1 + max_prox_3 <= *threshold {
                let jump = c0.hdr.last_doc.min(end1).saturating_add(1);
                c0.advance_to(bp, jump);
                continue;
            }
        }
        let mut d1 = c1.advance_to(bp, target);
        if d1 == u32::MAX || d1 > hi_bound {
            break;
        }
        if !c1.hdr.has_title() || c1.hdr.max_qtf <= min_q1 {
            if !c1.advance_to_title_block(min_q1) {
                break;
            }
            d1 = c1.current_doc();
            if d1 == u32::MAX || d1 > hi_bound {
                break;
            }
        }
        if d1 > target {
            c0.advance_to(bp, d1);
            continue;
        }
        let q1 = c1.current_packed_tf(bp);
        if (q1 & 2) != 0
            && (q1 >> 2) > u32::from(min_q1)
            && doc_passes_filter(target, filter_bm, filter_range, has_tombstones, tombstones)
        {
            let q0 = c0.current_packed_tf(bp);
            let base_sc =
                bm25f_score_from_qtf(c0.term_idf, q0) + bm25f_score_from_qtf(c1.term_idf, q1);
            *eval_count += 1;
            if !has_cutoff || base_sc + max_prox_3 > *threshold {
                c0.current_positions(bp, &seg.positions_mmap, p0, s0);
                c1.current_positions(bp, &seg.positions_mmap, p1, s1);
                let sc = if let Some(wf) =
                    best_weighted_proximity_masked(&[s0.as_slice(), s1.as_slice()], 0b111)
                {
                    base_sc + prox_unit * wf
                } else {
                    base_sc
                };
                let prev_thr = *threshold;
                let prev_full = heap.len() == limit;
                push_top_k_flags(
                    heap,
                    threshold,
                    limit,
                    target,
                    sc,
                    None,
                    true,
                    ((q0 & q1) & 3) as u8,
                );
                if (!prev_full && heap.len() == limit) || threshold.to_bits() != prev_thr.to_bits()
                {
                    min_q0 = max_noncompetitive_q6_with(c0.term_idf, *threshold, |s| {
                        s + c1.term_max_score + max_prox_3
                    });
                    min_q1 = max_noncompetitive_q6_with(c1.term_idf, *threshold, |s| {
                        c0.term_max_score + s + max_prox_3
                    });
                }
            }
        }
        c0.next_doc(bp);
    }

    (seeded || heap.len() == limit) && *threshold > non_title_max
}

/// Zero-allocation stack-cursor Block-Max WAND for 2-term OR (`family | leave`) with ACL range
/// pushdown and optional exact inline title-weighted proximity scoring (eliminates the 64-doc
/// candidate over-collection and second cursor pass).
#[expect(clippy::too_many_arguments, reason = "hot 2-term BMW specialization")]
fn search_or_bmw_2(
    seg: &MmapSegment,
    bp: BitPacker4x,
    m0: ScoredMeta,
    m1: ScoredMeta,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    inline_proximity: bool,
) -> (Vec<ScoredDoc>, u64) {
    let seeded = initial_threshold > 0.0;
    let idf_sum = m0.term_idf + m1.term_idf;
    let prox_unit = if inline_proximity { 0.85 * idf_sum } else { 0.0 };
    let max_prox_3 = prox_unit * 3.0;
    if seeded && m0.max_score + m1.max_score + max_prox_3 <= initial_threshold {
        return (Vec::new(), 0);
    }
    let has_tombstones = !tombstones.is_empty();
    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = initial_threshold;
    let mut eval_count = 0u64;

    let block_prox_bound = |ha: &BlockHeader, hb: &BlockHeader| -> f32 {
        if !inline_proximity {
            0.0
        } else if ha.has_title_code() && hb.has_title_code() {
            prox_unit * 2.0
        } else {
            prox_unit
        }
    };

    POS_SCRATCH.with(|cell| {
        let mut pool = cell.borrow_mut();
        let PosScratchPool { caches, vecs } = &mut *pool;
        let (caches_l, caches_r) = caches.split_at_mut(1);
        let (vecs_l, vecs_r) = vecs.split_at_mut(1);
        let (p0, p1) = (&mut caches_l[0], &mut caches_r[0]);
        let (s0, s1) = (&mut vecs_l[0], &mut vecs_r[0]);

        if inline_proximity
            && run_title_pair_pass1(
                seg,
                bp,
                m0,
                m1,
                filter_bm,
                filter_range,
                tombstones,
                limit,
                seeded,
                prox_unit,
                max_prox_3,
                p0,
                p1,
                s0,
                s1,
                &mut heap,
                &mut threshold,
                &mut eval_count,
            )
        {
            return;
        }

        let mut c0 = PostingCursor::new(&seg.postings_mmap, m0);
        let mut c1 = PostingCursor::new(&seg.postings_mmap, m1);
        let hi_bound = if let Some((lo, hi)) = filter_doc_bounds(filter_bm, filter_range) {
            c0.advance_to(bp, lo);
            c1.advance_to(bp, lo);
            hi
        } else {
            u32::MAX
        };
        let pass2_max_prox = if inline_proximity { prox_unit * 2.0 } else { 0.0 };

        loop {
            let d0 = c0.current_doc();
            let d1 = c1.current_doc();
            let min_d = d0.min(d1);
            if min_d == u32::MAX || min_d > hi_bound {
                break;
            }
            let (a, b, pa, pb, sa, sb) = if d0 <= d1 {
                (&mut c0, &mut c1, &mut *p0, &mut *p1, &mut *s0, &mut *s1)
            } else {
                (&mut c1, &mut c0, &mut *p1, &mut *p0, &mut *s1, &mut *s0)
            };
            let da = a.current_doc();
            let db = b.current_doc();
            let has_cutoff = seeded || heap.len() == limit;

            if da == db {
                let max_pair = a.term_max_score + b.term_max_score + pass2_max_prox;
                if has_cutoff && max_pair <= threshold {
                    break;
                }
                let (bm_a, end_a) = (a.hdr.block_max_score(a.term_idf), a.hdr.last_doc);
                let (bm_b, end_b) = (b.hdr.block_max_score(b.term_idf), b.hdr.last_doc);
                let b_prox = block_prox_bound(&a.hdr, &b.hdr);
                if has_cutoff && bm_a + bm_b + b_prox <= threshold {
                    let target = end_a.min(end_b).saturating_add(1).max(da.saturating_add(1));
                    a.advance_to(bp, target);
                    b.advance_to(bp, target);
                    continue;
                }
                if doc_passes_filter(da, filter_bm, filter_range, has_tombstones, tombstones) {
                    let q0 = a.current_packed_tf(bp);
                    let q1 = b.current_packed_tf(bp);
                    let fflags = ((q0 & q1) & 3) as u8;
                    // `both_title` docs were already scored in exact Pass 1 when `inline_proximity`.
                    if !(inline_proximity && (fflags & 2) != 0) {
                        let base_sc = bm25f_score_from_qtf(a.term_idf, q0)
                            + bm25f_score_from_qtf(b.term_idf, q1);
                        eval_count += 1;
                        if inline_proximity {
                            let both_tc = (fflags & 1) != 0;
                            let doc_max_prox = if both_tc { prox_unit * 2.0 } else { prox_unit };
                            if !has_cutoff || base_sc + doc_max_prox > threshold {
                                let allowed_fields = (u8::from(both_tc) << 1) | 0b100;
                                a.current_positions(bp, &seg.positions_mmap, pa, sa);
                                b.current_positions(bp, &seg.positions_mmap, pb, sb);
                                let sc = if let Some(wf) = best_weighted_proximity_masked(
                                    &[sa.as_slice(), sb.as_slice()],
                                    allowed_fields,
                                ) {
                                    base_sc + prox_unit * wf
                                } else {
                                    base_sc
                                };
                                push_top_k_flags(
                                    &mut heap,
                                    &mut threshold,
                                    limit,
                                    da,
                                    sc,
                                    None,
                                    true,
                                    fflags,
                                );
                            }
                        } else {
                            push_top_k_flags(
                                &mut heap,
                                &mut threshold,
                                limit,
                                da,
                                base_sc,
                                None,
                                true,
                                fflags,
                            );
                        }
                    }
                }
                a.next_doc(bp);
                b.next_doc(bp);
            } else if !has_cutoff || a.term_max_score > threshold {
                let (bm_a, end_a) = (a.hdr.block_max_score(a.term_idf), a.hdr.last_doc);
                if has_cutoff && bm_a <= threshold {
                    let target = end_a.saturating_add(1).min(db).max(da.saturating_add(1));
                    a.advance_to(bp, target);
                    continue;
                }
                if doc_passes_filter(da, filter_bm, filter_range, has_tombstones, tombstones) {
                    let sc = a.current_score(bp);
                    eval_count += 1;
                    push_top_k(&mut heap, &mut threshold, limit, da, sc, None, false);
                }
                a.next_doc(bp);
            } else {
                if db == u32::MAX
                    || db > hi_bound
                    || a.term_max_score + b.term_max_score + pass2_max_prox <= threshold
                {
                    break;
                }
                let (bm_a, end_a) = a.shallow_seek_block_max(db);
                let (bm_b, end_b) = (b.hdr.block_max_score(b.term_idf), b.hdr.last_doc);
                let b_prox = block_prox_bound(&a.shallow_hdr, &b.hdr);
                if bm_a + bm_b + b_prox <= threshold {
                    let target = end_a.min(end_b).saturating_add(1).max(db.saturating_add(1));
                    a.advance_to(bp, target);
                    b.advance_to(bp, target);
                    continue;
                }
                a.advance_to(bp, db);
            }
        }
    });

    (drain_heap_sorted(heap), eval_count)
}

#[expect(clippy::too_many_arguments, reason = "internal BMW multi-term scorer")]
fn search_or_bmw(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
) -> (Vec<ScoredDoc>, u64) {
    let seeded = initial_threshold > 0.0;
    if seeded && metas.iter().map(|sm| sm.max_score).sum::<f32>() <= initial_threshold {
        return (Vec::new(), 0);
    }
    let total_terms = metas.len();
    let has_tombstones = !tombstones.is_empty();
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let mut cursors: Vec<PostingCursor<'_>> = metas
        .iter()
        .map(|&sm| {
            let mut c = PostingCursor::new(&seg.postings_mmap, sm);
            if let Some((lo, _)) = bounds {
                c.advance_to(bp, lo);
            }
            c
        })
        .filter(|c| !c.exhausted && c.current_doc() <= hi_bound)
        .collect();
    if cursors.is_empty() {
        return (Vec::new(), 0);
    }
    let mut order: Vec<usize> = (0..cursors.len()).collect();
    order.sort_unstable_by_key(|&i| cursors[i].current_doc());

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = initial_threshold;
    let mut eval_count = 0u64;

    loop {
        // Insertion-sort maintains sorted `order` in O(K) when only the leading 1..=p_end cursors
        // moved (replaces O(K log K) full sort_unstable per pivot on broad infix/fuzzy ORs).
        for idx in 1..order.len() {
            let key_ci = order[idx];
            let key_doc = cursors[key_ci].current_doc();
            let mut j = idx;
            while j > 0 && cursors[order[j - 1]].current_doc() > key_doc {
                order[j] = order[j - 1];
                j -= 1;
            }
            order[j] = key_ci;
        }
        while order
            .last()
            .is_some_and(|&i| cursors[i].exhausted || cursors[i].current_doc() > hi_bound)
        {
            order.pop();
        }
        if order.is_empty() {
            break;
        }

        let has_cutoff = seeded || heap.len() == limit;
        let mut upper = 0.0f32;
        let mut pivot_pos = None;
        for (pos, &ci) in order.iter().enumerate() {
            upper += cursors[ci].term_max_score;
            if upper > threshold || !has_cutoff {
                pivot_pos = Some(pos);
                break;
            }
        }
        let Some(p) = pivot_pos else {
            break;
        };

        let pivot_doc = cursors[order[p]].current_doc();
        if pivot_doc == u32::MAX || pivot_doc > hi_bound {
            break;
        }

        let mut p_end = p;
        while p_end + 1 < order.len() && cursors[order[p_end + 1]].current_doc() == pivot_doc {
            p_end += 1;
        }

        let mut block_max_sum = 0.0f32;
        let mut min_block_end = u32::MAX;
        for &ci in &order[..=p_end] {
            let (bmax, bend) = if cursors[ci].current_doc() == pivot_doc {
                (cursors[ci].hdr.block_max_score(cursors[ci].term_idf), cursors[ci].hdr.last_doc)
            } else {
                cursors[ci].shallow_seek_block_max(pivot_doc)
            };
            block_max_sum += bmax;
            if bend < min_block_end {
                min_block_end = bend;
            }
        }

        if has_cutoff && block_max_sum <= threshold {
            let next_target = if p_end + 1 < order.len() {
                (min_block_end.saturating_add(1)).min(cursors[order[p_end + 1]].current_doc())
            } else {
                min_block_end.saturating_add(1)
            };
            let target = next_target.max(pivot_doc.saturating_add(1));
            for &ci in &order[..=p_end] {
                cursors[ci].advance_to(bp, target);
            }
            continue;
        }

        if cursors[order[0]].current_doc() == pivot_doc {
            let passes =
                doc_passes_filter(pivot_doc, filter_bm, filter_range, has_tombstones, tombstones);
            let mut score = 0.0f32;
            let mut matched_terms = 0usize;
            let mut fflags = 3u32;
            for &ci in &order[..=p_end] {
                let c = &mut cursors[ci];
                if c.current_doc() == pivot_doc {
                    if passes {
                        let qtf = c.current_packed_tf(bp);
                        score += bm25f_score_from_qtf(c.term_idf, qtf);
                        fflags &= qtf & 3;
                        matched_terms += 1;
                    }
                    c.next_doc(bp);
                }
            }
            if passes {
                eval_count += 1;
                push_top_k_flags(
                    &mut heap,
                    &mut threshold,
                    limit,
                    pivot_doc,
                    score,
                    None,
                    matched_terms == total_terms,
                    if matched_terms == total_terms { fflags as u8 } else { 0 },
                );
            }
        } else {
            cursors[order[0]].advance_to(bp, pivot_doc);
        }
    }

    (drain_heap_sorted(heap), eval_count)
}

/// Streaming doc-at-a-time OR merge for exact totals, facets, and `@(title,code)` queries
/// (eliminates the `FxHashMap` O(N) allocation cliff on large OR queries).
#[expect(clippy::too_many_arguments, reason = "internal streaming OR exact scorer")]
fn search_or_exact(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let total_terms = metas.len();
    let has_tombstones = !tombstones.is_empty();
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let mut cursors: Vec<PostingCursor<'_>> = metas
        .iter()
        .map(|&sm| {
            let mut c = PostingCursor::new(&seg.postings_mmap, sm);
            if let Some((lo, _)) = bounds {
                c.advance_to(bp, lo);
            }
            c
        })
        .filter(|c| !c.exhausted && c.current_doc() <= hi_bound)
        .collect();
    if cursors.is_empty() {
        return (Vec::new(), 0);
    }

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let mut total_hits = 0u64;
    let mut facet_acc = facet_bm_out.is_some().then(RoaringBitmap::new);

    if cursors.len() > 8 {
        // O(M log K) k-way heap merge prevents O(M * K) slowdown on broad infix/fuzzy expansions.
        let mut cursor_heap: BinaryHeap<std::cmp::Reverse<(u32, usize)>> =
            BinaryHeap::with_capacity(cursors.len());
        for (idx, c) in cursors.iter().enumerate() {
            cursor_heap.push(std::cmp::Reverse((c.current_doc(), idx)));
        }
        while let Some(std::cmp::Reverse((min_doc, first_idx))) = cursor_heap.pop() {
            if min_doc == u32::MAX || min_doc > hi_bound {
                break;
            }
            let passes =
                doc_passes_filter(min_doc, filter_bm, filter_range, has_tombstones, tombstones);
            let mut score = 0.0f32;
            let mut matched_terms = 0usize;
            let mut fflags = 3u32;

            let mut process =
                |idx: usize,
                 cursors: &mut [PostingCursor<'_>],
                 cursor_heap: &mut BinaryHeap<std::cmp::Reverse<(u32, usize)>>| {
                    let c = &mut cursors[idx];
                    if passes {
                        let qtf = c.current_packed_tf(bp);
                        if field_mask == FieldMask::All || (qtf & 1) != 0 {
                            score += bm25f_score_from_qtf(c.term_idf, qtf);
                            fflags &= qtf & 3;
                            matched_terms += 1;
                        }
                    }
                    let next_d = c.next_doc(bp);
                    if next_d != u32::MAX && next_d <= hi_bound {
                        cursor_heap.push(std::cmp::Reverse((next_d, idx)));
                    }
                };
            process(first_idx, &mut cursors, &mut cursor_heap);
            while let Some(&std::cmp::Reverse((d, _))) = cursor_heap.peek() {
                if d != min_doc {
                    break;
                }
                let std::cmp::Reverse((_, idx)) = cursor_heap.pop().unwrap();
                process(idx, &mut cursors, &mut cursor_heap);
            }

            if passes && matched_terms > 0 {
                total_hits += 1;
                if let Some(ref mut acc) = facet_acc {
                    acc.insert(min_doc);
                }
                push_top_k_flags(
                    &mut heap,
                    &mut threshold,
                    limit,
                    min_doc,
                    score,
                    None,
                    matched_terms == total_terms,
                    if matched_terms == total_terms { fflags as u8 } else { 0 },
                );
            }
        }
    } else {
        loop {
            let mut min_doc = u32::MAX;
            for c in &cursors {
                let d = c.current_doc();
                if d < min_doc {
                    min_doc = d;
                }
            }
            if min_doc == u32::MAX || min_doc > hi_bound {
                break;
            }

            let passes =
                doc_passes_filter(min_doc, filter_bm, filter_range, has_tombstones, tombstones);
            let mut score = 0.0f32;
            let mut matched_terms = 0usize;
            let mut fflags = 3u32;
            for c in &mut cursors {
                if c.current_doc() == min_doc {
                    if passes {
                        let qtf = c.current_packed_tf(bp);
                        if field_mask == FieldMask::All || (qtf & 1) != 0 {
                            score += bm25f_score_from_qtf(c.term_idf, qtf);
                            fflags &= qtf & 3;
                            matched_terms += 1;
                        }
                    }
                    c.next_doc(bp);
                }
            }
            if passes && matched_terms > 0 {
                total_hits += 1;
                if let Some(ref mut acc) = facet_acc {
                    acc.insert(min_doc);
                }
                push_top_k_flags(
                    &mut heap,
                    &mut threshold,
                    limit,
                    min_doc,
                    score,
                    None,
                    matched_terms == total_terms,
                    if matched_terms == total_terms { fflags as u8 } else { 0 },
                );
            }
        }
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm);
    }
    (drain_heap_sorted(heap), total_hits)
}

/// Zero-allocation stack-cursor 2-term AND scorer with ACL range pushdown and exact inline
/// title-weighted proximity scoring (eliminates 64-doc over-collection and second cursor pass).
#[expect(clippy::too_many_arguments, reason = "hot 2-term AND specialization")]
fn search_and_2(
    seg: &MmapSegment,
    bp: BitPacker4x,
    m0: ScoredMeta,
    m1: ScoredMeta,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    inline_proximity: bool,
) -> (Vec<ScoredDoc>, u64) {
    let seeded = initial_threshold > 0.0;
    let idf_sum = m0.term_idf + m1.term_idf;
    let prox_unit = if inline_proximity { 0.85 * idf_sum } else { 0.0 };
    let max_prox_3 = prox_unit * 3.0;
    if seeded && m0.max_score + m1.max_score + max_prox_3 <= initial_threshold {
        return (Vec::new(), 0);
    }
    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = initial_threshold;
    let mut total_hits = 0u64;
    let has_tombstones = !tombstones.is_empty();

    let block_prox_bound = |ha: &BlockHeader, hb: &BlockHeader| -> f32 {
        if !inline_proximity {
            0.0
        } else if ha.has_title_code() && hb.has_title_code() {
            prox_unit * 2.0
        } else {
            prox_unit
        }
    };

    POS_SCRATCH.with(|cell| {
        let mut pool = cell.borrow_mut();
        let PosScratchPool { caches, vecs } = &mut *pool;
        let (caches_l, caches_r) = caches.split_at_mut(1);
        let (vecs_l, vecs_r) = vecs.split_at_mut(1);
        let (p0, p1) = (&mut caches_l[0], &mut caches_r[0]);
        let (s0, s1) = (&mut vecs_l[0], &mut vecs_r[0]);

        if inline_proximity
            && run_title_pair_pass1(
                seg,
                bp,
                m0,
                m1,
                filter_bm,
                filter_range,
                tombstones,
                limit,
                seeded,
                prox_unit,
                max_prox_3,
                p0,
                p1,
                s0,
                s1,
                &mut heap,
                &mut threshold,
                &mut total_hits,
            )
        {
            return;
        }

        let (rare, common) = if m0.meta.df <= m1.meta.df { (m0, m1) } else { (m1, m0) };
        let bounds = filter_doc_bounds(filter_bm, filter_range);
        let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
        let mut c0 = PostingCursor::new(&seg.postings_mmap, rare);
        let mut c1 = PostingCursor::new(&seg.postings_mmap, common);
        if let Some((lo, _)) = bounds {
            c0.advance_to(bp, lo);
            c1.advance_to(bp, lo);
        }
        if c0.exhausted
            || c1.exhausted
            || c0.current_doc() > hi_bound
            || c1.current_doc() > hi_bound
        {
            return;
        }
        let pass2_max_prox = if inline_proximity { prox_unit * 2.0 } else { 0.0 };

        loop {
            let target = c0.current_doc();
            if target == u32::MAX || target > hi_bound {
                break;
            }
            if let Some(fbm) = filter_bm {
                if !fbm.contains(target) {
                    match fbm.range(target..=hi_bound).next() {
                        Some(next_f) => {
                            c0.advance_to(bp, next_f);
                            continue;
                        }
                        None => break,
                    }
                }
            }
            let has_cutoff = seeded || heap.len() == limit;
            if has_cutoff {
                if c0.term_max_score + c1.term_max_score + pass2_max_prox <= threshold {
                    break;
                }
                let (bm1, end1) = c1.shallow_seek_block_max(target);
                if end1 == u32::MAX {
                    break;
                }
                let bm0 = c0.hdr.block_max_score(c0.term_idf);
                let b_prox = block_prox_bound(&c0.hdr, &c1.shallow_hdr);
                if bm0 + bm1 + b_prox <= threshold {
                    let jump = c0.hdr.last_doc.min(end1).saturating_add(1);
                    c0.advance_to(bp, jump);
                    continue;
                }
            }
            let d1 = c1.advance_to(bp, target);
            if d1 == u32::MAX || d1 > hi_bound {
                break;
            }
            if d1 > target {
                c0.advance_to(bp, d1);
                continue;
            }
            if doc_passes_filter(target, filter_bm, filter_range, has_tombstones, tombstones) {
                let q0 = c0.current_packed_tf(bp);
                let q1 = c1.current_packed_tf(bp);
                let fflags = ((q0 & q1) & 3) as u8;
                if !(inline_proximity && (fflags & 2) != 0) {
                    let base_sc = bm25f_score_from_qtf(c0.term_idf, q0)
                        + bm25f_score_from_qtf(c1.term_idf, q1);
                    total_hits += 1;
                    if inline_proximity {
                        let both_tc = (fflags & 1) != 0;
                        let doc_max_prox = if both_tc { prox_unit * 2.0 } else { prox_unit };
                        if !has_cutoff || base_sc + doc_max_prox > threshold {
                            let allowed_fields = (u8::from(both_tc) << 1) | 0b100;
                            c0.current_positions(bp, &seg.positions_mmap, p0, s0);
                            c1.current_positions(bp, &seg.positions_mmap, p1, s1);
                            let sc = if let Some(wf) = best_weighted_proximity_masked(
                                &[s0.as_slice(), s1.as_slice()],
                                allowed_fields,
                            ) {
                                base_sc + prox_unit * wf
                            } else {
                                base_sc
                            };
                            push_top_k_flags(
                                &mut heap,
                                &mut threshold,
                                limit,
                                target,
                                sc,
                                None,
                                true,
                                fflags,
                            );
                        }
                    } else {
                        push_top_k_flags(
                            &mut heap,
                            &mut threshold,
                            limit,
                            target,
                            base_sc,
                            None,
                            true,
                            fflags,
                        );
                    }
                }
            }
            c0.next_doc(bp);
        }
    });

    (drain_heap_sorted(heap), total_hits)
}

#[expect(clippy::too_many_arguments, reason = "internal AND scorer with ACL range pushdown")]
fn search_and(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let can_bm_skip = !need_exact_total && facet_bm_out.is_none();
    let seeded = can_bm_skip && initial_threshold > 0.0;
    if seeded && metas.iter().map(|sm| sm.max_score).sum::<f32>() <= initial_threshold {
        return (Vec::new(), 0);
    }
    let mut sorted_metas = metas.to_vec();
    sorted_metas.sort_unstable_by_key(|sm| sm.meta.df);
    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);
    let mut cursors: Vec<PostingCursor<'_>> = sorted_metas
        .iter()
        .map(|&sm| {
            let mut c = PostingCursor::new(&seg.postings_mmap, sm);
            if let Some((lo, _)) = bounds {
                c.advance_to(bp, lo);
            }
            c
        })
        .collect();
    if cursors.iter().any(|c| c.exhausted || c.current_doc() > hi_bound) {
        return (Vec::new(), 0);
    }

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = if seeded { initial_threshold } else { 0.0f32 };
    let mut total_hits = 0u64;
    let has_tombstones = !tombstones.is_empty();
    let mut facet_acc = facet_bm_out.is_some().then(RoaringBitmap::new);

    'and_loop: loop {
        let mut target = cursors[0].current_doc();
        if target == u32::MAX || target > hi_bound {
            break;
        }
        // Push non-clustered Roaring filter directly into conjunction skipping (avoids scanning
        // unmatched docs on selective category/year/status filters).
        if let Some(fbm) = filter_bm {
            if !fbm.contains(target) {
                match fbm.range(target..=hi_bound).next() {
                    Some(next_f) => {
                        cursors[0].advance_to(bp, next_f);
                        continue;
                    }
                    None => break,
                }
            }
        }
        // Pre-alignment block-max check: skip non-competitive block ranges before decoding docs/TFs.
        if can_bm_skip && (seeded || heap.len() == limit) {
            let mut max_sum = cursors[0].hdr.block_max_score(cursors[0].term_idf);
            let mut min_end = cursors[0].hdr.last_doc;
            for c in &mut cursors[1..] {
                let (bmax, bend) = c.shallow_seek_block_max(target);
                if bend == u32::MAX {
                    break 'and_loop;
                }
                max_sum += bmax;
                if bend < min_end {
                    min_end = bend;
                }
            }
            if max_sum <= threshold {
                cursors[0].advance_to(bp, min_end.saturating_add(1));
                continue;
            }
        }
        let mut matched = true;
        for c in &mut cursors[1..] {
            let d = c.advance_to(bp, target);
            if d == u32::MAX || d > hi_bound {
                break 'and_loop;
            }
            if d > target {
                target = d;
                matched = false;
                break;
            }
        }
        if !matched {
            cursors[0].advance_to(bp, target);
            continue;
        }

        if doc_passes_filter(target, filter_bm, filter_range, has_tombstones, tombstones) {
            let mut field_ok = true;
            let mut score = 0.0f32;
            let mut fflags = 3u32;
            for c in &mut cursors {
                let qtf = c.current_packed_tf(bp);
                if field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0 {
                    field_ok = false;
                    break;
                }
                fflags &= qtf & 3;
                score += bm25f_score_from_qtf(c.term_idf, qtf);
            }
            if field_ok {
                total_hits += 1;
                if let Some(ref mut fbm) = facet_acc {
                    fbm.insert(target);
                }
                push_top_k_flags(
                    &mut heap,
                    &mut threshold,
                    limit,
                    target,
                    score,
                    None,
                    true,
                    fflags as u8,
                );
            }
        }

        cursors[0].next_doc(bp);
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm);
    }
    (drain_heap_sorted(heap), total_hits)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal phrase scorer with ACL pushdown and facets"
)]
fn search_l1_phrase_scored(
    seg: &MmapSegment,
    bp: BitPacker4x,
    stems: &[String],
    global_idfs: Option<&[f32]>,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &SegmentTombstones,
    limit: usize,
    initial_threshold: f32,
    need_exact_total: bool,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let mut metas = Vec::with_capacity(stems.len());
    for (i, st) in stems.iter().enumerate() {
        match seg.dict.lookup_term(st) {
            Some((_, m)) => {
                let sm = match global_idfs {
                    Some(gidfs) => ScoredMeta::with_global_idf(m, seg.meta.doc_count, gidfs[i]),
                    None => ScoredMeta::local(m, seg.meta.doc_count),
                };
                metas.push(sm);
            }
            None => return (Vec::new(), 0),
        }
    }

    let need_all_matches = need_exact_total || facet_bm_out.is_some();
    let non_title_max: f32 = metas.iter().map(|sm| sm.max_score).sum();
    let max_possible_score: f32 = non_title_max * 2.5;
    let seeded = !need_all_matches && initial_threshold > 0.0;
    if seeded && max_possible_score <= initial_threshold {
        return (Vec::new(), 0);
    }

    let mut df_order_arr = [0usize; 16];
    let mut df_order_heap: Vec<usize>;
    let df_order: &mut [usize] = if metas.len() <= 16 {
        for (i, slot) in df_order_arr.iter_mut().enumerate().take(metas.len()) {
            *slot = i;
        }
        &mut df_order_arr[..metas.len()]
    } else {
        df_order_heap = (0..metas.len()).collect();
        &mut df_order_heap
    };
    df_order.sort_unstable_by_key(|&i| metas[i].meta.df);
    let rarest_idx = df_order[0];

    let bounds = filter_doc_bounds(filter_bm, filter_range);
    let hi_bound = bounds.map_or(u32::MAX, |(_, hi)| hi);

    let mut pos_caches_heap: Vec<DecodedPosBlock> = Vec::new();
    let mut pos_scratch_heap: Vec<Vec<u32>> = Vec::new();
    if stems.len() > 4 {
        pos_caches_heap = (0..stems.len()).map(|_| DecodedPosBlock::default()).collect();
        pos_scratch_heap = (0..stems.len()).map(|_| Vec::with_capacity(8)).collect();
    }

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = if seeded { initial_threshold } else { 0.0f32 };
    let mut total_hits = 0u64;
    let has_tombstones = !tombstones.is_empty();
    let mut facet_acc = facet_bm_out.is_some().then(RoaringBitmap::new);

    let mut run_phrase_pass = |title_only: bool,
                               skip_all_title: bool,
                               pos_caches: &mut [DecodedPosBlock],
                               pos_scratch: &mut [Vec<u32>]| {
        let mut cursor_buf = CursorBuf::from_metas(&seg.postings_mmap, &metas, bounds, bp);
        let cursors = cursor_buf.as_mut_slice();
        if cursors.iter().any(|c| c.exhausted || c.current_doc() > hi_bound) {
            return false;
        }
        let mut checked_block_end = 0u32;
        let mut has_checked_block = false;
        let pass_max_score = if skip_all_title { non_title_max } else { max_possible_score };
        let mut min_q_terms = [0u8; 16];
        if title_only && seeded {
            for (ti, c) in cursors.iter().enumerate().take(16) {
                let other_max = non_title_max - c.term_max_score;
                min_q_terms[ti] =
                    max_noncompetitive_q6_with(c.term_idf, threshold, |s| (s + other_max) * 2.5);
            }
        }

        'outer: loop {
            let has_cutoff = seeded || heap.len() == limit;
            if !need_all_matches && has_cutoff && threshold >= pass_max_score {
                break;
            }
            let mut target = if title_only {
                let mq = if rarest_idx < 16 { min_q_terms[rarest_idx] } else { 0 };
                cursors[rarest_idx].advance_to_next_title_doc(bp, mq)
            } else {
                cursors[rarest_idx].current_doc()
            };
            if target == u32::MAX || target > hi_bound {
                break;
            }
            if let Some(fbm) = filter_bm {
                if !fbm.contains(target) {
                    match fbm.range(target..=hi_bound).next() {
                        Some(next_f) => {
                            cursors[rarest_idx].advance_to(bp, next_f);
                            continue;
                        }
                        None => break,
                    }
                }
            }

            if !need_all_matches && has_cutoff && (!has_checked_block || target > checked_block_end)
            {
                let mut max_first = target;
                let mut min_end = u32::MAX;
                let mut max_sum = 0.0f32;
                let mut all_have_title = !skip_all_title;
                for c in cursors.iter_mut() {
                    let Some((fdoc, ldoc, bmax, has_title)) = c.shallow_seek_block_phrase(target)
                    else {
                        break 'outer;
                    };
                    if fdoc > max_first {
                        max_first = fdoc;
                    }
                    if ldoc < min_end {
                        min_end = ldoc;
                    }
                    max_sum += bmax;
                    all_have_title &= has_title;
                }
                if max_first > hi_bound {
                    break;
                }
                if max_first > target {
                    cursors[rarest_idx].advance_to(bp, max_first);
                    continue;
                }
                let block_upper = if title_only && !all_have_title {
                    0.0
                } else if all_have_title {
                    max_sum * 2.5
                } else {
                    max_sum
                };
                if block_upper <= threshold {
                    if cursors[rarest_idx]
                        .shallow_seek_block_phrase(min_end.saturating_add(1))
                        .is_none()
                    {
                        break;
                    }
                    if cursors[rarest_idx].current_doc() <= min_end {
                        cursors[rarest_idx].advance_to(bp, min_end.saturating_add(1));
                    }
                    has_checked_block = false;
                    continue;
                }
                checked_block_end = min_end;
                has_checked_block = true;
            }

            let mut aligned = true;
            for &i in &df_order[1..] {
                let mut d = cursors[i].advance_to(bp, target);
                if d == u32::MAX || d > hi_bound {
                    break 'outer;
                }
                if title_only {
                    let mq = if i < 16 { min_q_terms[i] } else { 0 };
                    if !cursors[i].hdr.has_title() || cursors[i].hdr.max_qtf <= mq {
                        if !cursors[i].advance_to_title_block(mq) {
                            break 'outer;
                        }
                        d = cursors[i].current_doc();
                        if d == u32::MAX || d > hi_bound {
                            break 'outer;
                        }
                    }
                }
                if d > target {
                    target = d;
                    aligned = false;
                    break;
                }
            }
            if !aligned {
                cursors[rarest_idx].advance_to(bp, target);
                continue;
            }

            if doc_passes_filter(target, filter_bm, filter_range, has_tombstones, tombstones) {
                let mut score = 0.0f32;
                let mut all_in_title = true;
                for c in cursors.iter_mut() {
                    let qtf = c.current_packed_tf(bp);
                    if (qtf & 2) == 0 {
                        all_in_title = false;
                        if title_only {
                            break;
                        }
                    }
                    score += bm25f_score_from_qtf(c.term_idf, qtf);
                }
                let eligible =
                    if title_only { all_in_title } else { !(skip_all_title && all_in_title) };
                if eligible {
                    let doc_upper = if all_in_title { score * 2.5 } else { score };
                    let competitive = need_all_matches || !has_cutoff || doc_upper > threshold;

                    if competitive {
                        let mut pair_ok = true;
                        if df_order.len() >= 3 {
                            let a = df_order[0];
                            let b = df_order[1];
                            cursors[a].current_positions(
                                bp,
                                &seg.positions_mmap,
                                &mut pos_caches[a],
                                &mut pos_scratch[a],
                            );
                            cursors[b].current_positions(
                                bp,
                                &seg.positions_mmap,
                                &mut pos_caches[b],
                                &mut pos_scratch[b],
                            );
                            let delta = (b as i32) - (a as i32);
                            pair_ok = has_pair_at_delta(&pos_scratch[a], &pos_scratch[b], delta);
                            if pair_ok {
                                for &k in &df_order[2..] {
                                    cursors[k].current_positions(
                                        bp,
                                        &seg.positions_mmap,
                                        &mut pos_caches[k],
                                        &mut pos_scratch[k],
                                    );
                                }
                            }
                        } else {
                            for &k in df_order.iter() {
                                cursors[k].current_positions(
                                    bp,
                                    &seg.positions_mmap,
                                    &mut pos_caches[k],
                                    &mut pos_scratch[k],
                                );
                            }
                        }

                        if pair_ok {
                            let matched = if stems.len() <= 16 {
                                let mut slices = [&[][..]; 16];
                                for i in 0..stems.len() {
                                    slices[i] = pos_scratch[i].as_slice();
                                }
                                match_exact_phrase(&slices[..stems.len()])
                            } else {
                                let slices: Vec<&[u32]> =
                                    pos_scratch[..stems.len()].iter().map(Vec::as_slice).collect();
                                match_exact_phrase(&slices)
                            };
                            if let Some((in_title, first_body_pos)) = matched {
                                total_hits += 1;
                                if let Some(ref mut acc) = facet_acc {
                                    acc.insert(target);
                                }
                                let final_score = if in_title { score * 2.5 } else { score };
                                let prev_thr = threshold;
                                let prev_full = heap.len() == limit;
                                push_top_k(
                                    &mut heap,
                                    &mut threshold,
                                    limit,
                                    target,
                                    final_score,
                                    first_body_pos,
                                    true,
                                );
                                if title_only
                                    && ((!prev_full && heap.len() == limit)
                                        || threshold.to_bits() != prev_thr.to_bits())
                                {
                                    for (ti, c) in cursors.iter().enumerate().take(16) {
                                        let other_max = non_title_max - c.term_max_score;
                                        min_q_terms[ti] = max_noncompetitive_q6_with(
                                            c.term_idf,
                                            threshold,
                                            |s| (s + other_max) * 2.5,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }

            cursors[rarest_idx].next_doc(bp);
        }
        (seeded || heap.len() == limit) && threshold > non_title_max
    };

    let mut run_phrase_both = |pos_caches: &mut [DecodedPosBlock], pos_scratch: &mut [Vec<u32>]| {
        if need_all_matches {
            run_phrase_pass(false, false, pos_caches, pos_scratch);
        } else if !run_phrase_pass(true, false, pos_caches, pos_scratch) {
            run_phrase_pass(false, true, pos_caches, pos_scratch);
        }
    };

    if stems.len() <= 4 {
        POS_SCRATCH.with(|cell| {
            let mut pool = cell.borrow_mut();
            let PosScratchPool { caches, vecs } = &mut *pool;
            run_phrase_both(&mut caches[..stems.len()], &mut vecs[..stems.len()]);
        });
    } else {
        run_phrase_both(&mut pos_caches_heap, &mut pos_scratch_heap);
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out, facet_acc) {
        *slot = Some(bm);
    }
    (drain_heap_sorted(heap), total_hits)
}

#[inline]
fn update_kth_cutoff(
    top_scores: &mut BinaryHeap<std::cmp::Reverse<u32>>,
    kth_cutoff: &mut f32,
    limit: usize,
    new_score: f32,
    old_score: f32,
) {
    if top_scores.len() >= limit && new_score > old_score && new_score > *kth_cutoff {
        if let Some(&std::cmp::Reverse(min_bits)) = top_scores.peek() {
            if old_score.to_bits() <= min_bits {
                top_scores.pop();
                top_scores.push(std::cmp::Reverse(new_score.to_bits()));
                if let Some(&std::cmp::Reverse(nb)) = top_scores.peek() {
                    *kth_cutoff = f32::from_bits(nb);
                }
            }
        }
    }
}

#[inline]
fn push_top_k(
    heap: &mut BinaryHeap<ScoredDoc>,
    threshold: &mut f32,
    limit: usize,
    doc_id: u32,
    score: f32,
    body_pos: Option<u32>,
    all_terms_matched: bool,
) {
    push_top_k_flags(heap, threshold, limit, doc_id, score, body_pos, all_terms_matched, 0);
}

#[inline]
#[expect(clippy::too_many_arguments, reason = "hot top-K min-heap insertion with field flags")]
fn push_top_k_flags(
    heap: &mut BinaryHeap<ScoredDoc>,
    threshold: &mut f32,
    limit: usize,
    doc_id: u32,
    score: f32,
    body_pos: Option<u32>,
    all_terms_matched: bool,
    field_flags: u8,
) {
    if heap.len() < limit {
        if *threshold > 0.0 && score <= *threshold {
            return;
        }
        heap.push(ScoredDoc { doc_id, score, body_pos, all_terms_matched, field_flags });
        if heap.len() == limit {
            *threshold = threshold.max(heap.peek().unwrap().score);
        }
    } else {
        let mut replaced = false;
        if let Some(mut top) = heap.peek_mut() {
            if score > top.score || (score.to_bits() == top.score.to_bits() && doc_id < top.doc_id)
            {
                *top = ScoredDoc { doc_id, score, body_pos, all_terms_matched, field_flags };
                replaced = true;
            }
        }
        if replaced {
            *threshold = threshold.max(heap.peek().unwrap().score);
        }
    }
}

fn drain_heap_sorted(heap: BinaryHeap<ScoredDoc>) -> Vec<ScoredDoc> {
    let mut ranked: Vec<ScoredDoc> = heap.into_vec();
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.doc_id.cmp(&b.doc_id)));
    ranked
}
