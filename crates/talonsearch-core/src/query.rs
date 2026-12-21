use crate::analyzer::{
    damerau_levenshtein_bounded, highlight_snippet, highlight_snippet_at_pos, Analyzer,
};
use crate::codec::{
    bm25f_score_from_qtf, decode_block_docs, decode_block_tfs, extract_doc_positions, idf,
    prepare_block_positions, BlockHeader, DecodedPosBlock, BLOCK_HEADER_BYTES, BLOCK_LEN,
};
use crate::dict::{pack_gram_key, FrontCodedBlockCache, TermMeta};
use crate::doc::{
    FacetCounts, FieldMask, FilterSpec, QueryKind, SearchHit, SearchRequest, SearchResponse,
};
use crate::memtable::{best_weighted_proximity, has_pair_at_delta, match_exact_phrase, L0Memtable};
use crate::schema::IndexSchema;
use crate::segment::MmapSegment;
use bitpacking::{BitPacker, BitPacker4x};
use roaring::RoaringBitmap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BinaryHeap;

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

struct PostingCursor<'a> {
    postings_slice: &'a [u8],
    term_idf: f32,
    term_max_score: f32,
    block_count: u32,
    block_idx: u32,
    block_offset: usize,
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

impl<'a> PostingCursor<'a> {
    fn new(postings_mmap: &'a [u8], meta: TermMeta, total_docs: u32) -> Self {
        let term_idf = idf(total_docs, meta.df);
        let (
            postings_slice,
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
            (&[][..], 0, 0, BlockHeader::new_pulsed(d, qtf), d, false, true, qtf, meta.pulsed_pos())
        } else {
            let slice = &postings_mmap[meta.postings_offset as usize
                ..meta.postings_offset as usize + meta.postings_len as usize];
            let ex = meta.block_count == 0;
            let h = if ex {
                BlockHeader { first_doc: u32::MAX, last_doc: u32::MAX, ..BlockHeader::default() }
            } else {
                BlockHeader::read_from(&slice[0..BLOCK_HEADER_BYTES])
            };
            let cd = if ex { u32::MAX } else { h.first_doc };
            (slice, meta.block_count, meta.positions_offset, h, cd, ex, false, 0, 0)
        };

        Self {
            postings_slice,
            term_idf,
            term_max_score: meta.max_score,
            block_count,
            block_idx: 0,
            block_offset: 0,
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

    #[inline]
    fn ensure_docs(&mut self, bp: BitPacker4x) {
        if !self.docs_decoded && !self.exhausted && !self.pulsed {
            let payload = &self.postings_slice[self.block_offset + BLOCK_HEADER_BYTES..];
            decode_block_docs(bp, &self.hdr, payload, &mut self.docs);
            self.docs_decoded = true;
        }
    }

    #[inline]
    fn ensure_tfs(&mut self, bp: BitPacker4x) {
        if !self.tfs_decoded && !self.exhausted && !self.pulsed {
            let payload = &self.postings_slice[self.block_offset + BLOCK_HEADER_BYTES..];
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
        self.pos_offset += self.hdr.pos_payload_len() as u64;
        self.block_offset +=
            self.hdr.total_bytes(&self.postings_slice[self.block_offset + BLOCK_HEADER_BYTES..]);
        self.block_idx += 1;
        self.hdr = BlockHeader::read_from(
            &self.postings_slice[self.block_offset..self.block_offset + BLOCK_HEADER_BYTES],
        );
        self.docs_decoded = false;
        self.tfs_decoded = false;
        self.pos_in_block = 0;
        self.cur_doc = self.hdr.first_doc;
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
        while self.hdr.last_doc < target {
            if !self.advance_block() {
                return u32::MAX;
            }
        }
        if target <= self.hdr.first_doc && self.pos_in_block == 0 {
            self.cur_doc = self.hdr.first_doc;
            return self.cur_doc;
        }
        // O(1) direct seek on consecutive blocks (`doc_bits == 0`) — zero doc decompression or binary search!
        if self.hdr.doc_bits == 0 {
            let off = (target - self.hdr.first_doc) as usize;
            self.pos_in_block = off;
            self.cur_doc = target;
            return target;
        }
        self.ensure_docs(bp);
        let cnt = self.hdr.count();
        let slice = &self.docs[self.pos_in_block..cnt];
        match slice.binary_search(&target) {
            Ok(off) => {
                self.pos_in_block += off;
                self.cur_doc = self.docs[self.pos_in_block];
                self.cur_doc
            }
            Err(off) => {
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
        }
    }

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
        if self.shallow_idx < self.block_idx {
            self.shallow_idx = self.block_idx;
            self.shallow_off = self.block_offset;
            self.shallow_hdr = self.hdr;
        }
        while self.shallow_hdr.last_doc < target_doc {
            if self.shallow_idx + 1 >= self.block_count {
                return (0.0, u32::MAX);
            }
            self.shallow_off += self
                .shallow_hdr
                .total_bytes(&self.postings_slice[self.shallow_off + BLOCK_HEADER_BYTES..]);
            self.shallow_idx += 1;
            self.shallow_hdr = BlockHeader::read_from(
                &self.postings_slice[self.shallow_off..self.shallow_off + BLOCK_HEADER_BYTES],
            );
        }
        (self.shallow_hdr.block_max_score(self.term_idf), self.shallow_hdr.last_doc)
    }

    /// Shallow block-level seek for pre-decode phrase WAND: returns `(first_doc, last_doc, block_max, has_title)`.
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
        while self.hdr.last_doc < target_doc {
            if !self.advance_block() {
                return None;
            }
        }
        Some((
            self.hdr.first_doc,
            self.hdr.last_doc,
            self.hdr.block_max_score(self.term_idf),
            self.hdr.has_title(),
        ))
    }
}

#[inline]
fn is_tombstoned(seg: &MmapSegment, internal_doc: u32, tombstones: &FxHashSet<u64>) -> bool {
    !tombstones.is_empty() && tombstones.contains(&seg.external_id(internal_doc))
}

/// Zero-clone (when single filter) / smallest-bitmap-first filter intersection with in-place year subtraction.
pub fn build_filter_bitmap<'a>(
    seg: &'a MmapSegment,
    filter: &FilterSpec,
) -> Option<Cow<'a, RoaringBitmap>> {
    if filter.is_empty() {
        return None;
    }
    let mut borrowed: Vec<&'a RoaringBitmap> = Vec::with_capacity(3);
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

    if borrowed.is_empty() {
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

    // Intersect smallest non-year bitmaps FIRST before touching the wide `years` buckets!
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
            // Subtract excluded years in-place — zero temporary union bitmap allocation!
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

#[expect(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    reason = "internal L1+L0 stem execution helper"
)]
fn execute_stem_search(
    seg: &MmapSegment,
    l0: &L0Memtable,
    tombstones: &FxHashSet<u64>,
    bp: BitPacker4x,
    stems: &[String],
    require_all: bool,
    field_mask: FieldMask,
    filter: &FilterSpec,
    filter_bm: Option<&RoaringBitmap>,
    filter_empty: bool,
    limit: usize,
    total_corpus_docs: u32,
    need_exact_total: bool,
    enable_proximity_boost: bool,
    facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<SearchHit>, u64) {
    let mut metas: Vec<TermMeta> = Vec::with_capacity(stems.len());
    if !filter_empty && seg.meta.doc_count > 0 {
        for st in stems {
            if let Some((_, m)) = seg.dict.lookup_term(st) {
                metas.push(m);
            } else if require_all {
                metas.clear();
                break;
            }
        }
    }
    let (mut hits, mut total) = if metas.is_empty() {
        (Vec::new(), 0u64)
    } else {
        search_l1_metas(
            seg,
            bp,
            &metas,
            require_all,
            field_mask,
            filter_bm,
            tombstones,
            limit,
            need_exact_total,
            enable_proximity_boost,
            facet_bm_out,
        )
    };

    if !l0.is_empty() && !stems.is_empty() {
        let l0_hits = l0.search_terms(stems, require_all, field_mask, filter, total_corpus_docs);
        total += l0_hits.len() as u64;
        for (ext_id, sc) in l0_hits {
            hits.push(SearchHit { id: ext_id, score: sc, snippet: None });
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
        hits.truncate(limit);
    }
    (hits, total)
}

#[expect(clippy::implicit_hasher, reason = "internal engine always uses FxHashSet")]
pub fn execute_search(
    seg: &MmapSegment,
    l0: &L0Memtable,
    tombstones: &FxHashSet<u64>,
    schema: &IndexSchema,
    req: &SearchRequest,
) -> SearchResponse {
    let bp = BitPacker4x::new();
    let limit = req.limit.max(1);
    let analyzer = Analyzer::new(schema.stemmer);
    let filter_bm = build_filter_bitmap(seg, &req.filter);
    let filter_ref = filter_bm.as_deref();
    let filter_empty = filter_ref.is_some_and(RoaringBitmap::is_empty);
    let total_corpus_docs = seg.meta.doc_count + l0.len() as u32;

    let mut matched_bitmap_for_facets: Option<RoaringBitmap> = None;

    let (mut hits, mut total_hits) = match &req.query {
        QueryKind::Terms { terms, require_all, field_mask } => {
            // Zero-allocation fast path for single-term queries when no synonyms & empty L0.
            if schema.synonyms.is_empty() && terms.len() == 1 && l0.is_empty() {
                if filter_empty || seg.meta.doc_count == 0 {
                    (Vec::new(), 0u64)
                } else {
                    let raw = terms[0].as_str();
                    let lower = if raw.bytes().all(|b| !b.is_ascii_uppercase() && b < 0x80) {
                        Cow::Borrowed(raw)
                    } else {
                        Cow::Owned(raw.to_lowercase())
                    };
                    let found = analyzer.with_stem_lower(&lower, |stem| seg.dict.lookup_term(stem));
                    if let Some((_, meta)) = found {
                        search_l1_metas(
                            seg,
                            bp,
                            &[meta],
                            *require_all,
                            *field_mask,
                            filter_ref,
                            tombstones,
                            limit,
                            req.need_exact_total,
                            false,
                            req.need_facets.then_some(&mut matched_bitmap_for_facets),
                        )
                    } else {
                        (Vec::new(), 0u64)
                    }
                }
            } else {
                let mut stems: Vec<String> = Vec::with_capacity(terms.len());
                let mut has_synonym_expansion = false;
                for t in terms {
                    let lower = t.to_lowercase();
                    if schema.synonyms.is_empty() {
                        let st = analyzer.stem_lower(&lower).into_owned();
                        if !stems.contains(&st) {
                            stems.push(st);
                        }
                    } else {
                        let expanded = schema.expand_synonyms(&lower);
                        if expanded.len() > 1 {
                            has_synonym_expansion = true;
                        }
                        for e in expanded {
                            let st = analyzer.stem_lower(&e).into_owned();
                            if !stems.contains(&st) {
                                stems.push(st);
                            }
                        }
                    }
                }
                execute_stem_search(
                    seg,
                    l0,
                    tombstones,
                    bp,
                    &stems,
                    *require_all && !has_synonym_expansion,
                    *field_mask,
                    &req.filter,
                    filter_ref,
                    filter_empty,
                    limit,
                    total_corpus_docs,
                    req.need_exact_total,
                    req.enable_proximity_boost && !has_synonym_expansion,
                    req.need_facets.then_some(&mut matched_bitmap_for_facets),
                )
            }
        }

        QueryKind::Phrase { terms, highlight_body } => {
            let stems: Vec<String> = terms.iter().map(|t| analyzer.stem_owned(t)).collect();
            let (mut hits, mut total) =
                if filter_empty || stems.is_empty() || seg.meta.doc_count == 0 {
                    (Vec::new(), 0u64)
                } else {
                    search_l1_phrase(
                        seg,
                        bp,
                        &stems,
                        schema,
                        filter_ref,
                        tombstones,
                        limit,
                        *highlight_body,
                        req.need_exact_total,
                    )
                };

            if !l0.is_empty() {
                let l0_hits = l0.search_phrase(&stems, &req.filter, total_corpus_docs);
                total += l0_hits.len() as u64;
                for (ext_id, sc, body, body_pos) in l0_hits {
                    let snip = if *highlight_body {
                        Some(
                            body_pos
                                .and_then(|pos| highlight_snippet_at_pos(&body, pos, stems.len()))
                                .unwrap_or_else(|| {
                                    highlight_snippet(&body, &stems, true, schema.stemmer)
                                }),
                        )
                    } else {
                        None
                    };
                    hits.push(SearchHit { id: ext_id, score: sc, snippet: snip });
                }
                hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
                hits.truncate(limit);
            }
            (hits, total)
        }

        QueryKind::Infix { needle, field_mask } => {
            let lower = needle.to_lowercase();
            let tids = resolve_infix_tids(seg, &lower, *field_mask);
            let metas: Vec<TermMeta> =
                tids.iter().map(|&tid| seg.dict.term_metas[tid as usize]).collect();
            let (mut hits, mut total) =
                if filter_empty || metas.is_empty() || seg.meta.doc_count == 0 {
                    (Vec::new(), 0u64)
                } else {
                    search_l1_metas(
                        seg,
                        bp,
                        &metas,
                        false,
                        *field_mask,
                        filter_ref,
                        tombstones,
                        limit,
                        req.need_exact_total,
                        false,
                        req.need_facets.then_some(&mut matched_bitmap_for_facets),
                    )
                };

            if !l0.is_empty() {
                let mut l0_stems = FxHashSet::default();
                l0.collect_infix_stems(&lower, *field_mask, &mut l0_stems);
                if !l0_stems.is_empty() {
                    let stems_vec: Vec<String> = l0_stems.into_iter().collect();
                    let l0_hits = l0.search_terms(
                        &stems_vec,
                        false,
                        *field_mask,
                        &req.filter,
                        total_corpus_docs,
                    );
                    total += l0_hits.len() as u64;
                    for (ext_id, sc) in l0_hits {
                        hits.push(SearchHit { id: ext_id, score: sc, snippet: None });
                    }
                    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
                    hits.truncate(limit);
                }
            }
            (hits, total)
        }

        QueryKind::Fuzzy { term, max_dist } => {
            let lower = term.to_lowercase();
            let tids = resolve_fuzzy_tids(seg, analyzer, &lower, *max_dist);
            let metas: Vec<TermMeta> =
                tids.iter().map(|&tid| seg.dict.term_metas[tid as usize]).collect();
            let (mut hits, mut total) =
                if filter_empty || metas.is_empty() || seg.meta.doc_count == 0 {
                    (Vec::new(), 0u64)
                } else {
                    search_l1_metas(
                        seg,
                        bp,
                        &metas,
                        false,
                        FieldMask::All,
                        filter_ref,
                        tombstones,
                        limit,
                        req.need_exact_total,
                        false,
                        req.need_facets.then_some(&mut matched_bitmap_for_facets),
                    )
                };

            if !l0.is_empty() {
                let mut l0_stems = FxHashSet::default();
                l0_stems.insert(analyzer.stem_lower(&lower).into_owned());
                l0.collect_fuzzy_stems(&lower, *max_dist, &mut l0_stems);
                let stems_vec: Vec<String> = l0_stems.into_iter().collect();
                let l0_hits = l0.search_terms(
                    &stems_vec,
                    false,
                    FieldMask::All,
                    &req.filter,
                    total_corpus_docs,
                );
                total += l0_hits.len() as u64;
                for (ext_id, sc) in l0_hits {
                    hits.push(SearchHit { id: ext_id, score: sc, snippet: None });
                }
                hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
                hits.truncate(limit);
            }
            (hits, total)
        }
    };

    let facets = if req.need_facets {
        matched_bitmap_for_facets.map(|bm| compute_facets(seg, &bm))
    } else {
        None
    };

    if !l0.is_empty() && hits.len() > 1 {
        let mut seen = FxHashSet::default();
        hits.retain(|h| seen.insert(h.id));
        if total_hits < hits.len() as u64 {
            total_hits = hits.len() as u64;
        }
    }

    SearchResponse { hits, total_hits, facets }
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
        let mut lists: Vec<&[u32]> = Vec::new();
        for start in 0..=nb.len() - w {
            let gk = pack_gram_key(&nb[start..start + w]);
            if let Some(ids) = infix.lookup_gram(gk) {
                lists.push(ids);
            } else {
                return tids;
            }
        }
        lists.sort_unstable_by_key(|l| l.len());
        let mut cands: Vec<u32> = lists[0].to_vec();
        for l in &lists[1..] {
            cands.retain(|id| l.binary_search(id).is_ok());
            if cands.is_empty() {
                return tids;
            }
        }
        let mut surf_cache = FrontCodedBlockCache::default();
        for sid in cands {
            if surf_cache.get(&infix.surfaces, sid).contains(needle) {
                let tid = infix.surface_term_id(sid);
                if !tids.contains(&tid) {
                    tids.push(tid);
                }
            }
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
                    let tid = infix.surface_term_id(sid);
                    if !tids.contains(&tid) {
                        tids.push(tid);
                    }
                }
            },
        );
    }
    tids
}

fn resolve_fuzzy_tids(
    seg: &MmapSegment,
    analyzer: Analyzer,
    lower: &str,
    max_dist: u8,
) -> Vec<u32> {
    let mut tids: Vec<u32> = Vec::new();
    let mut push_tid = |tid: u32| {
        if !tids.contains(&tid) {
            tids.push(tid);
        }
    };

    analyzer.with_stem_lower(lower, |stem| {
        if let Some((tid, _)) = seg.dict.lookup_term(stem) {
            push_tid(tid);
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
                push_tid(infix.surface_term_id(sid));
            }
        });

        let mut probe = Vec::with_capacity(bytes.len() + 1);
        if bytes.len() >= 2 {
            if let Some(sid) = infix.surfaces.lookup(&bytes[1..]) {
                push_tid(infix.surface_term_id(sid));
            }
            if bytes[0] != bytes[1] {
                probe.clear();
                probe.push(bytes[1]);
                probe.push(bytes[0]);
                probe.extend_from_slice(&bytes[2..]);
                if let Some(sid) = infix.surfaces.lookup(&probe) {
                    push_tid(infix.surface_term_id(sid));
                }
            }
        }
        let has_digit = bytes.iter().any(u8::is_ascii_digit);
        for c in b'a'..=b'z' {
            if c == bytes[0] {
                continue;
            }
            probe.clear();
            probe.push(c);
            probe.extend_from_slice(&bytes[1..]);
            if let Some(sid) = infix.surfaces.lookup(&probe) {
                push_tid(infix.surface_term_id(sid));
            }
            probe.clear();
            probe.push(c);
            probe.extend_from_slice(bytes);
            if let Some(sid) = infix.surfaces.lookup(&probe) {
                push_tid(infix.surface_term_id(sid));
            }
        }
        if has_digit {
            for c in b'0'..=b'9' {
                if c == bytes[0] {
                    continue;
                }
                probe.clear();
                probe.push(c);
                probe.extend_from_slice(&bytes[1..]);
                if let Some(sid) = infix.surfaces.lookup(&probe) {
                    push_tid(infix.surface_term_id(sid));
                }
                probe.clear();
                probe.push(c);
                probe.extend_from_slice(bytes);
                if let Some(sid) = infix.surfaces.lookup(&probe) {
                    push_tid(infix.surface_term_id(sid));
                }
            }
        }
    } else {
        infix.surfaces.for_each_in_blocks(
            0,
            infix.surfaces.block_count(),
            min_l,
            max_l,
            |sid, surf| {
                if damerau_levenshtein_bounded(lower, surf, max_dist).is_some() {
                    push_tid(infix.surface_term_id(sid));
                }
            },
        );
    }
    tids
}

#[expect(clippy::too_many_arguments, reason = "internal query execution helper")]
fn search_l1_metas(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[TermMeta],
    require_all: bool,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    tombstones: &FxHashSet<u64>,
    limit: usize,
    need_exact_total: bool,
    enable_proximity_boost: bool,
    mut facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<SearchHit>, u64) {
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
                tombstones,
                collect_limit,
                &mut facet_bm_out,
            )
        } else {
            search_or_bmw(seg, bp, metas, filter_bm, tombstones, collect_limit)
        }
    } else {
        search_and(
            seg,
            bp,
            metas,
            field_mask,
            filter_bm,
            tombstones,
            collect_limit,
            need_exact_total,
            &mut facet_bm_out,
        )
    };

    // Title-weighted proximity boost (title 3x, code 2x, body 1x) via rarest-first aligned cursors!
    if enable_proximity_boost && metas.len() >= 2 && metas.len() <= 16 && !scored_docs.is_empty() {
        let mut by_doc: Vec<(u32, usize)> = scored_docs
            .iter()
            .enumerate()
            .filter(|(_, sd)| sd.all_terms_matched)
            .map(|(i, sd)| (sd.doc_id, i))
            .collect();
        if !by_doc.is_empty() {
            let idf_sum: f32 = metas.iter().map(|m| idf(seg.meta.doc_count, m.df)).sum();
            by_doc.sort_unstable_by_key(|&(doc_id, _)| doc_id);

            let mut df_order: Vec<usize> = (0..metas.len()).collect();
            df_order.sort_unstable_by_key(|&i| metas[i].df);

            let mut cursors: Vec<PostingCursor<'_>> = metas
                .iter()
                .map(|&m| PostingCursor::new(&seg.postings_mmap, m, seg.meta.doc_count))
                .collect();
            let mut pos_caches: Vec<DecodedPosBlock> =
                (0..metas.len()).map(|_| DecodedPosBlock::default()).collect();
            let mut pos_scratch: Vec<Vec<u32>> =
                (0..metas.len()).map(|_| Vec::with_capacity(8)).collect();

            for (doc_id, sd_idx) in by_doc {
                // Align ALL cursors rarest-first BEFORE decoding any position blocks!
                let mut all_have = true;
                for &i in &df_order {
                    if cursors[i].advance_to(bp, doc_id) != doc_id {
                        all_have = false;
                        break;
                    }
                }
                if !all_have {
                    continue;
                }
                for i in 0..metas.len() {
                    cursors[i].current_positions(
                        bp,
                        &seg.positions_mmap,
                        &mut pos_caches[i],
                        &mut pos_scratch[i],
                    );
                }
                let mut slices = [&[][..]; 16];
                for i in 0..metas.len() {
                    slices[i] = pos_scratch[i].as_slice();
                }
                if let Some(weighted_factor) = best_weighted_proximity(&slices[..metas.len()]) {
                    scored_docs[sd_idx].score += 0.85 * idf_sum * weighted_factor;
                }
            }
            scored_docs
                .sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.doc_id.cmp(&b.doc_id)));
        }
        scored_docs.truncate(limit);
    }

    let hits = scored_docs
        .into_iter()
        .map(|sd| SearchHit { id: seg.external_id(sd.doc_id), score: sd.score, snippet: None })
        .collect();
    (hits, total)
}

#[expect(clippy::too_many_arguments, reason = "internal single-term scorer")]
fn search_single_term(
    seg: &MmapSegment,
    bp: BitPacker4x,
    meta: TermMeta,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    tombstones: &FxHashSet<u64>,
    limit: usize,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let term_idf = idf(seg.meta.doc_count, meta.df);

    if meta.is_pulsed() {
        let d = meta.pulsed_doc();
        let qtf = meta.pulsed_tf();
        if (field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0)
            || filter_bm.is_some_and(|bm| !bm.contains(d))
            || is_tombstoned(seg, d, tombstones)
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

    let can_skip_by_score = field_mask == FieldMask::All
        && facet_acc.is_none()
        && (!need_exact_total || (filter_bm.is_none() && !has_tombstones));
    let mut matched_count =
        if field_mask == FieldMask::All && filter_bm.is_none() && !has_tombstones {
            u64::from(meta.df)
        } else {
            0u64
        };
    let count_each = field_mask == FieldMask::TitleAndCode || filter_bm.is_some() || has_tombstones;

    if let Some(fbm) = filter_bm {
        if fbm.len() * 2 < u64::from(meta.df) {
            let mut cursor = PostingCursor::new(&seg.postings_mmap, meta, seg.meta.doc_count);
            for fd in fbm {
                if cursor.advance_to(bp, fd) == fd {
                    if has_tombstones && is_tombstoned(seg, fd, tombstones) {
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
    for _ in 0..meta.block_count {
        let hdr = BlockHeader::read_from(&slice[off..off + BLOCK_HEADER_BYTES]);
        let payload = &slice[off + BLOCK_HEADER_BYTES..];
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
                && hdr.doc_bits == 0
                && field_mask == FieldMask::All
                && !has_tombstones
                && facet_acc.is_none()
            {
                matched_count += rc;
                continue;
            }
        }

        let cnt = hdr.count();
        decode_block_docs(bp, &hdr, payload, &mut docs_buf);
        if non_competitive && field_mask == FieldMask::All {
            for &d in &docs_buf[..cnt] {
                if filter_bm.is_some_and(|bm| !bm.contains(d)) {
                    continue;
                }
                if has_tombstones && is_tombstoned(seg, d, tombstones) {
                    continue;
                }
                if count_each {
                    matched_count += 1;
                }
                if let Some(ref mut fbm) = facet_acc {
                    fbm.insert(d);
                }
            }
            continue;
        }

        decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
        for i in 0..cnt {
            let d = docs_buf[i];
            if filter_bm.is_some_and(|bm| !bm.contains(d)) {
                continue;
            }
            let qtf = tfs_buf[i];
            if field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0 {
                continue;
            }
            if has_tombstones && is_tombstoned(seg, d, tombstones) {
                continue;
            }
            if count_each {
                matched_count += 1;
            }
            if let Some(ref mut fbm) = facet_acc {
                fbm.insert(d);
            }
            push_top_k(
                &mut heap,
                &mut threshold,
                limit,
                d,
                bm25f_score_from_qtf(term_idf, qtf),
                None,
                true,
            );
        }
    }

    if let (Some(slot), Some(bm)) = (facet_bm_out.as_deref_mut(), facet_acc) {
        *slot = Some(bm);
    }

    (drain_heap_sorted(heap), matched_count)
}

fn search_or_bmw(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[TermMeta],
    filter_bm: Option<&RoaringBitmap>,
    tombstones: &FxHashSet<u64>,
    limit: usize,
) -> (Vec<ScoredDoc>, u64) {
    let total_terms = metas.len();
    let has_tombstones = !tombstones.is_empty();
    let mut cursors: Vec<PostingCursor<'_>> = metas
        .iter()
        .map(|&m| PostingCursor::new(&seg.postings_mmap, m, seg.meta.doc_count))
        .filter(|c| !c.exhausted)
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
        while order.last().is_some_and(|&i| cursors[i].exhausted) {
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
        if pivot_doc == u32::MAX {
            break;
        }

        let mut p_end = p;
        while p_end + 1 < order.len() && cursors[order[p_end + 1]].current_doc() == pivot_doc {
            p_end += 1;
        }

        let mut block_max_sum = 0.0f32;
        let mut min_block_end = u32::MAX;
        for &ci in &order[..=p_end] {
            let (bmax, bend) = cursors[ci].shallow_seek_block_max(pivot_doc);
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
            let passes = filter_bm.is_none_or(|bm| bm.contains(pivot_doc))
                && (!has_tombstones || !is_tombstoned(seg, pivot_doc, tombstones));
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

#[expect(clippy::too_many_arguments, reason = "internal OR exact scorer")]
fn search_or_exact(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[TermMeta],
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    tombstones: &FxHashSet<u64>,
    limit: usize,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let total_terms = metas.len();
    let mut scores: FxHashMap<u32, (f32, usize)> = FxHashMap::default();
    let mut docs_buf = [0u32; BLOCK_LEN];
    let mut tfs_buf = [0u32; BLOCK_LEN];
    let has_tombstones = !tombstones.is_empty();

    for &meta in metas {
        let term_idf = idf(seg.meta.doc_count, meta.df);
        if meta.is_pulsed() {
            let d = meta.pulsed_doc();
            let qtf = meta.pulsed_tf();
            if (field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0)
                || filter_bm.is_some_and(|bm| !bm.contains(d))
                || (has_tombstones && is_tombstoned(seg, d, tombstones))
            {
                continue;
            }
            let e = scores.entry(d).or_insert((0.0, 0));
            e.0 += bm25f_score_from_qtf(term_idf, qtf);
            e.1 += 1;
            continue;
        }

        let slice = &seg.postings_mmap[meta.postings_offset as usize
            ..meta.postings_offset as usize + meta.postings_len as usize];
        let mut off = 0usize;
        for _ in 0..meta.block_count {
            let hdr = BlockHeader::read_from(&slice[off..off + BLOCK_HEADER_BYTES]);
            let payload = &slice[off + BLOCK_HEADER_BYTES..];
            off += hdr.total_bytes(payload);
            if field_mask == FieldMask::TitleAndCode && !hdr.has_title_code() {
                continue;
            }
            if let Some(fbm) = filter_bm {
                if fbm.range_cardinality(hdr.first_doc..=hdr.last_doc) == 0 {
                    continue;
                }
            }

            let cnt = hdr.count();
            decode_block_docs(bp, &hdr, payload, &mut docs_buf);
            decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
            for i in 0..cnt {
                let d = docs_buf[i];
                if filter_bm.is_some_and(|bm| !bm.contains(d)) {
                    continue;
                }
                let qtf = tfs_buf[i];
                if field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0 {
                    continue;
                }
                if has_tombstones && is_tombstoned(seg, d, tombstones) {
                    continue;
                }
                let e = scores.entry(d).or_insert((0.0, 0));
                e.0 += bm25f_score_from_qtf(term_idf, qtf);
                e.1 += 1;
            }
        }
    }

    if let Some(slot) = facet_bm_out.as_deref_mut() {
        let mut bm = RoaringBitmap::new();
        for &d in scores.keys() {
            bm.insert(d);
        }
        *slot = Some(bm);
    }

    let total_hits = scores.len() as u64;
    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    for (d, (sc, cnt)) in scores {
        push_top_k(&mut heap, &mut threshold, limit, d, sc, None, cnt == total_terms);
    }
    (drain_heap_sorted(heap), total_hits)
}

#[expect(clippy::too_many_arguments, reason = "internal AND scorer")]
fn search_and(
    seg: &MmapSegment,
    bp: BitPacker4x,
    metas: &[TermMeta],
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    tombstones: &FxHashSet<u64>,
    limit: usize,
    need_exact_total: bool,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let mut sorted_metas = metas.to_vec();
    sorted_metas.sort_unstable_by_key(|m| m.df);
    let mut cursors: Vec<PostingCursor<'_>> = sorted_metas
        .iter()
        .map(|&m| PostingCursor::new(&seg.postings_mmap, m, seg.meta.doc_count))
        .collect();

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let mut total_hits = 0u64;
    let has_tombstones = !tombstones.is_empty();
    let mut facet_acc = facet_bm_out.is_some().then(RoaringBitmap::new);

    loop {
        let mut target = cursors[0].current_doc();
        if target == u32::MAX {
            break;
        }
        let mut matched = true;
        for c in &mut cursors[1..] {
            let d = c.advance_to(bp, target);
            if d == u32::MAX {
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

        if filter_bm.is_none_or(|bm| bm.contains(target))
            && (!has_tombstones || !is_tombstoned(seg, target, tombstones))
        {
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

#[expect(clippy::too_many_arguments, reason = "internal phrase scorer")]
fn search_l1_phrase(
    seg: &MmapSegment,
    bp: BitPacker4x,
    stems: &[String],
    schema: &IndexSchema,
    filter_bm: Option<&RoaringBitmap>,
    tombstones: &FxHashSet<u64>,
    limit: usize,
    highlight_body: bool,
    need_exact_total: bool,
) -> (Vec<SearchHit>, u64) {
    let mut metas = Vec::with_capacity(stems.len());
    for st in stems {
        match seg.dict.lookup_term(st) {
            Some((_, m)) => metas.push(m),
            None => return (Vec::new(), 0),
        }
    }

    let mut df_order: Vec<usize> = (0..metas.len()).collect();
    df_order.sort_unstable_by_key(|&i| metas[i].df);
    let rarest_idx = df_order[0];

    let mut cursors: Vec<PostingCursor<'_>> = metas
        .iter()
        .map(|&m| PostingCursor::new(&seg.postings_mmap, m, seg.meta.doc_count))
        .collect();
    let mut pos_caches: Vec<DecodedPosBlock> =
        (0..stems.len()).map(|_| DecodedPosBlock::default()).collect();
    let mut pos_scratch: Vec<Vec<u32>> = (0..stems.len()).map(|_| Vec::with_capacity(8)).collect();

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let mut total_hits = 0u64;
    let has_tombstones = !tombstones.is_empty();
    let mut checked_block_end = 0u32;
    let mut has_checked_block = false;

    loop {
        let mut target = cursors[rarest_idx].current_doc();
        if target == u32::MAX {
            break;
        }

        if !need_exact_total
            && heap.len() == limit
            && (!has_checked_block || target > checked_block_end)
        {
            let mut max_first = target;
            let mut min_end = u32::MAX;
            let mut max_sum = 0.0f32;
            let mut all_have_title = true;
            let mut any_exhausted = false;
            for c in &mut cursors {
                if let Some((fdoc, ldoc, bmax, has_title)) = c.shallow_seek_block_phrase(target) {
                    if fdoc > max_first {
                        max_first = fdoc;
                    }
                    if ldoc < min_end {
                        min_end = ldoc;
                    }
                    max_sum += bmax;
                    all_have_title &= has_title;
                } else {
                    any_exhausted = true;
                    break;
                }
            }
            if any_exhausted {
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
            if d == u32::MAX {
                break;
            }
            if d > target {
                target = d;
                aligned = false;
                break;
            }
        }
        if cursors.iter().any(|c| c.exhausted) {
            break;
        }
        if !aligned {
            cursors[rarest_idx].advance_to(bp, target);
            continue;
        }

        let passes_filter = filter_bm.is_none_or(|bm| bm.contains(target))
            && (!has_tombstones || !is_tombstoned(seg, target, tombstones));
        if passes_filter {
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
            let competitive = need_exact_total || heap.len() < limit || doc_upper > threshold;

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

    let ranked = drain_heap_sorted(heap);
    let mut hits: Vec<SearchHit> = ranked
        .iter()
        .map(|sd| SearchHit { id: seg.external_id(sd.doc_id), score: sd.score, snippet: None })
        .collect();

    if highlight_body && !ranked.is_empty() {
        let mut fetch_order: Vec<usize> = (0..ranked.len()).collect();
        fetch_order.sort_unstable_by_key(|&i| ranked[i].doc_id);
        for i in fetch_order {
            let sd = ranked[i];
            hits[i].snippet = seg.fetch_stored_body_with(sd.doc_id, |body| {
                sd.body_pos
                    .and_then(|pos| highlight_snippet_at_pos(body, pos, stems.len()))
                    .unwrap_or_else(|| highlight_snippet(body, stems, true, schema.stemmer))
            });
        }
    }

    (hits, total_hits)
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
    } else if let Some(top) = heap.peek() {
        if score > top.score || (score.to_bits() == top.score.to_bits() && doc_id < top.doc_id) {
            heap.pop();
            heap.push(ScoredDoc { doc_id, score, body_pos, all_terms_matched });
            *threshold = heap.peek().unwrap().score;
        }
    }
}

fn drain_heap_sorted(heap: BinaryHeap<ScoredDoc>) -> Vec<ScoredDoc> {
    let mut ranked: Vec<ScoredDoc> = heap.into_vec();
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.doc_id.cmp(&b.doc_id)));
    ranked
}
