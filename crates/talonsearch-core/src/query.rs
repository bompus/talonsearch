use crate::analyzer::{damerau_levenshtein_bounded, highlight_snippet, Analyzer};
use crate::codec::{
    bm25f_score_from_qtf, decode_block_docs, decode_block_positions, decode_block_tfs,
    extract_doc_positions, idf, BlockHeader, DecodedPosBlock, BLOCK_HEADER_BYTES, BLOCK_LEN,
};
use crate::dict::{pack_gram_key, FrontCodedBlockCache, TermMeta};
use crate::doc::{
    FacetCounts, FieldMask, FilterSpec, QueryKind, SearchHit, SearchRequest, SearchResponse,
};
use crate::memtable::{
    best_weighted_proximity, has_exact_phrase, has_exact_phrase_in_field, L0Memtable,
};
use crate::schema::IndexSchema;
use crate::segment::MmapSegment;
use bitpacking::{BitPacker, BitPacker4x};
use roaring::RoaringBitmap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use zstd::dict::DecoderDictionary;

#[derive(Debug, Clone, Copy)]
struct ScoredDoc {
    doc_id: u32,
    score: f32,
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
    pos_cache: DecodedPosBlock,
}

impl<'a> PostingCursor<'a> {
    fn new(postings_mmap: &'a [u8], meta: TermMeta, total_docs: u32) -> Self {
        let term_idf = idf(total_docs, meta.df);
        if meta.is_pulsed() {
            let d = meta.pulsed_doc();
            return Self {
                postings_slice: &[],
                term_idf,
                term_max_score: meta.max_score,
                block_count: 0,
                block_idx: 0,
                block_offset: 0,
                hdr: BlockHeader {
                    first_doc: d,
                    last_doc: d,
                    count: 1,
                    doc_bits: 0,
                    tf_bits: 0,
                    block_max_score: meta.max_score,
                    doc_byte_len: 0,
                    tf_byte_len: 0,
                    pos_offset: 0,
                    pos_byte_len: 0,
                },
                docs: [0; BLOCK_LEN],
                tfs: [0; BLOCK_LEN],
                docs_decoded: true,
                tfs_decoded: true,
                pos_in_block: 0,
                cur_doc: d,
                exhausted: false,
                pulsed: true,
                pulsed_tf: meta.pulsed_tf(),
                pulsed_pos: meta.pulsed_pos(),
                cached_pos_block: u32::MAX,
                pos_cache: DecodedPosBlock::default(),
            };
        }

        let slice = &postings_mmap[meta.postings_offset as usize
            ..meta.postings_offset as usize + meta.postings_len as usize];
        let exhausted = meta.block_count == 0;
        let hdr = if exhausted {
            BlockHeader {
                first_doc: u32::MAX,
                last_doc: u32::MAX,
                count: 0,
                doc_bits: 0,
                tf_bits: 0,
                block_max_score: 0.0,
                doc_byte_len: 0,
                tf_byte_len: 0,
                pos_offset: 0,
                pos_byte_len: 0,
            }
        } else {
            BlockHeader::read_from(&slice[0..BLOCK_HEADER_BYTES])
        };
        let cur_doc = if exhausted { u32::MAX } else { hdr.first_doc };
        Self {
            postings_slice: slice,
            term_idf,
            term_max_score: meta.max_score,
            block_count: meta.block_count,
            block_idx: 0,
            block_offset: 0,
            hdr,
            docs: [0; BLOCK_LEN],
            tfs: [0; BLOCK_LEN],
            docs_decoded: false,
            tfs_decoded: false,
            pos_in_block: 0,
            cur_doc,
            exhausted,
            pulsed: false,
            pulsed_tf: 0,
            pulsed_pos: 0,
            cached_pos_block: u32::MAX,
            pos_cache: DecodedPosBlock::default(),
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
        pos_ddict: Option<&DecoderDictionary<'static>>,
        out: &mut Vec<u32>,
    ) {
        if self.pulsed {
            out.clear();
            out.push(self.pulsed_pos);
            return;
        }
        if self.cached_pos_block != self.block_idx {
            decode_block_positions(
                bp,
                positions_mmap,
                pos_ddict,
                self.hdr.pos_offset,
                self.hdr.pos_byte_len,
                &mut self.pos_cache,
            );
            self.cached_pos_block = self.block_idx;
        }
        extract_doc_positions(&self.pos_cache, self.pos_in_block, out);
    }

    #[inline]
    fn advance_block(&mut self) -> bool {
        if self.pulsed || self.block_idx + 1 >= self.block_count {
            self.exhausted = true;
            self.cur_doc = u32::MAX;
            return false;
        }
        self.block_offset += self.hdr.total_bytes();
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
        if self.pos_in_block >= self.hdr.count as usize {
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
        self.ensure_docs(bp);
        let cnt = self.hdr.count as usize;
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

    fn shallow_seek_block_max(&self, target_doc: u32) -> (f32, u32) {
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
        let mut idx = self.block_idx;
        let mut off = self.block_offset;
        let mut hdr = self.hdr;
        while hdr.last_doc < target_doc {
            if idx + 1 >= self.block_count {
                return (0.0, u32::MAX);
            }
            off += hdr.total_bytes();
            idx += 1;
            hdr = BlockHeader::read_from(&self.postings_slice[off..off + BLOCK_HEADER_BYTES]);
        }
        (hdr.block_max_score, hdr.last_doc)
    }
}

#[inline]
fn is_tombstoned(seg: &MmapSegment, internal_doc: u32, tombstones: &RoaringBitmap) -> bool {
    if tombstones.is_empty() {
        return false;
    }
    u32::try_from(seg.external_id(internal_doc)).is_ok_and(|id32| tombstones.contains(id32))
}

pub fn build_filter_bitmap(seg: &MmapSegment, filter: &FilterSpec) -> Option<RoaringBitmap> {
    if filter.is_empty() {
        return None;
    }
    let mut acc: Option<RoaringBitmap> = None;
    let intersect = |acc: &mut Option<RoaringBitmap>, bm: &RoaringBitmap| match acc {
        None => *acc = Some(bm.clone()),
        Some(existing) => *existing &= bm,
    };

    if let Some(t) = filter.tenant_id {
        match seg.tenants.get(&t) {
            Some(bm) => intersect(&mut acc, bm),
            None => return Some(RoaringBitmap::new()),
        }
    }
    if let Some(ref s) = filter.status {
        match seg.statuses.get(s) {
            Some(bm) => intersect(&mut acc, bm),
            None => return Some(RoaringBitmap::new()),
        }
    }
    if let Some(ref c) = filter.category {
        match seg.categories.get(c) {
            Some(bm) => intersect(&mut acc, bm),
            None => return Some(RoaringBitmap::new()),
        }
    }
    if filter.year_min.is_some() || filter.year_max.is_some() {
        let ymin = filter.year_min.unwrap_or(0);
        let ymax = filter.year_max.unwrap_or(u32::MAX);
        let mut year_union = RoaringBitmap::new();
        for (&y, bm) in &seg.years {
            if y >= ymin && y <= ymax {
                year_union |= bm;
            }
        }
        intersect(&mut acc, &year_union);
    }

    acc
}

pub fn execute_search(
    seg: &MmapSegment,
    l0: &L0Memtable,
    tombstones: &RoaringBitmap,
    schema: &IndexSchema,
    req: &SearchRequest,
) -> SearchResponse {
    let bp = BitPacker4x::new();
    let limit = req.limit.max(1);
    let analyzer = Analyzer::new(schema.stemmer);
    let filter_bm = build_filter_bitmap(seg, &req.filter);
    let filter_empty = filter_bm.as_ref().is_some_and(RoaringBitmap::is_empty);
    let total_corpus_docs = seg.meta.doc_count + l0.len() as u32;

    let mut matched_bitmap_for_facets: Option<RoaringBitmap> = None;

    let (mut hits, mut total_hits) = match &req.query {
        QueryKind::Terms { terms, require_all, field_mask } => {
            let mut stems: Vec<String> = Vec::with_capacity(terms.len());
            let mut has_synonym_expansion = false;
            for t in terms {
                let lower = t.to_ascii_lowercase();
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
            let effective_require_all = *require_all && !has_synonym_expansion;
            let (mut l1_hits, mut total) =
                if filter_empty || stems.is_empty() || seg.meta.doc_count == 0 {
                    (Vec::new(), 0u64)
                } else {
                    search_l1_terms(
                        seg,
                        bp,
                        &stems,
                        effective_require_all,
                        *field_mask,
                        filter_bm.as_ref(),
                        tombstones,
                        limit,
                        req.need_exact_total,
                        req.enable_proximity_boost && !has_synonym_expansion,
                        if req.need_facets { Some(&mut matched_bitmap_for_facets) } else { None },
                    )
                };

            if !l0.is_empty() {
                let l0_hits = l0.search_terms(
                    &stems,
                    effective_require_all,
                    *field_mask,
                    &req.filter,
                    total_corpus_docs,
                );
                total += l0_hits.len() as u64;
                for (ext_id, sc, _) in l0_hits {
                    l1_hits.push(SearchHit { id: ext_id, score: sc, snippet: None });
                }
                l1_hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
                l1_hits.truncate(limit);
            }
            (l1_hits, total)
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
                        filter_bm.as_ref(),
                        tombstones,
                        limit,
                        *highlight_body,
                        req.need_exact_total,
                    )
                };

            if !l0.is_empty() {
                let l0_hits = l0.search_phrase(&stems, &req.filter, total_corpus_docs);
                total += l0_hits.len() as u64;
                for (ext_id, sc, body) in l0_hits {
                    let snip = if *highlight_body {
                        Some(highlight_snippet(&body, &stems, true, schema.stemmer))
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
            let lower = needle.to_ascii_lowercase();
            let mut matched_stems = resolve_infix_stems(seg, &lower, *field_mask);
            l0.collect_infix_stems(&lower, *field_mask, &mut matched_stems);
            let stems: Vec<String> = matched_stems.into_iter().collect();

            let (mut hits, mut total) =
                if filter_empty || stems.is_empty() || seg.meta.doc_count == 0 {
                    (Vec::new(), 0u64)
                } else {
                    search_l1_terms(
                        seg,
                        bp,
                        &stems,
                        false,
                        *field_mask,
                        filter_bm.as_ref(),
                        tombstones,
                        limit,
                        req.need_exact_total,
                        false,
                        if req.need_facets { Some(&mut matched_bitmap_for_facets) } else { None },
                    )
                };

            if !l0.is_empty() && !stems.is_empty() {
                let l0_hits =
                    l0.search_terms(&stems, false, *field_mask, &req.filter, total_corpus_docs);
                total += l0_hits.len() as u64;
                for (ext_id, sc, _) in l0_hits {
                    hits.push(SearchHit { id: ext_id, score: sc, snippet: None });
                }
                hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
                hits.truncate(limit);
            }
            (hits, total)
        }

        QueryKind::Fuzzy { term, max_dist } => {
            let lower = term.to_ascii_lowercase();
            let stem_exact = analyzer.stem_lower(&lower).into_owned();
            let mut candidate_stems: FxHashSet<String> = FxHashSet::default();

            if seg.dict.lookup_term(&stem_exact).is_some() {
                candidate_stems.insert(stem_exact);
            }
            let min_l = lower.len().saturating_sub(*max_dist as usize).min(64);
            let max_l = (lower.len() + *max_dist as usize).min(64);
            let mut surf_cache = FrontCodedBlockCache::default();
            let mut term_buf = Vec::with_capacity(64);
            for l in min_l..=max_l {
                for &sid in &seg.dict.surfaces_by_len[l] {
                    let surf = surf_cache.get(&seg.dict.surfaces, sid);
                    if damerau_levenshtein_bounded(&lower, surf, *max_dist).is_some() {
                        let tid = seg.dict.surface_term_id(sid);
                        candidate_stems
                            .insert(seg.dict.term_str_into(tid, &mut term_buf).to_owned());
                    }
                }
            }
            let stems: Vec<String> = candidate_stems.into_iter().collect();

            let (mut hits, mut total) =
                if filter_empty || stems.is_empty() || seg.meta.doc_count == 0 {
                    (Vec::new(), 0u64)
                } else {
                    search_l1_terms(
                        seg,
                        bp,
                        &stems,
                        false,
                        FieldMask::All,
                        filter_bm.as_ref(),
                        tombstones,
                        limit,
                        req.need_exact_total,
                        false,
                        if req.need_facets { Some(&mut matched_bitmap_for_facets) } else { None },
                    )
                };

            if !l0.is_empty() && !stems.is_empty() {
                let l0_hits =
                    l0.search_terms(&stems, false, FieldMask::All, &req.filter, total_corpus_docs);
                total += l0_hits.len() as u64;
                for (ext_id, sc, _) in l0_hits {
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

fn compute_facets(seg: &MmapSegment, matched: &RoaringBitmap) -> FacetCounts {
    let mut tenants: Vec<(u32, u64)> = seg
        .tenants
        .iter()
        .filter_map(|(&k, bm)| {
            let c = bm.intersection_len(matched);
            (c > 0).then_some((k, c))
        })
        .collect();
    tenants.sort_unstable_by_key(|&(k, _)| k);

    let mut statuses: Vec<(String, u64)> = seg
        .statuses
        .iter()
        .filter_map(|(k, bm)| {
            let c = bm.intersection_len(matched);
            (c > 0).then_some((k.clone(), c))
        })
        .collect();
    statuses.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let mut categories: Vec<(String, u64)> = seg
        .categories
        .iter()
        .filter_map(|(k, bm)| {
            let c = bm.intersection_len(matched);
            (c > 0).then_some((k.clone(), c))
        })
        .collect();
    categories.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let mut years: Vec<(u32, u64)> = seg
        .years
        .iter()
        .filter_map(|(&k, bm)| {
            let c = bm.intersection_len(matched);
            (c > 0).then_some((k, c))
        })
        .collect();
    years.sort_unstable_by_key(|&(k, _)| k);

    FacetCounts { tenants, statuses, categories, years }
}

fn resolve_infix_stems(
    seg: &MmapSegment,
    needle: &str,
    field_mask: FieldMask,
) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    if needle.len() < 2 {
        return out;
    }

    if field_mask == FieldMask::TitleAndCode && needle.is_ascii() && !seg.dict.gram_keys.is_empty()
    {
        let nb = needle.as_bytes();
        let w = if nb.len() >= 3 { 3 } else { 2 };
        let mut lists: Vec<&[u32]> = Vec::new();
        for start in 0..=nb.len() - w {
            let gk = pack_gram_key(&nb[start..start + w]);
            if let Some(ids) = seg.dict.lookup_gram(gk) {
                lists.push(ids);
            } else {
                return out;
            }
        }
        lists.sort_unstable_by_key(|l| l.len());
        let mut cands: Vec<u32> = lists[0].to_vec();
        for l in &lists[1..] {
            cands.retain(|id| l.binary_search(id).is_ok());
            if cands.is_empty() {
                return out;
            }
        }
        let mut surf_cache = FrontCodedBlockCache::default();
        let mut term_buf = Vec::with_capacity(64);
        for sid in cands {
            if surf_cache.get(&seg.dict.surfaces, sid).contains(needle) {
                let tid = seg.dict.surface_term_id(sid);
                out.insert(seg.dict.term_str_into(tid, &mut term_buf).to_owned());
            }
        }
    } else {
        let mut surf_cache = FrontCodedBlockCache::default();
        let mut term_buf = Vec::with_capacity(64);
        for sid in 0..seg.dict.surface_meta.len() as u32 {
            if field_mask == FieldMask::TitleAndCode && !seg.dict.surface_in_title_code(sid) {
                continue;
            }
            if surf_cache.get(&seg.dict.surfaces, sid).contains(needle) {
                let tid = seg.dict.surface_term_id(sid);
                out.insert(seg.dict.term_str_into(tid, &mut term_buf).to_owned());
            }
        }
    }
    out
}

#[expect(clippy::too_many_arguments, reason = "internal query execution helper")]
fn search_l1_terms(
    seg: &MmapSegment,
    bp: BitPacker4x,
    stems: &[String],
    require_all: bool,
    field_mask: FieldMask,
    filter_bm: Option<&RoaringBitmap>,
    tombstones: &RoaringBitmap,
    limit: usize,
    need_exact_total: bool,
    enable_proximity_boost: bool,
    mut facet_bm_out: Option<&mut Option<RoaringBitmap>>,
) -> (Vec<SearchHit>, u64) {
    let mut metas: Vec<TermMeta> = Vec::with_capacity(stems.len());
    for st in stems {
        if let Some((_, m)) = seg.dict.lookup_term(st) {
            metas.push(m);
        } else if require_all {
            return (Vec::new(), 0);
        }
    }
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
        if need_exact_total
            || field_mask == FieldMask::TitleAndCode
            || filter_bm.is_some()
            || !tombstones.is_empty()
            || facet_bm_out.is_some()
        {
            search_or_exact(
                seg,
                bp,
                &metas,
                field_mask,
                filter_bm,
                tombstones,
                collect_limit,
                &mut facet_bm_out,
            )
        } else {
            search_or_bmw(seg, bp, &metas, collect_limit)
        }
    } else {
        search_and(
            seg,
            bp,
            &metas,
            field_mask,
            filter_bm,
            tombstones,
            collect_limit,
            need_exact_total,
            &mut facet_bm_out,
        )
    };

    // Title-weighted proximity boost (title 3x, code 2x, body 1x) on top-64 candidates!
    if enable_proximity_boost && metas.len() >= 2 && !scored_docs.is_empty() {
        let idf_sum: f32 = metas.iter().map(|m| idf(seg.meta.doc_count, m.df)).sum();
        let mut pos_scratch: Vec<Vec<u32>> =
            (0..metas.len()).map(|_| Vec::with_capacity(8)).collect();
        for sd in &mut scored_docs {
            let mut all_have = true;
            for (i, &m) in metas.iter().enumerate() {
                if !seg.fetch_positions_for_doc(m, sd.doc_id, &mut pos_scratch[i]) {
                    all_have = false;
                    break;
                }
            }
            if all_have {
                let slices: Vec<&[u32]> = pos_scratch.iter().map(Vec::as_slice).collect();
                if let Some(weighted_factor) = best_weighted_proximity(&slices) {
                    sd.score += 0.85 * idf_sum * weighted_factor;
                }
            }
        }
        scored_docs
            .sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.doc_id.cmp(&b.doc_id)));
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
    tombstones: &RoaringBitmap,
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
        let sc = bm25f_score_from_qtf(term_idf, qtf);
        return (vec![ScoredDoc { doc_id: d, score: sc }], 1);
    }

    let slice = &seg.postings_mmap
        [meta.postings_offset as usize..meta.postings_offset as usize + meta.postings_len as usize];

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let mut docs_buf = [0u32; BLOCK_LEN];
    let mut tfs_buf = [0u32; BLOCK_LEN];
    let mut facet_acc = if facet_bm_out.is_some() { Some(RoaringBitmap::new()) } else { None };

    let filter_vec: Option<Vec<u32>> = filter_bm.map(|bm| bm.iter().collect());
    let mut fi = 0usize;
    let has_tombstones = !tombstones.is_empty();

    let can_skip_by_score = field_mask == FieldMask::All
        && facet_acc.is_none()
        && !has_tombstones
        && (!need_exact_total || filter_bm.is_none());
    let mut matched_count =
        if field_mask == FieldMask::All && filter_bm.is_none() && !has_tombstones {
            u64::from(meta.df)
        } else {
            0u64
        };

    let mut off = 0usize;
    for _ in 0..meta.block_count {
        let hdr = BlockHeader::read_from(&slice[off..off + BLOCK_HEADER_BYTES]);
        let payload = &slice[off + BLOCK_HEADER_BYTES..];
        off += hdr.total_bytes();

        if let Some(ref fdocs) = filter_vec {
            while fi < fdocs.len() && fdocs[fi] < hdr.first_doc {
                fi += 1;
            }
            if fi >= fdocs.len() {
                break;
            }
            if fdocs[fi] > hdr.last_doc {
                continue;
            }
        }

        if can_skip_by_score && heap.len() == limit && hdr.block_max_score <= threshold {
            continue;
        }

        let cnt = hdr.count as usize;
        decode_block_docs(bp, &hdr, payload, &mut docs_buf);
        decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);

        if let Some(ref fdocs) = filter_vec {
            let mut di = 0;
            let mut local_fi = fi;
            while di < cnt && local_fi < fdocs.len() {
                let d = docs_buf[di];
                let fd = fdocs[local_fi];
                match d.cmp(&fd) {
                    Ordering::Equal => {
                        let qtf = tfs_buf[di];
                        if (field_mask == FieldMask::All || (qtf & 1) != 0)
                            && (!has_tombstones || !is_tombstoned(seg, d, tombstones))
                        {
                            matched_count += 1;
                            if let Some(ref mut fbm) = facet_acc {
                                fbm.insert(d);
                            }
                            let sc = bm25f_score_from_qtf(term_idf, qtf);
                            push_top_k(&mut heap, &mut threshold, limit, d, sc);
                        }
                        di += 1;
                        local_fi += 1;
                    }
                    Ordering::Less => di += 1,
                    Ordering::Greater => local_fi += 1,
                }
            }
            fi = local_fi;
        } else {
            for i in 0..cnt {
                let qtf = tfs_buf[i];
                if field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0 {
                    continue;
                }
                let d = docs_buf[i];
                if has_tombstones && is_tombstoned(seg, d, tombstones) {
                    continue;
                }
                if field_mask == FieldMask::TitleAndCode || has_tombstones {
                    matched_count += 1;
                }
                if let Some(ref mut fbm) = facet_acc {
                    fbm.insert(d);
                }
                let sc = bm25f_score_from_qtf(term_idf, qtf);
                push_top_k(&mut heap, &mut threshold, limit, d, sc);
            }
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
    limit: usize,
) -> (Vec<ScoredDoc>, u64) {
    let mut cursors: Vec<PostingCursor<'_>> = metas
        .iter()
        .map(|&m| PostingCursor::new(&seg.postings_mmap, m, seg.meta.doc_count))
        .filter(|c| !c.exhausted)
        .collect();
    if cursors.is_empty() {
        return (Vec::new(), 0);
    }

    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let mut eval_count = 0u64;

    loop {
        cursors.sort_unstable_by_key(PostingCursor::current_doc);
        while cursors.last().is_some_and(|c| c.exhausted) {
            cursors.pop();
        }
        if cursors.is_empty() {
            break;
        }

        let mut upper = 0.0f32;
        let mut pivot_idx = None;
        for (i, c) in cursors.iter().enumerate() {
            upper += c.term_max_score;
            if upper > threshold || heap.len() < limit {
                pivot_idx = Some(i);
                break;
            }
        }
        let Some(p) = pivot_idx else {
            break;
        };

        let pivot_doc = cursors[p].current_doc();
        if pivot_doc == u32::MAX {
            break;
        }

        let mut p_end = p;
        while p_end + 1 < cursors.len() && cursors[p_end + 1].current_doc() == pivot_doc {
            p_end += 1;
        }

        let mut block_max_sum = 0.0f32;
        let mut min_block_end = u32::MAX;
        for c in &cursors[..=p_end] {
            let (bmax, bend) = c.shallow_seek_block_max(pivot_doc);
            block_max_sum += bmax;
            if bend < min_block_end {
                min_block_end = bend;
            }
        }

        if heap.len() == limit && block_max_sum <= threshold {
            let next_target = if p_end + 1 < cursors.len() {
                (min_block_end.saturating_add(1)).min(cursors[p_end + 1].current_doc())
            } else {
                min_block_end.saturating_add(1)
            };
            let target = next_target.max(pivot_doc.saturating_add(1));
            for c in &mut cursors[..=p_end] {
                c.advance_to(bp, target);
            }
            continue;
        }

        if cursors[0].current_doc() == pivot_doc {
            let mut score = 0.0f32;
            for c in &mut cursors[..=p_end] {
                if c.current_doc() == pivot_doc {
                    score += c.current_score(bp);
                    c.next_doc(bp);
                }
            }
            eval_count += 1;
            push_top_k(&mut heap, &mut threshold, limit, pivot_doc, score);
        } else {
            cursors[0].advance_to(bp, pivot_doc);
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
    tombstones: &RoaringBitmap,
    limit: usize,
    facet_bm_out: &mut Option<&mut Option<RoaringBitmap>>,
) -> (Vec<ScoredDoc>, u64) {
    let mut scores: FxHashMap<u32, f32> = FxHashMap::default();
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
            *scores.entry(d).or_insert(0.0) += bm25f_score_from_qtf(term_idf, qtf);
            continue;
        }

        let slice = &seg.postings_mmap[meta.postings_offset as usize
            ..meta.postings_offset as usize + meta.postings_len as usize];
        let mut off = 0usize;
        for _ in 0..meta.block_count {
            let hdr = BlockHeader::read_from(&slice[off..off + BLOCK_HEADER_BYTES]);
            let payload = &slice[off + BLOCK_HEADER_BYTES..];
            off += hdr.total_bytes();

            let cnt = hdr.count as usize;
            decode_block_docs(bp, &hdr, payload, &mut docs_buf);
            decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
            for i in 0..cnt {
                let qtf = tfs_buf[i];
                if field_mask == FieldMask::TitleAndCode && (qtf & 1) == 0 {
                    continue;
                }
                let d = docs_buf[i];
                if let Some(bm) = filter_bm {
                    if !bm.contains(d) {
                        continue;
                    }
                }
                if has_tombstones && is_tombstoned(seg, d, tombstones) {
                    continue;
                }
                let sc = bm25f_score_from_qtf(term_idf, qtf);
                *scores.entry(d).or_insert(0.0) += sc;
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
    for (d, sc) in scores {
        push_top_k(&mut heap, &mut threshold, limit, d, sc);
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
    tombstones: &RoaringBitmap,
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
    let mut facet_acc = if facet_bm_out.is_some() { Some(RoaringBitmap::new()) } else { None };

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
                push_top_k(&mut heap, &mut threshold, limit, target, score);
            }
        }

        if !need_exact_total && facet_acc.is_none() && heap.len() == limit {
            let max_sum: f32 = cursors.iter().map(|c| c.hdr.block_max_score).sum();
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
    tombstones: &RoaringBitmap,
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

    let rarest_idx = metas.iter().enumerate().min_by_key(|(_, m)| m.df).map_or(0, |(i, _)| i);

    let mut cursors: Vec<PostingCursor<'_>> = metas
        .iter()
        .map(|&m| PostingCursor::new(&seg.postings_mmap, m, seg.meta.doc_count))
        .collect();

    let mut pos_scratch: Vec<Vec<u32>> = (0..stems.len()).map(|_| Vec::with_capacity(8)).collect();
    let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
    let mut threshold = 0.0f32;
    let mut total_hits = 0u64;
    let has_tombstones = !tombstones.is_empty();

    loop {
        let mut target = cursors[rarest_idx].current_doc();
        if target == u32::MAX {
            break;
        }
        let mut aligned = true;
        for (i, c) in cursors.iter_mut().enumerate() {
            if i == rarest_idx {
                continue;
            }
            let d = c.advance_to(bp, target);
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

        let mut score = 0.0f32;
        for c in &mut cursors {
            score += c.current_score(bp);
        }

        let passes_filter = filter_bm.is_none_or(|bm| bm.contains(target))
            && (!has_tombstones || !is_tombstoned(seg, target, tombstones));
        // Account for up to 2.5x title-phrase boost when checking competitiveness
        let competitive = need_exact_total || heap.len() < limit || (score * 2.5) > threshold;

        if passes_filter && competitive {
            for (i, c) in cursors.iter_mut().enumerate() {
                c.current_positions(
                    bp,
                    &seg.positions_mmap,
                    seg.pos_ddict.as_ref(),
                    &mut pos_scratch[i],
                );
            }
            let slices: Vec<&[u32]> = pos_scratch.iter().map(Vec::as_slice).collect();
            if has_exact_phrase(&slices) {
                total_hits += 1;
                let final_score =
                    if has_exact_phrase_in_field(&slices, 0) { score * 2.5 } else { score };
                push_top_k(&mut heap, &mut threshold, limit, target, final_score);
            }
        }

        if !need_exact_total && heap.len() == limit {
            let max_sum: f32 = cursors.iter().map(|c| c.hdr.block_max_score).sum();
            if (max_sum * 2.5) <= threshold {
                let min_end = cursors.iter().map(|c| c.hdr.last_doc).min().unwrap_or(target);
                cursors[rarest_idx].advance_to(bp, min_end.saturating_add(1));
                continue;
            }
        }

        cursors[rarest_idx].next_doc(bp);
    }

    let ranked = drain_heap_sorted(heap);
    let hits = ranked
        .into_iter()
        .map(|sd| {
            let snippet = if highlight_body {
                seg.fetch_stored_doc(sd.doc_id)
                    .map(|doc| highlight_snippet(&doc.body, stems, true, schema.stemmer))
            } else {
                None
            };
            SearchHit { id: seg.external_id(sd.doc_id), score: sd.score, snippet }
        })
        .collect();

    (hits, total_hits)
}

#[inline]
fn push_top_k(
    heap: &mut BinaryHeap<ScoredDoc>,
    threshold: &mut f32,
    limit: usize,
    doc_id: u32,
    score: f32,
) {
    if heap.len() < limit {
        heap.push(ScoredDoc { doc_id, score });
        if heap.len() == limit {
            *threshold = heap.peek().unwrap().score;
        }
    } else if score > *threshold {
        heap.pop();
        heap.push(ScoredDoc { doc_id, score });
        *threshold = heap.peek().unwrap().score;
    }
}

fn drain_heap_sorted(heap: BinaryHeap<ScoredDoc>) -> Vec<ScoredDoc> {
    let mut ranked: Vec<ScoredDoc> = heap.into_vec();
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.doc_id.cmp(&b.doc_id)));
    ranked
}
