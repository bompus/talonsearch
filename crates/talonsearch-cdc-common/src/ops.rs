//! Applies the writes of a committed transaction to the indexes they belong to.

use std::io;
use std::sync::Arc;
use talonsearch_core::doc::DocInput;
use talonsearch_core::mapping::DocRef;
use talonsearch_core::TalonEngine;

#[derive(Debug)]
pub enum DocOp {
    Upsert(DocInput),
    Delete(DocRef),
}

/// One write, and the position of the engine it goes to.
#[derive(Debug)]
pub struct PendingOp {
    pub engine_idx: usize,
    pub op: DocOp,
}

/// Applies `ops` in order. Neighbours of one kind for one engine go in as one batch. Sets
/// `wal_dirty` for each engine after a write to it.
pub fn apply_in_order(
    engines: &[Arc<TalonEngine>],
    wal_dirty: &mut [bool],
    ops: impl IntoIterator<Item = PendingOp>,
) -> io::Result<()> {
    let mut batch_engine = 0;
    // At most one of these holds anything.
    let mut upserts: Vec<DocInput> = Vec::new();
    let mut deletes: Vec<DocRef> = Vec::new();
    let mut write = |idx: usize, upserts: &mut Vec<DocInput>, deletes: &mut Vec<DocRef>| {
        if !deletes.is_empty() {
            engines[idx].delete_refs(deletes)?;
            deletes.clear();
            wal_dirty[idx] = true;
        }
        if !upserts.is_empty() {
            engines[idx].upsert_batch_live(std::mem::take(upserts))?;
            wal_dirty[idx] = true;
        }
        io::Result::Ok(())
    };
    for PendingOp { engine_idx, op } in ops {
        let other_kind = match op {
            DocOp::Upsert(_) => !deletes.is_empty(),
            DocOp::Delete(_) => !upserts.is_empty(),
        };
        if other_kind || engine_idx != batch_engine {
            write(batch_engine, &mut upserts, &mut deletes)?;
            batch_engine = engine_idx;
        }
        match op {
            DocOp::Upsert(doc) => upserts.push(doc),
            DocOp::Delete(id) => deletes.push(id),
        }
    }
    write(batch_engine, &mut upserts, &mut deletes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use talonsearch_core::schema::IndexSchema;

    #[test]
    fn writes_keep_their_order_across_kinds_and_engines() {
        let root = std::env::temp_dir().join(format!("talon_cdc_ops_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let engines: Vec<Arc<TalonEngine>> = ["a", "b", "c"]
            .map(|n| TalonEngine::create_empty(&root.join(n), IndexSchema::default()).unwrap())
            .map(Arc::new)
            .into();
        let put = |engine_idx, id, title: &str| PendingOp {
            engine_idx,
            op: DocOp::Upsert(DocInput { id, title: title.to_owned(), ..DocInput::default() }),
        };
        let del = |engine_idx, id: u64| PendingOp { engine_idx, op: DocOp::Delete(id.into()) };
        let mut dirty = vec![false; 3];
        apply_in_order(
            &engines,
            &mut dirty,
            [
                put(0, 1, "first"),
                put(0, 2, "kept"),
                del(0, 1),
                put(1, 1, "gone"),
                put(0, 1, "last"),
                del(1, 1),
                del(0, 3),
                put(0, 3, "back"),
            ],
        )
        .unwrap();
        let title = |e: usize, id| engines[e].get_doc(id).map(|d| d.title.clone());
        assert_eq!(title(0, 1).as_deref(), Some("last"));
        assert_eq!(title(0, 2).as_deref(), Some("kept"));
        assert_eq!(title(0, 3).as_deref(), Some("back"));
        assert_eq!(title(1, 1), None);
        assert_eq!(dirty, [true, true, false]);
        drop(engines);
        let _ = std::fs::remove_dir_all(&root);
    }
}
