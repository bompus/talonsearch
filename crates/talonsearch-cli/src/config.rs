//! Reads `talonsearch.json`: the server's settings, every index, and where each gets its data.

use crate::backup::names_in;
use serde::de::Error as _;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use talonsearch_cdc_common::RowPredicate;
use talonsearch_core::own_file::open_or_create;
use talonsearch_core::{
    delete_index, read_json_object, sync_dir, FieldList, IndexSchema, TalonEngine,
};

/// How often a query is read, or compared with what was followed.
const DEFAULT_EVERY: Duration = Duration::from_mins(15);

/// A bad config or a refused action. The message is the whole report.
pub(crate) fn fail(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

/// Locks `file`, waiting a moment for whoever has it.
pub(crate) fn lock(file: &File, shared: bool, busy: &str) -> io::Result<()> {
    for _ in 0..100 {
        match if shared { file.try_lock_shared() } else { file.try_lock() } {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(50)),
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::WouldBlock, busy))
}

const HOSTS_ARE_A_LIST: &str =
    "`allowed_hosts` must be a list of names, such as [\"search.example.com\"]";

#[derive(Debug)]
pub(crate) struct Config {
    pub data_dir: PathBuf,
    pub http: Option<String>,
    pub http_unix: Option<PathBuf>,
    pub cors_origin: Option<String>,
    pub allowed_hosts: Vec<String>,
    pub slow_over: Option<Duration>,
    pub slow_words: bool,
    pub search_timeout_ms: u64,
    pub indexes: Vec<IndexConfig>,
}

#[derive(Debug)]
pub(crate) struct IndexConfig {
    pub name: String,
    pub schema: IndexSchema,
    pub source: Option<Source>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Follow the table's changes as they commit.
    Live,
    /// Read the table or query again on a timer.
    Poll(Duration),
}

/// Each table with its column that has the ID of the document.
fn read_follow<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> Result<Option<BTreeMap<String, String>>, D::Error> {
    let tables: BTreeMap<String, Value> = BTreeMap::deserialize(value)?;
    let column = |(table, column)| {
        match column {
        Value::String(column) => Ok((table, column)),
        _ => Err(D::Error::custom(format!(
            "`follow` takes one column for each table. Name the column of {table} that has the ID of the document, as in {{\"{table}\": \"post_id\"}}, or leave the table out: what it changes is found each 15 minutes, or as `every` says, when everything is read"
        ))),
    }
    };
    tables.into_iter().map(column).collect::<Result<_, _>>().map(Some)
}

/// Parses an explicit `source.where` value (rejecting `"where": null`; omitted `where` uses `default`).
fn read_where<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> Result<Option<RowPredicate>, D::Error> {
    RowPredicate::deserialize(value).map(Some)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Source {
    /// A connection URL, or `$NAME` to read one from the environment.
    pub url: String,
    pub table: Option<String>,
    pub query: Option<String>,
    /// The tables that `query`, or the view in `table`, reads, each with its column that has the ID of the
    /// document. Their changes are followed, and `every` says how often everything is compared too.
    #[serde(default, deserialize_with = "read_follow")]
    pub follow: Option<BTreeMap<String, String>>,
    pub every: Option<String>,
    /// Allow HTTP document writes (`POST`/`PATCH`/`DELETE /documents`) alongside periodic `every`
    /// reconciliation. Only valid for polled (`every` or `query` without `follow`) sources.
    #[serde(default)]
    pub allow_writes: bool,
    pub soft_delete: Option<String>,
    /// Optional structured row filter applied on initial copy and live CDC (`table` sources only).
    #[serde(rename = "where", default, deserialize_with = "read_where")]
    pub where_: Option<RowPredicate>,
    /// PostgreSQL replication slot (default `talonsearch_` and the name of the database) and publication
    /// (default `talonsearch`).
    pub slot: Option<String>,
    pub publication: Option<String>,
}

impl Source {
    pub(crate) fn mode(&self) -> io::Result<Mode> {
        match (&self.every, &self.query) {
            _ if self.follow.is_some() => Ok(Mode::Live),
            (Some(e), _) => parse_duration(e).map(Mode::Poll),
            (None, Some(_)) => Ok(Mode::Poll(DEFAULT_EVERY)),
            (None, None) => Ok(Mode::Live),
        }
    }

    /// How often a followed query is compared with its index.
    pub(crate) fn compare_every(&self) -> io::Result<Duration> {
        self.every.as_deref().map_or(Ok(DEFAULT_EVERY), parse_duration)
    }

    pub(crate) fn describe(&self) -> String {
        self.table.as_ref().map_or_else(|| "query".to_owned(), |t| format!("table {t}"))
    }

    /// The connection URL with any `$NAME` replaced from the environment.
    pub(crate) fn resolved_url(&self) -> io::Result<String> {
        expand_env(&self.url)
    }

    /// Takes the query from the file that `query` names, as in `products.sql`.
    fn read_query_file(&mut self, base: &Path) -> io::Result<()> {
        let is_file = |q: &&String| {
            let q = q.trim();
            q.to_ascii_lowercase().ends_with(".sql") && !q.contains(char::is_whitespace)
        };
        let Some(name) = self.query.as_ref().filter(is_file) else { return Ok(()) };
        let path = base.join(name.trim());
        let text = fs::read_to_string(&path)
            .map_err(|e| fail(format!("cannot read the query in {}: {e}", path.display())))?;
        self.query = Some(text);
        Ok(())
    }

    fn validate(&self) -> io::Result<()> {
        match (&self.table, &self.query) {
            (Some(_), Some(_)) => return Err(fail("set `table` or `query`, not both")),
            (None, None) => return Err(fail("needs `table` or `query`")),
            (None, Some(_)) if self.soft_delete.is_some() => {
                return Err(fail(
                    "`soft_delete` works with `table`; filter deleted rows in `query`",
                ))
            }
            (None, Some(_)) if self.where_.is_some() => {
                return Err(fail("`where` works with `table`; filter rows in `query`"))
            }
            _ => {}
        }
        if let Some(follow) = &self.follow {
            if self.soft_delete.is_some() {
                return Err(fail("`soft_delete` does not go with `follow`; leave deleted rows out in the view or the query"));
            }
            if self.where_.is_some() {
                return Err(fail(
                    "`where` does not go with `follow`; filter rows in the view or the query",
                ));
            }
            if follow.is_empty() {
                return Err(fail(
                    "`follow` is empty; name each table that the view or the query reads, with its column that has the ID of the document, as in {\"posts\": \"id\", \"comments\": \"post_id\"}",
                ));
            }
        }
        self.compare_every()?;
        let mode = self.mode()?;
        if self.allow_writes && !matches!(mode, Mode::Poll(_)) {
            return Err(fail(
                "`allow_writes` goes with `every` (polled sync), not live change following; set `every` and leave `follow` out",
            ));
        }
        Ok(())
    }
}

pub(crate) fn expand_env(raw: &str) -> io::Result<String> {
    let Some(name) = raw.strip_prefix('$') else {
        return Ok(raw.to_owned());
    };
    let name = name.strip_prefix('{').and_then(|n| n.strip_suffix('}')).unwrap_or(name);
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| fail(format!("environment variable {name} is not set")))
}

/// Parses `30s`, `15m`, `6h` or `1d`.
pub(crate) fn parse_duration(s: &str) -> io::Result<Duration> {
    let bad = || fail(format!("`every` must look like 30s, 15m, 6h or 1d, got {s:?}"));
    let unit = s.chars().last().ok_or_else(bad)?;
    let n: u64 = s.strip_suffix(unit).and_then(|n| n.trim().parse().ok()).ok_or_else(bad)?;
    let secs = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3_600,
        'd' => 86_400,
        _ => return Err(bad()),
    };
    match n.checked_mul(secs) {
        Some(total) if total > 0 => Ok(Duration::from_secs(total)),
        _ => Err(bad()),
    }
}

#[derive(Deserialize)]
struct Ordered<'a> {
    #[serde(borrow)]
    indexes: BTreeMap<String, Lists<'a>>,
}

#[derive(Deserialize)]
struct Lists<'a> {
    fields: Option<FieldList>,
    #[serde(borrow)]
    source: Option<RawSource<'a>>,
}

fn read_raw_where<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<&'de RawValue>, D::Error> {
    <&'de RawValue>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct RawSource<'a> {
    #[serde(rename = "where", default, deserialize_with = "read_raw_where", borrow)]
    where_: Option<&'a RawValue>,
}

impl Config {
    pub(crate) fn load(path: &Path) -> io::Result<Self> {
        let raw = fs::read(path).map_err(|e| {
            fail(format!(
                "cannot read {}: {e}. Run `talonsearch init` to create one, or pass --config <file>",
                path.display()
            ))
        })?;
        let base = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        Self::parse(&raw, base).map_err(|e| fail(format!("{}: {e}", path.display())))
    }

    fn parse(raw: &[u8], base: &Path) -> io::Result<Self> {
        // Capture raw `source.where` spans and `fields` order before `read_json_object` so exact
        // high-precision NUMERIC literals inside `source.where` (e.g. 20-digit integers or
        // 17-digit decimals) go straight to `RowPredicate::from_raw_json` without being rounded or
        // rejected as lossy `f64`, while preserving duplicate-key, line-number, and numeric checks
        // for the rest of the config.
        let mut ordered = serde_json::from_slice::<Ordered<'_>>(raw).ok();
        let mut sanitized;
        let check_raw: &[u8] = if let Some(ref ord) = ordered {
            let base_ptr = raw.as_ptr() as usize;
            let mut spans = Vec::new();
            for lists in ord.indexes.values() {
                if let Some(raw_where) = lists.source.as_ref().and_then(|s| s.where_) {
                    let bytes = raw_where.get().as_bytes();
                    let ptr = bytes.as_ptr() as usize;
                    if ptr >= base_ptr && ptr + bytes.len() <= base_ptr + raw.len() {
                        spans.push((ptr - base_ptr, ptr - base_ptr + bytes.len()));
                    }
                }
            }
            if spans.is_empty() {
                raw
            } else {
                sanitized = raw.to_vec();
                for (start, end) in spans {
                    let mut wrote_zero = false;
                    for b in &mut sanitized[start..end] {
                        if !wrote_zero {
                            *b = b'0';
                            wrote_zero = true;
                        } else if *b != b'\n' && *b != b'\r' {
                            *b = b' ';
                        }
                    }
                }
                &sanitized
            }
        } else {
            raw
        };
        let mut top: Map<String, Value> =
            read_json_object(check_raw).map_err(|e| fail(format!("not valid JSON: {e}")))?;
        top.remove("$schema");
        let mut text = |k: &str| match top.remove(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => expand_env(&s).map(Some),
            Some(_) => Err(fail(format!("`{k}` must be a string"))),
        };
        let data_dir = text("data_dir")?.unwrap_or_else(|| "talonsearch-data".to_owned());
        // `components` leaves out the second `./` of `././talonsearch-data`.
        let data_dir = base.join(data_dir).components().collect();
        let http = text("http")?.unwrap_or_else(|| "127.0.0.1:7700".to_owned());
        let http_unix = text("http_unix")?.map(|p| base.join(p));
        let cors_origin = text("cors_origin")?;
        let allowed_hosts = match top.remove("allowed_hosts") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(names)) => names
                .iter()
                .map(|name| {
                    let name = name.as_str().ok_or_else(|| fail(HOSTS_ARE_A_LIST))?;
                    talonsearchd::host_name(&expand_env(name)?).map_err(fail)
                })
                .collect::<io::Result<_>>()?,
            Some(_) => return Err(fail(HOSTS_ARE_A_LIST)),
        };
        let slow_over = match top.remove("slow_ms") {
            None | Some(Value::Null) => talonsearchd::ServerOptions::default().slow_over,
            Some(Value::String(s)) if s == "none" => None,
            Some(v) => Some(Duration::from_millis(v.as_u64().ok_or_else(|| {
                fail("`slow_ms` must be a whole number of milliseconds, or \"none\"")
            })?)),
        };
        let slow_words = match top.remove("slow_words") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => b,
            Some(_) => return Err(fail("`slow_words` must be true or false")),
        };
        let search_timeout_ms = match top.remove("search_timeout_ms") {
            None | Some(Value::Null) => talonsearchd::ServerOptions::default().search_timeout_ms,
            Some(v) => v.as_u64().ok_or_else(|| {
                fail("`search_timeout_ms` must be a whole number of milliseconds, 0 for no limit")
            })?,
        };
        let Some(Value::Object(raw_indexes)) = top.remove("indexes") else {
            return Err(fail("needs an `indexes` object"));
        };
        if let Some(k) = top.keys().next() {
            return Err(fail(format!(
                "unknown setting `{k}`; settings are data_dir, http, http_unix, cors_origin, allowed_hosts, slow_ms, slow_words, search_timeout_ms, indexes"
            )));
        }
        let mut indexes = Vec::with_capacity(raw_indexes.len());
        for (name, v) in raw_indexes {
            let at = |e: String| fail(format!("index `{name}`: {e}"));
            if !talonsearchd::is_valid_index_name(&name) {
                return Err(at("names are 1-64 ASCII letters, digits, `-` or `_`".to_owned()));
            }
            let Value::Object(mut o) = v else {
                return Err(at("must be an object".to_owned()));
            };
            let lists = ordered.as_mut().and_then(|ord| ord.indexes.remove(&name));
            let raw_where = lists.as_ref().and_then(|l| l.source.as_ref().and_then(|s| s.where_));
            let source = match o.remove("source") {
                None | Some(Value::Null) => None,
                Some(mut s) => {
                    if raw_where.is_some() {
                        if let Value::Object(ref mut sm) = s {
                            sm.remove("where");
                        }
                    }
                    let mut s: Source =
                        serde_json::from_value(s).map_err(|e| at(format!("source: {e}")))?;
                    if let Some(raw_where) = raw_where {
                        s.where_ = Some(
                            RowPredicate::from_raw_json(raw_where.get())
                                .map_err(|e| at(format!("source: {e}")))?,
                        );
                    }
                    s.read_query_file(base).map_err(|e| at(format!("source: {e}")))?;
                    s.validate().map_err(|e| at(format!("source: {e}")))?;
                    Some(s)
                }
            };
            let mut schema: IndexSchema =
                serde_json::from_value(Value::Object(o)).map_err(|e| at(e.to_string()))?;
            if let Some(fields) = lists.and_then(|l| l.fields) {
                schema.fields = fields;
            }
            indexes.push(IndexConfig { name, schema, source });
        }
        Ok(Self {
            data_dir,
            http: (http != "none").then_some(http),
            http_unix,
            cors_origin,
            allowed_hosts,
            slow_over,
            slow_words,
            search_timeout_ms,
            indexes,
        })
    }

    pub(crate) fn index(&self, name: &str) -> io::Result<&IndexConfig> {
        self.indexes.iter().find(|i| i.name == name).ok_or_else(|| {
            let names: Vec<&str> = self.indexes.iter().map(|i| i.name.as_str()).collect();
            fail(format!("no index `{name}` in the config; it has {}", names.join(", ")))
        })
    }

    pub(crate) fn dir_of(&self, idx: &IndexConfig) -> PathBuf {
        self.data_dir.join(&idx.name)
    }

    /// Where a rebuild keeps the old index while it moves the new one in.
    pub(crate) fn previous_of(&self, idx: &IndexConfig) -> PathBuf {
        self.data_dir.join(format!(".{}.previous", idx.name))
    }

    /// The finished new index, until it is in place. While it is there, what is in `dir_of` is not it.
    fn next_of(&self, idx: &IndexConfig) -> PathBuf {
        self.data_dir.join(format!(".{}.next", idx.name))
    }

    /// Fails when another program created the index while the old one was set aside, since either can
    /// have documents that the other lacks.
    fn refuse_two(&self, idx: &IndexConfig) -> io::Result<()> {
        // In this order, a swap that goes on meanwhile is not taken for one that was stopped. Any file
        // counts, since a copy of an index can begin with any of them.
        if self.previous_of(idx).exists()
            && !names_in(&self.dir_of(idx))?.is_empty()
            && self.next_of(idx).exists()
        {
            return Err(self.two(idx));
        }
        Ok(())
    }

    fn two(&self, idx: &IndexConfig) -> io::Error {
        if !self.dir_of(idx).join("manifest.json").exists() {
            // Opening these files would make a new index of them.
            return fail(format!(
                "the files in {} are not a whole index, as there is no manifest.json, while a rebuild or restore of `{}` that was stopped left the index from before in {}. If a program is still copying an index there, wait for its end and run this again. If not, move those files to another place and run this again, which puts back the index from before",
                self.dir_of(idx).display(),
                idx.name,
                self.previous_of(idx).display()
            ));
        }
        fail(format!(
            "another program created `{}` while a rebuild or restore was replacing it, so there are two. The one from before is in {}, and the one that was created in {}. Delete the one that you do not want, or move it to another place, and run this again",
            idx.name,
            self.previous_of(idx).display(),
            self.dir_of(idx).display()
        ))
    }

    /// Held while an index is opened for writing, rebuilt or restored, since the last two replace
    /// its directory and with it the lock of its writer.
    pub(crate) fn lock(&self, idx: &IndexConfig) -> io::Result<File> {
        fs::create_dir_all(&self.data_dir)?;
        let path = self.data_dir.join(format!(".{}.lock", idx.name));
        let file = open_or_create(&path).map_err(|e| {
            io::Error::new(e.kind(), format!("cannot open {}: {e}", path.display()))
        })?;
        lock(&file, false, "it is being rebuilt, restored or opened by another process")?;
        Ok(file)
    }

    /// Finishes or undoes a rebuild that was stopped halfway, and refuses a directory that holds
    /// something other than an index.
    pub(crate) fn recover(&self, idx: &IndexConfig) -> io::Result<()> {
        self.refuse_two(idx)?;
        let (dir, prev, next) = (self.dir_of(idx), self.previous_of(idx), self.next_of(idx));
        if dir.join("manifest.json").exists() {
            // The new index is in place, so only the cleanup was missed.
            if prev.exists() {
                refuse_foreign(&prev)?;
                // It may have been stopped before this, and until then a power loss can undo it.
                sync_dir(&self.data_dir)?;
                remove_previous(&prev);
            }
        } else {
            refuse_foreign(&dir)?;
            if prev.join("manifest.json").exists() {
                if !names_in(&dir)?.is_empty() {
                    return Err(self.two(idx));
                }
                talonsearchd::check_alias_collision(&self.data_dir, &idx.name)?;
                if dir.exists() {
                    fs::remove_dir(&dir)?;
                }
                fs::rename(&prev, &dir)?;
                talonsearch_core::log!(
                    "talonsearch: restored `{}` after an interrupted rebuild",
                    idx.name
                );
            }
        }
        // Last, as it tells whose index is in `dir`.
        if next.exists() {
            refuse_foreign(&next)?;
            fs::remove_dir_all(&next)?;
        }
        Ok(())
    }

    /// Where the index is, for a command that only reads it, or nothing when it was never built. Puts
    /// back one that a stopped rebuild or restore left aside.
    pub(crate) fn built(&self, idx: &IndexConfig) -> io::Result<Option<PathBuf>> {
        self.refuse_two(idx)?;
        let dir = self.dir_of(idx);
        let is_there = || dir.join("manifest.json").exists();
        if !is_there() && self.previous_of(idx).join("manifest.json").exists() {
            let _lock = self.lock(idx)?;
            self.recover(idx)?;
        }
        Ok(is_there().then_some(dir))
    }

    /// Moves the finished index in `new` to the place of `idx`. Stopping halfway leaves the old one
    /// in `previous_of`, and `recover` puts it back. `old` is the lock that keeps writers out of it.
    /// Without one there was no old index, and one that is there now is left alone, as is `new`.
    pub(crate) fn swap_in(
        &self,
        idx: &IndexConfig,
        new: &Path,
        old: Option<File>,
    ) -> io::Result<()> {
        let (dir, prev, next) = (self.dir_of(idx), self.previous_of(idx), self.next_of(idx));
        stop_point(0);
        let _alias_coord = if self.data_dir.join("aliases.lock").exists()
            || self.data_dir.join("aliases.json").exists()
        {
            Some(talonsearch_core::lock_alias_coord(&self.data_dir)?)
        } else {
            None
        };
        talonsearchd::check_alias_collision(&self.data_dir, &idx.name)?;
        for d in [&dir, &prev] {
            refuse_foreign(d)?;
        }
        let replaces = old.is_some();
        let created = || {
            fail(format!(
                "another program created `{}` meanwhile, so there are two. The one that was created is in {}, and the one that this command made in {}. To use the second, delete the first or move it to another place, and move the second to where the first was",
                idx.name,
                dir.display(),
                new.display()
            ))
        };
        let is_there = || names_in(&dir).map(|names| !names.is_empty());
        if !replaces && is_there()? {
            return Err(created());
        }
        if dir.exists() && prev.exists() {
            return Err(fail(format!(
                "{} is left from an earlier rebuild or restore; delete it and try again",
                prev.display()
            )));
        }
        // Windows does not move a directory with an open file.
        let old = old.filter(|_| cfg!(unix));
        stop_point(1);
        fs::rename(new, &next)?;
        stop_point(2);
        if replaces {
            fs::rename(&dir, &prev).inspect_err(|_| {
                let _ = fs::rename(&next, new);
            })?;
        } else {
            // Fails when something is in it. Windows does not put a directory in place of an empty one.
            let _ = fs::remove_dir(&dir);
        }
        stop_point(3);
        if let Err(e) = fs::rename(&next, &dir) {
            if !prev.exists() || fs::rename(&prev, &dir).is_ok() {
                let _ = fs::rename(&next, new);
                return Err(if !replaces && is_there()? { created() } else { e });
            }
            self.refuse_two(idx)?;
            return Err(e);
        }
        stop_point(4);
        sync_dir(&self.data_dir)?;
        drop(old);
        if prev.exists() {
            remove_previous(&prev);
        }
        stop_point(5);
        Ok(())
    }

    /// Opens an index for writing, creating it on first use, or building it again if an earlier version
    /// made it. An existing index must have been built with the settings the config has now.
    pub(crate) fn open(&self, idx: &IndexConfig) -> io::Result<TalonEngine> {
        let lock = self.lock(idx)?;
        self.open_locked(idx, &lock)
    }

    /// `open` for a caller that holds the lock.
    pub(crate) fn open_locked(&self, idx: &IndexConfig, lock: &File) -> io::Result<TalonEngine> {
        self.is_outdated(idx, lock)?;
        let dir = self.dir_of(idx);
        let fresh = !dir.join("manifest.json").exists();
        if fresh {
            talonsearchd::check_alias_collision(&self.data_dir, &idx.name)?;
        }
        let eng = if fresh {
            TalonEngine::create_empty(&dir, idx.schema.clone())
        } else {
            let who = format!("talonsearch: `{}`", idx.name);
            talonsearch_core::open_upgraded_aloud(&dir, &who)
        };
        let eng = eng.map_err(|e| in_use(&dir, e))?;
        self.refuse_changed_settings(idx, eng.schema())?;
        Ok(eng)
    }

    /// Whether an earlier version made the index, so that it is built again when it is opened. Fails when the
    /// config has other settings than that one, before that work. The caller holds the lock.
    pub(crate) fn is_outdated(&self, idx: &IndexConfig, _: &File) -> io::Result<bool> {
        self.recover(idx)?;
        let dir = self.dir_of(idx);
        if !dir.join("manifest.json").exists() || !TalonEngine::is_outdated(&dir)? {
            return Ok(false);
        }
        self.refuse_changed_settings(idx, &TalonEngine::settings_of(&dir)?)?;
        Ok(true)
    }

    pub(crate) fn refuse_changed_settings(
        &self,
        idx: &IndexConfig,
        built: &IndexSchema,
    ) -> io::Result<()> {
        let Some(changed) = built.differs_in(&idx.schema) else { return Ok(()) };
        let dir = self.dir_of(idx);
        let fix = if idx.source.is_some() {
            format!("run `talonsearch sync {} --rebuild` to apply it", idx.name)
        } else {
            format!("delete {} and import the data again to apply it", dir.display())
        };
        Err(fail(format!(
            "index `{}` was built with a different setting `{changed}`; {fix}",
            idx.name
        )))
    }
}

/// Says what to do when another program has the index in `dir` open for writing. The engine's own
/// message is for a library user, who may only want to read.
pub(crate) fn in_use(dir: &Path, e: io::Error) -> io::Error {
    if e.kind() != io::ErrorKind::WouldBlock {
        return e;
    }
    io::Error::new(
        e.kind(),
        format!(
            "{} is already open for writing in another program, such as `talonsearch serve`; send the documents to that server over HTTP, or stop it first",
            dir.display()
        ),
    )
}

/// Lets a test stop a swap here, as a kill would, or do what another program could.
#[cfg_attr(not(test), expect(clippy::missing_const_for_fn, reason = "only tests use it"))]
fn stop_point(at: u8) {
    #[cfg(test)]
    tests::AT_STOP.with_borrow(|f| f(at));
    #[cfg(not(test))]
    let _ = at;
}

/// The new index is in place, so a failure here is only space that the next `recover` frees.
fn remove_previous(prev: &Path) {
    if let Err(e) = delete_index(prev) {
        talonsearch_core::log!(
            "talonsearch: could not delete the replaced index in {}: {e}",
            prev.display()
        );
    }
}

/// Fails when a directory about to be replaced holds anything the engine did not write.
pub(crate) fn refuse_foreign(dir: &Path) -> io::Result<()> {
    // Such as `.notes.restore`. No index has a name like that.
    let ours = dir.file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(b"."));
    match talonsearch_core::foreign_file(dir, ours) {
        Ok(Some(file)) => Err(fail(format!(
            "{} is not part of a TalonSearch index; move it, or change `data_dir`",
            file.display()
        ))),
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup;
    use std::cell::RefCell;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use talonsearch_core::{DocInput, SyncReport};

    thread_local! {
        /// What each `stop_point` does.
        pub(super) static AT_STOP: RefCell<Box<dyn Fn(u8)>> = RefCell::new(Box::new(|_| ()));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_beside_the_indexes_is_not_written_through() {
        let root = std::env::temp_dir().join(format!("talon_links_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("theirs"), "text").unwrap();
        let cfg = Config::parse(br#"{"data_dir": "data", "indexes": {"a": {}}}"#, &root).unwrap();
        let idx = cfg.index("a").unwrap();
        drop(cfg.open(idx).unwrap());
        let store = backup::Store::new(root.join("saved").to_str().unwrap()).unwrap();
        let link = root.join("data/.a.backup.json");
        std::os::unix::fs::symlink("../theirs", &link).unwrap();
        assert!(backup::take(&cfg, idx, &store, None).is_err());
        assert_eq!(fs::read(root.join("theirs")).unwrap(), b"text");
        fs::remove_file(&link).unwrap();
        backup::take(&cfg, idx, &store, None).unwrap();
        let link = root.join("data/.a.lock");
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("../gone", &link).unwrap();
        assert!(cfg.lock(idx).is_err());
        assert!(!root.join("gone").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    /// A rebuild or restore of an index of 1 document into one of 2, stopped at each step, with
    /// another program that opens or makes the index before the command runs again.
    #[test]
    fn a_stopped_swap_never_loses_an_index() {
        let root = std::env::temp_dir().join(format!("talon_swap_{}", std::process::id()));
        let docs = |ids: std::ops::Range<u64>| -> Vec<DocInput> {
            ids.map(|id| DocInput { id, title: "mug".into(), ..DocInput::default() }).collect()
        };
        let count = |eng: &TalonEngine| eng.sizes().documents;
        for (restore, at, keep_theirs) in
            [false, true].into_iter().flat_map(|r| (1..=5).map(move |at| (r, at, None))).chain(
                [false, true].into_iter().flat_map(|r| [(r, 3, Some(false)), (r, 3, Some(true))]),
            )
        {
            let case = format!("restore {restore}, stopped at {at}, theirs {keep_theirs:?}");
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let cfg =
                Config::parse(br#"{"data_dir": "data$1", "indexes": {"a": {}}}"#, &root).unwrap();
            let idx = cfg.index("a").unwrap();
            let (dir, prev) = (cfg.dir_of(idx), cfg.previous_of(idx));
            assert_eq!(talonsearch_core::previous_dir(&dir).unwrap(), prev);
            let store = backup::Store::new(root.join("saved").to_str().unwrap()).unwrap();
            let eng = cfg.open(idx).unwrap();
            eng.upsert(docs(2..4)).unwrap();
            backup::take(&cfg, idx, &store, None).unwrap();
            eng.delete_live(3).unwrap();
            drop(eng);

            AT_STOP.set(Box::new(move |now| {
                if now == at {
                    std::panic::resume_unwind(Box::new("stopped"));
                }
            }));
            let stopped = catch_unwind(AssertUnwindSafe(|| {
                if restore {
                    backup::restore(&cfg, idx, &store, None, true).map(|_| ())
                } else {
                    crate::rebuild(&cfg, idx, false, |eng| {
                        eng.upsert(docs(2..4))
                            .map(|_| SyncReport { written: 2, ..SyncReport::default() })
                    })
                    .map(|_| ())
                }
            }));
            AT_STOP.set(Box::new(|_| ()));
            assert!(stopped.is_err(), "{case}");

            let whole = if at <= 3 { 1 } else { 2 };
            if let Some(keep_theirs) = keep_theirs {
                // Such as a copy of the files, which nothing can refuse. It may have only begun.
                let next = cfg.next_of(idx);
                let aside = root.join("next");
                fs::create_dir(&dir).unwrap();
                fs::write(dir.join("l0.wal"), "").unwrap();
                for next_is_there in [true, false] {
                    if !next_is_there {
                        fs::rename(&next, &aside).unwrap();
                    }
                    for e in [cfg.open(idx).map(|_| ()), cfg.built(idx).map(|_| ())] {
                        let e = e.expect_err(&case).to_string();
                        assert!(e.contains("are not a whole index"), "{case}: {e}");
                    }
                    assert!(dir.join("l0.wal").exists() && prev.exists(), "{case}");
                }
                fs::rename(&aside, &next).unwrap();
                // What the message says to do.
                fs::rename(&dir, root.join("begun")).unwrap();
                drop(
                    TalonEngine::create_empty(&root.join("theirs"), IndexSchema::default())
                        .unwrap(),
                );
                fs::rename(root.join("theirs"), &dir).unwrap();
                for _ in 0..2 {
                    let e = cfg.open(idx).expect_err(&case).to_string();
                    let old = format!("The one from before is in {}, and", prev.display());
                    let created = format!("the one that was created in {}. Delete", dir.display());
                    assert!(e.contains(&old) && e.contains(&created), "{case}: {e}");
                    // A shell would replace the `$1` of the path.
                    assert!(!e.contains("rm "), "{case}: {e}");
                    assert_eq!(cfg.built(idx).unwrap_err().to_string(), e);
                }
                fs::remove_dir_all(if keep_theirs { &prev } else { &dir }).unwrap();
                assert_eq!(count(&cfg.open(idx).unwrap()), usize::from(!keep_theirs), "{case}");
            } else {
                let theirs = TalonEngine::open_or_create(&dir, IndexSchema::default());
                if at == 3 {
                    let e = theirs.expect_err(&case).to_string();
                    assert!(e.contains("talonsearch search a word"), "{case}: {e}");
                    assert!(TalonEngine::create_empty(&dir, IndexSchema::default()).is_err());
                    assert!(!dir.exists(), "{case}");
                } else {
                    assert_eq!(count(&theirs.unwrap()), whole, "{case}");
                }
                assert_eq!(cfg.built(idx).unwrap(), Some(dir), "{case}");
                assert_eq!(count(&cfg.open(idx).unwrap()), whole, "{case}");
            }
            assert!(!prev.exists() && !cfg.next_of(idx).exists(), "{case}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// Whoever could not read the old index can read neither the new one nor what a rebuild has made of it.
    #[cfg(unix)]
    #[test]
    fn a_rebuilt_index_is_as_closed_as_the_one_before() {
        use std::os::unix::fs::{chown, MetadataExt};
        let root = std::env::temp_dir().join(format!("talon_closed_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let cfg = parse(&format!(r#"{{"data_dir": {root:?}, "indexes": {{"a": {{}}}}}}"#)).unwrap();
        let idx = &cfg.indexes[0];
        let dir = cfg.dir_of(idx);
        let rights = |dir: &Path| fs::metadata(dir).map(|m| (m.gid(), m.mode() & 0o7777)).unwrap();
        let rebuild = || {
            let doc = |id| DocInput { id, title: "mug".into(), ..DocInput::default() };
            let mut meanwhile = None;
            crate::rebuild(&cfg, idx, false, |eng| {
                meanwhile = Some(rights(&root.join(".a.rebuild")));
                eng.upsert(vec![doc(1)]).map(|_| SyncReport { written: 1, ..SyncReport::default() })
            })
            .unwrap();
            meanwhile.unwrap().1 & 0o777
        };
        // The first one is as open as the system makes a folder.
        rebuild();
        let (ours, open) = rights(&dir);
        fs::create_dir(root.join("plain")).unwrap();
        assert_eq!(rights(&root.join("plain")), (ours, open));

        let groups = std::process::Command::new("id").arg("-G").output().unwrap().stdout;
        let groups = String::from_utf8(groups).unwrap();
        let groups: Vec<u32> = groups.split_whitespace().map(|g| g.parse().unwrap()).collect();
        // With one group only, there is nothing to see of a second.
        let other = groups.into_iter().find(|g| *g != ours).unwrap_or(ours);
        for (group, mode) in [(ours, 0o700), (other, 0o750), (other, 0o2750), (ours, 0o755)] {
            for is_empty in [false, true] {
                // One that somebody has made for the index counts too.
                if is_empty {
                    fs::remove_dir_all(&dir).unwrap();
                    fs::create_dir(&dir).unwrap();
                }
                chown(&dir, None, Some(group)).unwrap();
                fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(mode))
                    .unwrap();
                let case = format!("{group} {mode:o}, empty: {is_empty}");
                assert_eq!(rebuild(), 0o700, "{case}");
                assert_eq!(rights(&dir), (group, mode), "{case}");
                assert_eq!(cfg.open(idx).unwrap().sizes().documents, 1, "{case}");
            }
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// Text IDs have the same numbers after it, which decide the order of equal documents.
    #[test]
    fn a_rebuild_keeps_the_numbers_of_text_ids() {
        let root = std::env::temp_dir().join(format!("talon_numbers_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let config = br#"{"data_dir": "data", "indexes": {"a": {"fields": {"id": "text_id"}}}}"#;
        let cfg = Config::parse(config, &root).unwrap();
        let idx = cfg.index("a").unwrap();
        let number = || cfg.open(idx).unwrap().mapper().parse_id(&"x-1".into()).unwrap().0;
        let before = number();
        let written = SyncReport { written: 1, ..SyncReport::default() };
        crate::rebuild(&cfg, idx, true, |_| Ok(written)).unwrap();
        assert_eq!(number(), before);
        fs::remove_dir_all(&root).unwrap();
    }

    /// There is no index when a rebuild or restore begins, and another program creates one before the
    /// swap or in the middle of it.
    #[test]
    fn an_index_that_was_created_meanwhile_stays() {
        let root = std::env::temp_dir().join(format!("talon_meanwhile_{}", std::process::id()));
        let doc = |id| DocInput { id, title: "mug".into(), ..DocInput::default() };
        for (restore, at) in [false, true].into_iter().flat_map(|r| (0..=2).map(move |at| (r, at)))
        {
            let case = format!("restore {restore}, created at {at}");
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let cfg =
                Config::parse(br#"{"data_dir": "data", "indexes": {"a": {}}}"#, &root).unwrap();
            let idx = cfg.index("a").unwrap();
            let dir = cfg.dir_of(idx);
            let store = backup::Store::new(root.join("saved").to_str().unwrap()).unwrap();
            cfg.open(idx).unwrap().upsert(vec![doc(1), doc(2)]).unwrap();
            backup::take(&cfg, idx, &store, None).unwrap();
            fs::remove_dir_all(&dir).unwrap();

            let theirs = dir.clone();
            AT_STOP.set(Box::new(move |now| {
                if now == at {
                    let eng = TalonEngine::open_or_create(&theirs, IndexSchema::default()).unwrap();
                    eng.upsert(vec![doc(7)]).unwrap();
                }
            }));
            let done = if restore {
                backup::restore(&cfg, idx, &store, None, false).map(|_| ())
            } else {
                let written = SyncReport { written: 2, ..SyncReport::default() };
                let fill = |eng: &TalonEngine| eng.upsert(vec![doc(1), doc(2)]).map(|_| written);
                crate::rebuild(&cfg, idx, false, fill).map(|_| ())
            };
            AT_STOP.set(Box::new(|_| ()));

            let new = cfg.data_dir.join(if restore { ".a.restore" } else { ".a.rebuild" });
            let e = done.expect_err(&case).to_string();
            for d in [&dir, &new] {
                assert!(e.contains(&d.display().to_string()), "{case}: {e}");
            }
            assert_eq!(cfg.open(idx).unwrap().sizes().documents, 1, "{case}");
            assert_eq!(TalonEngine::open(&new).unwrap().sizes().documents, 2, "{case}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rebuild_and_restore_refuse_persisted_alias_collision_early_and_at_swap_in() {
        let root =
            std::env::temp_dir().join(format!("talon_alias_cli_guard_{}", std::process::id()));
        let doc = |id| DocInput { id, title: "mug".into(), ..DocInput::default() };
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let cfg = Config::parse(
            br#"{"data_dir": "data", "indexes": {"products": {}, "PRODUCTS": {}, "products_v2": {}}}"#,
            &root,
        )
        .unwrap();
        let prod = cfg.index("products").unwrap();
        let prod_upper = cfg.index("PRODUCTS").unwrap();
        let v2 = cfg.index("products_v2").unwrap();
        let store = backup::Store::new(root.join("saved").to_str().unwrap()).unwrap();

        // Create a valid backup for `products` and populate `products_v2`, then remove `products`
        // and turn `products` into a persisted alias -> `products_v2`.
        cfg.open(prod).unwrap().upsert(vec![doc(1)]).unwrap();
        backup::take(&cfg, prod, &store, None).unwrap();
        fs::remove_dir_all(cfg.dir_of(prod)).unwrap();
        cfg.open(v2).unwrap().upsert(vec![doc(2)]).unwrap();

        let aliases_path = cfg.data_dir.join("aliases.json");
        let persisted = r#"{"products":"products_v2"}"#;
        fs::write(&aliases_path, persisted).unwrap();

        // 1. Early rejection in `rebuild` (exact and case-insensitive) and `restore`.
        for idx in [prod, prod_upper] {
            let err = crate::rebuild(&cfg, idx, false, |_| {
                panic!("rebuild fill should not run when colliding with an alias");
            })
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
            assert!(!cfg.dir_of(idx).exists());
            assert_eq!(fs::read_to_string(&aliases_path).unwrap(), persisted);
        }
        let err = backup::restore(&cfg, prod, &store, None, true).map(|_| ()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(!cfg.dir_of(prod).exists());
        assert_eq!(fs::read_to_string(&aliases_path).unwrap(), persisted);

        // 2. Concurrent alias creation right before `swap_in` is also refused for both `rebuild`
        // and `restore`, leaving the destination directory absent and the alias intact.
        for is_restore in [false, true] {
            let _ = fs::remove_file(&aliases_path);
            let _ = fs::remove_dir_all(cfg.data_dir.join(".products.rebuild"));
            let _ = fs::remove_dir_all(cfg.data_dir.join(".products.restore"));
            let aliases_copy = aliases_path.clone();
            AT_STOP.set(Box::new(move |at| {
                if at == 0 {
                    fs::write(&aliases_copy, persisted).unwrap();
                }
            }));
            let res = if is_restore {
                backup::restore(&cfg, prod, &store, None, true).map(|_| ())
            } else {
                let written = SyncReport { written: 1, ..SyncReport::default() };
                crate::rebuild(&cfg, prod, false, |eng| eng.upsert(vec![doc(3)]).map(|_| written))
                    .map(|_| ())
            };
            AT_STOP.set(Box::new(|_| ()));
            let err = res.expect_err("swap_in must refuse concurrent alias collision");
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
            assert!(!cfg.dir_of(prod).exists());
            assert_eq!(fs::read_to_string(&aliases_path).unwrap(), persisted);
        }

        // 3. `Config::recover` and `Config::built` also refuse to restore `.products.previous`
        // over a published alias, leaving `products/` absent while preserving both `.previous`
        // and `aliases.json`.
        let prev = cfg.previous_of(prod);
        let _ = fs::remove_dir_all(&prev);
        drop(TalonEngine::create_empty(&prev, prod.schema.clone()).unwrap());
        let err = cfg.recover(prod).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(!cfg.dir_of(prod).exists());
        assert!(prev.join("manifest.json").exists());
        assert_eq!(fs::read_to_string(&aliases_path).unwrap(), persisted);
        let err = cfg.built(prod).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(!cfg.dir_of(prod).exists());
        assert!(prev.join("manifest.json").exists());
        assert_eq!(fs::read_to_string(&aliases_path).unwrap(), persisted);

        // 4. Absent persisted alias target: `live -> target_idx` persisted while `target_idx` is
        // absent. CLI `open`, `rebuild`, and `recover` must reject differently-cased `TARGET_IDX`
        // while allowing exact spelling `target_idx`!
        let cfg_case = Config::parse(
            br#"{"data_dir": "data", "indexes": {"target_idx": {}, "TARGET_IDX": {}, "aliases-coord": {}}}"#,
            &root,
        )
        .unwrap();
        let exact_t = cfg_case.index("target_idx").unwrap();
        let upper_t = cfg_case.index("TARGET_IDX").unwrap();
        let coord_idx = cfg_case.index("aliases-coord").unwrap();
        fs::write(&aliases_path, r#"{"live":"target_idx"}"#).unwrap();

        let err = cfg_case.open(upper_t).map(|_| ()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(!cfg_case.dir_of(upper_t).exists());
        let err = crate::rebuild(&cfg_case, upper_t, false, |_| {
            panic!("rebuild must reject case-variant alias target");
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(!cfg_case.dir_of(upper_t).exists());
        // Exact spelling `target_idx` is allowed to rebuild/create!
        let written = SyncReport { written: 1, ..SyncReport::default() };
        crate::rebuild(&cfg_case, exact_t, false, |eng| eng.upsert(vec![doc(10)]).map(|_| written))
            .unwrap();
        assert_eq!(cfg_case.open(exact_t).unwrap().sizes().documents, 1);

        // 5. An index named `aliases-coord` must not deadlock `Config::lock` + `lock_alias_coord`
        // during `open` or `rebuild` even when `aliases.json` exists.
        crate::rebuild(&cfg_case, coord_idx, false, |eng| {
            eng.upsert(vec![doc(11)]).map(|_| written)
        })
        .unwrap();
        assert_eq!(cfg_case.open(coord_idx).unwrap().sizes().documents, 1);

        fs::remove_dir_all(&root).unwrap();
    }

    fn parse(s: &str) -> io::Result<Config> {
        Config::parse(s.as_bytes(), Path::new("/srv/app"))
    }

    #[test]
    fn reads_indexes_sources_and_relative_paths() {
        let c = parse(
            r#"{"data_dir": "data", "http": "none", "indexes": {
                "products": {"language": "none", "fields": {"name": "title", "size": "number", "price": "number"},
                    "source": {"url": "$SHOP_URL", "table": "products"}},
                "pages": {"source": {"url": "postgres://h/db", "query": "SELECT 1", "every": "5m"}}
            }}"#,
        )
        .unwrap();
        assert_eq!(c.data_dir, Path::new("/srv/app/data"));
        assert!(c.http.is_none());
        assert_eq!((c.slow_over, c.slow_words), (Some(Duration::from_millis(100)), false));
        assert_eq!(c.search_timeout_ms, 2_000);
        let timeout = |v: &str| {
            let read = parse(&format!(r#"{{"search_timeout_ms": {v}, "indexes": {{}}}}"#));
            read.map(|c| c.search_timeout_ms).map_err(|e| e.to_string())
        };
        assert_eq!((timeout("0"), timeout("750")), (Ok(0), Ok(750)));
        assert!(timeout("\"none\"").unwrap_err().contains("whole number of milliseconds"));
        let slow = |v: &str| {
            parse(&format!(r#"{{"slow_ms": {v}, "slow_words": true, "indexes": {{}}}}"#))
                .map(|c| (c.slow_over, c.slow_words))
        };
        assert_eq!(slow("250").unwrap(), (Some(Duration::from_millis(250)), true));
        assert_eq!(slow("\"none\"").unwrap(), (None, true));
        assert!(slow("-1").unwrap_err().to_string().contains("whole number"));
        let p = c.index("products").unwrap();
        assert_eq!(p.schema.fields.names().collect::<Vec<_>>(), ["id", "name", "size", "price"]);
        assert_eq!(p.source.as_ref().unwrap().mode().unwrap(), Mode::Live);
        let q = c.index("pages").unwrap().source.as_ref().unwrap();
        assert_eq!(q.mode().unwrap(), Mode::Poll(Duration::from_secs(300)));
        assert!(c.index("nope").unwrap_err().to_string().contains("products"));
    }

    #[test]
    fn errors_name_the_index_and_the_problem() {
        for (json, want) in [
            (r#"{"indexs": {}}"#, "needs an `indexes` object"),
            (r#"{"port": 1, "indexes": {}}"#, "unknown setting `port`"),
            (r#"{"allowed_hosts": "a.example", "indexes": {}}"#, "must be a list of names"),
            (r#"{"allowed_hosts": ["https://a.example"], "indexes": {}}"#, "is not one"),
            (r#"{"indexes": {}, "indexes": {}}"#, "duplicate field `indexes` at line 1"),
            (r#"{"indexes": {"a": {"fields": {"a": "id", "a": "id"}}}}"#, "duplicate field `a`"),
            (r#"{"indexes": {"a": {"feilds": {}}}}"#, "index `a`: unknown setting `feilds`"),
            (r#"{"indexes": {"a": {"fields": {"a": "titel"}}}}"#, "index `a`: `fields.a` `titel`"),
            (r#"{"indexes": {"a b": {}}}"#, "index `a b`: names are"),
            (r#"{"indexes": {"a": {"source": {"url": "x"}}}}"#, "needs `table` or `query`"),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "every": "soon"}}}}"#,
                "`every` must look like",
            ),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "allow_writes": true}}}}"#,
                "`allow_writes` goes with `every`",
            ),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "query": "SELECT 1", "follow": {"t": "id"}, "every": "5m", "allow_writes": true}}}}"#,
                "`allow_writes` goes with `every`",
            ),
        ] {
            let e = parse(json).unwrap_err().to_string();
            assert!(e.contains(want), "{json}: {e}");
        }
        let ok_table = parse(
            r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "every": "5m", "allow_writes": true}}}}"#,
        )
        .unwrap();
        assert!(ok_table.index("a").unwrap().source.as_ref().unwrap().allow_writes);
        let ok_query = parse(
            r#"{"indexes": {"a": {"source": {"url": "x", "query": "SELECT 1", "allow_writes": true}}}}"#,
        )
        .unwrap();
        assert!(ok_query.index("a").unwrap().source.as_ref().unwrap().allow_writes);
    }

    #[test]
    fn validates_source_where_predicates_and_source_compatibility() {
        let ok = parse(
            r#"{"indexes": {"products": {"source": {
                "url": "postgres://h/db",
                "table": "products",
                "where": {
                    "published": true,
                    "status": ["active", "pending"],
                    "archived_at": {"exists": false},
                    "region": {"not": "blocked"}
                }
            }}}}"#,
        )
        .unwrap();
        let src = ok.index("products").unwrap().source.as_ref().unwrap();
        assert!(src.where_.is_some());

        for (json, want) in [
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "query": "SELECT 1", "where": {"published": true}}}}}"#,
                "`where` works with `table`",
            ),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "v", "follow": {"t": "id"}, "where": {"published": true}}}}}"#,
                "`where` does not go with `follow`",
            ),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "where": null}}}}"#,
                "`where` must be a JSON object",
            ),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "where": {}}}}}"#,
                "cannot be an empty object",
            ),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "where": {"status": null}}}}}"#,
                "cannot be null",
            ),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "where": {"status": {}}}}}}"#,
                "cannot be an empty object",
            ),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "where": {"status": {"unknown": 1}}}}}}"#,
                "unknown operator `unknown`",
            ),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "where": {"bad col": 1}}}}}"#,
                "invalid column name",
            ),
        ] {
            let err = parse(json).unwrap_err().to_string();
            assert!(err.contains(want), "{json}: {err}");
        }

        // Exact high-precision decimal and >u64::MAX integer literals in raw config JSON are
        // preserved without f64 rounding or rejection and produce distinct predicates and source
        // identities.
        let cfg_one = parse(
            r#"{"indexes": {"a": {"source": {"url": "postgres://u@127.0.0.1:5432/shop", "table": "t", "where": {"big_id": 18446744073709551616, "amount": 1.0000000000000000}}}}}"#,
        )
        .unwrap();
        let cfg_tiny = parse(
            r#"{"indexes": {"a": {"source": {"url": "postgres://u@127.0.0.1:5432/shop", "table": "t", "where": {"big_id": 18446744073709551617, "amount": 1.0000000000000001}}}}}"#,
        )
        .unwrap();
        let src_one = cfg_one.index("a").unwrap().source.as_ref().unwrap();
        let src_tiny = cfg_tiny.index("a").unwrap().source.as_ref().unwrap();
        let p_one = src_one.where_.as_ref().unwrap();
        let p_tiny = src_tiny.where_.as_ref().unwrap();
        assert_ne!(p_one, p_tiny);
        assert!(p_one.matches_row(|col| match col {
            "big_id" => Some(std::borrow::Cow::Borrowed("18446744073709551616")),
            "amount" => Some(std::borrow::Cow::Borrowed("1.0000000000000000")),
            _ => None,
        }));
        assert!(!p_one.matches_row(|col| match col {
            "big_id" => Some(std::borrow::Cow::Borrowed("18446744073709551617")),
            "amount" => Some(std::borrow::Cow::Borrowed("1.0000000000000000")),
            _ => None,
        }));
        assert!(p_tiny.matches_row(|col| match col {
            "big_id" => Some(std::borrow::Cow::Borrowed("18446744073709551617")),
            "amount" => Some(std::borrow::Cow::Borrowed("1.0000000000000001")),
            _ => None,
        }));
        assert!(!p_tiny.matches_row(|col| match col {
            "big_id" => Some(std::borrow::Cow::Borrowed("18446744073709551616")),
            "amount" => Some(std::borrow::Cow::Borrowed("1.0000000000000001")),
            _ => None,
        }));
        let db = crate::db::Database::connect_info("postgres://u@127.0.0.1:5432/shop").unwrap();
        assert_ne!(db.rows_id(src_one), db.rows_id(src_tiny));

        // Duplicate keys inside `where`, duplicate `where` keys, and over-precision numbers
        // outside `where` are still rejected.
        for (json, want) in [
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "where": {"a": 1, "a": 2}}}}}"#,
                "duplicate",
            ),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "where": {"a": 1}, "where": {"b": 2}}}}}"#,
                "duplicate field `where`",
            ),
            (
                r#"{"slow_ms": 18446744073709551617, "indexes": {"a": {"source": {"url": "x", "table": "t", "where": {"a": 1}}}}}"#,
                "more digits",
            ),
        ] {
            let err = parse(json).unwrap_err().to_string();
            assert!(err.contains(want), "{json}: {err}");
        }

        // Omitting `where` stays unfiltered and preserves the legacy source identity.
        let cfg_omitted = parse(
            r#"{"indexes": {"a": {"source": {"url": "postgres://u@127.0.0.1:5432/shop", "table": "t"}}}}"#,
        )
        .unwrap();
        let src_omitted = cfg_omitted.index("a").unwrap().source.as_ref().unwrap();
        assert!(src_omitted.where_.is_none());
        assert_ne!(db.rows_id(src_omitted), db.rows_id(src_one));
    }
}
