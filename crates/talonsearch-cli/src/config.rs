//! Reads `talonsearch.json`: the server's settings, every index, and where each gets its data.

use serde::Deserialize;
use serde_json::{Map, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use talonsearch_core::{IndexSchema, TalonEngine};

const DEFAULT_POLL: Duration = Duration::from_secs(15 * 60);

/// A bad config or a refused action. The message is the whole report.
pub(crate) fn fail(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

#[derive(Debug)]
pub(crate) struct Config {
    pub data_dir: PathBuf,
    pub http: Option<String>,
    pub http_unix: Option<PathBuf>,
    pub cors_origin: Option<String>,
    pub slow_over: Option<Duration>,
    pub slow_words: bool,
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

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Source {
    /// A connection URL, or `$NAME` to read one from the environment.
    pub url: String,
    pub table: Option<String>,
    pub query: Option<String>,
    pub every: Option<String>,
    pub soft_delete: Option<String>,
    /// PostgreSQL replication slot and publication (default `talonsearch`).
    pub slot: Option<String>,
    pub publication: Option<String>,
}

impl Source {
    pub(crate) fn mode(&self) -> io::Result<Mode> {
        match (&self.every, &self.query) {
            (Some(e), _) => parse_duration(e).map(Mode::Poll),
            (None, Some(_)) => Ok(Mode::Poll(DEFAULT_POLL)),
            (None, None) => Ok(Mode::Live),
        }
    }

    pub(crate) fn describe(&self) -> String {
        self.table.as_ref().map_or_else(|| "query".to_owned(), |t| format!("table {t}"))
    }

    /// The connection URL with any `$NAME` replaced from the environment.
    pub(crate) fn resolved_url(&self) -> io::Result<String> {
        expand_env(&self.url)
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
            _ => {}
        }
        self.mode().map(|_| ())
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
        let mut top: Map<String, Value> =
            serde_json::from_slice(raw).map_err(|e| fail(format!("not valid JSON: {e}")))?;
        top.remove("$schema");
        let mut text = |k: &str| match top.remove(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => expand_env(&s).map(Some),
            Some(_) => Err(fail(format!("`{k}` must be a string"))),
        };
        let data_dir =
            base.join(text("data_dir")?.unwrap_or_else(|| "talonsearch-data".to_owned()));
        let http = text("http")?.unwrap_or_else(|| "127.0.0.1:7700".to_owned());
        let http_unix = text("http_unix")?.map(|p| base.join(p));
        let cors_origin = text("cors_origin")?;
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
        let Some(Value::Object(raw_indexes)) = top.remove("indexes") else {
            return Err(fail("needs an `indexes` object"));
        };
        if let Some(k) = top.keys().next() {
            return Err(fail(format!(
                "unknown setting `{k}`; settings are data_dir, http, http_unix, cors_origin, slow_ms, slow_words, indexes"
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
            let source = match o.remove("source") {
                None | Some(Value::Null) => None,
                Some(s) => {
                    let s: Source =
                        serde_json::from_value(s).map_err(|e| at(format!("source: {e}")))?;
                    s.validate().map_err(|e| at(format!("source: {e}")))?;
                    Some(s)
                }
            };
            let schema: IndexSchema =
                serde_json::from_value(Value::Object(o)).map_err(|e| at(e.to_string()))?;
            schema.validate().map_err(at)?;
            indexes.push(IndexConfig { name, schema, source });
        }
        Ok(Self {
            data_dir,
            http: (http != "none").then_some(http),
            http_unix,
            cors_origin,
            slow_over,
            slow_words,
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

    /// Finishes or undoes a rebuild that was stopped halfway, and refuses a directory that holds
    /// something other than an index.
    pub(crate) fn recover(&self, idx: &IndexConfig) -> io::Result<()> {
        let (dir, prev) = (self.dir_of(idx), self.previous_of(idx));
        if dir.join("manifest.json").exists() {
            // The new index is in place, so only the cleanup was missed.
            if prev.join("manifest.json").exists() {
                refuse_foreign(&prev)?;
                fs::remove_dir_all(&prev)?;
            }
            return Ok(());
        }
        refuse_foreign(&dir)?;
        if prev.join("manifest.json").exists() {
            if dir.exists() {
                fs::remove_dir_all(&dir)?;
            }
            fs::rename(&prev, &dir)?;
            eprintln!("talonsearch: restored `{}` after an interrupted rebuild", idx.name);
        }
        Ok(())
    }

    /// Opens an index for writing, creating it on first use. An existing index must have been
    /// built with the settings the config has now.
    pub(crate) fn open(&self, idx: &IndexConfig) -> io::Result<TalonEngine> {
        self.recover(idx)?;
        let dir = self.dir_of(idx);
        let fresh = !dir.join("manifest.json").exists();
        let eng = if fresh {
            TalonEngine::create_empty(&dir, idx.schema.clone())?
        } else {
            TalonEngine::open(&dir)?
        };
        let changed = changed_settings(eng.schema(), &idx.schema);
        if changed.is_empty() {
            return Ok(eng);
        }
        let fix = if idx.source.is_some() {
            format!("run `talonsearch sync {} --rebuild` to apply it", idx.name)
        } else {
            format!("delete {} and import the data again to apply it", dir.display())
        };
        Err(fail(format!(
            "index `{}` was built with a different {}; {fix}",
            idx.name,
            changed.join(", ")
        )))
    }
}

/// Fails when a directory about to be replaced holds anything the engine did not write.
pub(crate) fn refuse_foreign(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for e in entries {
        let name = e?.file_name();
        if !name.to_str().is_some_and(talonsearch_core::is_index_file) {
            return Err(fail(format!(
                "{} holds `{}`, which is not part of a TalonSearch index; move it, or change `data_dir`",
                dir.display(),
                name.display()
            )));
        }
    }
    Ok(())
}

fn changed_settings(built: &IndexSchema, wanted: &IndexSchema) -> Vec<String> {
    let as_map = |s| match serde_json::to_value(s) {
        Ok(Value::Object(mut m)) => {
            // It has no effect.
            m.remove("min_infix_len");
            m
        }
        _ => Map::new(),
    };
    let (a, b) = (as_map(built), as_map(wanted));
    let mut keys: Vec<String> =
        a.keys().chain(b.keys()).filter(|k| a.get(*k) != b.get(*k)).cloned().collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> io::Result<Config> {
        Config::parse(s.as_bytes(), Path::new("/srv/app"))
    }

    #[test]
    fn only_settings_that_do_something_need_a_rebuild() {
        let built = IndexSchema { min_infix_len: None, ..IndexSchema::default() };
        let mut wanted = IndexSchema::default();
        assert_eq!(changed_settings(&built, &wanted), Vec::<String>::new());
        wanted.stemmer = talonsearch_core::schema::StemmerMode::None;
        assert_eq!(changed_settings(&built, &wanted), ["stemmer"]);
    }

    #[test]
    fn reads_indexes_sources_and_relative_paths() {
        let c = parse(
            r#"{"data_dir": "data", "http": "none", "indexes": {
                "products": {"stemmer": "none", "fields": {"title": "name"}, "stored": ["price"],
                    "source": {"url": "$SHOP_URL", "table": "products"}},
                "pages": {"source": {"url": "postgres://h/db", "query": "SELECT 1", "every": "5m"}}
            }}"#,
        )
        .unwrap();
        assert_eq!(c.data_dir, Path::new("/srv/app/data"));
        assert!(c.http.is_none());
        assert_eq!((c.slow_over, c.slow_words), (Some(Duration::from_millis(100)), false));
        let slow = |v: &str| {
            parse(&format!(r#"{{"slow_ms": {v}, "slow_words": true, "indexes": {{}}}}"#))
                .map(|c| (c.slow_over, c.slow_words))
        };
        assert_eq!(slow("250").unwrap(), (Some(Duration::from_millis(250)), true));
        assert_eq!(slow("\"none\"").unwrap(), (None, true));
        assert!(slow("-1").unwrap_err().to_string().contains("whole number"));
        let p = c.index("products").unwrap();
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
            (r#"{"indexes": {"a": {"feilds": {}}}}"#, "index `a`: unknown field `feilds`"),
            (r#"{"indexes": {"a b": {}}}"#, "index `a b`: names are"),
            (r#"{"indexes": {"a": {"source": {"url": "x"}}}}"#, "needs `table` or `query`"),
            (
                r#"{"indexes": {"a": {"source": {"url": "x", "table": "t", "every": "soon"}}}}"#,
                "`every` must look like",
            ),
        ] {
            let e = parse(json).unwrap_err().to_string();
            assert!(e.contains(want), "{json}: {e}");
        }
    }
}
