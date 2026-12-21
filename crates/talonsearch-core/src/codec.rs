use crate::schema::IndexSchema;
use bitpacking::{BitPacker, BitPacker4x};
use std::cell::RefCell;
use std::io;
use zstd::dict::DecoderDictionary;

pub const BLOCK_LEN: usize = BitPacker4x::BLOCK_LEN; // 128
pub const BLOCK_HEADER_BYTES: usize = 16;
pub const VARINT_MODE: u8 = 255;
pub const TF_VARINT_NIBBLE: u8 = 15;
pub const COLD_ZSTD_LEVEL: i32 = 9;

/// Top 2 bits of `BlockHeader::pos_byte_len` tag the Segment v2 position block encoding.
pub const POS_TAG_SHIFT: u32 = 30;
pub const POS_LEN_MASK: u32 = (1u32 << POS_TAG_SHIFT) - 1;
/// Body-only PFOR-BP128 positions (no `<< 2` field shift, `field == 2` implied).
pub const POS_TAG_BODY_PFOR: u32 = 0 << POS_TAG_SHIFT;
/// Mixed-field PFOR-BP128 positions (`(pos << 2) | field_id`).
pub const POS_TAG_MIXED_PFOR: u32 = 1 << POS_TAG_SHIFT;

pub const BM25_K1: f32 = 1.2;
pub const B_TITLE: f32 = 0.50;
pub const B_CODE: f32 = 0.30;
pub const B_BODY: f32 = 0.75;

const TF_FLAG_HAS_TITLE_CODE: u8 = 0x10;
const TF_FLAG_HAS_TITLE: u8 = 0x20;

thread_local! {
    static ZSTD_DCTX: RefCell<zstd::zstd_safe::DCtx<'static>> =
        RefCell::new(zstd::zstd_safe::DCtx::create());
}

/// Zero-allocation-context zstd decompression into `out`, reusing a thread-local `ZSTD_DCtx`
/// and optional pre-parsed `ZSTD_DDict` (used for compressed `docstore.bin`).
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
        match ddict {
            Some(dd) => dctx.decompress_using_ddict(out, src, dd.as_ddict()).is_ok(),
            None => dctx.decompress(out, src).is_ok(),
        }
    })
}

/// Precomputed BM25F TF-saturation table for 6-bit log-quantized pseudo-TF (indices 0..64).
pub const TF_SAT_LUT: [f32; 64] = build_tf_lut();

const fn build_tf_lut() -> [f32; 64] {
    let mut lut = [0.0f32; 64];
    let mut i = 1usize;
    while i < 64 {
        let tf = if i <= 24 {
            (i as f32) * 0.125
        } else if i <= 48 {
            3.0 + ((i - 24) as f32) * 0.5
        } else {
            15.0 + ((i - 48) as f32) * 2.0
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

/// Fast table-lookup BM25F score from packed TF `(quant6 << 2) | (in_title << 1) | in_title_code`.
#[inline]
pub fn bm25f_score_from_qtf(term_idf: f32, packed_tf: u32) -> f32 {
    let idx = ((packed_tf >> 2) as usize).min(63);
    term_idf * TF_SAT_LUT[idx]
}

#[inline]
pub fn quantize_pseudo_tf(pseudo: f32) -> u32 {
    let p = pseudo.max(0.125);
    if p <= 3.0 {
        (p * 8.0).round().clamp(1.0, 24.0) as u32
    } else if p <= 15.0 {
        (24.0 + (p - 3.0) * 2.0).round().clamp(25.0, 48.0) as u32
    } else {
        (48.0 + (p - 15.0) * 0.5).round().clamp(49.0, 63.0) as u32
    }
}

/// Packs BM25F quantized TF + exact field flags: `(quant6 << 2) | (in_title << 1) | in_title_code`.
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
    let in_title = u32::from(tf_title > 0);
    let in_title_code = u32::from(tf_title > 0 || tf_code > 0);
    (q << 2) | (in_title << 1) | in_title_code
}

/// Compact 16-byte Segment v2 posting block header (half the v1 size, with exact `has_title` bit).
#[derive(Debug, Default, Clone, Copy)]
pub struct BlockHeader {
    pub first_doc: u32,
    pub last_doc: u32,
    pub pos_byte_len: u32,
    pub count_m1: u8,
    pub doc_bits: u8,
    pub tf_meta: u8,
    pub max_qtf: u8,
}

impl BlockHeader {
    #[inline]
    pub const fn new_pulsed(doc: u32, packed_tf: u32) -> Self {
        let mut flags = 0u8;
        if (packed_tf & 1) != 0 {
            flags |= TF_FLAG_HAS_TITLE_CODE;
        }
        if (packed_tf & 2) != 0 {
            flags |= TF_FLAG_HAS_TITLE;
        }
        let q6 = packed_tf >> 2;
        Self {
            first_doc: doc,
            last_doc: doc,
            pos_byte_len: 0,
            count_m1: 0,
            doc_bits: 0,
            tf_meta: flags,
            max_qtf: if q6 > 63 { 63 } else { q6 as u8 },
        }
    }

    #[inline]
    pub const fn count(&self) -> usize {
        self.count_m1 as usize + 1
    }

    #[inline]
    pub const fn tf_bits(&self) -> u8 {
        self.tf_meta & 0x0f
    }

    #[inline]
    pub const fn has_title_code(&self) -> bool {
        (self.tf_meta & TF_FLAG_HAS_TITLE_CODE) != 0
    }

    #[inline]
    pub const fn has_title(&self) -> bool {
        (self.tf_meta & TF_FLAG_HAS_TITLE) != 0
    }

    #[inline]
    pub const fn pos_payload_len(&self) -> usize {
        (self.pos_byte_len & POS_LEN_MASK) as usize
    }

    #[inline]
    pub fn block_max_score(&self, term_idf: f32) -> f32 {
        term_idf * TF_SAT_LUT[(self.max_qtf as usize).min(63)]
    }

    #[inline]
    pub fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.first_doc.to_le_bytes());
        out.extend_from_slice(&self.last_doc.to_le_bytes());
        out.extend_from_slice(&self.pos_byte_len.to_le_bytes());
        out.push(self.count_m1);
        out.push(self.doc_bits);
        out.push(self.tf_meta);
        out.push(self.max_qtf);
    }

    #[inline]
    pub fn read_from(buf: &[u8]) -> Self {
        Self {
            first_doc: u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            last_doc: u32::from_le_bytes(buf[4..8].try_into().unwrap()),
            pos_byte_len: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            count_m1: buf[12],
            doc_bits: buf[13],
            tf_meta: buf[14],
            max_qtf: buf[15],
        }
    }

    /// Total bytes occupied by this block (header + payload) in `postings.bin`.
    #[inline]
    pub fn total_bytes(&self, payload: &[u8]) -> usize {
        if self.doc_bits == VARINT_MODE {
            let doc_len = u16::from_le_bytes(payload[0..2].try_into().unwrap()) as usize;
            let tf_len = u16::from_le_bytes(payload[2..4].try_into().unwrap()) as usize;
            BLOCK_HEADER_BYTES + 4 + doc_len + tf_len
        } else {
            // Full 128-doc BP128 block: doc_bits*16 + 1B min_tf + tf_bits*16
            BLOCK_HEADER_BYTES
                + usize::from(self.doc_bits) * 16
                + 1
                + usize::from(self.tf_bits()) * 16
        }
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

/// Bounds-checked LEB128 varint reader for on-disk metadata deserialization.
#[inline]
pub fn read_varint_checked(buf: &[u8], cursor: &mut usize) -> io::Result<u32> {
    let mut result = 0u32;
    let mut shift = 0u32;
    loop {
        let &b = buf
            .get(*cursor)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "varint truncated"))?;
        *cursor += 1;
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

/// Reusable per-shard scratch buffers eliminating per-term/per-block heap allocations during build.
#[derive(Debug)]
pub struct EncodeScratch {
    pub doc_comp_buf: [u8; 4 * BLOCK_LEN],
    pub tf_comp_buf: [u8; 4 * BLOCK_LEN],
    pub gap_docs: [u32; BLOCK_LEN],
    pub compact_tfs: [u32; BLOCK_LEN],
    pub scratch_varint: Vec<u8>,
    pub scratch_tf_varint: Vec<u8>,
    pub deltas_scratch: Vec<u32>,
    pub multi_lens: Vec<u32>,
}

impl Default for EncodeScratch {
    fn default() -> Self {
        Self {
            doc_comp_buf: [0u8; 4 * BLOCK_LEN],
            tf_comp_buf: [0u8; 4 * BLOCK_LEN],
            gap_docs: [0u32; BLOCK_LEN],
            compact_tfs: [0u32; BLOCK_LEN],
            scratch_varint: Vec::with_capacity(512),
            scratch_tf_varint: Vec::with_capacity(512),
            deltas_scratch: Vec::with_capacity(512),
            multi_lens: Vec::with_capacity(BLOCK_LEN),
        }
    }
}

/// Encodes a 128-value slice with PFOR-BP128 using a 1-pass bit-width histogram and stack exceptions.
fn encode_pfor_chunk(bp: BitPacker4x, vals: &[u32; BLOCK_LEN], out: &mut Vec<u8>) {
    let mut hist = [0u8; 33];
    let mut max_bits = 0u8;
    for &v in vals {
        let bw = (32 - v.leading_zeros()) as u8;
        hist[bw as usize] += 1;
        if bw > max_bits {
            max_bits = bw;
        }
    }
    if max_bits == 0 {
        out.push(0);
        out.push(0);
        return;
    }

    let mut best_bits = max_bits;
    let mut best_cost = usize::from(max_bits) * 16;
    let mut exc_count = 0usize;
    let lo = max_bits.saturating_sub(8);
    for b in (lo..max_bits).rev() {
        exc_count += usize::from(hist[b as usize + 1]);
        if exc_count > 24 {
            break;
        }
        let cost = usize::from(b) * 16 + exc_count * 3;
        if cost < best_cost {
            best_cost = cost;
            best_bits = b;
        }
    }

    let mask = if best_bits == 32 { u32::MAX } else { (1u32 << best_bits) - 1 };
    let mut lows = [0u32; BLOCK_LEN];
    let mut excs = [(0u8, 0u32); 24];
    let mut n_exc = 0usize;
    for (i, &v) in vals.iter().enumerate() {
        lows[i] = v & mask;
        if best_bits < 32 && v > mask {
            excs[n_exc] = (i as u8, v >> best_bits);
            n_exc += 1;
        }
    }

    out.push(best_bits);
    out.push(n_exc as u8);
    if best_bits > 0 {
        let mut cbuf = [0u8; 4 * BLOCK_LEN];
        let written = bp.compress(&lows, &mut cbuf, best_bits);
        out.extend_from_slice(&cbuf[..written]);
    }
    for &(idx, hi) in &excs[..n_exc] {
        out.push(idx);
        write_varint(hi, out);
    }
}

/// Encodes one posting block's positions using a 1-bit `multi_pos` bitmap + unshifted body deltas
/// (when `!has_title_code`) + PFOR-BP128 chunks (zero Zstd latency, tiny disk footprint).
pub fn encode_pfor_pos_block(
    bp: BitPacker4x,
    has_title_code: bool,
    pos_ranges: &[(u32, u32)],
    pos_arena: &[u32],
    deltas_scratch: &mut Vec<u32>,
    multi_lens: &mut Vec<u32>,
    positions_out: &mut Vec<u8>,
) -> u32 {
    let start_len = positions_out.len();
    let cnt = pos_ranges.len();
    let bm_bytes = cnt.div_ceil(8);
    let mut bitmap = [0u8; BLOCK_LEN / 8];
    multi_lens.clear();
    deltas_scratch.clear();

    for (i, &(pstart, plen)) in pos_ranges.iter().enumerate() {
        if plen > 1 {
            bitmap[i >> 3] |= 1u8 << (i & 7);
            multi_lens.push(plen - 2);
        }
        let slice = &pos_arena[pstart as usize..(pstart + plen) as usize];
        if has_title_code {
            let mut prev = 0u32;
            for (k, &ep) in slice.iter().enumerate() {
                let delta = if k == 0 { ep } else { ep - prev - 1 };
                deltas_scratch.push(delta);
                prev = ep;
            }
        } else {
            let mut prev = 0u32;
            for (k, &ep) in slice.iter().enumerate() {
                let raw_p = ep >> 2;
                let delta = if k == 0 { raw_p } else { raw_p - prev - 1 };
                deltas_scratch.push(delta);
                prev = raw_p;
            }
        }
    }

    positions_out.extend_from_slice(&bitmap[..bm_bytes]);
    for &ml in multi_lens.iter() {
        write_varint(ml, positions_out);
    }

    let total = deltas_scratch.len();
    let mut i = 0usize;
    while i + BLOCK_LEN <= total {
        let chunk: &[u32; BLOCK_LEN] = deltas_scratch[i..i + BLOCK_LEN].try_into().unwrap();
        encode_pfor_chunk(bp, chunk, positions_out);
        i += BLOCK_LEN;
    }
    while i < total {
        write_varint(deltas_scratch[i], positions_out);
        i += 1;
    }

    let written = (positions_out.len() - start_len) as u32;
    let tag = if has_title_code { POS_TAG_MIXED_PFOR } else { POS_TAG_BODY_PFOR };
    written | tag
}

#[expect(clippy::too_many_arguments, reason = "hot flat encoder takes reusable scratch inline")]
pub fn encode_posting_list_flat(
    term_idf: f32,
    doc_ids: &[u32],
    packed_tfs: &[u32],
    pos_ranges: &[(u32, u32)],
    pos_arena: &[u32],
    postings_out: &mut Vec<u8>,
    positions_out: &mut Vec<u8>,
    scratch: &mut EncodeScratch,
) -> (u32, f32) {
    let bp = BitPacker4x::new();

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
        let mut max_q6 = 1u32;
        let mut has_title_code = false;
        let mut has_title = false;
        for &tf in tfs_slice {
            max_q6 = max_q6.max(tf >> 2);
            if (tf & 1) != 0 {
                has_title_code = true;
            }
            if (tf & 2) != 0 {
                has_title = true;
            }
        }
        let block_max_score = term_idf * TF_SAT_LUT[(max_q6 as usize).min(63)];
        if block_max_score > term_max_score {
            term_max_score = block_max_score;
        }

        let pos_byte_len = encode_pfor_pos_block(
            bp,
            has_title_code,
            &pos_ranges[idx..idx + cnt],
            pos_arena,
            &mut scratch.deltas_scratch,
            &mut scratch.multi_lens,
            positions_out,
        );

        let flags = (u8::from(has_title_code) * TF_FLAG_HAS_TITLE_CODE)
            | (u8::from(has_title) * TF_FLAG_HAS_TITLE);

        if cnt == BLOCK_LEN {
            let mut prev = first_doc;
            scratch.gap_docs[0] = 0;
            for i in 1..BLOCK_LEN {
                scratch.gap_docs[i] = docs_slice[i] - prev - 1;
                prev = docs_slice[i];
            }
            let doc_bits = bp.num_bits(&scratch.gap_docs);
            let doc_written = if doc_bits > 0 {
                bp.compress(&scratch.gap_docs, &mut scratch.doc_comp_buf, doc_bits)
            } else {
                0
            };

            let mut min_tf = u32::MAX;
            for i in 0..BLOCK_LEN {
                let v = if has_title_code { tfs_slice[i] } else { tfs_slice[i] >> 2 };
                scratch.compact_tfs[i] = v;
                if v < min_tf {
                    min_tf = v;
                }
            }
            for slot in &mut scratch.compact_tfs {
                *slot -= min_tf;
            }
            let tf_bits = bp.num_bits(&scratch.compact_tfs);
            let tf_written = if tf_bits > 0 {
                bp.compress(&scratch.compact_tfs, &mut scratch.tf_comp_buf, tf_bits)
            } else {
                0
            };

            let hdr = BlockHeader {
                first_doc,
                last_doc,
                pos_byte_len,
                count_m1: (cnt - 1) as u8,
                doc_bits,
                tf_meta: flags | tf_bits,
                max_qtf: max_q6 as u8,
            };
            hdr.write_to(postings_out);
            postings_out.extend_from_slice(&scratch.doc_comp_buf[..doc_written]);
            postings_out.push(min_tf as u8);
            postings_out.extend_from_slice(&scratch.tf_comp_buf[..tf_written]);
        } else {
            scratch.scratch_varint.clear();
            scratch.scratch_tf_varint.clear();
            let mut prev = first_doc;
            for (k, &d) in docs_slice.iter().enumerate() {
                let delta = if k == 0 { 0 } else { d - prev - 1 };
                write_varint(delta, &mut scratch.scratch_varint);
                prev = d;
            }
            for &tf in tfs_slice {
                let v = if has_title_code { tf } else { tf >> 2 };
                write_varint(v, &mut scratch.scratch_tf_varint);
            }
            let hdr = BlockHeader {
                first_doc,
                last_doc,
                pos_byte_len,
                count_m1: (cnt - 1) as u8,
                doc_bits: VARINT_MODE,
                tf_meta: flags | TF_VARINT_NIBBLE,
                max_qtf: max_q6 as u8,
            };
            hdr.write_to(postings_out);
            postings_out.extend_from_slice(&(scratch.scratch_varint.len() as u16).to_le_bytes());
            postings_out.extend_from_slice(&(scratch.scratch_tf_varint.len() as u16).to_le_bytes());
            postings_out.extend_from_slice(&scratch.scratch_varint);
            postings_out.extend_from_slice(&scratch.scratch_tf_varint);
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
    if hdr.doc_bits == VARINT_MODE {
        let doc_len = u16::from_le_bytes(block_payload[0..2].try_into().unwrap()) as usize;
        let doc_bytes = &block_payload[4..4 + doc_len];
        let mut c = 0usize;
        let mut prev = hdr.first_doc;
        for (k, slot) in out_docs.iter_mut().take(hdr.count()).enumerate() {
            let d = read_varint(doc_bytes, &mut c);
            if k == 0 {
                *slot = prev;
            } else {
                prev += d + 1;
                *slot = prev;
            }
        }
    } else if hdr.doc_bits == 0 {
        // Consecutive doc IDs (`gap - 1 == 0`) — zero memory traffic!
        let base = hdr.first_doc;
        for (i, slot) in out_docs.iter_mut().enumerate() {
            *slot = base + i as u32;
        }
    } else {
        bp.decompress(block_payload, out_docs, hdr.doc_bits);
        let mut prev = hdr.first_doc;
        out_docs[0] = prev;
        for slot in out_docs.iter_mut().skip(1) {
            prev += *slot + 1;
            *slot = prev;
        }
    }
}

#[inline]
pub fn decode_block_tfs(
    bp: BitPacker4x,
    hdr: &BlockHeader,
    block_payload: &[u8],
    out_tfs: &mut [u32; BLOCK_LEN],
) {
    let has_tc = hdr.has_title_code();
    if hdr.doc_bits == VARINT_MODE {
        let doc_len = u16::from_le_bytes(block_payload[0..2].try_into().unwrap()) as usize;
        let tf_len = u16::from_le_bytes(block_payload[2..4].try_into().unwrap()) as usize;
        let tf_bytes = &block_payload[4 + doc_len..4 + doc_len + tf_len];
        let mut c = 0usize;
        for slot in out_tfs.iter_mut().take(hdr.count()) {
            let v = read_varint(tf_bytes, &mut c);
            *slot = if has_tc { v } else { v << 2 };
        }
    } else {
        let doc_bytes_len = usize::from(hdr.doc_bits) * 16;
        let min_tf = u32::from(block_payload[doc_bytes_len]);
        let tf_bits = hdr.tf_bits();
        if tf_bits == 0 {
            let v = if has_tc { min_tf } else { min_tf << 2 };
            out_tfs.fill(v);
        } else {
            bp.decompress(&block_payload[doc_bytes_len + 1..], out_tfs, tf_bits);
            if has_tc {
                for slot in out_tfs.iter_mut() {
                    *slot += min_tf;
                }
            } else {
                for slot in out_tfs.iter_mut() {
                    *slot = (*slot + min_tf) << 2;
                }
            }
        }
    }
}

/// Lazily decoded PFOR-BP128 position block: decodes only the 128-value chunks needed for accessed docs.
#[derive(Debug)]
pub struct DecodedPosBlock {
    pub body_only: bool,
    pub doc_offsets: [u32; BLOCK_LEN],
    pub doc_counts: [u32; BLOCK_LEN],
    pub doc_count: usize,
    pub total_pos: usize,
    pub block_start: usize,
    pub block_end: usize,
    pub byte_cursor: usize,
    pub deltas: Vec<u32>,
}

impl Default for DecodedPosBlock {
    fn default() -> Self {
        Self {
            body_only: true,
            doc_offsets: [0u32; BLOCK_LEN],
            doc_counts: [0u32; BLOCK_LEN],
            doc_count: 0,
            total_pos: 0,
            block_start: 0,
            block_end: 0,
            byte_cursor: 0,
            deltas: Vec::new(),
        }
    }
}

/// Parses the 1-bit `multi_pos` bitmap and per-doc counts for a position block, deferring PFOR
/// chunk decompression until `extract_doc_positions` actually accesses a doc's range.
pub fn prepare_block_positions(
    positions_mmap: &[u8],
    pos_offset: u64,
    pos_byte_len: u32,
    doc_count: usize,
    cache: &mut DecodedPosBlock,
) {
    let tag = pos_byte_len & !POS_LEN_MASK;
    let blen = (pos_byte_len & POS_LEN_MASK) as usize;
    let start = pos_offset as usize;
    let end = start + blen;
    let slice = &positions_mmap[start..end];
    cache.body_only = tag == POS_TAG_BODY_PFOR;
    cache.deltas.clear();
    cache.block_start = start;
    cache.block_end = end;

    let n = doc_count.min(BLOCK_LEN);
    cache.doc_count = n;
    if slice.is_empty() || n == 0 {
        cache.total_pos = 0;
        cache.byte_cursor = end;
        return;
    }

    let bm_bytes = n.div_ceil(8);
    let bitmap = &slice[..bm_bytes];
    let mut c = bm_bytes;
    let mut total_pos = 0u32;
    let mut i = 0usize;
    while i < n {
        let byte_idx = i >> 3;
        let bm = bitmap[byte_idx];
        if bm == 0 && i + 8 <= n {
            for k in 0..8 {
                cache.doc_offsets[i + k] = total_pos + k as u32;
                cache.doc_counts[i + k] = 1;
            }
            total_pos += 8;
            i += 8;
            continue;
        }
        let end_chunk = (i + 8).min(n);
        for slot in i..end_chunk {
            let plen =
                if (bm & (1u8 << (slot & 7))) != 0 { read_varint(slice, &mut c) + 2 } else { 1 };
            cache.doc_offsets[slot] = total_pos;
            cache.doc_counts[slot] = plen;
            total_pos += plen;
        }
        i = end_chunk;
    }

    let total = total_pos as usize;
    cache.total_pos = total;
    cache.byte_cursor = start + c;
    if cache.deltas.capacity() < total {
        cache.deltas.reserve(total - cache.deltas.capacity());
    }
}

/// Ensures `cache.deltas` is decoded through `needed_end`, decoding only needed 128-value PFOR chunks.
#[inline]
fn ensure_deltas_decoded(
    bp: BitPacker4x,
    positions_mmap: &[u8],
    cache: &mut DecodedPosBlock,
    needed_end: usize,
) {
    if cache.deltas.len() >= needed_end {
        return;
    }
    let slice = &positions_mmap[..cache.block_end];
    let total = cache.total_pos;
    let mut c = cache.byte_cursor;
    let mut decoded = cache.deltas.len();
    let mut tmp = [0u32; BLOCK_LEN];
    while decoded < needed_end && decoded + BLOCK_LEN <= total {
        let bits = slice[c];
        let n_exc = slice[c + 1] as usize;
        c += 2;
        if bits == 0 {
            if n_exc == 0 {
                cache.deltas.resize(decoded + BLOCK_LEN, 0);
            } else {
                tmp.fill(0);
                for _ in 0..n_exc {
                    let idx = slice[c] as usize;
                    c += 1;
                    let hi = read_varint(slice, &mut c);
                    tmp[idx] |= hi;
                }
                cache.deltas.extend_from_slice(&tmp);
            }
        } else {
            let consumed = bp.decompress(&slice[c..], &mut tmp, bits);
            c += consumed;
            for _ in 0..n_exc {
                let idx = slice[c] as usize;
                c += 1;
                let hi = read_varint(slice, &mut c);
                tmp[idx] |= hi << bits;
            }
            cache.deltas.extend_from_slice(&tmp);
        }
        decoded += BLOCK_LEN;
    }
    if decoded < needed_end && decoded < total {
        while decoded < total {
            cache.deltas.push(read_varint(slice, &mut c));
            decoded += 1;
        }
    }
    cache.byte_cursor = c;
}

#[inline]
pub fn extract_doc_positions(
    bp: BitPacker4x,
    positions_mmap: &[u8],
    cache: &mut DecodedPosBlock,
    local_idx: usize,
    out: &mut Vec<u32>,
) {
    out.clear();
    if local_idx >= cache.doc_count {
        return;
    }
    let start = cache.doc_offsets[local_idx] as usize;
    let count = cache.doc_counts[local_idx] as usize;
    ensure_deltas_decoded(bp, positions_mmap, cache, start + count);
    out.reserve(count);
    let slice = &cache.deltas[start..start + count];
    if cache.body_only {
        let mut prev = 0u32;
        for (k, &d) in slice.iter().enumerate() {
            let p = if k == 0 { d } else { prev + d + 1 };
            out.push((p << 2) | 2);
            prev = p;
        }
    } else {
        let mut prev = 0u32;
        for (k, &d) in slice.iter().enumerate() {
            let ep = if k == 0 { d } else { prev + d + 1 };
            out.push(ep);
            prev = ep;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_v2_roundtrip_body_and_mixed_pfor_blocks() {
        let bp = BitPacker4x::new();
        let term_idf = idf(10_000, 300);

        // Block 0 (128 docs): consecutive doc IDs, body-only (`has_title_code == false`), multi-pos + outliers
        // Block 1 (128 docs): gapped doc IDs, mixed title/code/body (`has_title == true`)
        // Block 2 (19 docs): tail varint block
        let total_docs = 2 * BLOCK_LEN + 19;
        let mut doc_ids = Vec::with_capacity(total_docs);
        let mut packed_tfs = Vec::with_capacity(total_docs);
        let mut pos_ranges = Vec::with_capacity(total_docs);
        let mut pos_arena = Vec::new();

        for i in 0..total_docs {
            let doc_id = if i < BLOCK_LEN { 100 + i as u32 } else { 500 + (i as u32) * 3 };
            doc_ids.push(doc_id);
            let is_blk1 = (BLOCK_LEN..2 * BLOCK_LEN).contains(&i);
            let q6 = ((i % 20) + 1) as u32;
            let tf = if is_blk1 && i % 7 == 0 {
                (q6 << 2) | 3
            } else if is_blk1 && i % 5 == 0 {
                (q6 << 2) | 1
            } else {
                q6 << 2
            };
            packed_tfs.push(tf);

            let start = pos_arena.len() as u32;
            if is_blk1 && i % 7 == 0 {
                pos_arena.push(0); // title pos 0
                pos_arena.push((4 << 2) | 2); // body pos 4
            } else if is_blk1 && i % 5 == 0 {
                pos_arena.push((2 << 2) | 1); // code pos 2
            } else if i % 9 == 0 {
                pos_arena.push(((i as u32) << 2) | 2);
                pos_arena.push(((i as u32 + 500) << 2) | 2); // outlier delta for PFOR exceptions
            } else {
                pos_arena.push(((i as u32 % 40) << 2) | 2);
            }
            pos_ranges.push((start, pos_arena.len() as u32 - start));
        }

        let mut postings = Vec::new();
        let mut positions = Vec::new();
        let mut scratch = EncodeScratch::default();
        let (block_count, _) = encode_posting_list_flat(
            term_idf,
            &doc_ids,
            &packed_tfs,
            &pos_ranges,
            &pos_arena,
            &mut postings,
            &mut positions,
            &mut scratch,
        );
        assert_eq!(block_count, 3);

        let mut off = 0usize;
        let mut pos_off = 0u64;
        let mut doc_idx = 0usize;
        let mut docs_buf = [0u32; BLOCK_LEN];
        let mut tfs_buf = [0u32; BLOCK_LEN];
        let mut pos_cache = DecodedPosBlock::default();
        let mut pos_out = Vec::new();

        for b in 0..block_count {
            let hdr = BlockHeader::read_from(&postings[off..off + BLOCK_HEADER_BYTES]);
            let payload = &postings[off + BLOCK_HEADER_BYTES..];
            if b == 0 {
                assert_eq!(hdr.doc_bits, 0, "consecutive doc IDs must pack to 0 bits");
                assert!(!hdr.has_title_code());
                assert!(!hdr.has_title());
            } else if b == 1 {
                assert!(hdr.has_title_code());
                assert!(hdr.has_title());
            }

            decode_block_docs(bp, &hdr, payload, &mut docs_buf);
            decode_block_tfs(bp, &hdr, payload, &mut tfs_buf);
            prepare_block_positions(
                &positions,
                pos_off,
                hdr.pos_byte_len,
                hdr.count(),
                &mut pos_cache,
            );

            for slot in 0..hdr.count() {
                assert_eq!(docs_buf[slot], doc_ids[doc_idx]);
                assert_eq!(tfs_buf[slot], packed_tfs[doc_idx]);
                extract_doc_positions(bp, &positions, &mut pos_cache, slot, &mut pos_out);
                let (ps, pl) = pos_ranges[doc_idx];
                assert_eq!(pos_out.as_slice(), &pos_arena[ps as usize..(ps + pl) as usize]);
                doc_idx += 1;
            }
            pos_off += hdr.pos_payload_len() as u64;
            off += hdr.total_bytes(payload);
        }
        assert_eq!(doc_idx, total_docs);
        assert_eq!(off, postings.len());
        assert_eq!(pos_off as usize, positions.len());
    }
}
