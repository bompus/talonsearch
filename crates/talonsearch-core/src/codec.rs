use crate::schema::IndexSchema;
use bitpacking::{BitPacker, BitPacker4x};
use std::cell::RefCell;
use std::fmt;
use zstd::dict::{DecoderDictionary, EncoderDictionary};

pub const BLOCK_LEN: usize = BitPacker4x::BLOCK_LEN; // 128
pub const BLOCK_HEADER_BYTES: usize = 32;
pub const VARINT_MODE: u8 = 255;

/// Top 2 bits of `BlockHeader::pos_byte_len` tag the position block encoding.
pub const POS_TAG_SHIFT: u32 = 30;
pub const POS_LEN_MASK: u32 = (1u32 << POS_TAG_SHIFT) - 1;
pub const POS_TAG_RAW: u32 = 0 << POS_TAG_SHIFT;
pub const POS_TAG_ZSTD: u32 = 1 << POS_TAG_SHIFT;
pub const POS_TAG_ZSTD_DICT: u32 = 2 << POS_TAG_SHIFT;
pub const POS_TAG_BP128: u32 = 3 << POS_TAG_SHIFT;

pub const BM25_K1: f32 = 1.2;
pub const B_TITLE: f32 = 0.50;
pub const B_CODE: f32 = 0.30;
pub const B_BODY: f32 = 0.75;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PosCodecMode {
    /// Zstd level 1 per 128-doc position block (reused thread-local ZSTD_DCtx).
    Zstd1,
    /// Zstd level 3 with trained 32 KiB segment position dictionary (default; smallest & fast).
    ZstdDict3,
    /// Pure SIMD-BP128 packed position deltas + varint doc counts (zero zstd on positions).
    Bp128,
}

impl PosCodecMode {
    pub fn from_env() -> Self {
        match std::env::var("TALON_POS_CODEC").ok().as_deref() {
            Some("zstd1") => Self::Zstd1,
            Some("bp128" | "simd") => Self::Bp128,
            _ => Self::ZstdDict3,
        }
    }
}

pub fn cold_zstd_level_from_env() -> i32 {
    std::env::var("TALON_COLD_ZSTD_LEVEL")
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .map_or(9, |l| l.clamp(1, 19))
}

thread_local! {
    static ZSTD_DCTX: RefCell<zstd::zstd_safe::DCtx<'static>> =
        RefCell::new(zstd::zstd_safe::DCtx::create());
}

/// Zero-allocation-context zstd decompression into `out`, reusing a thread-local `ZSTD_DCtx`
/// and optional pre-parsed `ZSTD_DDict`.
pub fn zstd_decompress_into(
    src: &[u8],
    ddict: Option<&DecoderDictionary<'static>>,
    out: &mut Vec<u8>,
) -> bool {
    out.clear();
    let expected = match zstd::zstd_safe::get_frame_content_size(src) {
        Ok(Some(sz)) if sz <= 16 * 1024 * 1024 => sz as usize,
        _ => (src.len().saturating_mul(6)).clamp(4096, 512 * 1024),
    };
    if out.capacity() < expected {
        out.reserve(expected - out.len());
    }
    ZSTD_DCTX.with(|cell| {
        let mut dctx = cell.borrow_mut();
        let res = match ddict {
            Some(dd) => dctx.decompress_using_ddict(out, src, dd.as_ddict()),
            None => dctx.decompress(out, src),
        };
        if res.is_ok() {
            return true;
        }
        out.clear();
        let bigger = (expected * 4).clamp(64 * 1024, 16 * 1024 * 1024);
        if out.capacity() < bigger {
            out.reserve(bigger - out.len());
        }
        let res2 = match ddict {
            Some(dd) => dctx.decompress_using_ddict(out, src, dd.as_ddict()),
            None => dctx.decompress(out, src),
        };
        res2.is_ok()
    })
}

/// Precomputed BM25F TF-saturation table for 7-bit log-quantized pseudo-TF (indices 0..128).
pub const TF_SAT_LUT: [f32; 128] = build_tf_lut();

const fn build_tf_lut() -> [f32; 128] {
    let mut lut = [0.0f32; 128];
    let mut i = 1usize;
    while i < 128 {
        let tf = if i <= 32 {
            (i as f32) * 0.125
        } else if i <= 80 {
            4.0 + ((i - 32) as f32) * 0.25
        } else {
            16.0 + ((i - 80) as f32) * 2.0
        };
        lut[i] = (tf * (BM25_K1 + 1.0)) / (tf + BM25_K1);
        i += 1;
    }
    lut
}

#[inline]
pub fn idf(doc_count: u32, df: u32) -> f32 {
    let n = doc_count as f32;
    let d = df as f32;
    ((n - d + 0.5) / (d + 0.5) + 1.0).ln()
}

/// Fast table-lookup BM25F score from 8-bit packed TF `(quant7 << 1) | in_title_code`.
#[inline]
pub fn bm25f_score_from_qtf(term_idf: f32, packed_tf: u32) -> f32 {
    let idx = ((packed_tf >> 1) as usize).min(127);
    term_idf * TF_SAT_LUT[idx]
}

#[inline]
pub fn quantize_pseudo_tf(pseudo: f32) -> u32 {
    let p = pseudo.max(0.125);
    if p <= 4.0 {
        (p * 8.0).round().clamp(1.0, 32.0) as u32
    } else if p <= 16.0 {
        (32.0 + (p - 4.0) * 4.0).round().clamp(33.0, 80.0) as u32
    } else {
        (80.0 + (p - 16.0) * 0.5).round().clamp(81.0, 127.0) as u32
    }
}

#[inline]
#[expect(clippy::too_many_arguments, reason = "hot-path BM25F scorer takes per-field stats inline")]
pub fn pack_bm25f_tf(
    schema: &IndexSchema,
    tf_title: u32,
    tf_code: u32,
    tf_body: u32,
    dl_title: f32,
    dl_code: f32,
    dl_body: f32,
    avgdl_title: f32,
    avgdl_code: f32,
    avgdl_body: f32,
) -> u32 {
    let mut pseudo = 0.0f32;
    if tf_title > 0 {
        let norm = 1.0 - B_TITLE + B_TITLE * (dl_title / avgdl_title.max(1.0));
        pseudo += schema.weight_title * (tf_title as f32) / norm.max(0.1);
    }
    if tf_code > 0 {
        let norm = 1.0 - B_CODE + B_CODE * (dl_code / avgdl_code.max(1.0));
        pseudo += schema.weight_code * (tf_code as f32) / norm.max(0.1);
    }
    if tf_body > 0 {
        let norm = 1.0 - B_BODY + B_BODY * (dl_body / avgdl_body.max(1.0));
        pseudo += schema.weight_body * (tf_body as f32) / norm.max(0.1);
    }
    let q = quantize_pseudo_tf(pseudo);
    let in_title_code = u32::from(tf_title > 0 || tf_code > 0);
    (q << 1) | in_title_code
}

#[derive(Debug, Clone, Copy)]
pub struct BlockHeader {
    pub first_doc: u32,
    pub last_doc: u32,
    pub count: u16,
    pub doc_bits: u8,
    pub tf_bits: u8,
    pub block_max_score: f32,
    pub doc_byte_len: u16,
    pub tf_byte_len: u16,
    pub pos_offset: u64,
    pub pos_byte_len: u32,
}

impl BlockHeader {
    #[inline]
    pub fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.first_doc.to_le_bytes());
        out.extend_from_slice(&self.last_doc.to_le_bytes());
        out.extend_from_slice(&self.count.to_le_bytes());
        out.push(self.doc_bits);
        out.push(self.tf_bits);
        out.extend_from_slice(&self.block_max_score.to_le_bytes());
        out.extend_from_slice(&self.doc_byte_len.to_le_bytes());
        out.extend_from_slice(&self.tf_byte_len.to_le_bytes());
        out.extend_from_slice(&self.pos_offset.to_le_bytes());
        out.extend_from_slice(&self.pos_byte_len.to_le_bytes());
    }

    #[inline]
    pub fn read_from(buf: &[u8]) -> Self {
        Self {
            first_doc: u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            last_doc: u32::from_le_bytes(buf[4..8].try_into().unwrap()),
            count: u16::from_le_bytes(buf[8..10].try_into().unwrap()),
            doc_bits: buf[10],
            tf_bits: buf[11],
            block_max_score: f32::from_le_bytes(buf[12..16].try_into().unwrap()),
            doc_byte_len: u16::from_le_bytes(buf[16..18].try_into().unwrap()),
            tf_byte_len: u16::from_le_bytes(buf[18..20].try_into().unwrap()),
            pos_offset: u64::from_le_bytes(buf[20..28].try_into().unwrap()),
            pos_byte_len: u32::from_le_bytes(buf[28..32].try_into().unwrap()),
        }
    }

    #[inline]
    pub fn total_bytes(&self) -> usize {
        BLOCK_HEADER_BYTES + self.doc_byte_len as usize + self.tf_byte_len as usize
    }
}

#[inline]
pub fn write_varint(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
pub fn read_varint(buf: &[u8], cursor: &mut usize) -> u32 {
    let mut result = 0u32;
    let mut shift = 0u32;
    loop {
        let b = buf[*cursor];
        *cursor += 1;
        result |= u32::from(b & 0x7f) << shift;
        if b < 0x80 {
            return result;
        }
        shift += 7;
    }
}

pub fn encode_raw_pos_block(pos_ranges: &[(u32, u32)], pos_arena: &[u32], out: &mut Vec<u8>) {
    out.clear();
    for &(pstart, plen) in pos_ranges {
        write_varint(plen, out);
        let slice = &pos_arena[pstart as usize..(pstart + plen) as usize];
        let mut prev = 0u32;
        for &p in slice {
            write_varint(p - prev, out);
            prev = p;
        }
    }
}

fn encode_bp128_pos_block(
    bp: BitPacker4x,
    pos_ranges: &[(u32, u32)],
    pos_arena: &[u32],
    deltas_scratch: &mut Vec<u32>,
    out: &mut Vec<u8>,
) {
    out.clear();
    deltas_scratch.clear();
    out.push(pos_ranges.len() as u8);
    for &(pstart, plen) in pos_ranges {
        write_varint(plen, out);
        let slice = &pos_arena[pstart as usize..(pstart + plen) as usize];
        let mut prev = 0u32;
        for &p in slice {
            deltas_scratch.push(p - prev);
            prev = p;
        }
    }
    let total_pos = deltas_scratch.len();
    write_varint(total_pos as u32, out);

    let mut comp_buf = [0u8; 4 * BLOCK_LEN];
    let mut i = 0usize;
    while i + BLOCK_LEN <= total_pos {
        let chunk = &deltas_scratch[i..i + BLOCK_LEN];
        let bits = bp.num_bits(chunk);
        out.push(bits);
        if bits > 0 {
            let written = bp.compress(chunk, &mut comp_buf, bits);
            out.extend_from_slice(&comp_buf[..written]);
        }
        i += BLOCK_LEN;
    }
    while i < total_pos {
        write_varint(deltas_scratch[i], out);
        i += 1;
    }
}

/// Reusable encoder state per shard thread for position blocks.
pub struct PosBlockEncoder<'a> {
    mode: PosCodecMode,
    cctx: zstd::zstd_safe::CCtx<'static>,
    cdict: Option<&'a EncoderDictionary<'static>>,
    comp_scratch: Vec<u8>,
    deltas_scratch: Vec<u32>,
}

impl fmt::Debug for PosBlockEncoder<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PosBlockEncoder").field("mode", &self.mode).finish_non_exhaustive()
    }
}

impl<'a> PosBlockEncoder<'a> {
    pub fn new(mode: PosCodecMode, cdict: Option<&'a EncoderDictionary<'static>>) -> Self {
        let mut cctx = zstd::zstd_safe::CCtx::create();
        let level = match mode {
            PosCodecMode::Zstd1 | PosCodecMode::Bp128 => 1,
            PosCodecMode::ZstdDict3 => 3,
        };
        let _ = cctx.set_parameter(zstd::zstd_safe::CParameter::CompressionLevel(level));
        Self {
            mode,
            cctx,
            cdict,
            comp_scratch: Vec::with_capacity(4096),
            deltas_scratch: Vec::with_capacity(512),
        }
    }

    pub fn encode_block(
        &mut self,
        bp: BitPacker4x,
        pos_ranges: &[(u32, u32)],
        pos_arena: &[u32],
        raw_pos_block: &mut Vec<u8>,
        positions_out: &mut Vec<u8>,
    ) -> u32 {
        match self.mode {
            PosCodecMode::Bp128 => {
                encode_bp128_pos_block(
                    bp,
                    pos_ranges,
                    pos_arena,
                    &mut self.deltas_scratch,
                    raw_pos_block,
                );
                positions_out.extend_from_slice(raw_pos_block);
                (raw_pos_block.len() as u32) | POS_TAG_BP128
            }
            PosCodecMode::Zstd1 => {
                encode_raw_pos_block(pos_ranges, pos_arena, raw_pos_block);
                if raw_pos_block.len() >= 64 {
                    self.comp_scratch.clear();
                    let bound = zstd::zstd_safe::compress_bound(raw_pos_block.len());
                    if self.comp_scratch.capacity() < bound {
                        self.comp_scratch.reserve(bound - self.comp_scratch.len());
                    }
                    if self.cctx.compress2(&mut self.comp_scratch, raw_pos_block).is_ok()
                        && self.comp_scratch.len() + 8 < raw_pos_block.len()
                    {
                        positions_out.extend_from_slice(&self.comp_scratch);
                        return (self.comp_scratch.len() as u32) | POS_TAG_ZSTD;
                    }
                }
                positions_out.extend_from_slice(raw_pos_block);
                (raw_pos_block.len() as u32) | POS_TAG_RAW
            }
            PosCodecMode::ZstdDict3 => {
                encode_raw_pos_block(pos_ranges, pos_arena, raw_pos_block);
                if raw_pos_block.len() >= 48 {
                    self.comp_scratch.clear();
                    let bound = zstd::zstd_safe::compress_bound(raw_pos_block.len());
                    if self.comp_scratch.capacity() < bound {
                        self.comp_scratch.reserve(bound - self.comp_scratch.len());
                    }
                    let res = match self.cdict {
                        Some(cd) => self.cctx.compress_using_cdict(
                            &mut self.comp_scratch,
                            raw_pos_block,
                            cd.as_cdict(),
                        ),
                        None => self.cctx.compress2(&mut self.comp_scratch, raw_pos_block),
                    };
                    if res.is_ok() && self.comp_scratch.len() + 6 < raw_pos_block.len() {
                        positions_out.extend_from_slice(&self.comp_scratch);
                        let tag =
                            if self.cdict.is_some() { POS_TAG_ZSTD_DICT } else { POS_TAG_ZSTD };
                        return (self.comp_scratch.len() as u32) | tag;
                    }
                }
                positions_out.extend_from_slice(raw_pos_block);
                (raw_pos_block.len() as u32) | POS_TAG_RAW
            }
        }
    }
}

#[expect(clippy::too_many_arguments, reason = "flat buffer encoder avoids wrapper struct overhead")]
pub fn encode_posting_list_flat(
    term_idf: f32,
    doc_ids: &[u32],
    packed_tfs: &[u32],
    pos_ranges: &[(u32, u32)],
    pos_arena: &[u32],
    postings_out: &mut Vec<u8>,
    positions_out: &mut Vec<u8>,
    pos_base_offset: u64,
    pos_encoder: &mut PosBlockEncoder<'_>,
) -> (u32, f32) {
    let bp = BitPacker4x::new();
    let mut doc_comp_buf = [0u8; 4 * BLOCK_LEN];
    let mut tf_comp_buf = [0u8; 4 * BLOCK_LEN];
    let mut scratch_varint = Vec::with_capacity(512);
    let mut scratch_tf_varint = Vec::with_capacity(512);
    let mut raw_pos_block = Vec::with_capacity(1024);

    let mut idx = 0usize;
    let total = doc_ids.len();
    let mut block_count = 0u32;
    let mut term_max_score = 0.0f32;

    while idx < total {
        let rem = total - idx;
        let cnt = rem.min(BLOCK_LEN);
        let docs_slice = &doc_ids[idx..idx + cnt];
        let tfs_slice = &packed_tfs[idx..idx + cnt];

        let first_doc = docs_slice[0];
        let last_doc = docs_slice[cnt - 1];
        let max_tf_packed = tfs_slice.iter().copied().max().unwrap_or(2);
        let block_max_score = bm25f_score_from_qtf(term_idf, max_tf_packed);
        if block_max_score > term_max_score {
            term_max_score = block_max_score;
        }

        let pos_offset = pos_base_offset + positions_out.len() as u64;
        let pos_byte_len = pos_encoder.encode_block(
            bp,
            &pos_ranges[idx..idx + cnt],
            pos_arena,
            &mut raw_pos_block,
            positions_out,
        );

        if cnt == BLOCK_LEN {
            let doc_bits = bp.num_bits_sorted(first_doc, docs_slice);
            let doc_written =
                bp.compress_sorted(first_doc, docs_slice, &mut doc_comp_buf, doc_bits);
            let tf_bits = bp.num_bits(tfs_slice);
            let tf_written = bp.compress(tfs_slice, &mut tf_comp_buf, tf_bits);

            let hdr = BlockHeader {
                first_doc,
                last_doc,
                count: cnt as u16,
                doc_bits,
                tf_bits,
                block_max_score,
                doc_byte_len: doc_written as u16,
                tf_byte_len: tf_written as u16,
                pos_offset,
                pos_byte_len,
            };
            hdr.write_to(postings_out);
            postings_out.extend_from_slice(&doc_comp_buf[..doc_written]);
            postings_out.extend_from_slice(&tf_comp_buf[..tf_written]);
        } else {
            scratch_varint.clear();
            scratch_tf_varint.clear();
            let mut prev = first_doc;
            for &d in docs_slice {
                write_varint(d - prev, &mut scratch_varint);
                prev = d;
            }
            for &tf in tfs_slice {
                write_varint(tf, &mut scratch_tf_varint);
            }
            let hdr = BlockHeader {
                first_doc,
                last_doc,
                count: cnt as u16,
                doc_bits: VARINT_MODE,
                tf_bits: VARINT_MODE,
                block_max_score,
                doc_byte_len: scratch_varint.len() as u16,
                tf_byte_len: scratch_tf_varint.len() as u16,
                pos_offset,
                pos_byte_len,
            };
            hdr.write_to(postings_out);
            postings_out.extend_from_slice(&scratch_varint);
            postings_out.extend_from_slice(&scratch_tf_varint);
        }

        idx += cnt;
        block_count += 1;
    }

    (block_count, term_max_score)
}

#[inline]
pub fn decode_block_docs(
    bp: BitPacker4x,
    hdr: &BlockHeader,
    block_payload: &[u8],
    out_docs: &mut [u32; BLOCK_LEN],
) {
    let doc_bytes = &block_payload[..hdr.doc_byte_len as usize];
    if hdr.doc_bits == VARINT_MODE {
        let mut c = 0usize;
        let mut prev = hdr.first_doc;
        for slot in out_docs.iter_mut().take(hdr.count as usize) {
            prev += read_varint(doc_bytes, &mut c);
            *slot = prev;
        }
    } else {
        bp.decompress_sorted(hdr.first_doc, doc_bytes, out_docs, hdr.doc_bits);
    }
}

#[inline]
pub fn decode_block_tfs(
    bp: BitPacker4x,
    hdr: &BlockHeader,
    block_payload: &[u8],
    out_tfs: &mut [u32; BLOCK_LEN],
) {
    let tf_bytes = &block_payload
        [hdr.doc_byte_len as usize..hdr.doc_byte_len as usize + hdr.tf_byte_len as usize];
    if hdr.tf_bits == VARINT_MODE {
        let mut c = 0usize;
        for slot in out_tfs.iter_mut().take(hdr.count as usize) {
            *slot = read_varint(tf_bytes, &mut c);
        }
    } else {
        bp.decompress(tf_bytes, out_tfs, hdr.tf_bits);
    }
}

#[derive(Debug)]
pub struct DecodedPosBlock {
    pub is_bp128: bool,
    pub raw_varint: Vec<u8>,
    pub bp_counts: [u32; BLOCK_LEN],
    pub bp_offsets: [u32; BLOCK_LEN],
    pub bp_deltas: Vec<u32>,
}

impl Default for DecodedPosBlock {
    fn default() -> Self {
        Self {
            is_bp128: false,
            raw_varint: Vec::new(),
            bp_counts: [0u32; BLOCK_LEN],
            bp_offsets: [0u32; BLOCK_LEN],
            bp_deltas: Vec::new(),
        }
    }
}

pub fn decode_block_positions(
    bp: BitPacker4x,
    positions_mmap: &[u8],
    pos_ddict: Option<&DecoderDictionary<'static>>,
    pos_offset: u64,
    pos_byte_len: u32,
    cache: &mut DecodedPosBlock,
) {
    let tag = pos_byte_len & !POS_LEN_MASK;
    let blen = (pos_byte_len & POS_LEN_MASK) as usize;
    let slice = &positions_mmap[pos_offset as usize..pos_offset as usize + blen];

    if tag == POS_TAG_BP128 {
        cache.is_bp128 = true;
        cache.bp_deltas.clear();
        if slice.is_empty() {
            return;
        }
        let doc_cnt = slice[0] as usize;
        let mut c = 1usize;
        let mut running = 0u32;
        for i in 0..doc_cnt {
            let cnt = read_varint(slice, &mut c);
            cache.bp_counts[i] = cnt;
            cache.bp_offsets[i] = running;
            running += cnt;
        }
        let total_pos = read_varint(slice, &mut c) as usize;
        cache.bp_deltas.reserve(total_pos);
        let mut tmp = [0u32; BLOCK_LEN];
        let mut decoded = 0usize;
        while decoded + BLOCK_LEN <= total_pos {
            let bits = slice[c];
            c += 1;
            if bits == 0 {
                cache.bp_deltas.resize(cache.bp_deltas.len() + BLOCK_LEN, 0);
            } else {
                let consumed = bp.decompress(&slice[c..], &mut tmp, bits);
                c += consumed;
                cache.bp_deltas.extend_from_slice(&tmp);
            }
            decoded += BLOCK_LEN;
        }
        while decoded < total_pos {
            cache.bp_deltas.push(read_varint(slice, &mut c));
            decoded += 1;
        }
        return;
    }

    cache.is_bp128 = false;
    match tag {
        POS_TAG_ZSTD => {
            zstd_decompress_into(slice, None, &mut cache.raw_varint);
        }
        POS_TAG_ZSTD_DICT => {
            zstd_decompress_into(slice, pos_ddict, &mut cache.raw_varint);
        }
        _ => {
            cache.raw_varint.clear();
            cache.raw_varint.extend_from_slice(slice);
        }
    }
}

pub fn extract_doc_positions(cache: &DecodedPosBlock, local_idx: usize, out: &mut Vec<u32>) {
    out.clear();
    if cache.is_bp128 {
        let start = cache.bp_offsets[local_idx] as usize;
        let count = cache.bp_counts[local_idx] as usize;
        out.reserve(count);
        let mut prev = 0u32;
        for &delta in &cache.bp_deltas[start..start + count] {
            prev += delta;
            out.push(prev);
        }
        return;
    }

    let raw_block = &cache.raw_varint;
    let mut c = 0usize;
    for i in 0..=local_idx {
        let count = read_varint(raw_block, &mut c) as usize;
        if i == local_idx {
            out.reserve(count);
            let mut prev = 0u32;
            for _ in 0..count {
                prev += read_varint(raw_block, &mut c);
                out.push(prev);
            }
            return;
        }
        for _ in 0..count {
            let _ = read_varint(raw_block, &mut c);
        }
    }
}
