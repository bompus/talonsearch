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
use talonsearch_core::{now_unix_ms, WriterHealthState};

/// Reads one row's current document from the database, or `None` when the row is gone.
/// The number is that of the transaction whose change needs it, which the answer must include. With the row
/// comes a position in the server's log that is not before any change in it, also when the row cannot be a
/// document, which is the error inside.
pub type FetchRow = Arc<
    dyn Fn(&TableMapping, &RowReader, &str, u32) -> io::Result<(io::Result<Option<DocInput>>, u64)>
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

/// `(column_name, Option<(position, type_oid, type_mod)>)` for each `source.where` column in a
/// WAL `Relation` message.
type WhereColSig = Vec<(String, Option<(usize, u32, i32)>)>;

/// A mapped relation: where its rows go and how to read them.
#[derive(Debug, Clone)]
struct ResolvedRelation {
    /// Position in `mapping_list`.
    mapping: usize,
    engine_idx: usize,
    reader: Arc<RowReader>,
    layout: RowLayout,
    /// `true` when a mapped, `soft_delete`, or `source.where` column is omitted from the WAL
    /// `Relation` (for example, a PostgreSQL stored generated column or publication column list),
    /// requiring `fetch_row` to evaluate it from the live table.
    missing_filter_col: bool,
    /// PostgreSQL `REPLICA IDENTITY` flag (`b'f'` = FULL, `b'd'` = DEFAULT, etc.).
    replica_identity: u8,
    /// Column-definition signature for each `source.where` column in the WAL `Relation`, used to
    /// detect column-definition changes (including `type_mod` rewrites such as `numeric(6,2)` ->
    /// `numeric(6,1)`) across repeated `Relation` messages.
    where_col_sig: WhereColSig,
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
    fetch_cols: Option<FetchCols>,
    /// The relations whose name is none of ours, each asked about once: what is wrong with a change of it,
    /// if anything.
    foreign: FxHashMap<u32, Option<String>>,
    look: Option<Look>,
    looked_at: Instant,
    /// The number of the open transaction.
    xid: u32,
    /// The OIDs of the tables whose rows the indexes have, by `schema.table`.
    oids: FxHashMap<String, u32>,
    /// Known SQL catalog column names per `schema.table` so optional default mapped fields that
    /// exist on the SQL table (such as stored generated `title`) but are omitted from pgoutput WAL
    /// trigger `fetch_row` fallback rather than being silently dropped.
    table_columns: FxHashMap<String, Vec<String>>,
    pub(crate) heartbeat_every: Duration,
    pub(crate) peer_probe_after: Duration,
    pub(crate) peer_liveness_timeout: Duration,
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

/// Reads the current non-dropped SQL column names of `schema.table` (visible at `xid`, or
/// immediately when `xid == 0`) so WAL `Relation` messages that omit optional default mapped
/// columns (for example, a newly added stored generated `title`) refresh catalog knowledge before
/// deciding whether to defer to `fetch_row`.
pub type FetchCols = Arc<dyn Fn(&str, &str, u32) -> io::Result<Vec<String>> + Send + Sync>;

/// Looks at the publication. An error that `START_OVER` begins says that it leaves something out.
pub type Look = Arc<dyn Fn() -> io::Result<()> + Send + Sync>;

/// How often to look. What is left out in between and put back is not noticed.
const LOOK_EVERY: Duration = Duration::from_secs(60);

/// How often to refresh `heartbeat_ms` during long transactions without advancing `last_sync_ms`.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
/// Idle duration without a server replication frame before sending a standby probe (`reply_requested = true`).
const PEER_PROBE_AFTER: Duration = Duration::from_secs(10);
/// Maximum silence from the PostgreSQL replication peer before timing out (`TimedOut`) into the stale/reconnect path.
const PEER_LIVENESS_TIMEOUT: Duration = Duration::from_secs(20);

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
            fetch_cols: None,
            foreign: FxHashMap::default(),
            look: None,
            looked_at: Instant::now(),
            xid: 0,
            oids: FxHashMap::default(),
            table_columns: FxHashMap::default(),
            heartbeat_every: HEARTBEAT_EVERY,
            peer_probe_after: PEER_PROBE_AFTER,
            peer_liveness_timeout: PEER_LIVENESS_TIMEOUT,
            stats: CdcStats { last_lsn, ..CdcStats::default() },
        })
    }

    #[cfg(test)]
    pub(crate) fn set_heartbeat_every(&mut self, every: Duration) {
        self.heartbeat_every = every;
    }

    #[cfg(test)]
    pub(crate) fn set_peer_probe_after(&mut self, after: Duration) {
        self.peer_probe_after = after;
    }

    #[cfg(test)]
    pub(crate) fn set_peer_liveness_timeout(&mut self, timeout: Duration) {
        self.peer_liveness_timeout = timeout;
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

    /// Sets how to refresh a table's SQL catalog column names when a WAL `Relation` omits optional
    /// default mapped columns.
    pub fn set_fetch_cols(&mut self, f: FetchCols) {
        self.fetch_cols = Some(f);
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

    /// Records the SQL catalog column names of `schema.table` so optional default mapped columns
    /// present on the table (such as a stored generated `title`) but omitted from WAL `Relation`
    /// messages defer to `fetch_row` instead of being silently skipped.
    pub fn set_table_columns(&mut self, schema: &str, table: &str, cols: Vec<String>) {
        self.table_columns.insert(format!("{schema}.{table}"), cols);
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

    pub(crate) fn current_lsn(&self) -> u64 {
        self.applied.max(self.stats.last_lsn)
    }

    /// Publishes live writer health/staleness metadata into every managed engine's `state.shm`
    /// under each writer's health mutex. Every engine updates `heartbeat_ms` and `source_lsn`,
    /// while ONLY engines with `synced[idx] == true` advance `last_sync_ms`.
    /// Sticky comparison failures remain `Stale` across commits and stream reconnects until
    /// reconciliation succeeds.
    pub(crate) fn publish_health(&self, synced: &[bool]) {
        let now = now_unix_ms();
        let lsn = self.current_lsn();
        let cursor = (lsn > 0).then_some(lsn);
        for (idx, engine) in self.targets.engines().iter().enumerate() {
            let sync_completed = synced.get(idx).copied().unwrap_or(false);
            engine.record_stream_health(
                true,
                WriterHealthState::Ready,
                now,
                sync_completed,
                cursor,
            );
        }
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
        let had_unread = self.targets.is_unread();
        let seen = &self.unread_xids;
        self.targets.read_followed(&mut wire::Rows { source, seen, limit: self.limit.as_mut() })?;
        let synced = self.targets.take_synced();
        if !self.targets.is_unread() && had_unread {
            self.unread_xids.clear();
            let at = std::mem::take(&mut self.after_reading);
            self.arrived(at)?;
            self.publish_health(&synced);
        } else if synced.iter().any(|&s| s) {
            self.publish_health(&synced);
        }
        Ok(())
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
            PgOutputMsg::Relation { rel_id, namespace, name, replica_identity, columns } => {
                // It may be mapped under the name it had until now.
                let prev_rel = self.relations.remove(&rel_id);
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
                    let reader = Arc::clone(reader);
                    let where_col_sig: WhereColSig =
                        reader.row_predicate().map_or_default(|pred| {
                            pred.iter()
                                .map(|(col_name, _)| {
                                    let found = columns
                                        .iter()
                                        .enumerate()
                                        .find(|(_, c)| c.name == *col_name)
                                        .map(|(i, c)| (i, c.type_oid, c.type_mod));
                                    (col_name.to_owned(), found)
                                })
                                .collect()
                        });
                    let has_where = reader.row_predicate().is_some();
                    if has_where
                        && prev_rel.as_ref().is_some_and(|prev| prev.where_col_sig != where_col_sig)
                    {
                        // Use START_OVER so the follower establishes a fresh replication boundary
                        // instead of resuming an older checkpoint that could replay pre-DDL rows.
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("{START_OVER} {key} altered a `where` column"),
                        ));
                    }
                    let have: Vec<Column> = columns
                        .iter()
                        .map(|c| Column { name: c.name.clone(), kind: pg_kind(c.type_oid) })
                        .collect();
                    if reader.has_row_filter() && reader.has_missing_optional_column(&have, false) {
                        if let Some(fetch_cols) = &self.fetch_cols {
                            let fresh = fetch_cols(&namespace, &name, self.xid)?;
                            self.table_columns.insert(key.clone(), fresh);
                        }
                    }
                    let (layout, missing_filter_col) = reader.layout_allowing_missing_filters(
                        &format!("relation {key}"),
                        &have,
                        false,
                        self.table_columns.get(&key).map(Vec::as_slice),
                    )?;
                    if has_where
                        && replica_identity != b'f'
                        && columns[layout.id_index()].flags & 1 == 0
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("{START_OVER} {}", no_identity(&namespace, &name)),
                        ));
                    }
                    self.relations.insert(
                        rel_id,
                        ResolvedRelation {
                            mapping,
                            engine_idx,
                            reader,
                            layout,
                            missing_filter_col,
                            replica_identity,
                            where_col_sig,
                        },
                    );
                    if has_where {
                        // Re-check catalog identity (`attnum`, `atttypid`) immediately when a
                        // filtered table announces a `Relation`, catching DROP+ADD column under
                        // the same table OID, name, position, and type before applying rows.
                        self.look_again()?;
                    }
                }
            }
            PgOutputMsg::Insert { rel_id, tuple } => {
                self.require_own_name(rel_id)?;
                self.note_row(rel_id, &[&tuple], false);
                if let Some((engine_idx, check)) = self.check_row_inclusion(rel_id, &tuple, None) {
                    match check {
                        RowCheck::Exclude => {}
                        RowCheck::Include => {
                            let doc = self.tuple_to_doc(rel_id, &tuple, None, None);
                            if let Some(doc) = self.or_skip(rel_id, doc)? {
                                self.write(engine_idx, DocOp::Upsert(doc))?;
                                self.stats.inserts += 1;
                            }
                        }
                        RowCheck::NeedsFetch => {
                            let doc = self.fetch_live_doc(rel_id, &tuple, None);
                            if let Some(doc) = self.or_skip(rel_id, doc)? {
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
                        let is_full_image =
                            self.relations.get(&rel_id).is_some_and(|r| r.replica_identity == b'f');
                        if is_full_image
                            && old_tuple.as_deref().is_some_and(|old| {
                                self.check_row_inclusion(rel_id, old, None)
                                    == Some((engine_idx, RowCheck::Exclude))
                            })
                        {
                            // Under REPLICA IDENTITY FULL, both old and new rows were excluded, so
                            // this row was never indexed and must not emit a delete.
                            return Ok(());
                        }
                        let new_id = self.new_id(rel_id, &new_tuple, old_tuple.is_some())?;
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
                        let new_id =
                            self.extract_engine_and_id(rel_id, &new_tuple, old_tuple.as_deref());
                        let Some((_, new_id)) = self.or_skip(rel_id, new_id)? else {
                            if let Some(old_id) = old_id {
                                self.write(engine_idx, DocOp::Delete(old_id))?;
                            }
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
                        );
                        let new_doc = self.or_skip(rel_id, new_doc)?;
                        if let Some(old_id) = changed_old_id {
                            self.write(engine_idx, DocOp::Delete(old_id))?;
                        }
                        if let Some(doc) = new_doc {
                            self.write(engine_idx, DocOp::Upsert(doc))?;
                            self.stats.updates += 1;
                        } else {
                            self.write(engine_idx, DocOp::Delete(new_id))?;
                        }
                    }
                    RowCheck::NeedsFetch => {
                        let fetched = self.fetch_live_doc(rel_id, &new_tuple, old_tuple.as_deref());
                        let fetched = self.or_skip(rel_id, fetched)?;
                        let new_id = self.new_id(rel_id, &new_tuple, old_tuple.is_some())?;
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
                let deferred = self.targets.is_unread();
                if deferred {
                    self.unread_xids.push(self.xid);
                }
                self.arrived(end_lsn)?;
                let synced = self.targets.take_synced();
                self.publish_health(&synced);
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
        old_tuple: Option<&[TupleValue]>,
    ) -> io::Result<Option<(usize, DocRef)>> {
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        let at = rel.layout.id_index();
        if matches!(tuple.get(at), Some(TupleValue::UnchangedToast))
            && current_cell(tuple, old_tuple, at).is_none()
        {
            let m = &self.targets.mappings()[rel.mapping];
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                no_identity(&m.schema, &m.table),
            ));
        }
        let id = rel.reader.read_id(&rel.layout, |i| current_cell(tuple, old_tuple, i))?;
        Ok(Some((rel.engine_idx, id)))
    }

    /// Counts a row that cannot become a document, for which this is `None`.
    fn or_skip<T>(&self, rel_id: u32, of_row: io::Result<Option<T>>) -> io::Result<Option<T>> {
        of_row.or_else(|e| {
            let Some(rel) = self.relations.get(&rel_id) else { return Err(e) };
            let m = &self.targets.mappings()[rel.mapping];
            m.skipped.skip(&format!("{}.{}", m.schema, m.table), e).map(|()| None)
        })
    }

    /// Extracts `(engine_idx, id)` for a replica-identity old or delete tuple.
    ///
    /// An ID that is there and that no document can have (such as `-1` in an index of whole numbers) was
    /// never indexed, which is `Ok(None)`. A missing or NULL ID cell (for example when `REPLICA IDENTITY`
    /// omits the configured document ID column) returns an error so deletes cannot be silently dropped,
    /// except where the whole row came.
    fn extract_representable_id(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
    ) -> io::Result<Option<(usize, DocRef)>> {
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        let has_cell = cell(tuple, rel.layout.id_index()).is_some() || rel.replica_identity == b'f';
        match rel.reader.read_id(&rel.layout, |i| cell(tuple, i)) {
            Ok(id) => Ok(Some((rel.engine_idx, id))),
            Err(_) if has_cell => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The ID of the new version of a row, if it has one. When it did not come, that is an error, unless the
    /// old version came too, which then says what document to delete.
    fn new_id(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
        has_old: bool,
    ) -> io::Result<Option<DocRef>> {
        let at = self.relations.get(&rel_id).map(|rel| rel.layout.id_index());
        let is_null = matches!(at.and_then(|at| tuple.get(at)), Some(TupleValue::Null));
        match self.extract_representable_id(rel_id, tuple) {
            Err(_) if has_old || is_null => Ok(None),
            id => Ok(id?.map(|(_, id)| id)),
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
        let Some(key) = current_cell(tuple, old_tuple, rel.layout.id_index()) else {
            // Says why the row has no ID, by which it could be read.
            return self.extract_engine_and_id(rel_id, tuple, old_tuple).map(|_| None);
        };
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
        doc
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
        let Some((engine_idx, id)) = self.extract_engine_and_id(rel_id, tuple, old_tuple)? else {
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
                doc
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
            ..TableMapping::default()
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

        // A row with a malformed tenant_id is left out instead of coercing to tenant 0!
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
        bad_tenant.unwrap();
        assert!(engine.get_doc(101).unwrap().is_none());
        assert_eq!(proc.targets.mappings()[0].skipped.count(), 1);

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
            ..TableMapping::default()
        };
        let users_map = TableMapping {
            schema: "public".into(),
            table: "users".into(),
            soft_delete_col: Some("del".into()),
            row_predicate: None,
            ..TableMapping::default()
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
            Ok((Ok(Some(DocInput { id: 2, title: "newer".into(), ..DocInput::default() })), 900))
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
        proc.set_fetch_row(Arc::new(|_, _, _, _| Ok((Ok(None), 950))));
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

        // And when it could not be a document any more.
        proc.set_fetch_row(Arc::new(|_, reader, _, _| {
            let columns = [("id", ColumnKind::Number), ("title", ColumnKind::Text)]
                .map(|(name, kind)| Column { name: name.into(), kind });
            let layout = reader.layout("t", &columns, false)?;
            Ok((reader.read_doc(&layout, |_| None).map(Some), 960))
        }));
        proc.apply_message(begin(390)).unwrap();
        let tuple = row("3", TupleValue::UnchangedToast);
        proc.apply_message(PgOutputMsg::Update { rel_id: 1, old_tuple: None, new_tuple: tuple })
            .unwrap();
        proc.apply_message(commit(400)).unwrap();
        proc.end_session().unwrap();
        assert_eq!((limit(), proc.last_lsn()), (960, 400));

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
            skipped: talonsearch_cdc_common::SkippedRows::default(),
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
    fn commit_publishes_ready_health_and_lsn_without_clearing_stale_override() {
        let dir = std::env::temp_dir().join(format!("talon_pg_health_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let engine = Arc::new(TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap());
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let map =
            TableMapping { schema: "public".into(), table: "t".into(), ..TableMapping::default() };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();

        // Stream acceptance preserves a seeded last_sync_ms while updating heartbeat_ms.
        engine.set_writer_health(WriterHealthState::Stale, 100, 1_234_567, 0x1000);
        proc.publish_health(&[]);
        let accepted = reader.writer_health().unwrap();
        assert_eq!(accepted.state, WriterHealthState::Ready);
        assert_eq!(accepted.last_sync_ms, 1_234_567);
        assert!(accepted.heartbeat_ms >= 100);

        let col = |name: &str| pgoutput::ColumnDef {
            flags: u8::from(name == "id"),
            name: name.into(),
            type_oid: if name == "id" { 20 } else { 25 },
            type_mod: -1,
        };
        proc.apply_message(PgOutputMsg::Relation {
            rel_id: 1,
            namespace: "public".into(),
            name: "t".into(),
            replica_identity: b'd',
            columns: vec![col("id"), col("title")],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Begin { final_lsn: 0x2000, commit_ts_us: 0, xid: 1 })
            .unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 1,
            tuple: vec![TupleValue::Text("1".into()), TupleValue::Text("mug".into())],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Commit {
            flags: 0,
            commit_lsn: 0x2000,
            end_lsn: 0x2040,
            commit_ts_us: 0,
        })
        .unwrap();

        let h = reader.writer_health().expect("commit must publish writer health");
        assert_eq!(h.state, WriterHealthState::Ready);
        assert!(h.heartbeat_ms > 0);
        assert!(h.last_sync_ms > 1_234_567);
        assert_eq!(h.source_lsn, 0x2040);

        // Sticky comparison failure survives both commits and stream reconnects until comparison succeeds.
        engine.record_comparison_health(false, h.heartbeat_ms + 1);
        proc.apply_message(PgOutputMsg::Commit {
            flags: 0,
            commit_lsn: 0x3000,
            end_lsn: 0x3080,
            commit_ts_us: 0,
        })
        .unwrap();
        let h2 = reader.writer_health().unwrap();
        assert_eq!(h2.state, WriterHealthState::Stale);
        assert_eq!(h2.source_lsn, 0x3080);

        // Reconnect heartbeat must NOT clear comparison_stale and must preserve last_sync_ms.
        engine.record_stream_health(
            false,
            WriterHealthState::Stale,
            h2.heartbeat_ms + 1,
            false,
            None,
        );
        proc.publish_health(&[]);
        let h3 = reader.writer_health().unwrap();
        assert_eq!(h3.state, WriterHealthState::Stale);
        assert_eq!(h3.last_sync_ms, h2.last_sync_ms);

        // Successful comparison restores Ready and advances last_sync_ms.
        engine.record_comparison_health(true, h3.last_sync_ms + 50);
        let h4 = reader.writer_health().unwrap();
        assert_eq!(h4.state, WriterHealthState::Ready);
        assert_eq!(h4.last_sync_ms, h3.last_sync_ms + 50);

        drop((proc, reader, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_engine_last_sync_ms_ignores_unrelated_commits_and_isolates_indexes() {
        let root = std::env::temp_dir().join(format!("talon_pg_two_idx_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let eng0 = Arc::new(
            TalonEngine::create_empty(&root.join("idx0"), IndexSchema::default()).unwrap(),
        );
        let eng1 = Arc::new(
            TalonEngine::create_empty(&root.join("idx1"), IndexSchema::default()).unwrap(),
        );
        let r0 = TalonEngine::open_read_only_live(&root.join("idx0")).unwrap();
        let r1 = TalonEngine::open_read_only_live(&root.join("idx1")).unwrap();
        let seeded0 = 1_700_000_000_100u64;
        let seeded1 = 1_700_000_000_200u64;
        eng0.set_writer_health(WriterHealthState::Ready, 100, seeded0, 0x100);
        eng1.set_writer_health(WriterHealthState::Ready, 100, seeded1, 0x100);

        let m0 =
            TableMapping { schema: "public".into(), table: "t0".into(), ..TableMapping::default() };
        let m1 =
            TableMapping { schema: "public".into(), table: "t1".into(), ..TableMapping::default() };
        let mut proc =
            CdcProcessor::new_multi(vec![(m0, Arc::clone(&eng0)), (m1, Arc::clone(&eng1))], None)
                .unwrap();

        let col = |name: &str| pgoutput::ColumnDef {
            flags: u8::from(name == "id"),
            name: name.into(),
            type_oid: if name == "id" { 20 } else { 25 },
            type_mod: -1,
        };
        for (rel_id, name) in [(1, "t0"), (2, "t1"), (3, "unrelated")] {
            proc.apply_message(PgOutputMsg::Relation {
                rel_id,
                namespace: "public".into(),
                name: name.into(),
                replica_identity: b'd',
                columns: vec![col("id"), col("title")],
            })
            .unwrap();
        }

        // (a) Unrelated/empty commit updates cursor and heartbeat on BOTH indexes while preserving last_sync_ms.
        proc.apply_message(PgOutputMsg::Begin { final_lsn: 0x200, commit_ts_us: 0, xid: 1 })
            .unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 3,
            tuple: vec![TupleValue::Text("1".into()), TupleValue::Text("ignored".into())],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Commit {
            flags: 0,
            commit_lsn: 0x200,
            end_lsn: 0x240,
            commit_ts_us: 0,
        })
        .unwrap();
        let a0 = r0.writer_health().unwrap();
        let a1 = r1.writer_health().unwrap();
        assert_eq!(a0.source_lsn, 0x240);
        assert_eq!(a1.source_lsn, 0x240);
        assert!(a0.heartbeat_ms > 100 && a1.heartbeat_ms > 100);
        assert_eq!(a0.last_sync_ms, seeded0, "unrelated commit must preserve index 0 last_sync_ms");
        assert_eq!(a1.last_sync_ms, seeded1, "unrelated commit must preserve index 1 last_sync_ms");

        // (b) Write to index 0 advances ONLY index 0's last_sync_ms while preserving index 1's last_sync_ms.
        proc.apply_message(PgOutputMsg::Begin { final_lsn: 0x300, commit_ts_us: 0, xid: 2 })
            .unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 1,
            tuple: vec![TupleValue::Text("1".into()), TupleValue::Text("hello".into())],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Commit {
            flags: 0,
            commit_lsn: 0x300,
            end_lsn: 0x340,
            commit_ts_us: 0,
        })
        .unwrap();
        let b0 = r0.writer_health().unwrap();
        let b1 = r1.writer_health().unwrap();
        assert_eq!(b0.source_lsn, 0x340);
        assert_eq!(b1.source_lsn, 0x340);
        assert!(b0.last_sync_ms > seeded0, "write to index 0 must advance index 0 last_sync_ms");
        assert_eq!(
            b1.last_sync_ms, seeded1,
            "write to index 0 must NOT advance index 1 last_sync_ms"
        );

        drop((proc, r0, r1, eng0, eng1));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn deferred_commit_for_unread_followed_query_preserves_last_sync_ms_and_lsn() {
        use talonsearch_cdc_common::followed::{Dialect, FollowedTable};
        let dir =
            std::env::temp_dir().join(format!("talon_pg_deferred_health_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let engine = Arc::new(TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap());
        let mut proc = CdcProcessor::new_multi(Vec::new(), None).unwrap();
        let hour = Duration::from_secs(3600);
        proc.follow_query(FollowedQuery {
            engine: Arc::clone(&engine),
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
            skipped: talonsearch_cdc_common::SkippedRows::default(),
        });
        let column = |name: &str| pgoutput::ColumnDef {
            flags: u8::from(name == "id"),
            name: name.into(),
            type_oid: if name == "id" { 20 } else { 25 },
            type_mod: -1,
        };
        proc.apply_message(PgOutputMsg::Relation {
            rel_id: 1,
            namespace: "public".into(),
            name: "u".into(),
            replica_identity: b'd',
            columns: vec![column("id"), column("title")],
        })
        .unwrap();

        engine.set_writer_health(WriterHealthState::Ready, 100, 5_000, 0x500);
        proc.apply_message(PgOutputMsg::Begin { final_lsn: 0x900, commit_ts_us: 0, xid: 1 })
            .unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 1,
            tuple: ["1", "title"].map(|text| TupleValue::Text(text.into())).into(),
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Commit {
            flags: 0,
            commit_lsn: 0x900,
            end_lsn: 0x999,
            commit_ts_us: 0,
        })
        .unwrap();

        let h = engine.writer_health().unwrap();
        assert_eq!(h.last_sync_ms, 5_000, "deferred commit must not advance last_sync_ms");
        assert_eq!(h.source_lsn, 0x500, "deferred commit must not advance source_lsn");
        assert!(h.heartbeat_ms > 100);

        drop((proc, engine));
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
            ..TableMapping::default()
        };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();

        let col = |name: &str, oid| pgoutput::ColumnDef {
            flags: u8::from(name == "id"),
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

        // Without the ID there is no telling what to delete, unless the old version says it.
        let hidden = || {
            let text = TupleValue::Text("visible".into());
            let mut row = tuple("2", "Live Post", text, "t", "archived", None, None, None);
            row[0] = TupleValue::UnchangedToast;
            row
        };
        let update = |old_tuple| PgOutputMsg::Update { rel_id: 10, old_tuple, new_tuple: hidden() };
        assert!(proc.apply_message(update(None)).is_err());
        let text = TupleValue::Text("visible".into());
        let old = tuple("2", "Live Post", text, "t", "active", None, None, None);
        proc.apply_message(update(Some(old))).unwrap();
        assert_eq!(proc.stats.deletes, 2);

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
        proc.set_fetch_row(Arc::new(|_, _, _, _| Ok((Ok(None), 0))));
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 10,
            old_tuple: None,
            new_tuple: toast_where,
        })
        .unwrap();
        assert!(engine.get_doc(1).unwrap().is_none());

        // Under REPLICA IDENTITY FULL, an excluded -> excluded update sharing id=2 must NOT
        // delete the already-indexed doc 2.
        proc.apply_message(PgOutputMsg::Relation {
            rel_id: 10,
            namespace: "public".into(),
            name: "articles".into(),
            replica_identity: b'f',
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
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 10,
            tuple: tuple(
                "2",
                "Live Two",
                TupleValue::Text("Body".into()),
                "t",
                "active",
                None,
                Some("us"),
                None,
            ),
        })
        .unwrap();
        assert_eq!(engine.get_doc(2).unwrap().unwrap().title, "Live Two");
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 10,
            old_tuple: Some(tuple(
                "2",
                "Excluded Variant",
                TupleValue::Text("Body".into()),
                "f",
                "active",
                None,
                Some("us"),
                None,
            )),
            new_tuple: tuple(
                "2",
                "Excluded Variant v2",
                TupleValue::Text("Body".into()),
                "f",
                "active",
                None,
                Some("us"),
                None,
            ),
        })
        .unwrap();
        assert_eq!(engine.get_doc(2).unwrap().unwrap().title, "Live Two");

        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn periodic_comparison_and_sibling_write_during_owed_comparison_publish_per_engine() {
        use talonsearch_cdc_common::followed::{Dialect, FollowedTable};

        let root =
            std::env::temp_dir().join(format!("talon_pg_sibling_sync_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let eng_b =
            Arc::new(TalonEngine::create_empty(&root.join("b"), IndexSchema::default()).unwrap());
        let eng_a =
            Arc::new(TalonEngine::create_empty(&root.join("a"), IndexSchema::default()).unwrap());
        let r_b = TalonEngine::open_read_only_live(&root.join("b")).unwrap();
        let r_a = TalonEngine::open_read_only_live(&root.join("a")).unwrap();

        let map_b =
            TableMapping { schema: "public".into(), table: "b".into(), ..TableMapping::default() };
        let mut proc = CdcProcessor::new_multi(vec![(map_b, Arc::clone(&eng_b))], None).unwrap();
        let (cmp_done_tx, cmp_done_rx) = std::sync::mpsc::channel();
        proc.follow_query(FollowedQuery {
            engine: Arc::clone(&eng_a),
            query: "SELECT id, title FROM a".into(),
            dialect: Dialect::Postgres,
            tables: vec![FollowedTable {
                schema: "public".into(),
                table: "a".into(),
                column: "id".into(),
            }],
            compare: Arc::new(move |_| {
                let _ = cmp_done_tx.send(());
                Ok(true)
            }),
            compare_every: Duration::from_secs(3600),
            compare_in: Duration::ZERO,
            skipped: talonsearch_cdc_common::SkippedRows::default(),
        });

        let col = |name: &str| pgoutput::ColumnDef {
            flags: u8::from(name == "id"),
            name: name.into(),
            type_oid: if name == "id" { 20 } else { 25 },
            type_mod: -1,
        };
        for (rel_id, name) in [(1, "b"), (2, "a")] {
            proc.apply_message(PgOutputMsg::Relation {
                rel_id,
                namespace: "public".into(),
                name: name.into(),
                replica_identity: b'd',
                columns: vec![col("id"), col("title")],
            })
            .unwrap();
        }

        let seeded_b = 1_700_000_000_100u64;
        let seeded_a = 1_700_000_000_200u64;
        eng_b.set_writer_health(WriterHealthState::Ready, 100, seeded_b, 0x500);
        eng_a.set_writer_health(WriterHealthState::Ready, 100, seeded_a, 0x500);
        proc.record_checkpoint(0x500).unwrap();

        // (a) Periodic comparison on A drains synced immediately so a later commit on B preserves A's last_sync_ms.
        let dummy_cfg = wire::PgReplConfig {
            host: "127.0.0.1".into(),
            port: 1,
            user: "u".into(),
            password: None,
            database: "d".into(),
            slot: "s".into(),
            publication: "p".into(),
            ssl_mode: talonsearch_cdc_common::SslMode::Disable,
            ssl_root_cert: None,
            expect_server: None,
            kept: None,
        };
        let rows = wire::RowSource::for_test(dummy_cfg);
        proc.read_followed(&rows).unwrap();
        cmp_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while r_a.writer_health().unwrap().last_sync_ms == seeded_a && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            proc.read_followed(&rows).unwrap();
        }
        let a_after_cmp = r_a.writer_health().unwrap().last_sync_ms;
        assert!(a_after_cmp > seeded_a, "periodic comparison must advance A's last_sync_ms");
        assert_eq!(r_b.writer_health().unwrap().last_sync_ms, seeded_b);

        // Sleep briefly so a later commit timestamp would be distinguishable if A were re-stamped.
        std::thread::sleep(Duration::from_millis(15));
        proc.apply_message(PgOutputMsg::Begin { final_lsn: 0x600, commit_ts_us: 0, xid: 1 })
            .unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 1,
            tuple: vec![TupleValue::Text("1".into()), TupleValue::Text("one".into())],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Commit {
            flags: 0,
            commit_lsn: 0x600,
            end_lsn: 0x640,
            commit_ts_us: 0,
        })
        .unwrap();
        assert_eq!(
            r_a.writer_health().unwrap().last_sync_ms,
            a_after_cmp,
            "sibling commit on B must NOT re-timestamp A after A's periodic comparison"
        );
        let b_after_write1 = r_b.writer_health().unwrap().last_sync_ms;
        assert!(b_after_write1 > seeded_b);
        assert_eq!(r_b.writer_health().unwrap().source_lsn, 0x640);

        // (b) Mapped write on B during an owed comparison on A advances B's last_sync_ms immediately
        // while keeping the shared cursor at 0x640.
        std::thread::sleep(Duration::from_millis(15));
        proc.apply_message(PgOutputMsg::Begin { final_lsn: 0x700, commit_ts_us: 0, xid: 2 })
            .unwrap();
        proc.apply_message(PgOutputMsg::Truncate { rel_ids: vec![2] }).unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 1,
            tuple: vec![TupleValue::Text("2".into()), TupleValue::Text("two".into())],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Commit {
            flags: 0,
            commit_lsn: 0x700,
            end_lsn: 0x740,
            commit_ts_us: 0,
        })
        .unwrap();
        let b_during = r_b.writer_health().unwrap();
        let a_during = r_a.writer_health().unwrap();
        assert!(
            b_during.last_sync_ms > b_after_write1,
            "mapped write on B during owed comparison on A must advance B's last_sync_ms immediately"
        );
        assert_eq!(
            a_during.last_sync_ms, a_after_cmp,
            "owed comparison on A must not advance A's last_sync_ms before completion"
        );
        assert_eq!(
            b_during.source_lsn, 0x640,
            "shared cursor must stay deferred while A is unread"
        );
        assert_eq!(
            a_during.source_lsn, 0x640,
            "shared cursor must stay deferred while A is unread"
        );

        drop((proc, r_a, r_b, eng_a, eng_b));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_row_that_cannot_become_a_document_is_left_out() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let dir = std::env::temp_dir().join(format!("talon_pg_bad_row_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"name": "title", "sold_at": "date"}}"#).unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
        let map = TableMapping {
            schema: "public".into(),
            table: "items".into(),
            ..TableMapping::default()
        };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        let relation = |replica_identity, columns| PgOutputMsg::Relation {
            rel_id: 7,
            namespace: "public".into(),
            name: "items".into(),
            replica_identity,
            columns: [("id", 20, 1), ("name", 25, 0), ("sold_at", 25, 0)][..columns]
                .iter()
                .map(|&(name, type_oid, flags)| crate::pgoutput::ColumnDef {
                    flags,
                    name: name.into(),
                    type_oid,
                    type_mod: -1,
                })
                .collect(),
        };
        proc.apply_message(relation(b'd', 3)).unwrap();
        let text = |s: &str| TupleValue::Text(s.into());
        let row = |id: &str, date: &str| vec![text(id), text("Lamp"), text(date)];
        let key = |id: &str| vec![text(id), TupleValue::Null, TupleValue::Null];
        let skipped = proc.targets.mappings()[0].skipped.clone();
        let has = |id: u64| engine.get_doc(id).unwrap().is_some();
        let good = "2026-01-02";
        let insert = |tuple| PgOutputMsg::Insert { rel_id: 7, tuple };
        let update = |old_tuple, new_tuple| PgOutputMsg::Update { rel_id: 7, old_tuple, new_tuple };

        for tuple in [row("1", good), row("2", "0044-99-99 BC"), row("3", good), row("-4", good)] {
            proc.apply_message(insert(tuple)).unwrap();
        }
        assert_eq!((has(1), has(2), has(3), skipped.count()), (true, false, true, 2));
        // The document of an earlier version goes, also under the ID that the row had.
        proc.apply_message(update(None, row("1", "never"))).unwrap();
        proc.apply_message(update(Some(key("3")), row("5", "never"))).unwrap();
        assert_eq!((has(1), has(3), has(5), skipped.count()), (false, false, false, 4));
        // A row comes back once it is put right, and one without a document can be deleted.
        proc.apply_message(update(None, row("2", good))).unwrap();
        for id in ["-4", "5"] {
            proc.apply_message(PgOutputMsg::Delete { rel_id: 7, key_tuple: key(id) }).unwrap();
        }
        assert!(has(2));

        // A row that is to be read, as `sold_at` is not in the change, and that has no ID to read it by.
        let asked = Arc::new(AtomicU64::new(0));
        let fetched = Arc::clone(&asked);
        proc.set_fetch_row(Arc::new(move |_, _, _, _| {
            fetched.fetch_add(1, Ordering::Relaxed);
            Ok((Ok(None), 0))
        }));
        proc.apply_message(relation(b'f', 2)).unwrap();
        proc.relations.get_mut(&7).unwrap().missing_filter_col = true;
        let short = |id| vec![id, text("Lamp")];
        let before = skipped.count();
        proc.apply_message(insert(short(TupleValue::Null))).unwrap();
        proc.apply_message(update(Some(short(text("2"))), short(TupleValue::Null))).unwrap();
        assert_eq!((has(2), skipped.count() - before), (false, 2));
        proc.apply_message(update(None, short(TupleValue::Null))).unwrap();
        assert_eq!(skipped.count() - before, 3);
        let key_tuple = vec![TupleValue::Null, TupleValue::Null];
        proc.apply_message(PgOutputMsg::Delete { rel_id: 7, key_tuple }).unwrap();
        let unknown = update(None, short(TupleValue::UnchangedToast));
        let err = proc.apply_message(unknown).unwrap_err().to_string();
        assert!(err.contains("REPLICA IDENTITY"), "{err}");
        assert_eq!(asked.load(Ordering::Relaxed), 0);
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
            ..TableMapping::default()
        };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        let col = |name: &str, oid| pgoutput::ColumnDef {
            flags: u8::from(name == "id"),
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
                Ok((Ok(None), 0))
            } else {
                Ok((reader.read_doc(&layout, cell).map(Some), 0))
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
    fn default_optional_mapped_field_fetches_only_when_present_in_sql_table() {
        let dir = std::env::temp_dir().join(format!("talon_pg_opt_gen_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let col = |name: &str, oid| pgoutput::ColumnDef {
            flags: u8::from(name == "id"),
            name: name.into(),
            type_oid: oid,
            type_mod: -1,
        };

        // Case 1: Default schema (optional `title`/`body`), table HAS stored generated `title`
        // omitted from WAL Relation -> must trigger `fetch_row` and index the fetched `title`.
        let eng_has =
            Arc::new(TalonEngine::create_empty(&dir.join("has"), IndexSchema::default()).unwrap());
        let map_has = TableMapping {
            schema: "public".into(),
            table: "docs".into(),
            soft_delete_col: None,
            row_predicate: Some(
                RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap(),
            ),
            ..TableMapping::default()
        };
        let mut proc_has =
            CdcProcessor::new_multi(vec![(map_has, Arc::clone(&eng_has))], None).unwrap();
        proc_has.set_table_columns(
            "public",
            "docs",
            vec!["id".into(), "title".into(), "body".into(), "published".into()],
        );
        let fetches_has = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fh = Arc::clone(&fetches_has);
        proc_has.set_fetch_row(Arc::new(move |_, reader, key, _| {
            fh.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let cols = [
                Column { name: "id".into(), kind: ColumnKind::Number },
                Column { name: "title".into(), kind: ColumnKind::Text },
                Column { name: "body".into(), kind: ColumnKind::Text },
                Column { name: "published".into(), kind: ColumnKind::Bool },
            ];
            let layout = reader.layout("docs", &cols, false)?;
            let values = [key, "Generated Title", "Body text", "t"];
            let doc = reader.read_doc(&layout, |i| Some(Cow::Borrowed(values[i])))?;
            Ok((Ok(Some(doc)), 0))
        }));
        proc_has
            .apply_message(PgOutputMsg::Relation {
                rel_id: 50,
                namespace: "public".into(),
                name: "docs".into(),
                replica_identity: b'd',
                columns: vec![col("id", 20), col("body", 25), col("published", 16)],
            })
            .unwrap();
        proc_has
            .apply_message(PgOutputMsg::Insert {
                rel_id: 50,
                tuple: vec![
                    TupleValue::Text("1".into()),
                    TupleValue::Text("Body text".into()),
                    TupleValue::Text("t".into()),
                ],
            })
            .unwrap();
        assert_eq!(fetches_has.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(eng_has.get_doc(1).unwrap().unwrap().title, "Generated Title");

        // Case 2: Default schema, table genuinely LACKS `title` -> streams directly without fetching.
        let eng_no =
            Arc::new(TalonEngine::create_empty(&dir.join("no"), IndexSchema::default()).unwrap());
        let map_no = TableMapping {
            schema: "public".into(),
            table: "notes".into(),
            soft_delete_col: None,
            row_predicate: Some(
                RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap(),
            ),
            ..TableMapping::default()
        };
        let mut proc_no =
            CdcProcessor::new_multi(vec![(map_no, Arc::clone(&eng_no))], None).unwrap();
        proc_no.set_table_columns(
            "public",
            "notes",
            vec!["id".into(), "body".into(), "published".into()],
        );
        let fetches_no = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fn_cnt = Arc::clone(&fetches_no);
        proc_no.set_fetch_row(Arc::new(move |_, _, _, _| {
            fn_cnt.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok((Ok(None), 0))
        }));
        proc_no
            .apply_message(PgOutputMsg::Relation {
                rel_id: 51,
                namespace: "public".into(),
                name: "notes".into(),
                replica_identity: b'd',
                columns: vec![col("id", 20), col("body", 25), col("published", 16)],
            })
            .unwrap();
        proc_no
            .apply_message(PgOutputMsg::Insert {
                rel_id: 51,
                tuple: vec![
                    TupleValue::Text("2".into()),
                    TupleValue::Text("Only body".into()),
                    TupleValue::Text("t".into()),
                ],
            })
            .unwrap();
        assert_eq!(fetches_no.load(std::sync::atomic::Ordering::Relaxed), 0);
        let doc2 = eng_no.get_doc(2).unwrap().unwrap();
        assert_eq!(doc2.title, "");
        assert_eq!(doc2.body, "Only body");

        drop((proc_has, proc_no, eng_has, eng_no));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_cols_refreshes_newly_added_default_column_and_propagates_errors() {
        let dir = std::env::temp_dir().join(format!("talon_pg_fetch_cols_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let col = |name: &str, oid: u32| pgoutput::ColumnDef {
            flags: u8::from(name == "id"),
            name: name.into(),
            type_oid: oid,
            type_mod: -1,
        };

        let eng = Arc::new(
            TalonEngine::create_empty(&dir.join("items"), IndexSchema::default()).unwrap(),
        );
        let map = TableMapping {
            schema: "public".into(),
            table: "items".into(),
            soft_delete_col: None,
            row_predicate: Some(
                RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap(),
            ),
            ..TableMapping::default()
        };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&eng))], None).unwrap();
        proc.set_table_columns(
            "public",
            "items",
            vec!["id".into(), "body".into(), "published".into()],
        );

        let catalog_cols = Arc::new(std::sync::Mutex::new(Ok(vec![
            "id".to_owned(),
            "body".to_owned(),
            "published".to_owned(),
        ])));
        let cat_ref = Arc::clone(&catalog_cols);
        proc.set_fetch_cols(Arc::new(move |_, _, _| {
            cat_ref
                .lock()
                .unwrap()
                .as_ref()
                .cloned()
                .map_err(|kind| io::Error::new(*kind, "transient catalog lookup error"))
        }));

        let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let f_cnt = Arc::clone(&fetches);
        proc.set_fetch_row(Arc::new(move |_, reader, key, _| {
            f_cnt.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let cols = [
                Column { name: "id".into(), kind: ColumnKind::Number },
                Column { name: "title".into(), kind: ColumnKind::Text },
                Column { name: "body".into(), kind: ColumnKind::Text },
                Column { name: "published".into(), kind: ColumnKind::Bool },
            ];
            let layout = reader.layout("items", &cols, false)?;
            let row = [key, "Generated Added Title", "Updated Body", "t"];
            let doc = reader.read_doc(&layout, |i| Some(std::borrow::Cow::Borrowed(row[i])))?;
            Ok((Ok(Some(doc)), 0))
        }));

        // Initially table lacks `title` -> streams directly without fetching.
        proc.apply_message(PgOutputMsg::Relation {
            rel_id: 60,
            namespace: "public".into(),
            name: "items".into(),
            replica_identity: b'd',
            columns: vec![col("id", 20), col("body", 25), col("published", 16)],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 60,
            tuple: vec![
                TupleValue::Text("1".into()),
                TupleValue::Text("Initial Body".into()),
                TupleValue::Text("t".into()),
            ],
        })
        .unwrap();
        assert_eq!(fetches.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(eng.get_doc(1).unwrap().unwrap().title, "");

        // A transient catalog error on Relation must propagate instead of silently dropping fields.
        *catalog_cols.lock().unwrap() = Err(io::ErrorKind::TimedOut);
        let err = proc
            .apply_message(PgOutputMsg::Relation {
                rel_id: 60,
                namespace: "public".into(),
                name: "items".into(),
                replica_identity: b'd',
                columns: vec![col("id", 20), col("body", 25), col("published", 16)],
            })
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        // After `ALTER TABLE items ADD COLUMN title TEXT GENERATED ALWAYS AS (...) STORED`,
        // Relation still omits `title`, `fetch_cols` refreshes `known_sql_cols`, and matching
        // updates defer to `fetch_row` and index the generated `title`.
        *catalog_cols.lock().unwrap() = Ok(vec![
            "id".to_owned(),
            "title".to_owned(),
            "body".to_owned(),
            "published".to_owned(),
        ]);
        proc.apply_message(PgOutputMsg::Relation {
            rel_id: 60,
            namespace: "public".into(),
            name: "items".into(),
            replica_identity: b'd',
            columns: vec![col("id", 20), col("body", 25), col("published", 16)],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 60,
            old_tuple: None,
            new_tuple: vec![
                TupleValue::Text("1".into()),
                TupleValue::Text("Updated Body".into()),
                TupleValue::Text("t".into()),
            ],
        })
        .unwrap();
        assert_eq!(fetches.load(std::sync::atomic::Ordering::Relaxed), 1);
        let doc = eng.get_doc(1).unwrap().unwrap();
        assert_eq!(doc.title, "Generated Added Title");
        assert_eq!(doc.body, "Updated Body");

        drop((proc, eng));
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
            ..TableMapping::default()
        };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        let col = |name: &str, oid| pgoutput::ColumnDef {
            flags: u8::from(name == "id"),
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

        // A matching row with `-1` is left out and counted.
        proc.apply_message(PgOutputMsg::Insert { rel_id: 30, tuple: row("-1", "Bad Live", "t") })
            .unwrap();
        assert_eq!(proc.targets.mappings()[0].skipped.count(), 1);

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

    #[test]
    fn where_column_alter_or_attnum_change_triggers_start_over_on_relation() {
        let dir = std::env::temp_dir().join(format!("talon_pg_where_ddl_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title"}}"#).unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
        let pred = RowPredicate::from_json(&serde_json::json!({"published": true, "price": 1.25}))
            .unwrap();
        let map = TableMapping {
            schema: "public".into(),
            table: "articles".into(),
            soft_delete_col: None,
            row_predicate: Some(pred),
            ..TableMapping::default()
        };
        let mut proc = CdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        let col = |name: &str, oid, type_mod| pgoutput::ColumnDef {
            flags: u8::from(name == "id"),
            name: name.into(),
            type_oid: oid,
            type_mod,
        };
        // Simulate catalog `attnum` changing under the same table OID (DROP+ADD `published` at
        // the end of the table, same name, position, and type OID).
        let attnum = Arc::new(std::sync::atomic::AtomicI16::new(3));
        let attnum_for_look = Arc::clone(&attnum);
        proc.set_look(Arc::new(move || {
            if attnum_for_look.load(std::sync::atomic::Ordering::Relaxed) != 3 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{START_OVER} a `where` column was altered or replaced"),
                ));
            }
            Ok(())
        }));

        // Initial Relation passes with attnum = 3 and `price` as numeric(6,2) (typmod = (6<<16)+2+4).
        let typmod_6_2 = (6 << 16) + 2 + 4;
        let typmod_6_1 = (6 << 16) + 1 + 4;
        let rel_msg = |price_typmod| PgOutputMsg::Relation {
            rel_id: 40,
            namespace: "public".into(),
            name: "articles".into(),
            replica_identity: b'd',
            columns: vec![
                col("id", 20, -1),
                col("title", 25, -1),
                col("published", 16, -1),
                col("price", 1700, price_typmod),
            ],
        };
        proc.apply_message(rel_msg(typmod_6_2)).unwrap();

        // When `published` gets a new `attnum` (4) under the same OID, Relation immediately triggers START_OVER.
        attnum.store(4, std::sync::atomic::Ordering::Relaxed);
        let err = proc.apply_message(rel_msg(typmod_6_2)).unwrap_err().to_string();
        assert!(err.contains(START_OVER), "{err}");

        // Changing a `where` column's `type_mod` (e.g. numeric(6,2) -> numeric(6,1)) triggers
        // START_OVER directly on a repeated Relation even with the same `type_oid`.
        attnum.store(3, std::sync::atomic::Ordering::Relaxed);
        proc.apply_message(rel_msg(typmod_6_2)).unwrap();
        let typmod_err = proc.apply_message(rel_msg(typmod_6_1)).unwrap_err().to_string();
        assert!(typmod_err.contains(START_OVER), "{typmod_err}");

        // Changing a `where` column's `type_oid` also triggers START_OVER directly.
        proc.apply_message(rel_msg(typmod_6_2)).unwrap();
        let type_err = proc
            .apply_message(PgOutputMsg::Relation {
                rel_id: 40,
                namespace: "public".into(),
                name: "articles".into(),
                replica_identity: b'd',
                columns: vec![
                    col("id", 20, -1),
                    col("title", 25, -1),
                    col("published", 25, -1),
                    col("price", 1700, typmod_6_2),
                ],
            })
            .unwrap_err()
            .to_string();
        assert!(type_err.contains(START_OVER), "{type_err}");

        // Switching REPLICA IDENTITY away from the document ID (e.g. `REPLICA IDENTITY USING
        // INDEX other_unique_idx`, so `id` no longer carries key bit 1) immediately triggers
        // START_OVER before an ID-changing Update can leave the old document searchable.
        let bad_ri_err = proc
            .apply_message(PgOutputMsg::Relation {
                rel_id: 40,
                namespace: "public".into(),
                name: "articles".into(),
                replica_identity: b'i',
                columns: vec![
                    pgoutput::ColumnDef { flags: 0, name: "id".into(), type_oid: 20, type_mod: -1 },
                    pgoutput::ColumnDef {
                        flags: 1,
                        name: "title".into(),
                        type_oid: 25,
                        type_mod: -1,
                    },
                    col("published", 16, -1),
                    col("price", 1700, typmod_6_2),
                ],
            })
            .unwrap_err()
            .to_string();
        assert!(bad_ri_err.contains(START_OVER), "{bad_ri_err}");
        assert!(bad_ri_err.contains("REPLICA IDENTITY"), "{bad_ri_err}");

        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }
}
