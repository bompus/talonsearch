use crate::analyzer::Analyzer;
use crate::codec::{
    bm25f_score_from_qtf, encode_posting_list_flat, encode_raw_pos_block, idf, pack_bm25f_tf,
    zstd_decompress_into, BlockHeader, PosBlockEncoder, BLOCK_LEN, COLD_ZSTD_LEVEL,
};
use crate::dict::{CompactDict, TermMeta};
use crate::doc::DocInput;
use crate::schema::IndexSchema;
use bitpacking::{BitPacker, BitPacker4x};
use memmap2::{Advice, Mmap};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::fmt;
use std::fs::{self, File};
use std::hash::{BuildHasher, Hash};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use zstd::dict::{DecoderDictionary, EncoderDictionary};

pub const DOC_STORE_BLOCK_SIZE: usize = 16;
const WAVE_TARGET_BYTES: usize = 256 * 1024 * 1024;
const DOCID_MAGIC: u32 = 0x544C_4449;
const DOCID_HDR_BYTES: usize = 20;
const DOCID_MODE_CONSECUTIVE: u8 = 0;
const DOCID_MODE_DELTA_BP128: u8 = 1;
const DOCID_MODE_RAW_U64: u8 = 2;

#[cfg(target_env = "gnu")]
#[expect(unsafe_code, reason = "glibc malloc_trim returns temporary build arenas to the OS")]
fn trim_allocator() {
    extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    unsafe {
        malloc_trim(0);
    }
}

#[cfg(not(target_env = "gnu"))]
fn trim_allocator() {}

struct DocBlockCache {
    seg_ptr: usize,
    block_idx: usize,
    raw: Vec<u8>,
}

thread_local! {
    static DOC_DECODE_CACHE: RefCell<DocBlockCache> = RefCell::new(DocBlockCache {
        seg_ptr: 0,
        block_idx: usize::MAX,
        raw: Vec::with_capacity(32 * 1024),
    });
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentMeta {
    pub doc_count: u32,
    pub avgdl_title: f32,
    pub avgdl_code: f32,
    pub avgdl_body: f32,
    pub unique_stems: u32,
    pub unique_surfaces: u32,
}

#[derive(Clone, Copy)]
struct ChunkPosting {
    local_doc: u32,
    tf_title: u16,
    tf_code: u16,
    tf_body: u16,
    pos_start: u32,
    pos_len: u16,
}

struct ChunkOutput {
    doc_ids: Vec<u64>,
    dl_title: Vec<u16>,
    dl_code: Vec<u16>,
    dl_body: Vec<u16>,
    stored_docs: Vec<DocInput>,
    term_to_local: FxHashMap<String, u32>,
    local_terms: Vec<String>,
    postings: Vec<Vec<ChunkPosting>>,
    pos_arena: Vec<u32>,
    surfaces: FxHashMap<String, (String, bool)>,
    tenants: FxHashMap<u32, Vec<u32>>,
    statuses: FxHashMap<String, Vec<u32>>,
    categories: FxHashMap<String, Vec<u32>>,
    years: FxHashMap<u32, Vec<u32>>,
}

type ShardResult = (Vec<(String, TermMeta)>, Vec<u8>, Vec<u8>);

struct WaveSpill {
    term_index: FxHashMap<String, (u64, u32)>,
    mmap: Mmap,
    path: std::path::PathBuf,
}

enum TermSource<'a> {
    Chunks { chunks: &'a [ChunkOutput], offsets: &'a [u32] },
    Spills { spills: &'a [WaveSpill], dl_t: &'a [u16], dl_c: &'a [u16], dl_b: &'a [u16] },
}

impl TermSource<'_> {
    fn collect_sharded_terms(&self, num_shards: usize) -> Vec<FxHashSet<String>> {
        let mut shards: Vec<FxHashSet<String>> =
            (0..num_shards).map(|_| FxHashSet::default()).collect();
        let mut insert = |term: &str| {
            let h = (FxBuildHasher.hash_one(term) as usize) % num_shards;
            if !shards[h].contains(term) {
                shards[h].insert(term.to_owned());
            }
        };
        match self {
            Self::Chunks { chunks, .. } => {
                for ch in *chunks {
                    for term in &ch.local_terms {
                        insert(term);
                    }
                }
            }
            Self::Spills { spills, .. } => {
                for sp in *spills {
                    for term in sp.term_index.keys() {
                        insert(term);
                    }
                }
            }
        }
        shards
    }

    #[expect(clippy::too_many_arguments, reason = "hot inner loop avoids struct packing")]
    fn load_term(
        &self,
        term: &str,
        schema: &IndexSchema,
        avgdl_t: f32,
        avgdl_c: f32,
        avgdl_b: f32,
        doc_ids_out: &mut Vec<u32>,
        packed_tfs_out: &mut Vec<u32>,
        pos_ranges_out: &mut Vec<(u32, u32)>,
        pos_flat_out: &mut Vec<u32>,
    ) {
        doc_ids_out.clear();
        packed_tfs_out.clear();
        pos_ranges_out.clear();
        pos_flat_out.clear();

        match self {
            Self::Chunks { chunks, offsets } => {
                for (ci, ch) in chunks.iter().enumerate() {
                    if let Some(&lid) = ch.term_to_local.get(term) {
                        let base = offsets[ci];
                        for p in &ch.postings[lid as usize] {
                            let li = p.local_doc as usize;
                            let qtf = pack_bm25f_tf(
                                schema,
                                u32::from(p.tf_title),
                                u32::from(p.tf_code),
                                u32::from(p.tf_body),
                                f32::from(ch.dl_title[li]),
                                f32::from(ch.dl_code[li]),
                                f32::from(ch.dl_body[li]),
                                avgdl_t,
                                avgdl_c,
                                avgdl_b,
                            );
                            doc_ids_out.push(base + p.local_doc);
                            packed_tfs_out.push(qtf);
                            let dst_start = pos_flat_out.len() as u32;
                            let plen = u32::from(p.pos_len);
                            pos_flat_out.extend_from_slice(
                                &ch.pos_arena[p.pos_start as usize..(p.pos_start + plen) as usize],
                            );
                            pos_ranges_out.push((dst_start, plen));
                        }
                    }
                }
            }
            Self::Spills { spills, dl_t, dl_c, dl_b } => {
                for sp in *spills {
                    if let Some(&(off, cnt)) = sp.term_index.get(term) {
                        let buf = &sp.mmap;
                        let mut c = off as usize;
                        for _ in 0..cnt {
                            let gdoc = u32::from_le_bytes(buf[c..c + 4].try_into().unwrap());
                            let tf_t = u16::from_le_bytes(buf[c + 4..c + 6].try_into().unwrap());
                            let tf_c = u16::from_le_bytes(buf[c + 6..c + 8].try_into().unwrap());
                            let tf_b = u16::from_le_bytes(buf[c + 8..c + 10].try_into().unwrap());
                            let plen = u16::from_le_bytes(buf[c + 10..c + 12].try_into().unwrap())
                                as usize;
                            c += 12;

                            let gi = gdoc as usize;
                            let qtf = pack_bm25f_tf(
                                schema,
                                u32::from(tf_t),
                                u32::from(tf_c),
                                u32::from(tf_b),
                                f32::from(dl_t[gi]),
                                f32::from(dl_c[gi]),
                                f32::from(dl_b[gi]),
                                avgdl_t,
                                avgdl_c,
                                avgdl_b,
                            );
                            doc_ids_out.push(gdoc);
                            packed_tfs_out.push(qtf);
                            let dst_start = pos_flat_out.len() as u32;
                            for _ in 0..plen {
                                pos_flat_out
                                    .push(u32::from_le_bytes(buf[c..c + 4].try_into().unwrap()));
                                c += 4;
                            }
                            pos_ranges_out.push((dst_start, plen as u32));
                        }
                    }
                }
            }
        }
    }

    fn train_pos_dict(&self) -> Vec<u8> {
        let mut samples: Vec<Vec<u8>> = Vec::with_capacity(400);
        let mut pos_ranges: Vec<(u32, u32)> = Vec::with_capacity(BLOCK_LEN);
        let mut pos_flat: Vec<u32> = Vec::with_capacity(1024);
        let mut raw = Vec::with_capacity(1024);

        match self {
            Self::Chunks { chunks, .. } => {
                'outer: for ch in *chunks {
                    for plist in &ch.postings {
                        if plist.len() < 32 {
                            continue;
                        }
                        pos_ranges.clear();
                        for p in plist.iter().take(BLOCK_LEN) {
                            pos_ranges.push((p.pos_start, u32::from(p.pos_len)));
                        }
                        encode_raw_pos_block(&pos_ranges, &ch.pos_arena, &mut raw);
                        if raw.len() >= 48 {
                            samples.push(raw.clone());
                            if samples.len() >= 400 {
                                break 'outer;
                            }
                        }
                    }
                }
            }
            Self::Spills { spills, .. } => {
                if let Some(sp) = spills.first() {
                    for &(off, cnt) in sp.term_index.values() {
                        if cnt < 32 {
                            continue;
                        }
                        let buf = &sp.mmap;
                        let mut c = off as usize;
                        pos_ranges.clear();
                        pos_flat.clear();
                        for _ in 0..(cnt as usize).min(BLOCK_LEN) {
                            let plen = u16::from_le_bytes(buf[c + 10..c + 12].try_into().unwrap())
                                as usize;
                            c += 12;
                            let dst = pos_flat.len() as u32;
                            for _ in 0..plen {
                                pos_flat
                                    .push(u32::from_le_bytes(buf[c..c + 4].try_into().unwrap()));
                                c += 4;
                            }
                            pos_ranges.push((dst, plen as u32));
                        }
                        encode_raw_pos_block(&pos_ranges, &pos_flat, &mut raw);
                        if raw.len() >= 48 {
                            samples.push(raw.clone());
                            if samples.len() >= 400 {
                                break;
                            }
                        }
                    }
                }
            }
        }
        if samples.len() < 16 {
            return Vec::new();
        }
        zstd::dict::from_samples(&samples, 32 * 1024).unwrap_or_default()
    }
}

struct DocIdBlockWriter {
    doc_count: u32,
    headers: Vec<[u8; DOCID_HDR_BYTES]>,
    payload: Vec<u8>,
    tail: Vec<u64>,
    bp: BitPacker4x,
}

impl DocIdBlockWriter {
    fn new() -> Self {
        Self {
            doc_count: 0,
            headers: Vec::with_capacity(2048),
            payload: Vec::new(),
            tail: Vec::with_capacity(BLOCK_LEN),
            bp: BitPacker4x::new(),
        }
    }

    fn push_slice(&mut self, ids: &[u64]) {
        for &id in ids {
            self.tail.push(id);
            self.doc_count += 1;
            if self.tail.len() == BLOCK_LEN {
                self.flush_block();
            }
        }
    }

    fn flush_block(&mut self) {
        if self.tail.is_empty() {
            return;
        }
        let cnt = self.tail.len();
        let first_id = self.tail[0];
        let payload_off = self.payload.len() as u64;

        let mut is_consecutive = true;
        let mut is_mono_u32 = cnt == BLOCK_LEN;
        for i in 1..cnt {
            if self.tail[i] != first_id.wrapping_add(i as u64) {
                is_consecutive = false;
            }
            if is_mono_u32
                && (self.tail[i] < self.tail[i - 1]
                    || self.tail[i] - first_id > u64::from(u32::MAX))
            {
                is_mono_u32 = false;
            }
        }

        let (mode, bits) = if is_consecutive {
            (DOCID_MODE_CONSECUTIVE, 0u8)
        } else if is_mono_u32 {
            let mut rel = [0u32; BLOCK_LEN];
            for i in 0..BLOCK_LEN {
                rel[i] = (self.tail[i] - first_id) as u32;
            }
            let b = self.bp.num_bits_sorted(0, &rel);
            let mut cbuf = [0u8; 4 * BLOCK_LEN];
            let written = self.bp.compress_sorted(0, &rel, &mut cbuf, b);
            self.payload.extend_from_slice(&cbuf[..written]);
            (DOCID_MODE_DELTA_BP128, b)
        } else {
            for &id in &self.tail {
                self.payload.extend_from_slice(&id.to_le_bytes());
            }
            (DOCID_MODE_RAW_U64, 0u8)
        };

        let mut hdr = [0u8; DOCID_HDR_BYTES];
        hdr[0..8].copy_from_slice(&first_id.to_le_bytes());
        hdr[8..16].copy_from_slice(&payload_off.to_le_bytes());
        hdr[16] = mode;
        hdr[17] = bits;
        hdr[18] = cnt as u8;
        hdr[19] = 0;
        self.headers.push(hdr);
        self.tail.clear();
    }

    fn write_to_file(mut self, path: &Path) -> io::Result<()> {
        self.flush_block();
        let mut w = BufWriter::with_capacity(256 * 1024, File::create(path)?);
        w.write_all(&DOCID_MAGIC.to_le_bytes())?;
        w.write_all(&self.doc_count.to_le_bytes())?;
        w.write_all(&(self.headers.len() as u32).to_le_bytes())?;
        for h in &self.headers {
            w.write_all(h)?;
        }
        w.write_all(&self.payload)?;
        w.flush()
    }
}

fn new_docstore_cctx() -> zstd::zstd_safe::CCtx<'static> {
    let mut cctx = zstd::zstd_safe::CCtx::create();
    let _ = cctx.set_parameter(zstd::zstd_safe::CParameter::CompressionLevel(COLD_ZSTD_LEVEL));
    // Cap window/hash/chain tables for 6 KiB blocks (~100x less per-thread arena RAM vs default 22)
    let _ = cctx.set_parameter(zstd::zstd_safe::CParameter::WindowLog(14));
    let _ = cctx.set_parameter(zstd::zstd_safe::CParameter::HashLog(14));
    let _ = cctx.set_parameter(zstd::zstd_safe::CParameter::ChainLog(14));
    cctx
}

/// Build an empty immutable segment (0 documents) so an index can start empty and accept live writes / CDC.
pub fn build_empty_segment(index_dir: &Path, schema: &IndexSchema) -> io::Result<SegmentMeta> {
    fs::create_dir_all(index_dir)?;
    File::create(index_dir.join("postings.bin"))?;
    File::create(index_dir.join("positions.bin"))?;
    File::create(index_dir.join("docstore.bin"))?;
    DocIdBlockWriter::new().write_to_file(&index_dir.join("docids.bin"))?;
    write_docstore_index(&index_dir.join("docstore.idx"), &[])?;
    write_roaring_binary(
        &index_dir.join("roaring.bin"),
        &mut FxHashMap::default(),
        &mut FxHashMap::default(),
        &mut FxHashMap::default(),
        &mut FxHashMap::default(),
    )?;
    let dict = CompactDict::build(&[], &[], schema.min_infix_len);
    fs::write(index_dir.join("dict.zst"), dict.serialize_zstd()?)?;
    let meta = SegmentMeta {
        doc_count: 0,
        avgdl_title: 6.0,
        avgdl_code: 3.0,
        avgdl_body: 40.0,
        unique_stems: 0,
        unique_surfaces: 0,
    };
    fs::write(
        index_dir.join("meta.json"),
        serde_json::to_vec_pretty(&meta).map_err(io::Error::other)?,
    )?;
    Ok(meta)
}

/// Streaming bounded-RAM parallel builder from JSONL into a compacted `MmapSegment`.
pub fn build_segment_from_jsonl(
    jsonl_path: &Path,
    index_dir: &Path,
    schema: &IndexSchema,
    num_threads: usize,
) -> io::Result<SegmentMeta> {
    fs::create_dir_all(index_dir)?;
    let file = File::open(jsonl_path)?;
    if file.metadata()?.len() == 0 {
        return build_empty_segment(index_dir, schema);
    }
    #[expect(unsafe_code, reason = "read-only mmap of immutable input JSONL file during build")]
    let mmap = unsafe { Mmap::map(&file)? };
    let data: &[u8] = &mmap;
    let threads = num_threads.max(1);

    let zstd_dict = train_docstore_dict_from_jsonl(data);
    fs::write(index_dir.join("docstore.dict"), &zstd_dict)?;
    let docstore_cdict =
        (!zstd_dict.is_empty()).then(|| EncoderDictionary::copy(&zstd_dict, COLD_ZSTD_LEVEL));

    let wave_ranges = split_byte_ranges_by_target(data, WAVE_TARGET_BYTES);
    let use_waves = wave_ranges.len() > 1;

    let pool =
        rayon::ThreadPoolBuilder::new().num_threads(threads).build().map_err(io::Error::other)?;

    let mut docids_builder = DocIdBlockWriter::new();
    let mut docstore_writer =
        BufWriter::with_capacity(512 * 1024, File::create(index_dir.join("docstore.bin"))?);
    let mut docstore_offset = 0u64;
    let mut docstore_blocks: Vec<(u64, u32)> = Vec::new();
    let mut docstore_tail: Vec<DocInput> = Vec::with_capacity(DOC_STORE_BLOCK_SIZE);

    let mut global_docs = 0u32;
    let mut sum_t = 0u64;
    let mut sum_c = 0u64;
    let mut sum_b = 0u64;

    let mut tenants_bm: FxHashMap<u32, RoaringBitmap> = FxHashMap::default();
    let mut statuses_bm: FxHashMap<String, RoaringBitmap> = FxHashMap::default();
    let mut categories_bm: FxHashMap<String, RoaringBitmap> = FxHashMap::default();
    let mut years_bm: FxHashMap<u32, RoaringBitmap> = FxHashMap::default();
    let mut all_surfaces: FxHashMap<String, (String, bool)> =
        FxHashMap::with_capacity_and_hasher(16_384, FxBuildHasher);

    let mut dl_title_all: Vec<u16> = Vec::new();
    let mut dl_code_all: Vec<u16> = Vec::new();
    let mut dl_body_all: Vec<u16> = Vec::new();
    let mut wave_spills: Vec<WaveSpill> = Vec::new();
    let mut single_wave_chunks: Option<(Vec<ChunkOutput>, Vec<u32>)> = None;

    for (wi, &(ws, we)) in wave_ranges.iter().enumerate() {
        let wave_slice = &data[ws..we];
        let sub_ranges = split_byte_ranges_count(wave_slice, threads);

        let mut chunks: Vec<ChunkOutput> = pool.install(|| {
            sub_ranges
                .par_iter()
                .map(|&(s, e)| process_chunk_jsonl(&wave_slice[s..e], schema))
                .collect()
        });

        let mut chunk_offsets = Vec::with_capacity(chunks.len());
        for ch in &chunks {
            chunk_offsets.push(global_docs);
            global_docs += ch.doc_ids.len() as u32;
            sum_t += ch.dl_title.iter().map(|&v| u64::from(v)).sum::<u64>();
            sum_c += ch.dl_code.iter().map(|&v| u64::from(v)).sum::<u64>();
            sum_b += ch.dl_body.iter().map(|&v| u64::from(v)).sum::<u64>();
            if use_waves {
                dl_title_all.extend_from_slice(&ch.dl_title);
                dl_code_all.extend_from_slice(&ch.dl_code);
                dl_body_all.extend_from_slice(&ch.dl_body);
            }
            docids_builder.push_slice(&ch.doc_ids);
        }

        for (ci, ch) in chunks.iter().enumerate() {
            let base = chunk_offsets[ci];
            for (&k, docs) in &ch.tenants {
                tenants_bm.entry(k).or_default().extend(docs.iter().map(|&d| base + d));
            }
            for (k, docs) in &ch.statuses {
                statuses_bm.entry(k.clone()).or_default().extend(docs.iter().map(|&d| base + d));
            }
            for (k, docs) in &ch.categories {
                categories_bm.entry(k.clone()).or_default().extend(docs.iter().map(|&d| base + d));
            }
            for (&k, docs) in &ch.years {
                years_bm.entry(k).or_default().extend(docs.iter().map(|&d| base + d));
            }
            for (surf, (stem, in_tc)) in &ch.surfaces {
                all_surfaces
                    .entry(surf.clone())
                    .and_modify(|e| e.1 |= *in_tc)
                    .or_insert_with(|| (stem.clone(), *in_tc));
            }
        }

        let mut wave_docs: Vec<DocInput> = Vec::new();
        wave_docs.append(&mut docstore_tail);
        for ch in &mut chunks {
            wave_docs.append(&mut ch.stored_docs);
            ch.tenants = FxHashMap::default();
            ch.statuses = FxHashMap::default();
            ch.categories = FxHashMap::default();
            ch.years = FxHashMap::default();
            ch.surfaces = FxHashMap::default();
        }
        let full_blocks_docs = (wave_docs.len() / DOC_STORE_BLOCK_SIZE) * DOC_STORE_BLOCK_SIZE;
        if full_blocks_docs < wave_docs.len() {
            docstore_tail = wave_docs.split_off(full_blocks_docs);
        }
        let compressed_blocks: Vec<Vec<u8>> = pool.install(|| {
            wave_docs
                .par_chunks(DOC_STORE_BLOCK_SIZE)
                .map_init(new_docstore_cctx, |cctx, slice| {
                    encode_doc_block_reused(cctx, docstore_cdict.as_ref(), slice)
                })
                .collect()
        });
        drop(wave_docs);
        for cb in compressed_blocks {
            docstore_blocks.push((docstore_offset, cb.len() as u32));
            docstore_writer.write_all(&cb)?;
            docstore_offset += cb.len() as u64;
        }

        if use_waves {
            let spill_path = index_dir.join(format!(".wave_{wi}.spill"));
            wave_spills.push(spill_wave_chunks(&chunks, &chunk_offsets, &spill_path)?);
            drop(chunks);
            trim_allocator();
        } else {
            single_wave_chunks = Some((chunks, chunk_offsets));
        }
    }

    if !docstore_tail.is_empty() {
        let mut cctx = new_docstore_cctx();
        let cb = encode_doc_block_reused(&mut cctx, docstore_cdict.as_ref(), &docstore_tail);
        docstore_blocks.push((docstore_offset, cb.len() as u32));
        docstore_writer.write_all(&cb)?;
        docstore_tail.clear();
    }
    docids_builder.write_to_file(&index_dir.join("docids.bin"))?;
    docstore_writer.flush()?;
    drop(docstore_cdict);
    write_docstore_index(&index_dir.join("docstore.idx"), &docstore_blocks)?;
    write_roaring_binary(
        &index_dir.join("roaring.bin"),
        &mut tenants_bm,
        &mut statuses_bm,
        &mut categories_bm,
        &mut years_bm,
    )?;

    let avgdl_title = (sum_t as f32) / (global_docs.max(1) as f32);
    let avgdl_code = (sum_c as f32) / (global_docs.max(1) as f32);
    let avgdl_body = (sum_b as f32) / (global_docs.max(1) as f32);

    let all_terms = if let Some((chunks, chunk_offsets)) = single_wave_chunks {
        let source = TermSource::Chunks { chunks: &chunks, offsets: &chunk_offsets };
        encode_final_sharded(
            &pool,
            threads,
            &source,
            schema,
            global_docs,
            avgdl_title,
            avgdl_code,
            avgdl_body,
            index_dir,
        )?
    } else {
        let source = TermSource::Spills {
            spills: &wave_spills,
            dl_t: &dl_title_all,
            dl_c: &dl_code_all,
            dl_b: &dl_body_all,
        };
        let res = encode_final_sharded(
            &pool,
            threads,
            &source,
            schema,
            global_docs,
            avgdl_title,
            avgdl_code,
            avgdl_body,
            index_dir,
        )?;
        for sp in wave_spills {
            let p = sp.path.clone();
            drop(sp);
            let _ = fs::remove_file(p);
        }
        res
    };

    drop(dl_title_all);
    drop(dl_code_all);
    drop(dl_body_all);

    let mut sorted_surfaces: Vec<(String, String, bool)> =
        all_surfaces.into_iter().map(|(surf, (stem, in_tc))| (surf, stem, in_tc)).collect();
    sorted_surfaces.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let compact_dict = CompactDict::build(&all_terms, &sorted_surfaces, schema.min_infix_len);
    fs::write(index_dir.join("dict.zst"), compact_dict.serialize_zstd()?)?;

    let meta = SegmentMeta {
        doc_count: global_docs,
        avgdl_title,
        avgdl_code,
        avgdl_body,
        unique_stems: compact_dict.num_terms() as u32,
        unique_surfaces: compact_dict.surface_meta.len() as u32,
    };
    fs::write(
        index_dir.join("meta.json"),
        serde_json::to_vec_pretty(&meta).map_err(io::Error::other)?,
    )?;

    drop(compact_dict);
    drop(pool);
    drop(mmap);
    trim_allocator();

    Ok(meta)
}

fn build_segment_from_doc_iter(
    docs: impl Iterator<Item = DocInput>,
    index_dir: &Path,
    schema: &IndexSchema,
    num_threads: usize,
) -> io::Result<SegmentMeta> {
    fs::create_dir_all(index_dir)?;
    let tmp_jsonl = index_dir.join(".build_stream.jsonl");
    let mut written = 0usize;
    {
        let mut w = BufWriter::with_capacity(512 * 1024, File::create(&tmp_jsonl)?);
        for d in docs {
            serde_json::to_writer(&mut w, &d).map_err(io::Error::other)?;
            w.write_all(b"\n")?;
            written += 1;
        }
        w.flush()?;
    }
    let meta = if written == 0 {
        build_empty_segment(index_dir, schema)?
    } else {
        build_segment_from_jsonl(&tmp_jsonl, index_dir, schema, num_threads)?
    };
    let _ = fs::remove_file(&tmp_jsonl);
    Ok(meta)
}

pub fn build_segment_from_docs(
    docs: &[DocInput],
    index_dir: &Path,
    schema: &IndexSchema,
    num_threads: usize,
) -> io::Result<SegmentMeta> {
    build_segment_from_doc_iter(docs.iter().cloned(), index_dir, schema, num_threads)
}

pub fn compact_segments_and_l0(
    segments: &[std::sync::Arc<MmapSegment>],
    l0_docs: &[DocInput],
    tombstones: &RoaringBitmap,
    out_dir: &Path,
    schema: &IndexSchema,
    num_threads: usize,
) -> io::Result<SegmentMeta> {
    let seg_iter = segments.iter().flat_map(|seg| {
        (0..seg.docstore_blocks.len())
            .filter_map(|blk_idx| seg.decode_stored_block(blk_idx))
            .flatten()
            .filter(|d| {
                tombstones.is_empty()
                    || !u32::try_from(d.id).is_ok_and(|id32| tombstones.contains(id32))
            })
    });
    build_segment_from_doc_iter(
        seg_iter.chain(l0_docs.iter().cloned()),
        out_dir,
        schema,
        num_threads,
    )
}

fn spill_wave_chunks(
    chunks: &[ChunkOutput],
    chunk_offsets: &[u32],
    spill_path: &Path,
) -> io::Result<WaveSpill> {
    let mut wave_terms: FxHashMap<&str, Vec<(usize, u32)>> =
        FxHashMap::with_capacity_and_hasher(32_768, FxBuildHasher);
    for (ci, ch) in chunks.iter().enumerate() {
        for (lid, t) in ch.local_terms.iter().enumerate() {
            wave_terms.entry(t.as_str()).or_default().push((ci, lid as u32));
        }
    }

    let mut writer = BufWriter::with_capacity(512 * 1024, File::create(spill_path)?);
    let mut offset = 0u64;
    let mut term_index: FxHashMap<String, (u64, u32)> =
        FxHashMap::with_capacity_and_hasher(wave_terms.len(), FxBuildHasher);

    for (term, locs) in wave_terms {
        let start_off = offset;
        let mut total_cnt = 0u32;
        for (ci, lid) in locs {
            let ch = &chunks[ci];
            let base = chunk_offsets[ci];
            let plist = &ch.postings[lid as usize];
            total_cnt += plist.len() as u32;
            for p in plist {
                let gdoc = base + p.local_doc;
                writer.write_all(&gdoc.to_le_bytes())?;
                writer.write_all(&p.tf_title.to_le_bytes())?;
                writer.write_all(&p.tf_code.to_le_bytes())?;
                writer.write_all(&p.tf_body.to_le_bytes())?;
                writer.write_all(&p.pos_len.to_le_bytes())?;
                let pos_slice = &ch.pos_arena
                    [p.pos_start as usize..(p.pos_start + u32::from(p.pos_len)) as usize];
                for &ep in pos_slice {
                    writer.write_all(&ep.to_le_bytes())?;
                }
                offset += 12 + u64::from(p.pos_len) * 4;
            }
        }
        term_index.insert(term.to_owned(), (start_off, total_cnt));
    }
    writer.flush()?;
    #[expect(unsafe_code, reason = "read-only mmap of temporary wave spill file")]
    let mmap = unsafe { Mmap::map(&File::open(spill_path)?)? };
    Ok(WaveSpill { term_index, mmap, path: spill_path.to_path_buf() })
}

#[expect(clippy::too_many_arguments, reason = "unified sharded encoder pipeline")]
fn encode_final_sharded(
    pool: &rayon::ThreadPool,
    threads: usize,
    source: &TermSource<'_>,
    schema: &IndexSchema,
    total_docs: u32,
    avgdl_title: f32,
    avgdl_code: f32,
    avgdl_body: f32,
    index_dir: &Path,
) -> io::Result<Vec<(String, TermMeta)>> {
    let pos_dict = source.train_pos_dict();
    if !pos_dict.is_empty() {
        fs::write(index_dir.join("positions.dict"), &pos_dict)?;
    }
    let pos_cdict = (!pos_dict.is_empty()).then(|| EncoderDictionary::copy(&pos_dict, 3));

    let num_shards = threads.max(1);
    let shard_terms = source.collect_sharded_terms(num_shards);

    let shard_results: Vec<ShardResult> = pool.install(|| {
        shard_terms
            .into_par_iter()
            .map(|terms_set| {
                let mut sorted_terms: Vec<String> = terms_set.into_iter().collect();
                sorted_terms.sort_unstable();

                let mut local_metas = Vec::with_capacity(sorted_terms.len());
                let mut local_postings = Vec::with_capacity(1 << 18);
                let mut local_positions = Vec::with_capacity(1 << 18);
                let mut pos_encoder = PosBlockEncoder::new(pos_cdict.as_ref());

                let mut doc_ids_buf = Vec::with_capacity(2048);
                let mut packed_tfs_buf = Vec::with_capacity(2048);
                let mut pos_ranges_buf: Vec<(u32, u32)> = Vec::with_capacity(2048);
                let mut pos_flat_buf: Vec<u32> = Vec::with_capacity(8192);

                for term in sorted_terms {
                    source.load_term(
                        &term,
                        schema,
                        avgdl_title,
                        avgdl_code,
                        avgdl_body,
                        &mut doc_ids_buf,
                        &mut packed_tfs_buf,
                        &mut pos_ranges_buf,
                        &mut pos_flat_buf,
                    );

                    let df = doc_ids_buf.len() as u32;
                    let term_idf = idf(total_docs, df);
                    if df == 1 && pos_ranges_buf[0].1 == 1 {
                        let d = doc_ids_buf[0];
                        let qtf = packed_tfs_buf[0];
                        let pos0 = pos_flat_buf[pos_ranges_buf[0].0 as usize];
                        let sc = bm25f_score_from_qtf(term_idf, qtf);
                        local_metas.push((term, TermMeta::new_pulsed(d, qtf, pos0, sc)));
                        continue;
                    }

                    let p_off = local_postings.len() as u64;
                    let (block_count, max_score) = encode_posting_list_flat(
                        term_idf,
                        &doc_ids_buf,
                        &packed_tfs_buf,
                        &pos_ranges_buf,
                        &pos_flat_buf,
                        &mut local_postings,
                        &mut local_positions,
                        0,
                        &mut pos_encoder,
                    );
                    let p_len = (local_postings.len() as u64 - p_off) as u32;
                    local_metas.push((
                        term,
                        TermMeta {
                            df,
                            postings_offset: p_off,
                            postings_len: p_len,
                            block_count,
                            max_score,
                        },
                    ));
                }
                (local_metas, local_postings, local_positions)
            })
            .collect()
    });

    stream_shards_to_disk(shard_results, index_dir)
}

fn stream_shards_to_disk(
    shard_results: Vec<ShardResult>,
    index_dir: &Path,
) -> io::Result<Vec<(String, TermMeta)>> {
    let mut postings_writer =
        BufWriter::with_capacity(256 * 1024, File::create(index_dir.join("postings.bin"))?);
    let mut positions_writer =
        BufWriter::with_capacity(256 * 1024, File::create(index_dir.join("positions.bin"))?);
    let mut p_base = 0u64;
    let mut pos_base = 0u64;
    let mut all_terms: Vec<(String, TermMeta)> = Vec::new();

    for (metas, mut p_bytes, pos_bytes) in shard_results {
        if pos_base > 0 {
            for (_, meta) in &metas {
                if meta.is_pulsed() {
                    continue;
                }
                let mut c = meta.postings_offset as usize;
                for _ in 0..meta.block_count {
                    c += BlockHeader::patch_pos_offset(&mut p_bytes, c, pos_base);
                }
            }
        }

        for (term, mut meta) in metas {
            if !meta.is_pulsed() {
                meta.postings_offset += p_base;
            }
            all_terms.push((term, meta));
        }
        postings_writer.write_all(&p_bytes)?;
        positions_writer.write_all(&pos_bytes)?;
        p_base += p_bytes.len() as u64;
        pos_base += pos_bytes.len() as u64;
    }
    postings_writer.flush()?;
    positions_writer.flush()?;
    all_terms.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(all_terms)
}

fn split_byte_ranges_by_target(data: &[u8], target_bytes: usize) -> Vec<(usize, usize)> {
    let total = data.len();
    if total == 0 {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut start = 0usize;
    while start < total {
        let mut end = (start + target_bytes).min(total);
        while end < total && data[end] != b'\n' {
            end += 1;
        }
        if end < total {
            end += 1;
        }
        ranges.push((start, end));
        start = end;
    }
    ranges
}

fn split_byte_ranges_count(data: &[u8], count: usize) -> Vec<(usize, usize)> {
    let total = data.len();
    if total == 0 {
        return Vec::new();
    }
    let n = count.max(1);
    let chunk = (total / n).max(1);
    let mut ranges = Vec::with_capacity(n);
    let mut start = 0usize;
    for t in 0..n {
        if start >= total {
            break;
        }
        let end = if t + 1 == n {
            total
        } else {
            let mut pos = (start + chunk).min(total);
            while pos < total && data[pos] != b'\n' {
                pos += 1;
            }
            if pos < total {
                pos + 1
            } else {
                total
            }
        };
        if end > start {
            ranges.push((start, end));
        }
        start = end;
    }
    ranges
}

fn process_chunk_jsonl(bytes: &[u8], schema: &IndexSchema) -> ChunkOutput {
    let analyzer = Analyzer::new(schema.stemmer);
    let est_docs = (bytes.len() / 420).max(64);
    let mut doc_ids = Vec::with_capacity(est_docs);
    let mut dl_title = Vec::with_capacity(est_docs);
    let mut dl_code = Vec::with_capacity(est_docs);
    let mut dl_body = Vec::with_capacity(est_docs);
    let mut stored_docs = Vec::with_capacity(est_docs);

    let mut term_to_local: FxHashMap<String, u32> =
        FxHashMap::with_capacity_and_hasher(4096, FxBuildHasher);
    let mut local_terms: Vec<String> = Vec::with_capacity(4096);
    let mut postings: Vec<Vec<ChunkPosting>> = Vec::with_capacity(4096);
    let mut pos_arena: Vec<u32> = Vec::with_capacity(est_docs * 48);

    // Surface -> (local_term_id, in_title_code): eliminates ~99.5% of Snowball calls during build!
    let mut surface_cache: FxHashMap<String, (u32, bool)> =
        FxHashMap::with_capacity_and_hasher(4096, FxBuildHasher);

    let mut tenants: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let mut statuses: FxHashMap<String, Vec<u32>> = FxHashMap::default();
    let mut categories: FxHashMap<String, Vec<u32>> = FxHashMap::default();
    let mut years: FxHashMap<u32, Vec<u32>> = FxHashMap::default();

    let mut doc_term_entries: Vec<(u32, u32)> = Vec::with_capacity(128);

    let mut pos = 0usize;
    let len = bytes.len();
    while pos < len {
        let mut end = pos;
        while end < len && bytes[end] != b'\n' {
            end += 1;
        }
        let line = &bytes[pos..end];
        pos = if end < len { end + 1 } else { len };
        if line.is_empty() {
            continue;
        }
        let Ok(doc) = serde_json::from_slice::<DocInput>(line) else {
            continue;
        };

        let local_doc = doc_ids.len() as u32;
        doc_ids.push(doc.id);
        tenants.entry(doc.tenant_id).or_default().push(local_doc);
        if let Some(v) = statuses.get_mut(&doc.status) {
            v.push(local_doc);
        } else {
            statuses.insert(doc.status.clone(), vec![local_doc]);
        }
        if !doc.category.is_empty() {
            if let Some(v) = categories.get_mut(&doc.category) {
                v.push(local_doc);
            } else {
                categories.insert(doc.category.clone(), vec![local_doc]);
            }
        }
        years.entry(doc.year).or_default().push(local_doc);

        doc_term_entries.clear();
        let mut field_lens = [0u16; 3];

        for (field_idx, (text, in_tc)) in
            [(&doc.title, true), (&doc.code, true), (&doc.body, false)].into_iter().enumerate()
        {
            Analyzer::tokenize_raw_lower(text, |surf, p| {
                field_lens[field_idx] = field_lens[field_idx].saturating_add(1);
                let tid = if let Some(entry) = surface_cache.get_mut(surf) {
                    if in_tc {
                        entry.1 = true;
                    }
                    entry.0
                } else {
                    let tid = analyzer.with_stem_lower(surf, |stem| {
                        if let Some(&id) = term_to_local.get(stem) {
                            id
                        } else {
                            let id = local_terms.len() as u32;
                            let owned = stem.to_owned();
                            term_to_local.insert(owned.clone(), id);
                            local_terms.push(owned);
                            postings.push(Vec::new());
                            id
                        }
                    });
                    surface_cache.insert(surf.to_owned(), (tid, in_tc));
                    tid
                };
                doc_term_entries.push((tid, (p << 2) | (field_idx as u32)));
            });
        }

        dl_title.push(field_lens[0]);
        dl_code.push(field_lens[1]);
        dl_body.push(field_lens[2]);

        doc_term_entries.sort_unstable();
        let mut idx = 0usize;
        let n_ent = doc_term_entries.len();
        while idx < n_ent {
            let tid = doc_term_entries[idx].0;
            let pos_start = pos_arena.len() as u32;
            let mut tfs = [0u16; 3];
            while idx < n_ent && doc_term_entries[idx].0 == tid {
                let ep = doc_term_entries[idx].1;
                let fi = (ep & 3).min(2) as usize;
                tfs[fi] = tfs[fi].saturating_add(1);
                pos_arena.push(ep);
                idx += 1;
            }
            let pos_len = (pos_arena.len() as u32 - pos_start).min(u32::from(u16::MAX)) as u16;
            postings[tid as usize].push(ChunkPosting {
                local_doc,
                tf_title: tfs[0],
                tf_code: tfs[1],
                tf_body: tfs[2],
                pos_start,
                pos_len,
            });
        }

        stored_docs.push(doc);
    }

    let surfaces: FxHashMap<String, (String, bool)> = surface_cache
        .into_iter()
        .map(|(surf, (tid, in_tc))| (surf, (local_terms[tid as usize].clone(), in_tc)))
        .collect();

    ChunkOutput {
        doc_ids,
        dl_title,
        dl_code,
        dl_body,
        stored_docs,
        term_to_local,
        local_terms,
        postings,
        pos_arena,
        surfaces,
        tenants,
        statuses,
        categories,
        years,
    }
}

fn train_docstore_dict_from_jsonl(data: &[u8]) -> Vec<u8> {
    let mut samples: Vec<Vec<u8>> = Vec::with_capacity(40);
    let mut pos = 0usize;
    let len = data.len();
    let mut batch: Vec<DocInput> = Vec::with_capacity(DOC_STORE_BLOCK_SIZE);
    while pos < len && samples.len() < 40 {
        let mut end = pos;
        while end < len && data[end] != b'\n' {
            end += 1;
        }
        let line = &data[pos..end];
        pos = if end < len { end + 1 } else { len };
        if line.is_empty() {
            continue;
        }
        if let Ok(doc) = serde_json::from_slice::<DocInput>(line) {
            batch.push(doc);
            if batch.len() == DOC_STORE_BLOCK_SIZE {
                samples.push(pack_doc_block_raw(&batch));
                batch.clear();
            }
        }
    }
    if samples.len() < 8 {
        return Vec::new();
    }
    zstd::dict::from_samples(&samples, 32 * 1024).unwrap_or_default()
}

fn pack_doc_block_raw(slice: &[DocInput]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(slice.len() * 420);
    raw.extend_from_slice(&(slice.len() as u32).to_le_bytes());
    for d in slice {
        raw.extend_from_slice(&d.id.to_le_bytes());
        raw.extend_from_slice(&d.tenant_id.to_le_bytes());
        raw.extend_from_slice(&d.year.to_le_bytes());
        for s in [&d.category, &d.status, &d.title, &d.code, &d.body] {
            raw.extend_from_slice(&(s.len() as u32).to_le_bytes());
            raw.extend_from_slice(s.as_bytes());
        }
    }
    raw
}

fn encode_doc_block_reused(
    cctx: &mut zstd::zstd_safe::CCtx<'static>,
    cdict: Option<&EncoderDictionary<'static>>,
    slice: &[DocInput],
) -> Vec<u8> {
    let raw = pack_doc_block_raw(slice);
    let bound = zstd::zstd_safe::compress_bound(raw.len());
    let mut out = Vec::with_capacity(bound);
    let res = match cdict {
        Some(cd) => cctx.compress_using_cdict(&mut out, &raw, cd.as_cdict()),
        None => cctx.compress2(&mut out, &raw),
    };
    if res.is_ok() {
        out.shrink_to_fit();
        return out;
    }
    zstd::encode_all(raw.as_slice(), 3).unwrap()
}

fn decode_doc_record(raw: &[u8], c: &mut usize) -> Option<DocInput> {
    if *c + 16 > raw.len() {
        return None;
    }
    let id = u64::from_le_bytes(raw[*c..*c + 8].try_into().ok()?);
    let tenant_id = u32::from_le_bytes(raw[*c + 8..*c + 12].try_into().ok()?);
    let year = u32::from_le_bytes(raw[*c + 12..*c + 16].try_into().ok()?);
    *c += 16;
    let mut strs = [String::new(), String::new(), String::new(), String::new(), String::new()];
    for slot in &mut strs {
        if *c + 4 > raw.len() {
            return None;
        }
        let slen = u32::from_le_bytes(raw[*c..*c + 4].try_into().ok()?) as usize;
        *c += 4;
        if *c + slen > raw.len() {
            return None;
        }
        *slot = String::from_utf8_lossy(&raw[*c..*c + slen]).into_owned();
        *c += slen;
    }
    let [category, status, title, code, body] = strs;
    Some(DocInput { id, tenant_id, category, status, year, code, title, body })
}

fn decode_all_docs_from_raw(raw: &[u8]) -> Option<Vec<DocInput>> {
    if raw.len() < 4 {
        return None;
    }
    let count = u32::from_le_bytes(raw[0..4].try_into().ok()?) as usize;
    let mut out = Vec::with_capacity(count);
    let mut c = 4usize;
    for _ in 0..count {
        out.push(decode_doc_record(raw, &mut c)?);
    }
    Some(out)
}

/// Zero-allocation slice lookup for one document's `body` field inside a decompressed docstore block.
fn borrow_body_from_raw(raw: &[u8], target_idx: usize) -> Option<&str> {
    if raw.len() < 4 {
        return None;
    }
    let count = u32::from_le_bytes(raw[0..4].try_into().ok()?) as usize;
    if target_idx >= count {
        return None;
    }
    let mut c = 4usize;
    for i in 0..=target_idx {
        c += 16; // id + tenant_id + year
        if i == target_idx {
            for _ in 0..4 {
                let slen = u32::from_le_bytes(raw.get(c..c + 4)?.try_into().ok()?) as usize;
                c += 4 + slen;
            }
            let blen = u32::from_le_bytes(raw.get(c..c + 4)?.try_into().ok()?) as usize;
            c += 4;
            return std::str::from_utf8(raw.get(c..c + blen)?).ok();
        }
        for _ in 0..5 {
            let slen = u32::from_le_bytes(raw.get(c..c + 4)?.try_into().ok()?) as usize;
            c += 4 + slen;
        }
    }
    None
}

fn write_docstore_index(path: &Path, blocks: &[(u64, u32)]) -> io::Result<()> {
    let mut out = Vec::with_capacity(4 + blocks.len() * 12);
    out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
    for &(off, len) in blocks {
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
    }
    fs::write(path, &out)
}

fn read_docstore_index(path: &Path) -> io::Result<Vec<(u64, u32)>> {
    let raw = fs::read(path)?;
    if raw.len() < 4 {
        return Ok(Vec::new());
    }
    let n = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(n);
    let mut c = 4usize;
    for _ in 0..n {
        let off = u64::from_le_bytes(raw[c..c + 8].try_into().unwrap());
        let len = u32::from_le_bytes(raw[c + 8..c + 12].try_into().unwrap());
        c += 12;
        out.push((off, len));
    }
    Ok(out)
}

trait RoaringKey: Eq + Hash + Sized {
    fn write_key(&self, buf: &mut Vec<u8>);
    fn read_key(buf: &[u8], cur: &mut usize) -> io::Result<Self>;
}

fn read_u32_checked(buf: &[u8], cur: &mut usize) -> io::Result<u32> {
    let slice = buf
        .get(*cur..*cur + 4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "roaring truncated"))?;
    *cur += 4;
    Ok(u32::from_le_bytes(slice.try_into().unwrap()))
}

impl RoaringKey for u32 {
    fn write_key(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(&self.to_le_bytes());
    }
    fn read_key(buf: &[u8], cur: &mut usize) -> io::Result<Self> {
        read_u32_checked(buf, cur)
    }
}

impl RoaringKey for String {
    fn write_key(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(&(self.len() as u32).to_le_bytes());
        buf.extend_from_slice(self.as_bytes());
    }
    fn read_key(buf: &[u8], cur: &mut usize) -> io::Result<Self> {
        let klen = read_u32_checked(buf, cur)? as usize;
        let slice = buf
            .get(*cur..*cur + klen)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "roaring key truncated"))?;
        *cur += klen;
        Ok(Self::from_utf8_lossy(slice).into_owned())
    }
}

fn write_roaring_map<K: RoaringKey>(
    buf: &mut Vec<u8>,
    map: &mut FxHashMap<K, RoaringBitmap>,
) -> io::Result<()> {
    buf.extend_from_slice(&(map.len() as u32).to_le_bytes());
    for (k, bm) in map.iter_mut() {
        bm.optimize();
        k.write_key(buf);
        let sz = bm.serialized_size() as u32;
        buf.extend_from_slice(&sz.to_le_bytes());
        bm.serialize_into(&mut *buf)?;
    }
    Ok(())
}

fn read_roaring_map<K: RoaringKey>(
    buf: &[u8],
    cur: &mut usize,
) -> io::Result<FxHashMap<K, RoaringBitmap>> {
    let n = read_u32_checked(buf, cur)? as usize;
    let mut m = FxHashMap::with_capacity_and_hasher(n, FxBuildHasher);
    for _ in 0..n {
        let k = K::read_key(buf, cur)?;
        let sz = read_u32_checked(buf, cur)? as usize;
        let slice = buf.get(*cur..*cur + sz).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "roaring bitmap truncated")
        })?;
        let bm = RoaringBitmap::deserialize_from(slice)?;
        *cur += sz;
        m.insert(k, bm);
    }
    Ok(m)
}

fn write_roaring_binary(
    path: &Path,
    tenants: &mut FxHashMap<u32, RoaringBitmap>,
    statuses: &mut FxHashMap<String, RoaringBitmap>,
    categories: &mut FxHashMap<String, RoaringBitmap>,
    years: &mut FxHashMap<u32, RoaringBitmap>,
) -> io::Result<()> {
    let mut out = Vec::with_capacity(64 * 1024);
    write_roaring_map(&mut out, tenants)?;
    write_roaring_map(&mut out, statuses)?;
    write_roaring_map(&mut out, categories)?;
    write_roaring_map(&mut out, years)?;
    fs::write(path, &out)
}

#[expect(clippy::type_complexity, reason = "four fixed Roaring filter maps returned together")]
fn read_roaring_binary(
    path: &Path,
) -> io::Result<(
    FxHashMap<u32, RoaringBitmap>,
    FxHashMap<String, RoaringBitmap>,
    FxHashMap<String, RoaringBitmap>,
    FxHashMap<u32, RoaringBitmap>,
)> {
    let raw = fs::read(path)?;
    let mut c = 0usize;
    let tenants = read_roaring_map(&raw, &mut c)?;
    let statuses = read_roaring_map(&raw, &mut c)?;
    let categories = read_roaring_map(&raw, &mut c)?;
    let years = read_roaring_map(&raw, &mut c)?;
    Ok((tenants, statuses, categories, years))
}

/// Immutable memory-mapped TalonSearch segment.
pub struct MmapSegment {
    pub meta: SegmentMeta,
    pub postings_mmap: Mmap,
    pub positions_mmap: Mmap,
    pub docstore_mmap: Mmap,
    pub docids_mmap: Mmap,
    docids_payload_start: usize,
    pub dict: CompactDict,
    pub tenants: FxHashMap<u32, RoaringBitmap>,
    pub statuses: FxHashMap<String, RoaringBitmap>,
    pub categories: FxHashMap<String, RoaringBitmap>,
    pub years: FxHashMap<u32, RoaringBitmap>,
    pub docstore_blocks: Vec<(u64, u32)>,
    pub docstore_ddict: Option<DecoderDictionary<'static>>,
    pub pos_ddict: Option<DecoderDictionary<'static>>,
}

impl fmt::Debug for MmapSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MmapSegment").field("meta", &self.meta).finish_non_exhaustive()
    }
}

impl MmapSegment {
    pub fn open(index_dir: &Path) -> io::Result<Self> {
        let meta: SegmentMeta = serde_json::from_slice(&fs::read(index_dir.join("meta.json"))?)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        #[expect(unsafe_code, reason = "read-only mmap of immutable segment files")]
        let (postings_mmap, positions_mmap, docstore_mmap, docids_mmap) = unsafe {
            (
                Mmap::map(&File::open(index_dir.join("postings.bin"))?)?,
                Mmap::map(&File::open(index_dir.join("positions.bin"))?)?,
                Mmap::map(&File::open(index_dir.join("docstore.bin"))?)?,
                Mmap::map(&File::open(index_dir.join("docids.bin"))?)?,
            )
        };
        let _ = positions_mmap.advise(Advice::Random);
        let _ = docstore_mmap.advise(Advice::Random);

        if docids_mmap.len() < 12
            || u32::from_le_bytes(docids_mmap[0..4].try_into().unwrap()) != DOCID_MAGIC
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad docids.bin magic"));
        }
        let docids_num_blocks = u32::from_le_bytes(docids_mmap[8..12].try_into().unwrap()) as usize;
        let docids_payload_start = 12 + docids_num_blocks * DOCID_HDR_BYTES;

        let dict = CompactDict::deserialize_zstd(&fs::read(index_dir.join("dict.zst"))?)?;
        let (tenants, statuses, categories, years) =
            read_roaring_binary(&index_dir.join("roaring.bin"))?;
        let docstore_blocks = read_docstore_index(&index_dir.join("docstore.idx"))?;
        let docstore_dict_bytes = fs::read(index_dir.join("docstore.dict")).unwrap_or_default();
        let docstore_ddict = (!docstore_dict_bytes.is_empty())
            .then(|| DecoderDictionary::copy(&docstore_dict_bytes));
        let pos_dict_bytes = fs::read(index_dir.join("positions.dict")).unwrap_or_default();
        let pos_ddict =
            (!pos_dict_bytes.is_empty()).then(|| DecoderDictionary::copy(&pos_dict_bytes));

        Ok(Self {
            meta,
            postings_mmap,
            positions_mmap,
            docstore_mmap,
            docids_mmap,
            docids_payload_start,
            dict,
            tenants,
            statuses,
            categories,
            years,
            docstore_blocks,
            docstore_ddict,
            pos_ddict,
        })
    }

    #[inline]
    pub fn external_id(&self, internal_doc: u32) -> u64 {
        let blk = (internal_doc as usize) / BLOCK_LEN;
        let slot = (internal_doc as usize) % BLOCK_LEN;
        let hoff = 12 + blk * DOCID_HDR_BYTES;
        let first_id = u64::from_le_bytes(self.docids_mmap[hoff..hoff + 8].try_into().unwrap());
        let mode = self.docids_mmap[hoff + 16];
        if mode == DOCID_MODE_CONSECUTIVE {
            return first_id.wrapping_add(slot as u64);
        }
        let payload_off =
            u64::from_le_bytes(self.docids_mmap[hoff + 8..hoff + 16].try_into().unwrap()) as usize;
        let base = self.docids_payload_start + payload_off;
        if mode == DOCID_MODE_RAW_U64 {
            let p = base + slot * 8;
            return u64::from_le_bytes(self.docids_mmap[p..p + 8].try_into().unwrap());
        }
        let bits = self.docids_mmap[hoff + 17];
        let mut rel = [0u32; BLOCK_LEN];
        BitPacker4x::new().decompress_sorted(0, &self.docids_mmap[base..], &mut rel, bits);
        first_id + u64::from(rel[slot])
    }

    pub fn decode_stored_block(&self, block_idx: usize) -> Option<Vec<DocInput>> {
        let &(off, len) = self.docstore_blocks.get(block_idx)?;
        let comp = &self.docstore_mmap[off as usize..off as usize + len as usize];
        let seg_ptr = std::ptr::from_ref(self) as usize;
        DOC_DECODE_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.seg_ptr != seg_ptr || cache.block_idx != block_idx {
                if !zstd_decompress_into(comp, self.docstore_ddict.as_ref(), &mut cache.raw) {
                    cache.block_idx = usize::MAX;
                    return None;
                }
                cache.seg_ptr = seg_ptr;
                cache.block_idx = block_idx;
            }
            decode_all_docs_from_raw(&cache.raw)
        })
    }

    /// Zero-allocation borrowed access to a stored document's `body` string, reusing a thread-local
    /// last-decompressed-block cache (eliminates 5 heap `String` allocations per snippet hit).
    pub fn fetch_stored_body_with<R>(
        &self,
        internal_doc: u32,
        f: impl FnOnce(&str) -> R,
    ) -> Option<R> {
        let block_idx = (internal_doc as usize) / DOC_STORE_BLOCK_SIZE;
        let offset_in_block = (internal_doc as usize) % DOC_STORE_BLOCK_SIZE;
        let &(off, len) = self.docstore_blocks.get(block_idx)?;
        let comp = &self.docstore_mmap[off as usize..off as usize + len as usize];
        let seg_ptr = std::ptr::from_ref(self) as usize;
        DOC_DECODE_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.seg_ptr != seg_ptr || cache.block_idx != block_idx {
                if !zstd_decompress_into(comp, self.docstore_ddict.as_ref(), &mut cache.raw) {
                    cache.block_idx = usize::MAX;
                    return None;
                }
                cache.seg_ptr = seg_ptr;
                cache.block_idx = block_idx;
            }
            borrow_body_from_raw(&cache.raw, offset_in_block).map(f)
        })
    }
}
