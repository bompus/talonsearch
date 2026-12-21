use crate::analyzer::{
    damerau_levenshtein_bounded, highlight_snippet_at_pos, highlight_snippet_opt, Analyzer,
};
use crate::codec::{
    bm25f_score_from_qtf, decode_block_docs, decode_block_tfs, extract_doc_positions, idf,
    prepare_block_positions, skip_table_bytes, BlockHeader, DecodedPosBlock, BLOCK_LEN,
    SKIP_ENTRY_BYTES, SKIP_STRIDE,
};
use crate::dict::{needle_bloom_mask, pack_gram_key, FrontCodedBlockCache, InfixDict, TermMeta};
use crate::doc::{
    FacetCounts, FieldMask, FilterSpec, QueryKind, SearchHit, SearchRequest, SearchResponse,
};
use crate::memtable::{
    best_weighted_proximity_masked, has_pair_at_delta, match_exact_phrase, L0Memtable,
};
use crate::schema::IndexSchema;
use crate::segment::{CachedFilter, MmapSegment};
use bitpacking::{BitPacker, BitPacker4x};
use roaring::RoaringBitmap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;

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
            let skips = &full[split..];
            let ex = meta.block_count == 0;
            let h = if ex {
                BlockHeader { first_doc: u32::MAX, last_doc: u32::MAX, ..BlockHeader::default() }
            } else {
                BlockHeader::read_from(slice, 0, true)
            };
            let cd = if ex { u32::MAX } else { h.first_doc };
            (slice, skips, meta.block_count, meta.positions_offset, h, cd, ex, false, 0, 0)
        };
        let num_skips = skip_table.len() / SKIP_ENTRY_BYTES;
        let first_skip = skip_fdoc_at(skip_table, num_skips, 0);

        Self {
            postings_slice,
            skip_table,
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

    let has_year = filter.year_min.is_some() || filter.year_max.is_some();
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
        if borrowed.len() == 1 {
            return Some(Cow::Borrowed(borrowed[0]));
        }
        borrowed.sort_unstable_by_key(|bm| bm.len());
        let mut acc = borrowed[0].clone();
        for bm in &borrowed[1..] {
            acc &= *bm;
            if acc.is_empty() {
                break;
            }
        }
        return Some(Cow::Owned(acc));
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
    tombstones: &RoaringBitmap,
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
    idf(total_corpus_docs.max(1), gdf.max(1))
}

pub fn execute_search_multi(
    segments: &[Arc<MmapSegment>],
    tombstones: &[Arc<RoaringBitmap>],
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

    // Ultra-fast zero-overhead single-segment path (Q1-Q9 single-segment queries).
    if single_clean && !req.include_docs && offset == 0 {
        let seg = &segments[0];
        let ts = &tombstones[0];
        let total_docs = seg.meta.doc_count;
        return execute_single_segment_fast(seg, ts, schema, req, limit, total_docs);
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
            let global_idfs: Vec<f32> = flat_stems
                .iter()
                .map(|st| global_idf_for_stem(segments, l0, total_corpus_docs, st))
                .collect();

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
                    search_l1_synonym_and(
                        seg,
                        bp,
                        &groups,
                        &flat_stems,
                        &global_idfs,
                        *field_mask,
                        filter_bm,
                        filter_range,
                        ts,
                        fetch_limit,
                        req.need_facets.then_some(&mut facet_bm),
                    )
                } else {
                    let mut metas = Vec::with_capacity(flat_stems.len());
                    for (st, &gidf) in flat_stems.iter().zip(&global_idfs) {
                        if let Some((_, m)) = seg.dict.lookup_term(st) {
                            metas.push(ScoredMeta::with_global_idf(m, seg.meta.doc_count, gidf));
                        } else if *require_all && !has_syn {
                            metas.clear();
                            break;
                        }
                    }
                    if metas.is_empty() {
                        (Vec::new(), 0)
                    } else {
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
                    let fc = compute_facets(seg, &bm);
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
            let global_idfs: Vec<f32> = stems
                .iter()
                .map(|st| global_idf_for_stem(segments, l0, total_corpus_docs, st))
                .collect();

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
                    let (scored, seg_total) = search_l1_phrase_scored(
                        seg,
                        bp,
                        &stems,
                        Some(&global_idfs),
                        filter_bm,
                        filter_range,
                        ts,
                        fetch_limit,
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
                        merge_into_opt_facets(&mut merged_facets, compute_facets(seg, &bm));
                    }
                }

                if !l0_empty {
                    let mut l0_fc = req.need_facets.then(FacetCounts::default);
                    let (l0_hits, l0_total) = l0.search_phrase(
                        &stems,
                        Some(&global_idfs),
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

    all_hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.ext_id.cmp(&b.ext_id)));
    if !l0_empty && all_hits.len() > 1 {
        let mut seen = FxHashSet::default();
        all_hits.retain(|h| seen.insert(h.ext_id));
        if total_hits < all_hits.len() as u64 {
            total_hits = all_hits.len() as u64;
        }
    }

    let page: Vec<InternalHit> = all_hits.into_iter().skip(offset).take(limit).collect();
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

/// Zero-overhead fast path when there is 1 immutable segment, empty L0, `offset == 0`, and `!include_docs`.
fn execute_single_segment_fast(
    seg: &MmapSegment,
    tombstones: &RoaringBitmap,
    schema: &IndexSchema,
    req: &SearchRequest,
    limit: usize,
    total_corpus_docs: u32,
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

    let (hits, total_hits) = match &req.query {
        QueryKind::Terms { terms, require_all, field_mask, highlight_body } => {
            if schema.synonyms.is_empty() && terms.len() == 1 && !highlight_body {
                let raw = terms[0].as_str();
                let lower = if raw.bytes().all(|b| !b.is_ascii_uppercase() && b < 0x80) {
                    Cow::Borrowed(raw)
                } else {
                    Cow::Owned(raw.to_lowercase())
                };
                let found = analyzer.with_stem_lower(&lower, |stem| seg.dict.lookup_term(stem));
                if let Some((_, meta)) = found {
                    let sm = ScoredMeta::local(meta, total_corpus_docs);
                    let (scored, total) = search_l1_metas_scored(
                        seg,
                        bp,
                        &[sm],
                        *require_all,
                        *field_mask,
                        filter_bm,
                        filter_range,
                        tombstones,
                        limit,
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
                }
            } else {
                let mut groups: Vec<Vec<String>> = Vec::with_capacity(terms.len());
                let mut stems: Vec<String> = Vec::with_capacity(terms.len());
                let mut has_syn = false;
                for t in terms {
                    let lower = t.to_lowercase();
                    if schema.synonyms.is_empty() {
                        let st = analyzer.stem_lower(&lower).into_owned();
                        if !stems.contains(&st) {
                            stems.push(st.clone());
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
                            if !stems.contains(&st) {
                                stems.push(st);
                            }
                        }
                        groups.push(g);
                    }
                }
                let (scored, total) = if *require_all && has_syn && groups.len() >= 2 {
                    let idfs: Vec<f32> = stems
                        .iter()
                        .map(|st| {
                            let df = seg.dict.lookup_term(st).map_or(1, |(_, m)| m.df);
                            idf(total_corpus_docs.max(1), df)
                        })
                        .collect();
                    search_l1_synonym_and(
                        seg,
                        bp,
                        &groups,
                        &stems,
                        &idfs,
                        *field_mask,
                        filter_bm,
                        filter_range,
                        tombstones,
                        limit,
                        req.need_facets.then_some(&mut matched_bitmap_for_facets),
                    )
                } else {
                    let mut metas = Vec::with_capacity(stems.len());
                    for st in &stems {
                        if let Some((_, m)) = seg.dict.lookup_term(st) {
                            metas.push(ScoredMeta::local(m, total_corpus_docs));
                        } else if *require_all && !has_syn {
                            metas.clear();
                            break;
                        }
                    }
                    if metas.is_empty() {
                        (Vec::new(), 0)
                    } else {
                        search_l1_metas_scored(
                            seg,
                            bp,
                            &metas,
                            *require_all && !has_syn,
                            *field_mask,
                            filter_bm,
                            filter_range,
                            tombstones,
                            limit,
                            req.need_exact_total,
                            req.enable_proximity_boost && !has_syn,
                            req.need_facets.then_some(&mut matched_bitmap_for_facets),
                        )
                    }
                };
                let mut hits: Vec<SearchHit> = scored
                    .iter()
                    .map(|sd| SearchHit {
                        id: seg.external_id(sd.doc_id),
                        score: sd.score,
                        snippet: None,
                        doc: None,
                    })
                    .collect();
                if *highlight_body && !scored.is_empty() && !stems.is_empty() {
                    let mut fetch_order: Vec<usize> = (0..scored.len()).collect();
                    fetch_order.sort_unstable_by_key(|&i| scored[i].doc_id);
                    for i in fetch_order {
                        hits[i].snippet = seg.fetch_stored_snippet_with(
                            scored[i].doc_id,
                            |body| highlight_snippet_opt(body, &stems, false, schema.stemmer),
                            |title, code, body| {
                                render_snippet_fallback(
                                    title,
                                    code,
                                    body,
                                    &stems,
                                    false,
                                    schema.stemmer,
                                )
                            },
                        );
                    }
                }
                (hits, total)
            }
        }

        QueryKind::Phrase { terms, highlight_body } => {
            let stems: Vec<String> = terms.iter().map(|t| analyzer.stem_owned(t)).collect();
            if stems.is_empty() {
                (Vec::new(), 0)
            } else {
                let (scored, total) = search_l1_phrase_scored(
                    seg,
                    bp,
                    &stems,
                    None,
                    filter_bm,
                    filter_range,
                    tombstones,
                    limit,
                    req.need_exact_total,
                    req.need_facets.then_some(&mut matched_bitmap_for_facets),
                );
                let mut hits: Vec<SearchHit> = scored
                    .iter()
                    .map(|sd| SearchHit {
                        id: seg.external_id(sd.doc_id),
                        score: sd.score,
                        snippet: None,
                        doc: None,
                    })
                    .collect();
                if *highlight_body && !scored.is_empty() {
                    let mut fetch_order: Vec<usize> = (0..scored.len()).collect();
                    fetch_order.sort_unstable_by_key(|&i| scored[i].doc_id);
                    for i in fetch_order {
                        let sd = scored[i];
                        hits[i].snippet = seg.fetch_stored_snippet_with(
                            sd.doc_id,
                            |body| {
                                render_snippet_body_opt(
                                    body,
                                    sd.body_pos,
                                    &stems,
                                    true,
                                    schema.stemmer,
                                )
                            },
                            |title, code, body| {
                                render_snippet_fallback(
                                    title,
                                    code,
                                    body,
                                    &stems,
                                    true,
                                    schema.stemmer,
                                )
                            },
                        );
                    }
                }
                (hits, total)
            }
        }

        QueryKind::Infix { needle, field_mask } => {
            let lower = needle.to_lowercase();
            let tids = resolve_infix_tids(seg, &lower, *field_mask);
            let metas: Vec<ScoredMeta> = tids
                .iter()
                .map(|&tid| ScoredMeta::local(seg.dict.term_metas[tid as usize], total_corpus_docs))
                .collect();
            let (scored, total) = if metas.is_empty() {
                (Vec::new(), 0)
            } else {
                search_l1_metas_scored(
                    seg,
                    bp,
                    &metas,
                    false,
                    *field_mask,
                    filter_bm,
                    filter_range,
                    tombstones,
                    limit,
                    req.need_exact_total,
                    false,
                    req.need_facets.then_some(&mut matched_bitmap_for_facets),
                )
            };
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
        }

        QueryKind::Fuzzy { term, max_dist } => {
            let lower = term.to_lowercase();
            let tids = resolve_fuzzy_tids(seg, analyzer, &lower, *max_dist);
            let metas: Vec<ScoredMeta> = tids
                .iter()
                .map(|&tid| ScoredMeta::local(seg.dict.term_metas[tid as usize], total_corpus_docs))
                .collect();
            let (scored, total) = if metas.is_empty() {
                (Vec::new(), 0)
            } else {
                search_l1_metas_scored(
                    seg,
                    bp,
                    &metas,
                    false,
                    FieldMask::All,
                    filter_bm,
                    filter_range,
                    tombstones,
                    limit,
                    req.need_exact_total,
                    false,
                    req.need_facets.then_some(&mut matched_bitmap_for_facets),
                )
            };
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
        }
    };

    let facets = if req.need_facets {
        Some(
            matched_bitmap_for_facets
                .map_or_else(FacetCounts::default, |bm| compute_facets(seg, &bm)),
        )
    } else {
        None
    };
    SearchResponse { hits, total_hits, facets }
}

#[expect(clippy::too_many_arguments, reason = "shared multi-segment Infix/Fuzzy execution helper")]
fn execute_expanded_multi<FSeg, FL0>(
    segments: &[Arc<MmapSegment>],
    tombstones: &[Arc<RoaringBitmap>],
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
            merge_into_opt_facets(merged_facets, compute_facets(seg, &bm));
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

fn compute_facets(seg: &MmapSegment, matched: &RoaringBitmap) -> FacetCounts {
    FacetCounts {
        tenants: count_facet(&seg.tenants, matched),
        statuses: count_facet(&seg.statuses, matched),
        categories: count_facet(&seg.categories, matched),
        years: count_facet(&seg.years, matched),
    }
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
        // When the shortest gram list is tiny (`<= 64`), verify surfaces directly without
        // decoding any of the longer gram posting lists!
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
    } else if needle.is_ascii() && infix.surfaces.block_count() >= 64 {
        let nb_len = needle.len();
        let mask = needle_bloom_mask(needle.as_bytes());
        let blooms = infix.body_block_blooms();
        for (blk, bloom) in blooms.iter().enumerate() {
            if (bloom[0] & mask[0]) != mask[0]
                || (bloom[1] & mask[1]) != mask[1]
                || (bloom[2] & mask[2]) != mask[2]
                || (bloom[3] & mask[3]) != mask[3]
                || (bloom[4] & mask[4]) != mask[4]
                || (bloom[5] & mask[5]) != mask[5]
                || (bloom[6] & mask[6]) != mask[6]
                || (bloom[7] & mask[7]) != mask[7]
            {
                continue;
            }
            infix.surfaces.for_each_in_blocks(blk, blk + 1, nb_len, 256, |sid, s| {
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

    if max_dist == 1 && !bytes.is_empty() && lower.is_ascii() && infix.surfaces.len() >= 8192 {
        let (b_lo, b_hi) = infix.surfaces.block_range_for_first_byte(bytes[0]);
        infix.surfaces.for_each_in_blocks(b_lo, b_hi, min_l, max_l, |sid, surf| {
            if damerau_levenshtein_bounded(lower, surf, 1).is_some() {
                tids.push(infix.surface_term_id(sid));
            }
        });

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
        let mut probe_char = |c: u8| {
            if c == bytes[0] {
                return;
            }
            probe.clear();
            probe.push(c);
            probe.extend_from_slice(&bytes[1..]);
            if let Some(sid) = infix.surfaces.lookup(&probe) {
                tids.push(infix.surface_term_id(sid));
            }
            probe.clear();
            probe.push(c);
            probe.extend_from_slice(bytes);
            if let Some(sid) = infix.surfaces.lookup(&probe) {
                tids.push(infix.surface_term_id(sid));
            }
        };
        for c in b'a'..=b'z' {
            probe_char(c);
        }
        for c in b'0'..=b'9' {
            probe_char(c);
        }
    } else {
        let fast_dist1_ascii = max_dist == 1 && bytes.len() >= 3 && lower.is_ascii();
        let first_b = bytes.first().copied().unwrap_or(0);
        let last_b = bytes.last().copied().unwrap_or(0);
        infix.surfaces.for_each_in_blocks(
            0,
            infix.surfaces.block_count(),
            min_l,
            max_l,
            |sid, surf| {
                if fast_dist1_ascii {
                    let sb = surf.as_bytes();
                    if sb.len() >= 2 && sb[0] != first_b && sb[sb.len() - 1] != last_b {
                        return;
                    }
                }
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
    tombstones: &RoaringBitmap,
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
    tombstones: &RoaringBitmap,
    limit: usize,
    need_exact_total: bool,
    enable_proximity_boost: bool,
    mut facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    if metas.is_empty() {
        return (Vec::new(), 0);
    }

    let collect_limit =
        if enable_proximity_boost && metas.len() >= 2 { limit.max(64) } else { limit };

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
            // Specialized zero-allocation 2-term BMW fast path (load-bearing for Q3 latency).
            search_or_bmw_2(
                seg,
                bp,
                metas[0],
                metas[1],
                filter_bm,
                filter_range,
                tombstones,
                collect_limit,
            )
        } else {
            search_or_bmw(seg, bp, metas, filter_bm, filter_range, tombstones, collect_limit)
        }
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
            need_exact_total,
            &mut facet_bm_out,
        )
    };

    // Exact title-weighted proximity boost with zero-heap 2-term fast path & dynamic top-K pruning.
    if enable_proximity_boost && metas.len() >= 2 && metas.len() <= 16 && !scored_docs.is_empty() {
        let mut kth_cutoff =
            if scored_docs.len() >= limit { scored_docs[limit - 1].score } else { 0.0 };
        let idf_sum: f32 = metas.iter().map(|sm| sm.term_idf).sum();
        let max_title_boost = 0.85 * idf_sum * 3.0;
        let mut by_doc: Vec<(u32, usize)> = scored_docs
            .iter()
            .enumerate()
            .filter(|(_, sd)| sd.all_terms_matched && sd.score + max_title_boost >= kth_cutoff)
            .map(|(i, sd)| (sd.doc_id, i))
            .collect();
        if !by_doc.is_empty() {
            // Track the exact running `limit`-th best post-boost score via a tiny min-heap so
            // low-base body candidates skip position decompression as soon as title matches raise it!
            let mut top_scores: BinaryHeap<std::cmp::Reverse<u32>> =
                BinaryHeap::with_capacity(limit + 1);
            for sd in scored_docs.iter().take(limit) {
                top_scores.push(std::cmp::Reverse(sd.score.to_bits()));
            }

            by_doc.sort_unstable_by_key(|&(doc_id, _)| doc_id);
            if metas.len() == 2 {
                let (m0, m1) = if metas[0].meta.df <= metas[1].meta.df {
                    (metas[0], metas[1])
                } else {
                    (metas[1], metas[0])
                };
                let mut c0 = PostingCursor::new(&seg.postings_mmap, m0);
                let mut c1 = PostingCursor::new(&seg.postings_mmap, m1);
                let mut p0 = DecodedPosBlock::default();
                let mut p1 = DecodedPosBlock::default();
                let mut s0 = Vec::with_capacity(8);
                let mut s1 = Vec::with_capacity(8);
                for (doc_id, sd_idx) in by_doc {
                    let base_sc = scored_docs[sd_idx].score;
                    if kth_cutoff > 0.0 && base_sc + max_title_boost < kth_cutoff {
                        continue;
                    }
                    if c0.advance_to(bp, doc_id) != doc_id || c1.advance_to(bp, doc_id) != doc_id {
                        continue;
                    }
                    let q0 = c0.current_packed_tf(bp);
                    let q1 = c1.current_packed_tf(bp);
                    let both_title = (q0 & q1 & 2) != 0;
                    let both_tc = (q0 & q1 & 1) != 0;
                    if kth_cutoff > 0.0 {
                        let max_w = if both_title {
                            3.0
                        } else if both_tc {
                            2.0
                        } else {
                            1.0
                        };
                        if base_sc + 0.85 * idf_sum * max_w < kth_cutoff {
                            continue;
                        }
                    }
                    let allowed_fields = u8::from(both_title) | (u8::from(both_tc) << 1) | 0b100;
                    c0.current_positions(bp, &seg.positions_mmap, &mut p0, &mut s0);
                    c1.current_positions(bp, &seg.positions_mmap, &mut p1, &mut s1);
                    if let Some(wf) = best_weighted_proximity_masked(
                        &[s0.as_slice(), s1.as_slice()],
                        allowed_fields,
                    ) {
                        let new_sc = base_sc + 0.85 * idf_sum * wf;
                        scored_docs[sd_idx].score = new_sc;
                        update_kth_cutoff(&mut top_scores, &mut kth_cutoff, limit, new_sc, base_sc);
                    }
                }
            } else {
                let mut df_order = [0usize; 16];
                for (i, slot) in df_order.iter_mut().enumerate().take(metas.len()) {
                    *slot = i;
                }
                df_order[..metas.len()].sort_unstable_by_key(|&i| metas[i].meta.df);
                let mut cursors: Vec<PostingCursor<'_>> =
                    metas.iter().map(|&sm| PostingCursor::new(&seg.postings_mmap, sm)).collect();
                let mut pos_caches: Vec<DecodedPosBlock> =
                    (0..metas.len()).map(|_| DecodedPosBlock::default()).collect();
                let mut pos_scratch: Vec<Vec<u32>> =
                    (0..metas.len()).map(|_| Vec::with_capacity(8)).collect();

                for (doc_id, sd_idx) in by_doc {
                    let base_sc = scored_docs[sd_idx].score;
                    if kth_cutoff > 0.0 && base_sc + max_title_boost < kth_cutoff {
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
                    let mut all_title = true;
                    let mut all_tc = true;
                    for &i in &df_order[..metas.len()] {
                        let q = cursors[i].current_packed_tf(bp);
                        all_title &= (q & 2) != 0;
                        all_tc &= (q & 1) != 0;
                    }
                    if kth_cutoff > 0.0 {
                        let max_w = if all_title {
                            3.0
                        } else if all_tc {
                            2.0
                        } else {
                            1.0
                        };
                        if base_sc + 0.85 * idf_sum * max_w < kth_cutoff {
                            continue;
                        }
                    }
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
                        update_kth_cutoff(&mut top_scores, &mut kth_cutoff, limit, new_sc, base_sc);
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
    tombstones: &RoaringBitmap,
    limit: usize,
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
        if let Some(slot) = facet_bm_out.as_deref_mut() {
            let mut bm = RoaringBitmap::new();
            bm.insert(d);
            *slot = Some(bm);
        }
        return (
            vec![ScoredDoc {
                doc_id: d,
                score: bm25f_score_from_qtf(term_idf, qtf),
                body_pos: None,
                all_terms_matched: true,
            }],
            1,
        );
    }

    let slice = &seg.postings_mmap
        [meta.postings_offset as usize..meta.postings_offset as usize + meta.postings_len as usize];

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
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
        for td in tombstones {
            if tc.advance_to(bp, td) == td {
                dead += 1;
            } else if tc.exhausted {
                break;
            }
        }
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
                    heap.len() == limit && hdr.block_max_score(term_idf) <= threshold;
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
                if can_skip_by_score && heap.len() == limit && sm.max_score <= threshold {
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
                        && heap.len() == limit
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
    for blk_i in 0..meta.block_count {
        // Exact early exit: once `limit` hits reach `sm.max_score`, no later ascending doc can win.
        if can_skip_by_score && heap.len() == limit && sm.max_score <= threshold {
            break;
        }
        let hdr = BlockHeader::read_from(&slice[off..], prev_last, blk_i == 0);
        prev_last = hdr.last_doc;
        let payload = &slice[off + hdr.header_bytes()..];
        off += hdr.total_bytes(payload);

        if field_mask == FieldMask::TitleAndCode && !hdr.has_title_code() {
            continue;
        }
        let non_competitive = heap.len() == limit && hdr.block_max_score(term_idf) <= threshold;
        if can_skip_by_score && non_competitive {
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
                        push_top_k(
                            &mut heap,
                            &mut threshold,
                            limit,
                            fd,
                            bm25f_score_from_qtf(term_idf, tfs_buf[slot]),
                            None,
                            true,
                        );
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
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm);
    }

    (drain_heap_sorted(heap), matched_count)
}

/// Zero-allocation stack-cursor Block-Max WAND for 2-term OR (`family | leave`) with ACL range pushdown.
#[expect(clippy::too_many_arguments, reason = "hot 2-term BMW specialization")]
fn search_or_bmw_2(
    seg: &MmapSegment,
    bp: BitPacker4x,
    m0: ScoredMeta,
    m1: ScoredMeta,
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &RoaringBitmap,
    limit: usize,
) -> (Vec<ScoredDoc>, u64) {
    let has_tombstones = !tombstones.is_empty();
    let mut c0 = PostingCursor::new(&seg.postings_mmap, m0);
    let mut c1 = PostingCursor::new(&seg.postings_mmap, m1);
    let hi_bound = if let Some((lo, hi)) = filter_doc_bounds(filter_bm, filter_range) {
        c0.advance_to(bp, lo);
        c1.advance_to(bp, lo);
        hi
    } else {
        u32::MAX
    };

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let mut eval_count = 0u64;

    loop {
        let d0 = c0.current_doc();
        let d1 = c1.current_doc();
        let min_d = d0.min(d1);
        if min_d == u32::MAX || min_d > hi_bound {
            break;
        }
        let (a, b) = if d0 <= d1 { (&mut c0, &mut c1) } else { (&mut c1, &mut c0) };
        let da = a.current_doc();
        let db = b.current_doc();

        if da == db {
            let max_pair = a.term_max_score + b.term_max_score;
            if heap.len() == limit && max_pair <= threshold {
                break;
            }
            let (bm_a, end_a) = (a.hdr.block_max_score(a.term_idf), a.hdr.last_doc);
            let (bm_b, end_b) = (b.hdr.block_max_score(b.term_idf), b.hdr.last_doc);
            if heap.len() == limit && bm_a + bm_b <= threshold {
                let target = end_a.min(end_b).saturating_add(1).max(da.saturating_add(1));
                a.advance_to(bp, target);
                b.advance_to(bp, target);
                continue;
            }
            if doc_passes_filter(da, filter_bm, filter_range, has_tombstones, tombstones) {
                let sc = a.current_score(bp) + b.current_score(bp);
                eval_count += 1;
                push_top_k(&mut heap, &mut threshold, limit, da, sc, None, true);
            }
            a.next_doc(bp);
            b.next_doc(bp);
        } else if heap.len() < limit || a.term_max_score > threshold {
            let (bm_a, end_a) = (a.hdr.block_max_score(a.term_idf), a.hdr.last_doc);
            if heap.len() == limit && bm_a <= threshold {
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
            if db == u32::MAX || db > hi_bound || a.term_max_score + b.term_max_score <= threshold {
                break;
            }
            let (bm_a, end_a) = a.shallow_seek_block_max(db);
            let (bm_b, end_b) = (b.hdr.block_max_score(b.term_idf), b.hdr.last_doc);
            if bm_a + bm_b <= threshold {
                let target = end_a.min(end_b).saturating_add(1).max(db.saturating_add(1));
                a.advance_to(bp, target);
                b.advance_to(bp, target);
                continue;
            }
            a.advance_to(bp, db);
        }
    }

    (drain_heap_sorted(heap), eval_count)
}

fn search_or_bmw(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[ScoredMeta],
    filter_bm: Option<&RoaringBitmap>,
    filter_range: Option<(u32, u32)>,
    tombstones: &RoaringBitmap,
    limit: usize,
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
    let mut order: Vec<usize> = (0..cursors.len()).collect();

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let mut eval_count = 0u64;

    loop {
        order.sort_unstable_by_key(|&i| cursors[i].current_doc());
        while order
            .last()
            .is_some_and(|&i| cursors[i].exhausted || cursors[i].current_doc() > hi_bound)
        {
            order.pop();
        }
        if order.is_empty() {
            break;
        }

        let mut upper = 0.0f32;
        let mut pivot_pos = None;
        for (pos, &ci) in order.iter().enumerate() {
            upper += cursors[ci].term_max_score;
            if upper > threshold || heap.len() < limit {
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

        if heap.len() == limit && block_max_sum <= threshold {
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
            for &ci in &order[..=p_end] {
                let c = &mut cursors[ci];
                if c.current_doc() == pivot_doc {
                    if passes {
                        score += c.current_score(bp);
                        matched_terms += 1;
                    }
                    c.next_doc(bp);
                }
            }
            if passes {
                eval_count += 1;
                push_top_k(
                    &mut heap,
                    &mut threshold,
                    limit,
                    pivot_doc,
                    score,
                    None,
                    matched_terms == total_terms,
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
    tombstones: &RoaringBitmap,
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

            let mut process =
                |idx: usize,
                 cursors: &mut [PostingCursor<'_>],
                 cursor_heap: &mut BinaryHeap<std::cmp::Reverse<(u32, usize)>>| {
                    let c = &mut cursors[idx];
                    if passes {
                        let qtf = c.current_packed_tf(bp);
                        if field_mask == FieldMask::All || (qtf & 1) != 0 {
                            score += bm25f_score_from_qtf(c.term_idf, qtf);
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
                push_top_k(
                    &mut heap,
                    &mut threshold,
                    limit,
                    min_doc,
                    score,
                    None,
                    matched_terms == total_terms,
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
            for c in &mut cursors {
                if c.current_doc() == min_doc {
                    if passes {
                        let qtf = c.current_packed_tf(bp);
                        if field_mask == FieldMask::All || (qtf & 1) != 0 {
                            score += bm25f_score_from_qtf(c.term_idf, qtf);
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
                push_top_k(
                    &mut heap,
                    &mut threshold,
                    limit,
                    min_doc,
                    score,
                    None,
                    matched_terms == total_terms,
                );
            }
        }
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm);
    }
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
    tombstones: &RoaringBitmap,
    limit: usize,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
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
    let mut threshold = 0.0f32;
    let mut total_hits = 0u64;
    let has_tombstones = !tombstones.is_empty();
    let mut facet_acc = facet_bm_out.is_some().then(RoaringBitmap::new);

    loop {
        let mut target = cursors[0].current_doc();
        if target == u32::MAX || target > hi_bound {
            break;
        }
        let mut matched = true;
        for c in &mut cursors[1..] {
            let d = c.advance_to(bp, target);
            if d == u32::MAX || d > hi_bound {
                if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
                    *slot = Some(bm);
                }
                return (drain_heap_sorted(heap), total_hits);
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
            for c in &mut cursors {
                let qtf = c.current_packed_tf(bp);
                if field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0 {
                    field_ok = false;
                    break;
                }
                score += bm25f_score_from_qtf(c.term_idf, qtf);
            }
            if field_ok {
                total_hits += 1;
                if let Some(ref mut fbm) = facet_acc {
                    fbm.insert(target);
                }
                push_top_k(&mut heap, &mut threshold, limit, target, score, None, true);
            }
        }

        if !need_exact_total && facet_acc.is_none() && heap.len() == limit {
            let max_sum: f32 = cursors.iter().map(|c| c.hdr.block_max_score(c.term_idf)).sum();
            if max_sum <= threshold {
                let min_end = cursors.iter().map(|c| c.hdr.last_doc).min().unwrap_or(target);
                cursors[0].advance_to(bp, min_end.saturating_add(1));
                continue;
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
    tombstones: &RoaringBitmap,
    limit: usize,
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

    let mut df_order: Vec<usize> = (0..metas.len()).collect();
    df_order.sort_unstable_by_key(|&i| metas[i].meta.df);
    let rarest_idx = df_order[0];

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
        .collect();
    if cursors.iter().any(|c| c.exhausted || c.current_doc() > hi_bound) {
        return (Vec::new(), 0);
    }

    let max_possible_score: f32 = cursors.iter().map(|c| c.term_max_score).sum::<f32>() * 2.5;
    let mut pos_caches: Vec<DecodedPosBlock> =
        (0..stems.len()).map(|_| DecodedPosBlock::default()).collect();
    let mut pos_scratch: Vec<Vec<u32>> = (0..stems.len()).map(|_| Vec::with_capacity(8)).collect();

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let mut total_hits = 0u64;
    let has_tombstones = !tombstones.is_empty();
    let mut facet_acc = facet_bm_out.is_some().then(RoaringBitmap::new);
    let need_all_matches = need_exact_total || facet_acc.is_some();
    let mut checked_block_end = 0u32;
    let mut has_checked_block = false;

    'outer: loop {
        if !need_all_matches && heap.len() == limit && threshold >= max_possible_score {
            break;
        }
        let mut target = cursors[rarest_idx].current_doc();
        if target == u32::MAX || target > hi_bound {
            break;
        }

        if !need_all_matches
            && heap.len() == limit
            && (!has_checked_block || target > checked_block_end)
        {
            let mut max_first = target;
            let mut min_end = u32::MAX;
            let mut max_sum = 0.0f32;
            let mut all_have_title = true;
            for c in &mut cursors {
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
            let block_upper = if all_have_title { max_sum * 2.5 } else { max_sum };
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
            let d = cursors[i].advance_to(bp, target);
            if d == u32::MAX || d > hi_bound {
                break 'outer;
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
            for c in &mut cursors {
                let qtf = c.current_packed_tf(bp);
                if (qtf & 2) == 0 {
                    all_in_title = false;
                }
                score += bm25f_score_from_qtf(c.term_idf, qtf);
            }
            let doc_upper = if all_in_title { score * 2.5 } else { score };
            let competitive = need_all_matches || heap.len() < limit || doc_upper > threshold;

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
                    for &k in &df_order {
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
                        let slices: Vec<&[u32]> = pos_scratch.iter().map(Vec::as_slice).collect();
                        match_exact_phrase(&slices)
                    };
                    if let Some((in_title, first_body_pos)) = matched {
                        total_hits += 1;
                        if let Some(ref mut acc) = facet_acc {
                            acc.insert(target);
                        }
                        let final_score = if in_title { score * 2.5 } else { score };
                        push_top_k(
                            &mut heap,
                            &mut threshold,
                            limit,
                            target,
                            final_score,
                            first_body_pos,
                            true,
                        );
                    }
                }
            }
        }

        cursors[rarest_idx].next_doc(bp);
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
    if heap.len() < limit {
        heap.push(ScoredDoc { doc_id, score, body_pos, all_terms_matched });
        if heap.len() == limit {
            *threshold = heap.peek().unwrap().score;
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
            *threshold = heap.peek().unwrap().score;
        }
    }
}

fn drain_heap_sorted(heap: BinaryHeap<ScoredDoc>) -> Vec<ScoredDoc> {
    let mut ranked: Vec<ScoredDoc> = heap.into_vec();
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.doc_id.cmp(&b.doc_id)));
    ranked
}
