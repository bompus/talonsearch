use crate::analyzer::Analyzer;
use crate::codec::{
    bm25f_score_from_qtf, encode_posting_list_flat, idf, pack_bm25f_tf, read_varint, write_varint,
    zstd_decompress_into, EncodeScratch, BLOCK_LEN, COLD_ZSTD_LEVEL,
};
use crate::dict::{build_dicts, InfixDict, TermDict, TermMeta};
use crate::doc::{DocInput, FilterSpec};
use crate::schema::IndexSchema;
use bitpacking::{BitPacker, BitPacker4x};
use memmap2::{Advice, Mmap};
use parking_lot::Mutex;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt;
use std::fs::{self, File};
use std::hash::{BuildHasher, Hash};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use zstd::dict::{DecoderDictionary, EncoderDictionary};

pub const DOC_STORE_BLOCK_SIZE: usize = 16;
const WAVE_TARGET_BYTES: usize = 256 * 1024 * 1024;
const DOCID_MAGIC: u32 = 0x544C_444B; // "TLDK"
const DOCID_FILE_HDR: usize = 32;
const DOCSTORE_IDX_V2_MAGIC: u32 = 0x5444_5832; // "TDX2"
const DOCID_HDR_BYTES: usize = 28;
const DOCID_MODE_CONSECUTIVE: u8 = 0;
const DOCID_MODE_DELTA_BP128: u8 = 1;
const DOCID_MODE_RAW_U64: u8 = 2;
const DOCID_MODE_BP128_OFFSET: u8 = 3;
const FILTER_CACHE_CAP: usize = 64;

/// Cached filter resolution: intersected Roaring bitmap + optional contiguous `[lo, hi]` span.
pub type CachedFilter = (Arc<RoaringBitmap>, Option<(u32, u32)>);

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
    pos_start: u32,
    pos_len: u16,
    tf_title: u8,
    tf_code: u8,
}

impl ChunkPosting {
    #[inline]
    fn tf_body(self) -> u16 {
        self.pos_len.saturating_sub(u16::from(self.tf_title) + u16::from(self.tf_code))
    }
}

#[derive(Deserialize)]
struct DocInputBorrowed<'a> {
    id: u64,
    #[serde(default)]
    tenant_id: u32,
    #[serde(default, borrow)]
    category: Cow<'a, str>,
    #[serde(default, borrow)]
    status: Cow<'a, str>,
    #[serde(default)]
    year: u32,
    #[serde(default, borrow)]
    code: Cow<'a, str>,
    #[serde(default, borrow)]
    title: Cow<'a, str>,
    #[serde(default, borrow)]
    body: Cow<'a, str>,
}

impl<'a> DocInputBorrowed<'a> {
    fn from_doc(d: &'a DocInput) -> Self {
        Self {
            id: d.id,
            tenant_id: d.tenant_id,
            category: Cow::Borrowed(&d.category),
            status: Cow::Borrowed(&d.status),
            year: d.year,
            code: Cow::Borrowed(&d.code),
            title: Cow::Borrowed(&d.title),
            body: Cow::Borrowed(&d.body),
        }
    }

    fn into_owned(self) -> DocInput {
        DocInput {
            id: self.id,
            tenant_id: self.tenant_id,
            category: self.category.into_owned(),
            status: self.status.into_owned(),
            year: self.year,
            code: self.code.into_owned(),
            title: self.title.into_owned(),
            body: self.body.into_owned(),
        }
    }
}

struct ChunkOutput {
    doc_ids: Vec<u64>,
    dl_title: Vec<u16>,
    dl_code: Vec<u16>,
    dl_body: Vec<u16>,
    docstore_bytes: Vec<u8>,
    docstore_blocks: Vec<(u64, u32)>,
    tail_docs: Vec<DocInput>,
    local_terms: Vec<String>,
    postings: Vec<Vec<ChunkPosting>>,
    pos_arena: Vec<u32>,
    surfaces: FxHashMap<String, (u32, bool)>,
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
        if let Self::Spills { spills, .. } = self {
            for sp in *spills {
                for term in sp.term_index.keys() {
                    let h = (FxBuildHasher.hash_one(term.as_str()) as usize) % num_shards;
                    if !shards[h].contains(term) {
                        shards[h].insert(term.clone());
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

        if let Self::Spills { spills, dl_t, dl_c, dl_b } = self {
            for sp in *spills {
                if let Some(&(off, cnt)) = sp.term_index.get(term) {
                    let buf = &sp.mmap;
                    let mut c = off as usize;
                    for _ in 0..cnt {
                        let gdoc = u32::from_le_bytes(buf[c..c + 4].try_into().unwrap());
                        let tf_t = u16::from_le_bytes(buf[c + 4..c + 6].try_into().unwrap());
                        let tf_c = u16::from_le_bytes(buf[c + 6..c + 8].try_into().unwrap());
                        let tf_b = u16::from_le_bytes(buf[c + 8..c + 10].try_into().unwrap());
                        let plen =
                            u16::from_le_bytes(buf[c + 10..c + 12].try_into().unwrap()) as usize;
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

struct DocIdBlockWriter {
    doc_count: u32,
    min_ext_id: u64,
    max_ext_id: u64,
    prev_ext_id: Option<u64>,
    monotonic: bool,
    headers: Vec<[u8; DOCID_HDR_BYTES]>,
    payload: Vec<u8>,
    tail: Vec<u64>,
    bp: BitPacker4x,
}

impl DocIdBlockWriter {
    fn new() -> Self {
        Self {
            doc_count: 0,
            min_ext_id: u64::MAX,
            max_ext_id: 0,
            prev_ext_id: None,
            monotonic: true,
            headers: Vec::with_capacity(2048),
            payload: Vec::new(),
            tail: Vec::with_capacity(BLOCK_LEN),
            bp: BitPacker4x::new(),
        }
    }

    fn push_slice(&mut self, ids: &[u64]) {
        for &id in ids {
            self.min_ext_id = self.min_ext_id.min(id);
            self.max_ext_id = self.max_ext_id.max(id);
            if self.prev_ext_id.is_some_and(|prev| id <= prev) {
                self.monotonic = false;
            }
            self.prev_ext_id = Some(id);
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
        let mut min_id = first_id;
        let mut max_id = first_id;
        for i in 1..cnt {
            let cur = self.tail[i];
            min_id = min_id.min(cur);
            max_id = max_id.max(cur);
            if cur != first_id.wrapping_add(i as u64) {
                is_consecutive = false;
            }
            if is_mono_u32 && (cur < self.tail[i - 1] || cur - first_id > u64::from(u32::MAX)) {
                is_mono_u32 = false;
            }
        }

        let (base_id, mode, bits) = if is_consecutive {
            (first_id, DOCID_MODE_CONSECUTIVE, 0u8)
        } else if is_mono_u32 {
            let mut rel = [0u32; BLOCK_LEN];
            for i in 0..BLOCK_LEN {
                rel[i] = (self.tail[i] - first_id) as u32;
            }
            let b = self.bp.num_bits_sorted(0, &rel);
            let mut cbuf = [0u8; 4 * BLOCK_LEN];
            let written = self.bp.compress_sorted(0, &rel, &mut cbuf, b);
            self.payload.extend_from_slice(&cbuf[..written]);
            (first_id, DOCID_MODE_DELTA_BP128, b)
        } else if cnt == BLOCK_LEN && u32::try_from(max_id - min_id).is_ok() {
            let mut rel = [0u32; BLOCK_LEN];
            for i in 0..BLOCK_LEN {
                rel[i] = (self.tail[i] - min_id) as u32;
            }
            let b = self.bp.num_bits(&rel);
            let mut cbuf = [0u8; 4 * BLOCK_LEN];
            let written = self.bp.compress(&rel, &mut cbuf, b);
            self.payload.extend_from_slice(&cbuf[..written]);
            (min_id, DOCID_MODE_BP128_OFFSET, b)
        } else {
            for &id in &self.tail {
                self.payload.extend_from_slice(&id.to_le_bytes());
            }
            (min_id, DOCID_MODE_RAW_U64, 0u8)
        };

        let mut hdr = [0u8; DOCID_HDR_BYTES];
        hdr[0..8].copy_from_slice(&base_id.to_le_bytes());
        hdr[8..16].copy_from_slice(&max_id.to_le_bytes());
        hdr[16..24].copy_from_slice(&payload_off.to_le_bytes());
        hdr[24] = mode;
        hdr[25] = bits;
        hdr[26] = cnt as u8;
        hdr[27] = 0;
        self.headers.push(hdr);
        self.tail.clear();
    }

    fn write_to_file(mut self, path: &Path) -> io::Result<()> {
        self.flush_block();
        let mut w = BufWriter::with_capacity(256 * 1024, File::create(path)?);
        w.write_all(&DOCID_MAGIC.to_le_bytes())?;
        w.write_all(&self.doc_count.to_le_bytes())?;
        w.write_all(&(self.headers.len() as u32).to_le_bytes())?;
        w.write_all(&self.min_ext_id.to_le_bytes())?;
        w.write_all(&self.max_ext_id.to_le_bytes())?;
        w.write_all(&[u8::from(self.monotonic), 0, 0, 0])?;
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
    let (term_dict, infix_dict) = build_dicts(&[], &[], schema.min_infix_len);
    fs::write(index_dir.join("dict.zst"), term_dict.serialize_zstd()?)?;
    fs::write(index_dir.join("infix.zst"), infix_dict.serialize_zstd()?)?;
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

    let wave_ranges = if data.len() <= WAVE_TARGET_BYTES {
        vec![(0, data.len())]
    } else {
        split_aligned_byte_ranges(data, WAVE_TARGET_BYTES, DOC_STORE_BLOCK_SIZE)
    };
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
        FxHashMap::with_capacity_and_hasher(if use_waves { 16_384 } else { 0 }, FxBuildHasher);
    let mut single_wave_surfaces: Vec<(String, String, bool)> = Vec::new();

    let mut dl_title_all: Vec<u16> = Vec::new();
    let mut dl_code_all: Vec<u16> = Vec::new();
    let mut dl_body_all: Vec<u16> = Vec::new();
    let mut wave_spills: Vec<WaveSpill> = Vec::new();
    let mut single_wave_chunks: Option<(Vec<ChunkOutput>, Vec<u32>)> = None;

    for (wi, &(ws, we)) in wave_ranges.iter().enumerate() {
        let wave_slice = &data[ws..we];
        let chunk_results: Vec<io::Result<ChunkOutput>> = if use_waves {
            let sub_ranges =
                split_aligned_byte_ranges_count(wave_slice, threads, DOC_STORE_BLOCK_SIZE);
            pool.install(|| {
                sub_ranges
                    .par_iter()
                    .map(|&(s, e)| {
                        process_chunk_jsonl(&wave_slice[s..e], schema, docstore_cdict.as_ref())
                    })
                    .collect()
            })
        } else {
            // Index-time DocID clustering by `(tenant_id, status, year DESC, id)` collapses ACL
            // filters into single contiguous docID ranges and shrinks roaring.bin + docstore.bin.
            let raw_slices = split_aligned_byte_ranges_count(wave_slice, threads, 1);
            let per_slice_keys: Vec<io::Result<Vec<SortLineKey>>> = pool.install(|| {
                raw_slices
                    .par_iter()
                    .map(|&(s, e)| extract_sort_keys_slice(wave_slice, s, e))
                    .collect()
            });
            let total_k: usize =
                per_slice_keys.iter().filter_map(|r| r.as_ref().ok()).map(Vec::len).sum();
            let mut all_keys: Vec<SortLineKey> = Vec::with_capacity(total_k);
            for r in per_slice_keys {
                all_keys.extend(r?);
            }
            pool.install(|| {
                all_keys.par_sort_unstable_by_key(|k| {
                    (k.tenant_id, k.status_key, k.year_rev, k.ext_id)
                });
            });
            let key_chunks = partition_sorted_keys(&all_keys, threads, DOC_STORE_BLOCK_SIZE);
            pool.install(|| {
                key_chunks
                    .par_iter()
                    .map(|&(ks, ke)| {
                        process_chunk_sorted_lines(
                            wave_slice,
                            &all_keys[ks..ke],
                            schema,
                            docstore_cdict.as_ref(),
                        )
                    })
                    .collect()
            })
        };
        let mut chunks = Vec::with_capacity(chunk_results.len());
        for res in chunk_results {
            chunks.push(res?);
        }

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

        // Merge the 4 Roaring filter maps in parallel (chunks are strictly sorted by doc_id).
        pool.scope(|s| {
            let chunks_ref = &chunks;
            let offsets_ref = &chunk_offsets;
            let t_bm = &mut tenants_bm;
            let st_bm = &mut statuses_bm;
            let cat_bm = &mut categories_bm;
            let y_bm = &mut years_bm;
            s.spawn(move |_| {
                for (ci, ch) in chunks_ref.iter().enumerate() {
                    let base = offsets_ref[ci];
                    for (&k, docs) in &ch.tenants {
                        let _ = t_bm.entry(k).or_default().append(docs.iter().map(|&d| base + d));
                    }
                }
            });
            s.spawn(move |_| {
                for (ci, ch) in chunks_ref.iter().enumerate() {
                    let base = offsets_ref[ci];
                    for (k, docs) in &ch.statuses {
                        let _ = st_bm
                            .entry(k.clone())
                            .or_default()
                            .append(docs.iter().map(|&d| base + d));
                    }
                }
            });
            s.spawn(move |_| {
                for (ci, ch) in chunks_ref.iter().enumerate() {
                    let base = offsets_ref[ci];
                    for (k, docs) in &ch.categories {
                        let _ = cat_bm
                            .entry(k.clone())
                            .or_default()
                            .append(docs.iter().map(|&d| base + d));
                    }
                }
            });
            s.spawn(move |_| {
                for (ci, ch) in chunks_ref.iter().enumerate() {
                    let base = offsets_ref[ci];
                    for (&k, docs) in &ch.years {
                        let _ = y_bm.entry(k).or_default().append(docs.iter().map(|&d| base + d));
                    }
                }
            });
        });

        // Parallel surface deduplication: hash-shard across workers when single-wave, avoiding a
        // 200k-entry serial FxHashMap insert on the main thread.
        if !use_waves {
            let num_s = threads.max(1);
            let mut surf_shards: Vec<Vec<(String, String, bool)>> =
                (0..num_s).map(|_| Vec::new()).collect();
            for ch in &mut chunks {
                for (surf, (lid, in_tc)) in ch.surfaces.drain() {
                    let h = (FxBuildHasher.hash_one(surf.as_str()) as usize) % num_s;
                    surf_shards[h].push((surf, ch.local_terms[lid as usize].clone(), in_tc));
                }
            }
            let deduped: Vec<Vec<(String, String, bool)>> = pool.install(|| {
                surf_shards
                    .into_par_iter()
                    .map(|mut items| {
                        items.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                        let mut out: Vec<(String, String, bool)> = Vec::with_capacity(items.len());
                        for (surf, stem, in_tc) in items {
                            if let Some(last) = out.last_mut() {
                                if last.0 == surf {
                                    last.2 |= in_tc;
                                    continue;
                                }
                            }
                            out.push((surf, stem, in_tc));
                        }
                        out
                    })
                    .collect()
            });
            let total_deduped: usize = deduped.iter().map(Vec::len).sum();
            single_wave_surfaces.reserve(total_deduped);
            for shard in deduped {
                single_wave_surfaces.extend(shard);
            }
        }
        for ch in &mut chunks {
            if use_waves {
                for (surf, (lid, in_tc)) in ch.surfaces.drain() {
                    all_surfaces
                        .entry(surf)
                        .and_modify(|e| e.1 |= in_tc)
                        .or_insert_with(|| (ch.local_terms[lid as usize].clone(), in_tc));
                }
            }
            // Stream pre-compressed aligned 16-doc blocks straight to disk (zero extra pass!).
            if docstore_tail.is_empty() && !ch.docstore_blocks.is_empty() {
                for &(rel_off, blen) in &ch.docstore_blocks {
                    docstore_blocks.push((docstore_offset + rel_off, blen));
                }
                docstore_writer.write_all(&ch.docstore_bytes)?;
                docstore_offset += ch.docstore_bytes.len() as u64;
            }
            docstore_tail.append(&mut ch.tail_docs);
            ch.docstore_bytes = Vec::new();
            ch.docstore_blocks = Vec::new();
            ch.tenants = FxHashMap::default();
            ch.statuses = FxHashMap::default();
            ch.categories = FxHashMap::default();
            ch.years = FxHashMap::default();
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
        let mut raw_buf = Vec::with_capacity(DOC_STORE_BLOCK_SIZE * 512);
        let mut comp_scratch = Vec::with_capacity(DOC_STORE_BLOCK_SIZE * 512);
        let mut block_out = Vec::with_capacity(DOC_STORE_BLOCK_SIZE * 256);
        let mut borrowed_slice: Vec<DocInputBorrowed<'_>> =
            Vec::with_capacity(DOC_STORE_BLOCK_SIZE);
        for slice in docstore_tail.chunks(DOC_STORE_BLOCK_SIZE) {
            borrowed_slice.clear();
            borrowed_slice.extend(slice.iter().map(DocInputBorrowed::from_doc));
            block_out.clear();
            encode_doc_block_borrowed_into(
                &mut cctx,
                docstore_cdict.as_ref(),
                &borrowed_slice,
                &mut raw_buf,
                &mut comp_scratch,
                &mut block_out,
            );
            docstore_blocks.push((docstore_offset, block_out.len() as u32));
            docstore_writer.write_all(&block_out)?;
            docstore_offset += block_out.len() as u64;
        }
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

    let mut sorted_surfaces: Vec<(String, String, bool)> = if single_wave_surfaces.is_empty() {
        all_surfaces.into_iter().map(|(surf, (stem, in_tc))| (surf, stem, in_tc)).collect()
    } else {
        single_wave_surfaces
    };
    pool.install(|| sorted_surfaces.par_sort_unstable_by(|a, b| a.0.cmp(&b.0)));

    let (term_dict, infix_dict) = build_dicts(&all_terms, &sorted_surfaces, schema.min_infix_len);
    let (dict_zst, infix_zst) =
        pool.join(|| term_dict.serialize_zstd(), || infix_dict.serialize_zstd());
    fs::write(index_dir.join("dict.zst"), dict_zst?)?;
    fs::write(index_dir.join("infix.zst"), infix_zst?)?;

    let meta = SegmentMeta {
        doc_count: global_docs,
        avgdl_title,
        avgdl_code,
        avgdl_body,
        unique_stems: term_dict.num_terms() as u32,
        unique_surfaces: infix_dict.surface_meta.len() as u32,
    };
    fs::write(
        index_dir.join("meta.json"),
        serde_json::to_vec_pretty(&meta).map_err(io::Error::other)?,
    )?;

    drop(term_dict);
    drop(infix_dict);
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
        (0..seg.docstore_blocks.len()).flat_map(move |blk_idx| {
            let base = (blk_idx * DOC_STORE_BLOCK_SIZE) as u32;
            seg.decode_stored_block(blk_idx)
                .unwrap_or_default()
                .into_iter()
                .enumerate()
                .filter(move |(slot, _)| {
                    tombstones.is_empty() || !tombstones.contains(base + *slot as u32)
                })
                .map(|(_, d)| d)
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
                writer.write_all(&u16::from(p.tf_title).to_le_bytes())?;
                writer.write_all(&u16::from(p.tf_code).to_le_bytes())?;
                writer.write_all(&p.tf_body().to_le_bytes())?;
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
    let num_shards = threads.max(1);

    // Fast path for single-wave builds: hash-partition `(term, chunk_idx, local_id)` directly into
    // `num_shards` flat Vecs (zero per-term heap Vecs, zero global FxHashMap) and sort/group in parallel.
    if let TermSource::Chunks { chunks, offsets } = source {
        let total_entries: usize = chunks.iter().map(|c| c.local_terms.len()).sum();
        let per_shard_cap = (total_entries / num_shards) + 64;
        let mut sharded: Vec<Vec<(&str, u16, u32)>> =
            (0..num_shards).map(|_| Vec::with_capacity(per_shard_cap)).collect();
        for (ci, ch) in chunks.iter().enumerate() {
            let ci16 = ci as u16;
            for (lid, term) in ch.local_terms.iter().enumerate() {
                let h = (FxBuildHasher.hash_one(term.as_str()) as usize) % num_shards;
                sharded[h].push((term.as_str(), ci16, lid as u32));
            }
        }

        let shard_results: Vec<ShardResult> = pool.install(|| {
            sharded
                .into_par_iter()
                .map(|mut items| {
                    items.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));

                    let mut local_metas = Vec::with_capacity(items.len());
                    let mut local_postings = Vec::with_capacity(1 << 18);
                    let mut local_positions = Vec::with_capacity(1 << 18);
                    let mut enc_scratch = EncodeScratch::default();

                    let mut doc_ids_buf = Vec::with_capacity(2048);
                    let mut packed_tfs_buf = Vec::with_capacity(2048);
                    let mut pos_ranges_buf: Vec<(u32, u32)> = Vec::with_capacity(2048);
                    let mut pos_flat_buf: Vec<u32> = Vec::with_capacity(8192);

                    let mut idx = 0usize;
                    let n = items.len();
                    while idx < n {
                        let term = items[idx].0;
                        let start = idx;
                        idx += 1;
                        while idx < n && items[idx].0 == term {
                            idx += 1;
                        }

                        // Ultra-fast zero-copy path for singleton `df == 1, pos_len == 1` terms.
                        if idx - start == 1 {
                            let (_, ci, lid) = items[start];
                            let ch = &chunks[ci as usize];
                            let plist = &ch.postings[lid as usize];
                            if plist.len() == 1 && plist[0].pos_len == 1 {
                                let p = &plist[0];
                                let li = p.local_doc as usize;
                                let qtf = pack_bm25f_tf(
                                    schema,
                                    u32::from(p.tf_title),
                                    u32::from(p.tf_code),
                                    u32::from(p.tf_body()),
                                    f32::from(ch.dl_title[li]),
                                    f32::from(ch.dl_code[li]),
                                    f32::from(ch.dl_body[li]),
                                    avgdl_title,
                                    avgdl_code,
                                    avgdl_body,
                                );
                                let d = offsets[ci as usize] + p.local_doc;
                                let pos0 = ch.pos_arena[p.pos_start as usize];
                                let sc = bm25f_score_from_qtf(idf(total_docs, 1), qtf);
                                local_metas.push((
                                    term.to_owned(),
                                    TermMeta::new_pulsed(d, qtf, pos0, sc),
                                ));
                                continue;
                            }
                        }

                        doc_ids_buf.clear();
                        packed_tfs_buf.clear();
                        pos_ranges_buf.clear();
                        pos_flat_buf.clear();
                        for &(_, ci, lid) in &items[start..idx] {
                            let ch = &chunks[ci as usize];
                            let base = offsets[ci as usize];
                            for p in &ch.postings[lid as usize] {
                                let li = p.local_doc as usize;
                                let qtf = pack_bm25f_tf(
                                    schema,
                                    u32::from(p.tf_title),
                                    u32::from(p.tf_code),
                                    u32::from(p.tf_body()),
                                    f32::from(ch.dl_title[li]),
                                    f32::from(ch.dl_code[li]),
                                    f32::from(ch.dl_body[li]),
                                    avgdl_title,
                                    avgdl_code,
                                    avgdl_body,
                                );
                                doc_ids_buf.push(base + p.local_doc);
                                packed_tfs_buf.push(qtf);
                                let dst_start = pos_flat_buf.len() as u32;
                                let plen = u32::from(p.pos_len);
                                pos_flat_buf.extend_from_slice(
                                    &ch.pos_arena
                                        [p.pos_start as usize..(p.pos_start + plen) as usize],
                                );
                                pos_ranges_buf.push((dst_start, plen));
                            }
                        }

                        let df = doc_ids_buf.len() as u32;
                        let term_idf = idf(total_docs, df);
                        let p_off = local_postings.len() as u64;
                        let pos_off = local_positions.len() as u64;
                        let (block_count, max_score) = encode_posting_list_flat(
                            term_idf,
                            &doc_ids_buf,
                            &packed_tfs_buf,
                            &pos_ranges_buf,
                            &pos_flat_buf,
                            &mut local_postings,
                            &mut local_positions,
                            &mut enc_scratch,
                        );
                        let p_len = (local_postings.len() as u64 - p_off) as u32;
                        local_metas.push((
                            term.to_owned(),
                            TermMeta {
                                df,
                                postings_offset: p_off,
                                positions_offset: pos_off,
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
        return stream_shards_to_disk(pool, shard_results, index_dir);
    }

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
                let mut enc_scratch = EncodeScratch::default();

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
                    let pos_off = local_positions.len() as u64;
                    let (block_count, max_score) = encode_posting_list_flat(
                        term_idf,
                        &doc_ids_buf,
                        &packed_tfs_buf,
                        &pos_ranges_buf,
                        &pos_flat_buf,
                        &mut local_postings,
                        &mut local_positions,
                        &mut enc_scratch,
                    );
                    let p_len = (local_postings.len() as u64 - p_off) as u32;
                    local_metas.push((
                        term,
                        TermMeta {
                            df,
                            postings_offset: p_off,
                            positions_offset: pos_off,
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

    stream_shards_to_disk(pool, shard_results, index_dir)
}

fn stream_shards_to_disk(
    pool: &rayon::ThreadPool,
    shard_results: Vec<ShardResult>,
    index_dir: &Path,
) -> io::Result<Vec<(String, TermMeta)>> {
    let mut postings_writer =
        BufWriter::with_capacity(256 * 1024, File::create(index_dir.join("postings.bin"))?);
    let mut positions_writer =
        BufWriter::with_capacity(256 * 1024, File::create(index_dir.join("positions.bin"))?);
    let mut p_base = 0u64;
    let mut pos_base = 0u64;
    let total_terms: usize = shard_results.iter().map(|(m, _, _)| m.len()).sum();
    let mut all_terms: Vec<(String, TermMeta)> = Vec::with_capacity(total_terms);

    for (metas, p_bytes, pos_bytes) in shard_results {
        for (term, mut meta) in metas {
            if !meta.is_pulsed() {
                meta.postings_offset += p_base;
                meta.positions_offset += pos_base;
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
    pool.install(|| all_terms.par_sort_unstable_by(|a, b| a.0.cmp(&b.0)));
    Ok(all_terms)
}

/// Splits `data` into byte ranges of approximately `target_bytes`, aligning every non-final
/// boundary to an exact multiple of `align_lines` non-empty lines for lockstep 16-doc compression.
fn split_aligned_byte_ranges(
    data: &[u8],
    target_bytes: usize,
    align_lines: usize,
) -> Vec<(usize, usize)> {
    let total = data.len();
    if total == 0 {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let mut pos = 0usize;
    let mut non_empty = 0usize;
    while pos < total {
        let line_start = pos;
        pos = match data[pos..].iter().position(|&b| b == b'\n') {
            Some(off) => pos + off,
            None => total,
        };
        let has_content = pos > line_start && data[line_start..pos].iter().any(|&b| b > b' ');
        if pos < total {
            pos += 1;
        }
        if has_content {
            non_empty += 1;
            if pos - start >= target_bytes && non_empty.is_multiple_of(align_lines) && pos < total {
                ranges.push((start, pos));
                start = pos;
                non_empty = 0;
            }
        }
    }
    if start < total {
        ranges.push((start, total));
    }
    ranges
}

/// Splits `data` into up to `count` ranges aligned to multiples of `align_lines` non-empty lines.
fn split_aligned_byte_ranges_count(
    data: &[u8],
    count: usize,
    align_lines: usize,
) -> Vec<(usize, usize)> {
    let n = count.max(1);
    let target = (data.len() / n).max(1);
    let mut ranges = split_aligned_byte_ranges(data, target, align_lines);
    // Merge any tiny extra tail slice into the final range so we stay within `n` chunks.
    while ranges.len() > n {
        let last = ranges.pop().unwrap();
        if let Some(prev) = ranges.last_mut() {
            prev.1 = last.1;
        }
    }
    ranges
}

#[derive(Debug, Clone, Copy)]
struct SortLineKey {
    tenant_id: u32,
    status_key: u64,
    year_rev: u32,
    ext_id: u64,
    start: usize,
    end: usize,
}

#[derive(Deserialize)]
struct SortKeyBorrowed<'a> {
    id: u64,
    #[serde(default)]
    tenant_id: u32,
    #[serde(default)]
    status: Cow<'a, str>,
    #[serde(default)]
    year: u32,
}

#[inline]
fn pack_status_key(s: &str) -> u64 {
    let b = s.as_bytes();
    if b.len() <= 8 {
        let mut buf = [0u8; 8];
        buf[..b.len()].copy_from_slice(b);
        u64::from_be_bytes(buf)
    } else {
        FxBuildHasher.hash_one(b) | 1
    }
}

fn extract_sort_keys_slice(data: &[u8], start: usize, end: usize) -> io::Result<Vec<SortLineKey>> {
    let mut keys = Vec::with_capacity(((end - start) / 420).max(64));
    let mut pos = start;
    while pos < end {
        let line_end = match data[pos..end].iter().position(|&b| b == b'\n') {
            Some(off) => pos + off,
            None => end,
        };
        let line = &data[pos..line_end];
        let next_pos = if line_end < end { line_end + 1 } else { end };
        if !line.is_empty() && !line.iter().all(|&b| b <= b' ') {
            let sk: SortKeyBorrowed<'_> = serde_json::from_slice(line).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "invalid JSONL document (expected numeric `id` and string fields): {e}"
                    ),
                )
            })?;
            keys.push(SortLineKey {
                tenant_id: sk.tenant_id,
                status_key: pack_status_key(sk.status.as_ref()),
                year_rev: u32::MAX - sk.year,
                ext_id: sk.id,
                start: pos,
                end: line_end,
            });
        }
        pos = next_pos;
    }
    Ok(keys)
}

fn partition_sorted_keys(
    keys: &[SortLineKey],
    threads: usize,
    align: usize,
) -> Vec<(usize, usize)> {
    let total = keys.len();
    if total == 0 {
        return Vec::new();
    }
    let n = threads.max(1);
    let raw_per = total.div_ceil(n);
    let per = raw_per.div_ceil(align) * align;
    let mut out = Vec::with_capacity(n);
    let mut s = 0usize;
    while s < total {
        let e = (s + per).min(total);
        out.push((s, e));
        s = e;
    }
    out
}

fn process_chunk_sorted_lines(
    data: &[u8],
    keys: &[SortLineKey],
    schema: &IndexSchema,
    docstore_cdict: Option<&EncoderDictionary<'static>>,
) -> io::Result<ChunkOutput> {
    process_chunk_line_iter(
        keys.len(),
        keys.iter().map(|k| &data[k.start..k.end]),
        schema,
        docstore_cdict,
    )
}

fn process_chunk_jsonl(
    bytes: &[u8],
    schema: &IndexSchema,
    docstore_cdict: Option<&EncoderDictionary<'static>>,
) -> io::Result<ChunkOutput> {
    let est_docs = (bytes.len() / 420).max(64);
    let iter = bytes
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty() && !line.iter().all(|&b| b <= b' '));
    process_chunk_line_iter(est_docs, iter, schema, docstore_cdict)
}

fn process_chunk_line_iter<'a, I>(
    est_docs: usize,
    lines: I,
    schema: &IndexSchema,
    docstore_cdict: Option<&EncoderDictionary<'static>>,
) -> io::Result<ChunkOutput>
where
    I: Iterator<Item = &'a [u8]>,
{
    let analyzer = Analyzer::new(schema.stemmer);
    let est_docs = est_docs.max(64);
    let mut doc_ids = Vec::with_capacity(est_docs);
    let mut dl_title = Vec::with_capacity(est_docs);
    let mut dl_code = Vec::with_capacity(est_docs);
    let mut dl_body = Vec::with_capacity(est_docs);

    let mut cctx = new_docstore_cctx();
    let mut docstore_bytes = Vec::with_capacity(est_docs * 32);
    let mut docstore_blocks: Vec<(u64, u32)> =
        Vec::with_capacity(est_docs / DOC_STORE_BLOCK_SIZE + 1);
    let mut raw_block_buf = Vec::with_capacity(DOC_STORE_BLOCK_SIZE * 512);
    let mut comp_scratch = Vec::with_capacity(DOC_STORE_BLOCK_SIZE * 512);
    let mut batch: Vec<DocInputBorrowed<'_>> = Vec::with_capacity(DOC_STORE_BLOCK_SIZE);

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

    // Packed u64 sort key: `(tid << 32) | ep` for single-register sort comparisons.
    let mut doc_term_entries: Vec<u64> = Vec::with_capacity(128);

    for line in lines {
        let doc: DocInputBorrowed<'_> = serde_json::from_slice(line).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid JSONL document (expected numeric `id` and string fields): {e}"),
            )
        })?;

        let local_doc = doc_ids.len() as u32;
        doc_ids.push(doc.id);
        tenants.entry(doc.tenant_id).or_default().push(local_doc);
        if !doc.status.is_empty() {
            if let Some(v) = statuses.get_mut(doc.status.as_ref()) {
                v.push(local_doc);
            } else {
                statuses.insert(doc.status.as_ref().to_owned(), vec![local_doc]);
            }
        }
        if !doc.category.is_empty() {
            if let Some(v) = categories.get_mut(doc.category.as_ref()) {
                v.push(local_doc);
            } else {
                categories.insert(doc.category.as_ref().to_owned(), vec![local_doc]);
            }
        }
        years.entry(doc.year).or_default().push(local_doc);

        doc_term_entries.clear();
        let mut field_lens = [0u16; 3];

        for (field_idx, (text, in_tc)) in
            [(doc.title.as_ref(), true), (doc.code.as_ref(), true), (doc.body.as_ref(), false)]
                .into_iter()
                .enumerate()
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
                let ep = (p << 2) | (field_idx as u32);
                doc_term_entries.push((u64::from(tid) << 32) | u64::from(ep));
            });
        }

        dl_title.push(field_lens[0]);
        dl_code.push(field_lens[1]);
        dl_body.push(field_lens[2]);

        doc_term_entries.sort_unstable();
        let mut idx = 0usize;
        let n_ent = doc_term_entries.len();
        while idx < n_ent {
            let tid = (doc_term_entries[idx] >> 32) as u32;
            let pos_start = pos_arena.len() as u32;
            let mut tf_title = 0u8;
            let mut tf_code = 0u8;
            while idx < n_ent && (doc_term_entries[idx] >> 32) as u32 == tid {
                let ep = doc_term_entries[idx] as u32;
                match ep & 3 {
                    0 => tf_title = tf_title.saturating_add(1),
                    1 => tf_code = tf_code.saturating_add(1),
                    _ => {}
                }
                pos_arena.push(ep);
                idx += 1;
            }
            let pos_len = (pos_arena.len() as u32 - pos_start).min(u32::from(u16::MAX)) as u16;
            postings[tid as usize].push(ChunkPosting {
                local_doc,
                pos_start,
                pos_len,
                tf_title,
                tf_code,
            });
        }

        batch.push(doc);
        if batch.len() == DOC_STORE_BLOCK_SIZE {
            let off = docstore_bytes.len() as u64;
            encode_doc_block_borrowed_into(
                &mut cctx,
                docstore_cdict,
                &batch,
                &mut raw_block_buf,
                &mut comp_scratch,
                &mut docstore_bytes,
            );
            docstore_blocks.push((off, (docstore_bytes.len() as u64 - off) as u32));
            batch.clear();
        }
    }

    let tail_docs: Vec<DocInput> = batch.into_iter().map(DocInputBorrowed::into_owned).collect();

    Ok(ChunkOutput {
        doc_ids,
        dl_title,
        dl_code,
        dl_body,
        docstore_bytes,
        docstore_blocks,
        tail_docs,
        local_terms,
        postings,
        pos_arena,
        surfaces: surface_cache,
        tenants,
        statuses,
        categories,
        years,
    })
}

/// Trains a 32 KiB docstore Zstd dictionary using up to 96 blocks strided evenly across the file.
fn train_docstore_dict_from_jsonl(data: &[u8]) -> Vec<u8> {
    const TARGET_SAMPLES: usize = 96;
    let mut samples: Vec<Vec<u8>> = Vec::with_capacity(TARGET_SAMPLES);
    let len = data.len();
    if len == 0 {
        return Vec::new();
    }
    let stride = (len / TARGET_SAMPLES).max(1);
    let mut raw_buf = Vec::with_capacity(DOC_STORE_BLOCK_SIZE * 512);
    let mut batch: Vec<DocInputBorrowed<'_>> = Vec::with_capacity(DOC_STORE_BLOCK_SIZE);

    let mut next_anchor = 0usize;
    while next_anchor < len && samples.len() < TARGET_SAMPLES {
        let mut pos = next_anchor;
        if pos > 0 {
            if let Some(off) = data[pos..].iter().position(|&b| b == b'\n') {
                pos += off + 1;
            } else {
                pos = len;
            }
        }
        batch.clear();
        while pos < len && batch.len() < DOC_STORE_BLOCK_SIZE {
            let end = match data[pos..].iter().position(|&b| b == b'\n') {
                Some(off) => pos + off,
                None => len,
            };
            let line = &data[pos..end];
            pos = if end < len { end + 1 } else { len };
            if line.is_empty() {
                continue;
            }
            if let Ok(doc) = serde_json::from_slice::<DocInputBorrowed<'_>>(line) {
                batch.push(doc);
            }
        }
        if batch.len() == DOC_STORE_BLOCK_SIZE {
            pack_doc_block_borrowed(&batch, &mut raw_buf);
            samples.push(raw_buf.clone());
        }
        next_anchor = (next_anchor + stride).max(pos);
    }
    if samples.len() < 8 {
        return Vec::new();
    }
    zstd::dict::from_samples(&samples, 32 * 1024).unwrap_or_default()
}

/// Packs a docstore block column-wise (omitting redundant `u64 id` stored in `docids.bin`) with an
/// O(1) `bodies_offset` jump header at bytes `1..5` so snippet extraction skips metadata completely.
fn pack_doc_block_borrowed(slice: &[DocInputBorrowed<'_>], raw: &mut Vec<u8>) {
    raw.clear();
    let cnt = slice.len();
    debug_assert!(cnt <= 127);
    raw.push(0x80 | (cnt as u8));
    raw.extend_from_slice(&0u32.to_le_bytes()); // bodies_offset placeholder
    for d in slice {
        write_varint(d.tenant_id, raw);
    }
    for d in slice {
        write_varint(d.year, raw);
    }
    for d in slice {
        let s = d.category.as_bytes();
        write_varint(s.len() as u32, raw);
        raw.extend_from_slice(s);
    }
    for d in slice {
        let s = d.status.as_bytes();
        write_varint(s.len() as u32, raw);
        raw.extend_from_slice(s);
    }
    for d in slice {
        let s = d.title.as_bytes();
        write_varint(s.len() as u32, raw);
        raw.extend_from_slice(s);
    }
    for d in slice {
        let s = d.code.as_bytes();
        write_varint(s.len() as u32, raw);
        raw.extend_from_slice(s);
    }
    let bodies_off = raw.len() as u32;
    raw[1..5].copy_from_slice(&bodies_off.to_le_bytes());
    for d in slice {
        let s = d.body.as_bytes();
        write_varint(s.len() as u32, raw);
        raw.extend_from_slice(s);
    }
}

fn compress_raw_block_into(
    cctx: &mut zstd::zstd_safe::CCtx<'static>,
    cdict: Option<&EncoderDictionary<'static>>,
    raw: &[u8],
    comp_scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    let bound = zstd::zstd_safe::compress_bound(raw.len());
    comp_scratch.clear();
    comp_scratch.reserve(bound);
    let res = match cdict {
        Some(cd) => cctx.compress_using_cdict(comp_scratch, raw, cd.as_cdict()),
        None => cctx.compress2(comp_scratch, raw),
    };
    if res.is_ok() {
        out.extend_from_slice(comp_scratch);
        return;
    }
    let fallback = zstd::encode_all(raw, 3).unwrap();
    out.extend_from_slice(&fallback);
}

fn encode_doc_block_borrowed_into(
    cctx: &mut zstd::zstd_safe::CCtx<'static>,
    cdict: Option<&EncoderDictionary<'static>>,
    slice: &[DocInputBorrowed<'_>],
    raw_buf: &mut Vec<u8>,
    comp_scratch: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    pack_doc_block_borrowed(slice, raw_buf);
    compress_raw_block_into(cctx, cdict, raw_buf, comp_scratch, out);
}

fn read_col_strings(raw: &[u8], c: &mut usize, count: usize) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if *c >= raw.len() {
            return None;
        }
        let slen = read_varint(raw, c) as usize;
        let bytes = raw.get(*c..*c + slen)?;
        *c += slen;
        out.push(String::from_utf8_lossy(bytes).into_owned());
    }
    Some(out)
}

fn decode_all_docs_from_raw(raw: &[u8], base_doc: u32, seg: &MmapSegment) -> Option<Vec<DocInput>> {
    if raw.len() < 5 || (raw[0] & 0x80) == 0 {
        return None;
    }
    let count = (raw[0] & 0x7f) as usize;
    let mut c = 5usize;
    let mut tenants = Vec::with_capacity(count);
    for _ in 0..count {
        tenants.push(read_varint(raw, &mut c));
    }
    let mut years = Vec::with_capacity(count);
    for _ in 0..count {
        years.push(read_varint(raw, &mut c));
    }
    let categories = read_col_strings(raw, &mut c, count)?;
    let statuses = read_col_strings(raw, &mut c, count)?;
    let titles = read_col_strings(raw, &mut c, count)?;
    let codes = read_col_strings(raw, &mut c, count)?;
    let bodies = read_col_strings(raw, &mut c, count)?;

    let mut out = Vec::with_capacity(count);
    for ((((category, status), title), code), (i, body)) in categories
        .into_iter()
        .zip(statuses)
        .zip(titles)
        .zip(codes)
        .zip(bodies.into_iter().enumerate())
    {
        out.push(DocInput {
            id: seg.external_id(base_doc + i as u32),
            tenant_id: tenants[i],
            category,
            status,
            year: years[i],
            code,
            title,
            body,
        });
    }
    Some(out)
}

/// Zero-allocation O(1) column-jump lookup for one document's `body` inside a decompressed block.
fn borrow_body_from_raw(raw: &[u8], target_idx: usize) -> Option<&str> {
    if raw.len() < 5 || (raw[0] & 0x80) == 0 {
        return None;
    }
    let count = (raw[0] & 0x7f) as usize;
    if target_idx >= count {
        return None;
    }
    let mut c = u32::from_le_bytes(raw[1..5].try_into().ok()?) as usize;
    for i in 0..=target_idx {
        if c >= raw.len() {
            return None;
        }
        let blen = read_varint(raw, &mut c) as usize;
        if i == target_idx {
            return std::str::from_utf8(raw.get(c..c + blen)?).ok();
        }
        c += blen;
    }
    None
}

fn write_docstore_index(path: &Path, blocks: &[(u64, u32)]) -> io::Result<()> {
    let end_off = blocks.last().map_or(0u64, |&(off, len)| off + u64::from(len));
    if u32::try_from(end_off).is_ok() {
        let mut out = Vec::with_capacity(8 + (blocks.len() + 1) * 4);
        out.extend_from_slice(&DOCSTORE_IDX_V2_MAGIC.to_le_bytes());
        out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
        for &(off, _) in blocks {
            out.extend_from_slice(&(off as u32).to_le_bytes());
        }
        out.extend_from_slice(&(end_off as u32).to_le_bytes());
        return fs::write(path, &out);
    }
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
    let first = u32::from_le_bytes(raw[0..4].try_into().unwrap());
    if first == DOCSTORE_IDX_V2_MAGIC && raw.len() >= 8 {
        let n = u32::from_le_bytes(raw[4..8].try_into().unwrap()) as usize;
        let mut out = Vec::with_capacity(n);
        let mut prev = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        for i in 0..n {
            let p = 12 + i * 4;
            let next = u32::from_le_bytes(raw[p..p + 4].try_into().unwrap());
            out.push((u64::from(prev), next - prev));
            prev = next;
        }
        return Ok(out);
    }
    let n = first as usize;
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

const ROARING_ZSTD_MAGIC: u32 = 0x5452_4232; // "TRB2"

fn write_roaring_binary(
    path: &Path,
    tenants: &mut FxHashMap<u32, RoaringBitmap>,
    statuses: &mut FxHashMap<String, RoaringBitmap>,
    categories: &mut FxHashMap<String, RoaringBitmap>,
    years: &mut FxHashMap<u32, RoaringBitmap>,
) -> io::Result<()> {
    let mut raw = Vec::with_capacity(64 * 1024);
    write_roaring_map(&mut raw, tenants)?;
    write_roaring_map(&mut raw, statuses)?;
    write_roaring_map(&mut raw, categories)?;
    write_roaring_map(&mut raw, years)?;
    let comp = zstd::encode_all(raw.as_slice(), 3)?;
    let mut out = Vec::with_capacity(4 + comp.len());
    out.extend_from_slice(&ROARING_ZSTD_MAGIC.to_le_bytes());
    out.extend_from_slice(&comp);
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
    let file_bytes = fs::read(path)?;
    let raw = if file_bytes.len() >= 4
        && u32::from_le_bytes(file_bytes[0..4].try_into().unwrap()) == ROARING_ZSTD_MAGIC
    {
        zstd::decode_all(&file_bytes[4..])?
    } else {
        file_bytes
    };
    let mut c = 0usize;
    let tenants = read_roaring_map(&raw, &mut c)?;
    let statuses = read_roaring_map(&raw, &mut c)?;
    let categories = read_roaring_map(&raw, &mut c)?;
    let years = read_roaring_map(&raw, &mut c)?;
    Ok((tenants, statuses, categories, years))
}

/// Immutable memory-mapped TalonSearch segment (Segment Format v2.1).
pub struct MmapSegment {
    pub meta: SegmentMeta,
    pub postings_mmap: Mmap,
    pub positions_mmap: Mmap,
    pub docstore_mmap: Mmap,
    pub docids_mmap: Mmap,
    docids_num_blocks: usize,
    docids_payload_start: usize,
    docids_monotonic: bool,
    pub min_ext_id: u64,
    pub max_ext_id: u64,
    pub dict: TermDict,
    infix_file: File,
    infix_lazy: OnceLock<InfixDict>,
    pub tenants: FxHashMap<u32, RoaringBitmap>,
    pub statuses: FxHashMap<String, RoaringBitmap>,
    pub categories: FxHashMap<String, RoaringBitmap>,
    pub years: FxHashMap<u32, RoaringBitmap>,
    pub years_sorted: Vec<u32>,
    pub years_ge: Vec<RoaringBitmap>,
    pub years_le: Vec<RoaringBitmap>,
    pub docstore_blocks: Vec<(u64, u32)>,
    pub docstore_ddict: Option<DecoderDictionary<'static>>,
    filter_cache: Mutex<Vec<(FilterSpec, CachedFilter)>>,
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

        if docids_mmap.len() < DOCID_FILE_HDR
            || u32::from_le_bytes(docids_mmap[0..4].try_into().unwrap()) != DOCID_MAGIC
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad docids.bin magic"));
        }
        let docids_num_blocks = u32::from_le_bytes(docids_mmap[8..12].try_into().unwrap()) as usize;
        let docids_payload_start = DOCID_FILE_HDR + docids_num_blocks * DOCID_HDR_BYTES;
        let min_ext_id = u64::from_le_bytes(docids_mmap[12..20].try_into().unwrap());
        let max_ext_id = u64::from_le_bytes(docids_mmap[20..28].try_into().unwrap());
        let docids_monotonic = docids_mmap[28] != 0;

        let dict = TermDict::deserialize_zstd(&fs::read(index_dir.join("dict.zst"))?)?;
        // Keep an open fd to `infix.zst` so live readers survive compaction unlinking the old dir.
        let infix_file = File::open(index_dir.join("infix.zst"))?;
        let (tenants, statuses, categories, years) =
            read_roaring_binary(&index_dir.join("roaring.bin"))?;

        // Precompute O(1) prefix/suffix Roaring bitmaps for small year cardinality (`<= 32` years).
        let (years_sorted, years_ge, years_le) = if years.len() <= 32 && !years.is_empty() {
            let mut ys: Vec<u32> = years.keys().copied().collect();
            ys.sort_unstable();
            let mut le = Vec::with_capacity(ys.len());
            let mut acc_le = RoaringBitmap::new();
            for &y in &ys {
                acc_le |= &years[&y];
                le.push(acc_le.clone());
            }
            let mut ge = vec![RoaringBitmap::new(); ys.len()];
            let mut acc_ge = RoaringBitmap::new();
            for i in (0..ys.len()).rev() {
                acc_ge |= &years[&ys[i]];
                ge[i].clone_from(&acc_ge);
            }
            (ys, ge, le)
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };

        let docstore_blocks = read_docstore_index(&index_dir.join("docstore.idx"))?;
        let docstore_dict_bytes = fs::read(index_dir.join("docstore.dict")).unwrap_or_default();
        let docstore_ddict = (!docstore_dict_bytes.is_empty())
            .then(|| DecoderDictionary::copy(&docstore_dict_bytes));

        Ok(Self {
            meta,
            postings_mmap,
            positions_mmap,
            docstore_mmap,
            docids_mmap,
            docids_num_blocks,
            docids_payload_start,
            docids_monotonic,
            min_ext_id,
            max_ext_id,
            dict,
            infix_file,
            infix_lazy: OnceLock::new(),
            tenants,
            statuses,
            categories,
            years,
            years_sorted,
            years_ge,
            years_le,
            docstore_blocks,
            docstore_ddict,
            filter_cache: Mutex::new(Vec::with_capacity(FILTER_CACHE_CAP)),
        })
    }

    /// Looks up a previously resolved filter bitmap + optional contiguous `[lo, hi]` docID span.
    #[inline]
    pub fn get_cached_filter(&self, filter: &FilterSpec) -> Option<CachedFilter> {
        let guard = self.filter_cache.lock();
        guard.iter().find(|(k, _)| k == filter).map(|(_, (bm, r))| (Arc::clone(bm), *r))
    }

    /// Inserts a resolved filter bitmap into this segment's bounded cache (dropped on compaction).
    pub fn put_cached_filter(
        &self,
        filter: FilterSpec,
        bm: Arc<RoaringBitmap>,
        range: Option<(u32, u32)>,
    ) {
        let mut guard = self.filter_cache.lock();
        if guard.iter().any(|(k, _)| k == &filter) {
            return;
        }
        if guard.len() >= FILTER_CACHE_CAP {
            guard.remove(0);
        }
        guard.push((filter, (bm, range)));
    }

    #[inline]
    pub fn may_contain_ext_id(&self, id: u64) -> bool {
        self.meta.doc_count > 0 && id >= self.min_ext_id && id <= self.max_ext_id
    }

    /// Lazily loads `infix.zst` (surfaces + n-gram table) on first infix/fuzzy query via open fd.
    #[inline]
    pub fn infix(&self) -> &InfixDict {
        self.infix_lazy.get_or_init(|| {
            let mut raw = Vec::new();
            let ok = self
                .infix_file
                .try_clone()
                .and_then(|mut f| {
                    f.seek(SeekFrom::Start(0))?;
                    f.read_to_end(&mut raw)
                })
                .is_ok();
            if ok {
                InfixDict::deserialize_zstd(&raw).unwrap_or_else(|_| InfixDict::empty())
            } else {
                InfixDict::empty()
            }
        })
    }

    #[inline]
    pub fn external_id(&self, internal_doc: u32) -> u64 {
        let blk = (internal_doc as usize) / BLOCK_LEN;
        let slot = (internal_doc as usize) % BLOCK_LEN;
        let hoff = DOCID_FILE_HDR + blk * DOCID_HDR_BYTES;
        let base_id = u64::from_le_bytes(self.docids_mmap[hoff..hoff + 8].try_into().unwrap());
        let mode = self.docids_mmap[hoff + 24];
        if mode == DOCID_MODE_CONSECUTIVE {
            return base_id.wrapping_add(slot as u64);
        }
        let payload_off =
            u64::from_le_bytes(self.docids_mmap[hoff + 16..hoff + 24].try_into().unwrap()) as usize;
        let base = self.docids_payload_start + payload_off;
        if mode == DOCID_MODE_RAW_U64 {
            let p = base + slot * 8;
            return u64::from_le_bytes(self.docids_mmap[p..p + 8].try_into().unwrap());
        }
        let bits = self.docids_mmap[hoff + 25];
        let mut rel = [0u32; BLOCK_LEN];
        if mode == DOCID_MODE_DELTA_BP128 {
            BitPacker4x::new().decompress_sorted(0, &self.docids_mmap[base..], &mut rel, bits);
        } else {
            BitPacker4x::new().decompress(&self.docids_mmap[base..], &mut rel, bits);
        }
        base_id + u64::from(rel[slot])
    }

    fn find_in_docid_block(&self, blk: usize, ext_id: u64) -> Option<u32> {
        let hoff = DOCID_FILE_HDR + blk * DOCID_HDR_BYTES;
        let base_id = u64::from_le_bytes(self.docids_mmap[hoff..hoff + 8].try_into().unwrap());
        let max_id = u64::from_le_bytes(self.docids_mmap[hoff + 8..hoff + 16].try_into().unwrap());
        let mode = self.docids_mmap[hoff + 24];
        let cnt = usize::from(self.docids_mmap[hoff + 26]);
        if cnt == 0 || ext_id < base_id || ext_id > max_id {
            return None;
        }
        if mode == DOCID_MODE_CONSECUTIVE {
            return Some((blk * BLOCK_LEN) as u32 + (ext_id - base_id) as u32);
        }
        let payload_off =
            u64::from_le_bytes(self.docids_mmap[hoff + 16..hoff + 24].try_into().unwrap()) as usize;
        let base = self.docids_payload_start + payload_off;
        if mode == DOCID_MODE_RAW_U64 {
            for slot in 0..cnt {
                let p = base + slot * 8;
                if u64::from_le_bytes(self.docids_mmap[p..p + 8].try_into().unwrap()) == ext_id {
                    return Some((blk * BLOCK_LEN + slot) as u32);
                }
            }
            return None;
        }
        let bits = self.docids_mmap[hoff + 25];
        let mut rel = [0u32; BLOCK_LEN];
        let target_rel = (ext_id - base_id) as u32;
        if mode == DOCID_MODE_DELTA_BP128 {
            BitPacker4x::new().decompress_sorted(0, &self.docids_mmap[base..], &mut rel, bits);
            if let Ok(slot) = rel[..cnt].binary_search(&target_rel) {
                return Some((blk * BLOCK_LEN + slot) as u32);
            }
        } else {
            BitPacker4x::new().decompress(&self.docids_mmap[base..], &mut rel, bits);
            if let Some(slot) = rel[..cnt].iter().position(|&v| v == target_rel) {
                return Some((blk * BLOCK_LEN + slot) as u32);
            }
        }
        None
    }

    /// Resolves an external `u64` ID to its L1 internal doc ordinal in O(log N) when monotonic.
    pub fn find_internal_id_by_ext_id(&self, ext_id: u64) -> Option<u32> {
        if !self.may_contain_ext_id(ext_id) || self.docids_num_blocks == 0 {
            return None;
        }
        if self.docids_monotonic {
            let mut lo = 0usize;
            let mut hi = self.docids_num_blocks;
            while lo < hi {
                let mid = lo + ((hi - lo) >> 1);
                let hoff = DOCID_FILE_HDR + mid * DOCID_HDR_BYTES;
                let first_id =
                    u64::from_le_bytes(self.docids_mmap[hoff..hoff + 8].try_into().unwrap());
                if first_id <= ext_id {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if lo == 0 {
                return None;
            }
            return self.find_in_docid_block(lo - 1, ext_id);
        }
        for blk in 0..self.docids_num_blocks {
            if let Some(id) = self.find_in_docid_block(blk, ext_id) {
                return Some(id);
            }
        }
        None
    }

    /// Fetches a stored document in L1 by internal doc ordinal.
    pub fn get_doc_by_internal_id(&self, internal_doc: u32) -> Option<DocInput> {
        let doc_idx = internal_doc as usize;
        let block_idx = doc_idx / DOC_STORE_BLOCK_SIZE;
        let slot = doc_idx % DOC_STORE_BLOCK_SIZE;
        self.decode_stored_block(block_idx)?.into_iter().nth(slot)
    }

    /// Looks up a stored document in L1 by external `u64` ID via `docids.bin` block headers.
    pub fn get_doc_by_ext_id(&self, ext_id: u64) -> Option<DocInput> {
        let internal_doc = self.find_internal_id_by_ext_id(ext_id)?;
        self.get_doc_by_internal_id(internal_doc)
    }

    fn with_docstore_block_raw<R>(
        &self,
        block_idx: usize,
        f: impl FnOnce(&[u8]) -> Option<R>,
    ) -> Option<R> {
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
            f(&cache.raw)
        })
    }

    pub fn decode_stored_block(&self, block_idx: usize) -> Option<Vec<DocInput>> {
        let base_doc = (block_idx * DOC_STORE_BLOCK_SIZE) as u32;
        self.with_docstore_block_raw(block_idx, |raw| decode_all_docs_from_raw(raw, base_doc, self))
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
        self.with_docstore_block_raw(block_idx, |raw| {
            borrow_body_from_raw(raw, offset_in_block).map(f)
        })
    }
}
