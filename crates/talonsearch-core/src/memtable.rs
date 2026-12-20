use crate::analyzer::Analyzer;
use crate::codec::{bm25f_score_from_qtf, idf, pack_bm25f_tf};
use crate::doc::{DocInput, FieldMask, FilterSpec};
use crate::schema::IndexSchema;
use crate::segment::StoredDoc;
use crc32fast::Hasher as Crc32;
use parking_lot::RwLock;
use roaring::RoaringBitmap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

const WAL_TAG_UPSERT: u8 = 1;
const WAL_TAG_DELETE: u8 = 2;

#[derive(Debug, Clone)]
pub struct L0Posting {
    pub local_idx: u32,
    pub packed_tf: u32,
    pub positions: Vec<u32>,
}

#[derive(Debug)]
pub struct L0Doc {
    pub doc_id: u64,
    pub tenant_id: u32,
    pub category: String,
    pub status: String,
    pub year: u32,
    pub stored: StoredDoc,
    pub live: bool,
}

#[derive(Debug)]
pub struct L0Inner {
    pub docs: Vec<L0Doc>,
    pub id_to_local: FxHashMap<u64, u32>,
    pub postings: FxHashMap<String, Vec<L0Posting>>,
    pub surfaces: FxHashMap<String, (String, bool)>,
    wal: Option<BufWriter<File>>,
    wal_bytes_written: u64,
}

/// Lock-light mutable L0 memtable + CRC32-framed append-only WAL with crash recovery and live tailing.
pub struct L0Memtable {
    count: AtomicUsize,
    inner: RwLock<L0Inner>,
}

impl fmt::Debug for L0Memtable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("L0Memtable").field("count", &self.len()).finish_non_exhaustive()
    }
}

impl L0Memtable {
    /// Open or create an L0 memtable. When `writable` is `false`, replays any existing WAL
    /// without opening a write handle (used by `read_only_live` shared-index readers).
    /// Returns `(memtable, tombstones, committed_wal_offset)`.
    pub fn open_with_mode(
        wal_path: Option<&Path>,
        writable: bool,
        schema: &IndexSchema,
        avgdl_title: f32,
        avgdl_code: f32,
        avgdl_body: f32,
    ) -> std::io::Result<(Self, RoaringBitmap, u64)> {
        let mut tombstones = RoaringBitmap::new();
        let mem = Self {
            count: AtomicUsize::new(0),
            inner: RwLock::new(L0Inner {
                docs: Vec::new(),
                id_to_local: FxHashMap::default(),
                postings: FxHashMap::default(),
                surfaces: FxHashMap::default(),
                wal: None,
                wal_bytes_written: 0,
            }),
        };

        let mut committed_offset = 0u64;
        if let Some(p) = wal_path {
            if p.exists() {
                let (new_off, ts_ids) =
                    mem.tail_wal_from_offset(p, 0, schema, avgdl_title, avgdl_code, avgdl_body)?;
                committed_offset = new_off;
                for id in ts_ids {
                    if let Ok(id32) = u32::try_from(id) {
                        tombstones.insert(id32);
                    }
                }
            }
            if writable {
                let f = OpenOptions::new().create(true).append(true).open(p)?;
                let mut g = mem.inner.write();
                g.wal_bytes_written = f.metadata()?.len();
                g.wal = Some(BufWriter::with_capacity(64 * 1024, f));
                committed_offset = g.wal_bytes_written;
            }
        }

        Ok((mem, tombstones, committed_offset))
    }

    /// Incrementally tail newly committed CRC32 WAL frames starting at `from_offset`.
    /// Safely stops before any torn or corrupt trailing frame.
    pub fn tail_wal_from_offset(
        &self,
        wal_path: &Path,
        from_offset: u64,
        schema: &IndexSchema,
        avgdl_title: f32,
        avgdl_code: f32,
        avgdl_body: f32,
    ) -> std::io::Result<(u64, Vec<u64>)> {
        if !wal_path.exists() {
            return Ok((from_offset, Vec::new()));
        }
        let mut f = File::open(wal_path)?;
        let file_len = f.metadata()?.len();
        if file_len <= from_offset {
            return Ok((from_offset, Vec::new()));
        }
        f.seek(SeekFrom::Start(from_offset))?;
        let mut raw = Vec::with_capacity((file_len - from_offset) as usize);
        f.read_to_end(&mut raw)?;

        let mut tombstoned_ids = Vec::new();
        let mut c = 0usize;
        while c + 9 <= raw.len() {
            let payload_len = u32::from_le_bytes(raw[c..c + 4].try_into().unwrap()) as usize;
            let expected_crc = u32::from_le_bytes(raw[c + 4..c + 8].try_into().unwrap());
            let tag = raw[c + 8];
            if c + 9 + payload_len > raw.len() {
                break;
            }
            let payload = &raw[c + 9..c + 9 + payload_len];
            let mut h = Crc32::new();
            h.update(&[tag]);
            h.update(payload);
            if h.finalize() != expected_crc {
                break;
            }
            c += 9 + payload_len;
            match tag {
                WAL_TAG_UPSERT => {
                    if let Ok(doc) = serde_json::from_slice::<DocInput>(payload) {
                        tombstoned_ids.push(doc.id);
                        self.apply_upsert_in_mem(doc, schema, avgdl_title, avgdl_code, avgdl_body);
                    }
                }
                WAL_TAG_DELETE => {
                    if payload.len() == 8 {
                        let id = u64::from_le_bytes(payload.try_into().unwrap());
                        tombstoned_ids.push(id);
                        self.apply_delete_in_mem(id);
                    }
                }
                _ => break,
            }
        }
        Ok((from_offset + c as u64, tombstoned_ids))
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count.load(Ordering::Acquire) == 0
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    fn write_wal_frame(wal: &mut BufWriter<File>, tag: u8, payload: &[u8]) -> std::io::Result<u64> {
        let mut h = Crc32::new();
        h.update(&[tag]);
        h.update(payload);
        let crc = h.finalize();
        wal.write_all(&(payload.len() as u32).to_le_bytes())?;
        wal.write_all(&crc.to_le_bytes())?;
        wal.write_all(&[tag])?;
        wal.write_all(payload)?;
        wal.flush()?;
        Ok(9 + payload.len() as u64)
    }

    /// Append CRC32-framed Upsert to WAL, make doc immediately searchable, and return new WAL offset.
    pub fn insert(
        &self,
        doc: DocInput,
        schema: &IndexSchema,
        avgdl_title: f32,
        avgdl_code: f32,
        avgdl_body: f32,
    ) -> std::io::Result<u64> {
        let payload = serde_json::to_vec(&doc).map_err(std::io::Error::other)?;
        let new_offset = {
            let mut guard = self.inner.write();
            if let Some(wal) = guard.wal.as_mut() {
                let written = Self::write_wal_frame(wal, WAL_TAG_UPSERT, &payload)?;
                guard.wal_bytes_written += written;
            }
            guard.wal_bytes_written
        };
        self.apply_upsert_in_mem(doc, schema, avgdl_title, avgdl_code, avgdl_body);
        Ok(new_offset)
    }

    /// Append CRC32-framed Delete to WAL, mark any L0 copy dead, and return new WAL offset.
    pub fn delete(&self, doc_id: u64) -> std::io::Result<u64> {
        let payload = doc_id.to_le_bytes();
        let new_offset = {
            let mut guard = self.inner.write();
            if let Some(wal) = guard.wal.as_mut() {
                let written = Self::write_wal_frame(wal, WAL_TAG_DELETE, &payload)?;
                guard.wal_bytes_written += written;
            }
            guard.wal_bytes_written
        };
        self.apply_delete_in_mem(doc_id);
        Ok(new_offset)
    }

    fn apply_delete_in_mem(&self, doc_id: u64) {
        let mut guard = self.inner.write();
        if let Some(prev_idx) = guard.id_to_local.remove(&doc_id) {
            guard.docs[prev_idx as usize].live = false;
        }
    }

    fn apply_upsert_in_mem(
        &self,
        doc: DocInput,
        schema: &IndexSchema,
        avgdl_title: f32,
        avgdl_code: f32,
        avgdl_body: f32,
    ) {
        let analyzer = Analyzer::new(schema.stemmer);
        let mut doc_terms: FxHashMap<String, (u16, u16, u16, Vec<u32>)> = FxHashMap::default();
        let mut new_surfaces: Vec<(String, String, bool)> = Vec::new();

        let mut t_len = 0u16;
        analyzer.tokenize_for_each(&doc.title, |surf, stem, p| {
            t_len = t_len.saturating_add(1);
            new_surfaces.push((surf.to_owned(), stem.to_owned(), true));
            let e = doc_terms.entry(stem.to_owned()).or_insert_with(|| (0, 0, 0, Vec::new()));
            e.0 = e.0.saturating_add(1);
            e.3.push(p << 2);
        });

        let mut c_len = 0u16;
        analyzer.tokenize_for_each(&doc.code, |surf, stem, p| {
            c_len = c_len.saturating_add(1);
            new_surfaces.push((surf.to_owned(), stem.to_owned(), true));
            let e = doc_terms.entry(stem.to_owned()).or_insert_with(|| (0, 0, 0, Vec::new()));
            e.1 = e.1.saturating_add(1);
            e.3.push((p << 2) | 1);
        });

        let mut b_len = 0u16;
        analyzer.tokenize_for_each(&doc.body, |surf, stem, p| {
            b_len = b_len.saturating_add(1);
            new_surfaces.push((surf.to_owned(), stem.to_owned(), false));
            let e = doc_terms.entry(stem.to_owned()).or_insert_with(|| (0, 0, 0, Vec::new()));
            e.2 = e.2.saturating_add(1);
            e.3.push((p << 2) | 2);
        });

        let mut guard = self.inner.write();
        if let Some(prev_idx) = guard.id_to_local.get(&doc.id).copied() {
            guard.docs[prev_idx as usize].live = false;
        }

        let local_idx = guard.docs.len() as u32;
        let doc_id = doc.id;
        guard.id_to_local.insert(doc_id, local_idx);
        guard.docs.push(L0Doc {
            doc_id,
            tenant_id: doc.tenant_id,
            category: doc.category.clone(),
            status: doc.status.clone(),
            year: doc.year,
            stored: StoredDoc {
                id: doc_id,
                tenant_id: doc.tenant_id,
                category: doc.category,
                status: doc.status,
                year: doc.year,
                title: doc.title,
                code: doc.code,
                body: doc.body,
            },
            live: true,
        });

        for (surf, stem, in_tc) in new_surfaces {
            guard.surfaces.entry(surf).and_modify(|e| e.1 |= in_tc).or_insert((stem, in_tc));
        }

        for (stem, (tf_t, tf_c, tf_b, mut positions)) in doc_terms {
            positions.sort_unstable();
            let packed_tf = pack_bm25f_tf(
                schema,
                u32::from(tf_t),
                u32::from(tf_c),
                u32::from(tf_b),
                f32::from(t_len),
                f32::from(c_len),
                f32::from(b_len),
                avgdl_title,
                avgdl_code,
                avgdl_body,
            );
            guard.postings.entry(stem).or_default().push(L0Posting {
                local_idx,
                packed_tf,
                positions,
            });
        }

        self.count.fetch_add(1, Ordering::Release);
    }

    pub fn snapshot_live_docs(&self) -> Vec<DocInput> {
        let guard = self.inner.read();
        guard
            .docs
            .iter()
            .filter(|d| d.live)
            .map(|d| DocInput {
                id: d.doc_id,
                tenant_id: d.tenant_id,
                category: d.category.clone(),
                status: d.status.clone(),
                year: d.year,
                code: d.stored.code.clone(),
                title: d.stored.title.clone(),
                body: d.stored.body.clone(),
            })
            .collect()
    }

    pub fn matches_filter(doc: &L0Doc, filter: &FilterSpec) -> bool {
        if !doc.live {
            return false;
        }
        if let Some(t) = filter.tenant_id {
            if doc.tenant_id != t {
                return false;
            }
        }
        if let Some(ref s) = filter.status {
            if doc.status != *s {
                return false;
            }
        }
        if let Some(ref c) = filter.category {
            if doc.category != *c {
                return false;
            }
        }
        if let Some(ym) = filter.year_min {
            if doc.year < ym {
                return false;
            }
        }
        if let Some(yx) = filter.year_max {
            if doc.year > yx {
                return false;
            }
        }
        true
    }

    pub fn search_terms(
        &self,
        stems: &[String],
        require_all: bool,
        field_mask: FieldMask,
        filter: &FilterSpec,
        total_corpus_docs: u32,
    ) -> Vec<(u64, f32, Option<String>)> {
        if self.is_empty() || stems.is_empty() {
            return Vec::new();
        }
        let guard = self.inner.read();
        let mut doc_scores: FxHashMap<u32, (f32, usize)> = FxHashMap::default();
        for stem in stems {
            if let Some(plist) = guard.postings.get(stem) {
                let term_idf = idf(total_corpus_docs.max(1), plist.len() as u32);
                for p in plist {
                    if field_mask == FieldMask::TitleAndCode && (p.packed_tf & 1) == 0 {
                        continue;
                    }
                    let doc = &guard.docs[p.local_idx as usize];
                    if !Self::matches_filter(doc, filter) {
                        continue;
                    }
                    let sc = bm25f_score_from_qtf(term_idf, p.packed_tf);
                    doc_scores
                        .entry(p.local_idx)
                        .and_modify(|e| {
                            e.0 += sc;
                            e.1 += 1;
                        })
                        .or_insert((sc, 1));
                }
            }
        }
        let mut out = Vec::new();
        for (idx, (sc, matched)) in doc_scores {
            if !require_all || matched == stems.len() {
                let doc = &guard.docs[idx as usize];
                out.push((doc.doc_id, sc, Some(doc.stored.body.clone())));
            }
        }
        out
    }

    pub fn search_phrase(
        &self,
        stems: &[String],
        filter: &FilterSpec,
        total_corpus_docs: u32,
    ) -> Vec<(u64, f32, String)> {
        if self.is_empty() || stems.is_empty() {
            return Vec::new();
        }
        let guard = self.inner.read();
        let Some(first_list) = guard.postings.get(&stems[0]) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for p0 in first_list {
            let doc = &guard.docs[p0.local_idx as usize];
            if !Self::matches_filter(doc, filter) {
                continue;
            }
            let mut matched = true;
            let mut score = bm25f_score_from_qtf(
                idf(total_corpus_docs.max(1), first_list.len() as u32),
                p0.packed_tf,
            );
            let mut term_pos: Vec<&[u32]> = Vec::with_capacity(stems.len());
            term_pos.push(&p0.positions);
            for st in &stems[1..] {
                if let Some(pl) = guard.postings.get(st) {
                    if let Some(found) = pl.iter().find(|x| x.local_idx == p0.local_idx) {
                        score += bm25f_score_from_qtf(
                            idf(total_corpus_docs.max(1), pl.len() as u32),
                            found.packed_tf,
                        );
                        term_pos.push(&found.positions);
                    } else {
                        matched = false;
                        break;
                    }
                } else {
                    matched = false;
                    break;
                }
            }
            if matched && has_exact_phrase(&term_pos) {
                let boost = if has_exact_phrase_in_field(&term_pos, 0) { 2.5 } else { 1.5 };
                out.push((doc.doc_id, score * boost, doc.stored.body.clone()));
            }
        }
        out
    }

    pub fn collect_infix_stems(
        &self,
        needle: &str,
        field_mask: FieldMask,
        out: &mut FxHashSet<String>,
    ) {
        if self.is_empty() {
            return;
        }
        let guard = self.inner.read();
        for (surf, (stem, in_tc)) in &guard.surfaces {
            if field_mask == FieldMask::TitleAndCode && !*in_tc {
                continue;
            }
            if surf.contains(needle) {
                out.insert(stem.clone());
            }
        }
    }
}

/// Checks whether positions arrays `(pos << 2) | field_id` contain an exact consecutive phrase in any field.
pub fn has_exact_phrase(term_positions: &[&[u32]]) -> bool {
    if term_positions.is_empty() {
        return false;
    }
    if term_positions.len() == 1 {
        return !term_positions[0].is_empty();
    }
    for &p0 in term_positions[0] {
        let field = p0 & 3;
        let base_pos = p0 >> 2;
        let mut ok = true;
        for (offset, pos_list) in term_positions.iter().enumerate().skip(1) {
            let target = ((base_pos + offset as u32) << 2) | field;
            if pos_list.binary_search(&target).is_err() {
                ok = false;
                break;
            }
        }
        if ok {
            return true;
        }
    }
    false
}

/// Checks whether an exact consecutive phrase occurs inside a specific field (`0=title`, `1=code`, `2=body`).
pub fn has_exact_phrase_in_field(term_positions: &[&[u32]], target_field: u32) -> bool {
    if term_positions.is_empty() {
        return false;
    }
    for &p0 in term_positions[0] {
        if (p0 & 3) != target_field {
            continue;
        }
        let base_pos = p0 >> 2;
        let mut ok = true;
        for (offset, pos_list) in term_positions.iter().enumerate().skip(1) {
            let target = ((base_pos + offset as u32) << 2) | target_field;
            if pos_list.binary_search(&target).is_err() {
                ok = false;
                break;
            }
        }
        if ok {
            return true;
        }
    }
    false
}

/// Compute the best field-weighted proximity score across title (`3.0x`), code (`2.0x`), and body (`1.0x`).
/// Returns `Some(weighted_factor)` where exact title adjacency returns `3.0` vs body adjacency `1.0`.
pub fn best_weighted_proximity(term_positions: &[&[u32]]) -> Option<f32> {
    if term_positions.len() < 2 {
        return None;
    }
    let field_weights = [3.0f32, 2.0f32, 1.0f32];
    let mut best_factor = 0.0f32;

    for (field_idx, &fw) in field_weights.iter().enumerate() {
        let field = field_idx as u32;
        let mut per_term: Vec<Vec<u32>> = Vec::with_capacity(term_positions.len());
        let mut all_present = true;
        for &pl in term_positions {
            let mut v = Vec::new();
            for &ep in pl {
                if (ep & 3) == field {
                    v.push(ep >> 2);
                }
            }
            if v.is_empty() {
                all_present = false;
                break;
            }
            per_term.push(v);
        }
        if !all_present {
            continue;
        }
        let mut min_span = u32::MAX;
        let mut ptrs = vec![0usize; per_term.len()];
        loop {
            let mut min_val = u32::MAX;
            let mut max_val = 0u32;
            let mut min_idx = 0usize;
            for (i, v) in per_term.iter().enumerate() {
                let val = v[ptrs[i]];
                if val < min_val {
                    min_val = val;
                    min_idx = i;
                }
                if val > max_val {
                    max_val = val;
                }
            }
            let span = max_val - min_val + 1;
            if span < min_span {
                min_span = span;
                if min_span == term_positions.len() as u32 {
                    break;
                }
            }
            ptrs[min_idx] += 1;
            if ptrs[min_idx] >= per_term[min_idx].len() {
                break;
            }
        }
        if min_span < u32::MAX {
            let slop = min_span.saturating_sub(term_positions.len() as u32);
            let factor = fw / (1.0 + slop as f32);
            if factor > best_factor {
                best_factor = factor;
            }
        }
    }

    (best_factor > 0.0).then_some(best_factor)
}
