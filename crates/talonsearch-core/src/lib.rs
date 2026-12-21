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
use crate::query::execute_search;
use crate::segment::{
    build_empty_segment, build_segment_from_docs, build_segment_from_jsonl,
    compact_segments_and_l0, MmapSegment,
};
use crate::shm::{ShmReader, ShmWriter};
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EngineManifest {
    generation: u64,
    active_segment: String,
}

struct EngineSnapshot {
    generation: u64,
    wal_offset: u64,
    segment_dir: PathBuf,
    segment: Arc<MmapSegment>,
    l0: Arc<L0Memtable>,
    /// Internal L1 document ordinals superseded or deleted in L0.
    tombstones: Arc<RoaringBitmap>,
}

fn resolve_internal_tombstones(
    seg: &MmapSegment,
    ext_ids: impl IntoIterator<Item = u64>,
) -> RoaringBitmap {
    let mut bm = RoaringBitmap::new();
    for id in ext_ids {
        if let Some(internal) = seg.find_internal_id_by_ext_id(id) {
            bm.insert(internal);
        }
    }
    bm
}

/// TalonSearch core engine: immutable mmap L1 segment + CRC32-WAL L0 memtable + lock-free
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
            &EngineManifest { generation: 1, active_segment: seg_name },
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
        Self::init_and_open(root_dir, schema, |seg_dir, sc| {
            build_segment_from_jsonl(jsonl_path, seg_dir, sc, num_threads)
        })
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

    fn open_with_mode(root_dir: &Path, writable: bool) -> std::io::Result<Self> {
        let schema = Self::read_schema(root_dir)?;
        let (generation, seg_dir) = Self::read_manifest(root_dir)?;
        let segment = Arc::new(MmapSegment::open(&seg_dir)?);
        let wal_path = root_dir.join("l0.wal");
        let (l0, ext_tombstones, wal_offset) = L0Memtable::open_with_mode(
            Some(&wal_path),
            writable,
            &schema,
            segment.meta.avgdl_title,
            segment.meta.avgdl_code,
            segment.meta.avgdl_body,
        )?;
        let tombstones = resolve_internal_tombstones(&segment, ext_tombstones);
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
                wal_offset,
                segment_dir: seg_dir,
                segment,
                l0: Arc::new(l0),
                tombstones: Arc::new(tombstones),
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

    fn read_manifest(root_dir: &Path) -> std::io::Result<(u64, PathBuf)> {
        let manifest_path = root_dir.join("manifest.json");
        if manifest_path.exists() {
            let m: EngineManifest = serde_json::from_slice(&fs::read(&manifest_path)?)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            Ok((m.generation, root_dir.join(m.active_segment)))
        } else {
            Ok((0, root_dir.to_path_buf()))
        }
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
        self.snap.load().segment.meta.clone()
    }

    pub fn l0_len(&self) -> usize {
        self.maybe_refresh_reader();
        self.snap.load().l0.len()
    }

    /// Fetch a stored document by external `u64` ID (checking L0 first, then L1 if not tombstoned).
    pub fn get_doc(&self, id: u64) -> Option<DocInput> {
        self.maybe_refresh_reader();
        let s = self.snap.load();
        if let Some(doc) = s.l0.get_doc(id) {
            return Some(doc);
        }
        let internal = s.segment.find_internal_id_by_ext_id(id)?;
        if s.tombstones.contains(internal) {
            return None;
        }
        s.segment.get_doc_by_internal_id(internal)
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
            if let Ok((new_gen, new_seg_dir)) = Self::read_manifest(&self.root_dir) {
                if let Ok(new_seg) = MmapSegment::open(&new_seg_dir) {
                    let seg_arc = Arc::new(new_seg);
                    if let Ok((new_l0, new_ext_ts, new_off)) = L0Memtable::open_with_mode(
                        Some(&wal_path),
                        false,
                        &self.schema,
                        seg_arc.meta.avgdl_title,
                        seg_arc.meta.avgdl_code,
                        seg_arc.meta.avgdl_body,
                    ) {
                        let new_ts = resolve_internal_tombstones(&seg_arc, new_ext_ts);
                        self.snap.store(Arc::new(EngineSnapshot {
                            generation: new_gen,
                            wal_offset: new_off,
                            segment_dir: new_seg_dir,
                            segment: seg_arc,
                            l0: Arc::new(new_l0),
                            tombstones: Arc::new(new_ts),
                        }));
                    }
                }
            }
        } else if shm_wal > cur.wal_offset {
            if let Ok((new_off, ts_ids)) = cur.l0.tail_wal_from_offset(
                &wal_path,
                cur.wal_offset,
                &self.schema,
                cur.segment.meta.avgdl_title,
                cur.segment.meta.avgdl_code,
                cur.segment.meta.avgdl_body,
            ) {
                let mut added: Vec<u32> = Vec::new();
                for id in ts_ids {
                    if let Some(internal) = cur.segment.find_internal_id_by_ext_id(id) {
                        if !cur.tombstones.contains(internal) {
                            added.push(internal);
                        }
                    }
                }
                let next_ts = if added.is_empty() {
                    Arc::clone(&cur.tombstones)
                } else {
                    let mut bm = (*cur.tombstones).clone();
                    for internal in added {
                        bm.insert(internal);
                    }
                    Arc::new(bm)
                };
                self.snap.store(Arc::new(EngineSnapshot {
                    generation: cur.generation,
                    wal_offset: new_off,
                    segment_dir: cur.segment_dir.clone(),
                    segment: Arc::clone(&cur.segment),
                    l0: Arc::clone(&cur.l0),
                    tombstones: next_ts,
                }));
            }
        }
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
        let mut added: Vec<u32> = Vec::new();
        for &id in tombstone_ids {
            if let Some(internal) = cur.segment.find_internal_id_by_ext_id(id) {
                if !cur.tombstones.contains(internal) {
                    added.push(internal);
                }
            }
        }
        let next_ts = if added.is_empty() {
            Arc::clone(&cur.tombstones)
        } else {
            let mut bm = (*cur.tombstones).clone();
            for internal in added {
                bm.insert(internal);
            }
            Arc::new(bm)
        };
        self.snap.store(Arc::new(EngineSnapshot {
            generation: cur.generation,
            wal_offset: new_off,
            segment_dir: cur.segment_dir.clone(),
            segment: Arc::clone(&cur.segment),
            l0: Arc::clone(&cur.l0),
            tombstones: next_ts,
        }));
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
            cur.segment.meta.avgdl_title,
            cur.segment.meta.avgdl_code,
            cur.segment.meta.avgdl_body,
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

    pub fn compact(&self, num_threads: usize) -> std::io::Result<SegmentMeta> {
        self.ensure_writable()?;
        let _w = self.write_lock.lock();
        let cur = self.snap.load();
        let next_gen = cur.generation + 1;
        let next_seg_name = format!("seg_{next_gen}");
        let next_seg_dir = self.root_dir.join(&next_seg_name);
        let l0_docs = cur.l0.snapshot_live_docs();

        let meta = compact_segments_and_l0(
            &[Arc::clone(&cur.segment)],
            &l0_docs,
            &cur.tombstones,
            &next_seg_dir,
            &self.schema,
            num_threads,
        )?;
        let new_seg = Arc::new(MmapSegment::open(&next_seg_dir)?);

        Self::write_manifest_atomic(
            &self.root_dir,
            &EngineManifest { generation: next_gen, active_segment: next_seg_name },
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

        let old_dir = cur.segment_dir.clone();
        self.snap.store(Arc::new(EngineSnapshot {
            generation: next_gen,
            wal_offset: new_wal_off,
            segment_dir: next_seg_dir,
            segment: new_seg,
            l0: Arc::new(fresh_l0),
            tombstones: Arc::new(RoaringBitmap::new()),
        }));
        if let Some(ref shm) = self.shm_writer {
            shm.publish(next_gen, new_wal_off);
        }

        if old_dir != self.root_dir && old_dir.exists() {
            let _ = fs::remove_dir_all(&old_dir);
        }
        Ok(meta)
    }

    pub fn search(&self, req: &SearchRequest) -> SearchResponse {
        self.maybe_refresh_reader();
        let s = self.snap.load();
        execute_search(&s.segment, &s.l0, &s.tombstones, &self.schema, req)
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
}
