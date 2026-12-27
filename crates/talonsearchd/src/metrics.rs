//! What `GET /metrics` and `GET /slow` report.

use crate::IndexRegistry;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::VecDeque;
use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use talonsearch_core::{FieldMask, FilterSpec, IndexSizes, QueryKind, SearchRequest, SortBy};

const KINDS: [&str; 8] =
    ["terms", "phrase", "prefix", "infix", "infix_terms", "fuzzy", "match_all", "combined"];
/// Each bucket is twice as wide as the one before. The first ends at 0.01 ms, the last at 5.2 s.
const BUCKETS: usize = 20;
const FIRST_BUCKET_NS: u64 = 10_000;
/// Slow searches kept, newest last.
const SLOW_KEPT: usize = 128;
/// Bytes kept of what one slow search looked for.
const SLOW_QUERY_BYTES: usize = 2048;

const fn kind_of(q: &QueryKind) -> usize {
    match q {
        QueryKind::Terms { .. } => 0,
        QueryKind::Phrase { .. } => 1,
        QueryKind::Prefix { .. } => 2,
        QueryKind::Infix { .. } => 3,
        QueryKind::InfixTerms { .. } => 4,
        QueryKind::Fuzzy { .. } => 5,
        QueryKind::MatchAll => 6,
        QueryKind::Combined { .. } => 7,
    }
}

#[derive(Default)]
struct Histogram {
    /// The last one holds everything slower than the widest bucket.
    buckets: [AtomicU64; BUCKETS + 1],
    total_ns: AtomicU64,
}

/// How long one index's searches took, by kind of query.
#[derive(Default)]
pub(crate) struct SearchTimes([Histogram; KINDS.len()]);

impl SearchTimes {
    pub(crate) fn add(&self, query: &QueryKind, took: Duration) {
        let ns = took.as_nanos() as u64;
        let h = &self.0[kind_of(query)];
        let bucket = ns.div_ceil(FIRST_BUCKET_NS).max(1).next_power_of_two().trailing_zeros();
        h.buckets[(bucket as usize).min(BUCKETS)].fetch_add(1, Ordering::Relaxed);
        h.total_ns.fetch_add(ns, Ordering::Relaxed);
    }
}

/// One slow search. The words are left out unless the operator asked for them, because what people
/// search for can be personal.
#[derive(Debug, Clone, Serialize)]
struct SlowSearch {
    /// Milliseconds since 1970.
    at: u64,
    index: String,
    ms: f64,
    kind: &'static str,
    words: usize,
    /// The query as JSON, cut off when it is long.
    #[serde(skip_serializing_if = "Option::is_none")]
    query: Option<String>,
    fields: FieldMask,
    /// The filters that were set, without their values.
    filters: Vec<&'static str>,
    excluded_words: usize,
    sort_by: SortBy,
    limit: usize,
    offset: usize,
    need_exact_total: bool,
    need_facets: bool,
    include_docs: bool,
    highlight: bool,
    correct_typos: bool,
    suggest_spelling: bool,
    total_hits: u64,
}

pub(crate) struct SlowLog {
    /// `None` keeps nothing.
    over: Option<Duration>,
    with_words: bool,
    kept: Mutex<VecDeque<SlowSearch>>,
}

fn query_text(q: &QueryKind) -> String {
    let mut text = serde_json::to_string(q).unwrap_or_default();
    if text.len() > SLOW_QUERY_BYTES {
        let end = (0..=SLOW_QUERY_BYTES).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0);
        text.truncate(end);
        text.shrink_to_fit();
        text.push('…');
    }
    text
}

fn filters_of(f: &FilterSpec) -> Vec<&'static str> {
    let set = [
        ("tenant_id", f.tenant_id.is_some()),
        ("tenant_ids", f.tenant_ids.is_some()),
        ("status", f.status.is_some()),
        ("statuses", f.statuses.is_some()),
        ("exclude_statuses", f.exclude_statuses.is_some()),
        ("category", f.category.is_some()),
        ("categories", f.categories.is_some()),
        ("exclude_categories", f.exclude_categories.is_some()),
        ("year_min", f.year_min.is_some()),
        ("year_max", f.year_max.is_some()),
    ];
    set.into_iter().filter_map(|(name, on)| on.then_some(name)).collect()
}

impl SlowLog {
    pub(crate) const fn new(over: Option<Duration>, with_words: bool) -> Self {
        Self { over, with_words, kept: Mutex::new(VecDeque::new()) }
    }

    pub(crate) fn add(&self, index: &str, req: &SearchRequest, took: Duration, total_hits: u64) {
        if self.over.is_none_or(|over| took < over) {
            return;
        }
        let mut slow = SlowSearch {
            at: 0,
            index: index.to_owned(),
            ms: took.as_secs_f64() * 1e3,
            kind: KINDS[kind_of(&req.query)],
            words: req.query.word_count(),
            query: self.with_words.then(|| query_text(&req.query)),
            fields: req.query.field_mask(),
            filters: filters_of(&req.filter),
            excluded_words: req.exclude_terms.len(),
            sort_by: req.sort_by,
            limit: req.limit,
            offset: req.offset,
            need_exact_total: req.need_exact_total,
            need_facets: req.need_facets,
            include_docs: req.include_docs,
            highlight: req.query.highlights(),
            correct_typos: req.correct_typos,
            suggest_spelling: req.suggest_spelling,
            total_hits,
        };
        let mut kept = self.kept.lock();
        // Read with the lock held, so that the entries are in order.
        slow.at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        if kept.len() == SLOW_KEPT {
            kept.pop_front();
        }
        kept.push_back(slow);
    }

    /// Newest first.
    pub(crate) fn write_json(&self, out: &mut Vec<u8>) {
        #[derive(Serialize)]
        struct Resp {
            slow_ms: Option<f64>,
            searches: Vec<SlowSearch>,
        }
        let searches = self.kept.lock().iter().rev().cloned().collect();
        let slow_ms = self.over.map(|d| d.as_secs_f64() * 1e3);
        let _ = serde_json::to_writer(out, &Resp { slow_ms, searches });
    }
}

/// Everything in Prometheus's text format. Index names need no escaping: see `is_valid_index_name`.
pub(crate) fn prometheus(reg: &IndexRegistry) -> String {
    let mut out = String::with_capacity(8 * 1024);
    let mut family = |name: &str, kind: &str, help: &str, rows: &[(String, f64)]| {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
        for (labels, v) in rows {
            let _ = writeln!(out, "{name}{labels} {v}");
        }
    };
    let build = format!(
        "{{version=\"{}\",git_sha=\"{}\",zstd=\"{}\"}}",
        talonsearch_core::VERSION,
        talonsearch_core::GIT_SHA,
        talonsearch_core::ZSTD
    );
    family("talonsearch_build_info", "gauge", "The running build.", &[(build, 1.0)]);
    let one = |v: u64| [(String::new(), v as f64)];
    let conns = reg.active_conns.load(Ordering::Relaxed) as u64;
    family("talonsearch_connections", "gauge", "Open HTTP connections.", &one(conns));
    family(
        "talonsearch_refused_searches_total",
        "counter",
        "Searches answered with 400: malformed, or over a limit.",
        &one(reg.refused.load(Ordering::Relaxed)),
    );

    let map = reg.indexes.load();
    let mut indexes: Vec<_> = map.iter().collect();
    indexes.sort_unstable_by_key(|(name, _)| *name);
    // Without those that cannot be read now, whose last numbers would look like new ones.
    let sizes: Vec<_> = indexes
        .iter()
        .filter_map(|(name, s)| Some((format!("{{index=\"{name}\"}}"), s.stats().ok()?.1)))
        .collect();
    let per_index = |value: &dyn Fn(&IndexSizes) -> usize| -> Vec<(String, f64)> {
        sizes.iter().map(|(labels, s)| (labels.clone(), value(s) as f64)).collect()
    };
    let docs = per_index(&|s| s.documents);
    family("talonsearch_documents", "gauge", "Documents that can be found.", &docs);
    let memory = per_index(&|s| s.memory_documents);
    let help = "Documents in memory, not yet in a segment.";
    family("talonsearch_memory_documents", "gauge", help, &memory);
    let segments = per_index(&|s| s.segments);
    family("talonsearch_segments", "gauge", "Segments on disk.", &segments);
    let stale: Vec<_> = reg
        .managed
        .iter()
        .map(|m| {
            let stale = m.stale.load(Ordering::Relaxed);
            (format!("{{index=\"{}\"}}", m.name), f64::from(stale))
        })
        .collect();
    let help = "1 while an index filled from a database may be behind it.";
    family("talonsearch_index_stale", "gauge", help, &stale);

    if let Some(cluster) = &reg.cluster {
        if reg.leader().is_some() {
            let copies = cluster.copying.health();
            let label = |index: &str| format!("{{index=\"{index}\"}}");
            let behind: Vec<_> =
                copies.iter().filter_map(|c| Some((label(&c.index), c.behind_seconds?))).collect();
            let help = "The copy has every write that the leader had taken this long ago.";
            family("talonsearch_copy_behind_seconds", "gauge", help, &behind);
            let failures: Vec<_> =
                copies.iter().map(|c| (label(&c.index), c.failures as f64)).collect();
            let help = "Times that following the leader failed. Each is tried again.";
            family("talonsearch_copy_failures_total", "counter", help, &failures);
            let look = &cluster.looking;
            let help = "Whether the leader told which indexes it has when it was last asked.";
            let answers = u64::from(look.problem.lock().is_none());
            family("talonsearch_leader_answers", "gauge", help, &one(answers));
            let help = "Times that asking the leader for its indexes failed.";
            let failures = look.failures.load(Ordering::Relaxed);
            family("talonsearch_leader_failures_total", "counter", help, &one(failures));
        } else {
            let copies: Vec<_> = sizes
                .iter()
                .zip(&indexes)
                .map(|((l, _), (_, s))| (l.clone(), s.copies()))
                .collect();
            let of = |value: &dyn Fn(&(usize, u64)) -> f64| -> Vec<(String, f64)> {
                copies.iter().map(|(l, c)| (l.clone(), value(c))).collect()
            };
            let help = "Servers that have asked for this index in the last two minutes.";
            family("talonsearch_copies", "gauge", help, &of(&|c| c.0 as f64));
            let help = "Bytes of replaced files that are kept for servers still copying them.";
            family("talonsearch_kept_for_copies_bytes", "gauge", help, &of(&|c| c.1 as f64));
        }
    }

    let jobs: Vec<_> = indexes
        .iter()
        .flat_map(|(name, s)| {
            s.background_jobs().map(|j| (format!("{{index=\"{name}\",job=\"{}\"}}", j.name), j))
        })
        .collect();
    let rows = |value: &dyn Fn(&talonsearch_core::JobStats) -> f64| -> Vec<(String, f64)> {
        jobs.iter().map(|(labels, j)| (labels.clone(), value(j))).collect()
    };
    let help = "Finished background jobs: flushes move documents from memory to disk, merges join segments.";
    family("talonsearch_background_runs_total", "counter", help, &rows(&|j| j.runs as f64));
    let help = "Time spent in finished background jobs.";
    family(
        "talonsearch_background_seconds_total",
        "counter",
        help,
        &rows(&|j| j.time.as_secs_f64()),
    );
    let help = "Background jobs that failed. Each is tried again.";
    family("talonsearch_background_failures_total", "counter", help, &rows(&|j| j.failures as f64));

    let name = "talonsearch_search_seconds";
    let _ = writeln!(
        out,
        "# HELP {name} Time per search, by index and kind of query. Index * is for searches over several together.\n# TYPE {name} histogram"
    );
    let times = indexes.iter().map(|(name, served)| (name.as_str(), &served.times));
    for (index, times) in times.chain([(crate::several::NAME, &reg.several)]) {
        for (kind, h) in KINDS.iter().zip(&times.0) {
            let counts: Vec<u64> = h.buckets.iter().map(|b| b.load(Ordering::Relaxed)).collect();
            let total: u64 = counts.iter().sum();
            if total == 0 {
                continue;
            }
            let labels = format!("index=\"{index}\",kind=\"{kind}\"");
            let mut sum = 0;
            for (i, n) in counts[..BUCKETS].iter().enumerate() {
                sum += n;
                let le = Duration::from_nanos(FIRST_BUCKET_NS << i).as_secs_f64();
                let _ = writeln!(out, "{name}_bucket{{{labels},le=\"{le}\"}} {sum}");
            }
            let seconds = Duration::from_nanos(h.total_ns.load(Ordering::Relaxed)).as_secs_f64();
            let _ = writeln!(
                out,
                "{name}_bucket{{{labels},le=\"+Inf\"}} {total}\n{name}_sum{{{labels}}} {seconds}\n{name}_count{{{labels}}} {total}"
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_lands_in_the_first_bucket_that_holds_it() {
        let t = SearchTimes::default();
        let ns = [1, 10_000, 10_001, 20_000, 20_001, 5_242_880_000, 5_242_880_001, 60_000_000_000];
        for n in ns {
            t.add(&QueryKind::MatchAll, Duration::from_nanos(n));
        }
        let got = t.0[6].buckets.each_ref().map(|b| b.load(Ordering::Relaxed));
        let mut want = [0; BUCKETS + 1];
        (want[0], want[1], want[2], want[19], want[20]) = (2, 2, 1, 1, 2);
        assert_eq!(got, want);
    }

    #[test]
    fn the_slow_log_keeps_the_newest_and_leaves_the_words_out() {
        let req = |word: &str| SearchRequest {
            query: QueryKind::Prefix {
                prefix: word.to_owned(),
                field_mask: FieldMask::Title,
                highlight: false,
            },
            filter: FilterSpec { tenant_id: Some(7), ..FilterSpec::default() },
            ..SearchRequest::default()
        };
        let read = |log: &SlowLog| {
            let mut out = Vec::new();
            log.write_json(&mut out);
            serde_json::from_slice::<serde_json::Value>(&out).unwrap()
        };
        let log = SlowLog::new(Some(Duration::from_millis(5)), false);
        for i in 0..200 {
            log.add("a", &req("secret"), Duration::from_millis(if i % 2 == 0 { 4 } else { 5 }), i);
        }
        let v = read(&log);
        assert_eq!(v["searches"].as_array().unwrap().len(), 100);
        assert_eq!(v["searches"][0]["total_hits"], 199);
        assert_eq!(v["searches"][0]["filters"], serde_json::json!(["tenant_id"]));
        assert!(!v.to_string().contains("secret"));
        for _ in 0..200 {
            log.add("a", &req("secret"), Duration::from_secs(1), 0);
        }
        assert_eq!(read(&log)["searches"].as_array().unwrap().len(), SLOW_KEPT);

        let log = SlowLog::new(Some(Duration::ZERO), true);
        log.add("a", &req("shown"), Duration::ZERO, 0);
        assert!(read(&log)["searches"][0]["query"].as_str().unwrap().contains("shown"));
        // However long the query was, little of it is kept.
        log.add("a", &req(&"é".repeat(1 << 20)), Duration::ZERO, 0);
        let kept = read(&log)["searches"][0]["query"].as_str().unwrap().len();
        assert!((SLOW_QUERY_BYTES - 4..SLOW_QUERY_BYTES + 4).contains(&kept), "{kept}");
        let off = SlowLog::new(None, true);
        off.add("a", &req("x"), Duration::from_secs(9), 0);
        assert_eq!(read(&off), serde_json::json!({ "slow_ms": null, "searches": [] }));
    }
}
