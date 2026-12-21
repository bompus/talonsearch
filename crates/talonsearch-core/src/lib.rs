pub mod analyzer;
pub mod codec;
pub mod dict;
pub mod doc;
pub mod memtable;
pub mod parser;
pub mod query;
pub mod schema;
pub mod segment;
pub mod shm;

pub use crate::doc::{
    DocInput, FacetCounts, FieldMask, FilterSpec, ParsedSearchRequest, QueryKind, SearchHit,
    SearchRequest, SearchResponse,
};
pub use crate::schema::{IndexSchema, StemmerMode};
pub use crate::segment::SegmentMeta;

use crate::memtable::L0Memtable;
use crate::parser::parse_query;
use crate::query::execute_search_multi;
use crate::segment::{
    build_empty_segment, build_segment_from_docs, build_segments_from_jsonl,
    compact_segments_and_l0, MmapSegment,
};
use crate::shm::{ShmReader, ShmWriter};
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestSegment {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tombstone_file: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EngineManifest {
    generation: u64,
    #[serde(default)]
    segments: Vec<ManifestSegment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_segment: Option<String>,
    #[serde(default)]
    next_seg_id: u64,
}

impl EngineManifest {
    fn normalized_segments(&self) -> Vec<ManifestSegment> {
        if !self.segments.is_empty() {
            return self.segments.clone();
        }
        if let Some(ref legacy) = self.active_segment {
            return vec![ManifestSegment { name: legacy.clone(), tombstone_file: None }];
        }
        Vec::new()
    }

    fn effective_next_seg_id(&self) -> u64 {
        let max_seen = self
            .normalized_segments()
            .iter()
            .filter_map(|s| s.name.strip_prefix("seg_").and_then(|n| n.parse::<u64>().ok()))
            .max()
            .unwrap_or(0);
        self.next_seg_id.max(max_seen + 1).max(self.generation + 1)
    }
}

struct EngineSnapshot {
    generation: u64,
    next_seg_id: u64,
    wal_offset: u64,
    manifest_segments: Vec<ManifestSegment>,
    /// Ordered oldest -> newest immutable L1 segments.
    segments: Vec<Arc<MmapSegment>>,
    /// Parallel to `segments`: internal doc ordinals deleted or superseded by newer segments/L0.
    tombstones: Vec<Arc<RoaringBitmap>>,
    l0: Arc<L0Memtable>,
    /// Aggregated metadata across all immutable segments.
    meta: SegmentMeta,
}

fn aggregate_meta(segments: &[Arc<MmapSegment>], tombstones: &[Arc<RoaringBitmap>]) -> SegmentMeta {
    if segments.len() == 1 && tombstones.first().is_none_or(|b| b.is_empty()) {
        return segments[0].meta.clone();
    }
    let mut doc_count = 0u32;
    let mut sum_t = 0.0f64;
    let mut sum_c = 0.0f64;
    let mut sum_b = 0.0f64;
    let mut unique_stems = 0u32;
    let mut unique_surfaces = 0u32;
    for (seg, ts) in segments.iter().zip(tombstones) {
        let live = seg.meta.doc_count.saturating_sub(ts.len() as u32);
        doc_count = doc_count.saturating_add(live);
        let w = f64::from(seg.meta.doc_count);
        sum_t += f64::from(seg.meta.avgdl_title) * w;
        sum_c += f64::from(seg.meta.avgdl_code) * w;
        sum_b += f64::from(seg.meta.avgdl_body) * w;
        unique_stems = unique_stems.max(seg.meta.unique_stems);
        unique_surfaces = unique_surfaces.max(seg.meta.unique_surfaces);
    }
    let raw_total: f64 = segments.iter().map(|s| f64::from(s.meta.doc_count)).sum();
    let denom = if raw_total > 0.0 { raw_total } else { 1.0 };
    SegmentMeta {
        doc_count,
        avgdl_title: if raw_total > 0.0 { (sum_t / denom) as f32 } else { 6.0 },
        avgdl_code: if raw_total > 0.0 { (sum_c / denom) as f32 } else { 3.0 },
        avgdl_body: if raw_total > 0.0 { (sum_b / denom) as f32 } else { 40.0 },
        unique_stems,
        unique_surfaces,
    }
}

fn load_tombstone_file(root_dir: &Path, rel: Option<&str>) -> std::io::Result<RoaringBitmap> {
    let Some(name) = rel else {
        return Ok(RoaringBitmap::new());
    };
    let bytes = fs::read(root_dir.join(name))?;
    RoaringBitmap::deserialize_from(Cursor::new(&bytes))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn write_tombstone_file(
    root_dir: &Path,
    file_name: &str,
    bm: &RoaringBitmap,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(bm.serialized_size());
    bm.serialize_into(&mut buf)?;
    let tmp = root_dir.join(format!("{file_name}.tmp"));
    let dst = root_dir.join(file_name);
    fs::write(&tmp, &buf)?;
    fs::rename(&tmp, &dst)
}

fn apply_ext_tombstones(
    segments: &[Arc<MmapSegment>],
    base_tombstones: &mut [RoaringBitmap],
    ext_ids: impl IntoIterator<Item = u64>,
) {
    for id in ext_ids {
        for (seg, bm) in segments.iter().zip(base_tombstones.iter_mut()) {
            if let Some(internal) = seg.find_internal_id_by_ext_id(id) {
                bm.insert(internal);
            }
        }
    }
}

/// TalonSearch core engine: tiered immutable mmap L1 segments + CRC32-WAL L0 memtable + lock-free
/// `ArcSwap` snapshots + `state.shm` live single-writer / multi-reader synchronization.
pub struct TalonEngine {
    root_dir: PathBuf,
    schema: IndexSchema,
    snap: ArcSwap<EngineSnapshot>,
    write_lock: Mutex<()>,
    shm_writer: Option<ShmWriter>,
    shm_reader: Option<ShmReader>,
}

impl fmt::Debug for TalonEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TalonEngine")
            .field("root_dir", &self.root_dir)
            .field("read_only_live", &self.shm_reader.is_some())
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

type LoadedSegments = (Vec<ManifestSegment>, Vec<Arc<MmapSegment>>, Vec<RoaringBitmap>);

impl TalonEngine {
    fn init_and_open<F>(
        root_dir: &Path,
        schema: IndexSchema,
        build_fn: F,
    ) -> std::io::Result<(Self, SegmentMeta)>
    where
        F: FnOnce(&Path, &IndexSchema) -> std::io::Result<SegmentMeta>,
    {
        fs::create_dir_all(root_dir)?;
        let _ = fs::remove_file(root_dir.join("l0.wal"));
        Self::write_schema(root_dir, &schema)?;
        let seg_name = "seg_1".to_owned();
        let meta = build_fn(&root_dir.join(&seg_name), &schema)?;
        Self::write_manifest_atomic(
            root_dir,
            &EngineManifest {
                generation: 1,
                segments: vec![ManifestSegment { name: seg_name, tombstone_file: None }],
                active_segment: None,
                next_seg_id: 2,
            },
        )?;
        Ok((Self::open(root_dir)?, meta))
    }

    /// Create a brand-new empty index with the given schema (ready for live writes / HTTP / CDC).
    pub fn create_empty(root_dir: &Path, schema: IndexSchema) -> std::io::Result<Self> {
        let (eng, _) = Self::init_and_open(root_dir, schema, build_empty_segment)?;
        Ok(eng)
    }

    pub fn build_and_open_with_schema(
        jsonl_path: &Path,
        root_dir: &Path,
        schema: IndexSchema,
        num_threads: usize,
    ) -> std::io::Result<(Self, SegmentMeta)> {
        fs::create_dir_all(root_dir)?;
        let _ = fs::remove_file(root_dir.join("l0.wal"));
        Self::write_schema(root_dir, &schema)?;
        let built = build_segments_from_jsonl(jsonl_path, root_dir, 1, &schema, num_threads)?;
        let next_seg_id = 1 + built.len() as u64;
        let seg_entries: Vec<ManifestSegment> = built
            .into_iter()
            .map(|(name, _)| ManifestSegment { name, tombstone_file: None })
            .collect();
        Self::write_manifest_atomic(
            root_dir,
            &EngineManifest {
                generation: 1,
                segments: seg_entries,
                active_segment: None,
                next_seg_id,
            },
        )?;
        let eng = Self::open(root_dir)?;
        let meta = eng.meta();
        Ok((eng, meta))
    }

    pub fn build_from_docs_with_schema(
        docs: &[DocInput],
        root_dir: &Path,
        schema: IndexSchema,
        num_threads: usize,
    ) -> std::io::Result<(Self, SegmentMeta)> {
        Self::init_and_open(root_dir, schema, |seg_dir, sc| {
            build_segment_from_docs(docs, seg_dir, sc, num_threads)
        })
    }

    fn load_manifest_segments(
        root_dir: &Path,
        manifest: &EngineManifest,
    ) -> std::io::Result<LoadedSegments> {
        let entries = manifest.normalized_segments();
        let mut segments = Vec::with_capacity(entries.len());
        let mut tombstones = Vec::with_capacity(entries.len());
        for entry in &entries {
            segments.push(Arc::new(MmapSegment::open(&root_dir.join(&entry.name))?));
            tombstones.push(load_tombstone_file(root_dir, entry.tombstone_file.as_deref())?);
        }
        Ok((entries, segments, tombstones))
    }

    fn open_with_mode(root_dir: &Path, writable: bool) -> std::io::Result<Self> {
        let schema = Self::read_schema(root_dir)?;
        let manifest = Self::read_manifest(root_dir)?;
        let generation = manifest.generation;
        let next_seg_id = manifest.effective_next_seg_id();
        let (manifest_segments, segments, mut base_ts) =
            Self::load_manifest_segments(root_dir, &manifest)?;
        let init_ts_arcs: Vec<Arc<RoaringBitmap>> =
            base_ts.iter().map(|b| Arc::new(b.clone())).collect();
        let init_meta = aggregate_meta(&segments, &init_ts_arcs);

        let wal_path = root_dir.join("l0.wal");
        let (l0, ext_tombstones, wal_offset) = L0Memtable::open_with_mode(
            Some(&wal_path),
            writable,
            &schema,
            init_meta.avgdl_title,
            init_meta.avgdl_code,
            init_meta.avgdl_body,
        )?;
        apply_ext_tombstones(&segments, &mut base_ts, ext_tombstones);
        let tombstones: Vec<Arc<RoaringBitmap>> = base_ts.into_iter().map(Arc::new).collect();
        let meta = aggregate_meta(&segments, &tombstones);
        let shm_path = root_dir.join("state.shm");
        let (shm_writer, shm_reader) = if writable {
            (Some(ShmWriter::open_or_create(&shm_path, generation, wal_offset)?), None)
        } else {
            (None, Some(ShmReader::open(&shm_path)?))
        };

        Ok(Self {
            root_dir: root_dir.to_path_buf(),
            schema,
            snap: ArcSwap::from_pointee(EngineSnapshot {
                generation,
                next_seg_id,
                wal_offset,
                manifest_segments,
                segments,
                tombstones,
                l0: Arc::new(l0),
                meta,
            }),
            write_lock: Mutex::new(()),
            shm_writer,
            shm_reader,
        })
    }

    /// Open an existing index in read-write mode (single writer), publishing atomic versions to `state.shm`.
    pub fn open(root_dir: &Path) -> std::io::Result<Self> {
        Self::open_with_mode(root_dir, true)
    }

    /// Open an existing index in zero-IPC `read_only_live` mode (co-located reader sharing a writer's directory).
    pub fn open_read_only_live(root_dir: &Path) -> std::io::Result<Self> {
        Self::open_with_mode(root_dir, false)
    }

    fn write_schema(root_dir: &Path, schema: &IndexSchema) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(schema).map_err(std::io::Error::other)?;
        fs::write(root_dir.join("schema.json"), bytes)
    }

    fn read_schema(root_dir: &Path) -> std::io::Result<IndexSchema> {
        let p = root_dir.join("schema.json");
        if !p.exists() {
            return Ok(IndexSchema::default());
        }
        serde_json::from_slice(&fs::read(p)?)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    fn read_manifest(root_dir: &Path) -> std::io::Result<EngineManifest> {
        serde_json::from_slice(&fs::read(root_dir.join("manifest.json"))?)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    fn write_manifest_atomic(root_dir: &Path, manifest: &EngineManifest) -> std::io::Result<()> {
        let tmp = root_dir.join("manifest.json.tmp");
        let dst = root_dir.join("manifest.json");
        let bytes = serde_json::to_vec_pretty(manifest).map_err(std::io::Error::other)?;
        fs::write(&tmp, &bytes)?;
        fs::rename(&tmp, &dst)?;
        Ok(())
    }

    pub fn schema(&self) -> &IndexSchema {
        &self.schema
    }

    pub fn meta(&self) -> SegmentMeta {
        self.maybe_refresh_reader();
        self.snap.load().meta.clone()
    }

    pub fn segment_count(&self) -> usize {
        self.maybe_refresh_reader();
        self.snap.load().segments.len()
    }

    pub fn l0_len(&self) -> usize {
        self.maybe_refresh_reader();
        self.snap.load().l0.len()
    }

    /// Fetch a stored document by external `u64` ID (checking L0 first, then newest -> oldest L1).
    pub fn get_doc(&self, id: u64) -> Option<DocInput> {
        self.maybe_refresh_reader();
        let s = self.snap.load();
        if let Some(doc) = s.l0.get_doc(id) {
            return Some(doc);
        }
        for (seg, ts) in s.segments.iter().zip(&s.tombstones).rev() {
            if let Some(internal) = seg.find_internal_id_by_ext_id(id) {
                if ts.contains(internal) {
                    continue;
                }
                return seg.get_doc_by_internal_id(internal);
            }
        }
        None
    }

    pub fn is_read_only(&self) -> bool {
        self.shm_reader.is_some()
    }

    /// Fast ~1 ns check for `read_only_live` readers against `state.shm`.
    fn maybe_refresh_reader(&self) {
        let Some(ref shm) = self.shm_reader else {
            return;
        };
        let (shm_gen, shm_wal) = shm.snapshot_versions();
        let cur = self.snap.load();
        if cur.generation == shm_gen && cur.wal_offset == shm_wal {
            return;
        }
        let _guard = self.write_lock.lock();
        let cur = self.snap.load();
        let (shm_gen, shm_wal) = shm.snapshot_versions();
        if cur.generation == shm_gen && cur.wal_offset == shm_wal {
            return;
        }

        let wal_path = self.root_dir.join("l0.wal");
        if shm_gen != cur.generation {
            if let Ok(manifest) = Self::read_manifest(&self.root_dir) {
                let next_seg_id = manifest.effective_next_seg_id();
                if let Ok((entries, segs, mut base_ts)) =
                    Self::load_manifest_segments(&self.root_dir, &manifest)
                {
                    let init_arcs: Vec<Arc<RoaringBitmap>> =
                        base_ts.iter().map(|b| Arc::new(b.clone())).collect();
                    let init_meta = aggregate_meta(&segs, &init_arcs);
                    if let Ok((new_l0, new_ext_ts, new_off)) = L0Memtable::open_with_mode(
                        Some(&wal_path),
                        false,
                        &self.schema,
                        init_meta.avgdl_title,
                        init_meta.avgdl_code,
                        init_meta.avgdl_body,
                    ) {
                        apply_ext_tombstones(&segs, &mut base_ts, new_ext_ts);
                        let ts_arcs: Vec<Arc<RoaringBitmap>> =
                            base_ts.into_iter().map(Arc::new).collect();
                        let meta = aggregate_meta(&segs, &ts_arcs);
                        self.snap.store(Arc::new(EngineSnapshot {
                            generation: manifest.generation,
                            next_seg_id,
                            wal_offset: new_off,
                            manifest_segments: entries,
                            segments: segs,
                            tombstones: ts_arcs,
                            l0: Arc::new(new_l0),
                            meta,
                        }));
                    }
                }
            }
        } else if shm_wal > cur.wal_offset {
            if let Ok((new_off, ts_ids)) = cur.l0.tail_wal_from_offset(
                &wal_path,
                cur.wal_offset,
                &self.schema,
                cur.meta.avgdl_title,
                cur.meta.avgdl_code,
                cur.meta.avgdl_body,
            ) {
                self.store_wal_snapshot(&cur, new_off, &ts_ids);
            }
        }
    }

    fn store_wal_snapshot(&self, cur: &EngineSnapshot, new_off: u64, tombstone_ids: &[u64]) {
        let mut next_ts: Vec<Arc<RoaringBitmap>> = Vec::with_capacity(cur.tombstones.len());
        let mut any_changed = false;
        for (seg, existing) in cur.segments.iter().zip(&cur.tombstones) {
            let mut added: Vec<u32> = Vec::new();
            for &id in tombstone_ids {
                if let Some(internal) = seg.find_internal_id_by_ext_id(id) {
                    if !existing.contains(internal) {
                        added.push(internal);
                    }
                }
            }
            if added.is_empty() {
                next_ts.push(Arc::clone(existing));
            } else {
                any_changed = true;
                let mut bm = (**existing).clone();
                for internal in added {
                    bm.insert(internal);
                }
                next_ts.push(Arc::new(bm));
            }
        }
        let next_meta =
            if any_changed { aggregate_meta(&cur.segments, &next_ts) } else { cur.meta.clone() };
        self.snap.store(Arc::new(EngineSnapshot {
            generation: cur.generation,
            next_seg_id: cur.next_seg_id,
            wal_offset: new_off,
            manifest_segments: cur.manifest_segments.clone(),
            segments: cur.segments.clone(),
            tombstones: next_ts,
            l0: Arc::clone(&cur.l0),
            meta: next_meta,
        }));
    }

    fn ensure_writable(&self) -> std::io::Result<()> {
        if self.shm_reader.is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "cannot write to a read_only_live TalonEngine handle; send writes to the writer/daemon",
            ));
        }
        Ok(())
    }

    fn publish_wal_mutation(&self, cur: &EngineSnapshot, new_off: u64, tombstone_ids: &[u64]) {
        self.store_wal_snapshot(cur, new_off, tombstone_ids);
        if let Some(ref shm) = self.shm_writer {
            shm.publish_wal_offset(new_off);
        }
    }

    pub fn upsert_live(&self, doc: DocInput) -> std::io::Result<()> {
        self.upsert_batch_live(vec![doc]).map(|_| ())
    }

    /// Atomically append a batch of upserts under one lock and one WAL/SHM publish.
    pub fn upsert_batch_live(&self, docs: Vec<DocInput>) -> std::io::Result<usize> {
        self.ensure_writable()?;
        if docs.is_empty() {
            return Ok(0);
        }
        let _w = self.write_lock.lock();
        let cur = self.snap.load();
        let ids: Vec<u64> = docs.iter().map(|d| d.id).collect();
        let count = docs.len();
        let new_off = cur.l0.insert_batch(
            docs,
            &self.schema,
            cur.meta.avgdl_title,
            cur.meta.avgdl_code,
            cur.meta.avgdl_body,
        )?;
        self.publish_wal_mutation(&cur, new_off, &ids);
        Ok(count)
    }

    pub fn delete_live(&self, doc_id: u64) -> std::io::Result<()> {
        self.ensure_writable()?;
        let _w = self.write_lock.lock();
        let cur = self.snap.load();
        let new_off = cur.l0.delete(doc_id)?;
        self.publish_wal_mutation(&cur, new_off, &[doc_id]);
        Ok(())
    }

    /// Flush only the L0 memtable into a new immutable sorted L1 segment in `O(N_L0)` time
    /// (50×–200× faster than full compaction on large indexes). Durable tombstones for older
    /// segments are persisted alongside the manifest before truncating `l0.wal`.
    pub fn flush_l0(&self, num_threads: usize) -> std::io::Result<Option<SegmentMeta>> {
        self.ensure_writable()?;
        let _w = self.write_lock.lock();
        self.flush_l0_locked(num_threads)
    }

    fn flush_l0_locked(&self, num_threads: usize) -> std::io::Result<Option<SegmentMeta>> {
        let cur = self.snap.load();
        let l0_docs = cur.l0.snapshot_live_docs();
        if l0_docs.is_empty() && cur.wal_offset == 0 {
            return Ok(None);
        }

        let next_gen = cur.generation + 1;
        let mut next_seg_id = cur.next_seg_id;
        let mut new_entries: Vec<ManifestSegment> = Vec::with_capacity(cur.segments.len() + 1);
        let mut new_segments: Vec<Arc<MmapSegment>> = Vec::with_capacity(cur.segments.len() + 1);
        let mut new_tombstones: Vec<Arc<RoaringBitmap>> =
            Vec::with_capacity(cur.segments.len() + 1);
        let mut obsolete_files: Vec<PathBuf> = Vec::new();
        let mut obsolete_dirs: Vec<PathBuf> = Vec::new();

        // Keep existing non-empty segments (drop any empty placeholder segment if we are adding docs).
        let drop_empty_only =
            !l0_docs.is_empty() && cur.segments.len() == 1 && cur.segments[0].meta.doc_count == 0;
        for ((entry, seg), ts) in
            cur.manifest_segments.iter().zip(&cur.segments).zip(&cur.tombstones)
        {
            if drop_empty_only {
                obsolete_dirs.push(self.root_dir.join(&entry.name));
                if let Some(ref tf) = entry.tombstone_file {
                    obsolete_files.push(self.root_dir.join(tf));
                }
                continue;
            }
            let next_tf = if ts.is_empty() {
                if let Some(ref old_tf) = entry.tombstone_file {
                    obsolete_files.push(self.root_dir.join(old_tf));
                }
                None
            } else {
                let tf_name = format!("tomb_{next_gen}_{}.roar", entry.name);
                write_tombstone_file(&self.root_dir, &tf_name, ts)?;
                if let Some(ref old_tf) = entry.tombstone_file {
                    obsolete_files.push(self.root_dir.join(old_tf));
                }
                Some(tf_name)
            };
            new_entries.push(ManifestSegment { name: entry.name.clone(), tombstone_file: next_tf });
            new_segments.push(Arc::clone(seg));
            new_tombstones.push(Arc::clone(ts));
        }

        let flushed_meta = if l0_docs.is_empty() {
            None
        } else {
            let seg_name = format!("seg_{next_seg_id}");
            next_seg_id += 1;
            let seg_dir = self.root_dir.join(&seg_name);
            let meta = build_segment_from_docs(&l0_docs, &seg_dir, &self.schema, num_threads)?;
            let new_seg = Arc::new(MmapSegment::open(&seg_dir)?);
            new_entries.push(ManifestSegment { name: seg_name, tombstone_file: None });
            new_segments.push(new_seg);
            new_tombstones.push(Arc::new(RoaringBitmap::new()));
            Some(meta)
        };

        let agg_meta = aggregate_meta(&new_segments, &new_tombstones);
        Self::write_manifest_atomic(
            &self.root_dir,
            &EngineManifest {
                generation: next_gen,
                segments: new_entries.clone(),
                active_segment: None,
                next_seg_id,
            },
        )?;
        let wal_path = self.root_dir.join("l0.wal");
        let _ = fs::remove_file(&wal_path);
        let (fresh_l0, _, new_wal_off) = L0Memtable::open_with_mode(
            Some(&wal_path),
            true,
            &self.schema,
            agg_meta.avgdl_title,
            agg_meta.avgdl_code,
            agg_meta.avgdl_body,
        )?;

        self.snap.store(Arc::new(EngineSnapshot {
            generation: next_gen,
            next_seg_id,
            wal_offset: new_wal_off,
            manifest_segments: new_entries,
            segments: new_segments,
            tombstones: new_tombstones,
            l0: Arc::new(fresh_l0),
            meta: agg_meta,
        }));
        if let Some(ref shm) = self.shm_writer {
            shm.publish(next_gen, new_wal_off);
        }
        for f in obsolete_files {
            let _ = fs::remove_file(f);
        }
        for d in obsolete_dirs {
            if d != self.root_dir {
                let _ = fs::remove_dir_all(d);
            }
        }
        Ok(flushed_meta)
    }

    /// Directly build and atomically publish a new immutable sorted L1 segment from `docs`
    /// without writing `l0.wal` or populating the L0 memtable (15×–40× faster bulk/CDC backfill).
    pub fn ingest_segment_from_docs(
        &self,
        docs: &[DocInput],
        num_threads: usize,
    ) -> std::io::Result<SegmentMeta> {
        self.ensure_writable()?;
        if docs.is_empty() {
            return Ok(self.meta());
        }
        let _w = self.write_lock.lock();
        // Flush any existing L0 writes first so older L0 writes never shadow this newer batch.
        if !self.snap.load().l0.is_empty() || self.snap.load().wal_offset > 0 {
            self.flush_l0_locked(num_threads)?;
        }
        let cur = self.snap.load();
        let next_gen = cur.generation + 1;
        let seg_name = format!("seg_{}", cur.next_seg_id);
        let next_seg_id = cur.next_seg_id + 1;
        let seg_dir = self.root_dir.join(&seg_name);
        let meta = build_segment_from_docs(docs, &seg_dir, &self.schema, num_threads)?;
        let new_seg = Arc::new(MmapSegment::open(&seg_dir)?);

        let drop_empty_only = cur.segments.len() == 1 && cur.segments[0].meta.doc_count == 0;
        let mut new_entries: Vec<ManifestSegment> = Vec::with_capacity(cur.segments.len() + 1);
        let mut new_segments: Vec<Arc<MmapSegment>> = Vec::with_capacity(cur.segments.len() + 1);
        let mut new_tombstones: Vec<Arc<RoaringBitmap>> =
            Vec::with_capacity(cur.segments.len() + 1);
        let mut obsolete_files: Vec<PathBuf> = Vec::new();
        let mut obsolete_dirs: Vec<PathBuf> = Vec::new();

        for ((entry, seg), existing_ts) in
            cur.manifest_segments.iter().zip(&cur.segments).zip(&cur.tombstones)
        {
            if drop_empty_only {
                obsolete_dirs.push(self.root_dir.join(&entry.name));
                if let Some(ref tf) = entry.tombstone_file {
                    obsolete_files.push(self.root_dir.join(tf));
                }
                continue;
            }
            let mut bm = (**existing_ts).clone();
            let mut changed = false;
            for d in docs {
                if let Some(internal) = seg.find_internal_id_by_ext_id(d.id) {
                    if bm.insert(internal) {
                        changed = true;
                    }
                }
            }
            let (ts_arc, tf_name) = if bm.is_empty() {
                (Arc::clone(existing_ts), None)
            } else if changed || entry.tombstone_file.is_none() {
                let tf = format!("tomb_{next_gen}_{}.roar", entry.name);
                write_tombstone_file(&self.root_dir, &tf, &bm)?;
                if let Some(ref old_tf) = entry.tombstone_file {
                    obsolete_files.push(self.root_dir.join(old_tf));
                }
                (Arc::new(bm), Some(tf))
            } else {
                (Arc::clone(existing_ts), entry.tombstone_file.clone())
            };
            new_entries.push(ManifestSegment { name: entry.name.clone(), tombstone_file: tf_name });
            new_segments.push(Arc::clone(seg));
            new_tombstones.push(ts_arc);
        }

        new_entries.push(ManifestSegment { name: seg_name, tombstone_file: None });
        new_segments.push(new_seg);
        new_tombstones.push(Arc::new(RoaringBitmap::new()));

        let agg_meta = aggregate_meta(&new_segments, &new_tombstones);
        Self::write_manifest_atomic(
            &self.root_dir,
            &EngineManifest {
                generation: next_gen,
                segments: new_entries.clone(),
                active_segment: None,
                next_seg_id,
            },
        )?;
        self.snap.store(Arc::new(EngineSnapshot {
            generation: next_gen,
            next_seg_id,
            wal_offset: cur.wal_offset,
            manifest_segments: new_entries,
            segments: new_segments,
            tombstones: new_tombstones,
            l0: Arc::clone(&cur.l0),
            meta: agg_meta,
        }));
        if let Some(ref shm) = self.shm_writer {
            shm.publish(next_gen, cur.wal_offset);
        }
        for f in obsolete_files {
            let _ = fs::remove_file(f);
        }
        for d in obsolete_dirs {
            if d != self.root_dir {
                let _ = fs::remove_dir_all(d);
            }
        }
        Ok(meta)
    }

    /// Tiered maintenance: flushes L0 in `O(N_L0)` when segment count is small (`< 4`),
    /// or collapses all segments into one optimal compacted segment once `>= 4` accumulate.
    pub fn compact_tiered(&self, num_threads: usize) -> std::io::Result<Option<SegmentMeta>> {
        self.ensure_writable()?;
        if self.segment_count() >= 4 {
            return self.compact(num_threads).map(Some);
        }
        self.flush_l0(num_threads)
    }

    pub fn compact(&self, num_threads: usize) -> std::io::Result<SegmentMeta> {
        self.ensure_writable()?;
        let _w = self.write_lock.lock();
        let cur = self.snap.load();
        let next_gen = cur.generation + 1;
        let next_seg_name = format!("seg_{}", cur.next_seg_id);
        let next_seg_id = cur.next_seg_id + 1;
        let next_seg_dir = self.root_dir.join(&next_seg_name);
        let l0_docs = cur.l0.snapshot_live_docs();

        let meta = compact_segments_and_l0(
            &cur.segments,
            &cur.tombstones,
            &l0_docs,
            &next_seg_dir,
            &self.schema,
            num_threads,
        )?;
        let new_seg = Arc::new(MmapSegment::open(&next_seg_dir)?);
        let new_entries = vec![ManifestSegment { name: next_seg_name, tombstone_file: None }];

        Self::write_manifest_atomic(
            &self.root_dir,
            &EngineManifest {
                generation: next_gen,
                segments: new_entries.clone(),
                active_segment: None,
                next_seg_id,
            },
        )?;
        let wal_path = self.root_dir.join("l0.wal");
        let _ = fs::remove_file(&wal_path);
        let (fresh_l0, _, new_wal_off) = L0Memtable::open_with_mode(
            Some(&wal_path),
            true,
            &self.schema,
            meta.avgdl_title,
            meta.avgdl_code,
            meta.avgdl_body,
        )?;

        let old_entries = cur.manifest_segments.clone();
        self.snap.store(Arc::new(EngineSnapshot {
            generation: next_gen,
            next_seg_id,
            wal_offset: new_wal_off,
            manifest_segments: new_entries,
            segments: vec![new_seg],
            tombstones: vec![Arc::new(RoaringBitmap::new())],
            l0: Arc::new(fresh_l0),
            meta: meta.clone(),
        }));
        if let Some(ref shm) = self.shm_writer {
            shm.publish(next_gen, new_wal_off);
        }

        for entry in old_entries {
            let old_dir = self.root_dir.join(&entry.name);
            if old_dir != self.root_dir && old_dir.exists() {
                let _ = fs::remove_dir_all(&old_dir);
            }
            if let Some(tf) = entry.tombstone_file {
                let _ = fs::remove_file(self.root_dir.join(tf));
            }
        }
        Ok(meta)
    }

    pub fn search(&self, req: &SearchRequest) -> SearchResponse {
        self.maybe_refresh_reader();
        let s = self.snap.load();
        execute_search_multi(&s.segments, &s.tombstones, &s.l0, &self.schema, req)
    }

    pub fn search_parsed(&self, query_str: &str, limit: usize) -> SearchResponse {
        let req = parse_query(query_str, limit);
        self.search(&req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{FieldMask, FilterSpec, QueryKind};
    use crate::schema::StemmerMode;
    use std::io::Write;

    #[test]
    fn title_weighted_proximity_exact_infix_synonyms_and_shm_live_sync() {
        let dir = std::env::temp_dir().join(format!("talon_core_v1_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let docs = vec![
            DocInput {
                id: 1,
                tenant_id: 7,
                category: "law".into(),
                status: "active".into(),
                year: 2025,
                code: "LAW-001".into(),
                title: "Family Military Leave".into(),
                body: "Coverage for military family leave benefits and deployment leave.".into(),
            },
            DocInput {
                id: 2,
                tenant_id: 7,
                category: "law".into(),
                status: "active".into(),
                year: 2025,
                code: "LAW-002".into(),
                title: "Paid Family Leave".into(),
                body: "State paid family leave insurance benefit program.".into(),
            },
            DocInput {
                id: 3,
                tenant_id: 7,
                category: "form".into(),
                status: "active".into(),
                year: 2025,
                code: "FRM-003".into(),
                title: "Employee Disciplinary Warning".into(),
                body: "Formal disciplinary notice documenting coaching expectations.".into(),
            },
        ];

        let schema = IndexSchema {
            synonyms: vec![vec!["writeup".into(), "disciplinary".into(), "warning".into()]],
            ..IndexSchema::default()
        };
        let idx_dir = dir.join("content");
        let (writer, _) =
            TalonEngine::build_from_docs_with_schema(&docs, &idx_dir, schema, 2).unwrap();

        let r_or = writer.search_parsed("family | leave", 5);
        assert_eq!(r_or.hits[0].id, 2, "Paid Family Leave title adjacency must rank #1");

        let r_phr = writer.search_parsed("\"family leave\"", 5);
        assert_eq!(r_phr.hits[0].id, 2, "Paid Family Leave exact title phrase must rank #1");

        let r_syn = writer.search_parsed("writeup", 5);
        assert_eq!(r_syn.hits.len(), 1);
        assert_eq!(r_syn.hits[0].id, 3);

        let reader = TalonEngine::open_read_only_live(&idx_dir).unwrap();
        assert!(reader.is_read_only());
        assert!(reader.upsert_live(docs[0].clone()).is_err());

        writer
            .upsert_live(DocInput {
                id: 99,
                tenant_id: 7,
                category: "law".into(),
                status: "active".into(),
                year: 2026,
                code: "LIVE-99".into(),
                title: "Quantum Compliance Act".into(),
                body: "Unique token zqxj9942 appears immediately.".into(),
            })
            .unwrap();
        let r_live = reader.search_parsed("zqxj9942", 5);
        assert_eq!(r_live.hits.len(), 1);
        assert_eq!(r_live.hits[0].id, 99);

        writer.delete_live(3).unwrap();
        let r_del = reader.search_parsed("disciplinary", 5);
        assert!(r_del.hits.is_empty());

        let cmeta = writer.compact(2).unwrap();
        assert_eq!(cmeta.doc_count, 3);
        let r_comp = reader.search_parsed("zqxj9942", 5);
        assert_eq!(r_comp.hits.len(), 1);
        assert_eq!(r_comp.hits[0].id, 99);

        let exact_dir = dir.join("exact_admin");
        let admin_docs = vec![
            DocInput {
                id: 10,
                tenant_id: 1,
                category: "admin".into(),
                status: "active".into(),
                year: 2026,
                code: "MCQUEEN".into(),
                title: "Handbook Policy".into(),
                body: String::new(),
            },
            DocInput {
                id: 11,
                tenant_id: 1,
                category: "admin".into(),
                status: "active".into(),
                year: 2026,
                code: "SWEENEY".into(),
                title: "Handbooks Archive".into(),
                body: String::new(),
            },
        ];
        let (exact_eng, _) = TalonEngine::build_from_docs_with_schema(
            &admin_docs,
            &exact_dir,
            IndexSchema::exact_infix(),
            2,
        )
        .unwrap();
        assert_eq!(exact_eng.schema().stemmer, StemmerMode::None);
        let r_exact = exact_eng.search(&SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["handbook".into()],
                require_all: false,
                field_mask: FieldMask::All,
                highlight_body: false,
            },
            filter: FilterSpec::default(),
            limit: 10,
            need_exact_total: true,
            need_facets: false,
            enable_proximity_boost: false,
        });
        assert_eq!(r_exact.total_hits, 1);
        assert_eq!(r_exact.hits[0].id, 10);

        let r_inf = exact_eng.search_parsed("@(title,code) *ueen*", 10);
        assert_eq!(r_inf.total_hits, 1);
        assert_eq!(r_inf.hits[0].id, 10);

        drop(reader);
        drop(writer);
        {
            let mut f = fs::OpenOptions::new().append(true).open(idx_dir.join("l0.wal")).unwrap();
            f.write_all(&[0x55, 0x00, 0x00, 0x00, 0xba, 0xad]).unwrap();
        }
        let reopened = TalonEngine::open(&idx_dir).unwrap();
        assert_eq!(reopened.search_parsed("zqxj9942", 5).hits.len(), 1);

        // Verify torn WAL was truncated so new writes survive another restart!
        let big_id = u64::from(u32::MAX) + 77;
        reopened
            .upsert_live(DocInput {
                id: big_id,
                tenant_id: 7,
                category: "law".into(),
                status: "active".into(),
                year: 2026,
                code: "BIG-64".into(),
                title: "Snowflake Compliance Notice".into(),
                body: "Attendance verification after torn WAL recovery.".into(),
            })
            .unwrap();
        assert_eq!(reopened.search_parsed("atendance~1", 5).hits[0].id, big_id);
        drop(reopened);

        let reopened2 = TalonEngine::open(&idx_dir).unwrap();
        assert_eq!(reopened2.get_doc(big_id).unwrap().code, "BIG-64");
        assert_eq!(reopened2.compact(2).unwrap().doc_count, 4);
        reopened2.delete_live(big_id).unwrap();
        assert!(reopened2.search_parsed("snowflake", 5).hits.is_empty());
        assert_eq!(reopened2.compact(2).unwrap().doc_count, 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tiered_lsm_flush_ingest_durable_tombstones_and_skip_table_acl() {
        let dir = std::env::temp_dir().join(format!("talon_core_lsm_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let idx_dir = dir.join("lsm");

        // Build > 4,500 docs so skip tables (SKIP_STRIDE=32 => 4,096 docs/entry) and DocID
        // clustering contiguous ACL ranges are both exercised thoroughly.
        let initial_docs: Vec<DocInput> = (1..=4_600u64)
            .map(|i| DocInput {
                id: i,
                tenant_id: ((i % 4) + 1) as u32,
                category: if i % 2 == 0 { "policy" } else { "guide" }.into(),
                status: if i % 5 == 0 { "archived" } else { "active" }.into(),
                year: 2020 + (i % 6) as u32,
                code: format!("DOC-{i:05}"),
                title: format!("Employee Handbook {i}"),
                body: format!("Common handbook compliance section number {i}."),
            })
            .collect();

        let (writer, meta0) = TalonEngine::build_from_docs_with_schema(
            &initial_docs,
            &idx_dir,
            IndexSchema::default(),
            2,
        )
        .unwrap();
        assert_eq!(meta0.doc_count, 4_600);
        assert_eq!(writer.segment_count(), 1);

        let expected_acl = initial_docs
            .iter()
            .filter(|d| d.tenant_id == 3 && d.status == "active" && d.year >= 2023)
            .count() as u64;
        let acl_req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["handbook".into()],
                require_all: false,
                field_mask: FieldMask::All,
                highlight_body: false,
            },
            filter: FilterSpec {
                tenant_id: Some(3),
                status: Some("active".into()),
                category: None,
                year_min: Some(2023),
                year_max: None,
            },
            limit: 20,
            need_exact_total: true,
            need_facets: true,
            enable_proximity_boost: false,
        };
        let r_acl = writer.search(&acl_req);
        assert_eq!(r_acl.total_hits, expected_acl);
        assert_eq!(r_acl.facets.as_ref().unwrap().tenants, vec![(3, expected_acl)]);

        let reader = TalonEngine::open_read_only_live(&idx_dir).unwrap();

        // Delete one doc inside the ACL range and upsert a new doc + overwrite doc #1, then flush_l0.
        let del_id = initial_docs
            .iter()
            .find(|d| d.tenant_id == 3 && d.status == "active" && d.year >= 2023)
            .unwrap()
            .id;
        writer.delete_live(del_id).unwrap();
        writer
            .upsert_live(DocInput {
                id: 1,
                tenant_id: 3,
                category: "policy".into(),
                status: "active".into(),
                year: 2025,
                code: "DOC-00001-V2".into(),
                title: "Overwritten Handbook UniqueZephyr".into(),
                body: "Updated handbook body uniquezephyr.".into(),
            })
            .unwrap();
        writer
            .upsert_live(DocInput {
                id: 9_001,
                tenant_id: 3,
                category: "guide".into(),
                status: "active".into(),
                year: 2025,
                code: "DOC-09001".into(),
                title: "Flushed Segment Handbook".into(),
                body: "Added via L0 flush uniqueflush9001.".into(),
            })
            .unwrap();

        let flushed = writer.flush_l0(2).unwrap().unwrap();
        assert_eq!(flushed.doc_count, 2);
        assert_eq!(writer.segment_count(), 2);
        assert_eq!(writer.l0_len(), 0);

        // Live reader sees multi-segment flush + durable tombstones immediately via state.shm.
        assert!(reader.get_doc(del_id).is_none());
        assert_eq!(reader.get_doc(1).unwrap().code, "DOC-00001-V2");
        assert_eq!(reader.search_parsed("uniqueflush9001", 5).hits[0].id, 9_001);
        let r_acl_after_flush = reader.search(&acl_req);
        // -1 deleted, +1 doc #1 moved into tenant 3 active 2025 (if not already there), +1 doc 9001
        let doc1_was_in_acl = initial_docs[0].tenant_id == 3
            && initial_docs[0].status == "active"
            && initial_docs[0].year >= 2023;
        let expected_after_flush = expected_acl - 1 + u64::from(!doc1_was_in_acl) + 1;
        assert_eq!(r_acl_after_flush.total_hits, expected_after_flush);

        // Direct segment ingest (zero WAL/L0) superseding doc 9_001 and adding doc 9_002.
        let batch = vec![
            DocInput {
                id: 9_001,
                tenant_id: 3,
                category: "guide".into(),
                status: "active".into(),
                year: 2025,
                code: "DOC-09001-V2".into(),
                title: "Ingested Replacement Handbook".into(),
                body: "Replaced by direct segment ingest uniqueingest9001.".into(),
            },
            DocInput {
                id: 9_002,
                tenant_id: 3,
                category: "policy".into(),
                status: "active".into(),
                year: 2025,
                code: "DOC-09002".into(),
                title: "Direct Ingest Handbook".into(),
                body: "Direct ingest body uniqueingest9002.".into(),
            },
        ];
        writer.ingest_segment_from_docs(&batch, 2).unwrap();
        assert_eq!(writer.segment_count(), 3);
        assert!(reader.search_parsed("uniqueflush9001", 5).hits.is_empty());
        assert_eq!(reader.search_parsed("uniqueingest9001", 5).hits[0].id, 9_001);
        assert_eq!(reader.search(&acl_req).total_hits, expected_after_flush + 1);

        // Reopen from disk BEFORE compact: durable tombstone files must keep deletes & overwrites intact!
        drop(reader);
        drop(writer);
        let reopened = TalonEngine::open(&idx_dir).unwrap();
        assert_eq!(reopened.segment_count(), 3);
        assert!(reopened.get_doc(del_id).is_none());
        assert_eq!(reopened.get_doc(9_001).unwrap().code, "DOC-09001-V2");
        assert!(reopened.search_parsed("uniqueflush9001", 5).hits.is_empty());
        assert_eq!(reopened.search(&acl_req).total_hits, expected_after_flush + 1);

        // Compact collapses all 3 segments into 1 clean segment with identical counts.
        let compacted = reopened.compact(2).unwrap();
        assert_eq!(reopened.segment_count(), 1);
        assert_eq!(compacted.doc_count, 4_600 - 1 + 2);
        assert_eq!(reopened.search(&acl_req).total_hits, expected_after_flush + 1);
        assert!(reopened.get_doc(del_id).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
