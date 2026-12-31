mod limit;
pub mod pgoutput;
pub mod wire;

use crate::limit::Limit;
use crate::pgoutput::{decode_pgoutput, format_lsn, parse_lsn, PgOutputMsg, TupleValue};
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use talonsearch_cdc_common::followed::{FollowedColumn, FollowedQuery};
use talonsearch_cdc_common::ops::{DocOp, Targets, SAVE_EVERY};
use talonsearch_cdc_common::{write_atomic_file, TableEngines};
use talonsearch_cdc_common::{Column, ColumnKind, RowLayout, RowReader};
pub use talonsearch_cdc_common::{RowPredicate, TableMapping};
use talonsearch_core::doc::DocInput;
use talonsearch_core::keyed::KeyedMap;
use talonsearch_core::mapping::DocRef;

/// Reads one row's current document from the database, or `None` when the row is gone.
/// The number is that of the transaction whose change needs it, which the answer must include. With the row
/// comes a position in the server's log that is not before any change in it.
pub type FetchRow = Arc<
    dyn Fn(&TableMapping, &RowReader, &str, u32) -> io::Result<(Option<DocInput>, u64)>
        + Send
        + Sync,
>;

/// Asks the database for the OID of a table, or `None` when there is none.
/// The number is as for `FetchRow`.
pub type FetchOid = Arc<dyn Fn(&TableMapping, u32) -> io::Result<Option<u32>> + Send + Sync>;

/// How the error starts when the name of a table belongs to another one, whose rows were not all sent.
pub const READ_AGAIN: &str = "a table must be read again:";
/// Begins the error that changes may be missing. What was read since then and what is still to come do not
/// fit together, so all tables of the slot are read again, with a new one.
pub const START_OVER: &str = "all tables must be read again:";

/// A mapped relation: where its rows go and how to read them.
#[derive(Debug, Clone)]
struct ResolvedRelation {
    /// Position in `mapping_list`.
    mapping: usize,
    engine_idx: usize,
    reader: Arc<RowReader>,
    layout: RowLayout,
    /// `true` when a `soft_delete` or `source.where` column is omitted from the WAL `Relation`
    /// (for example, a PostgreSQL stored generated column or publication column list), requiring
    /// `fetch_row` to evaluate it from the live table.
    missing_filter_col: bool,
}

/// JSON kind of a PostgreSQL type OID.
pub const fn pg_kind(oid: u32) -> ColumnKind {
    match oid {
        16 => ColumnKind::Bool,
        20 | 21 | 23 | 26 | 700 | 701 | 1700 => ColumnKind::Number,
        114 | 3802 => ColumnKind::Json,
        1000 => ColumnKind::BoolList,
        1005 | 1007 | 1016 | 1021 | 1022 | 1231 => ColumnKind::NumberList,
        // Of texts, UUIDs and dates.
        1009 | 1014 | 1015 | 2951 | 1115 | 1182 | 1185 => ColumnKind::TextList,
        _ => ColumnKind::Text,
    }
}

fn cell(tuple: &[TupleValue], i: usize) -> Option<Cow<'_, str>> {
    match tuple.get(i) {
        Some(TupleValue::Text(s)) => Some(Cow::Borrowed(s)),
        _ => None,
    }
}

/// Result of evaluating soft-delete and `source.where` filters against an incoming WAL tuple.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowCheck {
    Include,
    Exclude,
    NeedsFetch,
}

#[derive(Debug, Default)]
pub struct CdcStats {
    pub inserts: u64,
    pub updates: u64,
    pub deletes: u64,
    pub commits: u64,
    pub truncates: u64,
    pub last_lsn: u64,
}

/// Stateful `pgoutput` logical-replication consumer that maps committed WAL rows into one or more
/// `TalonEngine` instances (one per table when `index_dir` is set), batches writes per transaction,
/// handles soft-deletes, preserves unchanged TOAST columns, and atomically persists LSNs.
pub struct CdcProcessor {
    pub(crate) targets: Targets,
    relations: FxHashMap<u32, ResolvedRelation>,
    /// The columns of a relation that queries follow.
    followed: FxHashMap<u32, FollowedColumns>,
    /// The transactions whose changes the queries must read, and the position to save after that.
    unread_xids: Vec<u32>,
    after_reading: u64,
    checkpoint_path: Option<PathBuf>,
    last_save: Option<Instant>,
    /// The indexes have all changes before this, if not yet on disk.
    applied: u64,
    limit: Option<Limit>,
    /// Where the open transaction was committed.
    commit_lsn: u64,
    /// Where the last write of `(engine_idx, doc_id)` in the open transaction is, for values that a
    /// change leaves out.
    pending_idx: KeyedMap<(usize, u64), usize>,
    fetch_row: Option<FetchRow>,
    fetch_oid: Option<FetchOid>,
    fetch_tree: Option<FetchTree>,
    /// The relations whose name is none of ours, each asked about once: what is wrong with a change of it,
    /// if anything.
    foreign: FxHashMap<u32, Option<String>>,
    look: Option<Look>,
    looked_at: Instant,
    /// The number of the open transaction.
    xid: u32,
    /// The OIDs of the tables whose rows the indexes have, by `schema.table`.
    oids: FxHashMap<String, u32>,
    pub stats: CdcStats,
}

/// The columns of a relation that queries follow.
#[derive(Debug, Default)]
struct FollowedColumns {
    all: Vec<FollowedColumn>,
    /// The queries with a column that a deleted row comes without.
    blind: Vec<usize>,
    /// How to have it sent.
    remedy: String,
    is_said: bool,
}

impl std::fmt::Debug for CdcProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdcProcessor")
            .field("tables", &self.targets.mappings().len())
            .field("idle", &self.targets.is_idle())
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

/// Gives the tables above and below a relation in a tree of partitions, as `schema.table`.
pub type FetchTree = Arc<dyn Fn(u32) -> io::Result<Vec<String>> + Send + Sync>;

/// Looks at the publication. An error that `START_OVER` begins says that it leaves something out.
pub type Look = Arc<dyn Fn() -> io::Result<()> + Send + Sync>;

/// How often to look. What is left out in between and put back is not noticed.
const LOOK_EVERY: Duration = Duration::from_secs(60);

fn look_every() -> Duration {
    std::env::var("TALONSEARCH_PG_LOOK_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms >= 100)
        .map_or(LOOK_EVERY, Duration::from_millis)
}

impl CdcProcessor {
    /// Creates a processor where each table goes to its own index.
    pub fn new_multi(entries: TableEngines, checkpoint_path: Option<PathBuf>) -> io::Result<Self> {
        let targets = Targets::new(entries);
        let last_lsn = if let Some(ref p) = checkpoint_path {
            if p.exists() {
                let raw = fs::read_to_string(p)?;
                parse_lsn(&raw).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("corrupt checkpoint LSN in {}: {e}", p.display()),
                    )
                })?
            } else {
                0
            }
        } else {
            0
        };
        Ok(Self {
            targets,
            relations: FxHashMap::default(),
            followed: FxHashMap::default(),
            unread_xids: Vec::new(),
            after_reading: 0,
            checkpoint_path,
            last_save: None,
            applied: last_lsn,
            limit: None,
            commit_lsn: 0,
            pending_idx: KeyedMap::default(),
            fetch_row: None,
            fetch_oid: None,
            fetch_tree: None,
            foreign: FxHashMap::default(),
            look: None,
            looked_at: Instant::now(),
            xid: 0,
            oids: FxHashMap::default(),
            stats: CdcStats { last_lsn, ..CdcStats::default() },
        })
    }

    /// Sets how to read a row when a change leaves out a large value this index does not hold.
    pub fn set_fetch_row(&mut self, f: FetchRow) {
        self.fetch_row = Some(f);
    }

    /// Sets how to tell a change of a former table from one of a new table with its name.
    pub fn set_fetch_oid(&mut self, f: FetchOid) {
        self.fetch_oid = Some(f);
    }

    /// Sets how to tell that a change under a foreign name is one of our tables.
    pub fn set_fetch_tree(&mut self, f: FetchTree) {
        self.fetch_tree = Some(f);
    }

    pub fn set_look(&mut self, f: Look) {
        self.look = Some(f);
    }

    /// How long until `look_again`.
    pub(crate) fn looks_in(&self) -> Option<Duration> {
        self.look.as_ref().map(|_| look_every().saturating_sub(self.looked_at.elapsed()))
    }

    pub(crate) fn look_again(&mut self) -> io::Result<()> {
        self.looked_at = Instant::now();
        self.look.as_ref().map_or(Ok(()), |look| look())
    }

    /// Asks about a relation whose name is none of ours. When it is above or below one of ours in a tree of
    /// partitions, a change of it is ours too, as PostgreSQL sends each under one name only. How the
    /// publication is set now does not tell, as somebody may have set it back.
    fn meet(&mut self, rel_id: u32, name: &str) -> io::Result<()> {
        let Some(fetch) = self.fetch_tree.as_ref().filter(|_| !self.foreign.contains_key(&rel_id))
        else {
            return Ok(());
        };
        let tree = fetch(rel_id)?;
        let ours = tree.iter().find(|key| self.targets.is_followed(key));
        self.foreign.insert(
            rel_id,
            ours.map(|ours| format!("{START_OVER} changes of {ours} came under the name {name}")),
        );
        Ok(())
    }

    /// Fails at a change of ours under another name. Its relation alone says nothing: PostgreSQL announces
    /// the partition too when it sends the change as one of the whole table.
    fn require_own_name(&self, rel_id: u32) -> io::Result<()> {
        match self.foreign.get(&rel_id) {
            Some(Some(why)) => Err(io::Error::new(io::ErrorKind::InvalidData, why.clone())),
            _ => Ok(()),
        }
    }

    /// Says which table the rows of an index are from. Without it, that is the first one to change.
    pub fn set_oid(&mut self, schema: &str, table: &str, oid: u32) {
        self.oids.insert(format!("{schema}.{table}"), oid);
    }

    /// Whether changes of the relation belong in the index of its name. Another table may have had the
    /// name before, or has it now, which is an error.
    fn is_current(&mut self, key: &str, mapping: usize, rel_id: u32) -> io::Result<bool> {
        let oid = *self.oids.entry(key.to_owned()).or_insert(rel_id);
        if oid == rel_id {
            return Ok(true);
        }
        let now = match &self.fetch_oid {
            Some(fetch) => fetch(&self.targets.mappings()[mapping], self.xid)?,
            None => None,
        };
        if now == Some(oid) {
            return Ok(false);
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{READ_AGAIN} {key} was dropped and made again, or replaced"),
        ))
    }

    pub const fn last_lsn(&self) -> u64 {
        self.stats.last_lsn
    }

    /// Keeps in `path` a limit of how far the indexes may be, for the next start to tell whether a
    /// failover lost a change that they have. `server` names the system and the timeline, and `read_to` is
    /// how far they may be already.
    pub fn set_limit(&mut self, path: PathBuf, server: String, read_to: u64) -> io::Result<()> {
        self.limit = Some(Limit::new(path, server, read_to)?);
        Ok(())
    }

    /// The server sends changes from the saved position on.
    pub(crate) const fn begin_session(&mut self) {
        self.applied = self.stats.last_lsn;
    }

    /// Saves the position, before which the indexes have all changes.
    pub fn record_checkpoint(&mut self, lsn: u64) -> io::Result<()> {
        self.applied = self.applied.max(lsn);
        self.save()
    }

    /// Notes the position, and saves it unless that was a moment ago. Commits that come fast so share one
    /// wait for the disk.
    pub(crate) fn reached(&mut self, lsn: u64) -> io::Result<()> {
        self.applied = self.applied.max(lsn);
        if self.last_save.is_some_and(|at| at.elapsed() < SAVE_EVERY) {
            return Ok(());
        }
        self.save()
    }

    pub(crate) fn save(&mut self) -> io::Result<()> {
        if self.applied > self.stats.last_lsn {
            self.targets.sync()?;
            self.limit.as_mut().map_or(Ok(()), Limit::cover_reads)?;
            if let Some(ref p) = self.checkpoint_path {
                write_lsn_atomic(p, self.applied)?;
            }
            self.stats.last_lsn = self.applied;
            self.last_save = Some(Instant::now());
        }
        Ok(())
    }

    /// How long until `save`, when no message has come for the time `quiet`.
    pub(crate) fn saves_in(&self, quiet: Duration) -> Option<Duration> {
        const QUIET: Duration = Duration::from_millis(1);
        if !self.targets.is_idle() || self.applied <= self.stats.last_lsn {
            return None;
        }
        let since = self.last_save.map_or(SAVE_EVERY, |at| at.elapsed());
        let rest = SAVE_EVERY.saturating_sub(since);
        // A restart repeats what is not saved, which shows only in the indexes.
        Some(if self.targets.is_dirty() { rest.min(QUIET.saturating_sub(quiet)) } else { rest })
    }

    /// How long until `settle`, if the limit is ahead of the indexes.
    pub(crate) fn settles_in(&self) -> Option<Duration> {
        self.limit.as_ref().filter(|_| self.targets.is_idle())?.settles_in()
    }

    pub(crate) fn settle(&mut self) -> io::Result<()> {
        self.limit.as_mut().map_or(Ok(()), Limit::settle)
    }

    /// Saves all there is when a session ends.
    pub(crate) fn end_session(&mut self) -> io::Result<()> {
        self.save()?;
        // A transaction that was cut off may have emptied an index.
        if self.targets.is_idle() {
            self.settle()?;
        }
        Ok(())
    }

    /// Call before the indexes get changes from before `lsn`.
    fn raise_limit(&mut self, lsn: u64) -> io::Result<()> {
        self.limit.as_mut().map_or(Ok(()), |l| l.raise(lsn))
    }

    /// Keeps an index equal to a query over the tables that it names.
    pub fn follow_query(&mut self, query: FollowedQuery) {
        self.targets.follow_query(query);
    }

    /// Reads what has changed for the queries, and then notes the position that had to wait for it.
    pub(crate) fn read_followed(&mut self, source: &wire::RowSource) -> io::Result<()> {
        let seen = &self.unread_xids;
        self.targets.read_followed(&mut wire::Rows { source, seen, limit: self.limit.as_mut() })?;
        if self.targets.is_unread() {
            return Ok(());
        }
        self.unread_xids.clear();
        let at = std::mem::take(&mut self.after_reading);
        self.arrived(at)
    }

    /// Notes a position between two transactions, or keeps it until the queries have read what changed
    /// before it.
    pub(crate) fn arrived(&mut self, lsn: u64) -> io::Result<()> {
        if self.targets.is_unread() {
            self.after_reading = self.after_reading.max(lsn);
            return Ok(());
        }
        self.reached(lsn)
    }

    /// Notes the documents of a row for the queries that follow its table, from what the server sent of it.
    /// `has_past` when the row was there before, which may then have belonged to another document.
    fn note_row(&mut self, rel_id: u32, sent: &[&[TupleValue]], has_past: bool) {
        let Some(f) = self.followed.get_mut(&rel_id) else { return };
        for row in sent {
            self.targets.note_row(&f.all, |i| cell(row, i));
        }
        if has_past && !f.blind.is_empty() {
            for &query in &f.blind {
                self.targets.note_all(query);
            }
            if !std::mem::replace(&mut f.is_said, true) {
                talonsearch_core::log!(
                    "talonsearch: comparing everything after each change, because {}",
                    f.remedy
                );
            }
        }
    }

    /// Process one raw `pgoutput` binary message payload.
    pub fn apply_raw_message(&mut self, payload: &[u8]) -> io::Result<()> {
        let msg = decode_pgoutput(payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.apply_message(msg)
    }

    fn write(&mut self, engine_idx: usize, op: DocOp) -> io::Result<()> {
        let id = match &op {
            DocOp::Upsert(doc) => doc.id,
            DocOp::Delete(r) => r.id,
        };
        if let Some(at) = self.targets.write(engine_idx, op)? {
            self.pending_idx.insert((engine_idx, id), at);
        }
        Ok(())
    }

    pub fn apply_message(&mut self, msg: PgOutputMsg) -> io::Result<()> {
        match msg {
            PgOutputMsg::Begin { xid, final_lsn, .. } => {
                self.commit_lsn = final_lsn;
                self.xid = xid;
                self.targets.begin();
                self.pending_idx.clear();
            }
            PgOutputMsg::Relation { rel_id, namespace, name, columns, .. } => {
                // It may be mapped under the name it had until now.
                self.relations.remove(&rel_id);
                self.followed.remove(&rel_id);
                let key = format!("{namespace}.{name}");
                let mut mappings = self.targets.mappings().iter();
                let mapping = mappings.position(|m| m.schema == namespace && m.table == name);
                let Some(mapping) = mapping else {
                    return self.meet(rel_id, &key);
                };
                self.foreign.remove(&rel_id);
                if !self.is_current(&key, mapping, rel_id)? {
                    return Ok(());
                }
                let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
                let all = self.targets.followed_columns(&key, &names, false);
                if !all.is_empty() {
                    let is_blind =
                        |c: &&FollowedColumn| c.at.is_some_and(|at| columns[at].flags & 1 == 0);
                    let blind = all.iter().filter(is_blind).map(|c| c.query).collect();
                    let remedy = no_identity(&namespace, &name);
                    let columns = FollowedColumns { all, blind, remedy, is_said: false };
                    self.followed.insert(rel_id, columns);
                }
                if let Some((reader, engine_idx)) = self.targets.table(&key) {
                    let have: Vec<Column> = columns
                        .iter()
                        .map(|c| Column { name: c.name.clone(), kind: pg_kind(c.type_oid) })
                        .collect();
                    let (layout, missing_filter_col) = reader.layout_allowing_missing_filters(
                        &format!("relation {key}"),
                        &have,
                        false,
                    )?;
                    self.relations.insert(
                        rel_id,
                        ResolvedRelation {
                            mapping,
                            engine_idx,
                            reader: Arc::clone(reader),
                            layout,
                            missing_filter_col,
                        },
                    );
                }
            }
            PgOutputMsg::Insert { rel_id, tuple } => {
                self.require_own_name(rel_id)?;
                self.note_row(rel_id, &[&tuple], false);
                if let Some((engine_idx, check)) = self.check_row_inclusion(rel_id, &tuple, None) {
                    match check {
                        RowCheck::Exclude => {}
                        RowCheck::Include => {
                            if let Some(doc) = self.tuple_to_doc(rel_id, &tuple, None, None)? {
                                self.write(engine_idx, DocOp::Upsert(doc))?;
                                self.stats.inserts += 1;
                            }
                        }
                        RowCheck::NeedsFetch => {
                            if let Some(doc) = self.fetch_live_doc(rel_id, &tuple, None)? {
                                self.write(engine_idx, DocOp::Upsert(doc))?;
                                self.stats.inserts += 1;
                            }
                        }
                    }
                }
            }
            PgOutputMsg::Update { rel_id, old_tuple, new_tuple } => {
                self.require_own_name(rel_id)?;
                match &old_tuple {
                    Some(old) => self.note_row(rel_id, &[old, &new_tuple], true),
                    None => self.note_row(rel_id, &[&new_tuple], true),
                }
                let Some((engine_idx, check)) =
                    self.check_row_inclusion(rel_id, &new_tuple, old_tuple.as_deref())
                else {
                    return Ok(());
                };
                let old_id = match old_tuple.as_deref() {
                    Some(old) => self.extract_representable_id(rel_id, old)?.map(|(_, id)| id),
                    None => None,
                };
                match check {
                    RowCheck::Exclude => {
                        let new_id = self
                            .extract_engine_and_id(rel_id, &new_tuple)
                            .ok()
                            .flatten()
                            .map(|(_, id)| id);
                        let mut deleted = false;
                        if let Some(old_id) = old_id {
                            if new_id.as_ref() != Some(&old_id) {
                                self.write(engine_idx, DocOp::Delete(old_id))?;
                                deleted = true;
                            }
                        }
                        if let Some(new_id) = new_id {
                            self.write(engine_idx, DocOp::Delete(new_id))?;
                            deleted = true;
                        }
                        if deleted {
                            self.stats.deletes += 1;
                        }
                    }
                    RowCheck::Include => {
                        let Some((_, new_id)) = self.extract_engine_and_id(rel_id, &new_tuple)?
                        else {
                            return Ok(());
                        };
                        let changed_old_id = old_id.filter(|old| *old != new_id);
                        // Build the replacement doc BEFORE deleting `old_id` so unchanged TOAST
                        // columns resolve cleanly against the previous row even across PK updates.
                        let new_doc = self.tuple_to_doc(
                            rel_id,
                            &new_tuple,
                            old_tuple.as_deref(),
                            changed_old_id.as_ref(),
                        )?;
                        if let Some(old_id) = changed_old_id {
                            self.write(engine_idx, DocOp::Delete(old_id))?;
                        }
                        if let Some(doc) = new_doc {
                            self.write(engine_idx, DocOp::Upsert(doc))?;
                            self.stats.updates += 1;
                        }
                    }
                    RowCheck::NeedsFetch => {
                        let fetched =
                            self.fetch_live_doc(rel_id, &new_tuple, old_tuple.as_deref())?;
                        let new_id = self
                            .extract_engine_and_id(rel_id, &new_tuple)
                            .ok()
                            .flatten()
                            .map(|(_, id)| id);
                        if let Some(doc) = fetched {
                            if let Some(old_id) =
                                old_id.filter(|o| new_id.as_ref().is_none_or(|n| o != n))
                            {
                                self.write(engine_idx, DocOp::Delete(old_id))?;
                            }
                            self.write(engine_idx, DocOp::Upsert(doc))?;
                            self.stats.updates += 1;
                        } else {
                            let mut deleted = false;
                            if let Some(old_id) = old_id {
                                if new_id.as_ref() != Some(&old_id) {
                                    self.write(engine_idx, DocOp::Delete(old_id))?;
                                    deleted = true;
                                }
                            }
                            if let Some(new_id) = new_id {
                                self.write(engine_idx, DocOp::Delete(new_id))?;
                                deleted = true;
                            }
                            if deleted {
                                self.stats.deletes += 1;
                            }
                        }
                    }
                }
            }
            PgOutputMsg::Delete { rel_id, key_tuple } => {
                self.require_own_name(rel_id)?;
                self.note_row(rel_id, &[&key_tuple], true);
                if let Some((engine_idx, id)) = self.extract_representable_id(rel_id, &key_tuple)? {
                    self.write(engine_idx, DocOp::Delete(id))?;
                    self.stats.deletes += 1;
                }
            }
            PgOutputMsg::Commit { end_lsn, .. } => {
                self.pending_idx.clear();
                if self.targets.has_pending() {
                    self.raise_limit(end_lsn)?;
                }
                self.targets.commit()?;
                self.stats.commits += 1;
                if self.targets.is_unread() {
                    self.unread_xids.push(self.xid);
                }
                self.arrived(end_lsn)?;
            }
            PgOutputMsg::Truncate { rel_ids } => {
                self.stats.truncates += 1;
                for rel_id in rel_ids {
                    self.require_own_name(rel_id)?;
                    for column in self.followed.get(&rel_id).iter().flat_map(|f| &f.all) {
                        self.targets.note_all(column.query);
                    }
                    let Some(engine_idx) = self.relations.get(&rel_id).map(|r| r.engine_idx) else {
                        continue;
                    };
                    // This does not wait for the end of the transaction, whose record begins here.
                    self.raise_limit(self.commit_lsn + 1)?;
                    self.targets.clear(engine_idx)?;
                    self.pending_idx.clear();
                }
            }
            PgOutputMsg::Other(_) => {}
        }
        Ok(())
    }

    fn extract_engine_and_id(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
    ) -> io::Result<Option<(usize, DocRef)>> {
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        rel.reader.read_id(&rel.layout, |i| cell(tuple, i)).map(|id| Some((rel.engine_idx, id)))
    }

    /// Extracts `(engine_idx, id)` for a replica-identity old or delete tuple.
    ///
    /// On filtered tables, an explicitly present but unrepresentable ID cell (such as `-1` on an
    /// unsigned numeric index) could never have been indexed and returns `Ok(None)`. A missing or
    /// NULL ID cell (for example when `REPLICA IDENTITY` omits the configured document ID column)
    /// always returns an error so deletes cannot be silently dropped.
    fn extract_representable_id(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
    ) -> io::Result<Option<(usize, DocRef)>> {
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        let has_cell = cell(tuple, rel.layout.id_index()).is_some();
        match rel.reader.read_id(&rel.layout, |i| cell(tuple, i)) {
            Ok(id) => Ok(Some((rel.engine_idx, id))),
            Err(_) if has_cell && rel.reader.has_row_filter() => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn check_row_inclusion(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
        old_tuple: Option<&[TupleValue]>,
    ) -> Option<(usize, RowCheck)> {
        let rel = self.relations.get(&rel_id)?;
        let unchanged = |i: usize| {
            matches!(tuple.get(i), Some(TupleValue::UnchangedToast))
                && !matches!(old_tuple.and_then(|t| t.get(i)), Some(TupleValue::Text(_)))
        };
        if rel.reader.any_filter_column(&rel.layout, unchanged) {
            return Some((rel.engine_idx, RowCheck::NeedsFetch));
        }
        if rel.reader.is_excluded(&rel.layout, |i| current_cell(tuple, old_tuple, i)) {
            return Some((rel.engine_idx, RowCheck::Exclude));
        }
        if rel.missing_filter_col {
            return Some((rel.engine_idx, RowCheck::NeedsFetch));
        }
        Some((rel.engine_idx, RowCheck::Include))
    }

    fn fetch_live_doc(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
        old_tuple: Option<&[TupleValue]>,
    ) -> io::Result<Option<DocInput>> {
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        let key = current_cell(tuple, old_tuple, rel.layout.id_index()).unwrap_or_default();
        let Some(fetch) = &self.fetch_row else {
            let reason = if rel.missing_filter_col {
                "a mapped or filter column omitted from the WAL relation (for example, a generated column or publication column list)"
            } else {
                "an unchanged TOAST value in a filter column (old tuple absent; use REPLICA IDENTITY FULL)"
            };
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the document with id {key} has {reason} and cannot be evaluated without row fetching"
                ),
            ));
        };
        let mapping = &self.targets.mappings()[rel.mapping];
        let (doc, read_to) = fetch(mapping, &rel.reader, &key, self.xid)?;
        if let Some(limit) = &self.limit {
            limit.has_read_to(read_to);
        }
        Ok(doc)
    }

    fn lookup_existing_for_toast(
        &self,
        engine_idx: usize,
        id: &DocRef,
    ) -> io::Result<Option<Cow<'_, DocInput>>> {
        if let Some(&idx) = self.pending_idx.get(&(engine_idx, id.id)) {
            return Ok(match self.targets.pending(idx) {
                DocOp::Upsert(d) if id.names(d) => Some(Cow::Borrowed(d)),
                _ => None,
            });
        }
        let stored = self.targets.engines()[engine_idx].get_refs(std::slice::from_ref(id));
        stored.map(|mut docs| docs.remove(0).map(Cow::Owned))
    }

    fn tuple_to_doc(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
        old_tuple: Option<&[TupleValue]>,
        toast_lookup_id: Option<&DocRef>,
    ) -> io::Result<Option<DocInput>> {
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        let Some((engine_idx, id)) = self.extract_engine_and_id(rel_id, tuple)? else {
            return Ok(None);
        };
        // PostgreSQL omits large values that did not change, unless the old row was logged in full.
        let unchanged = |i: usize| {
            matches!(tuple.get(i), Some(TupleValue::UnchangedToast))
                && !matches!(old_tuple.and_then(|t| t.get(i)), Some(TupleValue::Text(_)))
        };
        let value = |i: usize| current_cell(tuple, old_tuple, i);
        if !rel.reader.any_column(&rel.layout, unchanged) {
            return rel.reader.read_doc(&rel.layout, value).map(Some);
        }
        let kept = self
            .lookup_existing_for_toast(engine_idx, toast_lookup_id.unwrap_or(&id))
            .and_then(|stored| stored.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "the document with {} has an unchanged TOAST value that cannot be recovered (doc not in index and old tuple absent; use REPLICA IDENTITY FULL)",
                        DocRef::for_log(id.id, &id.key)
                    ),
                )
            }))
            .and_then(|prev| rel.reader.read_partial(&rel.layout, value, unchanged, &prev));
        match (kept, &self.fetch_row) {
            (Ok(doc), _) => Ok(Some(doc)),
            // The index does not have the document, as of a row that was marked deleted. The row's
            // current state is at least as new as this change.
            (Err(_), Some(fetch)) => {
                let key = value(rel.layout.id_index()).unwrap_or_default();
                let mapping = &self.targets.mappings()[rel.mapping];
                let (doc, read_to) = fetch(mapping, &rel.reader, &key, self.xid)?;
                if let Some(limit) = &self.limit {
                    limit.has_read_to(read_to);
                }
                Ok(doc)
            }
            (Err(e), None) => Err(e),
        }
    }
}

/// Why a deleted or moved row of a followed table does not tell which document it was part of, and what to
/// do about it.
pub fn no_identity(schema: &str, table: &str) -> String {
    let table = format!("{}.{}", wire::quote_pg_ident(schema), wire::quote_pg_ident(table));
    format!(
        "PostgreSQL does not say which document a row that is deleted from {table} belonged to. Run this once: ALTER TABLE {table} REPLICA IDENTITY FULL"
    )
}

/// A column's new value, or its logged old one when the new row marks it unchanged.
fn current_cell<'a>(
    tuple: &'a [TupleValue],
    old_tuple: Option<&'a [TupleValue]>,
    i: usize,
) -> Option<Cow<'a, str>> {
    if matches!(tuple.get(i), Some(TupleValue::UnchangedToast)) {
        return old_tuple.and_then(|t| cell(t, i));
    }
    cell(tuple, i)
}

fn write_lsn_atomic(path: &Path, lsn: u64) -> io::Result<()> {
    write_atomic_file(path, format_lsn(lsn).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use talonsearch_core::schema::IndexSchema;
    use talonsearch_core::TalonEngine;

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

        let schema = r#"{"fields": {"title": "title", "slug": "code", "body": "text",
            "tenant_id": "customer", "category": "filter", "status": "filter", "year": "number"}}"#;
        let schema: IndexSchema = serde_json::from_str(schema).unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&idx_dir, schema).unwrap());
        let reader = TalonEngine::open_read_only_live(&idx_dir).unwrap();

        let mapping = TableMapping {
            schema: "public".into(),
            table: "articles".into(),
            soft_delete_col: None,
            row_predicate: None,
        };

        let mut proc =
            CdcProcessor::new_multi(vec![(mapping, Arc::clone(&engine))], Some(ckpt.clone()))
                .unwrap();

        let mut rel = vec![b'R'];
        rel.extend_from_slice(&16384u32.to_be_bytes());
        encode_cstr(&mut rel, "public");
        encode_cstr(&mut rel, "articles");
        rel.push(b'd');
        let cols = ["id", "title", "slug", "body", "tenant_id", "category", "status", "year"];
        rel.extend_from_slice(&(cols.len() as u16).to_be_bytes());
        for col in cols {
            rel.push(0);
            encode_cstr(&mut rel, col);
            let oid: u32 = if ["id", "tenant_id", "year"].contains(&col) { 20 } else { 25 };
            rel.extend_from_slice(&oid.to_be_bytes());
            rel.extend_from_slice(&(-1i32).to_be_bytes());
        }
        proc.apply_raw_message(&rel).unwrap();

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

        let target_lsn = parse_lsn("0/16B3748").unwrap();
        let mut commit = vec![b'C', 0u8];
        commit.extend_from_slice(&target_lsn.to_be_bytes());
        commit.extend_from_slice(&target_lsn.to_be_bytes());
        commit.extend_from_slice(&0i64.to_be_bytes());
        proc.apply_raw_message(&commit).unwrap();

        let r1 = reader.search_parsed("replication", 5).unwrap();
        assert_eq!(r1.hits.len(), 1);
        assert_eq!(r1.hits[0].id, 42);
        assert_eq!(proc.last_lsn(), target_lsn);
        assert_eq!(fs::read_to_string(&ckpt).unwrap(), "0/16B3748");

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
        assert_eq!(reader.search_parsed("dictionary", 5).unwrap().hits[0].id, 42);
        assert!(reader.search_parsed("freshness", 5).unwrap().hits.is_empty());

        let mut del = vec![b'D'];
        del.extend_from_slice(&16384u32.to_be_bytes());
        del.push(b'K');
        encode_text_tuple(&mut del, &[Some("42"), None, None, None, None, None, None, None]);
        proc.apply_raw_message(&del).unwrap();
        assert!(reader.search_parsed("dictionary", 5).unwrap().hits.is_empty());

        assert_eq!(proc.stats.inserts, 1);
        assert_eq!(proc.stats.updates, 1);
        assert_eq!(proc.stats.deletes, 1);
        assert_eq!(proc.stats.commits, 1);

        // Verify Begin..Commit batching + UnchangedToast preservation on UPDATE!
        let mut begin = vec![b'B'];
        begin.extend_from_slice(&0u64.to_be_bytes());
        begin.extend_from_slice(&0i64.to_be_bytes());
        begin.extend_from_slice(&1u32.to_be_bytes());
        proc.apply_raw_message(&begin).unwrap();

        let mut ins2 = vec![b'I'];
        ins2.extend_from_slice(&16384u32.to_be_bytes());
        ins2.push(b'N');
        encode_text_tuple(
            &mut ins2,
            &[
                Some("99"),
                Some("Original Toast Title"),
                Some("toast-99"),
                Some("Preserved toasted body keyword xylophone99."),
                Some("7"),
                Some("guide"),
                Some("draft"),
                Some("2026"),
            ],
        );
        proc.apply_raw_message(&ins2).unwrap();
        // Not visible before Commit!
        assert!(reader.search_parsed("xylophone99", 5).unwrap().hits.is_empty());

        let commit2_lsn = parse_lsn("0/16B3800").unwrap();
        let mut c2 = vec![b'C', 0u8];
        c2.extend_from_slice(&commit2_lsn.to_be_bytes());
        c2.extend_from_slice(&commit2_lsn.to_be_bytes());
        c2.extend_from_slice(&0i64.to_be_bytes());
        proc.apply_raw_message(&c2).unwrap();
        assert_eq!(reader.search_parsed("xylophone99", 5).unwrap().hits[0].id, 99);

        // Now send UPDATE with UnchangedToast ('u') on body column!
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 16384,
            old_tuple: None,
            new_tuple: vec![
                TupleValue::Text("99".into()),
                TupleValue::Text("Updated Toast Title".into()),
                TupleValue::Text("toast-99".into()),
                TupleValue::UnchangedToast,
                TupleValue::Text("7".into()),
                TupleValue::Text("guide".into()),
                TupleValue::Text("published".into()),
                TupleValue::Text("2026".into()),
            ],
        })
        .unwrap();
        assert_eq!(reader.search_parsed("xylophone99", 5).unwrap().hits[0].id, 99);

        // Malformed tenant_id/year must fail loudly instead of coercing to tenant 0!
        let bad_tenant = proc.apply_message(PgOutputMsg::Insert {
            rel_id: 16384,
            tuple: vec![
                TupleValue::Text("101".into()),
                TupleValue::Text("Bad Tenant".into()),
                TupleValue::Text("c".into()),
                TupleValue::Text("b".into()),
                TupleValue::Text("not-a-number".into()),
                TupleValue::Text("guide".into()),
                TupleValue::Text("active".into()),
                TupleValue::Text("2026".into()),
            ],
        });
        assert!(bad_tenant.is_err());

        // Unrecoverable UnchangedToast (unknown doc id + no old_tuple) must fail loudly!
        let bad_toast = proc.apply_message(PgOutputMsg::Update {
            rel_id: 16384,
            old_tuple: None,
            new_tuple: vec![
                TupleValue::Text("99999".into()),
                TupleValue::Text("Missing Toast".into()),
                TupleValue::Text("c".into()),
                TupleValue::UnchangedToast,
                TupleValue::Text("7".into()),
                TupleValue::Text("guide".into()),
                TupleValue::Text("active".into()),
                TupleValue::Text("2026".into()),
            ],
        });
        assert!(bad_toast.is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_table_isolation_and_soft_delete_rules() {
        let dir = std::env::temp_dir().join(format!("talon_pg_cdc_multi_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let pages_dir = dir.join("pages");
        let users_dir = dir.join("users");
        let ckpt = dir.join("lsn.checkpoint");

        let pages_eng =
            Arc::new(TalonEngine::create_empty(&pages_dir, IndexSchema::default()).unwrap());
        let users_eng =
            Arc::new(TalonEngine::create_empty(&users_dir, IndexSchema::default()).unwrap());
        let pages_reader = TalonEngine::open_read_only_live(&pages_dir).unwrap();
        let users_reader = TalonEngine::open_read_only_live(&users_dir).unwrap();

        let pages_map = TableMapping {
            schema: "public".into(),
            table: "pages".into(),
            soft_delete_col: Some("del".into()),
            row_predicate: None,
        };
        let users_map = TableMapping {
            schema: "public".into(),
            table: "users".into(),
            soft_delete_col: Some("del".into()),
            row_predicate: None,
        };

        let mut proc = CdcProcessor::new_multi(
            vec![(pages_map, Arc::clone(&pages_eng)), (users_map, Arc::clone(&users_eng))],
            Some(ckpt.clone()),
        )
        .unwrap();

        let make_rel = |rel_id: u32, name: &str| {
            let mut rel = vec![b'R'];
            rel.extend_from_slice(&rel_id.to_be_bytes());
            encode_cstr(&mut rel, "public");
            encode_cstr(&mut rel, name);
            rel.push(b'd');
            let cols = ["id", "title", "del"];
            rel.extend_from_slice(&(cols.len() as u16).to_be_bytes());
            for col in cols {
                rel.push(0);
                encode_cstr(&mut rel, col);
                let oid: u32 = if col == "id" { 20 } else { 25 };
                rel.extend_from_slice(&oid.to_be_bytes());
                rel.extend_from_slice(&(-1i32).to_be_bytes());
            }
            rel
        };
        proc.apply_raw_message(&make_rel(100, "pages")).unwrap();
        proc.apply_raw_message(&make_rel(200, "users")).unwrap();

        // Insert colliding PK id=1 in BOTH tables in one transaction, plus a soft-deleted row id=2.
        proc.apply_message(PgOutputMsg::Begin { final_lsn: 0, commit_ts_us: 0, xid: 1 }).unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 100,
            tuple: vec![
                TupleValue::Text("1".into()),
                TupleValue::Text("About Campus Page".into()),
                TupleValue::Text("f".into()),
            ],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 100,
            tuple: vec![
                TupleValue::Text("2".into()),
                TupleValue::Text("Deleted Draft Page".into()),
                TupleValue::Text("t".into()),
            ],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 200,
            tuple: vec![
                TupleValue::Text("1".into()),
                TupleValue::Text("Alicia Vanderbilt".into()),
                TupleValue::Text("f".into()),
            ],
        })
        .unwrap();
        let lsn1 = parse_lsn("0/2000100").unwrap();
        proc.apply_message(PgOutputMsg::Commit {
            flags: 0,
            commit_lsn: lsn1,
            end_lsn: lsn1,
            commit_ts_us: 0,
        })
        .unwrap();

        // Both indexes hold independent id=1 docs; soft-deleted id=2 was never indexed.
        assert_eq!(pages_reader.search_parsed("campus", 5).unwrap().hits.len(), 1);
        assert!(pages_reader.search_parsed("deleted", 5).unwrap().hits.is_empty());
        assert!(pages_reader.search_parsed("vanderbilt", 5).unwrap().hits.is_empty());
        assert_eq!(users_reader.search_parsed("vanderbilt", 5).unwrap().hits.len(), 1);
        assert!(users_reader.search_parsed("campus", 5).unwrap().hits.is_empty());
        assert_eq!(fs::read_to_string(&ckpt).unwrap(), "0/2000100");

        // Flip pages.id=1 to del='t' via UPDATE -> must emit Delete(1) in pages without touching users.id=1.
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 100,
            old_tuple: None,
            new_tuple: vec![
                TupleValue::Text("1".into()),
                TupleValue::Text("About Campus Page".into()),
                TupleValue::Text("t".into()),
            ],
        })
        .unwrap();
        assert!(pages_reader.search_parsed("campus", 5).unwrap().hits.is_empty());
        assert_eq!(users_reader.search_parsed("vanderbilt", 5).unwrap().hits.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_change_under_another_name_ends_it_and_each_name_is_asked_about_once() {
        let dir = std::env::temp_dir().join(format!("talon_pg_names_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let engine = Arc::new(
            TalonEngine::create_empty(&dir.join("index"), IndexSchema::default()).unwrap(),
        );
        let mapping =
            TableMapping { schema: "s".into(), table: "part".into(), ..TableMapping::default() };
        let position = dir.join("position");
        let entries = vec![(mapping, Arc::clone(&engine))];
        let mut proc = CdcProcessor::new_multi(entries, Some(position)).unwrap();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let asks = Arc::clone(&asked);
        proc.set_fetch_tree(Arc::new(move |rel_id| {
            asks.lock().unwrap().push(rel_id);
            // Those of a table that another group follows are of no interest.
            Ok(if rel_id == 99 { vec!["s.part".into(), "s.other".into()] } else { Vec::new() })
        }));
        let relation = |rel_id, name: &str| PgOutputMsg::Relation {
            rel_id,
            namespace: "s".into(),
            name: name.into(),
            replica_identity: b'd',
            columns: Vec::new(),
        };
        let begin = |lsn| PgOutputMsg::Begin { final_lsn: lsn, commit_ts_us: 0, xid: 1 };
        let commit =
            |lsn| PgOutputMsg::Commit { flags: 0, commit_lsn: lsn, end_lsn: lsn, commit_ts_us: 0 };
        let insert = |rel_id| PgOutputMsg::Insert { rel_id, tuple: Vec::new() };
        for lsn in 1..=100 {
            proc.apply_message(begin(lsn * 10)).unwrap();
            for rel_id in 1..=20 {
                proc.apply_message(relation(rel_id, &format!("foreign_{rel_id}"))).unwrap();
                proc.apply_message(insert(rel_id)).unwrap();
            }
            proc.apply_message(commit(lsn * 10)).unwrap();
        }
        assert_eq!(*asked.lock().unwrap(), (1..=20).collect::<Vec<u32>>());
        proc.end_session().unwrap();
        assert_eq!(proc.last_lsn(), 1000);

        proc.apply_message(begin(2000)).unwrap();
        proc.apply_message(relation(99, "whole")).unwrap();
        let e = proc.apply_message(insert(99)).unwrap_err().to_string();
        assert!(e.contains(START_OVER) && e.contains("s.part came under the name s.whole"), "{e}");
        proc.end_session().unwrap();
        assert_eq!(proc.last_lsn(), 1000);
        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_limit_is_on_disk_before_the_indexes_pass_it() {
        let dir = std::env::temp_dir().join(format!("talon_pg_limit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let engine =
            Arc::new(TalonEngine::create_empty(&dir.join("i"), IndexSchema::default()).unwrap());
        let map =
            TableMapping { schema: "public".into(), table: "t".into(), ..TableMapping::default() };
        let (file, position) = (dir.join("server"), dir.join("position"));
        let entries = vec![(map, Arc::clone(&engine))];
        let mut proc = CdcProcessor::new_multi(entries, Some(position.clone())).unwrap();
        proc.set_limit(file.clone(), "system 1".into(), 50).unwrap();
        let limit = || {
            let text = fs::read_to_string(&file).unwrap();
            text.strip_prefix("system 1 ").unwrap().parse::<u64>().unwrap()
        };
        assert_eq!(limit(), 50);
        let column = |name: &str| pgoutput::ColumnDef {
            flags: 0,
            name: name.into(),
            type_oid: if name == "id" { 20 } else { 25 },
            type_mod: -1,
        };
        proc.apply_message(PgOutputMsg::Relation {
            rel_id: 1,
            namespace: "public".into(),
            name: "t".into(),
            replica_identity: b'd',
            columns: vec![column("id"), column("title")],
        })
        .unwrap();
        let begin = |final_lsn| PgOutputMsg::Begin { final_lsn, commit_ts_us: 0, xid: 1 };
        let commit = |end_lsn| PgOutputMsg::Commit {
            flags: 0,
            commit_lsn: end_lsn,
            end_lsn,
            commit_ts_us: 0,
        };
        let row = |id: &str, title| vec![TupleValue::Text(id.into()), title];
        let title = || TupleValue::Text("title".into());

        // While it cannot be raised, nothing is written.
        fs::create_dir(dir.join("server.tmp")).unwrap();
        proc.apply_message(begin(90)).unwrap();
        proc.apply_message(PgOutputMsg::Insert { rel_id: 1, tuple: row("1", title()) }).unwrap();
        assert!(proc.apply_message(commit(100)).is_err());
        assert!(engine.get_doc(1).unwrap().is_none());
        fs::remove_dir(dir.join("server.tmp")).unwrap();

        proc.apply_message(begin(90)).unwrap();
        proc.apply_message(PgOutputMsg::Insert { rel_id: 1, tuple: row("1", title()) }).unwrap();
        proc.apply_message(commit(100)).unwrap();
        assert!(engine.get_doc(1).unwrap().is_some() && limit() > 100);
        proc.end_session().unwrap();
        assert_eq!((limit(), proc.last_lsn()), (100, 100));

        // A row that is read from the table may have changes from up to where the log then ended.
        proc.set_fetch_row(Arc::new(|_, _, _, _| {
            Ok((Some(DocInput { id: 2, title: "newer".into(), ..DocInput::default() }), 900))
        }));
        proc.apply_message(begin(290)).unwrap();
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 1,
            old_tuple: None,
            new_tuple: row("2", TupleValue::UnchangedToast),
        })
        .unwrap();
        proc.apply_message(commit(300)).unwrap();
        assert!(engine.get_doc(2).unwrap().is_some() && limit() > 900);
        proc.end_session().unwrap();
        assert_eq!((limit(), proc.last_lsn()), (900, 300));

        // Also when the row was gone by then, and nothing is written: the change was left out for that.
        proc.set_fetch_row(Arc::new(|_, _, _, _| Ok((None, 950))));
        proc.apply_message(begin(390)).unwrap();
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 1,
            old_tuple: None,
            new_tuple: row("3", TupleValue::UnchangedToast),
        })
        .unwrap();
        proc.apply_message(commit(400)).unwrap();
        proc.end_session().unwrap();
        assert_eq!((limit(), proc.last_lsn()), (950, 400));

        // An index is emptied before the transaction ends.
        proc.apply_message(begin(990)).unwrap();
        proc.apply_message(PgOutputMsg::Truncate { rel_ids: vec![1] }).unwrap();
        assert!(engine.get_doc(1).unwrap().is_none() && limit() > 990);
        proc.end_session().unwrap();
        assert!(limit() > 990 && proc.last_lsn() == 400);
        // A server that took over where the record of the commit begins does not have the transaction.
        let other = dir.join("other");
        proc.set_limit(other.clone(), "system 1".into(), 990).unwrap();
        proc.apply_message(begin(990)).unwrap();
        proc.apply_message(PgOutputMsg::Truncate { rel_ids: vec![1] }).unwrap();
        let text = fs::read_to_string(&other).unwrap();
        assert!(text.rsplit_once(' ').unwrap().1.parse::<u64>().unwrap() > 990, "{text}");
        proc.set_limit(file.clone(), "system 1".into(), 990).unwrap();
        // The server sends it again.
        proc.begin_session();
        proc.apply_message(begin(990)).unwrap();
        proc.apply_message(PgOutputMsg::Truncate { rel_ids: vec![1] }).unwrap();
        proc.apply_message(commit(1000)).unwrap();
        proc.end_session().unwrap();
        // Past where its record begins, which is lost as a whole or not at all.
        assert_eq!((limit(), proc.last_lsn()), (991, 1000));
        assert_eq!(fs::read_to_string(&position).unwrap(), format_lsn(1000));
        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A transaction on a followed table and on one that a followed query reads is written at once, but its
    /// position waits for the reading.
    #[test]
    fn the_limit_stays_past_a_write_whose_position_waits() {
        use talonsearch_cdc_common::followed::{Dialect, FollowedTable};
        let dir = std::env::temp_dir().join(format!("talon_pg_waits_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let index = |name: &str| {
            Arc::new(TalonEngine::create_empty(&dir.join(name), IndexSchema::default()).unwrap())
        };
        let (direct, by_query) = (index("direct"), index("by_query"));
        let map =
            TableMapping { schema: "public".into(), table: "t".into(), ..TableMapping::default() };
        let file = dir.join("server");
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&direct))], None).unwrap();
        proc.set_limit(file.clone(), "system 1".into(), 50).unwrap();
        let hour = Duration::from_secs(3600);
        proc.follow_query(FollowedQuery {
            engine: Arc::clone(&by_query),
            query: "SELECT id, title FROM u".into(),
            dialect: Dialect::Postgres,
            tables: vec![FollowedTable {
                schema: "public".into(),
                table: "u".into(),
                column: "id".into(),
            }],
            compare: Arc::new(|_| Ok(true)),
            compare_every: hour,
            compare_in: hour,
        });
        for (rel_id, name) in [(1, "t"), (2, "u")] {
            let column = |name: &str| pgoutput::ColumnDef {
                flags: u8::from(name == "id"),
                name: name.into(),
                type_oid: if name == "id" { 20 } else { 25 },
                type_mod: -1,
            };
            proc.apply_message(PgOutputMsg::Relation {
                rel_id,
                namespace: "public".into(),
                name: name.into(),
                replica_identity: b'd',
                columns: vec![column("id"), column("title")],
            })
            .unwrap();
        }
        proc.apply_message(PgOutputMsg::Begin { final_lsn: 990, commit_ts_us: 0, xid: 1 }).unwrap();
        for rel_id in [1, 2] {
            let tuple = ["1", "title"].map(|text| TupleValue::Text(text.into())).into();
            proc.apply_message(PgOutputMsg::Insert { rel_id, tuple }).unwrap();
        }
        let commit =
            PgOutputMsg::Commit { flags: 0, commit_lsn: 990, end_lsn: 1000, commit_ts_us: 0 };
        proc.apply_message(commit).unwrap();
        assert!(direct.get_doc(1).unwrap().is_some() && by_query.get_doc(1).unwrap().is_none());
        // The connection ends before the document is read.
        proc.end_session().unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!((text.as_str(), proc.last_lsn()), ("system 1 1000", 0));
        drop((proc, direct, by_query));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn where_predicate_skips_excluded_inserts_and_handles_update_transitions() {
        let dir = std::env::temp_dir().join(format!("talon_pg_where_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let idx_dir = dir.join("articles");
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title", "body": "text"}}"#).unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&idx_dir, schema).unwrap());
        let pred = RowPredicate::from_json(&serde_json::json!({
            "published": true,
            "status": ["active", "pending"],
            "archived_at": {"exists": false},
            "region": {"not": "blocked"}
        }))
        .unwrap();
        let map = TableMapping {
            schema: "public".into(),
            table: "articles".into(),
            soft_delete_col: Some("deleted_at".into()),
            row_predicate: Some(pred),
        };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();

        let col = |name: &str, oid| pgoutput::ColumnDef {
            flags: 0,
            name: name.into(),
            type_oid: oid,
            type_mod: -1,
        };
        proc.apply_message(PgOutputMsg::Relation {
            rel_id: 10,
            namespace: "public".into(),
            name: "articles".into(),
            replica_identity: b'd',
            columns: vec![
                col("id", 20),
                col("title", 25),
                col("body", 25),
                col("published", 16),
                col("status", 25),
                col("archived_at", 25),
                col("region", 25),
                col("deleted_at", 25),
            ],
        })
        .unwrap();

        let tuple = |id: &str,
                     title: &str,
                     body: TupleValue,
                     published: &str,
                     status: &str,
                     archived: Option<&str>,
                     region: Option<&str>,
                     deleted: Option<&str>| {
            vec![
                TupleValue::Text(id.into()),
                TupleValue::Text(title.into()),
                body,
                TupleValue::Text(published.into()),
                TupleValue::Text(status.into()),
                archived.map_or(TupleValue::Null, |s| TupleValue::Text(s.into())),
                region.map_or(TupleValue::Null, |s| TupleValue::Text(s.into())),
                deleted.map_or(TupleValue::Null, |s| TupleValue::Text(s.into())),
            ]
        };

        // Excluded INSERT (published = 'f') is skipped; matching INSERT (region = NULL passes `not`) is indexed.
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 10,
            tuple: tuple(
                "1",
                "Draft Post",
                TupleValue::Text("hidden".into()),
                "f",
                "active",
                None,
                None,
                None,
            ),
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 10,
            tuple: tuple(
                "2",
                "Live Post",
                TupleValue::Text("visible".into()),
                "t",
                "active",
                None,
                None,
                None,
            ),
        })
        .unwrap();
        assert!(engine.get_doc(1).unwrap().is_none());
        assert!(engine.get_doc(2).unwrap().is_some());
        assert_eq!(proc.stats.inserts, 1);

        // UPDATE match -> non-match (status -> 'archived') deletes id=2 from index.
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 10,
            old_tuple: None,
            new_tuple: tuple(
                "2",
                "Live Post",
                TupleValue::Text("visible".into()),
                "t",
                "archived",
                None,
                None,
                None,
            ),
        })
        .unwrap();
        assert!(engine.get_doc(2).unwrap().is_none());
        assert_eq!(proc.stats.deletes, 1);

        // UPDATE non-match -> match (published 'f' -> 't') inserts id=1 into index.
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 10,
            old_tuple: None,
            new_tuple: tuple(
                "1",
                "Published Post",
                TupleValue::Text("now live".into()),
                "t",
                "pending",
                None,
                Some("us"),
                None,
            ),
        })
        .unwrap();
        assert_eq!(engine.get_doc(1).unwrap().unwrap().title, "Published Post");
        assert_eq!(proc.stats.updates, 1);

        // UPDATE with UnchangedToast on a `where` column without fetch_row fails loudly instead of treating as NULL.
        let mut toast_where = tuple(
            "1",
            "Published Post",
            TupleValue::Text("now live".into()),
            "t",
            "active",
            None,
            Some("us"),
            None,
        );
        toast_where[4] = TupleValue::UnchangedToast;
        assert!(proc
            .apply_message(PgOutputMsg::Update {
                rel_id: 10,
                old_tuple: None,
                new_tuple: toast_where.clone(),
            })
            .is_err());

        // With fetch_row configured, UnchangedToast on a `where` column delegates to live row fetch
        // and deletes when the row no longer satisfies `where`.
        proc.set_fetch_row(Arc::new(|_, _, _, _| Ok((None, 0))));
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 10,
            old_tuple: None,
            new_tuple: toast_where,
        })
        .unwrap();
        assert!(engine.get_doc(1).unwrap().is_none());

        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unpublished_or_generated_where_column_uses_fetch_row_fallback() {
        let dir = std::env::temp_dir().join(format!("talon_pg_where_gen_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // `is_visible` is BOTH mapped in `fields` AND referenced in `where`.
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title", "is_visible": "text"}}"#)
                .unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
        let pred =
            RowPredicate::from_json(&serde_json::json!({"published": true, "is_visible": true}))
                .unwrap();
        let map = TableMapping {
            schema: "public".into(),
            table: "articles".into(),
            soft_delete_col: None,
            row_predicate: Some(pred),
        };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        let col = |name: &str, oid| pgoutput::ColumnDef {
            flags: 0,
            name: name.into(),
            type_oid: oid,
            type_mod: -1,
        };
        // `is_visible` is omitted from WAL Relation (e.g. PG 16 generated column or column list).
        proc.apply_message(PgOutputMsg::Relation {
            rel_id: 20,
            namespace: "public".into(),
            name: "articles".into(),
            replica_identity: b'd',
            columns: vec![col("id", 20), col("title", 25), col("published", 16)],
        })
        .unwrap();

        // Without fetch_row, matching present columns fail loudly instead of crashing in Relation.
        let err = proc
            .apply_message(PgOutputMsg::Insert {
                rel_id: 20,
                tuple: vec![
                    TupleValue::Text("1".into()),
                    TupleValue::Text("Gen Doc".into()),
                    TupleValue::Text("t".into()),
                ],
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("omitted from the WAL relation"), "{err}");

        // When a present `where` column already fails (`published = f`), it skips without fetching.
        let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fetch_count = Arc::clone(&fetches);
        let visible = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let is_vis = Arc::clone(&visible);
        proc.set_fetch_row(Arc::new(move |_, reader, key, _| {
            fetch_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let cols = [
                Column { name: "id".into(), kind: ColumnKind::Number },
                Column { name: "title".into(), kind: ColumnKind::Text },
                Column { name: "published".into(), kind: ColumnKind::Bool },
                Column { name: "is_visible".into(), kind: ColumnKind::Bool },
            ];
            let layout = reader.layout("articles", &cols, false)?;
            let vis = if is_vis.load(std::sync::atomic::Ordering::Relaxed) { "t" } else { "f" };
            let title = format!("Fetched {key}");
            let values = [key, title.as_str(), "t", vis];
            let cell = |i: usize| Some(Cow::Borrowed(values[i]));
            if reader.is_excluded(&layout, cell) {
                Ok((None, 0))
            } else {
                Ok((Some(reader.read_doc(&layout, cell)?), 0))
            }
        }));
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 20,
            tuple: vec![
                TupleValue::Text("9".into()),
                TupleValue::Text("Draft".into()),
                TupleValue::Text("f".into()),
            ],
        })
        .unwrap();
        assert_eq!(fetches.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(engine.get_doc(9).unwrap().is_none());

        // Matching present columns delegate to fetch_row: INSERT upserts with fetched `is_visible`.
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 20,
            tuple: vec![
                TupleValue::Text("1".into()),
                TupleValue::Text("Gen Doc".into()),
                TupleValue::Text("t".into()),
            ],
        })
        .unwrap();
        assert_eq!(fetches.load(std::sync::atomic::Ordering::Relaxed), 1);
        let doc = engine.get_doc(1).unwrap().unwrap();
        assert_eq!(doc.title, "Fetched 1");
        let extra: serde_json::Value = serde_json::from_str(&doc.extra).unwrap();
        assert_eq!(extra["is_visible"], serde_json::json!(true), "extra={}", doc.extra);

        // UPDATE when generated column transitions to non-matching deletes doc via fetch_row returning None.
        visible.store(false, std::sync::atomic::Ordering::Relaxed);
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 20,
            old_tuple: None,
            new_tuple: vec![
                TupleValue::Text("1".into()),
                TupleValue::Text("Gen Doc".into()),
                TupleValue::Text("t".into()),
            ],
        })
        .unwrap();
        assert!(engine.get_doc(1).unwrap().is_none());

        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn excluded_row_with_unusable_negative_id_never_stalls_pg_replication() {
        let dir = std::env::temp_dir().join(format!("talon_pg_neg_id_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title"}}"#).unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
        let pred = RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap();
        let map = TableMapping {
            schema: "public".into(),
            table: "articles".into(),
            soft_delete_col: None,
            row_predicate: Some(pred),
        };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        let col = |name: &str, oid| pgoutput::ColumnDef {
            flags: 0,
            name: name.into(),
            type_oid: oid,
            type_mod: -1,
        };
        proc.apply_message(PgOutputMsg::Relation {
            rel_id: 30,
            namespace: "public".into(),
            name: "articles".into(),
            replica_identity: b'd',
            columns: vec![col("id", 20), col("title", 25), col("published", 16)],
        })
        .unwrap();
        let row = |id: &str, title: &str, pub_flag: &str| {
            vec![
                TupleValue::Text(id.into()),
                TupleValue::Text(title.into()),
                TupleValue::Text(pub_flag.into()),
            ]
        };

        // Excluded negative-ID draft can be inserted, updated, and deleted without error.
        proc.apply_message(PgOutputMsg::Insert { rel_id: 30, tuple: row("-1", "Draft", "f") })
            .unwrap();
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 30,
            old_tuple: Some(row("-1", "Draft", "f")),
            new_tuple: row("-1", "Draft v2", "f"),
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Delete {
            rel_id: 30,
            key_tuple: vec![TupleValue::Text("-1".into()), TupleValue::Null, TupleValue::Null],
        })
        .unwrap();

        // Subsequent matching row is applied normally.
        proc.apply_message(PgOutputMsg::Insert { rel_id: 30, tuple: row("42", "Published", "t") })
            .unwrap();
        assert_eq!(engine.get_doc(42).unwrap().unwrap().title, "Published");

        // Transitioning a previously indexed row (id=42) to an excluded negative ID deletes id=42,
        // even under REPLICA IDENTITY DEFAULT where `old_tuple` carries only the key column.
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 30,
            old_tuple: Some(vec![
                TupleValue::Text("42".into()),
                TupleValue::Null,
                TupleValue::Null,
            ]),
            new_tuple: row("-1", "Archived", "f"),
        })
        .unwrap();
        assert!(engine.get_doc(42).unwrap().is_none());

        // A matching row with `-1` still fails loudly on invalid ID.
        let err = proc
            .apply_message(PgOutputMsg::Insert { rel_id: 30, tuple: row("-1", "Bad Live", "t") })
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be a valid ID"), "{err}");

        // A key-only DELETE (or old_tuple UPDATE) missing the configured document ID column
        // (NULL cell, e.g. replica identity switched from FULL to DEFAULT) MUST fail loudly even
        // when `source.where` is configured.
        let del_err = proc
            .apply_message(PgOutputMsg::Delete {
                rel_id: 30,
                key_tuple: vec![TupleValue::Null, TupleValue::Null, TupleValue::Null],
            })
            .unwrap_err()
            .to_string();
        assert!(del_err.contains("row has no `id`"), "{del_err}");

        let upd_err = proc
            .apply_message(PgOutputMsg::Update {
                rel_id: 30,
                old_tuple: Some(vec![TupleValue::Null, TupleValue::Null, TupleValue::Null]),
                new_tuple: row("99", "Updated", "t"),
            })
            .unwrap_err()
            .to_string();
        assert!(upd_err.contains("row has no `id`"), "{upd_err}");

        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }
}
