#[cfg(not(target_family = "wasm"))]
use crate::block_zstd::{fill, make_room};
use crate::block_zstd::{unpack, Buffer, UnpackDict};
use crate::checked::Checked;
use crate::clock::{Ticks, LONG};
use crate::dict::TermMeta;
use crate::packing::{BitPacker, BitPacker4x};
use crate::query::profile::count_position_block;
use crate::schema::IndexSchema;
use std::borrow::Cow;
use std::ops::Range;

pub const BLOCK_LEN: usize = BitPacker4x::BLOCK_LEN; // 128
pub const SKIP_STRIDE: u32 = 32;
pub const SKIP_ENTRY_BYTES: usize = 16;
pub const STRIDE_MAX_QTF_MASK: u8 = 0x3f;
pub const STRIDE_HAS_TITLE_CODE: u8 = 0x40;
pub const STRIDE_HAS_TITLE: u8 = 0x80;
pub const VARINT_MODE: u8 = 255;
pub const TF_VARINT_NIBBLE: u8 = 15;

/// Number of 16-byte skip checkpoints appended for lists with `> SKIP_STRIDE` blocks.
#[inline]
pub const fn skip_entries_count(block_count: u32) -> usize {
    if block_count <= SKIP_STRIDE {
        0
    } else {
        ((block_count - 1) / SKIP_STRIDE) as usize
    }
}

/// Trailing skip-table byte length appended to `postings.bin` for lists with `> SKIP_STRIDE` blocks:
/// `num_skips * 16` checkpoint bytes followed by `num_skips + 1` per-stride `max_qtf` bytes.
#[inline]
pub const fn skip_table_bytes(block_count: u32) -> usize {
    let n = skip_entries_count(block_count);
    if n == 0 {
        0
    } else {
        n * SKIP_ENTRY_BYTES + (n + 1)
    }
}

/// Top 3 bits of `BlockHeader::pos_byte_len` tag the Segment v2.3 position block encoding:
/// bit 2 (value 4) marks a cont-free block (no entry sets a cont bit, so positions store
/// without the two cont bits), bit 1 a single-position block, bit 0 a mixed-field block.
pub const POS_TAG_SHIFT: u32 = 29;
pub const POS_LEN_MASK: u32 = (1u32 << POS_TAG_SHIFT) - 1;
/// Body-only PFOR-BP128 positions with `multi_pos` bitmap (unshifted, `field == 2` implied).
pub const POS_TAG_BODY_PFOR: u32 = 0 << POS_TAG_SHIFT;
/// Mixed-field PFOR-BP128 positions with `multi_pos` bitmap (`(pos << 2) | field_id`).
pub const POS_TAG_MIXED_PFOR: u32 = 1 << POS_TAG_SHIFT;
/// Body-only PFOR-BP128 positions where every doc in the block has `plen == 1` (no bitmap).
pub const POS_TAG_BODY_SINGLE: u32 = 2 << POS_TAG_SHIFT;
/// Mixed-field PFOR-BP128 positions where every doc in the block has `plen == 1` (no bitmap).
pub const POS_TAG_MIXED_SINGLE: u32 = 3 << POS_TAG_SHIFT;
/// Cont-free body-only PFOR positions (plain logical positions, `field == 2` implied).
pub const POS_TAG_BODY_CF_PFOR: u32 = 4 << POS_TAG_SHIFT;
/// Cont-free mixed-field PFOR positions (`(logical_pos << 2) | field_id`).
pub const POS_TAG_MIXED_CF_PFOR: u32 = 5 << POS_TAG_SHIFT;
/// Cont-free body-only single positions (plain logical positions).
pub const POS_TAG_BODY_CF_SINGLE: u32 = 6 << POS_TAG_SHIFT;
/// Cont-free mixed-field single positions (`(logical_pos << 2) | field_id`).
pub const POS_TAG_MIXED_CF_SINGLE: u32 = 7 << POS_TAG_SHIFT;

pub const BM25_K1: f32 = 1.2;
pub const B_TITLE: f32 = 0.50;
pub const B_HEADING: f32 = 0.55;
pub const B_CODE: f32 = 0.30;
pub const B_BODY: f32 = 0.75;

const TF_FLAG_HAS_TITLE_CODE: u8 = 0x10;
const TF_FLAG_HAS_TITLE: u8 = 0x20;
const TF_FLAG_DOC_PFOR: u8 = 0x40;
const TF_FLAG_TF_PFOR: u8 = 0x80;
const MAX_QTF_MASK: u8 = 0x3f;
const MAX_QTF_FLAG_HAS_HEADING: u8 = 0x40;
const MAX_PFOR_EXC: usize = 32;

/// Bytes that one packed byte stands for at most: four of them can be a block of 128 KiB.
pub(crate) const MOST_PER_PACKED_BYTE: usize = 32 * 1024;
/// Upper bound on any single unpacked zstd part or block (matches the format's u32 block limit).
pub(crate) const MAX_DECOMPRESSED_PART: usize = u32::MAX as usize;
/// Frames declaring more than this stream piece by piece instead of pre-allocating up front.
const DIRECT_UNPACK_CAP: usize = 16 * 1024 * 1024;

#[cfg(not(target_family = "wasm"))]
fn decompress_bounded(packed: &[u8], limit: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind, Read};
    let mut decoder = zstd::stream::read::Decoder::new(packed)?;
    let mut out = Vec::new();
    let mut chunk = [0u8; 8 * 1024];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > limit {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "packed block exceeds maximum decompressed size",
                    ));
                }
                out.try_reserve(n).map_err(|_| {
                    Error::new(ErrorKind::OutOfMemory, "packed block exceeds available memory")
                })?;
                out.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Unpacks a block of `docstore.bin` into `out`. Room is made for the size that the block records, unless
/// so few packed bytes cannot have it. Of that room, only what is written takes memory.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn zstd_decompress_into(
    src: &[u8],
    dict: Option<&UnpackDict>,
    out: &mut Buffer,
) -> bool {
    out.clear();
    let most = src.len().saturating_mul(MOST_PER_PACKED_BYTE).min(MAX_DECOMPRESSED_PART);
    match zstd::zstd_safe::get_frame_content_size(src) {
        Ok(Some(size)) => {
            let size = usize::try_from(size).unwrap_or(usize::MAX);
            if size > most {
                return false;
            }
            if size > DIRECT_UNPACK_CAP && dict.is_none() {
                return decompress_bounded(src, size).is_ok_and(|raw| fill(out, &raw));
            }
            make_room(out, size) && unpack(src, dict, out)
        }
        // Only a block that is packed without a dictionary can lack it. Unpacked piece by piece, bounded
        // so a crafted frame without a content size cannot exhaust memory.
        Ok(None) => decompress_bounded(src, most).is_ok_and(|raw| fill(out, &raw)),
        Err(_) => false,
    }
}

#[cfg(target_family = "wasm")]
pub(crate) fn zstd_decompress_into(
    src: &[u8],
    dict: Option<&UnpackDict>,
    out: &mut Buffer,
) -> bool {
    unpack(src, dict, out)
}

/// Unpacks a part of a file at once into room of the right size, enforcing `limit` before
/// allocating or materializing the output.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn unpack_part_with_limit(packed: &[u8], limit: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind};
    let most =
        packed.len().saturating_mul(MOST_PER_PACKED_BYTE).min(MAX_DECOMPRESSED_PART).min(limit);
    match zstd::zstd_safe::get_frame_content_size(packed) {
        Ok(Some(size)) => {
            let size = usize::try_from(size).unwrap_or(usize::MAX);
            if size > most {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "packed part declares more bytes than allowed",
                ));
            }
            if size > DIRECT_UNPACK_CAP {
                return decompress_bounded(packed, size);
            }
            let mut out = Vec::new();
            out.try_reserve_exact(size).map_err(|_| {
                Error::new(ErrorKind::OutOfMemory, "packed part exceeds available memory")
            })?;
            zstd::zstd_safe::decompress(&mut out, packed).map_err(|code| {
                Error::new(ErrorKind::InvalidData, zstd::zstd_safe::get_error_name(code))
            })?;
            Ok(out)
        }
        Ok(None) => decompress_bounded(packed, most),
        Err(_) => Err(Error::new(ErrorKind::InvalidData, "invalid zstd frame header")),
    }
}

/// Unpacks a part of a file at once into room of the right size, when the part says what that is.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn unpack_part(packed: &[u8]) -> std::io::Result<Vec<u8>> {
    unpack_part_with_limit(packed, MAX_DECOMPRESSED_PART)
}

#[cfg(target_family = "wasm")]
pub(crate) fn unpack_part_with_limit(packed: &[u8], limit: usize) -> std::io::Result<Vec<u8>> {
    let most =
        packed.len().saturating_mul(MOST_PER_PACKED_BYTE).min(MAX_DECOMPRESSED_PART).min(limit);
    crate::block_zstd::unpack_part_bounded(packed, most)
}

#[cfg(target_family = "wasm")]
pub(crate) fn unpack_part(packed: &[u8]) -> std::io::Result<Vec<u8>> {
    unpack_part_with_limit(packed, MAX_DECOMPRESSED_PART)
}

/// The bit of a packed frequency that says that the document has the word just as it was typed.
pub(crate) const TYPED: u32 = 1 << 9;
/// The same bit in an index of `TF_SAT_LUT`.
pub(crate) const TYPED_LIFT: u8 = (TYPED >> 3) as u8;
/// What a word adds to a score when it is as typed, as a share of how much it counts.
pub(crate) const TYPED_GAIN: f32 = 0.3;

/// Precomputed BM25F TF-saturation table for 6-bit log-quantized pseudo-TF (indices 0..64), and after
/// it the same with `TYPED_GAIN`. The rest, which only a damaged file asks for, has the most there is, so that a
/// byte needs no check.
pub const TF_SAT_LUT: [f32; 256] = build_tf_lut();

const fn build_tf_lut() -> [f32; 256] {
    let mut lut = [0.0f32; 256];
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
    while i < 256 {
        lut[i] = if i < 128 { lut[i - 64] + TYPED_GAIN } else { lut[127] };
        i += 1;
    }
    lut
}

/// `String::from_utf8_lossy` looks at one byte after the other, and `from_utf8` at many.
pub fn text_of(bytes: &[u8]) -> Cow<'_, str> {
    std::str::from_utf8(bytes).map_or_else(|_| String::from_utf8_lossy(bytes), Cow::Borrowed)
}

#[inline]
pub fn idf(doc_count: u32, df: u32) -> f32 {
    // Never zero, even for a word that every doc of a large index has: a match must count for something.
    let n = f64::from(doc_count.max(1));
    let d = f64::from(df).min(n);
    ((n - d + 0.5) / (d + 0.5)).ln_1p() as f32
}

const WHOLE_SCORE: f64 = (1u128 << 100) as f64;

/// A score as a whole number, for sums that must not depend on the order of their parts. Scores
/// above 2^-76 convert exactly, and millions of the highest ones still fit in a sum.
#[inline]
pub fn whole_score(score: f32) -> u128 {
    // A float is 24 bits and a power of two, so moving the bits is enough.
    let bits = score.to_bits();
    let (power, digits) = (bits >> 23, bits & 0x7F_FFFF | 0x80_0000);
    if (50..150).contains(&power) {
        return u128::from(digits) << (power - 50);
    }
    (f64::from(score) * WHOLE_SCORE) as u128
}

#[inline]
pub fn from_whole_score(sum: u128) -> f32 {
    (sum as f64 / WHOLE_SCORE) as f32
}

/// Fast table-lookup BM25F score from packed TF `(quant6 << 3) | (in_heading << 2) | (in_title << 1) | in_title_code`,
/// with or without `TYPED`.
#[inline]
pub fn bm25f_score_from_qtf(term_idf: f32, packed_tf: u32) -> f32 {
    let idx = ((packed_tf >> 3) as usize).min(TF_SAT_LUT.len() - 1);
    term_idf * TF_SAT_LUT[idx]
}

/// What `TYPED` in a packed frequency adds to a score that was not read from `TF_SAT_LUT`.
#[inline]
pub(crate) fn typed_gain(term_idf: f32, packed_tf: u32) -> f32 {
    if packed_tf & TYPED == 0 {
        0.0
    } else {
        term_idf * TYPED_GAIN
    }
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

/// Heading-free fast path for `pack_bm25f_tf` using per-document precomputed BM25F length
/// denominators `norm_f = (1.0 - B_f + B_f * (dl_f / avgdl_f.max(1.0))).max(0.1)`.
/// Produces bit-for-bit identical output to `pack_bm25f_tf` when `tf_heading == 0`.
#[inline]
pub(crate) fn pack_bm25f_tf_3_norms(
    schema: &IndexSchema,
    tf_title: u32,
    tf_code: u32,
    tf_body: u32,
    norm_title: f32,
    norm_code: f32,
    norm_body: f32,
) -> u32 {
    let mut pseudo = 0.0f32;
    if tf_title > 0 {
        pseudo += schema.fields.weights.title * (tf_title as f32) / norm_title;
    }
    if tf_code > 0 {
        pseudo += schema.fields.weights.code * (tf_code as f32) / norm_code;
    }
    if tf_body > 0 {
        pseudo += schema.fields.weights.body * (tf_body as f32) / norm_body;
    }
    let q = quantize_pseudo_tf(pseudo);
    let in_title = u32::from(tf_title > 0);
    let in_title_code = u32::from(tf_title > 0 || tf_code > 0);
    (q << 3) | (in_title << 1) | in_title_code
}

/// Packs BM25F quantized TF + exact field flags:
/// `(quant6 << 3) | (in_heading << 2) | (in_title << 1) | in_title_code`.
#[inline]
#[expect(clippy::too_many_arguments, reason = "hot-path BM25F scorer takes per-field stats inline")]
pub fn pack_bm25f_tf(
    schema: &IndexSchema,
    tf_title: u32,
    tf_code: u32,
    tf_body: u32,
    tf_heading: u32,
    dl_title: f32,
    dl_code: f32,
    dl_body: f32,
    dl_heading: f32,
    avgdl_title: f32,
    avgdl_code: f32,
    avgdl_body: f32,
    avgdl_heading: f32,
) -> u32 {
    let mut pseudo = 0.0f32;
    if tf_title > 0 {
        let norm = 1.0 - B_TITLE + B_TITLE * (dl_title / avgdl_title.max(1.0));
        pseudo += schema.fields.weights.title * (tf_title as f32) / norm.max(0.1);
    }
    if tf_code > 0 {
        let norm = 1.0 - B_CODE + B_CODE * (dl_code / avgdl_code.max(1.0));
        pseudo += schema.fields.weights.code * (tf_code as f32) / norm.max(0.1);
    }
    if tf_body > 0 {
        let norm = 1.0 - B_BODY + B_BODY * (dl_body / avgdl_body.max(1.0));
        pseudo += schema.fields.weights.body * (tf_body as f32) / norm.max(0.1);
    }
    if tf_heading > 0 {
        let norm = 1.0 - B_HEADING + B_HEADING * (dl_heading / avgdl_heading.max(1.0));
        pseudo += schema.fields.weights.heading * (tf_heading as f32) / norm.max(0.1);
    }
    let q = quantize_pseudo_tf(pseudo);
    let in_heading = u32::from(tf_heading > 0);
    let in_title = u32::from(tf_title > 0);
    let in_title_code = u32::from(tf_title > 0 || tf_code > 0);
    (q << 3) | (in_heading << 2) | (in_title << 1) | in_title_code
}

/// Compact Segment v2.3 varint-delta posting block header (~6–7 bytes for typical full blocks):
/// `varint(first_doc_delta)`, `varint(span)`, `varint((pos_len << 2) | pos_tag)`,
/// `doc_bits: u8`, `tf_meta: u8`, `max_qtf_and_flags: u8`, plus tail-only `count_m1: u8`.
#[derive(Debug, Default, Clone, Copy)]
pub struct BlockHeader {
    pub first_doc: u32,
    pub last_doc: u32,
    pub pos_byte_len: u32,
    pub count_m1: u8,
    pub doc_bits: u8,
    pub tf_meta: u8,
    /// Low 6 bits: `max_qtf` (`0..=63`); bit 6 (`MAX_QTF_FLAG_HAS_HEADING`): block has a heading match.
    pub(crate) max_qtf_raw: u8,
    pub hdr_len: u8,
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
        let has_heading = (packed_tf & 4) != 0;
        let q6 = packed_tf >> 3;
        let q6_u8 = if q6 > 63 { 63 } else { q6 as u8 };
        Self {
            first_doc: doc,
            last_doc: doc,
            pos_byte_len: 0,
            count_m1: 0,
            doc_bits: 0,
            tf_meta: flags,
            max_qtf_raw: q6_u8 | (if has_heading { MAX_QTF_FLAG_HAS_HEADING } else { 0 }),
            hdr_len: 0,
        }
    }

    #[inline]
    pub const fn max_qtf(&self) -> u8 {
        self.max_qtf_raw & MAX_QTF_MASK
    }

    #[inline]
    pub const fn header_bytes(&self) -> usize {
        self.hdr_len as usize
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
    pub const fn has_heading(&self) -> bool {
        (self.max_qtf_raw & MAX_QTF_FLAG_HAS_HEADING) != 0
    }

    #[inline]
    pub const fn has_non_body(&self) -> bool {
        ((self.tf_meta & TF_FLAG_HAS_TITLE_CODE) | (self.max_qtf_raw & MAX_QTF_FLAG_HAS_HEADING))
            != 0
    }

    #[inline]
    pub const fn has_doc_pfor(&self) -> bool {
        (self.tf_meta & TF_FLAG_DOC_PFOR) != 0
    }

    #[inline]
    pub const fn has_tf_pfor(&self) -> bool {
        (self.tf_meta & TF_FLAG_TF_PFOR) != 0
    }

    /// True iff this full 128-doc block has strictly consecutive doc IDs (`first_doc + i`).
    #[inline]
    pub const fn is_consecutive(&self) -> bool {
        self.doc_bits == 0 && !self.has_doc_pfor()
    }

    #[inline]
    pub fn doc_payload_bytes(&self, payload: &[u8]) -> usize {
        if self.has_doc_pfor() {
            2 + usize::from(self.doc_bits) * 16 + payload[0] as usize
        } else {
            usize::from(self.doc_bits) * 16
        }
    }

    #[inline]
    pub const fn pos_payload_len(&self) -> usize {
        (self.pos_byte_len & POS_LEN_MASK) as usize
    }

    #[inline]
    pub fn block_max_score(&self, term_idf: f32, lift: u8) -> f32 {
        term_idf * TF_SAT_LUT[usize::from(self.max_qtf() | lift)]
    }

    #[inline]
    pub fn write_to(&self, prev_last_doc: u32, is_first: bool, out: &mut Vec<u8>) {
        let doc_delta = if is_first { self.first_doc } else { self.first_doc - prev_last_doc - 1 };
        write_varint(doc_delta, out);
        write_varint(self.last_doc - self.first_doc, out);
        let tag3 = self.pos_byte_len >> POS_TAG_SHIFT;
        let plen = self.pos_byte_len & POS_LEN_MASK;
        write_varint((plen << 3) | tag3, out);
        out.push(self.doc_bits);
        out.push(self.tf_meta);
        out.push(self.max_qtf_raw);
        if self.doc_bits == VARINT_MODE {
            out.push(self.count_m1);
        }
    }

    #[inline]
    pub fn read_from(buf: &[u8], prev_last_doc: u32, is_first: bool) -> Self {
        Self::read_from_inline(buf, prev_last_doc, is_first)
    }

    #[expect(clippy::inline_always, reason = "for the loop that only reads headers")]
    #[inline(always)]
    pub(crate) fn read_from_inline(buf: &[u8], prev_last_doc: u32, is_first: bool) -> Self {
        let mut c = 0usize;
        let doc_delta = read_varint(buf, &mut c);
        let first_doc = if is_first { doc_delta } else { prev_last_doc + 1 + doc_delta };
        let span = read_varint(buf, &mut c);
        let last_doc = first_doc + span;
        let pos_tagged = read_varint(buf, &mut c);
        let pos_byte_len = ((pos_tagged & 7) << POS_TAG_SHIFT) | (pos_tagged >> 3);
        let doc_bits = buf[c];
        let tf_meta = buf[c + 1];
        let max_qtf_raw = buf[c + 2];
        c += 3;
        let count_m1 = if doc_bits == VARINT_MODE {
            let v = buf[c];
            c += 1;
            v
        } else {
            (BLOCK_LEN - 1) as u8
        };
        Self {
            first_doc,
            last_doc,
            pos_byte_len,
            count_m1,
            doc_bits,
            tf_meta,
            max_qtf_raw,
            hdr_len: c as u8,
        }
    }

    /// Total bytes occupied by this block (header + payload) in `postings.bin` in O(1).
    #[inline]
    pub fn total_bytes(&self, payload: &[u8]) -> usize {
        let hlen = usize::from(self.hdr_len);
        if self.doc_bits == VARINT_MODE {
            let doc_len = u16::from_le_bytes(payload[0..2].try_into().unwrap()) as usize;
            let tf_len = u16::from_le_bytes(payload[2..4].try_into().unwrap()) as usize;
            hlen + 4 + doc_len + tf_len
        } else {
            let doc_bytes = self.doc_payload_bytes(payload);
            let tf_payload = &payload[doc_bytes..];
            let tf_bytes = if self.has_tf_pfor() {
                3 + usize::from(self.tf_bits()) * 16 + tf_payload[1] as usize
            } else {
                1 + usize::from(self.tf_bits()) * 16
            };
            hlen + doc_bytes + tf_bytes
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
    let b0 = buf[*cursor];
    *cursor += 1;
    if b0 < 0x80 {
        return u32::from(b0);
    }
    read_varint_slow(buf, cursor, b0)
}

#[cold]
#[inline(never)]
fn read_varint_slow(buf: &[u8], cursor: &mut usize, b0: u8) -> u32 {
    let mut result = u32::from(b0 & 0x7f);
    let mut shift = 7u32;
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
    pub skip_entries: Vec<(u32, u32, u32, u32)>,
    pub stride_max_qtfs: Vec<u8>,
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
            skip_entries: Vec::with_capacity(64),
            stride_max_qtfs: Vec::with_capacity(65),
        }
    }
}

/// Chooses the exact minimum-byte `(bits, use_pfor, max_bits)` for a 128-value slice using a
/// single-pass bit-width histogram and exact varint exception byte accounting.
#[inline]
fn select_pfor_bits(vals: &[u32; BLOCK_LEN], pfor_header_overhead: usize) -> (u8, bool, u8) {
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
        return (0, false, 0);
    }

    let raw_cost = usize::from(max_bits) * 16;
    let mut best_bits = max_bits;
    let mut best_cost = raw_cost;
    let mut best_pfor = false;
    let mut exc_count = 0usize;
    let lo = max_bits.saturating_sub(10);

    for b in (lo..max_bits).rev() {
        exc_count += usize::from(hist[b as usize + 1]);
        if exc_count > MAX_PFOR_EXC {
            break;
        }
        // Exact exception stream size: 1B slot index + exact LEB128 varint length of `v >> b`.
        let mut exc_bytes = 0usize;
        for bw in (b + 1)..=max_bits {
            let cnt = usize::from(hist[bw as usize]);
            if cnt > 0 {
                let hi_bits = usize::from(bw - b);
                let vlen = (hi_bits - 1) / 7 + 1;
                exc_bytes += cnt * (1 + vlen);
            }
        }
        if exc_bytes > 255 {
            continue;
        }
        let cost = usize::from(b) * 16 + pfor_header_overhead + exc_bytes;
        if cost < best_cost {
            best_cost = cost;
            best_bits = b;
            best_pfor = true;
        }
    }

    (best_bits, best_pfor, max_bits)
}

/// Splits a 128-value slice into `best_bits`-wide `lows` and up to `MAX_PFOR_EXC` high-bit exceptions.
#[inline]
fn split_pfor_lows_and_excs(
    vals: &[u32; BLOCK_LEN],
    best_bits: u8,
) -> ([u32; BLOCK_LEN], [(u8, u32); MAX_PFOR_EXC], usize) {
    let mask = if best_bits == 32 { u32::MAX } else { (1u32 << best_bits) - 1 };
    let mut lows = [0u32; BLOCK_LEN];
    let mut excs = [(0u8, 0u32); MAX_PFOR_EXC];
    let mut n_exc = 0usize;
    for (i, &v) in vals.iter().enumerate() {
        lows[i] = v & mask;
        if best_bits < 32 && v > mask {
            excs[n_exc] = (i as u8, v >> best_bits);
            n_exc += 1;
        }
    }
    (lows, excs, n_exc)
}

/// Encodes a 128-value slice with PFOR-BP128 using exact varint exception byte accounting.
fn encode_pfor_chunk(bp: BitPacker4x, vals: &[u32; BLOCK_LEN], out: &mut Vec<u8>) {
    let (best_bits, use_pfor, max_bits) = select_pfor_bits(vals, 0);
    if max_bits == 0 {
        out.push(0);
        out.push(0);
        return;
    }
    let mut cbuf = [0u8; 4 * BLOCK_LEN];
    if !use_pfor {
        out.push(max_bits);
        out.push(0);
        let written = bp.compress(vals, &mut cbuf, max_bits);
        out.extend_from_slice(&cbuf[..written]);
        return;
    }

    let (lows, excs, n_exc) = split_pfor_lows_and_excs(vals, best_bits);
    out.push(best_bits);
    out.push(n_exc as u8);
    if best_bits > 0 {
        let written = bp.compress(&lows, &mut cbuf, best_bits);
        out.extend_from_slice(&cbuf[..written]);
    }
    for &(idx, hi) in &excs[..n_exc] {
        out.push(idx);
        write_varint(hi, out);
    }
}

/// Encodes a 128-value posting/TF array using either plain BP128 or PFOR-BP128 with a 2-byte
/// `[exc_byte_len: u8, n_exc: u8]` prefix (for O(1) block skipping). Returns `(bits, is_pfor)`.
fn encode_adaptive_bp128_into(
    bp: BitPacker4x,
    vals: &[u32; BLOCK_LEN],
    comp_buf: &mut [u8; 4 * BLOCK_LEN],
    out: &mut Vec<u8>,
) -> (u8, bool) {
    let (best_bits, use_pfor, max_bits) = select_pfor_bits(vals, 2);
    if !use_pfor {
        if max_bits > 0 {
            let written = bp.compress(vals, comp_buf, max_bits);
            out.extend_from_slice(&comp_buf[..written]);
        }
        return (max_bits, false);
    }

    let (lows, excs, n_exc) = split_pfor_lows_and_excs(vals, best_bits);
    let hdr_pos = out.len();
    out.push(0); // exc_byte_len placeholder
    out.push(n_exc as u8);
    if best_bits > 0 {
        let written = bp.compress(&lows, comp_buf, best_bits);
        out.extend_from_slice(&comp_buf[..written]);
    }
    let exc_start = out.len();
    for &(idx, hi) in &excs[..n_exc] {
        out.push(idx);
        write_varint(hi, out);
    }
    out[hdr_pos] = (out.len() - exc_start) as u8;
    (best_bits, true)
}

/// Decodes one PFOR-BP128 128-value chunk (`bits`-wide packed lows + `n_exc` varint high patches)
/// into `out`, returning the number of bytes consumed from `data`.
#[inline]
fn decode_pfor_chunk_into(
    bp: BitPacker4x,
    data: &[u8],
    bits: u8,
    n_exc: usize,
    out: &mut [u32; BLOCK_LEN],
) -> usize {
    let mut c = if bits == 0 {
        out.fill(0);
        0
    } else {
        bp.decompress(data, out, bits)
    };
    for _ in 0..n_exc {
        let idx = data[c] as usize;
        c += 1;
        let hi = read_varint(data, &mut c);
        out[idx] |= hi << bits;
    }
    c
}

#[inline]
fn varint_cost(v: u32) -> usize {
    let mut n = 1usize;
    let mut v = v >> 7;
    while v > 0 {
        n += 1;
        v >>= 7;
    }
    n
}

/// Packs `vals` at exactly `bits` bits each (least significant bit first), with no padding to a
/// full block. `bits == 0` writes nothing.
#[inline]
fn pack_bits_len(vals: &[u32], bits: u8, out: &mut Vec<u8>) {
    if bits == 0 {
        return;
    }
    let bits = u32::from(bits);
    let mut acc: u64 = 0;
    let mut nbits: u32 = 0;
    for &v in vals {
        acc |= u64::from(v) << nbits;
        nbits += bits;
        while nbits >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            nbits -= 8;
        }
    }
    if nbits > 0 {
        out.push(acc as u8);
    }
}

/// Unpacks the next `out.len()` values of `bits` bits from `data[*c..]`, carrying the bit
/// buffer (`acc`/`nbits`) across calls so a packed tail can stream a prefix at a time.
#[inline]
fn unpack_bits_into(
    data: &[u8],
    bits: u8,
    acc: &mut u64,
    nbits: &mut u32,
    c: &mut usize,
    out: &mut [u32],
) {
    if bits == 0 {
        out.fill(0);
        return;
    }
    let bits = u32::from(bits);
    let mask = (1u64 << bits) - 1;
    for slot in out.iter_mut() {
        while *nbits < bits {
            *acc |= u64::from(data[*c]) << *nbits;
            *c += 1;
            *nbits += 8;
        }
        *slot = (*acc & mask) as u32;
        *acc >>= bits;
        *nbits -= bits;
    }
}

/// Whole-slice inverse of `pack_bits_len` for the width tests.
#[cfg(test)]
#[inline]
fn unpack_bits_len(data: &[u8], bits: u8, out: &mut [u32]) -> usize {
    if bits == 0 {
        out.fill(0);
        return 0;
    }
    let bits = u32::from(bits);
    let mask = (1u64 << bits) - 1;
    let mut acc: u64 = 0;
    let mut nbits: u32 = 0;
    let mut c = 0usize;
    for slot in out.iter_mut() {
        while nbits < bits {
            acc |= u64::from(data[c]) << nbits;
            c += 1;
            nbits += 8;
        }
        *slot = (acc & mask) as u32;
        acc >>= bits;
        nbits -= bits;
    }
    c
}

/// A packed tail must beat varints by this many bytes to be kept: entering the packed
/// form at decode time costs a header read, an exception scan and a wider unpack loop,
/// which small savings do not repay on search-heavy rows.
const TAIL_PACK_MARGIN: usize = 16;

fn encode_pfor_stream(bp: BitPacker4x, deltas: &[u32], out: &mut Vec<u8>) {
    let total = deltas.len();
    let mut i = 0usize;
    while i + BLOCK_LEN <= total {
        let chunk: &[u32; BLOCK_LEN] = deltas[i..i + BLOCK_LEN].try_into().unwrap();
        encode_pfor_chunk(bp, chunk, out);
        i += BLOCK_LEN;
    }
    let tail = &deltas[i..];
    if tail.is_empty() {
        return;
    }
    // The tail (< 128 values) is framed by one mode byte: 0 = varints to the block end,
    // 1 = a true-length packed chunk (`[bits, n_exc]`, `bits`-wide lows for exactly the tail
    // values, then varint high patches) in the same shape as a full chunk. The encoder keeps
    // whichever is smaller in exact bytes (packed by a margin, see `TAIL_PACK_MARGIN`);
    // padding a tail to 128 values loses to varints far more often than it wins, so lengths
    // are the tail's own.
    let varint_bytes: usize = tail.iter().map(|&v| varint_cost(v)).sum();
    // Exact true-length costs: plain at `max_bits`, or PFOR at each lower width whose
    // exception count fits, payload `ceil(r * bits / 8)` bytes plus the patches.
    let max_bits = tail.iter().map(|&v| (32 - v.leading_zeros()) as u8).max().unwrap_or(0);
    let mut packed_bytes = 1 + 2 + (tail.len() * usize::from(max_bits)).div_ceil(8);
    let mut best_bits = max_bits;
    let mut use_pfor = false;
    if max_bits > 0 {
        for b in (max_bits.saturating_sub(10)..max_bits).rev() {
            let mask = (1u32 << b) - 1;
            let mut exc_bytes = 0usize;
            let mut cnt = 0usize;
            for &v in tail {
                if v > mask {
                    cnt += 1;
                    exc_bytes += 1 + varint_cost(v >> b);
                }
            }
            if cnt > MAX_PFOR_EXC {
                break;
            }
            if exc_bytes > 255 {
                continue;
            }
            let cost = 1 + 2 + (tail.len() * usize::from(b)).div_ceil(8) + exc_bytes;
            if cost < packed_bytes {
                packed_bytes = cost;
                best_bits = b;
                use_pfor = true;
            }
        }
    }
    if packed_bytes + TAIL_PACK_MARGIN >= varint_bytes {
        out.push(0);
        for &v in tail {
            write_varint(v, out);
        }
        return;
    }
    out.push(1);
    if use_pfor {
        let mut padded = [0u32; BLOCK_LEN];
        padded[..tail.len()].copy_from_slice(tail);
        let (lows, excs, n_exc) = split_pfor_lows_and_excs(&padded, best_bits);
        out.push(best_bits);
        out.push(n_exc as u8);
        pack_bits_len(&lows[..tail.len()], best_bits, out);
        for &(idx, hi) in &excs[..n_exc] {
            out.push(idx);
            write_varint(hi, out);
        }
    } else {
        out.push(max_bits);
        out.push(0);
        pack_bits_len(tail, max_bits, out);
    }
}

/// Fills `deltas_scratch` with the stored form of every entry, plus the multiplicity
/// side data. Generic over the stored form so each caller's transform is branch-free.
fn fill_pos_deltas(
    pos_ranges: &[(u32, u32)],
    pos_arena: &[u32],
    deltas_scratch: &mut Vec<u32>,
    bitmap: &mut [u8; BLOCK_LEN / 8],
    multi_slots: &mut [u8; BLOCK_LEN],
    multi_lens: &mut Vec<u32>,
    stored: impl Fn(u32) -> u32,
) -> (usize, bool) {
    let mut multi_cnt = 0usize;
    let mut all_doubles = true;
    for (i, &(pstart, plen)) in pos_ranges.iter().enumerate() {
        let slice = &pos_arena[pstart as usize..(pstart + plen) as usize];
        let mut prev = stored(slice[0]);
        deltas_scratch.push(prev);
        if plen > 1 {
            bitmap[i >> 3] |= 1u8 << (i & 7);
            multi_slots[multi_cnt] = i as u8;
            multi_cnt += 1;
            if plen > 2 {
                all_doubles = false;
            }
            multi_lens.push(plen - 2);
            for &ep in &slice[1..] {
                let v = stored(ep);
                deltas_scratch.push(v - prev - 1);
                prev = v;
            }
        }
    }
    (multi_cnt, all_doubles)
}

/// Encodes one posting block's positions using a unified PFOR-BP128 stream:
/// - `all_single` tags omit multiplicity metadata completely (0 header bytes)
/// - multi-pos blocks use adaptive multiplicity (sparse/bitmap × all-doubles/general) followed
///   by a single unified PFOR-BP128 stream with zero heap allocation per block.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per block state the encoding chooses between; its two callers pass the block as-is"
)]
pub fn encode_pfor_pos_block(
    bp: BitPacker4x,
    has_title_code: bool,
    any_cont: bool,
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
    let mut multi_slots = [0u8; BLOCK_LEN];
    multi_lens.clear();
    deltas_scratch.clear();
    // A block with no cont bit in any entry stores positions without the two cont
    // bits (plain logical positions for body-only, `(pos << 2) | field` for mixed);
    // a block with any cont entry stores exactly as before this format.
    let (multi_cnt, all_doubles) = match (has_title_code, any_cont) {
        (true, true) => fill_pos_deltas(
            pos_ranges,
            pos_arena,
            deltas_scratch,
            &mut bitmap,
            &mut multi_slots,
            multi_lens,
            |ep| ep,
        ),
        (true, false) => fill_pos_deltas(
            pos_ranges,
            pos_arena,
            deltas_scratch,
            &mut bitmap,
            &mut multi_slots,
            multi_lens,
            |ep| ((ep >> 4) << 2) | (ep & 3),
        ),
        (false, true) => fill_pos_deltas(
            pos_ranges,
            pos_arena,
            deltas_scratch,
            &mut bitmap,
            &mut multi_slots,
            multi_lens,
            |ep| ep >> 2,
        ),
        (false, false) => fill_pos_deltas(
            pos_ranges,
            pos_arena,
            deltas_scratch,
            &mut bitmap,
            &mut multi_slots,
            multi_lens,
            |ep| ep >> 4,
        ),
    };

    let all_single = multi_cnt == 0;
    if !all_single {
        if all_doubles {
            if 2 + multi_cnt < 1 + bm_bytes {
                // Mode 0: sparse all-doubles `[0, k, slot_0..slot_{k-1}]`
                positions_out.push(0);
                positions_out.push(multi_cnt as u8);
                positions_out.extend_from_slice(&multi_slots[..multi_cnt]);
            } else {
                // Mode 2: bitmap all-doubles `[2, bitmap]`
                positions_out.push(2);
                positions_out.extend_from_slice(&bitmap[..bm_bytes]);
            }
        } else if 1 + multi_cnt < bm_bytes {
            // Mode 1: sparse general `[1, k, slot_0, varint(plen-2), ...]`
            positions_out.push(1);
            positions_out.push(multi_cnt as u8);
            for j in 0..multi_cnt {
                positions_out.push(multi_slots[j]);
                write_varint(multi_lens[j], positions_out);
            }
        } else {
            // Mode 3: bitmap general `[3, bitmap, varints(plen-2)]`
            positions_out.push(3);
            positions_out.extend_from_slice(&bitmap[..bm_bytes]);
            for &ml in multi_lens.iter() {
                write_varint(ml, positions_out);
            }
        }
    }

    encode_pfor_stream(bp, deltas_scratch, positions_out);

    let written = (positions_out.len() - start_len) as u32;
    let tag = match (has_title_code, all_single, any_cont) {
        (false, false, true) => POS_TAG_BODY_PFOR,
        (true, false, true) => POS_TAG_MIXED_PFOR,
        (false, true, true) => POS_TAG_BODY_SINGLE,
        (true, true, true) => POS_TAG_MIXED_SINGLE,
        (false, false, false) => POS_TAG_BODY_CF_PFOR,
        (true, false, false) => POS_TAG_MIXED_CF_PFOR,
        (false, true, false) => POS_TAG_BODY_CF_SINGLE,
        (true, true, false) => POS_TAG_MIXED_CF_SINGLE,
    };
    written | tag
}

/// Encodes posting lists one after another, and holds only one block of the current list unpacked.
#[derive(Debug)]
pub struct ListEncoder {
    /// The lists that are finished, for `postings.bin` and `positions.bin`.
    pub postings: Vec<u8>,
    pub positions: Vec<u8>,
    /// The documents that are not in a block yet, at most `BLOCK_LEN`.
    doc_ids: Vec<u32>,
    packed_tfs: Vec<u32>,
    pos_ranges: Vec<(u32, u32)>,
    pos_arena: Vec<u32>,
    /// OR of the cont bits of the current block's entries, accumulated in `push`.
    block_cont: u32,
    /// Of the current list: its documents, its blocks, where it starts, and its best score.
    df: u32,
    block_count: u32,
    starts: (usize, usize),
    max_q6: u8,
    prev_last_doc: u32,
    scratch: EncodeScratch,
}

impl Default for ListEncoder {
    fn default() -> Self {
        Self {
            postings: Vec::new(),
            positions: Vec::new(),
            doc_ids: Vec::with_capacity(BLOCK_LEN),
            packed_tfs: Vec::with_capacity(BLOCK_LEN),
            pos_ranges: Vec::with_capacity(BLOCK_LEN),
            pos_arena: Vec::with_capacity(4 * BLOCK_LEN),
            block_cont: 0,
            df: 0,
            block_count: 0,
            starts: (0, 0),
            max_q6: 0,
            prev_last_doc: 0,
            scratch: EncodeScratch::default(),
        }
    }
}

impl ListEncoder {
    /// Adds a document, later than the ones before it, to the current list.
    pub fn push(&mut self, doc_id: u32, packed_tf: u32, positions: impl Iterator<Item = u32>) {
        if self.doc_ids.len() == BLOCK_LEN {
            self.write_block();
        }
        let start = self.pos_arena.len() as u32;
        for ep in positions {
            self.block_cont |= (ep >> 2) & 3;
            self.pos_arena.push(ep);
        }
        self.pos_ranges.push((start, self.pos_arena.len() as u32 - start));
        self.doc_ids.push(doc_id);
        self.packed_tfs.push(packed_tf);
        self.df += 1;
    }

    /// Ends the current list and begins the next one. `None` when it has no documents. An error with
    /// its size when it is too large, after which the encoder cannot be used again.
    pub fn finish(&mut self) -> Result<Option<TermMeta>, usize> {
        let meta = if self.df == 0 {
            None
        } else if self.df == 1 && self.pos_arena.len() == 1 {
            Some(TermMeta::new_pulsed(self.doc_ids[0], self.packed_tfs[0], self.pos_arena[0]))
        } else {
            self.write_block();
            self.write_skip_table();
            let (postings, positions) = self.starts;
            let len = self.postings.len() - postings;
            if len > TermMeta::MAX_POSTINGS_LEN as usize {
                return Err(len);
            }
            let (df, max_q6) = (self.df, self.max_q6);
            Some(TermMeta::new(df, postings as u32, positions as u32, len as u32, max_q6))
        };
        self.clear_block();
        self.scratch.skip_entries.clear();
        self.scratch.stride_max_qtfs.clear();
        self.starts = (self.postings.len(), self.positions.len());
        (self.df, self.block_count, self.max_q6, self.prev_last_doc) = (0, 0, 0, 0);
        Ok(meta)
    }

    /// Puts more bytes behind the list that was finished last, which has to be one with blocks.
    pub(crate) fn append(&mut self, write: impl FnOnce(&mut Vec<u8>)) {
        write(&mut self.postings);
        self.starts.0 = self.postings.len();
    }

    /// The finished lists, for `postings.bin` and `positions.bin`. The next list begins at 0 again.
    pub fn take(&mut self) -> (Vec<u8>, Vec<u8>) {
        self.starts = (0, 0);
        (std::mem::take(&mut self.postings), std::mem::take(&mut self.positions))
    }

    fn clear_block(&mut self) {
        self.doc_ids.clear();
        self.packed_tfs.clear();
        self.pos_ranges.clear();
        self.pos_arena.clear();
        self.block_cont = 0;
    }

    fn write_block(&mut self) {
        let bp = BitPacker4x::new();
        let Self { postings: postings_out, positions: positions_out, scratch, .. } = self;
        let (list_p_start, list_pos_start) = self.starts;
        let (block_count, prev_last_doc) = (self.block_count, self.prev_last_doc);
        let docs_slice = &self.doc_ids[..];
        let tfs_slice = &self.packed_tfs[..];
        let cnt = docs_slice.len();

        let first_doc = docs_slice[0];
        let last_doc = docs_slice[cnt - 1];
        if block_count.is_multiple_of(SKIP_STRIDE) {
            if block_count > 0 {
                scratch.skip_entries.push((
                    prev_last_doc,
                    first_doc,
                    (postings_out.len() - list_p_start) as u32,
                    (positions_out.len() - list_pos_start) as u32,
                ));
            }
            scratch.stride_max_qtfs.push(0);
        }
        let mut max_q6 = 1u32;
        let mut flags_or = 0u32;
        for &tf in tfs_slice {
            max_q6 = max_q6.max(tf >> 3);
            flags_or |= tf;
        }
        let has_title_code = (flags_or & 1) != 0;
        let has_title = (flags_or & 2) != 0;
        let has_heading = (flags_or & 4) != 0;
        let has_non_body = has_title_code || has_heading;
        if let Some(smq) = scratch.stride_max_qtfs.last_mut() {
            let cur_q = *smq & STRIDE_MAX_QTF_MASK;
            let q = (max_q6.min(63) as u8).max(cur_q);
            let flags = (*smq & !STRIDE_MAX_QTF_MASK)
                | (u8::from(has_title_code) * STRIDE_HAS_TITLE_CODE)
                | (u8::from(has_title) * STRIDE_HAS_TITLE);
            *smq = q | flags;
        }
        let q6_u8 = max_q6.min(63) as u8;
        self.max_q6 = self.max_q6.max(q6_u8);

        let pos_byte_len = encode_pfor_pos_block(
            bp,
            has_non_body,
            self.block_cont != 0,
            &self.pos_ranges,
            &self.pos_arena,
            &mut scratch.deltas_scratch,
            &mut scratch.multi_lens,
            positions_out,
        );
        self.block_cont = 0;

        let flags = (u8::from(has_title_code) * TF_FLAG_HAS_TITLE_CODE)
            | (u8::from(has_title) * TF_FLAG_HAS_TITLE);

        if cnt == BLOCK_LEN {
            let mut prev = first_doc;
            scratch.gap_docs[0] = 0;
            for i in 1..BLOCK_LEN {
                scratch.gap_docs[i] = docs_slice[i] - prev - 1;
                prev = docs_slice[i];
            }

            // For mixed blocks, flip `(q6 << 3) | flags` -> `q6 | (flags << 6)` so the ~95%
            // body-only docs keep tiny values (2-4 bits) and rare title/code/heading docs become PFOR exceptions.
            // Cap `min_tf` at 255 so the frame header keeps a fixed 1-byte `min_tf` for all blocks.
            let mut min_tf = u32::MAX;
            if has_non_body {
                for i in 0..BLOCK_LEN {
                    let tf = tfs_slice[i];
                    let v = (tf >> 3) | ((tf & 7) << 6);
                    scratch.compact_tfs[i] = v;
                    if v < min_tf {
                        min_tf = v;
                    }
                }
            } else {
                for i in 0..BLOCK_LEN {
                    let v = tfs_slice[i] >> 3;
                    scratch.compact_tfs[i] = v;
                    if v < min_tf {
                        min_tf = v;
                    }
                }
            }
            min_tf = min_tf.min(255);
            for slot in &mut scratch.compact_tfs {
                *slot -= min_tf;
            }

            let is_first = block_count == 0;
            let doc_delta = if is_first { first_doc } else { first_doc - prev_last_doc - 1 };
            write_varint(doc_delta, postings_out);
            write_varint(last_doc - first_doc, postings_out);
            let tag3 = pos_byte_len >> POS_TAG_SHIFT;
            let plen = pos_byte_len & POS_LEN_MASK;
            write_varint((plen << 3) | tag3, postings_out);
            let fixed_pos = postings_out.len();
            let max_qtf_byte = q6_u8 | (u8::from(has_heading) * MAX_QTF_FLAG_HAS_HEADING);
            postings_out.extend_from_slice(&[0, 0, max_qtf_byte]);

            let (doc_bits, doc_pfor) = encode_adaptive_bp128_into(
                bp,
                &scratch.gap_docs,
                &mut scratch.doc_comp_buf,
                postings_out,
            );
            postings_out.push(min_tf as u8);
            let (tf_bits, tf_pfor) = encode_adaptive_bp128_into(
                bp,
                &scratch.compact_tfs,
                &mut scratch.tf_comp_buf,
                postings_out,
            );

            let tf_meta = flags
                | tf_bits
                | (u8::from(doc_pfor) * TF_FLAG_DOC_PFOR)
                | (u8::from(tf_pfor) * TF_FLAG_TF_PFOR);
            postings_out[fixed_pos] = doc_bits;
            postings_out[fixed_pos + 1] = tf_meta;
        } else {
            scratch.scratch_varint.clear();
            scratch.scratch_tf_varint.clear();
            let mut prev = first_doc;
            for (k, &d) in docs_slice.iter().enumerate() {
                let delta = if k == 0 { 0 } else { d - prev - 1 };
                write_varint(delta, &mut scratch.scratch_varint);
                prev = d;
            }
            if has_heading {
                for &tf in tfs_slice {
                    write_varint(tf, &mut scratch.scratch_tf_varint);
                }
            } else if has_title_code {
                // Omit the zero heading bit so heading-free title/code tails keep 1-byte varints for q6 <= 31.
                for &tf in tfs_slice {
                    write_varint(((tf >> 1) & !3) | (tf & 3), &mut scratch.scratch_tf_varint);
                }
            } else {
                for &tf in tfs_slice {
                    write_varint(tf >> 3, &mut scratch.scratch_tf_varint);
                }
            }
            let hdr = BlockHeader {
                first_doc,
                last_doc,
                pos_byte_len,
                count_m1: (cnt - 1) as u8,
                doc_bits: VARINT_MODE,
                tf_meta: flags | TF_VARINT_NIBBLE,
                max_qtf_raw: q6_u8 | (u8::from(has_heading) * MAX_QTF_FLAG_HAS_HEADING),
                hdr_len: 0,
            };
            hdr.write_to(prev_last_doc, block_count == 0, postings_out);
            postings_out.extend_from_slice(&(scratch.scratch_varint.len() as u16).to_le_bytes());
            postings_out.extend_from_slice(&(scratch.scratch_tf_varint.len() as u16).to_le_bytes());
            postings_out.extend_from_slice(&scratch.scratch_varint);
            postings_out.extend_from_slice(&scratch.scratch_tf_varint);
        }

        self.prev_last_doc = last_doc;
        self.block_count += 1;
        self.clear_block();
    }

    /// Appends `num_skips * 16` checkpoint bytes followed by `num_skips + 1` per-stride `max_qtf`
    /// bytes (so single-term top-K skips 32-block strides in 1 byte compare).
    fn write_skip_table(&mut self) {
        let Self { postings, scratch, .. } = self;
        if !scratch.skip_entries.is_empty() {
            for &(prev_ld, fdoc, rel_boff, rel_poff) in &scratch.skip_entries {
                postings.extend_from_slice(&prev_ld.to_le_bytes());
                postings.extend_from_slice(&fdoc.to_le_bytes());
                postings.extend_from_slice(&rel_boff.to_le_bytes());
                postings.extend_from_slice(&rel_poff.to_le_bytes());
            }
            postings.extend_from_slice(&scratch.stride_max_qtfs);
        }
    }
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
    } else if hdr.is_consecutive() {
        // Consecutive doc IDs (`gap - 1 == 0`) — zero memory traffic!
        let base = hdr.first_doc;
        for (i, slot) in out_docs.iter_mut().enumerate() {
            *slot = base + i as u32;
        }
    } else if hdr.has_doc_pfor() {
        let n_exc = block_payload[1] as usize;
        decode_pfor_chunk_into(bp, &block_payload[2..], hdr.doc_bits, n_exc, out_docs);
        let mut prev = hdr.first_doc;
        out_docs[0] = prev;
        for slot in out_docs.iter_mut().skip(1) {
            prev += *slot + 1;
            *slot = prev;
        }
    } else if hdr.first_doc > 0 {
        // Pure BP128: fused SIMD bit-unpack + strictly-sorted delta prefix-sum (zero scalar chain).
        // `gap_docs[0] == 0`, so `initial = Some(first_doc - 1)` yields `out[0] = first_doc` and
        // `out[i] = out[i - 1] + 1 + gap_docs[i]`.
        bp.decompress_strictly_sorted(
            Some(hdr.first_doc - 1),
            block_payload,
            out_docs,
            hdr.doc_bits,
        );
    } else {
        // `first_doc == 0` with `gap_docs[0] == 0`: `None` starts at 0 with +1 between slots.
        bp.decompress(block_payload, out_docs, hdr.doc_bits);
        let mut prev = 0u32;
        out_docs[0] = 0;
        for slot in out_docs.iter_mut().skip(1) {
            prev += *slot + 1;
            *slot = prev;
        }
    }
}

/// Calls `run` with the first doc and the length of each run of consecutive docs of a block, where
/// that takes no unpacking: in blocks that leave out few docs. Returns `false` for all others.
#[inline]
pub(crate) fn for_each_run(
    hdr: &BlockHeader,
    block_payload: &[u8],
    mut run: impl FnMut(u32, u32),
) -> bool {
    if hdr.doc_bits != 0 {
        return false;
    }
    let gaps = if hdr.has_doc_pfor() { block_payload[1] } else { 0 };
    let (mut first, mut from, mut at) = (hdr.first_doc, 0u32, 2usize);
    for _ in 0..gaps {
        let place = u32::from(block_payload[at]);
        at += 1;
        run(first, place - from);
        first += place - from + read_varint(block_payload, &mut at);
        from = place;
    }
    run(first, BLOCK_LEN as u32 - from);
    true
}

#[cold]
#[inline(never)]
fn decode_varint_tfs(hdr: &BlockHeader, block_payload: &[u8], out_tfs: &mut [u32; BLOCK_LEN]) {
    let doc_len = u16::from_le_bytes(block_payload[0..2].try_into().unwrap()) as usize;
    let tf_len = u16::from_le_bytes(block_payload[2..4].try_into().unwrap()) as usize;
    let tf_bytes = &block_payload[4 + doc_len..4 + doc_len + tf_len];
    let mut c = 0usize;
    let out = &mut out_tfs[..hdr.count()];
    if hdr.has_heading() {
        for slot in out {
            *slot = read_varint(tf_bytes, &mut c);
        }
    } else if hdr.has_title_code() {
        for slot in out {
            let v = read_varint(tf_bytes, &mut c);
            *slot = ((v & !3) << 1) | (v & 3);
        }
    } else {
        for slot in out {
            *slot = read_varint(tf_bytes, &mut c) << 3;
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
    if hdr.doc_bits == VARINT_MODE {
        decode_varint_tfs(hdr, block_payload, out_tfs);
        return;
    }
    let has_non_body = hdr.has_non_body();
    let doc_bytes_len = hdr.doc_payload_bytes(block_payload);
    let min_tf = u32::from(block_payload[doc_bytes_len]);
    let tf_bits = hdr.tf_bits();
    if !hdr.has_tf_pfor() && tf_bits == 0 {
        let v = if has_non_body { ((min_tf & 63) << 3) | (min_tf >> 6) } else { min_tf << 3 };
        out_tfs.fill(v);
        return;
    }
    if hdr.has_tf_pfor() {
        let n_exc = block_payload[doc_bytes_len + 2] as usize;
        decode_pfor_chunk_into(bp, &block_payload[doc_bytes_len + 3..], tf_bits, n_exc, out_tfs);
    } else {
        bp.decompress(&block_payload[doc_bytes_len + 1..], out_tfs, tf_bits);
    }
    if has_non_body {
        for slot in out_tfs.iter_mut() {
            let v = *slot + min_tf;
            *slot = ((v & 63) << 3) | (v >> 6);
        }
    } else {
        for slot in out_tfs.iter_mut() {
            *slot = (*slot + min_tf) << 3;
        }
    }
}

/// Lazily decoded unified PFOR-BP128 position block. Of most blocks only one document is read, so where its places are
/// is counted when it is asked for.
#[derive(Debug)]
pub struct DecodedPosBlock {
    pub body_only: bool,
    pub all_single: bool,
    /// Positions store without cont bits (see `POS_TAG_*_CF_*`); reconstruction differs.
    pub cont_free: bool,
    pub doc_count: usize,
    /// A bit for each document with more than one place, and how many of them come before each half.
    several: [u64; 2],
    before: [u32; 2],
    /// Whether each of those has two. `more` is not set then.
    doubles: bool,
    /// How many places more than one the first of those have together: none, the first, the first two and so on.
    more: [u32; BLOCK_LEN + 1],
    pub total_positions: usize,
    pub stream_cursor: usize,
    pub block_end: usize,
    pub deltas: Vec<u32>,
    /// Tail framing once the full chunks are consumed: 0 = not read yet, 1 = varints,
    /// 2 = one true-length packed chunk, decoded in prefixes like the varints.
    tail_mode: u8,
    /// Packed-tail reader state: bit width, buffered bits, where the tail starts in
    /// `deltas`, and its exceptions (slot-relative) in the order they are met.
    tail_bits: u8,
    tail_acc: u64,
    tail_nbits: u32,
    tail_from: usize,
    tail_exc: Vec<(u8, u32)>,
    tail_exc_at: usize,
}

impl Default for DecodedPosBlock {
    fn default() -> Self {
        Self {
            body_only: true,
            all_single: false,
            cont_free: false,
            doc_count: 0,
            several: [0; 2],
            before: [0; 2],
            doubles: false,
            more: [0u32; BLOCK_LEN + 1],
            total_positions: 0,
            stream_cursor: 0,
            block_end: 0,
            deltas: Vec::new(),
            tail_mode: 0,
            tail_bits: 0,
            tail_acc: 0,
            tail_nbits: 0,
            tail_from: 0,
            tail_exc: Vec::new(),
            tail_exc_at: 0,
        }
    }
}

impl DecodedPosBlock {
    /// Which of the places in the block are those of a document.
    #[inline]
    pub(crate) fn places(&self, local_idx: usize) -> Range<usize> {
        if self.all_single {
            return local_idx..local_idx + 1;
        }
        let (half, at) = (local_idx / 64, local_idx % 64);
        let bits = self.several[half];
        let before = (self.before[half] + (bits & ((1 << at) - 1)).count_ones()) as usize;
        let with = before + (bits >> at & 1) as usize;
        let more = |count| if self.doubles { count } else { self.more[count] as usize };
        local_idx + more(before)..local_idx + 1 + more(with)
    }
}

/// `prepare_block_positions` for a file with checksums. After it, the file can be read without them up to
/// the end of the block.
pub(crate) fn prepare_checked_positions(
    positions: &Checked,
    pos_offset: u64,
    pos_byte_len: u32,
    doc_count: usize,
    cache: &mut DecodedPosBlock,
) {
    positions.slice(pos_offset as usize, (pos_byte_len & POS_LEN_MASK) as usize);
    prepare_block_positions(positions.raw(), pos_offset, pos_byte_len, doc_count, cache);
}

/// Parses Segment v2.3 position block metadata in O(1) for `all_single` blocks (or from adaptive
/// sparse/bitmap multiplicity otherwise), deferring PFOR chunk decoding until `extract_doc_positions`.
pub fn prepare_block_positions(
    positions_mmap: &[u8],
    pos_offset: u64,
    pos_byte_len: u32,
    doc_count: usize,
    cache: &mut DecodedPosBlock,
) {
    count_position_block();
    let tag = pos_byte_len & !POS_LEN_MASK;
    let blen = (pos_byte_len & POS_LEN_MASK) as usize;
    let start = pos_offset as usize;
    let end = start + blen;
    let slice = &positions_mmap[start..end];
    let tag3 = tag >> POS_TAG_SHIFT;
    cache.body_only = tag3 & 1 == 0;
    cache.all_single = tag3 & 2 != 0;
    cache.cont_free = tag3 & 4 != 0;
    cache.deltas.clear();
    // Only the mode resets here; the packed-tail reader state is set when a tail
    // is entered, so preparing a block that never reaches its tail stays free.
    cache.tail_mode = 0;
    cache.block_end = end;

    let n = doc_count.min(BLOCK_LEN);
    cache.doc_count = n;
    if slice.is_empty() || n == 0 {
        cache.total_positions = 0;
        cache.stream_cursor = end;
        return;
    }

    if cache.all_single {
        cache.total_positions = n;
        cache.stream_cursor = start;
        cache.deltas.reserve(n);
        return;
    }

    // How the documents with several places are given: as a list or as bits, and with two places each or a number.
    let mode = slice[0];
    assert!(mode <= 3, "a position block has an invalid mode");
    let mut c = 1usize;
    cache.doubles = mode == 0 || mode == 2;
    let mut several = 0u128;
    let mut count = 0usize;
    let max_positions = slice.len().saturating_mul(64);
    let mut sum = 0u64;
    if mode < 2 {
        assert!(c < slice.len(), "a position block is truncated");
        let listed = slice[c] as usize;
        assert!(listed <= BLOCK_LEN, "a position block lists too many documents");
        c += 1;
        for _ in 0..listed {
            assert!(c < slice.len(), "a position block is truncated");
            let slot = slice[c];
            assert!((slot as usize) < BLOCK_LEN, "a position block slot is out of range");
            several |= 1u128 << slot;
            c += 1;
            if mode == 1 {
                let extra = u64::from(read_varint(slice, &mut c)) + 1;
                sum = sum.checked_add(extra).expect("position block count overflow");
                assert!(sum as usize <= max_positions, "a position block is damaged");
                count += 1;
                cache.more[count] = sum as u32;
            }
        }
    } else {
        let mut bits = [0u8; BLOCK_LEN / 8];
        let given = n.div_ceil(8);
        assert!(c + given <= slice.len(), "a position block is truncated");
        bits[..given].copy_from_slice(&slice[c..c + given]);
        c += given;
        several = u128::from_le_bytes(bits);
        if mode == 3 {
            for more in &mut cache.more[1..=several.count_ones() as usize] {
                let extra = u64::from(read_varint(slice, &mut c)) + 1;
                sum = sum.checked_add(extra).expect("position block count overflow");
                assert!(sum as usize <= max_positions, "a position block is damaged");
                *more = sum as u32;
            }
        }
    }
    cache.several = [several as u64, (several >> 64) as u64];
    cache.before = [0, cache.several[0].count_ones()];
    let total_pos = (n as u64)
        .checked_add(if cache.doubles { u64::from(several.count_ones()) } else { sum })
        .expect("position block count overflow");

    // Two bytes hold at most 128 places. A damaged count must not reserve gigabytes for them.
    assert!(total_pos as usize <= max_positions, "a position block is damaged");
    cache.total_positions = total_pos as usize;
    cache.stream_cursor = start + c;
    cache.deltas.reserve(cache.total_positions);
}

/// Ensures `cache.deltas` is decoded through `needed_end`, decoding only needed chunks/varints.
#[expect(clippy::inline_always, reason = "with two callers it is a call in the hot one")]
#[inline(always)]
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
    let total = cache.total_positions;
    let target = needed_end.min(total);
    let mut c = cache.stream_cursor;
    let mut decoded = cache.deltas.len();
    while decoded < target && decoded + BLOCK_LEN <= total {
        let bits = slice[c];
        let n_exc = slice[c + 1] as usize;
        c += 2;
        cache.deltas.resize(decoded + BLOCK_LEN, 0);
        if bits != 0 || n_exc != 0 {
            let dst: &mut [u32; BLOCK_LEN] =
                (&mut cache.deltas[decoded..decoded + BLOCK_LEN]).try_into().unwrap();
            c += decode_pfor_chunk_into(bp, &slice[c..], bits, n_exc, dst);
        }
        decoded += BLOCK_LEN;
    }
    if decoded < target {
        if cache.tail_mode == 0 {
            cache.tail_mode = if slice[c] == 1 { 2 } else { 1 };
            c += 1;
            if cache.tail_mode == 2 {
                // Header, then lows; the patches sit after the lows, read now (at most 32)
                // so the lows can stream in prefixes without revisiting them.
                cache.tail_bits = slice[c];
                let n_exc = slice[c + 1] as usize;
                c += 2;
                cache.tail_from = decoded;
                cache.tail_acc = 0;
                cache.tail_nbits = 0;
                cache.tail_exc_at = 0;
                let mut e = c + ((total - decoded) * usize::from(cache.tail_bits)).div_ceil(8);
                cache.tail_exc.clear();
                for _ in 0..n_exc {
                    let idx = slice[e];
                    e += 1;
                    let hi = read_varint(slice, &mut e);
                    cache.tail_exc.push((idx, hi));
                }
            }
        }
        if cache.tail_mode == 2 {
            // Decode exactly the prefix this call needs, in one tight pass, then patch
            // the exceptions that fall inside it.
            let k = target - decoded;
            let from = cache.deltas.len();
            cache.deltas.resize(from + k, 0);
            unpack_bits_into(
                slice,
                cache.tail_bits,
                &mut cache.tail_acc,
                &mut cache.tail_nbits,
                &mut c,
                &mut cache.deltas[from..],
            );
            while cache.tail_exc_at < cache.tail_exc.len() {
                let (idx, hi) = cache.tail_exc[cache.tail_exc_at];
                let at = cache.tail_from + usize::from(idx);
                if at >= target {
                    break;
                }
                cache.deltas[at] |= hi << cache.tail_bits;
                cache.tail_exc_at += 1;
            }
        } else {
            while decoded < target {
                cache.deltas.push(read_varint(slice, &mut c));
                decoded += 1;
            }
        }
    }
    cache.stream_cursor = c;
}

/// `extract_doc_positions` for a block with a long document, whose places are read a part at a time.
#[cold]
#[inline(never)]
pub(crate) fn extract_long(
    bp: BitPacker4x,
    positions_mmap: &[u8],
    cache: &mut DecodedPosBlock,
    local_idx: usize,
    out: &mut Vec<u32>,
    ticks: &Ticks<'_>,
) {
    let end = cache.places(local_idx).end.min(cache.total_positions);
    while cache.deltas.len() < end {
        ticks.look();
        let part = end.min(cache.deltas.len() + LONG);
        ensure_deltas_decoded(bp, positions_mmap, cache, part);
    }
    extract_doc_positions(bp, positions_mmap, cache, local_idx, out);
    if out.len() > LONG {
        ticks.look();
    }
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
    let Range { start: s, end: e } = cache.places(local_idx);
    if s >= e {
        return;
    }
    ensure_deltas_decoded(bp, positions_mmap, cache, e);
    out.reserve(e - s);
    let mut prev = cache.deltas[s];
    if cache.body_only {
        if cache.cont_free {
            out.push((prev << 4) | 2);
            for &d in &cache.deltas[s + 1..e] {
                prev += d + 1;
                out.push((prev << 4) | 2);
            }
        } else {
            out.push((prev << 2) | 2);
            for &d in &cache.deltas[s + 1..e] {
                prev += d + 1;
                out.push((prev << 2) | 2);
            }
        }
    } else if cache.cont_free {
        out.push(((prev & !3) << 2) | (prev & 3));
        for &d in &cache.deltas[s + 1..e] {
            prev += d + 1;
            out.push(((prev & !3) << 2) | (prev & 3));
        }
    } else {
        out.push(prev);
        for &d in &cache.deltas[s + 1..e] {
            prev += d + 1;
            out.push(prev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_zstd::Packer;

    #[test]
    fn a_whole_score_is_the_score_times_two_to_the_100() {
        for power in 0..160u32 {
            for digits in [0, 1, 0x12_3456, 0x7F_FFFF] {
                let score = f32::from_bits(power << 23 | digits);
                let whole = (f64::from(score) * WHOLE_SCORE) as u128;
                assert_eq!(whole_score(score), whole, "{score}");
            }
        }
        for score in [f32::INFINITY, -1.0, f32::NAN] {
            assert_eq!(whole_score(score), (f64::from(score) * WHOLE_SCORE) as u128);
        }
    }

    #[test]
    fn a_word_in_every_doc_still_scores() {
        for n in [1, 1_000, 8_388_608, 10_000_000, u32::MAX] {
            assert!(idf(n, n) > 0.0, "{n}");
        }
    }

    #[test]
    fn segment_v2_roundtrip_body_and_mixed_pfor_blocks() {
        let bp = BitPacker4x::new();

        // Block 0 (128 docs): consecutive doc IDs, body-only (`has_non_body == false`), multi-pos + outliers
        // Block 1 (128 docs): gapped doc IDs, mixed title/code/body (`has_title == true`, `has_heading == false`)
        // Block 2 (128 docs): all-heading docs (`min_tf >= 256`, exercises 1-byte `min_tf` cap at 255)
        // Block 3 (19 docs): tail varint block with heading
        let total_docs = 3 * BLOCK_LEN + 19;
        let mut doc_ids = Vec::with_capacity(total_docs);
        let mut packed_tfs = Vec::with_capacity(total_docs);
        let mut pos_ranges = Vec::with_capacity(total_docs);
        let mut pos_arena = Vec::new();

        for i in 0..total_docs {
            let doc_id = if i < BLOCK_LEN { 100 + i as u32 } else { 500 + (i as u32) * 3 };
            doc_ids.push(doc_id);
            let is_blk1 = (BLOCK_LEN..2 * BLOCK_LEN).contains(&i);
            let is_blk2 = (2 * BLOCK_LEN..3 * BLOCK_LEN).contains(&i);
            let is_tail = i >= 3 * BLOCK_LEN;
            let q6 = ((i % 20) + 1) as u32;
            let tf = if is_blk1 && i % 7 == 0 {
                (q6 << 3) | 3
            } else if is_blk1 && i % 5 == 0 {
                (q6 << 3) | 1
            } else if is_blk2 || (is_tail && i % 3 == 0) {
                (q6 << 3) | 4
            } else {
                q6 << 3
            };
            packed_tfs.push(tf);

            let start = pos_arena.len() as u32;
            if is_blk1 && i % 7 == 0 {
                pos_arena.push(0); // title pos 0
                pos_arena.push((4 << 2) | 2); // body pos 4
            } else if is_blk1 && i % 5 == 0 {
                pos_arena.push((2 << 2) | 1); // code pos 2
            } else if is_blk2 || (is_tail && i % 3 == 0) {
                pos_arena.push(((i as u32 % 16) << 2) | 3); // heading pos
            } else if i % 9 == 0 {
                pos_arena.push(((i as u32) << 2) | 2);
                pos_arena.push(((i as u32 + 500) << 2) | 2); // outlier delta for PFOR exceptions
            } else {
                pos_arena.push(((i as u32 % 40) << 2) | 2);
            }
            pos_ranges.push((start, pos_arena.len() as u32 - start));
        }

        let mut lists = ListEncoder::default();
        for ((&doc, &tf), &(start, len)) in doc_ids.iter().zip(&packed_tfs).zip(&pos_ranges) {
            let of_doc = &pos_arena[start as usize..(start + len) as usize];
            lists.push(doc, tf, of_doc.iter().copied());
        }
        let meta = lists.finish().unwrap().unwrap();
        assert_eq!(meta.df as usize, doc_ids.len());
        let (postings, positions) = lists.take();
        let block_count = doc_ids.len().div_ceil(BLOCK_LEN) as u32;
        assert_eq!(block_count, 4);

        let mut off = 0usize;
        let mut pos_off = 0u64;
        let mut doc_idx = 0usize;
        let mut docs_buf = [0u32; BLOCK_LEN];
        let mut tfs_buf = [0u32; BLOCK_LEN];
        let mut pos_cache = DecodedPosBlock::default();
        let mut pos_out = Vec::new();

        let mut prev_last = 0u32;
        for b in 0..block_count {
            let hdr = BlockHeader::read_from(&postings[off..], prev_last, b == 0);
            prev_last = hdr.last_doc;
            let payload = &postings[off + hdr.header_bytes()..];
            if b == 0 {
                assert_eq!(hdr.doc_bits, 0, "consecutive doc IDs must pack to 0 bits");
                assert!(!hdr.has_title_code());
                assert!(!hdr.has_title());
                assert!(!hdr.has_heading());
            } else if b == 1 {
                assert!(hdr.has_title_code());
                assert!(hdr.has_title());
                assert!(!hdr.has_heading());
            } else if b == 2 {
                assert!(!hdr.has_title_code());
                assert!(hdr.has_heading());
            } else {
                assert!(hdr.has_heading());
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

    #[test]
    fn cont_free_and_cont_blocks_roundtrip_with_their_tags() {
        // Entries are the full form `(pos << 4) | cont | field`; body field is 2.
        let bp = BitPacker4x::new();
        let body = |pos: u32| (pos << 4) | 2;
        let mixed = |pos: u32, field: u32| (pos << 4) | field;
        let with_cont = |pos: u32, field: u32| (pos << 4) | 0b1100 | field;
        let cases: &[(bool, bool, u32, Vec<Vec<u32>>)] = &[
            // (has_title_code, any_cont, expected tag, per-doc entries)
            (false, false, POS_TAG_BODY_CF_PFOR, vec![vec![body(3), body(900)], vec![body(40)]]),
            (
                false,
                true,
                POS_TAG_BODY_PFOR,
                vec![vec![with_cont(3, 2), body(900)], vec![body(40)]],
            ),
            (
                true,
                false,
                POS_TAG_MIXED_CF_PFOR,
                vec![vec![mixed(3, 0), mixed(900, 2)], vec![mixed(40, 1)]],
            ),
            (
                true,
                true,
                POS_TAG_MIXED_PFOR,
                vec![vec![with_cont(3, 0), mixed(900, 2)], vec![mixed(40, 1)]],
            ),
            (false, false, POS_TAG_BODY_CF_SINGLE, vec![vec![body(3)], vec![body(40)]]),
            (true, false, POS_TAG_MIXED_CF_SINGLE, vec![vec![mixed(3, 0)], vec![mixed(40, 1)]]),
            (true, true, POS_TAG_MIXED_SINGLE, vec![vec![with_cont(3, 0)], vec![mixed(40, 1)]]),
        ];
        for (has_title_code, _any_cont, expected_tag, docs) in cases {
            let mut pos_ranges = Vec::new();
            let mut pos_arena = Vec::new();
            for entries in docs {
                let start = pos_arena.len() as u32;
                pos_arena.extend_from_slice(entries);
                pos_ranges.push((start, entries.len() as u32));
            }
            let mut deltas = Vec::new();
            let mut multi_lens = Vec::new();
            let mut out: Vec<u8> = Vec::new();
            let tagged = encode_pfor_pos_block(
                bp,
                *has_title_code,
                expected_tag & (4 << POS_TAG_SHIFT) == 0,
                &pos_ranges,
                &pos_arena,
                &mut deltas,
                &mut multi_lens,
                &mut out,
            );
            assert_eq!(tagged & !POS_LEN_MASK, *expected_tag);
            assert_eq!((tagged & POS_LEN_MASK) as usize, out.len());
            let mut cache = DecodedPosBlock::default();
            prepare_block_positions(&out, 0, tagged, docs.len(), &mut cache);
            assert_eq!(cache.cont_free, expected_tag & (4 << POS_TAG_SHIFT) != 0);
            let mut got = Vec::new();
            for (slot, expected) in docs.iter().enumerate() {
                extract_doc_positions(bp, &out, &mut cache, slot, &mut got);
                assert_eq!(got.as_slice(), expected.as_slice());
            }
        }
    }

    #[test]
    fn packed_and_varint_position_tails_roundtrip() {
        let bp = BitPacker4x::new();
        // (docs, positions per doc as body entries `(pos << 2) | 2`): the packed case has
        // 100 docs x 2 places = 200 deltas (one full chunk + a 72-value tail of small
        // deltas, packed); the varint case has 3 sparse places (varint tail wins).
        let packed_docs: Vec<Vec<u32>> = (0..100u32)
            .map(|i| vec![((i % 50) << 2) | 2, (((i % 50) + 1 + (i % 7)) << 2) | 2])
            .collect();
        let varint_docs: Vec<Vec<u32>> =
            vec![vec![(100_000 << 2) | 2], vec![(200_000 << 2) | 2, (900_000 << 2) | 2]];
        // Small firsts/gaps plus one outlier last gap: the tail packs as PFOR
        // with a single exception patch.
        let pfor_docs: Vec<Vec<u32>> = (0..100u32)
            .map(|i| {
                let first = i % 5;
                let second = if i == 99 { first + 100_000 } else { first + 1 + (i % 3) };
                vec![(first << 2) | 2, (second << 2) | 2]
            })
            .collect();
        for docs in [&packed_docs, &pfor_docs, &varint_docs] {
            let (mut ranges, mut arena) = (Vec::new(), Vec::new());
            for entries in docs {
                ranges.push((arena.len() as u32, entries.len() as u32));
                arena.extend(entries.iter().copied());
            }
            let (mut deltas_scratch, mut multi_lens, mut positions) =
                (Vec::new(), Vec::new(), Vec::new());
            let tagged = encode_pfor_pos_block(
                bp,
                false,
                true,
                &ranges,
                &arena,
                &mut deltas_scratch,
                &mut multi_lens,
                &mut positions,
            );
            let mut cache = DecodedPosBlock::default();
            prepare_block_positions(&positions, 0, tagged, docs.len(), &mut cache);
            let mut out = Vec::new();
            for (slot, entries) in docs.iter().enumerate() {
                extract_doc_positions(bp, &positions, &mut cache, slot, &mut out);
                assert_eq!(out.as_slice(), entries.as_slice(), "slot {slot}");
            }
        }
        // The same packed and PFOR-exception tails over cont-free blocks: the entries
        // in full form `(pos << 4) | 2` with no cont bit set, so the stored deltas are
        // the plain logical positions and the tag carries the cont-free bit.
        for docs in [&packed_docs, &pfor_docs] {
            let docs: Vec<Vec<u32>> = docs
                .iter()
                .map(|entries| entries.iter().map(|&ep| ((ep >> 2) << 4) | 2).collect())
                .collect();
            let (mut ranges, mut arena) = (Vec::new(), Vec::new());
            for entries in &docs {
                ranges.push((arena.len() as u32, entries.len() as u32));
                arena.extend(entries.iter().copied());
            }
            let (mut deltas_scratch, mut multi_lens, mut positions) =
                (Vec::new(), Vec::new(), Vec::new());
            let tagged = encode_pfor_pos_block(
                bp,
                false,
                false,
                &ranges,
                &arena,
                &mut deltas_scratch,
                &mut multi_lens,
                &mut positions,
            );
            assert_eq!(tagged & !POS_LEN_MASK, POS_TAG_BODY_CF_PFOR);
            let mut cache = DecodedPosBlock::default();
            prepare_block_positions(&positions, 0, tagged, docs.len(), &mut cache);
            assert!(cache.cont_free);
            let mut out = Vec::new();
            for (slot, entries) in docs.iter().enumerate() {
                extract_doc_positions(bp, &positions, &mut cache, slot, &mut out);
                assert_eq!(out.as_slice(), entries.as_slice(), "slot {slot}");
            }
        }
        // The packed case must actually take the packed tail (smaller than varints by
        // more than the margin): re-encode the packed deltas directly.
        let mut deltas: Vec<u32> = (0..128).map(|i| i % 5).collect();
        deltas.extend((0..72u32).map(|i| i % 4));
        let mut stream = Vec::new();
        encode_pfor_stream(bp, &deltas, &mut stream);
        let tail_start = stream.len() - (1 + 2 + (72usize * 2).div_ceil(8));
        assert_eq!(stream[tail_start], 1, "small-delta tail packs");
    }

    #[test]
    fn true_length_bit_packing_roundtrips_at_every_width() {
        let mut seed = 0x2545_F491u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for bits in 0..=32u8 {
            let mask = if bits == 32 { u32::MAX } else { (1u32 << bits) - 1 };
            let values: Vec<u32> = (0..37).map(|_| next() & mask).collect();
            let mut packed = Vec::new();
            pack_bits_len(&values, bits, &mut packed);
            let expect = (values.len() * usize::from(bits)).div_ceil(8);
            assert_eq!(packed.len(), expect, "bits {bits}");
            let mut out = [u32::MAX; 37];
            assert_eq!(unpack_bits_len(&packed, bits, &mut out), expect, "bits {bits}");
            assert_eq!(&out, values.as_slice(), "bits {bits}");
        }
    }

    #[test]
    fn runs_of_a_block_are_its_docs() {
        // Each block has more gaps than the one before, and the last ones too many for runs.
        let mut lists = ListEncoder::default();
        let mut doc = 7;
        for block in 0..40 {
            for place in 0..BLOCK_LEN {
                let every = if block > 35 { 2 } else { BLOCK_LEN.div_ceil(block + 1) };
                let gap = if place % every == 1 { 1 + block % 36 * 40 } else { 0 };
                doc += 1 + gap as u32;
                lists.push(doc, 8, [2].into_iter());
            }
        }
        lists.finish().unwrap().unwrap();
        let (postings, _) = lists.take();
        let (mut off, mut prev_last, mut blocks) = (0, 0, 0);
        for block in 0..40 {
            let hdr = BlockHeader::read_from(&postings[off..], prev_last, block == 0);
            let payload = &postings[off + hdr.header_bytes()..];
            let mut docs = [0u32; BLOCK_LEN];
            decode_block_docs(BitPacker4x::new(), &hdr, payload, &mut docs);
            let mut runs = Vec::new();
            if for_each_run(&hdr, payload, |first, len| runs.extend(first..first + len)) {
                assert_eq!(runs, docs);
                blocks += 1;
            }
            off += hdr.total_bytes(payload);
            prev_last = hdr.last_doc;
        }
        assert!((3..40).contains(&blocks), "{blocks}");
    }

    /// Blocks of any size come back, also those that an earlier version wrote. A block that is damaged, or
    /// records a size that it cannot have, does not.
    #[test]
    fn unpacks_large_blocks_and_refuses_a_size_that_a_block_cannot_have() {
        let mut out = Buffer::default();
        let mut packer = Packer::new(None);
        for (text, times) in [("a", 17 << 20), ("some words, ", 2 << 20), ("x", 1)] {
            let raw = text.repeat(times).into_bytes();
            let mut packed = Vec::with_capacity(zstd::zstd_safe::compress_bound(raw.len()));
            assert!(packer.pack(&raw, &mut packed));
            // The second records no size, as its packer is not told where the text ends.
            let mut unsized_packer = zstd::Encoder::new(Vec::new(), 3).unwrap();
            std::io::Write::write_all(&mut unsized_packer, &raw).unwrap();
            let packed = [packed, unsized_packer.finish().unwrap()];
            assert_eq!(zstd::zstd_safe::get_frame_content_size(&packed[1]).ok().flatten(), None);
            for packed in &packed {
                assert!(zstd_decompress_into(packed, None, &mut out), "{times}");
                assert!(out[..] == raw[..], "{times}");
                assert!(!zstd_decompress_into(&packed[..packed.len() - 1], None, &mut out));
            }
        }
        // Damaged at the start or later, a block is refused without room for what it could be.
        let whole = zstd::encode_all(&b"some words, ".repeat(1 << 20)[..], 3).unwrap();
        for damaged in [&vec![0xff; 64 << 10][..], &whole[..whole.len() / 2], &whole[4..], b""] {
            let mut out = Buffer::default();
            assert!(!zstd_decompress_into(damaged, None, &mut out));
            assert_eq!(out.capacity(), 0, "{} bytes", damaged.len());
        }
        let empty_packed = zstd::bulk::compress(b"", 1).unwrap();
        assert_eq!(unpack_part(&empty_packed).unwrap(), b"");
        // One packed byte, and a size of 1 GiB or of 2^60 in 8 bytes.
        for size in [1u64 << 30, 1 << 60] {
            let mut lie = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe0];
            lie.extend(size.to_le_bytes());
            lie.extend([0x0b, 0, 0, b'a']);
            assert_eq!(zstd::zstd_safe::get_frame_content_size(&lie).unwrap(), Some(size));
            let mut out = Buffer::default();
            assert!(!zstd_decompress_into(&lie, None, &mut out));
            assert_eq!(out.capacity(), 0);
            assert!(unpack_part(&lie).is_err());
        }
    }

    #[test]
    fn wrapping_position_block_counts_do_not_bypass_limit() {
        let mut block = vec![1u8, 2u8]; // mode=1, listed=2
        block.push(0); // slot 0
        write_varint(0x7FFF_FFFE, &mut block);
        block.push(1); // slot 1
        write_varint(0x8000_0000, &mut block);
        block.extend_from_slice(&[0u8, 0u8]);
        let res = std::panic::catch_unwind(|| {
            let mut cache = DecodedPosBlock::default();
            prepare_block_positions(&block, 0, block.len() as u32, 2, &mut cache);
        });
        assert!(res.is_err());
    }
}
