pub mod pgoutput;
pub mod wire;

use crate::pgoutput::{decode_pgoutput, format_lsn, parse_lsn, ColumnDef, PgOutputMsg, TupleValue};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use talonsearch_core::doc::DocInput;
use talonsearch_core::TalonEngine;

/// Column mapping from one PostgreSQL table (`schema.table`) to TalonSearch `DocInput` fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableMapping {
    pub schema: String,
    pub table: String,
    pub id_col: String,
    pub title_col: String,
    #[serde(default)]
    pub code_col: Option<String>,
    #[serde(default)]
    pub body_col: Option<String>,
    #[serde(default)]
    pub tenant_id_col: Option<String>,
    #[serde(default)]
    pub category_col: Option<String>,
    #[serde(default)]
    pub status_col: Option<String>,
    #[serde(default)]
    pub year_col: Option<String>,
}

#[derive(Debug, Clone)]
struct RelationMeta {
    qualified_name: String,
    columns: Vec<ColumnDef>,
}

#[derive(Debug, Default)]
pub struct CdcStats {
    pub inserts: u64,
    pub updates: u64,
    pub deletes: u64,
    pub commits: u64,
    pub last_lsn: u64,
}

/// Stateful `pgoutput` logical-replication consumer that maps committed WAL rows into `TalonEngine`
/// and atomically persists the committed LSN checkpoint on every `Commit`.
#[derive(Debug)]
pub struct CdcProcessor {
    engine: Arc<TalonEngine>,
    mappings: FxHashMap<String, TableMapping>,
    relations: FxHashMap<u32, RelationMeta>,
    checkpoint_path: Option<PathBuf>,
    pub stats: CdcStats,
}

impl CdcProcessor {
    pub fn new(
        engine: Arc<TalonEngine>,
        mappings: Vec<TableMapping>,
        checkpoint_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        let mut map = FxHashMap::default();
        for m in mappings {
            let key = format!("{}.{}", m.schema, m.table);
            map.insert(key, m);
        }
        let last_lsn = if let Some(ref p) = checkpoint_path {
            if p.exists() {
                parse_lsn(&fs::read_to_string(p)?).unwrap_or(0)
            } else {
                0
            }
        } else {
            0
        };
        Ok(Self {
            engine,
            mappings: map,
            relations: FxHashMap::default(),
            checkpoint_path,
            stats: CdcStats { last_lsn, ..CdcStats::default() },
        })
    }

    pub fn last_lsn(&self) -> u64 {
        self.stats.last_lsn
    }

    /// Process one raw `pgoutput` binary message payload.
    pub fn apply_raw_message(&mut self, payload: &[u8]) -> io::Result<()> {
        let msg = decode_pgoutput(payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.apply_message(msg)
    }

    pub fn apply_message(&mut self, msg: PgOutputMsg) -> io::Result<()> {
        match msg {
            PgOutputMsg::Relation { rel_id, namespace, name, columns, .. } => {
                let qualified_name = format!("{namespace}.{name}");
                self.relations.insert(rel_id, RelationMeta { qualified_name, columns });
            }
            PgOutputMsg::Insert { rel_id, tuple } => {
                if let Some(doc) = self.tuple_to_doc(rel_id, &tuple) {
                    self.engine.upsert_live(doc)?;
                    self.stats.inserts += 1;
                }
            }
            PgOutputMsg::Update { rel_id, old_tuple, new_tuple } => {
                // If primary key changed, delete old key first
                if let Some(ref old) = old_tuple {
                    if let (Some(old_id), Some(new_id)) =
                        (self.extract_id(rel_id, old), self.extract_id(rel_id, &new_tuple))
                    {
                        if old_id != new_id {
                            self.engine.delete_live(old_id)?;
                        }
                    }
                }
                if let Some(doc) = self.tuple_to_doc(rel_id, &new_tuple) {
                    self.engine.upsert_live(doc)?;
                    self.stats.updates += 1;
                }
            }
            PgOutputMsg::Delete { rel_id, key_tuple } => {
                if let Some(id) = self.extract_id(rel_id, &key_tuple) {
                    self.engine.delete_live(id)?;
                    self.stats.deletes += 1;
                }
            }
            PgOutputMsg::Commit { end_lsn, .. } => {
                self.stats.commits += 1;
                if end_lsn > self.stats.last_lsn {
                    self.stats.last_lsn = end_lsn;
                    if let Some(ref p) = self.checkpoint_path {
                        write_lsn_atomic(p, end_lsn)?;
                    }
                }
            }
            PgOutputMsg::Begin { .. } | PgOutputMsg::Truncate { .. } | PgOutputMsg::Other(_) => {}
        }
        Ok(())
    }

    fn extract_id(&self, rel_id: u32, tuple: &[TupleValue]) -> Option<u64> {
        let rel = self.relations.get(&rel_id)?;
        let map = self.mappings.get(&rel.qualified_name)?;
        let idx = rel.columns.iter().position(|c| c.name == map.id_col)?;
        match tuple.get(idx)? {
            TupleValue::Text(s) => s.parse::<u64>().ok(),
            _ => None,
        }
    }

    fn tuple_to_doc(&self, rel_id: u32, tuple: &[TupleValue]) -> Option<DocInput> {
        let rel = self.relations.get(&rel_id)?;
        let map = self.mappings.get(&rel.qualified_name)?;
        let col_str = |col_name: &str| -> String {
            rel.columns
                .iter()
                .position(|c| c.name == col_name)
                .and_then(|i| tuple.get(i))
                .and_then(|v| match v {
                    TupleValue::Text(s) => Some(s.clone()),
                    TupleValue::Null | TupleValue::UnchangedToast => None,
                })
                .unwrap_or_default()
        };

        let id = col_str(&map.id_col).parse::<u64>().ok()?;
        let title = col_str(&map.title_col);
        let code = map.code_col.as_deref().map_or_else(String::new, col_str);
        let body = map.body_col.as_deref().map_or_else(String::new, col_str);
        let tenant_id =
            map.tenant_id_col.as_deref().and_then(|c| col_str(c).parse::<u32>().ok()).unwrap_or(0);
        let category = map.category_col.as_deref().map_or_else(String::new, col_str);
        let status = map.status_col.as_deref().map_or_else(String::new, col_str);
        let year =
            map.year_col.as_deref().and_then(|c| col_str(c).parse::<u32>().ok()).unwrap_or(0);

        Some(DocInput { id, tenant_id, category, status, year, code, title, body })
    }
}

fn write_lsn_atomic(path: &Path, lsn: u64) -> io::Result<()> {
    let tmp = path.with_extension("checkpoint.tmp");
    fs::write(&tmp, format_lsn(lsn))?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use talonsearch_core::schema::IndexSchema;

    fn encode_cstr(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(s.as_bytes());
        out.push(0);
    }

    fn encode_text_tuple(out: &mut Vec<u8>, cols: &[Option<&str>]) {
        out.extend_from_slice(&(cols.len() as u16).to_be_bytes());
        for c in cols {
            match c {
                Some(s) => {
                    out.push(b't');
                    out.extend_from_slice(&(s.len() as u32).to_be_bytes());
                    out.extend_from_slice(s.as_bytes());
                }
                None => out.push(b'n'),
            }
        }
    }

    #[test]
    fn pgoutput_binary_frames_sync_to_engine_and_live_reader_with_lsn_checkpoint() {
        let dir = std::env::temp_dir().join(format!("talon_pg_cdc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let idx_dir = dir.join("articles");
        let ckpt = dir.join("lsn.checkpoint");

        let engine = Arc::new(TalonEngine::create_empty(&idx_dir, IndexSchema::default()).unwrap());
        let reader = TalonEngine::open_read_only_live(&idx_dir).unwrap();

        let mapping = TableMapping {
            schema: "public".into(),
            table: "articles".into(),
            id_col: "id".into(),
            title_col: "title".into(),
            code_col: Some("slug".into()),
            body_col: Some("body".into()),
            tenant_id_col: Some("tenant_id".into()),
            category_col: Some("category".into()),
            status_col: Some("status".into()),
            year_col: Some("year".into()),
        };

        let mut proc =
            CdcProcessor::new(Arc::clone(&engine), vec![mapping], Some(ckpt.clone())).unwrap();

        // 1. Relation ('R') binary frame for public.articles (rel_id = 16384)
        let mut rel = vec![b'R'];
        rel.extend_from_slice(&16384u32.to_be_bytes());
        encode_cstr(&mut rel, "public");
        encode_cstr(&mut rel, "articles");
        rel.push(b'd'); // default replica identity
        let cols = ["id", "title", "slug", "body", "tenant_id", "category", "status", "year"];
        rel.extend_from_slice(&(cols.len() as u16).to_be_bytes());
        for col in cols {
            rel.push(0);
            encode_cstr(&mut rel, col);
            rel.extend_from_slice(&25u32.to_be_bytes()); // text OID
            rel.extend_from_slice(&(-1i32).to_be_bytes());
        }
        proc.apply_raw_message(&rel).unwrap();

        // 2. Insert ('I') binary frame
        let mut ins = vec![b'I'];
        ins.extend_from_slice(&16384u32.to_be_bytes());
        ins.push(b'N');
        encode_text_tuple(
            &mut ins,
            &[
                Some("42"),
                Some("PostgreSQL Logical Replication Guide"),
                Some("pg-cdc-42"),
                Some(
                    "Stream WAL changes directly into TalonSearch with sub-millisecond freshness.",
                ),
                Some("7"),
                Some("guide"),
                Some("published"),
                Some("2026"),
            ],
        );
        proc.apply_raw_message(&ins).unwrap();

        // 3. Commit ('C') binary frame with end_lsn = 0/16B3748
        let target_lsn = parse_lsn("0/16B3748").unwrap();
        let mut commit = vec![b'C', 0u8];
        commit.extend_from_slice(&target_lsn.to_be_bytes());
        commit.extend_from_slice(&target_lsn.to_be_bytes());
        commit.extend_from_slice(&0i64.to_be_bytes());
        proc.apply_raw_message(&commit).unwrap();

        // Live read_only_live reader MUST see doc 42 immediately via state.shm!
        let r1 = reader.search_parsed("replication", 5);
        assert_eq!(r1.hits.len(), 1);
        assert_eq!(r1.hits[0].id, 42);
        assert_eq!(proc.last_lsn(), target_lsn);
        assert_eq!(fs::read_to_string(&ckpt).unwrap(), "0/16B3748");

        // 4. Update ('U') binary frame changing title & body
        let mut upd = vec![b'U'];
        upd.extend_from_slice(&16384u32.to_be_bytes());
        upd.push(b'N');
        encode_text_tuple(
            &mut upd,
            &[
                Some("42"),
                Some("Zero-Latency pgoutput Search Sync"),
                Some("pg-cdc-42"),
                Some("Updated content featuring zstd dictionary compression."),
                Some("7"),
                Some("guide"),
                Some("published"),
                Some("2026"),
            ],
        );
        proc.apply_raw_message(&upd).unwrap();
        assert_eq!(reader.search_parsed("dictionary", 5).hits[0].id, 42);
        assert!(reader.search_parsed("freshness", 5).hits.is_empty());

        // 5. Delete ('D') binary frame removing doc 42
        let mut del = vec![b'D'];
        del.extend_from_slice(&16384u32.to_be_bytes());
        del.push(b'K');
        encode_text_tuple(&mut del, &[Some("42"), None, None, None, None, None, None, None]);
        proc.apply_raw_message(&del).unwrap();
        assert!(reader.search_parsed("dictionary", 5).hits.is_empty());

        assert_eq!(proc.stats.inserts, 1);
        assert_eq!(proc.stats.updates, 1);
        assert_eq!(proc.stats.deletes, 1);
        assert_eq!(proc.stats.commits, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
