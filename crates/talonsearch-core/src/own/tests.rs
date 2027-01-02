//! Filters on the caller's own fields find what a plain look at every document finds, however the
//! documents are spread over segments and memory.

use super::order::{PASSED, READS};
use crate::{
    freeze, CompleteRequest, DocInput, DocMapper, FilterSpec, IndexSchema, Mapped, SearchBody,
    SearchHit, SearchRequest, SeveralIndexes, TalonEngine,
};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::test_dir::TempDir;

impl TempDir {
    fn new(name: &str) -> Self {
        Self::of("own", name, true)
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963);
        (self.0 >> 33) as usize % n
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// A field of random documents: how its values are made, and how often a document has none or several.
#[derive(Clone)]
struct Field {
    name: String,
    kind: &'static str,
    /// How many different values it can have.
    different: usize,
    none_in: usize,
    several_in: usize,
    /// Its numbers are whole ones, this one and those up to `2^bits - 1` more, divided by ten to the
    /// power of `decimals`. Blocks of them need every number of bits that there is.
    from: f64,
    bits: u32,
    decimals: i32,
}

impl Field {
    fn random(rng: &mut Rng, at: usize) -> Self {
        let often = [1, 2, 10, 1_000_000];
        Self {
            // In no order, so that the order of the settings is another one than that of the names.
            name: format!("{}{at}", ["m", "a", "z", "ü \"x\""][rng.below(4)]),
            kind: ["filter", "number", "date"][rng.below(3)],
            different: [1, 3, 40, 1_500, 1_000_000][rng.below(5)],
            none_in: often[rng.below(4)] + 1,
            several_in: often[rng.below(4)] + 1,
            from: [0.0, 1.0, -5.0, -1e6][rng.below(4)],
            // Those around 32 bits are packed in another way than the others.
            bits: [rng.below(54), 31 + rng.below(3), 32][rng.below(3)] as u32,
            decimals: [0, 2][rng.below(2)],
        }
    }

    /// One of the numbers of this field, often the first or the last.
    fn number(&self, rng: &mut Rng) -> f64 {
        let last = (1u64 << self.bits) - 1;
        let more = match rng.below(6) {
            0 => 0,
            1 => last,
            2 => last / 2 + 1,
            _ => ((rng.below(1 << 31) as u64) << 31 | rng.below(1 << 31) as u64) & last,
        };
        (self.from + more as f64) / 10f64.powi(self.decimals)
    }

    /// The end of a range: a value, or a number right beside one. Often the first or the last.
    fn end(&self, rng: &mut Rng) -> Value {
        if self.kind != "number" || rng.one_in(3) {
            return self.value(rng);
        }
        let near = [0, 1, (1u64 << self.bits) - 1][rng.below(3)];
        let n = (self.from + near as f64) / 10f64.powi(self.decimals);
        json!([n.next_down(), n, n.next_up()][rng.below(3)])
    }

    /// A range that is mostly open at one end.
    fn range(&self, rng: &mut Rng) -> Value {
        let mut range = json!({});
        if !rng.one_in(3) {
            range["min"] = self.end(rng);
        }
        if range == json!({}) || rng.one_in(3) {
            range["max"] = self.end(rng);
        }
        range
    }

    /// A value as a program could send it.
    fn value(&self, rng: &mut Rng) -> Value {
        let n = rng.below(self.different);
        match self.kind {
            "filter" => match n % 6 {
                5 => json!(n % 4 == 1),
                0 => json!(format!("value {n} of a longer kind")),
                1 => json!(n),
                2 => json!(format!("Ä{n}")),
                // The same in capitals and without.
                3 => json!(format!("a{n:X}")),
                _ => json!(format!("A{:x}", n - 1)),
            },
            "number" if n % 3 > 0 => json!(self.number(rng)),
            "number" if n % 41 == 40 => {
                let odd = [f64::MIN_POSITIVE, -5e-324, -0.0, 4_294_967_296.0].map(Value::from);
                let ends = [json!(i64::MIN), json!(u64::MAX - 2047)];
                odd.iter().chain(&ends).nth(rng.below(6)).unwrap().clone()
            }
            "number" => match rng.below(4) {
                0 => json!((n as f64 / 100.0).to_string()),
                1 if n % 7 == 0 => json!((n as i64 % 1000) << 53),
                2 if n % 11 == 0 => json!(-(n as i64)),
                _ => json!(n as f64 / 100.0),
            },
            _ => {
                let seconds = 1_600_000_000 + n as u64 * 977;
                match rng.below(3) {
                    0 => json!(seconds),
                    1 => json!(seconds * 1000 + n as u64 % 1000),
                    _ => json!(format!(
                        "20{:02}-{:02}-{:02}T10:00:00+02:00",
                        n % 90,
                        n % 12 + 1,
                        n % 28 + 1
                    )),
                }
            }
        }
    }

    fn values(&self, rng: &mut Rng) -> Value {
        if rng.one_in(self.none_in) {
            return [json!(null), json!([]), json!(""), json!([null])][rng.below(4)].clone();
        }
        if rng.one_in(self.several_in) {
            return (0..rng.below(6)).map(|_| self.value(rng)).collect();
        }
        self.value(rng)
    }

    fn filter(&self, rng: &mut Rng) -> Value {
        let list = |rng: &mut Rng| -> Value {
            let count = [0, 1, 1, 2, 3, 12][rng.below(6)];
            (0..count).map(|_| self.value(rng)).collect()
        };
        let ranges = matches!(self.kind, "number" | "date");
        match rng.below(8) {
            0 => json!({ "exists": rng.one_in(2) }),
            1 => list(rng),
            2 => json!({ "not": list(rng) }),
            3 => json!({ "all": [self.value(rng), self.value(rng)] }),
            4 => json!({ "all": [self.value(rng)], "not": [self.value(rng)] }),
            5 | 6 if ranges => self.range(rng),
            7 if self.kind == "date" => json!(["2020-09", "2021", "2020-09-13"][rng.below(3)]),
            _ => self.value(rng),
        }
    }
}

/// The plain reading of a value, on its own and not with the code of the engine. Dates in milliseconds.
#[derive(Debug, Clone, PartialEq, PartialOrd)]
enum Plain {
    Number(f64),
    Text(String),
}

fn days_before(year: i64, month: i64, day: i64) -> i64 {
    let is_leap = |y: i64| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let mut days: i64 = (1970..year).map(|y| if is_leap(y) { 366 } else { 365 }).sum();
    let february = if is_leap(year) { 29 } else { 28 };
    let months = [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    days += months[..month as usize - 1].iter().sum::<i64>();
    days + day - 1
}

/// The first and the last value that `value` stands for.
fn plain(kind: &str, value: &Value) -> Option<(Plain, Plain)> {
    let written = match value {
        Value::Null => return None,
        Value::String(s) if s.is_empty() => return None,
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let numbers = |a: f64, b: f64| Some((Plain::Number(a), Plain::Number(b)));
    match kind {
        "filter" => Some((Plain::Text(written.clone()), Plain::Text(written))),
        "number" => {
            let n: f64 = written.parse().unwrap();
            numbers(n + 0.0, n + 0.0)
        }
        _ if value.is_number() => {
            let n: f64 = written.parse().unwrap();
            let n = if n < 1e11 { n * 1000.0 } else { n };
            numbers(n, n)
        }
        _ => {
            let part =
                |at: std::ops::Range<usize>| written.get(at).map(|s| s.parse::<i64>().unwrap());
            let (year, month, day) = (part(0..4).unwrap(), part(5..7), part(8..10));
            let day_of = |y, m, d| days_before(y, m, d) as f64 * 86_400_000.0;
            let start = day_of(year, month.unwrap_or(1), day.unwrap_or(1));
            match (month, day) {
                _ if written.len() > 10 => {
                    numbers(start + 8.0 * 3_600_000.0, start + 8.0 * 3_600_000.0)
                }
                (Some(_), Some(_)) => numbers(start, start + 86_399_999.0),
                (Some(12) | None, _) => numbers(start, day_of(year + 1, 1, 1) - 1.0),
                (Some(m), None) => numbers(start, day_of(year, m + 1, 1) - 1.0),
            }
        }
    }
}

fn list_of(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_else(|| vec![value.clone()])
}

/// Whether a document passes a filter on one field, by the words of the documentation.
fn passes(kind: &str, has: &Value, wanted: &Value) -> bool {
    let has: Vec<Plain> = list_of(has).iter().filter_map(|v| plain(kind, v)).map(|v| v.0).collect();
    let is = |wanted: &Value| {
        let (from, to) = plain(kind, wanted).unwrap();
        has.iter().any(|v| from <= *v && *v <= to)
    };
    let Value::Object(wanted) = wanted else {
        return list_of(wanted).iter().any(is);
    };
    let range = (wanted.get("min"), wanted.get("max"));
    let in_range = |v: &Plain| {
        range.0.is_none_or(|min| plain(kind, min).unwrap().0 <= *v)
            && range.1.is_none_or(|max| *v <= plain(kind, max).unwrap().1)
    };
    wanted.get("exists").is_none_or(|exists| *exists == json!(!has.is_empty()))
        && wanted.get("all").is_none_or(|all| list_of(all).iter().all(is))
        && wanted.get("not").is_none_or(|not| !list_of(not).iter().any(is))
        && (range == (None, None) || has.iter().any(in_range))
}

/// Every document as it was sent, and as the engine reads it.
type Docs = BTreeMap<u64, (Map<String, Value>, DocInput)>;

fn has_all(doc: &Map<String, Value>, fields: &[Field], filter: &Map<String, Value>) -> bool {
    filter.iter().all(|(name, wanted)| {
        if name == "customer" {
            return doc[name] == *wanted;
        }
        let kind = fields.iter().find(|f| f.name == *name).unwrap().kind;
        passes(kind, doc.get(name).unwrap_or(&Value::Null), wanted)
    })
}

fn random_filter(rng: &mut Rng, fields: &[Field]) -> Map<String, Value> {
    let mut filter = Map::new();
    if rng.one_in(3) {
        filter.insert("customer".into(), json!(rng.below(4)));
    }
    for _ in 0..rng.below(4) {
        let field = &fields[rng.below(fields.len())];
        filter.insert(field.name.clone(), field.filter(rng));
    }
    filter
}

/// What a search can ask for beside its text, its filter, `facets` and `sort`. None of it changes which
/// documents are found, except `exclude_terms`.
fn random_options(rng: &mut Rng) -> Map<String, Value> {
    let words = [json!(["rare"]), json!(["other", "absent"]), json!(["common"])];
    let spelling = ["allow_typos", "suggest_spelling"][rng.below(2)];
    let options = [
        ("exclude_terms", words[rng.below(3)].clone()),
        ("weights", json!({ "title": 1 + rng.below(9) })),
        ("enable_proximity_boost", json!(false)),
        ("snippet_chars", json!(24 + rng.below(100))),
        ("highlight_pre", json!("[")),
        ("highlight", json!(true)),
        ("include_docs", json!(true)),
        ("explain", json!(true)),
        ("profile", json!(true)),
        (spelling, json!(true)),
    ];
    let picked = options.into_iter().filter(|_| rng.one_in(4));
    picked.map(|(name, value)| (name.to_owned(), value)).collect()
}

/// Whether a document has the words of the search and none that its options leave out.
/// More than one simpler search can say, so it takes the way of the combined ones.
const COMBINED: &str = "(rare | \"common\") -other";

fn has_words(doc: &Map<String, Value>, query: &str, options: &Map<String, Value>) -> bool {
    let title = doc["title"].as_str().unwrap();
    let without = options.get("exclude_terms").and_then(Value::as_array).into_iter().flatten();
    let is_out = |word: &Value| title.contains(word.as_str().unwrap());
    let (query, no_other) = query.strip_suffix(" -other").map_or((query, false), |q| (q, true));
    let mut words = query.split(" | ").map(|word| word.trim_matches(['(', ')', '"']));
    (query == "*" || words.any(|word| title.contains(word)))
        && !(no_other && title.contains("other"))
        && !without.into_iter().any(is_out)
}

fn request(engine: &TalonEngine, query: &str, filter: &Value, sort: &str) -> SearchRequest {
    let wanted = json!({
        "query": query, "filter": filter, "limit": 1000, "need_exact_total": true, "sort": [sort],
    });
    request_of(engine, wanted)
}

fn request_of(engine: &TalonEngine, wanted: Value) -> SearchRequest {
    asked_of(engine.mapper(), wanted).unwrap()
}

fn asked_of(mapper: &DocMapper, asked: Value) -> Result<SearchRequest, String> {
    let body: SearchBody = serde_json::from_value(asked).map_err(|e| e.to_string())?;
    body.into_search_request(mapper)
}

/// What a search finds must be the documents that pass, for every way that a search takes.
fn assert_finds(
    rng: &mut Rng,
    engine: &TalonEngine,
    docs: &Docs,
    fields: &[Field],
    filter: &Map<String, Value>,
) {
    let given = Value::Object(filter.clone());
    let read: FilterSpec = engine.mapper().read_filter(given.clone()).unwrap();
    let mut right: BTreeSet<u64> = BTreeSet::new();
    for (&id, (doc, read_doc)) in docs {
        let is_right = has_all(doc, fields, filter);
        // The engine's own look at one document, which a sync takes for its scope.
        if id % 5 == 0 {
            assert_eq!(read.matches_doc(read_doc), is_right, "{given} on {doc:?}");
        }
        if is_right {
            right.insert(id);
        }
    }
    for (query, sort) in [
        ("*", "relevance"),
        ("common", "relevance"),
        ("rare", "relevance"),
        ("*", "id"),
        ("common | rare", "-id"),
        (COMBINED, "relevance"),
        (COMBINED, "-id"),
    ] {
        let options = random_options(rng);
        let mut asked = json!({
            "query": query, "filter": given, "limit": 1000, "need_exact_total": true, "sort": [sort],
        });
        asked.as_object_mut().unwrap().extend(options.clone());
        let what = asked.to_string();
        let found = engine.search(&request_of(engine, asked)).unwrap();
        let has = |id: &&u64| has_words(&docs[*id].0, query, &options);
        let wanted: Vec<u64> = right.iter().filter(has).copied().collect();
        assert_eq!(found.total_hits as usize, wanted.len(), "{what}");
        let ids: BTreeSet<u64> = found.hits.iter().map(|hit| hit.id).collect();
        assert_eq!(ids.len(), wanted.len().min(1000));
        assert!(ids.iter().all(|id| wanted.binary_search(id).is_ok()), "{what}");
    }
}

/// A sync with this filter deletes the documents that pass and were not sent, and no other.
fn assert_sync(
    engine: &TalonEngine,
    rng: &mut Rng,
    docs: &mut Docs,
    fields: &[Field],
    filter: Map<String, Value>,
) {
    let scope = engine.mapper().read_filter(Value::Object(filter.clone())).unwrap();
    let is_in =
        |(_, (doc, _)): &(&u64, &(Map<String, Value>, DocInput))| has_all(doc, fields, &filter);
    let scoped: Vec<u64> = docs.iter().filter(is_in).map(|(&id, _)| id).collect();
    let (sent, gone): (Vec<u64>, Vec<u64>) = scoped.into_iter().partition(|_| !rng.one_in(6));
    let token = engine.sync_begin(scope).unwrap();
    for ids in sent.chunks(500) {
        let part: Vec<_> = ids.iter().map(|id| &docs[id].0).collect();
        let part = engine.mapper().parse_docs(&serde_json::to_vec(&part).unwrap()).unwrap();
        engine.sync_put(&token, part).unwrap();
    }
    let report = engine.sync_commit(&token, true).unwrap();
    docs.retain(|id, _| !gone.contains(id));
    let filter = Value::Object(filter);
    assert_eq!((report.written, report.unchanged), (0, sent.len()), "{filter}");
    let lost: Vec<_> = docs.keys().filter(|&&id| engine.get_doc(id).unwrap().is_none()).collect();
    assert!(lost.is_empty(), "{filter} deleted {lost:?}");
    assert_eq!((report.deleted, engine.sizes().documents), (gone.len(), docs.len()), "{filter}");
}

/// The text of a moment, by counting the days of whole years and months.
fn iso(ms: f64) -> String {
    let (ms, day_ms) = (ms.round() as i64, 86_400_000);
    let day = ms.div_euclid(day_ms);
    let year = (1970..10_000).take_while(|&y| days_before(y, 1, 1) <= day).last().unwrap();
    let month = (1..=12).take_while(|&m| days_before(year, m, 1) <= day).last().unwrap();
    let of_month = day - days_before(year, month, 1) + 1;
    let s = ms.rem_euclid(day_ms) / 1000;
    let rest = ms.rem_euclid(1000);
    let rest = if rest == 0 { String::new() } else { format!(".{rest:03}") };
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    format!("{year:04}-{month:02}-{of_month:02}T{h:02}:{m:02}:{s:02}{rest}Z")
}

fn shown(kind: &str, value: &Plain) -> Value {
    match value {
        Plain::Text(text) => text.parse::<bool>().map_or_else(|_| json!(text), Value::from),
        Plain::Number(n) if kind == "date" => json!(iso(*n)),
        Plain::Number(n) if n.fract() == 0.0 && *n >= 0.0 => json!(*n as u64),
        Plain::Number(n) if n.fract() == 0.0 => json!(*n as i64),
        Plain::Number(n) => json!(n),
    }
}

/// The first moment of the period that a moment is in, from the letters of its text.
fn period_start(every: &str, ms: f64) -> f64 {
    let day = 86_400_000.0;
    let text = iso(ms);
    let first = |m: i64| days_before(text[..4].parse().unwrap(), m, 1) as f64 * day;
    let month: i64 = text[5..7].parse().unwrap();
    match every {
        "hour" => ms - ms % 3_600_000.0,
        "day" => ms - ms % day,
        // 1970-01-05 was a Monday.
        "week" => ms - (ms - 4.0 * day).rem_euclid(7.0 * day),
        "month" => first(month),
        "quarter" => first((month - 1) / 3 * 3 + 1),
        _ => first(1),
    }
}

fn next_period(every: &str, start: f64) -> f64 {
    let days = match every {
        "hour" => return start + 3_600_000.0,
        "day" => 1.0,
        "week" => 7.0,
        "month" => 32.0,
        "quarter" => 95.0,
        _ => 367.0,
    };
    period_start(every, start + days * 86_400_000.0)
}

fn random_facet(rng: &mut Rng, field: &Field) -> Value {
    let ranges = matches!(field.kind, "number" | "date");
    match rng.below(5) {
        0 => json!(field.name),
        1 | 2 if ranges => {
            let mut edges: Vec<Value> = (0..=rng.below(6)).map(|_| field.end(rng)).collect();
            let order = |v: &Value| plain(field.kind, v).unwrap().0;
            edges.sort_by(|a, b| order(a).partial_cmp(&order(b)).unwrap());
            edges.dedup_by(|a, b| order(a) == order(b));
            json!({ "field": field.name, "buckets": edges })
        }
        3 if field.kind == "date" => {
            let every = ["hour", "day", "week", "month", "quarter", "year"][rng.below(6)];
            let mut facet = json!({ "field": field.name, "every": every });
            if rng.one_in(2) {
                facet["limit"] = json!(1 + rng.below(20));
            }
            facet
        }
        _ => json!({ "field": field.name, "limit": ([1, 3, 1000][rng.below(3)]) }),
    }
}

/// The counts of one field, by a look at every document of `docs`.
fn plain_counts<'a>(
    field: &Field,
    facet: &Value,
    docs: impl Iterator<Item = &'a Map<String, Value>>,
) -> Value {
    let kind = field.kind;
    let values = |doc: &Map<String, Value>| -> Vec<Plain> {
        let has = list_of(doc.get(&field.name).unwrap_or(&Value::Null));
        let mut has: Vec<Plain> = has.iter().filter_map(|v| Some(plain(kind, v)?.0)).collect();
        has.sort_by(|a, b| a.partial_cmp(b).unwrap());
        has.dedup();
        has
    };
    let docs: Vec<Vec<Plain>> = docs.map(values).collect();
    let with: Vec<&Vec<Plain>> = docs.iter().filter(|has| !has.is_empty()).collect();
    let mut out = json!({ "without_value": docs.len() - with.len() });
    let mut all: Vec<&Plain> = with.iter().flat_map(|has| has.iter()).collect();
    all.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if let (true, Some(first), Some(last)) =
        (matches!(kind, "number" | "date"), all.first(), all.last())
    {
        (out["lowest"], out["highest"]) = (shown(kind, first), shown(kind, last));
    }
    let limit = facet["limit"].as_u64().map(|l| l as usize);
    let ms = |v: &Plain| if let Plain::Number(n) = v { *n } else { f64::NAN };
    let left_out = |values: usize, is_listed: &dyn Fn(&Plain) -> bool| {
        let without = with.iter().filter(|has| !has.iter().any(is_listed)).count();
        json!({ "values": values, "documents": without })
    };
    if let Some(edges) = facet["buckets"].as_array() {
        let edges: Vec<Plain> = edges.iter().map(|e| plain(kind, e).unwrap().0).collect();
        let range = |at: usize| {
            let (from, to) = (at.checked_sub(1).map(|at| &edges[at]), edges.get(at));
            let is_in = |v: &&Plain| from.is_none_or(|f| f <= *v) && to.is_none_or(|t| *v < t);
            let count = with.iter().filter(|has| has.iter().any(|v| is_in(&v))).count();
            let mut range = json!({ "count": count });
            if let Some(v) = from {
                range["from"] = shown(kind, v);
            }
            if let Some(v) = to {
                range["to"] = shown(kind, v);
            }
            range
        };
        out["ranges"] = (0..=edges.len()).map(range).collect();
        out["left_out"] = json!({ "values": 0, "documents": 0 });
    } else if let Some(every) = facet["every"].as_str() {
        let mut periods: BTreeMap<i64, usize> = BTreeMap::new();
        for has in &with {
            let of_doc: BTreeSet<i64> =
                has.iter().map(|v| period_start(every, ms(v)) as i64).collect();
            for start in of_doc {
                *periods.entry(start).or_default() += 1;
            }
        }
        let more = periods.len().saturating_sub(limit.unwrap_or(1000));
        let listed: Vec<(i64, usize)> = periods.into_iter().skip(more).collect();
        let first = listed.first().map_or(0.0, |l| l.0 as f64);
        let range = |&(from, count): &(i64, usize)| {
            let to = next_period(every, from as f64);
            json!({ "from": iso(from as f64), "to": iso(to), "count": count })
        };
        out["ranges"] = listed.iter().map(range).collect();
        out["left_out"] = left_out(more, &|v| ms(v) >= first);
        if more == 0 {
            out["left_out"]["documents"] = json!(0);
        }
    } else {
        let mut values: Vec<(&Plain, usize)> =
            all.chunk_by(|a, b| a == b).map(|same| (same[0], same.len())).collect();
        // Keeps the order of equally common ones.
        values.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let more = values.len().saturating_sub(limit.unwrap_or(10));
        values.truncate(limit.unwrap_or(10));
        let one = |(v, count): &(&Plain, usize)| json!({ "value": shown(kind, v), "count": count });
        out["values"] = values.iter().map(one).collect();
        out["left_out"] = left_out(more, &|v| values.iter().any(|(listed, _)| *listed == v));
    }
    out
}

/// The counts of random fields must be those of a plain look at every document, without the filter on
/// the counted field itself.
fn assert_counts(
    rng: &mut Rng,
    engine: &TalonEngine,
    docs: &Docs,
    fields: &[Field],
    filter: &Map<String, Value>,
) {
    let mut facets = Vec::new();
    let mut counted: Vec<&Field> = Vec::new();
    for _ in 0..=rng.below(3) {
        let field = &fields[rng.below(fields.len())];
        if !counted.iter().any(|f| f.name == field.name) {
            facets.push(random_facet(rng, field));
            counted.push(field);
        }
    }
    let word = ["*", "common", "rare", COMBINED][rng.below(4)];
    let mut wanted = json!({ "query": word, "filter": filter, "facets": facets, "limit": 5, "sort": (["relevance", "id"][rng.below(2)]) });
    let options = random_options(rng);
    wanted.as_object_mut().unwrap().extend(options.clone());
    let asked = wanted.clone();
    let found = engine.search(&request_of(engine, wanted)).unwrap();
    let found = serde_json::to_value(&found).unwrap();
    for (field, facet) in counted.iter().zip(&facets) {
        let mut others = filter.clone();
        others.remove(&field.name);
        let is_found = |doc: &&Map<String, Value>| {
            has_words(doc, word, &options) && has_all(doc, fields, &others)
        };
        let right = plain_counts(field, facet, docs.values().map(|(doc, _)| doc).filter(is_found));
        assert_eq!(found["facets"][&field.name], right, "{asked}");
    }
}

/// Of a document, one for each field of an order.
type Values = Vec<Option<Plain>>;

/// Random orders give what sorting every document gives, on every page.
fn assert_sorted(
    rng: &mut Rng,
    engine: &TalonEngine,
    docs: &Docs,
    fields: &[Field],
    filter: &Map<String, Value>,
) {
    let mut by: Vec<(&Field, bool)> = Vec::new();
    for _ in 0..rng.below(4) {
        let field = &fields[rng.below(fields.len())];
        if !by.iter().any(|(f, _)| f.name == field.name) {
            by.push((field, rng.one_in(2)));
        }
    }
    let mut sort: Vec<String> =
        by.iter().map(|(f, down)| format!("{}{}", if *down { "-" } else { "" }, f.name)).collect();
    let end = ["", "relevance", "id", "-id"][rng.below(if by.is_empty() { 1 } else { 4 })];
    let end = if by.is_empty() { ["id", "-id"][rng.below(2)] } else { end };
    sort.extend((!end.is_empty()).then(|| end.to_owned()));
    let word = ["*", "common", "rare | common", COMBINED, "-rare"][rng.below(5)];
    let options = Value::Object(random_options(rng));
    let with_options = |mut asked: Value| {
        asked.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        asked
    };
    let asked = with_options(json!({ "query": word, "filter": filter, "sort": sort }));
    let with = |more: Value| {
        let mut asked = asked.clone();
        for (key, value) in more.as_object().unwrap() {
            asked[key] = value.clone();
        }
        request_of(engine, asked)
    };

    // Equal ones come as in a search by relevance.
    let relevance = with_options(json!({ "query": word, "filter": filter, "limit": 1000 }));
    let by_relevance = SearchRequest { limit: 100_000, ..request_of(engine, relevance) };
    let ranked = engine.search_unclamped(&by_relevance).unwrap().hits;
    // The value that decides: the lowest, or the highest the other way round.
    let value = |id: u64, field: &Field, down: bool| -> Option<Plain> {
        let has = list_of(docs[&id].0.get(&field.name).unwrap_or(&Value::Null));
        let has = has.iter().filter_map(|v| Some(plain(field.kind, v)?.0));
        let order = |a: &Plain, b: &Plain| compare(a, b).then(a.partial_cmp(b).unwrap());
        if down {
            has.max_by(order)
        } else {
            has.min_by(order)
        }
    };
    let mut right: Vec<u64> = ranked.iter().map(|hit| hit.id).collect();
    let values =
        |id: u64| -> Values { by.iter().map(|&(field, down)| value(id, field, down)).collect() };
    let order = |(a_values, a): (&Values, u64), (b_values, b): (&Values, u64)| {
        let pairs = a_values.iter().zip(b_values).zip(&by);
        let orders = pairs.map(|(values, (_, down))| match values {
            (None, None) => Ordering::Equal,
            (None, _) => Ordering::Greater,
            (_, None) => Ordering::Less,
            (Some(a), Some(b)) if *down => compare(b, a),
            (Some(a), Some(b)) => compare(a, b),
        });
        let by_values = orders.into_iter().find(|order| order.is_ne());
        by_values.unwrap_or(match end {
            "id" => a.cmp(&b),
            "-id" => b.cmp(&a),
            _ => Ordering::Equal,
        })
    };
    let keys: BTreeMap<u64, Values> = right.iter().map(|&id| (id, values(id))).collect();
    right.sort_by(|&a, &b| order((&keys[&a], a), (&keys[&b], b)));
    let ids = |hits: &[SearchHit]| -> Vec<u64> { hits.iter().map(|hit| hit.id).collect() };

    let (offset, limit) = ([0, 0, 1, 7, 300][rng.below(5)], [1, 5, 20, 1000][rng.below(4)]);
    let page = engine
        .search(&with(json!({ "offset": offset, "limit": limit, "need_exact_total": true })))
        .unwrap();
    let wanted: Vec<u64> = right.iter().skip(offset).take(limit).copied().collect();
    assert_eq!(ids(&page.hits), wanted, "{asked} from {offset}, {limit}");
    assert_eq!(page.total_hits as usize, right.len(), "{asked}");
    let mut next = None;
    if let Some(last) = page.hits.last().filter(|_| end.ends_with("id") && page.hits.len() == limit)
    {
        let mut values: Vec<Value> = by
            .iter()
            .map(|&(field, down)| {
                let shown = value(last.id, field, down).map(|v| shown(field.kind, &v));
                // JavaScript would round these.
                let is_large = |v: &Value| v.as_f64().is_some_and(|n| n.abs() >= 2f64.powi(53));
                match shown {
                    Some(value) if is_large(&value) => value.to_string().into(),
                    shown => shown.unwrap_or(Value::Null),
                }
            })
            .collect();
        values.push(json!(last.id));
        next = Some(values);
    }
    assert_eq!(page.next, next, "{asked}");

    // The pages of an embedding program, which are of one moment.
    let (mut hits, mut more) = engine.first_hits(with(json!({ "limit": 20 })), None).unwrap();
    while let Some(pages) = more {
        let next = engine.next_hits(pages).unwrap();
        hits.extend(next.0);
        more = next.1;
    }
    assert_eq!(ids(&hits), right, "{asked} page by page");

    if end.ends_with("id") {
        let limit = [70, 400, 1000][rng.below(3)];
        let (mut all, mut after) = (Vec::new(), Value::Null);
        loop {
            let found = engine.search(&with(json!({ "limit": limit, "after": after }))).unwrap();
            all.extend(ids(&found.hits));
            let Some(next) = found.next else { break };
            after = json!(next);
        }
        assert_eq!(all, right, "{asked} after {limit} each");

        // Values that no document has any more, as when the last hit has changed since.
        let mut after: Vec<Value> = by
            .iter()
            .map(|(field, _)| if rng.one_in(9) { Value::Null } else { field.end(rng) })
            .collect();
        let made = by.iter().zip(&after).map(|((f, _), v)| Some(plain(f.kind, v)?.0)).collect();
        let id = rng.below(6_000) as u64;
        after.push(json!(id));
        let mut hits = engine.search(&with(json!({ "limit": 1000, "after": after }))).unwrap().hits;
        let is_after = |other: &&u64| order((&keys[other], **other), (&made, id)).is_gt();
        let right: Vec<u64> = right.iter().filter(is_after).take(1000).copied().collect();
        assert_eq!(ids(&std::mem::take(&mut hits)), right, "{asked} after {after:?}");
    }
}

/// An index with documents of a brand and a price each, whose first ones are on disk.
fn brands(dir: &Path, schema: &str, docs: &[Value], on_disk: usize) -> TalonEngine {
    let engine = TalonEngine::create_empty(dir, serde_json::from_str(schema).unwrap()).unwrap();
    for (docs, flush) in [(&docs[..on_disk], true), (&docs[on_disk..], false)] {
        engine.upsert(engine.mapper().docs_from_value(docs.into()).unwrap()).unwrap();
        if flush {
            engine.flush_l0(1).unwrap();
        }
    }
    engine
}

const BRANDS: &str =
    r#"{"fields": {"id": "id", "title": "title", "brand": "filter", "price": "number"}}"#;

#[test]
fn id_pages_skip_deleted_rows_and_gaps_in_the_matches() {
    let dir = TempDir::new("id_gaps");
    let mut rng = Rng(513);
    let docs: Vec<_> = (1..=512)
        .map(|id| json!({"id": id * 3, "title": if (100..200).contains(&id) { "cup" } else { "mug" }, "price": rng.below(19)}))
        .collect();
    let engine = brands(&dir.at("index"), BRANDS, &docs, docs.len());
    engine.delete_batch_live(&[297, 600]).unwrap();
    for (sort, after, expected) in [
        ("id", 293, [294, 603, 606]),
        ("-id", 603, [294, 291, 288]),
        ("id", 601, [603, 606, 609]),
        ("-id", 300, [294, 291, 288]),
    ] {
        let asked = json!({"query": "mug", "sort": [sort], "after": [after], "limit": 3});
        let page = engine.search(&request_of(&engine, asked.clone())).unwrap();
        let ids: Vec<_> = page.hits.iter().map(|hit| hit.id).collect();
        assert_eq!(ids, expected, "seed 513, {asked}");
    }
}

/// Two indexes can have the same ID, and with the same values only the index tells the hits apart.
#[test]
fn a_page_after_a_hit_of_several_indexes_has_the_other_one_with_the_same_id() {
    let dir = TempDir::new("same_ids");
    let doc = |id: u64| json!({ "id": id, "title": "mug", "price": 10, "brand": "x" });
    let docs: Vec<Value> = (1..=6).map(doc).collect();
    let engines = ["a", "b", "c"].map(|name| brands(&dir.at(name), BRANDS, &docs, 3));
    let several = SeveralIndexes::new(["a", "b", "c"].into_iter().zip(&engines).collect()).unwrap();
    for sort in [
        json!(["price", "id"]),
        json!(["-price", "-id"]),
        json!(["id"]),
        json!(["-id"]),
        json!(["brand", "id"]),
    ] {
        for query in ["*", "mug"] {
            let search = |more: Value| {
                let mut asked = json!({ "query": query, "sort": sort });
                asked.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
                several.search(&request_of(&engines[0], asked)).unwrap()
            };
            let names = |hits: &[SearchHit]| -> Vec<_> {
                hits.iter().map(|hit| (hit.id, hit.index.clone().unwrap())).collect()
            };
            let right = names(&search(json!({ "limit": 100 })).hits);
            assert_eq!(right.len(), 18);
            let (mut all, mut after) = (Vec::new(), Value::Null);
            loop {
                let found = search(json!({ "limit": 1, "after": after }));
                all.extend(names(&found.hits));
                let Some(next) = found.next else { break };
                after = json!(next);
            }
            assert_eq!(all, right, "{sort} {query}");
        }
    }
    let ask = |after: Value| {
        request_of(&engines[0], json!({ "query": "*", "sort": ["price", "id"], "after": after }))
    };
    let why = several.search(&ask(json!([10, 1]))).unwrap_err().to_string();
    assert!(why.contains("`after` has no number of an index at its end"), "{why}");
    let of_several = ask(json!([10, 1, 0]));
    for why in [
        engines[0].search(&of_several).unwrap_err(),
        engines[0].first_hits(of_several.clone(), None).unwrap_err(),
    ] {
        assert!(why.to_string().contains("`after` ends with the number of an index"), "{why}");
    }
    let refused = |after: Value| {
        let asked = json!({ "query": "*", "sort": ["price", "id"], "after": after });
        asked_of(engines[0].mapper(), asked).unwrap_err()
    };
    for wrong in [json!([10, 1, 64]), json!([10, 1, "a"]), json!([10, 1, 0, 0])] {
        assert!(refused(wrong).contains("takes the 2 values"));
    }
}

/// Their order has no scores, so the explained ones are worked out as in a search by relevance.
#[test]
fn explained_hits_in_an_order_have_the_scores_of_a_search_by_relevance() {
    let dir = TempDir::new("explained");
    let doc = |id: usize| json!({ "id": id, "title": format!("mug {}", "word ".repeat(id)), "price": id / 4 });
    let docs: Vec<Value> = (0..20).map(doc).collect();
    let engine = brands(&dir.at("index"), BRANDS, &docs, 12);
    let several = SeveralIndexes::new(vec![("a", &engine)]).unwrap();
    let search = |more: Value| {
        let mut asked = json!({ "query": "mug", "explain": true, "enable_proximity_boost": false });
        asked.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let asked = request_of(&engine, asked);
        let hits = engine.search(&asked).unwrap().hits;
        let of_several = several.search(&asked).unwrap().hits;
        assert_eq!(
            hits.iter().map(|hit| (hit.id, hit.score)).collect::<Vec<_>>(),
            of_several.iter().map(|hit| (hit.id, hit.score)).collect::<Vec<_>>()
        );
        hits
    };
    let explained = |hit: &SearchHit| (hit.score, json!(hit.explanation));
    let right: BTreeMap<u64, _> =
        search(json!({ "limit": 20 })).iter().map(|hit| (hit.id, explained(hit))).collect();
    for sort in [json!(["price"]), json!(["price", "id"]), json!(["brand"])] {
        for limit in [1, 2, 4, 6, 20] {
            for hit in search(json!({ "sort": sort, "limit": limit })) {
                assert_eq!(explained(&hit), right[&hit.id], "{sort} {limit}: {}", hit.id);
            }
        }
    }
}

/// A page reads the texts of its own documents, and puts the texts in memory in order as often as any other.
#[test]
fn a_long_page_reads_no_texts_but_its_own() {
    let dir = TempDir::new("texts_read");
    let doc = |id: u64| json!({ "id": id, "title": "mug", "brand": (id % 2 == 0).then(|| format!("brand {id}")) });
    let docs: Vec<Value> = (0..3_000).map(doc).collect();
    let engine =
        TalonEngine::create_empty(&dir.at("index"), serde_json::from_str(BRANDS).unwrap()).unwrap();
    for docs in docs.chunks(500) {
        if engine.sizes().documents > 0 {
            engine.flush_l0(1).unwrap();
        }
        engine.upsert(engine.mapper().docs_from_value(docs.into()).unwrap()).unwrap();
    }
    let reads = |offset: usize, limit: usize, sort: Value| {
        let asked = json!({ "query": "mug", "sort": sort, "offset": offset, "limit": limit });
        let asked = request_of(&engine, asked);
        READS.set((0, 0));
        assert_eq!(engine.search(&asked).unwrap().hits.len(), limit);
        READS.get()
    };
    // Every second document has no brand, so the pages end among equal ones.
    let (tables, _) = reads(1_500, 1, json!(["brand"]));
    assert_eq!(reads(1_500, 1_000, json!(["brand"])).0, tables);
    // One for each segment is read ahead.
    let (_, documents) = reads(1_000, 1, json!(["brand", "id"]));
    assert!(documents <= 1_002 + 6, "read the texts of {documents} documents");
}

/// A hit has the number of a text ID, and `next` still says what the ID is.
#[test]
fn the_next_page_begins_after_a_text_id() {
    let dir = TempDir::new("text_ids");
    let schema = r#"{"fields": {"id": "text_id", "title": "title", "price": "number"}}"#;
    let doc = |id: u64| json!({ "id": format!("doc-{id}"), "title": "mug", "price": id / 5 });
    let docs: Vec<Value> = (0..900).map(doc).collect();
    let engine = brands(&dir.at("index"), schema, &docs, 500);
    let asked = |more: Value| {
        let mut asked = json!({ "query": "*", "sort": ["price", "id"], "limit": 1000 });
        asked.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        request_of(&engine, asked)
    };
    let right: Vec<u64> =
        engine.search(&asked(json!({}))).unwrap().hits.iter().map(|hit| hit.id).collect();
    for limit in [3, 256, 700] {
        let next = engine.search(&asked(json!({ "limit": limit }))).unwrap().next;
        let after = engine.search(&asked(json!({ "after": next }))).unwrap().hits;
        assert_eq!(after.iter().map(|hit| hit.id).collect::<Vec<_>>(), right[limit..]);
    }
}

/// `next` is there after a full page, when `after` can take it. No other answer knows of it.
#[test]
fn only_a_page_that_another_can_follow_says_how_it_begins() {
    let dir = TempDir::new("next");
    let doc = |id: u64| json!({ "id": id, "title": "mug", "price": id });
    let docs: Vec<Value> = (1..=6).map(doc).collect();
    let engine = brands(&dir.at("index"), BRANDS, &docs, 3);
    let several = SeveralIndexes::new(vec![("a", &engine)]).unwrap();
    for (more, next, of_several) in [
        (json!({ "sort": ["price", "id"], "limit": 2 }), json!([2, 2]), json!([2, 2, 0])),
        (json!({ "sort": "-id", "limit": 2, "offset": 1 }), json!([4]), json!([4, 0])),
        // Whether more follow is not known.
        (json!({ "sort": ["price", "id"], "limit": 6 }), json!([6, 6]), json!([6, 6, 0])),
        (json!({ "sort": ["price", "id"], "limit": 1, "after": [6, 6] }), json!(null), json!(null)),
        (json!({ "sort": ["price", "id"], "limit": 7 }), json!(null), json!(null)),
        (json!({ "sort": ["price"], "limit": 2 }), json!(null), json!(null)),
        (json!({ "sort": ["price", "relevance"], "limit": 2 }), json!(null), json!(null)),
        (json!({ "limit": 2 }), json!(null), json!(null)),
    ] {
        for query in ["mug", "*"] {
            let mut asked = json!({ "query": query });
            asked.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            let found = engine.search(&request_of(&engine, asked.clone())).unwrap();
            assert_eq!(json!(found.next), next, "{asked}");
            assert_eq!(serde_json::to_string(&found).unwrap().contains("next"), !next.is_null());
            if asked.get("after").is_none() {
                let found = several.search(&request_of(&engine, asked.clone())).unwrap();
                assert_eq!(json!(found.next), of_several, "{asked}");
            }
        }
    }
}

/// JavaScript would round a number beyond 2^53, so a page after one is asked for with its text.
#[test]
fn javascript_can_send_back_the_values_of_every_page() {
    let dir = TempDir::new("javascript");
    let numbers = ["9007199254740992", "-9223372036854775808", "18446744073709549568", "0.5"];
    let doc = |(at, price): (usize, &&str)| json!({ "id": (1u64 << 60) + at as u64, "title": "mug", "price": price });
    let docs: Vec<Value> = numbers.iter().enumerate().map(doc).collect();
    let engine = brands(&dir.at("index"), BRANDS, &docs, 2);
    let mapper = engine.mapper().for_javascript();
    let (mut found, mut after) = (Vec::new(), Value::Null);
    loop {
        let asked = json!({ "query": "*", "sort": ["price", "id"], "limit": 1, "after": after });
        let page = engine.search(&asked_of(mapper, asked).unwrap()).unwrap();
        found.extend(page.hits.iter().map(|hit| hit.id - (1 << 60)));
        let Some(next) = page.next else { break };
        after = json!(next);
    }
    assert_eq!(found, [1, 3, 0, 2]);
}

/// Any order over one or several indexes, with either kind of ID, for JavaScript and for others: the pages
/// after the last hit of the one before are together the whole list, whatever their size.
#[test]
fn the_pages_of_every_order_are_together_the_whole_list() {
    let dir = TempDir::new("walks");
    let mut rng = Rng(77);
    let (mut same_ids, mut large) = (0, 0);
    for round in 0..60 {
        let has_text_ids = rng.one_in(2);
        let ids = if has_text_ids { "text_id" } else { "id" };
        let schema = format!(
            r#"{{"fields": {{"id": "{ids}", "title": "title", "brand": "filter", "price": "number", "at": "date", "new": "filter"}}}}"#
        );
        // Few different values, so that many hits are equal.
        let doc = |rng: &mut Rng| {
            let id = rng.below(25) as u64;
            // Some are beyond what JavaScript keeps.
            let id = if id % 3 == 0 { id } else { (1 << 60) + id };
            let brand = [
                json!("Ärzte"),
                json!("arzte"),
                json!(["b", "A"]),
                json!(null),
                json!("\"a\"\n, b "),
            ];
            let price = ["1", "2.5", "9007199254740992", "-1e18", "", "9223372036854775808"];
            json!({
                "id": if has_text_ids { json!(format!("Id {id}")) } else { json!(id) },
                "title": format!("mug {}", "word ".repeat(rng.below(4))),
                "brand": brand[rng.below(5)], "price": price[rng.below(6)],
                "at": (["2026-01-01", "2026-01-01T00:00:00.001Z", ""][rng.below(3)]),
                "new": rng.one_in(2),
            })
        };
        let count = 1 + rng.below(3);
        let engines: Vec<TalonEngine> = (0..count)
            .map(|at| {
                let docs: Vec<Value> = (0..40).map(|_| doc(&mut rng)).collect();
                let on_disk = [0, 20, 40][rng.below(3)];
                let engine =
                    brands(&dir.at(&format!("{round}-{at}")), &schema, &docs[..on_disk], on_disk);
                // A second segment, and some of the same documents again in memory.
                engine
                    .upsert(engine.mapper().docs_from_value(docs[on_disk..].into()).unwrap())
                    .unwrap();
                if rng.one_in(2) {
                    engine.flush_l0(1).unwrap();
                }
                engine
                    .upsert(engine.mapper().docs_from_value(vec![doc(&mut rng)].into()).unwrap())
                    .unwrap();
                engine
            })
            .collect();
        let names = ["a", "b", "c"];
        let several = SeveralIndexes::new(names.into_iter().zip(&engines).collect()).unwrap();
        for _ in 0..6 {
            let mut fields = vec!["brand", "price", "at", "new"];
            let mut sort: Vec<String> = Vec::new();
            for _ in 0..rng.below(4) {
                let field = fields.swap_remove(rng.below(fields.len()));
                sort.push(format!("{}{field}", if rng.one_in(2) { "-" } else { "" }));
            }
            sort.push(if rng.one_in(2) { "id" } else { "-id" }.to_owned());
            let filter = [json!({}), json!({ "new": true })][rng.below(2)].clone();
            let asked = json!({ "query": (["*", "mug", "word"][rng.below(3)]), "sort": sort, "filter": filter });
            let is_one = count == 1 && rng.one_in(2);
            for mapper in [engines[0].mapper(), engines[0].mapper().for_javascript()] {
                let read = |limit: usize, after: &Value| {
                    let mut asked = asked.clone();
                    (asked["limit"], asked["after"]) = (limit.into(), after.clone());
                    asked_of(mapper, asked).unwrap()
                };
                let search = |limit: usize, after: &Value| {
                    let request = read(limit, after);
                    let found =
                        if is_one { engines[0].search(&request) } else { several.search(&request) };
                    found.unwrap()
                };
                let is = |hits: &[SearchHit]| -> Vec<(Option<String>, u64)> {
                    hits.iter().map(|hit| (hit.index.clone(), hit.id)).collect()
                };
                let whole = is(&search(1000, &Value::Null).hits);
                same_ids += whole.windows(2).filter(|two| two[0].1 == two[1].1).count();
                for size in [1, 2, 3, 1 + rng.below(whole.len() + 1), whole.len().max(1)] {
                    let (mut all, mut after) = (Vec::new(), Value::Null);
                    loop {
                        let found = search(size, &after);
                        all.extend(is(&found.hits));
                        let Some(next) = found.next else { break };
                        after = json!(next);
                        large += usize::from(after.to_string().contains("9007199254740992"));
                    }
                    assert_eq!(all, whole, "{asked}, {count} indexes, {size} each");
                }
                // The pages of one moment give the same values.
                if is_one {
                    let (mut hits, mut more) =
                        engines[0].first_hits(read(1 + rng.below(9), &Value::Null), None).unwrap();
                    while let Some(pages) = more {
                        let next = engines[0].next_hits(pages).unwrap();
                        hits.extend(next.0);
                        more = next.1;
                    }
                    assert_eq!(is(&hits), whole, "{asked} page by page");
                }
            }
        }
    }
    assert!(same_ids > 100 && large > 100, "{same_ids} {large}");
}

/// Texts without regard to capitals and accents, of which the documents here have only one.
fn compare(a: &Plain, b: &Plain) -> Ordering {
    let letters = |text: &str| text.to_lowercase().replace('ä', "a");
    match (a, b) {
        (Plain::Text(a), Plain::Text(b)) => letters(a).cmp(&letters(b)),
        _ => a.partial_cmp(b).unwrap(),
    }
}

/// The settings for documents with a title, a customer and `fields`, as in `{"price": "number"}`.
fn settings(fields: &str) -> IndexSchema {
    let more = &fields[1..];
    let json = format!(r#"{{"fields": {{"title": "title", "customer": "customer", {more}}}"#);
    serde_json::from_str(&json).unwrap()
}

fn schema(fields: &[Field]) -> IndexSchema {
    let fields: Vec<String> =
        fields.iter().map(|f| format!("{}: \"{}\"", json!(f.name), f.kind)).collect();
    settings(&format!("{{{}}}", fields.join(", ")))
}

fn random_doc(rng: &mut Rng, id: u64, fields: &[Field]) -> Map<String, Value> {
    let mut doc = json!({
        "id": id,
        "title": if rng.one_in(20) { "rare common" } else if rng.one_in(3) { "other" } else { "common" },
        "customer": rng.below(4),
    });
    for field in fields {
        if !rng.one_in(9) {
            doc[&field.name] = field.values(rng);
        }
    }
    doc.as_object().unwrap().clone()
}

#[test]
fn filters_find_what_a_look_at_every_document_finds() {
    let dir = TempDir::new("random");
    let threads: Vec<_> = (0..14u64)
        .map(|part| {
            let root = dir.at(&part.to_string());
            std::thread::spawn(move || {
                for round in 0..3 {
                    round_of_changes(&root.join(round.to_string()), part * 100 + round);
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
}

/// Random settings, documents and changes, and random filters after every step.
fn round_of_changes(root: &Path, seed: u64) {
    let mut rng = Rng(seed);
    let count = [1, 2, 3, 8][rng.below(4)];
    let fields: Vec<Field> = (0..count).map(|at| Field::random(&mut rng, at)).collect();
    std::fs::create_dir_all(root).unwrap();
    let mut docs = Docs::new();
    let schema = schema(&fields);
    let mapper = DocMapper::new(&schema);
    let new = |rng: &mut Rng, docs: &mut Docs, count: usize| -> Vec<u8> {
        let ids = 6_000;
        let mut new = Vec::new();
        for _ in 0..count {
            let id = rng.below(ids) as u64;
            new.push(random_doc(rng, id, &fields));
        }
        for doc in &new {
            docs.insert(doc["id"].as_u64().unwrap(), (doc.clone(), mapper.read_doc(doc).unwrap()));
        }
        serde_json::to_vec(&new).unwrap()
    };
    let lines = |json: Vec<u8>| {
        let docs: Vec<Value> = serde_json::from_slice(&json).unwrap();
        docs.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")
    };
    let first = [0, 700, 3_000][rng.below(3)];
    let file = root.join("docs.jsonl");
    std::fs::write(&file, lines(new(&mut rng, &mut docs, first))).unwrap();
    let path = root.join("index");
    let built = TalonEngine::build_and_open_with_schema(&file, &path, schema, 3);
    let mut engine = built.unwrap().0;
    for step in 0..11 {
        match step {
            0 => {}
            // In memory.
            1 | 6 => {
                let count = 1 + rng.below(900);
                let docs = new(&mut rng, &mut docs, count);
                engine.upsert(engine.mapper().parse_docs(&docs).unwrap()).unwrap();
            }
            // A flush that is under way: older documents in one table, new ones in another.
            2 | 7 => {
                engine.split_l0();
                let count = 1 + rng.below(300);
                let docs = new(&mut rng, &mut docs, count);
                engine.upsert(engine.mapper().parse_docs(&docs).unwrap()).unwrap();
            }
            3 | 8 => {
                engine.flush_l0(3).unwrap();
            }
            4 => {
                let gone: Vec<u64> = (0..rng.below(800)).map(|_| rng.below(6_000) as u64).collect();
                engine.delete_batch_live(&gone).unwrap();
                docs.retain(|id, _| !gone.contains(id));
            }
            5 => {
                let mut changes = Vec::new();
                for _ in 0..rng.below(300) {
                    let id = rng.below(6_000) as u64;
                    let field = &fields[rng.below(fields.len())];
                    let Some((doc, read)) = docs.get_mut(&id) else { continue };
                    let value = field.values(&mut rng);
                    doc.insert(field.name.clone(), value.clone());
                    *read = mapper.read_doc(doc).unwrap();
                    changes.push(json!({ "id": id, &field.name: value }));
                }
                if !changes.is_empty() {
                    let changes = serde_json::to_vec(&changes).unwrap();
                    engine.update(&engine.mapper().parse_patches(&changes).unwrap()).unwrap();
                }
            }
            9 => {
                engine.compact(3).unwrap();
            }
            _ => {
                let docs = new(&mut rng, &mut docs, 100);
                engine.upsert(engine.mapper().parse_docs(&docs).unwrap()).unwrap();
                drop(engine);
                engine = TalonEngine::open(&path).unwrap();
            }
        }
        for _ in 0..12 {
            let filter = random_filter(&mut rng, &fields);
            assert_finds(&mut rng, &engine, &docs, &fields, &filter);
            assert_counts(&mut rng, &engine, &docs, &fields, &filter);
        }
        for _ in 0..6 {
            let filter = random_filter(&mut rng, &fields);
            assert_sorted(&mut rng, &engine, &docs, &fields, &filter);
        }
        let mut scope = random_filter(&mut rng, &fields);
        for field in fields.iter().filter(|field| field.kind == "number") {
            let range = field.range(&mut rng);
            let filter = Map::from_iter([(field.name.clone(), range)]);
            assert_finds(&mut rng, &engine, &docs, &fields, &filter);
            assert_counts(&mut rng, &engine, &docs, &fields, &filter);
            assert_sorted(&mut rng, &engine, &docs, &fields, &filter);
            if rng.one_in(2) {
                scope = filter;
            }
        }
        assert_sync(&engine, &mut rng, &mut docs, &fields, scope);
    }
    for (id, (doc, _)) in docs.iter().take(50) {
        let hit = engine
            .search(&request(&engine, "*", &json!({ "customer": doc["customer"] }), "id"))
            .unwrap();
        assert!(hit.total_hits > 0);
        let stored = crate::Mapped {
            mapper: engine.mapper().clone(),
            inner: engine.get_doc(*id).unwrap().unwrap(),
        };
        let stored = serde_json::to_value(&stored).unwrap();
        for field in &fields {
            assert_eq!(stored.get(&field.name), doc.get(&field.name), "comes back as it was sent");
        }
    }
    // A reader beside the writer, and a copy.
    let reader = TalonEngine::open_read_only_live(&path).unwrap();
    let frozen = freeze::freeze(&path, &root.join("copy")).unwrap();
    assert_eq!(frozen.documents, docs.len());
    let copy = TalonEngine::open(&root.join("copy")).unwrap();
    let filter = random_filter(&mut rng, &fields);
    assert_finds(&mut rng, &reader, &docs, &fields, &filter);
    assert_finds(&mut rng, &copy, &docs, &fields, &filter);
    assert_counts(&mut rng, &reader, &docs, &fields, &filter);
    assert_sorted(&mut rng, &reader, &docs, &fields, &filter);
}

const PRODUCTS: &str = r#"{"brand": "filter", "tags": "filter", "price": "number", "created_at": "date", "in_stock": "filter"}"#;

fn products(dir: &Path, count: u64) -> TalonEngine {
    let engine = TalonEngine::create_empty(dir, settings(PRODUCTS)).unwrap();
    write(&engine, 0..count);
    engine
}

fn product(id: u64) -> Value {
    json!({
        "id": id, "title": format!("thing {id}"), "customer": id % 3, "brand": format!("brand {}", id % 7),
        "tags": ([json!(["new"]), json!(["new", "sale"]), json!([])][id as usize % 3]), "price": id as f64 / 4.0,
        "created_at": 1_700_000_000 + id * 1000, "in_stock": id % 2 == 0,
    })
}

fn write(engine: &TalonEngine, ids: std::ops::Range<u64>) {
    let docs = serde_json::to_vec(&ids.map(product).collect::<Vec<_>>()).unwrap();
    engine.upsert(engine.mapper().parse_docs(&docs).unwrap()).unwrap();
}

fn count(engine: &TalonEngine, filter: Value) -> u64 {
    engine.search(&request(engine, "*", &filter, "relevance")).unwrap().total_hits
}

#[test]
fn documents_and_filters_that_do_not_fit_are_refused_by_name() {
    let dir = TempDir::new("refused");
    let engine = products(&dir.at("index"), 10);
    for (doc, wanted) in [
        (json!({"id": 1, "price": "cheap"}), "(id 1): `price` must be a number, got \"cheap\""),
        (json!({"id": 1, "created_at": 2024}), "`created_at` must be a date, got 2024"),
        (json!({"id": 1, "brand": {"name": "x"}}), "`brand` must be text, not an object"),
        (
            json!({"id": 1, "brand": "x".repeat(4097)}),
            "`brand` has a value of 4097 bytes; the most is 4096",
        ),
        (
            json!({"id": 1, "price": 9_007_199_254_740_993_u64}),
            "`price` is 9007199254740993, which has more digits",
        ),
        (json!({"id": 1, "brnad": "x"}), "unknown field `brnad`; did you mean `brand`?"),
    ] {
        let error = engine.mapper().parse_docs(&serde_json::to_vec(&[&doc]).unwrap()).unwrap_err();
        assert!(error.contains(wanted), "{error}");
        let change = engine.mapper().parse_patches(&serde_json::to_vec(&[&doc]).unwrap());
        let error = change
            .and_then(|change| engine.update(&change).map(drop).map_err(|e| e.to_string()))
            .unwrap_err();
        assert!(error.contains(&wanted.replace("(id 1): ", "")), "{error}");
    }
    let js = engine.mapper().for_javascript();
    let rounded = js.parse_docs(br#"[{"id": 1, "brand": 9007199254740992}]"#).unwrap_err();
    assert!(rounded.contains("`brand`") && rounded.contains("rounded"), "{rounded}");
    assert!(js.read_filter(json!({"price": 1e17})).unwrap_err().contains("rounded"));
    let refused = |filter: Value| engine.mapper().read_filter(filter).unwrap_err();
    let all = |count: u32| json!({ "price": { "all": (0..count).collect::<Vec<_>>() } });
    assert!(engine.mapper().read_filter(all(4096)).is_ok());
    assert!(refused(all(4097))
        .contains("filter `price` has 4097 different values in `all`; the most is 4096"));
    assert!(refused(json!({"pirce": 1}))
        .contains("unknown filter field `pirce`; did you mean `price`?"));
    assert!(refused(json!({"title": 1}))
        .contains("cannot filter by `title`; add `filter`, `number` or `date` to it"));
    assert!(refused(json!({"own": []})).contains("unknown filter field `own`"));

    // A program that writes documents without the mapper gets the same answer, and nothing is written.
    let mut doc = engine.get_doc(3).unwrap().unwrap();
    doc.extra = r#"{"price": "cheap"}"#.into();
    let before = engine.sizes().documents;
    for error in [
        engine.upsert(vec![doc.clone()]).unwrap_err(),
        engine.ingest_segment_from_docs(&[doc], 1).unwrap_err(),
    ] {
        assert!(error.to_string().contains("`price` must be a number"), "{error}");
    }
    assert_eq!((engine.sizes().documents, count(&engine, json!({"price": 0.75}))), (before, 1));
}

#[test]
fn a_year_in_several_runs_counts_only_live_matches() {
    let dir = TempDir::new("year_runs");
    let schema = serde_json::from_value(
        json!({"fields": {"title":"title","status":"filter","year":"number"}}),
    )
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let mut rng = Rng(2903);
    let docs: Vec<_> = (1..=6000)
        .map(|id| {
            let title = if rng.one_in(4) { "blue" } else { "red" };
            let status = if id % 2 == 0 { "new" } else { "old" };
            json!({"id": id, "title": title, "status": status, "year": 2000 + id % 5})
        })
        .collect();
    engine.upsert(engine.mapper().docs_from_value(docs.as_slice().into()).unwrap()).unwrap();
    engine.flush_l0(1).unwrap();
    let gone: Vec<_> = (5..=6000u64).step_by(93).collect();
    engine.delete_batch_live(&gone).unwrap();
    let expected = docs
        .iter()
        .filter(|d| {
            d["title"] == "red" && d["year"] == 2000 && !gone.contains(&d["id"].as_u64().unwrap())
        })
        .count();
    for exact in [false, true] {
        let req = request_of(
            &engine,
            json!({"query":"red","filter":{"year":2000},"limit":3,"need_exact_total":exact}),
        );
        let result = engine.search(&req).unwrap();
        assert_eq!(result.total_hits, expected as u64);
        assert_eq!(result.hits.len(), 3);
    }
}

/// Many different texts, of which one is so common that its documents fill whole blocks on disk.
#[test]
fn counts_of_texts_that_are_stored_together() {
    let dir = TempDir::new("together");
    let field =
        Field { name: "brand".into(), kind: "filter", none_in: 9, ..Field::random(&mut Rng(1), 0) };
    let fields = [field];
    let engine = TalonEngine::create_empty(&dir.at("index"), schema(&fields)).unwrap();
    let mut rng = Rng(3);
    let mut docs = Docs::new();
    for id in 0..5_000 {
        let brand =
            if rng.one_in(2) { "the common one".into() } else { rng.below(200).to_string() };
        let title = if rng.one_in(3) { "common" } else { "other" };
        let doc = json!({ "id": id, "title": title, "brand": brand, "customer": 1 });
        let doc = doc.as_object().unwrap().clone();
        let read = engine.mapper().read_doc(&doc).unwrap();
        docs.insert(id, (doc, read));
    }
    let read = docs.values().map(|(_, read)| read.clone()).collect();
    engine.upsert(read).unwrap();
    engine.compact(1).unwrap();
    for _ in 0..40 {
        assert_counts(&mut rng, &engine, &docs, &fields, &Map::new());
    }
}

#[test]
fn the_first_year_keeps_all_ties_and_the_total_of_the_word() {
    let dir = TempDir::new("first_year");
    let schema =
        serde_json::from_value(json!({"fields": {"title":"title", "year":"number"}})).unwrap();
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let mut rng = Rng(57172);
    let docs: Vec<_> = (1..=4096)
        .map(|id| json!({"id":id,"title":if rng.one_in(3) {"blue"} else {"red"},"year":id % 16}))
        .collect();
    engine.upsert(engine.mapper().docs_from_value(docs.as_slice().into()).unwrap()).unwrap();
    engine.flush_l0(1).unwrap();
    for sort in [["-year", "id"], ["year", "-id"]] {
        let mut req = request_of(&engine, json!({"query":"red","sort":sort,"limit":1000}));
        let all = engine.search(&req).unwrap();
        assert!(all.total_hits > 1024);
        for offset in [0, 7, 19] {
            req.offset = offset;
            req.limit = 10;
            let page = engine.search(&req).unwrap();
            assert_eq!(page.total_hits, all.total_hits);
            let ids = |hits: &[SearchHit]| hits.iter().map(|h| h.id).collect::<Vec<_>>();
            assert_eq!(ids(&page.hits), ids(&all.hits[offset..offset + 10]));
        }
        // A keyed reader may need far more hits than the original limit.
        req.offset = 0;
        let (mut hits, mut rest) = engine
            .first_hits_by(engine.state().unwrap(), req.clone(), &|_| String::new(), false)
            .unwrap();
        while let Some(next) = rest {
            let (more, after) = engine.next_hits(next).unwrap();
            hits.extend(more);
            rest = after;
        }
        assert_eq!(hits.len() as u64, all.total_hits);
        assert!(hits.iter().take(all.hits.len()).map(|h| h.id).eq(all.hits.iter().map(|h| h.id)));

        // Only the title has the word. Turning it off must exclude every hit.
        req.field_weights =
            Some(crate::FieldWeights { title: 0.0, body: 1.0, code: 0.0, heading: 0.0 });
        assert_eq!(engine.search(&req).unwrap().total_hits, 0);
    }
}

/// Many equal lowest and highest values among many different ones, and texts that differ only in capitals
/// while all others are in the order of their bytes.
#[test]
fn many_equal_values_are_in_the_order_of_the_ids() {
    let dir = TempDir::new("equal");
    let field =
        |name: &str, kind| Field { name: name.into(), kind, ..Field::random(&mut Rng(1), 0) };
    // No document has the first two, which decide the order on disk.
    let fields = ["x", "price", "y", "brand"]
        .map(|name| field(name, if ["x", "brand"].contains(&name) { "filter" } else { "number" }));
    let fields = [&fields[0], &fields[2], &fields[1], &fields[3]].map(Clone::clone);
    let engine = TalonEngine::create_empty(&dir.at("index"), schema(&fields)).unwrap();
    let mut rng = Rng(4);
    let mut docs = Docs::new();
    for id in 0..6_000u64 {
        let price = [0.0, 9e6, rng.below(500_000) as f64][rng.below(3)];
        let doc = json!({
            "id": id * 7 % 6_000, "title": "common", "customer": rng.below(9),
            "price": price, "brand": (["ACME", "Acme", "Bolt", "Core"][rng.below(4)]),
        });
        let doc = doc.as_object().unwrap().clone();
        let read = engine.mapper().read_doc(&doc).unwrap();
        docs.insert(read.id, (doc, read));
    }
    engine.upsert(docs.values().map(|(_, read)| read.clone()).collect()).unwrap();
    let ids = |sort: &[&str], limit: usize| -> Vec<u64> {
        let asked = json!({ "query": "*", "sort": sort, "limit": limit });
        engine.search(&request_of(&engine, asked)).unwrap().hits.iter().map(|hit| hit.id).collect()
    };
    let right = |by: &dyn Fn(u64) -> (f64, String), down: bool, limit: usize| -> Vec<u64> {
        let mut all: Vec<u64> = docs.keys().copied().collect();
        all.sort_by(|&a, &b| {
            let order = by(a).partial_cmp(&by(b)).unwrap();
            if down {
                order.reverse().then(b.cmp(&a))
            } else {
                order.then(a.cmp(&b))
            }
        });
        all.truncate(limit);
        all
    };
    let price = |id: u64| (docs[&id].0["price"].as_f64().unwrap(), String::new());
    let brand = |id: u64| (0.0, docs[&id].0["brand"].as_str().unwrap().to_lowercase());
    for limit in [1, 20, 900] {
        assert_eq!(ids(&["price", "id"], limit), right(&price, false, limit));
        assert_eq!(ids(&["-price", "-id"], limit), right(&price, true, limit));
        assert_eq!(ids(&["brand", "id"], limit), right(&brand, false, limit));
        assert_eq!(ids(&["-brand", "-id"], limit), right(&brand, true, limit));
    }
}

/// Each brand has a price of its own, so none of the documents found have one of the other prices. Looking for
/// them among all documents, for each price, would take a hundred times as long.
#[test]
fn a_value_that_no_hit_has_costs_no_look_at_every_document() {
    let dir = TempDir::new("no_hit");
    let fields = json!({ "fields": { "id": "id", "brand": "filter", "price": "number" } });
    let engine =
        TalonEngine::create_empty(&dir.at("index"), serde_json::from_value(fields).unwrap());
    let engine = engine.unwrap();
    let doc = |id: u64| json!({ "id": id, "brand": format!("b{}", id % 8), "price": id % 8 });
    let docs: Vec<_> = (0..8_000).map(doc).collect();
    engine.upsert(engine.mapper().docs_from_value(docs.into()).unwrap()).unwrap();
    engine.flush_l0(1).unwrap();
    let passed = |filter: Value| {
        let asked = json!({ "query": "*", "filter": filter, "sort": ["price", "id"], "limit": 10 });
        PASSED.set(0);
        let hits = engine.search(&request_of(&engine, asked)).unwrap().hits;
        assert!((1..200).contains(&PASSED.get()), "{} documents", PASSED.get());
        hits.iter().map(|hit| hit.id).collect::<Vec<_>>()
    };
    let right = |first: u64| (0..10).map(|n| first + n * 8).collect::<Vec<_>>();
    assert_eq!(passed(json!({ "brand": "b7" })), right(7));
    assert_eq!(passed(json!({})), right(0));
}

/// First pages, and those after any ID, there or not, are what a look at every document gives: with filters whose documents lie
/// together among the IDs, spread out or few, in segments and in memory, where many are replaced or deleted.
#[test]
fn a_page_after_any_id_is_that_of_a_look_at_every_document() {
    const DOCS: usize = 3_000;
    let dir = TempDir::new("after_any");
    let mut rng = Rng(5);
    for round in 0..6 {
        let schema = r#"{"fields": {"id": "id", "title": "title", "part": "filter", "price": "number", "rare": "number"}}"#;
        let engine = TalonEngine::create_empty(
            &dir.at(&round.to_string()),
            serde_json::from_str(schema).unwrap(),
        )
        .unwrap();
        let mut docs: BTreeMap<u64, (usize, usize, usize)> = BTreeMap::new();
        let mut write = |rng: &mut Rng, ids: Vec<u64>| {
            let rows = ids.into_iter().map(|id| {
                let doc = (id as usize / 3 * 4 / DOCS, rng.below(3), rng.below(200));
                docs.insert(id, doc);
                // Titles in no order, or the segment would have the documents in the order of their IDs.
                json!({ "id": id, "title": format!("mug {}", rng.below(900)), "part": format!("p{}", doc.0), "price": doc.1, "rare": doc.2 })
            });
            let rows: Vec<Value> = rows.collect();
            engine.upsert(engine.mapper().docs_from_value(rows.into()).unwrap()).unwrap();
        };
        write(&mut rng, (0..DOCS as u64).map(|n| n * 3).collect());
        engine.flush_l0(1).unwrap();
        for _ in 0..round % 3 {
            let ids = (0..150).map(|_| rng.below(DOCS * 3) as u64).collect::<BTreeSet<_>>();
            write(&mut rng, ids.into_iter().collect());
            if round % 2 == 0 {
                engine.flush_l0(1).unwrap();
            }
        }
        if round > 2 {
            // In one stretch, which is most of the segment in the last round.
            let gone = if round == 5 { 1_000..7_500 } else { 2_000..3_500 };
            let gone: Vec<u64> = docs.range(gone).map(|(id, _)| *id).collect();
            engine.delete_batch_live(&gone).unwrap();
            docs.retain(|id, _| gone.binary_search(id).is_err());
        }
        for _ in 0..400 {
            let (part, price, rare) = (rng.below(4), rng.below(3), rng.below(200));
            let filter = [
                json!({}),
                json!({ "part": format!("p{part}") }),
                json!({ "price": price }),
                json!({ "rare": rare }),
                json!({ "part": format!("p{part}"), "price": price }),
            ];
            let which = rng.below(5);
            let passes = |doc: &(usize, usize, usize)| {
                (!matches!(which, 1 | 4) || doc.0 == part)
                    && (!matches!(which, 2 | 4) || doc.1 == price)
                    && (which != 3 || doc.2 == rare)
            };
            let (by, descending) = (rng.below(3), rng.one_in(2));
            let key = |id: u64, doc: &(usize, usize, usize)| {
                ([0, doc.1, doc.0][by], if descending { !id } else { id })
            };
            let any = rng.below(DOCS * 3) as u64;
            let after_id = [0, 1 << 60, any, any, any, any][rng.below(6)];
            let is_first = rng.one_in(6);
            let of_after = (part, price, rare);
            let id = if descending { "-id" } else { "id" };
            let (sort, after) = match by {
                0 => (json!([id]), json!([after_id])),
                1 => (json!(["price", id]), json!([price, after_id])),
                _ => (json!(["part", id]), json!([format!("p{part}"), after_id])),
            };
            let limit = [1, 10, 100, 1_000][rng.below(4)];
            let mut right: Vec<_> = docs
                .iter()
                .filter(|(_, doc)| passes(doc))
                .map(|(id, doc)| (key(*id, doc), *id))
                .collect();
            let total = right.len() as u64;
            right.sort_unstable();
            right.retain(|(other, _)| is_first || *other > key(after_id, &of_after));
            right.truncate(limit);
            let mut asked =
                json!({ "query": "*", "filter": filter[which], "sort": sort, "limit": limit });
            if !is_first {
                asked["after"] = after;
            }
            let found = engine.search(&request_of(&engine, asked.clone())).unwrap();
            let ids: Vec<u64> = found.hits.iter().map(|hit| hit.id).collect();
            assert_eq!(ids, right.iter().map(|(_, id)| *id).collect::<Vec<_>>(), "{asked}");
            assert_eq!(found.total_hits, total, "{asked}");
            assert_eq!(found.next.is_some(), ids.len() == limit, "{asked}");
        }
    }
}

/// The next page is found in the order of the IDs, and a filter on other IDs ends the walk soon.
#[test]
fn a_page_after_an_id_costs_no_look_at_every_document() {
    let dir = TempDir::new("after_few");
    let fields = json!({ "fields": { "id": "id", "title": "title", "half": "filter", "odd": "filter", "price": "number" } });
    let engine =
        TalonEngine::create_empty(&dir.at("index"), serde_json::from_value(fields).unwrap());
    let engine = engine.unwrap();
    let doc = |id: u64| json!({ "id": id, "title": format!("mug {}", id * 7_919 % 1_009), "half": format!("h{}", id / 4_000), "odd": id % 2 == 1, "price": id * 7_919 % 1_009 });
    let docs: Vec<_> = (0..8_000).map(doc).collect();
    engine.upsert(engine.mapper().docs_from_value(docs.into()).unwrap()).unwrap();
    engine.flush_l0(1).unwrap();
    let passed = |filter: Value, after: Option<u64>| {
        let mut asked = json!({ "query": "*", "filter": filter, "sort": ["id"], "limit": 10 });
        if let Some(after) = after {
            asked["after"] = json!([after]);
        }
        PASSED.set(0);
        let hits = engine.search(&request_of(&engine, asked)).unwrap().hits;
        (hits.iter().map(|hit| hit.id).collect::<Vec<_>>(), PASSED.get())
    };
    assert_eq!(passed(json!({}), Some(99)), ((100..110).collect(), 0));
    assert_eq!(passed(json!({}), None), ((0..10).collect(), 0));
    for (after, first) in [(None, 1), (Some(99), 101)] {
        let (ids, steps) = passed(json!({ "odd": true }), after);
        assert_eq!(ids, (0..10).map(|n| first + n * 2).collect::<Vec<_>>());
        assert!((1..50).contains(&steps), "{steps} documents");
        let (ids, steps) = passed(json!({ "half": "h1" }), after);
        assert_eq!(ids, (4_000..4_010).collect::<Vec<_>>());
        assert!((1..1_100).contains(&steps), "{steps} documents");
    }
}

/// A reader looks for a word with an accent beside the same letters without one. For a count and a filter
/// it is another value.
#[test]
fn accents_do_not_matter_for_the_order_but_make_another_value() {
    let dir = TempDir::new("accents");
    let schema = settings(r#"{"job": "filter"}"#);
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let jobs = ["Zebra", "Ärzte", "Arzt", "Öl", "Café", "Cafe", "Oper", "Ångström", "cafés"];
    let docs: Vec<Value> =
        (1..).zip(jobs).map(|(id, job)| json!({ "id": id, "title": "x", "job": job })).collect();
    let docs = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert(docs).unwrap();
    for place in ["in memory", "in a segment"] {
        let asked = json!({ "query": "*", "sort": ["job", "id"], "facets": ["job"] });
        let found = engine.search(&request_of(&engine, asked)).unwrap();
        let order: Vec<&str> = found.hits.iter().map(|hit| jobs[hit.id as usize - 1]).collect();
        let wanted = ["Ångström", "Arzt", "Ärzte", "Café", "Cafe", "cafés", "Öl", "Oper", "Zebra"];
        assert_eq!(order, wanted, "{place}");
        let counts = found.counts.unwrap()["job"].values.clone().unwrap();
        assert!(counts.len() == jobs.len() && counts.iter().all(|c| c.count == 1), "{counts:?}");
        let page = json!({ "query": "*", "sort": ["job", "id"], "after": ["CAFÉ", 5] });
        let next = engine.search(&request_of(&engine, page)).unwrap().hits;
        assert_eq!(next[0].id, 6, "{place}");
        assert_eq!(count(&engine, json!({ "job": "Cafe" })), 1);
        engine.flush_l0(1).unwrap();
    }
}

/// A page that begins after the last hit of the one before neither repeats nor skips a document, while
/// others come, go and change.
#[test]
fn pages_after_a_hit_stay_whole_while_documents_are_written() {
    let dir = TempDir::new("pages");
    let engine = products(&dir.at("index"), 4_000);
    let mut rng = Rng(11);
    for sort in
        [json!(["price", "id"]), json!(["-brand", "-id"]), json!(["tags", "in_stock", "id"])]
    {
        let (mut seen, mut after) = (Vec::new(), Value::Null);
        loop {
            let asked = json!({ "query": "*", "sort": sort, "limit": 150, "after": after, "filter": { "customer": 1 } });
            let found = engine.search(&request_of(&engine, asked)).unwrap();
            seen.extend(found.hits.iter().map(|hit| hit.id));
            let Some(next) = found.next else { break };
            after = json!(next);
            // Those of customer 1 stay as they are. New ones of theirs come with other IDs.
            let ids: Vec<u64> =
                (0..30).map(|_| rng.below(4_000) as u64).filter(|id| id % 3 != 1).collect();
            engine.delete_batch_live(&ids[..10]).unwrap();
            let new: Vec<Value> = ids[10..]
                .iter()
                .map(|&id| {
                    let mut doc = product(id + 7);
                    doc["id"] = json!(if id % 2 == 0 { id } else { id + 100_000 });
                    doc["customer"] = json!(if id % 2 == 0 { 2 } else { 1 });
                    doc
                })
                .collect();
            engine
                .upsert(engine.mapper().parse_docs(&serde_json::to_vec(&new).unwrap()).unwrap())
                .unwrap();
            if rng.one_in(5) {
                engine.flush_l0(2).unwrap();
            }
        }
        let stayed: Vec<u64> = seen.iter().copied().filter(|id| *id < 4_000).collect();
        let once: BTreeSet<u64> = stayed.iter().copied().collect();
        assert_eq!((stayed.len(), once.len()), (1_333, 1_333), "{sort}");
    }
}

#[test]
fn orders_that_do_not_fit_are_refused_by_name() {
    let dir = TempDir::new("sorts");
    let engine = products(&dir.at("index"), 3);
    for (asked, wanted) in [
        (json!({ "sort": ["prise"] }), "`sort` names `prise`, which is no field to sort by; it takes brand, tags, price, created_at, in_stock, id, relevance, with `-`"),
        (json!({ "sort": 1 }), "`sort` must be an array of fields, not a number"),
        (json!({ "sort": [["price"]] }), "`sort` takes names of fields, not an array"),
        (json!({ "sort": ["price", "-price"] }), "`sort` has `price` twice"),
        (json!({ "sort": ["id", "price"] }), "`sort` has more after `id`"),
        (json!({ "sort": ["relevance", "price"] }), "`sort` has more after `relevance`"),
        (json!({ "sort": ["-relevance"] }), "not `-relevance`"),
        (json!({ "sort": ["price"], "after": [1] }), "`after` needs a `sort` that ends with `id`"),
        (json!({ "after": [1] }), "`after` needs a `sort`"),
        (json!({ "sort": ["price", "id"], "after": [1] }), "`after` takes the 2 values that the page before has in `next`, got [1]"),
        (json!({ "sort": ["price", "id"], "after": ["x", 1] }), "`after`: `price` must be a number"),
        (json!({ "sort": ["price", "id"], "after": [1, "x"] }), "`id` must be a non-negative whole number"),
        (json!({ "sort": ["price", "id"], "after": [1, 1], "offset": 5 }), "`after` or `offset`, not both"),
    ] {
        let error = asked_of(engine.mapper(), asked.clone()).unwrap_err();
        assert!(error.contains(wanted), "{asked}: {error}");
    }
    let ids = |sort: Value| -> Vec<u64> {
        let hits = engine
            .search(&request_of(&engine, json!({ "query": "thing", "sort": sort })))
            .unwrap()
            .hits;
        hits.iter().map(|hit| hit.id).collect()
    };
    assert_eq!((ids(json!("-price")), ids(json!(["relevance"]))), (vec![2, 1, 0], ids(json!([]))));
}

#[test]
fn facets_that_do_not_fit_are_refused_by_name() {
    let dir = TempDir::new("facets");
    let engine = products(&dir.at("index"), 3);
    let refused = |engine: &TalonEngine, facets: Value| {
        asked_of(engine.mapper(), json!({ "facets": facets })).unwrap_err()
    };
    for (facets, wanted) in [
        (json!("brand"), "`facets` must be an array of fields, not a string"),
        (json!(["title"]), "facet `title` is no field to count; those are brand, tags, price, created_at, in_stock"),
        (json!([7]), "a facet is the name of a field or an object with `field`"),
        (json!([{ "limit": 3 }]), "a facet needs the name of a field in `field`"),
        (json!(["brand", { "field": "brand" }]), "`facets` has `brand` twice"),
        (json!([{ "field": "brand", "limit": 0 }]), "facet `brand`: `limit` must be 1 to 1000, got 0"),
        (json!([{ "field": "brand", "buckets": [1] }]), "facet `brand` takes `field`, `limit`, not `buckets`"),
        (json!([{ "field": "price", "every": "month" }]), "facet `price` takes `field`, `limit` or `buckets`, not `every`"),
        (json!([{ "field": "price", "buckets": [5, 1] }]), "facet `price`: `buckets` must rise"),
        (json!([{ "field": "price", "buckets": ["x"] }]), "facet `price` must be a number, got \"x\""),
        (json!([{ "field": "price", "buckets": [] }]), "facet `price`: `buckets` must be an array of 1 to 999"),
        (json!([{ "field": "created_at", "every": "decade" }]), "facet `created_at`: `every` takes \"hour\""),
        (json!([{ "field": "created_at", "every": "day", "buckets": ["2024"] }]), "has both"),
    ] {
        let error = refused(&engine, facets.clone());
        assert!(error.contains(wanted), "{facets}: {error}");
    }
    let plain = TalonEngine::create_empty(&dir.at("plain"), IndexSchema::default()).unwrap();
    assert!(refused(&plain, json!(["brand"]))
        .contains("the index has no `filter`, `number` or `date` in `fields`"));
}

#[test]
fn an_index_opens_only_with_the_same_fields() {
    let dir = TempDir::new("reopen");
    let path = dir.at("index");
    drop(products(&path, 5));
    let open = |schema: IndexSchema| TalonEngine::open_or_create(&path, schema).map(drop);
    open(settings(PRODUCTS)).unwrap();
    open(IndexSchema::default()).unwrap();
    let moved = |field: &str| {
        let rest = PRODUCTS.replace(&format!("{field}, "), "");
        settings(&rest.replace('}', &format!(", {field}}}")))
    };
    // Another order changes nothing for an index that is there, unless equal hits come in the order of the field.
    open(moved(r#""tags": "filter""#)).unwrap();
    let error = open(moved(r#""brand": "filter""#)).unwrap_err();
    assert!(error.to_string().contains("other `fields`"), "{error}");
    let other = open(settings(&PRODUCTS.replace("date", "keep"))).unwrap_err();
    assert!(other.to_string().contains("other `fields`"), "{other}");
}

#[test]
fn a_sync_deletes_only_what_its_filter_allows() {
    let dir = TempDir::new("sync");
    let engine = products(&dir.at("index"), 6_000);
    write(&engine, 5_900..6_100);
    let scope = json!({"brand": "brand 3", "price": {"max": 1000}});
    let scoped = count(&engine, scope.clone());
    let token = engine.sync_begin(engine.mapper().read_filter(scope).unwrap()).unwrap();
    let docs = |ids: &[u64]| {
        let docs: Vec<Value> = ids.iter().map(|&id| product(id)).collect();
        engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap()
    };
    assert!(engine.sync_put(&token, docs(&[4])).unwrap_err().to_string().contains("outside"));
    assert_eq!(engine.sync_put(&token, docs(&[3, 10])).unwrap().unchanged, 2);
    let report = engine.sync_commit(&token, false).unwrap();
    assert_eq!(report.deleted as u64, scoped - 2);
    assert_eq!(engine.sizes().documents as u64, 6_100 - scoped + 2);
    assert_eq!(
        count(&engine, json!({"brand": "brand 3"})),
        2 + count(&engine, json!({"brand": "brand 3", "price": {"min": 1000.25}}))
    );
}

fn sorted_words(dir: &TempDir) -> TalonEngine {
    let schema = settings(r#"{"body":"text","date":"number"}"#);
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let docs: Vec<_> = (1..=9216)
        .map(|id| {
            json!({"id":id,"title":if id % 2 == 0 {"word"} else {"other"},
                         "body":if id % 2 == 1 {"word"} else {"other"}, "date":id})
        })
        .collect();
    engine.upsert(engine.mapper().docs_from_value(docs.into()).unwrap()).unwrap();
    engine.compact(1).unwrap();
    engine
}

#[test]
fn sorted_words_respect_zero_field_weights() {
    let dir = TempDir::new("weighted_page");
    let engine = sorted_words(&dir);
    let mut rng = Rng(7338);
    for i in 0..18 {
        let title = if i == 0 { 0 } else { rng.below(4) };
        let body = if title == 0 { 1 } else { rng.below(4) };
        let order = if rng.one_in(2) { "date" } else { "-date" };
        let mut req = request_of(
            &engine,
            json!({"query":"word","sort":[order,"id"],"limit":1+rng.below(20)}),
        );
        req.field_weights = Some(crate::FieldWeights {
            title: title as f32,
            body: body as f32,
            code: 0.0,
            heading: 0.0,
        });
        let page = engine.search(&req).unwrap();
        req.limit = 100;
        let full = engine.search(&req).unwrap();
        assert_eq!(page.total_hits, full.total_hits);
        let ids = |hits: &[SearchHit]| hits.iter().map(|h| h.id).collect::<Vec<_>>();
        assert_eq!(ids(&page.hits), ids(&full.hits[..page.hits.len()]));
    }
}

#[test]
fn sorted_words_by_key_read_past_the_requested_page() {
    let dir = TempDir::new("key_pages");
    let engine = sorted_words(&dir);
    let req = request_of(&engine, json!({"query":"word","sort":["date","id"],"limit":10}));
    let (mut hits, mut rest) =
        engine.first_hits_by(engine.state().unwrap(), req, &|_| String::new(), false).unwrap();
    while let Some(next) = rest {
        let (more, after) = engine.next_hits(next).unwrap();
        hits.extend(more);
        rest = after;
    }
    assert_eq!(hits.len(), 9216);
    assert!(hits.iter().map(|h| h.id).eq(1..=9216));
}

#[test]
fn sorted_words_reach_the_end_with_deletions_and_memory_hits() {
    let dir = TempDir::new("word_pages");
    let engine = sorted_words(&dir);
    let mut rng = Rng(9631);
    let mut live: Vec<u64> = (1..=9216).collect();
    for step in [0, 100, 5] {
        if step > 0 {
            let dead: Vec<_> = (1..=9216).step_by(step).collect();
            engine.delete_batch_live(&dead).unwrap();
            live.retain(|id| dead.binary_search(id).is_err());
        }
        if step == 100 {
            let doc = json!({"id":9217,"title":"other","body":"word","date":9217});
            engine.upsert(engine.mapper().docs_from_value(doc).unwrap()).unwrap();
            live.push(9217);
        }
        for field in ["date", "-date"] {
            for weights in [None, Some(rng.below(2))] {
                let mut wanted = live.clone();
                if let Some(parity) = weights {
                    wanted.retain(|&id| id % 2 == parity as u64);
                }
                if field == "-date" {
                    wanted.reverse();
                }
                let request = |offset, after: Value, limit| {
                    let mut req = request_of(
                        &engine,
                        json!({"query":"word","sort":[field,"id"],"limit":limit,"offset":offset,"after":after}),
                    );
                    if let Some(parity) = weights {
                        req.field_weights = Some(crate::FieldWeights {
                            title: (1 - parity) as f32,
                            body: parity as f32,
                            code: 0.0,
                            heading: 0.0,
                        });
                    }
                    req
                };
                for by_offset in [true, false] {
                    let mut got = Vec::new();
                    let mut after = Value::Null;
                    loop {
                        let limit = if got.is_empty() { 1 + rng.below(20) } else { 1000 };
                        let offset = if by_offset { got.len() } else { 0 };
                        let answer = engine.search(&request(offset, after, limit)).unwrap();
                        assert_eq!(answer.total_hits, wanted.len() as u64);
                        got.extend(answer.hits.iter().map(|h| h.id));
                        assert!(got.len() <= wanted.len());
                        if answer.hits.len() < limit {
                            break;
                        }
                        after = if by_offset { Value::Null } else { json!(answer.next.unwrap()) };
                    }
                    assert_eq!(got, wanted);
                }
                let (mut hits, mut rest) =
                    engine.first_hits(request(0, Value::Null, 10), None).unwrap();
                while let Some(next) = rest {
                    let (more, after) = engine.next_hits(next).unwrap();
                    hits.extend(more);
                    rest = after;
                }
                assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), wanted);
            }
        }
    }
}

#[test]
fn a_page_from_the_leading_blocks_keeps_ties_and_the_total() {
    let dir = TempDir::new("leading_blocks");
    let schema = settings(r#"{"state":"filter","date":"number"}"#);
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let docs: Vec<_> = (1..=32_768)
        .map(|id| {
            json!({
                "id": id, "state": if id % 2 == 0 { "a" } else { "b" }, "date": id / 13,
                "title": match id % 3 { 0 => "other", 1 => "word", _ => "word word" }
            })
        })
        .collect();
    engine
        .upsert(engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap())
        .unwrap();
    engine.compact(1).unwrap();
    for dead in [vec![], vec![1, 52, 32_768], (1..=32_768).step_by(5).chain([52, 32_768]).collect()]
    {
        if !dead.is_empty() {
            engine.delete_batch_live(&dead).unwrap();
        }
        let wanted = 32_768 - 32_768 / 3 - dead.iter().filter(|&&id| id % 3 != 0).count();
        for field in ["date", "-date"] {
            for sort in [json!([field]), json!([field, "id"]), json!([field, "-id"])] {
                let mut req = request_of(
                    &engine,
                    json!({"query": "word", "limit": 10, "sort": sort, "explain": true}),
                );
                let page = engine.search(&req).unwrap();
                req.limit = 100;
                let all = engine.search(&req).unwrap();
                assert_eq!(page.total_hits, wanted as u64);
                assert_eq!(page.total_hits, all.total_hits);
                let keys = |hits: &[SearchHit]| {
                    hits.iter().map(|h| (h.id, h.score.to_bits())).collect::<Vec<_>>()
                };
                assert_eq!(keys(&page.hits), keys(&all.hits[..10]));
            }
        }
    }
}

#[test]
fn a_customer_page_clips_both_boundary_blocks() {
    let dir = TempDir::new("customer_blocks");
    let schema = settings(r#"{"date":"number"}"#);
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let docs: Vec<_> = (1..=32_768)
        .map(|id| json!({"id": id, "customer": id % 3 + 1, "date": id / 7, "title": if id % 5 == 0 {"other"} else {"word"}}))
        .collect();
    engine
        .upsert(engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap())
        .unwrap();
    engine.compact(1).unwrap();
    for step in [0, 10_000, 5] {
        if step > 0 {
            engine.delete_batch_live(&(1..=32_768).step_by(step).collect::<Vec<_>>()).unwrap();
        }
        for field in ["date", "-date"] {
            let mut req = request_of(
                &engine,
                json!({"query":"word","filter":{"customer":2},"sort":[field,"id"],"limit":10}),
            );
            let page = engine.search(&req).unwrap();
            req.limit = 100;
            let all = engine.search(&req).unwrap();
            assert_eq!(page.total_hits, all.total_hits);
            let keys = |hits: &[SearchHit]| {
                hits.iter().map(|h| (h.id, h.score.to_bits())).collect::<Vec<_>>()
            };
            assert_eq!(keys(&page.hits), keys(&all.hits[..10]));
            assert!(page.hits.iter().all(|h| h.id % 3 == 1));
        }
    }
}

#[test]
fn a_damaged_posting_list_cannot_leave_a_remembered_count() {
    let dir = TempDir::new("damaged_count");
    let root = dir.at("index");
    let engine = TalonEngine::create_empty(&root, settings(r#"{"date":"number"}"#)).unwrap();
    let docs: Vec<_> = (1..=4096).map(|id| json!({"id":id,"title":"word","date":id})).collect();
    engine
        .upsert(engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap())
        .unwrap();
    engine.compact(1).unwrap();
    engine.delete_batch_live(&(1..=32).collect::<Vec<_>>()).unwrap();
    drop(engine);

    let engine = TalonEngine::open(&root).unwrap();
    let req = request_of(&engine, json!({"query":"word","limit":10,"need_exact_total":true}));
    assert_eq!(engine.search(&req).unwrap().total_hits, 4064);
    let snap = engine.snap.load_full();
    let (term, meta) = snap.segments[0].dict().lookup_term("word").unwrap();
    assert_eq!(snap.tombstones[0].word_count(term, || unreachable!()), 4064);
    drop(snap);
    drop(engine);

    let path = file_of(&root, "postings.bin");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[meta.postings_offset as usize + meta.postings_len() as usize / 2] ^= 1;
    std::fs::write(path, bytes).unwrap();
    let engine = TalonEngine::open(&root).unwrap();
    for _ in 0..2 {
        let error = engine.search(&req).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("postings.bin"), "{error}");
    }
    assert_eq!(engine.snap.load().tombstones[0].word_count(term, || 0), 0);
}

#[test]
fn a_word_in_several_runs_counts_only_live_matches() {
    let dir = TempDir::new("word_runs");
    let schema = settings(r#"{"state":"filter","date":"number"}"#);
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let docs: Vec<_> = (1..=12_000)
        .map(|id| {
            json!({"id": id, "state": if id % 2 == 0 { "a" } else { "b" },
             "date": id % 101, "title": if id % 3 == 0 { "other" } else { "word" }})
        })
        .collect();
    engine
        .upsert(engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap())
        .unwrap();
    engine.compact(1).unwrap();
    for deleted in
        [vec![], vec![1, 52, 99, 100], (1..=12_000).step_by(5).chain([52, 99, 100]).collect()]
    {
        if !deleted.is_empty() {
            engine.delete_batch_live(&deleted).unwrap();
        }
        for min in [0, 1, 50, 90, 101] {
            let wanted = (1..=12_000)
                .filter(|id| id % 3 != 0 && id % 101 >= min && !deleted.contains(id))
                .count();
            let mut req = request(&engine, "word", &json!({"date":{"min":min}}), "relevance");
            req.limit = 10;
            let exact = engine.search(&req).unwrap();
            assert_eq!(exact.total_hits, wanted as u64);
            req.need_exact_total = false;
            let top = engine.search(&req).unwrap();
            let keys = |hits: &[SearchHit]| {
                hits.iter().map(|h| (h.id, h.score.to_bits())).collect::<Vec<_>>()
            };
            assert_eq!(keys(&exact.hits), keys(&top.hits));
        }
    }
}

/// A sync deletes what its range has and was not sent. Here a block needs all 32 bits.
#[test]
fn a_range_without_an_end_leaves_out_what_is_below_it() {
    let dir = TempDir::new("open_end");
    let schema = settings(r#"{"n": "number"}"#);
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let docs: Vec<Value> = (0..128u64)
        .map(|id| json!({ "id": id, "title": "x", "n": if id == 127 { u64::from(u32::MAX) } else { id } }))
        .collect();
    let read =
        |docs: &[Value]| engine.mapper().parse_docs(&serde_json::to_vec(docs).unwrap()).unwrap();
    engine.upsert(read(&docs)).unwrap();
    let from_one = json!({ "n": { "min": 1 } });
    for place in ["in memory", "in a segment"] {
        assert_eq!(count(&engine, from_one.clone()), 127, "{place}");
        engine.flush_l0(1).unwrap();
    }
    let token = engine.sync_begin(engine.mapper().read_filter(from_one).unwrap()).unwrap();
    engine.sync_put(&token, read(&docs[1..])).unwrap();
    assert_eq!(engine.sync_commit(&token, false).unwrap().deleted, 0);
    assert!(engine.get_doc(0).unwrap().is_some());
}

/// A filter knows its field by name, also on an index that has it at another place.
#[test]
fn a_filter_that_was_read_for_another_index_looks_at_its_own_field() {
    let dir = TempDir::new("other_index");
    let open = |name: &str, filters: &str| {
        TalonEngine::create_empty(&dir.at(name), settings(filters)).unwrap()
    };
    let other = open("other", r#"{"price": "number", "stock": "number"}"#);
    let engine = open("index", r#"{"stock": "number", "price": "number"}"#);
    let docs: Vec<Value> = (0..200)
        .map(|id| json!({ "id": id, "title": "x", "price": id, "stock": 199 - id }))
        .collect();
    let read =
        |docs: &[Value]| engine.mapper().parse_docs(&serde_json::to_vec(docs).unwrap()).unwrap();
    engine.upsert(read(&docs)).unwrap();
    let filter = other.mapper().read_filter(json!({ "price": { "max": 9 } })).unwrap();
    let found = |engine: &TalonEngine, filter: &FilterSpec| -> Vec<u64> {
        let mut req = request(engine, "*", &json!({}), "id");
        req.filter = filter.clone();
        engine.search(&req).unwrap().hits.iter().map(|hit| hit.id).collect()
    };
    for place in ["in memory", "in a segment"] {
        assert_eq!(found(&engine, &filter), (0..10).collect::<Vec<u64>>(), "{place}");
        engine.flush_l0(1).unwrap();
    }
    let token = engine.sync_begin(filter.clone()).unwrap();
    engine.sync_put(&token, read(&docs[..5])).unwrap();
    assert_eq!(engine.sync_commit(&token, false).unwrap().deleted, 5);
    assert!((5..200).all(|id| engine.get_doc(id).unwrap().is_some() == (id >= 10)));

    // Without such a field nothing passes, not even a condition that only leaves out some.
    let without = other.mapper().read_filter(json!({ "price": { "not": 1 } })).unwrap();
    for (name, filters) in [
        ("none", r#"{"x": "keep"}"#),
        ("few", r#"{"stock": "number"}"#),
        ("other_kind", r#"{"stock": "number", "price": "filter"}"#),
    ] {
        let engine = open(name, filters);
        let docs =
            engine.mapper().parse_docs(br#"[{"id": 1, "title": "x"}, {"id": 2, "title": "y"}]"#);
        engine.upsert(docs.unwrap()).unwrap();
        for place in ["in memory", "in a segment"] {
            assert_eq!(found(&engine, &without), Vec::<u64>::new(), "{name} {place}");
            engine.flush_l0(1).unwrap();
        }
        for refused in [engine.sync_begin(without.clone()), engine.sync_begin_held(without.clone())]
        {
            let error = refused.unwrap_err().to_string();
            assert!(error.contains("`price`"), "{name}: {error}");
        }
    }
}

/// So does a count that was asked for another index, which none of these counts for another field.
#[test]
fn a_count_that_was_read_for_another_index_looks_at_its_own_field() {
    let dir = TempDir::new("other_counts");
    let open = |name: &str, filters: &str| {
        TalonEngine::create_empty(&dir.at(name), settings(filters)).unwrap()
    };
    let other = open("other", r#"{"price": "number", "stock": "number"}"#);
    let highest = |engine: &TalonEngine| {
        let mut req = request(engine, "*", &json!({}), "id");
        req.facets = request_of(&other, json!({ "query": "*", "facets": ["price"] })).facets;
        let counts = engine.search(&req).unwrap().counts.unwrap();
        (counts["price"].highest.clone(), counts["price"].without_value)
    };
    for (name, filters, right) in [
        ("index", r#"{"stock": "number", "price": "number"}"#, (Some(json!(9)), 0)),
        ("few", r#"{"stock": "number"}"#, (None, 10)),
        ("other_kind", r#"{"price": "filter", "stock": "number"}"#, (None, 10)),
    ] {
        let engine = open(name, filters);
        let doc = |id| match name {
            "few" => json!({ "id": id, "title": "x", "stock": 100 }),
            _ => json!({ "id": id, "title": "x", "price": id, "stock": 100 }),
        };
        let docs: Vec<Value> = (0..10).map(doc).collect();
        let docs = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
        engine.upsert(docs).unwrap();
        for place in ["in memory", "in a segment"] {
            assert_eq!(highest(&engine), right, "{name} {place}");
            engine.flush_l0(1).unwrap();
        }
    }
}

/// And an order.
#[test]
fn an_order_that_was_read_for_another_index_looks_at_its_own_field() {
    let dir = TempDir::new("other_order");
    let open = |name: &str, filters: &str| {
        TalonEngine::create_empty(&dir.at(name), settings(filters)).unwrap()
    };
    let other = open("other", r#"{"price": "number", "stock": "number"}"#);
    let asked = request_of(&other, json!({ "query": "*", "sort": ["-price"] }));
    for (name, filters, right) in [
        ("index", r#"{"stock": "number", "price": "number"}"#, vec![2, 1, 0]),
        ("few", r#"{"stock": "number"}"#, vec![]),
    ] {
        let engine = open(name, filters);
        let doc = |id| match name {
            "few" => json!({ "id": id, "title": "x", "stock": 9 - id }),
            _ => json!({ "id": id, "title": "x", "price": id, "stock": 9 - id }),
        };
        let docs: Vec<Value> = (0..3).map(doc).collect();
        let docs = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
        engine.upsert(docs).unwrap();
        for place in ["in memory", "in a segment"] {
            let found: Vec<u64> =
                engine.search(&asked).unwrap().hits.iter().map(|hit| hit.id).collect();
            assert_eq!(found, right, "{name} {place}");
            engine.flush_l0(1).unwrap();
        }
    }
}

/// A filter on numbers finds nothing in a field of texts with the same name, so nothing is counted either.
#[test]
fn a_count_ignores_no_filter_that_was_read_for_another_kind() {
    let dir = TempDir::new("other_filter");
    let open = |name: &str, kind: &str| {
        let schema = settings(&format!(r#"{{"price": "{kind}"}}"#));
        TalonEngine::create_empty(&dir.at(name), schema).unwrap()
    };
    let (other, engine) = (open("other", "number"), open("index", "filter"));
    let docs =
        json!([{ "id": 1, "title": "x", "price": 5 }, { "id": 2, "title": "x", "price": 6 }]);
    engine.upsert(engine.mapper().parse_docs(docs.to_string().as_bytes()).unwrap()).unwrap();
    let mut req = request_of(&engine, json!({ "query": "*", "facets": ["price"] }));
    req.filter = other.mapper().read_filter(json!({ "price": 5 })).unwrap();
    for place in ["in memory", "in a segment"] {
        let found = engine.search(&req).unwrap();
        assert_eq!(found.total_hits, 0, "{place}");
        assert_eq!(found.counts.unwrap()["price"].values.as_deref(), Some(&[][..]), "{place}");
        engine.flush_l0(1).unwrap();
    }
}

/// So many digits that a number and its hundredfold are rounded in different ways.
#[test]
fn large_numbers_with_decimals_are_counted_as_in_memory() {
    let dir = TempDir::new("large_numbers");
    let schema = settings(r#"{"n": "number"}"#);
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let number = |id: u32| match id % 65 {
        64 => -37_843_850_976_242.16,
        i => -37_843_850_976_243.0 - f64::from(i) / 4.0,
    };
    let docs = (0..260).map(|id| json!({ "id": id, "title": "x", "n": number(id) }));
    let docs = Value::from_iter(docs).to_string();
    engine.upsert(engine.mapper().parse_docs(docs.as_bytes()).unwrap()).unwrap();
    let count = || {
        let asked = json!({ "query": "*", "facets": [{ "field": "n", "limit": 100 }] });
        let counts = engine.search(&request_of(&engine, asked)).unwrap().counts.unwrap();
        serde_json::to_value(&counts["n"]).unwrap()
    };
    let in_memory = count();
    assert_eq!(in_memory["values"].as_array().unwrap().len(), 65);
    engine.flush_l0(1).unwrap();
    assert_eq!(count(), in_memory);
}

/// The first and the last moments that a date can be, whose periods reach beyond.
#[test]
fn the_ends_of_every_period_are_dates_too() {
    let dir = TempDir::new("last_year");
    let schema = settings(r#"{"until": "date"}"#);
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let read = |until: &str| {
        let doc = json!({ "id": 1, "title": "x", "until": until });
        engine.mapper().read_doc(doc.as_object().unwrap())
    };
    for (until, first) in [("9999-12-31", false), ("0000-01-01", true)] {
        engine.upsert(vec![read(until).unwrap()]).unwrap();
        for every in ["hour", "day", "week", "month", "quarter", "year"] {
            let facet = |more: Value| {
                let asked = json!({ "query": "*", "facets": [more] });
                let counts = engine.search(&request_of(&engine, asked)).unwrap().counts.unwrap();
                serde_json::to_value(&counts["until"].ranges).unwrap()
            };
            let ranges = facet(json!({ "field": "until", "every": every }));
            assert_eq!(ranges.as_array().unwrap().len(), 1, "{ranges}");
            assert_eq!(ranges[0]["count"], 1);
            let edges = ["from", "to"].map(|end| ranges[0].get(end).cloned());
            // Midnight is in the first hour of the last day, which ends within it.
            if !first && every != "hour" {
                assert_eq!(edges[1], None, "{until} by {every}");
            }
            let edges: Vec<Value> = edges.into_iter().flatten().collect();
            facet(json!({ "field": "until", "buckets": edges }));
        }
    }
    for beyond in ["9999-12-31T23:30:00-05:00", "0000-01-01T00:30:00+05:00"] {
        assert!(read(beyond).unwrap_err().contains("must be a date"), "{beyond}");
    }
}

/// Documents that a sync refused were not received, so a commit after them does not empty the index.
#[test]
fn a_refused_batch_does_not_count_as_received() {
    let dir = TempDir::new("refused_batch");
    let engine = products(&dir.at("index"), 20);
    let read =
        |doc: Value| engine.mapper().parse_docs(&serde_json::to_vec(&[doc]).unwrap()).unwrap();
    for held in [false, true] {
        let begin = || {
            let all = FilterSpec::default();
            if held { engine.sync_begin_held(all) } else { engine.sync_begin(all) }.unwrap()
        };
        // Written by a program that does not ask the mapper.
        let wrong = || {
            let mut doc = read(json!({ "id": 500, "title": "new" })).remove(0);
            doc.extra = r#"{"price": "cheap"}"#.into();
            vec![doc]
        };
        let token = begin();
        let refused = engine.sync_put(&token, wrong()).unwrap_err().to_string();
        assert!(refused.contains("`price` must be a number"), "{refused}");
        let commit = engine.sync_commit(&token, false).unwrap_err().to_string();
        assert!(commit.contains("received no documents"), "{commit}");
        assert_eq!(engine.sizes().documents, 20);

        let token = begin();
        engine.sync_put(&token, wrong()).unwrap_err();
        let all: Vec<Value> = (0..20).map(product).collect();
        let all = engine.mapper().parse_docs(&serde_json::to_vec(&all).unwrap()).unwrap();
        engine.sync_put(&token, all).unwrap();
        engine.sync_put(&token, read(json!({ "id": 500, "title": "new", "price": 1 }))).unwrap();
        let report = engine.sync_commit(&token, false).unwrap();
        assert_eq!((report.written, report.unchanged, report.deleted), (1, 20, 0), "held: {held}");
        engine.delete_batch_live(&[500]).unwrap();
    }
}

/// Without them a filter would find nothing, and a sync would not delete what is gone.
#[test]
fn whatever_needs_a_damaged_field_fails_and_the_rest_goes_on() {
    let dir = TempDir::new("damaged_field");
    let root = dir.at("index");
    drop({
        let engine = products(&root, 30_000);
        engine.flush_l0(1).unwrap();
        engine
    });
    let path = file_of(&root, "fields.bin");
    let mut bytes = std::fs::read(&path).unwrap();
    // The last bytes are those of the last field, `in_stock`.
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    let engine = TalonEngine::open(&root).unwrap();
    let refused = |error: Option<std::io::Error>, what: &str| {
        let error = error.unwrap_or_else(|| panic!("{what} has an answer"));
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{what}");
        let said = error.to_string();
        assert!(said.contains("/fields.bin is damaged"), "{what}: {said}");
    };
    for filter in [json!({ "in_stock": true }), json!({ "in_stock": { "not": true }, "price": 1 })]
    {
        let what = filter.to_string();
        let req = || request(&engine, "thing", &filter, "relevance");
        refused(engine.search(&req()).err(), &what);
        refused(engine.first_hits(req(), None).err(), &what);
        refused(engine.search_ids(&req(), None).err(), &what);
        refused(engine.search_now().and_then(|search| search(&req())).err(), &what);
        let several = SeveralIndexes::new(vec![("a", &engine), ("b", &engine)]).unwrap();
        refused(several.search(&req()).err(), &what);
        let scope = engine.mapper().read_filter(filter.clone()).unwrap();
        let asked = CompleteRequest { filter: scope.clone(), ..CompleteRequest::new("thi") };
        refused(engine.complete(&asked).err(), &what);
        let sync = engine.sync_begin(scope).unwrap();
        refused(engine.sync_commit(&sync, true).err(), &what);
        engine.sync_abort(&sync).unwrap();
    }
    for more in
        [json!({ "facets": ["price", "in_stock"] }), json!({ "sort": ["price", "-in_stock"] })]
    {
        let mut asked = more.clone();
        asked["query"] = json!("thing");
        let req = request_of(&engine, asked);
        refused(engine.search(&req).err(), &more.to_string());
        refused(engine.first_hits(req, None).err(), &more.to_string());
    }
    let others = json!({ "query": "thing", "facets": ["price"], "sort": ["-price"], "limit": 1 });
    assert_eq!(engine.search(&request_of(&engine, others)).unwrap().hits[0].id, 29_999);
    assert_eq!(count(&engine, json!({ "price": { "max": 1 }, "brand": { "not": "x" } })), 5);
    // Another file has the documents, so a merge makes the field whole again.
    write(&engine, 30_000..30_001);
    engine.compact(1).unwrap();
    assert_eq!(count(&engine, json!({ "in_stock": true })), 15_001);
}

/// Documents with the same score come in the order of the disk, wherever they are.
#[test]
fn equal_documents_keep_their_order_in_memory_and_in_segments() {
    let dir = TempDir::new("order");
    let schema = r#"{"brand": "filter", "x": "filter", "price": "number"}"#;
    let ids = |engine: &TalonEngine| -> Vec<u64> {
        let hits = engine.search(&request(engine, "same", &json!({}), "relevance")).unwrap().hits;
        hits.iter().map(|hit| hit.id).collect()
    };
    let mut rng = Rng(5);
    let docs: Vec<Value> = (0..900u64)
        .map(|id| {
            json!({
                "id": id, "title": "same", "customer": rng.below(2),
                "price": ([json!(null), json!(-1), json!(0.5), json!([3, 7]), json!(5)][rng.below(5)]),
                "brand": ([json!(null), json!("a brand"), json!(["b", "a"]), json!("b")][rng.below(4)]),
                "x": rng.below(100),
            })
        })
        .collect();
    let open = |name: &str| TalonEngine::create_empty(&dir.at(name), settings(schema)).unwrap();
    let add = |engine: &TalonEngine, docs: &[Value]| {
        engine
            .upsert(engine.mapper().parse_docs(&serde_json::to_vec(docs).unwrap()).unwrap())
            .unwrap();
    };
    let memory = open("memory");
    add(&memory, &docs);
    let wanted = ids(&memory);
    let place = |v: &Value| match v {
        Value::Null => (2, 0.0),
        Value::Array(_) => (1, -7.0),
        v => (1, -v.as_f64().unwrap()),
    };
    let head = |id: u64| {
        let doc = &docs[id as usize];
        // Of a list, the first in the order of the letters.
        let brand = match &doc["brand"] {
            Value::Array(_) => "a",
            // Those without one are the first.
            brand => brand.as_str().unwrap_or_default(),
        };
        (doc["customer"].as_u64(), brand, place(&doc["price"]))
    };
    assert_eq!(wanted.len(), 900);
    assert!(wanted.windows(2).all(|w| head(w[0]) <= head(w[1])));
    let parts = open("parts");
    for part in docs.chunks(250) {
        add(&parts, part);
        if part.len() == 250 {
            parts.flush_l0(2).unwrap();
        }
    }
    assert_eq!(ids(&parts), wanted);
    parts.compact(2).unwrap();
    assert_eq!(ids(&parts), wanted);
}

/// Of the first segment of an index.
fn file_of(index: &Path, name: &str) -> PathBuf {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(index)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs[0].join(name)
}

#[test]
fn an_index_without_own_fields_has_no_file_for_them() {
    let dir = TempDir::new("plain");
    let engine = TalonEngine::create_empty(&dir.at("index"), IndexSchema::default()).unwrap();
    engine.upsert(engine.mapper().parse_docs(br#"[{"id": 1, "title": "x"}]"#).unwrap()).unwrap();
    engine.compact(1).unwrap();
    let root = dir.at("index");
    assert!(!file_of(&root, "fields.bin").exists());
    assert!(!std::fs::read_to_string(file_of(&root, "meta.json")).unwrap().contains("own"));
    assert!(!std::fs::read_to_string(root.join("schema.json")).unwrap().contains("filter"));
}

#[test]
fn the_first_number_decides_where_documents_lie() {
    let dir = TempDir::new("moves");
    let docs: Vec<Value> =
        (1..=100).map(|id| json!({ "id": id, "title": "x", "price": id * 7 % 10 })).collect();
    let docs = serde_json::to_vec(&docs).unwrap();
    // The size of the IDs, which take no room when they are consecutive.
    let ids = |word: &str| {
        let schema = settings(&format!(r#"{{"price": "{word}"}}"#));
        let engine = TalonEngine::create_empty(&dir.at(word), schema).unwrap();
        engine.upsert(engine.mapper().parse_docs(&docs).unwrap()).unwrap();
        engine.compact(1).unwrap();
        std::fs::metadata(file_of(&dir.at(word), "docids.bin")).unwrap().len()
    };
    // "number" reorders by price: ids 1..=100 span 99 (7 bits), so each packed stream
    // (offsets and permutation) takes 96 bytes after the 32-byte header.
    assert_eq!((ids("keep"), ids("number")), (32, 32 + 96 + 96));
}

#[test]
fn damage_is_noticed_and_a_merge_repairs_it() {
    let dir = TempDir::new("damage");
    let root = dir.at("index");
    let engine = products(&root, 4_200);
    let all = json!({"brand": {"not": "brand 1"}, "tags": {"not": "sale"}, "price": {"min": 0}, "created_at": {"exists": true}, "in_stock": [true, false]});
    let right = count(&engine, all.clone());
    drop(engine);
    let path = file_of(&root, "fields.bin");
    let bytes = std::fs::read(&path).unwrap();
    let mut rng = Rng(9);
    // Searches that need no own field go on.
    let fails = |what: &str| {
        let engine = TalonEngine::open_read_only_live(&root).unwrap();
        let error = engine.search(&request(&engine, "*", &all, "relevance")).expect_err(what);
        assert!(error.to_string().contains("fields.bin is damaged"), "{what}: {error}");
        assert_eq!(count(&engine, json!({})), 4_200, "{what}");
    };
    for round in 0..16 {
        let mut wrong = bytes.clone();
        let at = if round < 4 { round * 40 } else { rng.below(bytes.len()) };
        wrong[at] ^= 1 << rng.below(8);
        std::fs::write(&path, &wrong).unwrap();
        fails(&format!("byte {at}"));
        freeze::inspect(&root).unwrap_err();
    }
    for len in [0, 3, 19, 100, bytes.len() - 1] {
        std::fs::write(&path, &bytes[..len]).unwrap();
        fails(&format!("{len} bytes"));
    }
    std::fs::remove_file(&path).unwrap();
    fails("no file");
    let mut wrong = bytes.clone();
    wrong[bytes.len() - 5] ^= 4;
    std::fs::write(&path, &wrong).unwrap();
    let engine = TalonEngine::open(&root).unwrap();
    // A second segment, so that there is something to merge.
    write(&engine, 0..1);
    engine.compact(2).unwrap();
    assert_eq!(count(&engine, all), right);
}

/// A merge reads the values from the columns, or from the documents when one is damaged. Both give the same
/// files.
#[test]
fn a_merge_gives_the_same_with_and_without_damaged_fields() {
    let dir = TempDir::new("merge_fields");
    let schema =
        r#"{"brand": "filter", "price": "number", "tags": "filter", "at": "date", "note": "keep"}"#;
    let sent = |id: u64, version: u64| {
        let some =
            |every: u64, value: Value| if id.is_multiple_of(every) { Value::Null } else { value };
        json!({
            "id": id, "title": format!("mug {}", id % 7), "note": id,
            "brand": some(5, format!("Br\u{e4}nd {}", (id * 7 + version) % 90).into()),
            "price": some(9, ((id * 31 + version) as f64 / 4.0).into()),
            "tags": [format!("t{}", id % 11), "all", format!("T{}", id % 3), "all"],
            "at": some(2, format!("2026-03-{:02}", id % 28 + 1).into()),
        })
    };
    let root = dir.at("index");
    let engine = TalonEngine::create_empty(&root, settings(schema)).unwrap();
    let add = |ids: std::ops::Range<u64>, version| {
        let docs: Vec<Value> = ids.map(|id| sent(id, version)).collect();
        engine.upsert(engine.mapper().docs_from_value(docs.into()).unwrap()).unwrap();
        engine.flush_l0(1).unwrap();
    };
    add(0..700, 0);
    add(600..1_100, 1);
    add(1_100..1_300, 0);
    for id in (0..1_300).step_by(13) {
        engine.delete_live(id).unwrap();
    }
    engine.sync_wal().unwrap();
    let wanted = |engine: &TalonEngine, id: u64| {
        let doc = sent(id, u64::from((600..1_100).contains(&id)));
        engine.mapper().docs_from_value(json!([doc])).unwrap().remove(0)
    };
    drop(engine);
    let copy = |name: &str| {
        let to = dir.at(name);
        for file in walk(&root) {
            let to = to.join(file.strip_prefix(&root).unwrap());
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(&file, to).unwrap();
        }
        to
    };
    let merged = |root: &Path| -> Vec<(String, Vec<u8>)> {
        let engine = TalonEngine::open(root).unwrap();
        engine.compact(2).unwrap();
        for id in 0..1_300 {
            let wanted = (id % 13 != 0).then(|| wanted(&engine, id));
            assert_eq!(engine.get_doc(id).unwrap(), wanted, "{id}");
        }
        drop(engine);
        let files = walk(root).into_iter().filter(|p| p.parent() != Some(root));
        let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
        files.map(|p| (name(&p), std::fs::read(&p).unwrap())).collect()
    };
    let right = merged(&copy("whole"));
    assert!(right.iter().any(|(name, bytes)| name == "fields.bin" && bytes.len() > 1_000));
    for (name, damage) in [
        ("changed", change as fn(&Path)),
        ("short", |path| std::fs::write(path, b"TLF1").unwrap()),
        ("gone", |path| std::fs::remove_file(path).unwrap()),
    ] {
        let root = copy(name);
        let fields = walk(&root).into_iter().filter(|file| file.ends_with("fields.bin"));
        let of_most = fields.max_by_key(|file| std::fs::metadata(file).unwrap().len());
        damage(&of_most.unwrap());
        let found = merged(&root);
        assert_eq!(found.len(), right.len(), "{name}");
        for (found, right) in found.iter().zip(&right) {
            assert!(found == right, "{name}: {} is another one", right.0);
        }
    }
}

/// Makes the last byte of a file another one.
fn change(path: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(path, bytes).unwrap();
}

/// All files in a directory and those in it, in order.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            all.extend(walk(&path));
        } else {
            all.push(path);
        }
    }
    all.sort();
    all
}

/// Hits with the same score come in the order of the disk, which the field decides.
#[test]
fn equal_hits_have_no_order_without_the_field_that_decides_it() {
    let dir = TempDir::new("damaged_order");
    let root = dir.at("index");
    let schema = settings(r#"{"price": "number"}"#);
    let engine = TalonEngine::create_empty(&root, schema).unwrap();
    for (id, price) in [(1, 1), (2, 100)] {
        let doc = json!([{ "id": id, "title": "mug", "price": price }]).to_string();
        engine.upsert(engine.mapper().parse_docs(doc.as_bytes()).unwrap()).unwrap();
        engine.flush_l0(1).unwrap();
    }
    let first = |engine: &TalonEngine, sort: &str| {
        let req = SearchRequest { limit: 1, ..request(engine, "mug", &json!({}), sort) };
        engine.search(&req).map(|found| found.hits[0].id)
    };
    assert_eq!(first(&engine, "relevance").unwrap(), 2);
    drop(engine);
    let path = file_of(&root, "fields.bin");
    let mut bytes = std::fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&path, bytes).unwrap();
    let engine = TalonEngine::open(&root).unwrap();
    let error = first(&engine, "relevance").unwrap_err();
    assert!(crate::is_damaged(&error), "{error}");
    assert_eq!(first(&engine, "id").unwrap(), 1);
}

/// A filter on own fields does not need the bitmaps of the built-in ones.
#[test]
fn a_filter_on_own_fields_goes_on_without_the_bitmaps() {
    let dir = TempDir::new("no_bitmaps");
    let root = dir.at("index");
    let engine = products(&root, 4_200);
    engine.flush_l0(1).unwrap();
    let filters = [
        json!({ "in_stock": true }),
        json!({ "in_stock": { "not": true } }),
        json!({ "price": { "min": 5 }, "tags": { "not": "sale" } }),
    ];
    let counts = |engine: &TalonEngine| filters.clone().map(|filter| count(engine, filter));
    let right = counts(&engine);
    drop(engine);
    let path = file_of(&root, "roaring.bin");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.fill(0);
    std::fs::write(&path, bytes).unwrap();
    let engine = TalonEngine::open(&root).unwrap();
    assert_eq!(counts(&engine), right);
    let mut request = request(&engine, "*", &json!({ "in_stock": true }), "relevance");
    request.filter.tenant_id = Some(1);
    assert!(engine.search(&request).is_err());
}

/// A filter looks in `extra`, and a returned document shows the built-in field.
#[test]
fn a_built_in_field_that_filters_miss_is_refused() {
    let dir = TempDir::new("built_in");
    let schema = json!({
        "fields": {"title": "title filter", "text": "text filter", "sku": "code filter", "ean": "code"},
    });
    let schema: IndexSchema = serde_json::from_value(schema).unwrap();
    let engine = TalonEngine::create_empty(&dir.at("index"), schema.clone()).unwrap();
    // Whatever a client sends can be written, and comes back the same way.
    let sent = json!([
        {"id": 1, "title": "Mug", "text": "<b>blue</b>", "sku": "a", "ean": "b"},
        {"id": 2, "title": null, "text": ""},
        {"id": 3, "title": ["Mug", "Cup"], "sku": null},
        {"id": 4},
    ]);
    let docs = engine.mapper().docs_from_value(sent).unwrap();
    engine.upsert(docs.clone()).unwrap();
    engine.upsert_batch_live(docs.clone()).unwrap();
    engine.ingest_segment_from_docs(&docs, 1).unwrap();
    let doc = DocInput { id: 9, ..DocInput::default() };
    for (field, wrong) in [
        ("title", DocInput { title: "Mug".into(), ..doc.clone() }),
        (
            "text",
            DocInput { body: "blue".into(), extra: r#"{"title": "x"}"#.into(), ..doc.clone() },
        ),
    ] {
        let sync = engine.sync_begin(FilterSpec::default()).unwrap();
        for (way, result) in [
            ("upsert", engine.upsert(vec![wrong.clone()]).map(drop)),
            ("live", engine.upsert_live(wrong.clone())),
            ("batch", engine.upsert_batch_live(vec![wrong.clone()]).map(drop)),
            ("sync", engine.sync_put(&sync, vec![wrong.clone()]).map(drop)),
            ("segment", engine.ingest_segment_from_docs(std::slice::from_ref(&wrong), 1).map(drop)),
            (
                "build",
                TalonEngine::build_from_docs_with_schema(
                    std::slice::from_ref(&wrong),
                    &dir.at(&format!("{field}_built")),
                    schema.clone(),
                    1,
                )
                .map(drop),
            ),
        ] {
            let e = result.expect_err(&format!("{way} takes a document without `{field}`"));
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{way}: {e}");
            assert!(e.to_string().contains(&format!("`{field}` has a value")), "{way}: {e}");
        }
        assert!(engine.get_doc(9).unwrap().is_none());
    }
    // Of two sources, nothing says which one it came from.
    engine.upsert(vec![DocInput { code: "a".into(), ..doc }]).unwrap();
}

/// JSON readers differ on what a number or a text may be. A filter column of a document that shows no fields
/// would have a sync delete it, or a part of it leave out the rest.
#[test]
fn a_document_that_cannot_be_read_whole_is_refused() {
    let dir = TempDir::new("unreadable");
    let schema = json!({"fields": {"title": "title", "brand": "filter", "more": "keep"}});
    let schema: IndexSchema = serde_json::from_value(schema).unwrap();
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
    let filter = json!({"brand": {"not": "protected"}});
    let scope = engine.mapper().read_filter(filter).unwrap();
    for more in ["1e400", r#"{"a": [-1e400]}"#, r#""\ud800""#, r#"{"\ud800": 1}"#, &deep] {
        let extra = format!(r#"{{"brand": "protected", "more": {more}}}"#);
        let doc = DocInput { id: 1, title: "Mug".into(), extra, ..DocInput::default() };
        assert!(!scope.matches_doc(&doc), "{more}");
        let e = engine.upsert(vec![doc]).unwrap_err();
        assert!(e.to_string().contains("extra fields of a document cannot be read"), "{e}");
    }
    let more = r#"{"a": [1e300, -5, 18446744073709551615, true, null, "\u00e9\n", {"b": []}]}"#;
    let extra = format!(r#"{{"brand": "x", "more": {more}}}"#);
    engine.upsert(vec![DocInput { id: 1, extra, ..DocInput::default() }]).unwrap();
}

/// An index without filters takes it. A part of a document leaves out what it does not name, so the rest has to
/// be read first.
#[test]
fn an_update_never_loses_fields_that_cannot_be_read() {
    let dir = TempDir::new("unreadable-part");
    let schema: IndexSchema =
        serde_json::from_value(json!({"fields": {"title": "title", "more": "keep"}})).unwrap();
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let extra = r#"{"more": 1e400}"#.to_owned();
    let doc = DocInput { id: 1, title: "Mug".into(), extra, ..DocInput::default() };
    engine.upsert(vec![doc.clone()]).unwrap();
    let part = engine.mapper().parse_patches(br#"[{"id": 1, "title": "Cup"}]"#).unwrap();
    let e = engine.update(&part).unwrap_err();
    assert!(e.to_string().contains("send the whole document"), "{e}");
    let kept = engine.get_doc(1).unwrap().unwrap();
    assert_eq!((kept.title, kept.extra), (doc.title, doc.extra));
}

/// As floats, which JSON readers make of whole numbers above 64 bits, these are all the same.
#[test]
fn a_sync_for_a_number_that_no_float_has_deletes_nothing() {
    let dir = TempDir::new("beyond");
    let schema = settings(r#"{"n": "number"}"#);
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let doc = br#"[{"id": 1, "title": "x", "n": 9223372036854775808}]"#;
    engine.upsert(engine.mapper().parse_docs(doc).unwrap()).unwrap();
    for place in ["in memory", "in a segment"] {
        let filter = |n: &str| {
            let read = crate::read_json(format!(r#"{{"n": {n}}}"#).as_bytes());
            read.map_err(|e| e.to_string()).and_then(|filter| engine.mapper().read_filter(filter))
        };
        for wrong in [
            "9223372036854775809",
            "-9223372036854775809",
            "[1, 9223372036854775809]",
            "9223372036854775000.0",
            r#"{"min": "9223372036854776000.0"}"#,
            r#"{"min": 9223372036854776000.0}"#,
            r#"{"min": "9.223372036854776e18"}"#,
            r#"{"min": 9.223372036854776e18}"#,
            r#"{"min": "9223372036854776000"}"#,
            r#"{"min": 18446744073709551616}"#,
            r#"{"min": "1e300"}"#,
        ] {
            let why = filter(wrong).unwrap_err();
            assert!(why.contains("has more digits"), "{wrong}: {why}");
        }
        let sync = engine.sync_begin(filter("9223372036854775808").unwrap()).unwrap();
        engine.sync_put(&sync, engine.mapper().parse_docs(doc).unwrap()).unwrap();
        assert_eq!(engine.sync_commit(&sync, false).unwrap().deleted, 0, "{place}");
        engine.flush_l0(1).unwrap();
    }
    for wrong in ["18446744073709551617", "18446744073709552000.0", "\"18446744073709552000.0\""] {
        let docs = format!(r#"[{{"id": 1, "n": {wrong}}}]"#);
        let why = engine.mapper().parse_docs(docs.as_bytes()).unwrap_err();
        assert!(why.contains("has more digits"), "{why}");
    }
}

/// In a text field the digits count, and those of a large float are not the ones that were sent.
#[test]
fn a_large_number_with_a_point_is_no_text_of_another() {
    let schema = serde_json::from_str(r#"{"fields": {"sku": "filter"}}"#).unwrap();
    let mapper = DocMapper::new(&schema);
    for (sku, is_right) in [
        ("18446744073709551615", true),
        ("9007199254740992.0", true),
        ("12.50", true),
        ("18446744073709551616", false),
        ("18446744073709552000.0", false),
        ("1.8446744073709552e19", false),
        ("\"18446744073709551616\"", true),
    ] {
        let json = crate::read_json(format!(r#"{{"sku": {sku}}}"#).as_bytes()).unwrap();
        assert_eq!(mapper.read_filter(json).is_ok(), is_right, "{sku}");
        let docs = mapper.parse_docs(format!(r#"[{{"id": 1, "sku": {sku}}}]"#).as_bytes());
        assert_eq!(docs.is_ok(), is_right, "{sku}: {docs:?}");
    }
}

/// A field that is only stored takes any float, and comes out with it.
#[test]
fn a_field_that_is_only_stored_takes_large_floats() {
    let schema = serde_json::from_str(r#"{"fields": {"mass": "keep", "n": "number"}}"#).unwrap();
    let mapper = DocMapper::new(&schema);
    for mass in ["1e300", "1.8446744073709552e19", "18446744073709551616", "6.02214076e23"] {
        let docs = format!(r#"[{{"id": 1, "mass": {mass}}}]"#);
        let doc = mapper.parse_docs(docs.as_bytes()).unwrap().remove(0);
        let stored: Value = serde_json::from_str(&doc.extra).unwrap();
        assert_eq!(stored["mass"].as_f64(), mass.parse().ok(), "{mass}");
    }
}

/// A program that uses the Rust library makes its documents without the reader of JSON.
#[test]
fn a_document_that_a_program_made_is_refused_when_a_number_would_change() {
    let dir = TempDir::new("made");
    let schema =
        serde_json::from_str(r#"{"fields": {"title": "title", "n": "number", "at": "date"}}"#)
            .unwrap();
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let docs = |id, extra: &str| {
        vec![DocInput { id, title: "x".into(), extra: extra.into(), ..DocInput::default() }]
    };
    for wrong in [
        r#"{"n": 18446744073709551617}"#,
        r#"{"n": [1, 170141183460469231731687303715884105727]}"#,
        r#"{"at": 1704067199.999999999}"#,
        r#"{"n": 18446744073709552000.0}"#,
        r#"{"n": "18446744073709552000.0"}"#,
        r#"{"n": 1, "at": null, "n": 2}"#,
        r#"{"n": null, "n": 2}"#,
        r#"{"n": 1} x"#,
        r#"{"n": 1}{"n": 2}"#,
        r#"{"n": 1"#,
        r#"[{"n": 1}]"#,
    ] {
        let sync = engine.sync_begin(FilterSpec::default()).unwrap();
        for done in [
            engine.upsert(docs(1, wrong)).map(drop),
            engine.upsert_batch_live(docs(1, wrong)).map(drop),
            engine.ingest_segment_from_docs(&docs(1, wrong), 0).map(drop),
            engine.sync_put(&sync, docs(1, wrong)).map(drop),
        ] {
            let why = done.unwrap_err().to_string();
            assert!(
                why.contains("more digits") || why.contains("cannot be read"),
                "{wrong}: {why}"
            );
        }
        engine.sync_abort(&sync).unwrap();
        assert_eq!(engine.sizes().documents, 0, "{wrong}");
    }
    engine.upsert(docs(1, r#"{"n": 9223372036854775808, "at": 1704067199.9999} "#)).unwrap();
    for (filter, found) in [("2023-12-31", 1), ("2024-01-01", 0)] {
        for _ in ["in memory", "in a segment"] {
            let request = request(&engine, "x", &json!({ "at": filter }), "relevance");
            assert_eq!(engine.search(&request).unwrap().hits.len(), found);
            engine.flush_l0(1).unwrap();
        }
    }
}

/// The numbers around the limits of every kind of number, in all their spellings, and what each is
/// exactly, if a float is that.
fn around_the_limits() -> Vec<(String, Option<f64>)> {
    let mut out = Vec::new();
    for limit in [1u128 << 53, 1 << 63, 1 << 64, 1 << 127] {
        for whole in [limit - 1, limit, limit + 1] {
            let digits = whole.to_string();
            let float = whole as f64;
            let exact = format!("{float:.0}") == digits && whole < 1 << 64;
            let exact = exact.then_some(float);
            let exponent = format!("{}.{}e{}", &digits[..1], &digits[1..], digits.len() - 1);
            for text in [format!("{digits}.0"), format!("{digits}0e-1"), exponent, digits] {
                out.push((format!("-{text}"), exact.map(|float| -float)));
                out.push((text, exact));
            }
        }
    }
    out
}

/// Whether JSON makes a float of a number and gives it in fewer digits than it has, so that it is refused
/// although it is exact.
fn is_shortened(text: &str) -> bool {
    text.contains(['.', 'e']) && text.parse::<f64>().unwrap().abs() >= 2f64.powi(63)
}

/// However a number comes in, it is the one that was written, or refused.
#[test]
fn no_way_in_makes_another_number_of_one() {
    let dir = TempDir::new("limits");
    let schema = serde_json::from_str(r#"{"fields": {"title": "title", "n": "number"}}"#).unwrap();
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let mapper = engine.mapper();
    let numbers = around_the_limits();
    let mut floats: Vec<f64> = numbers.iter().filter_map(|(_, exact)| *exact).collect();
    floats.sort_by(f64::total_cmp);
    floats.dedup();
    let id_of =
        |float: f64| floats.iter().position(|f| f.to_bits() == float.to_bits()).unwrap() as u64;
    let filter = |value: &str| {
        let read = crate::read_json(format!(r#"{{"n":{value}}}"#).as_bytes());
        read.map_err(|e| e.to_string()).and_then(|filter| mapper.read_filter(filter))
    };
    let found = |filter: FilterSpec| -> Vec<u64> {
        let request = SearchRequest { filter, ..request(&engine, "*", &json!({}), "id") };
        engine.search(&request).unwrap().hits.iter().map(|hit| hit.id).collect()
    };
    let write = |way: &str, text: &str, id: u64| -> Result<(), String> {
        let sent = format!(r#"[{{"id":{id},"n":{text}}}]"#);
        let made = |n: &str| {
            vec![DocInput { id, extra: format!(r#"{{"n":{n}}}"#), ..DocInput::default() }]
        };
        let docs = match way {
            "JSON" => mapper.parse_docs(sent.as_bytes())?,
            "a text in JSON" => {
                mapper.parse_docs(sent.replace(text, &format!("\"{text}\"")).as_bytes())?
            }
            "a document of a program" => made(text),
            _ => made(&format!("\"{text}\"")),
        };
        engine.upsert(docs).map(drop).map_err(|e| e.to_string())
    };
    for way in ["JSON", "a text in JSON", "a document of a program", "a text of a program"] {
        for (text, exact) in &numbers {
            let id = exact.map_or(1_000, id_of);
            let done = write(way, text, id);
            let is_text = way.starts_with("a text");
            let is_refused = exact.is_none() || (!is_text && is_shortened(text));
            assert_eq!(done.is_err(), is_refused, "{way}: {text}: {done:?}");
        }
        for round in ["in memory", "in a segment"] {
            for (text, exact) in &numbers {
                for value in [text.clone(), format!("\"{text}\""), format!("[1,{text}]")] {
                    let ids = filter(&value).ok().map(found);
                    let exact = exact.filter(|_| value.starts_with('"') || !is_shortened(text));
                    assert_eq!(
                        ids,
                        exact.map(|float| vec![id_of(float)]),
                        "{way}, {round}: {value}"
                    );
                }
            }
            engine.flush_l0(1).unwrap();
        }
    }
}

/// What is finer than a millisecond is cut off in every way in, or the number is refused.
#[test]
fn no_way_in_moves_a_moment_over_midnight() {
    let dir = TempDir::new("midnight");
    let schema = serde_json::from_str(r#"{"fields": {"title": "title", "at": "date"}}"#).unwrap();
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let mapper = engine.mapper();
    let day = |id| {
        let found = |day: &str| {
            let filter = mapper.read_filter(json!({ "at": day })).unwrap();
            filter.matches_doc(&engine.get_doc(id).unwrap().unwrap())
        };
        (found("2023-12-31"), found("2024-01-01"))
    };
    let mut accepted = 0;
    for text in [
        "1704067199.999",
        "1704067199.9994",
        "1704067199.9995",
        "1704067199.9996",
        "1704067199.999999",
        "1704067199.9999999",
        "1704067199.999999999999",
        "1704067199999",
        "1704067199999.4",
        "1704067199999.5",
        "1704067199999.9999",
        "1704067199999.99999999",
        "1.7040671999995e9",
        "1.704067199999999999e9",
        "17040671999995e-4",
    ] {
        for (id, docs) in [
            (1, mapper.parse_docs(format!(r#"[{{"id":1,"at":{text}}}]"#).as_bytes())),
            (2, mapper.parse_docs(format!(r#"[{{"id":2,"at":"{text}"}}]"#).as_bytes())),
            (
                3,
                Ok(vec![DocInput {
                    id: 3,
                    extra: format!(r#"{{"at":{text}}}"#),
                    ..DocInput::default()
                }]),
            ),
        ] {
            let done = docs.map(|docs| engine.upsert(docs).map(drop));
            if matches!(done, Ok(Ok(()))) {
                accepted += 1;
                assert_eq!(day(id), (true, false), "{text}");
            } else {
                assert_ne!(id, 2, "a text keeps all its digits: {text}");
            }
        }
        for value in [text.to_owned(), format!("\"{text}\"")] {
            let Ok(filter) = crate::read_json(format!(r#"{{"at":{{"max":{value}}}}}"#).as_bytes())
            else {
                continue;
            };
            let filter = mapper.read_filter(filter).unwrap();
            let midnight = mapper.parse_docs(br#"[{"id":4,"at":"2024-01-01"}]"#).unwrap();
            assert!(!filter.matches_doc(&midnight[0]), "{value}");
        }
    }
    assert!(accepted > 30, "{accepted}");
}

/// The first block has numbers with three decimals, and the second one with four.
#[test]
fn numbers_from_blocks_with_other_decimals_are_counted_apart() {
    let dir = TempDir::new("decimals");
    let schema = serde_json::from_str(r#"{"fields": {"title": "title", "n": "number"}}"#).unwrap();
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let number = |id: u64| {
        if id < 128 {
            (281_474_976_710_600 + id) as f64 / 1000.0
        } else {
            281_474_976_710.668_1
        }
    };
    let docs: Vec<Value> =
        (0..256).map(|id| json!({ "id": id, "title": "x", "n": number(id) })).collect();
    engine.upsert(engine.mapper().docs_from_value(docs.into()).unwrap()).unwrap();
    let asked = json!({ "query": "*", "facets": [{ "field": "n", "limit": 1000 }] });
    let counts = || {
        let found = engine.search(&request_of(&engine, asked.clone())).unwrap();
        serde_json::to_value(found.counts).unwrap()
    };
    let in_memory = counts();
    assert_eq!(in_memory["n"]["values"].as_array().unwrap().len(), 129);
    engine.flush_l0(1).unwrap();
    assert_eq!(counts(), in_memory);
}

/// JSON gives a large float in fewer digits than it has, which would be refused when it is sent back.
#[test]
fn large_numbers_in_counts_can_be_sent_back() {
    let dir = TempDir::new("large_counts");
    let schema = serde_json::from_str(r#"{"fields": {"title": "title", "n": "number"}}"#).unwrap();
    let engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let numbers = [i64::MIN.into(), json!(-5), 7.into(), json!(1u64 << 63), json!(u64::MAX - 2047)];
    let docs = numbers.iter().zip(1..).map(|(n, id)| json!({ "id": id, "title": "x", "n": n }));
    let docs: Value = docs.collect();
    engine.upsert(engine.mapper().docs_from_value(docs).unwrap()).unwrap();
    for _ in ["in memory", "in a segment"] {
        let asked = json!({ "query": "*", "facets": ["n"] });
        let found = engine.search(&request_of(&engine, asked)).unwrap();
        let mut values: Vec<Value> = found.counts.unwrap()["n"]
            .values
            .iter()
            .flatten()
            .map(|value| value.value.clone())
            .collect();
        values.sort_by(|a, b| a.as_f64().unwrap().total_cmp(&b.as_f64().unwrap()));
        assert_eq!(values, numbers);
        for n in values {
            let filter = engine.mapper().read_filter(json!({ "n": n })).unwrap();
            let request = SearchRequest { filter, ..request_of(&engine, json!({ "query": "*" })) };
            assert_eq!(engine.search(&request).unwrap().total_hits, 1, "{n}");
        }
        engine.flush_l0(1).unwrap();
    }
}

/// Second 60 would be the first of the next minute, and of a year with five digits.
#[test]
fn a_leap_second_is_refused_in_every_zone() {
    let schema: IndexSchema =
        serde_json::from_str(r#"{"fields": {"title": "title", "at": "date"}}"#).unwrap();
    let mapper = DocMapper::new(&schema);
    for zone in ["", "Z", "+00:00", "-07:00"] {
        for (second, is_right) in [("59", true), ("59.999", true), ("60", false)] {
            for day in ["2016-12-31", "9999-12-30"] {
                let at = format!("{day}T23:59:{second}{zone}");
                assert_eq!(mapper.read_filter(json!({ "at": at })).is_ok(), is_right, "{at}");
            }
        }
    }
}

#[test]
fn the_number_of_own_fields_stays_in_the_stats() {
    let dir = TempDir::new("stats");
    let engine = products(&dir.at("index"), 100);
    let fields = || engine.meta().own_fields;
    engine.flush_l0(1).unwrap();
    assert_eq!(fields(), 5);
    write(&engine, 100..200);
    engine.flush_l0(1).unwrap();
    assert_eq!(fields(), 5, "with two segments");
    engine.delete_batch_live(&[1]).unwrap();
    engine.compact(1).unwrap();
    engine.delete_batch_live(&[2]).unwrap();
    assert_eq!(fields(), 5, "with a deleted document");
}

/// The document is wrong, so the index still has all of its source.
#[test]
fn a_refused_write_leaves_the_index_complete() {
    let dir = TempDir::new("complete");
    let root = dir.at("index");
    let engine = products(&root, 5);
    engine.mark_complete("table").unwrap();
    drop(engine);
    let engine = TalonEngine::open(&root).unwrap();
    let wrong = |id| DocInput { id, extra: r#"{"price": "cheap"}"#.into(), ..DocInput::default() };
    for count in [1, 100, 5_000] {
        engine.upsert_batch_live((0..count).map(wrong).collect()).unwrap_err();
        engine.upsert((0..count).map(wrong).collect()).unwrap_err();
        assert!(engine.is_complete("table"), "{count} documents");
    }
    drop(engine);
    let engine = TalonEngine::open(&root).unwrap();
    assert!(engine.is_complete("table"));
    assert_eq!(engine.sizes().documents, 5);
    write(&engine, 5..6);
    assert!(!engine.is_complete("table"));
}

/// Values of each kind as programs send them, in the JSON that has to come back.
const SENT: [&str; 66] = [
    r#""brand":"Acme""#,
    r#""brand":"a \"b\" \\ \n ü 🦀 \u0001""#,
    r#""brand":"\u007f/""#,
    r#""brand":"null""#,
    r#""brand":"true""#,
    r#""brand":true"#,
    r#""brand":false"#,
    r#""brand":7"#,
    r#""brand":"7""#,
    r#""brand":-0.5"#,
    r#""brand":18446744073709551615"#,
    r#""brand":null"#,
    r#""brand":"""#,
    r#""brand":" ""#,
    r#""brand":[]"#,
    r#""brand":[null]"#,
    r#""brand":["a"]"#,
    r#""brand":["a","b"]"#,
    r#""brand":["b","a"]"#,
    r#""brand":["a","a"]"#,
    r#""brand":["a",null,"b"]"#,
    r#""brand":["a","","b"]"#,
    r#""brand":["a,b","c]"]"#,
    r#""brand":[1,2]"#,
    r#""brand":[1,"2"]"#,
    r#""brand":[true,"x"]"#,
    r#""price":0"#,
    r#""price":-0.0"#,
    r#""price":7"#,
    r#""price":7.0"#,
    r#""price":"7""#,
    r#""price":"7.0""#,
    r#""price":"12.50""#,
    r#""price":" 12.5""#,
    r#""price":"+1""#,
    r#""price":12.5"#,
    r#""price":0.1"#,
    r#""price":1e-7"#,
    r#""price":5e-324"#,
    r#""price":-9007199254740991"#,
    r#""price":9007199254740992"#,
    r#""price":"9223372036854775808""#,
    r#""price":null"#,
    r#""price":"""#,
    r#""price":[1,2.5]"#,
    r#""price":[1.0,2.0]"#,
    r#""price":[1,2.0]"#,
    r#""price":[2,1]"#,
    r#""price":["1","2"]"#,
    r#""price":[3]"#,
    r#""at":"2026-03-01""#,
    r#""at":"2026-03-01T09:30:00Z""#,
    r#""at":"2026-03-01T09:30:00.120Z""#,
    r#""at":"2026-03-01T09:30:00.12Z""#,
    r#""at":"2026-03-01T09:30:00.123456Z""#,
    r#""at":"2026-03-01 09:30:00""#,
    r#""at":"2026-03-01 09:30:00+00""#,
    r#""at":"2026-03-01T09:30:00""#,
    r#""at":"2026-03-01T09:30:00+02:00""#,
    r#""at":"2026-03-01T09:30""#,
    r#""at":1772357400"#,
    r#""at":1772357400.5"#,
    r#""at":1772357400000"#,
    r#""at":["2026-03-01","2026-03-02"]"#,
    r#""at":"0000-00-00""#,
    r#""at":"0999-12-31T23:59:59.999Z""#,
];

/// Of an index with a field of each kind, between fields that are only kept.
fn open_sent(root: &Path) -> TalonEngine {
    let fields = r#"{"a": "keep", "at": "date", "brand": "filter", "none": "filter", "price": "number", "z": "keep"}"#;
    TalonEngine::create_empty(root, settings(fields)).unwrap()
}

/// Each of `SENT` alone, between others, and in documents that have a value in each field.
fn sent() -> Vec<String> {
    let mut docs = Vec::new();
    for value in SENT {
        docs.push(value.to_owned());
        docs.push(format!(r#""a":{{"x":[1,null]}},{value},"z":"é\"""#));
    }
    let of = |name: &str| {
        let name = format!("\"{name}\"");
        SENT.into_iter().filter(move |v| v.starts_with(&name)).cycle()
    };
    docs.extend(
        of("at").zip(of("brand")).zip(of("price")).take(200).map(|((a, b), p)| [a, b, p].join(",")),
    );
    docs.push(String::new());
    let with_id = |(id, rest): (usize, String)| {
        let comma = if rest.is_empty() { "" } else { "," };
        format!(r#"{{"id":{id},"title":"mug"{comma}{rest}}}"#)
    };
    docs.into_iter().enumerate().map(with_id).collect()
}

fn as_sent(engine: &TalonEngine, id: usize) -> String {
    let doc = engine.get_doc(id as u64).unwrap().unwrap();
    let mapped = crate::Mapped { mapper: std::sync::Arc::clone(engine.mapper()), inner: doc };
    serde_json::to_string(&mapped).unwrap()
}

#[test]
fn documents_come_back_exactly_as_they_were_sent() {
    let dir = TempDir::new("sent");
    let sent = sent();
    // In the characters that `serde_json` writes, which came back before, too.
    let wanted: Vec<String> = sent.iter().map(|doc| doc.replace(r"\u007f", "\u{7f}")).collect();
    let check = |engine: &TalonEngine, index: &str, what: &str| {
        for (id, wanted) in wanted.iter().enumerate() {
            assert_eq!(as_sent(engine, id), *wanted, "{what}");
        }
        let stored = crate::StoredDocs::open(&dir.at(index)).unwrap();
        let mut lines = Vec::new();
        stored.write_jsonl(&mut lines, |e| panic!("{what}: {e}")).unwrap();
        let mut lines: Vec<&str> = std::str::from_utf8(&lines).unwrap().lines().collect();
        lines.sort_by_key(|line| {
            line[6..].split([',', '}']).next().unwrap().parse::<u32>().unwrap()
        });
        assert_eq!(lines, wanted, "{what}");
    };
    let engine = open_sent(&dir.at("index"));
    for (nth, part) in sent.chunks(90).enumerate() {
        engine.upsert(engine.mapper().parse_docs(part.join("\n").as_bytes()).unwrap()).unwrap();
        check_part(&engine, &wanted[nth * 90..][..part.len()], nth * 90);
        engine.flush_l0(1 + nth % 2).unwrap();
    }
    check(&engine, "index", "several segments");
    engine.compact(2).unwrap();
    assert_eq!(engine.snap.load_full().segments.len(), 1);
    check(&engine, "index", "one segment");
    engine.delete_batch_live(&[0]).unwrap();
    engine.upsert(engine.mapper().parse_docs(sent[0].as_bytes()).unwrap()).unwrap();
    engine.compact(1).unwrap();
    check(&engine, "index", "merged again");
    let file = dir.at("sent.jsonl");
    std::fs::write(&file, sent.join("\n")).unwrap();
    let schema = engine.schema().clone();
    let (built, _) =
        TalonEngine::build_and_open_with_schema(&file, &dir.at("built"), schema, 2).unwrap();
    check(&built, "built", "built from a file");
}

fn check_part(engine: &TalonEngine, wanted: &[String], first: usize) {
    for (at, wanted) in wanted.iter().enumerate() {
        assert_eq!(as_sent(engine, first + at), *wanted, "in memory");
    }
}

/// What a program puts into `extra` by itself comes back as it is, however it is written.
#[test]
fn json_of_another_program_comes_back_as_it_was() {
    let dir = TempDir::new("odd_json");
    let engine = open_sent(&dir.at("index"));
    let extras = [
        "{}",
        r#" {"brand": "x"}"#,
        r#"{"price":1,"brand":"x"}"#,
        r#"{"brand":"\u0041"}"#,
        r#"{"\u0062rand":"x"}"#,
        r#"{"brand":"x","price":1.50}"#,
        r#"{"brand":"x","other":[ 1 ]}"#,
        r#"{"brand":["x" ,"y"],"price":2}"#,
        r#"{"a":1,"a":2,"brand":"x"}"#,
    ];
    let docs = extras.iter().zip(0..).map(|(extra, id)| DocInput {
        id,
        title: "mug".into(),
        extra: (*extra).into(),
        ..DocInput::default()
    });
    engine.upsert(docs.collect()).unwrap();
    for round in 0..3 {
        for (id, extra) in extras.iter().enumerate() {
            let doc = engine.get_doc(id as u64).unwrap().unwrap();
            assert_eq!(doc.extra, *extra, "round {round}");
        }
        engine.upsert(vec![DocInput { id: 100 + round, ..DocInput::default() }]).unwrap();
        engine.compact(1).unwrap();
    }
}

/// A Rust program can write the name of a field to keep twice into `extra`. The last one counts, so an update of
/// another field must not bring the first one back.
#[test]
fn of_two_equal_names_the_last_one_counts() {
    let dir = TempDir::new("equal_names");
    let schema = r#"{"fields": {"title": "title", "a": "keep"}}"#;
    let schema: IndexSchema = serde_json::from_str(schema).unwrap();
    let mut engine = TalonEngine::create_empty(&dir.at("index"), schema).unwrap();
    let extra = r#"{"a":1,"a":2}"#;
    let doc = DocInput { id: 1, title: "mug".into(), extra: extra.into(), ..DocInput::default() };
    engine.upsert(vec![doc]).unwrap();
    let check = |engine: &TalonEngine, title: &str, step: &str| {
        let wanted = json!({ "id": 1, "title": title, "a": 2 });
        let mapper = engine.mapper();
        let doc = engine.get_doc(1).unwrap().unwrap();
        assert_eq!(mapper.value_of(&doc, "a"), 2, "{step}");
        let read = Mapped { mapper: mapper.clone(), inner: &doc };
        assert_eq!(serde_json::to_value(read).unwrap(), wanted, "{step}");
        let request =
            SearchRequest { include_docs: true, ..request(engine, "*", &json!({}), "id") };
        let mut answer = Vec::new();
        crate::write_answer(&mut answer, &engine.search(&request).unwrap(), mapper);
        let answer: serde_json::Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(answer["hits"][0]["doc"], wanted, "{step}: {answer}");
    };
    check(&engine, "mug", "in memory");
    engine.flush_l0(1).unwrap();
    check(&engine, "mug", "flushed");
    let patch = engine.mapper().parse_patches(br#"[{"id":1,"title":"cup"}]"#).unwrap();
    assert_eq!(engine.update(&patch).unwrap().updated, 1);
    check(&engine, "cup", "updated");
    drop(engine);
    engine = TalonEngine::open(&dir.at("index")).unwrap();
    check(&engine, "cup", "opened again");
    engine.compact(1).unwrap();
    check(&engine, "cup", "merged");
}

/// Whatever way a document comes in, it is refused when an update could not read it again.
#[test]
fn a_document_has_as_many_levels_whatever_way_it_comes_in() {
    let dir = TempDir::new("levels");
    for (levels, price) in
        [1, 125, 126, 127, 128, 200].into_iter().flat_map(|n| [(n, "keep"), (n, "number")])
    {
        let schema =
            json!({"fields": {"id": "id", "title": "title", "price": price, "more": "keep"}});
        let schema: IndexSchema = serde_json::from_value(schema).unwrap();
        for (open, close) in [("[", "]"), ("{\"a\":", "}")] {
            // The brackets in a text are no levels.
            let more = format!("{}\"[[\\\"{{\"{}", open.repeat(levels), close.repeat(levels));
            let line = format!(r#"{{"id":1,"title":"mug","more":{more}}}"#);
            let at = dir.at(&format!("{levels}{}{price}", open.len()));
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(at.join("docs.jsonl"), &line).unwrap();
            let engine = TalonEngine::create_empty(&at.join("index"), schema.clone()).unwrap();
            let mapper = std::sync::Arc::clone(engine.mapper());
            let made = DocInput {
                id: 1,
                title: "mug".into(),
                extra: format!(r#"{{"more":{more}}}"#),
                ..DocInput::default()
            };
            let (file, path) = (at.join("docs.jsonl"), at.join("built"));
            let built = TalonEngine::build_and_open_with_schema(&file, &path, schema.clone(), 1);
            let read = mapper.parse_docs(line.as_bytes());
            let ways = [
                built.map(drop).map_err(|e| e.to_string()),
                read.and_then(|docs| engine.upsert(docs).map(drop).map_err(|e| e.to_string())),
                engine.upsert(vec![made]).map(drop).map_err(|e| e.to_string()),
            ];
            for (way, done) in ways.into_iter().enumerate() {
                // Nobody looks at what a Rust program makes for an index without filters.
                if way == 2 && price == "keep" {
                    continue;
                }
                let what = format!("{levels} of {open}, {way}, {price}");
                assert_eq!(done.is_ok(), levels <= 126, "{what}: {:?}", done.err());
            }
            if levels <= 126 {
                let patch = mapper.parse_patches(br#"[{"id":1,"title":"cup"}]"#).unwrap();
                assert_eq!(engine.update(&patch).unwrap().updated, 1);
            }
        }
    }
}

/// Every pair of fields that a list can have, beside every ID and a customer: each field is all that its words say,
/// whether its value comes as a text, a number, a list or none, and by whatever way the document comes in.
#[test]
fn a_field_is_all_that_its_words_say() {
    let ids = ["id", "id title", "id code", "text_id", "text_id title", "text_id code"];
    let mut all = vec!["keep", "html", "title html", "code html"];
    let (groups, kinds) = (["title", "code", "text"], ["filter", "number", "date"]);
    all.extend(groups.into_iter().chain(kinds));
    let both: Vec<String> =
        groups.iter().flat_map(|group| kinds.map(|kind| format!("{group} {kind}"))).collect();
    all.extend(both.iter().map(String::as_str));
    let pairs: Vec<_> = all.iter().flat_map(|a| all.iter().map(move |b| (*a, *b))).collect();
    let dir = TempDir::new("words");
    std::thread::scope(|scope| {
        for (part, pairs) in pairs.chunks(pairs.len().div_ceil(8)).enumerate() {
            let dir = dir.at(&part.to_string());
            scope.spawn(move || {
                for (at, (a, b)) in pairs.iter().enumerate() {
                    check_words(&dir, [ids[(part + at) % ids.len()], a, b]);
                    std::fs::remove_dir_all(&dir).unwrap();
                }
            });
        }
    });
}

fn check_words(dir: &Path, [id_words, a_words, b_words]: [&str; 3]) {
    // So that they are dates too.
    const FIRST: usize = 1_700_000_000;
    let schema = json!({
        "fields": { "id": id_words, "shop": "customer", "a": a_words, "b": b_words }
    });
    let what = schema.to_string();
    let schema: IndexSchema = serde_json::from_value(schema).unwrap();
    let text = |n: usize| json!(n.to_string());
    // Two documents of customer 7 and one of customer 8 for each way in.
    let docs = |way: usize| {
        let id = |n: usize| FIRST + way * 10 + n;
        let (a, b) = (|n: usize| id(n) + 1_000, |n: usize| id(n) + 2_000);
        [
            json!({ "id": text(id(1)), "shop": "7", "a": text(a(1)), "b": b(1) }),
            json!({ "id": id(2), "shop": 7, "a": a(2), "b": [text(b(2))] }),
            json!({ "id": id(3), "shop": 8, "a": null, "b": text(b(3)) }),
        ]
    };
    let lines = |docs: &[Value]| docs.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
    std::fs::create_dir_all(dir).unwrap();
    let file = dir.join("docs.jsonl");
    std::fs::write(&file, lines(&docs(0))).unwrap();
    let path = dir.join("index");
    let built = TalonEngine::build_and_open_with_schema(&file, &path, schema, 1);
    let mut engine = built.unwrap().0;
    let mapper = std::sync::Arc::clone(engine.mapper());
    engine.upsert(mapper.parse_docs(&serde_json::to_vec(&docs(1)).unwrap()).unwrap()).unwrap();
    engine.upsert(mapper.parse_docs(lines(&docs(2)).as_bytes()).unwrap()).unwrap();
    engine.upsert(mapper.docs_from_value(docs(3).to_vec().into()).unwrap()).unwrap();
    // The texts of a table.
    let rows = docs(4).map(|mut doc| {
        for (_, value) in doc.as_object_mut().unwrap() {
            let first = value.get(0).unwrap_or(value).clone();
            *value = if first.is_number() { first.to_string().into() } else { first };
        }
        doc
    });
    let read = rows.iter().map(|row| {
        let row = row.as_object().unwrap();
        mapper
            .read_text_row(row.keys().map(String::as_str), row.values().map(Value::as_str))
            .unwrap()
    });
    engine.upsert(read.collect()).unwrap();
    // First of another customer with other values, and then changed.
    let before = docs(5).map(|mut doc| {
        let other = json!({ "shop": 9, "a": FIRST + 9_000, "b": FIRST + 9_001 });
        doc.as_object_mut().unwrap().extend(other.as_object().unwrap().clone());
        doc
    });
    engine.upsert(mapper.docs_from_value(before.to_vec().into()).unwrap()).unwrap();
    let patches = mapper.parse_patches(&serde_json::to_vec(&docs(5)).unwrap()).unwrap();
    engine.update(&patches).unwrap();
    // None of the others was sent, so the sync is over before it deletes them.
    let token = engine.sync_begin(mapper.read_filter(json!({ "shop": 8 })).unwrap()).unwrap();
    let sync = |n: usize| mapper.docs_from_value(docs(6)[n].clone()).unwrap();
    engine.sync_put(&token, sync(2)).unwrap();
    assert!(engine.sync_put(&token, sync(0)).is_err(), "{what}");
    engine.sync_abort(&token).unwrap();

    let mut all: Vec<Value> = [0, 1, 2, 3, 5].into_iter().flat_map(docs).collect();
    all.extend(rows);
    all.push(docs(6)[2].clone());
    let id = |doc: &Value| mapper.parse_id(&doc["id"]).unwrap().0;
    let is_customer =
        |doc: &Value, shop: u64| [json!(shop), text(shop as usize)].contains(&doc["shop"]);
    let words = |field: &str| match field {
        "id" => id_words,
        "a" => a_words,
        _ => b_words,
    };
    let has = |field: &str, any: &[&str]| words(field).split(' ').any(|word| any.contains(&word));
    let find = |engine: &TalonEngine, asked: Value| {
        let mut request = json!({ "limit": 100, "query": "*" });
        request.as_object_mut().unwrap().extend(asked.as_object().unwrap().clone());
        let found = engine.search(&request_of(engine, request)).unwrap();
        found.hits.iter().map(|hit| hit.id).collect::<Vec<u64>>()
    };
    for stage in 0..3 {
        match stage {
            0 => {}
            1 => drop(engine.flush_l0(1).unwrap()),
            _ => {
                engine.compact(1).unwrap();
                drop(engine);
                engine = TalonEngine::open(&path).unwrap();
            }
        }
        let same = |mut found: Vec<u64>, wanted: &dyn Fn(&Value) -> bool, asked: &str| {
            let mut wanted: Vec<u64> = all.iter().filter(|doc| wanted(doc)).map(id).collect();
            found.sort_unstable();
            wanted.sort_unstable();
            assert_eq!(found, wanted, "{what}, {stage}: {asked}");
        };
        for shop in [0, 7, 8, 9] {
            let found = find(&engine, json!({ "filter": { "shop": shop } }));
            same(found, &|doc| is_customer(doc, shop), "the customer");
        }
        for doc in &all {
            let stored = engine.get_doc(id(doc)).unwrap().unwrap();
            let mapped = Mapped { mapper: std::sync::Arc::clone(&mapper), inner: stored };
            let mut wanted = doc.clone();
            let number = doc["id"].as_u64().or_else(|| doc["id"].as_str()?.parse().ok()).unwrap();
            wanted["id"] =
                if mapper.has_string_ids() { text(number as usize) } else { json!(number) };
            assert_eq!(serde_json::to_value(mapped).unwrap(), wanted, "{what}, {stage}");
            for field in ["id", "a", "b"] {
                let value = doc[field].get(0).unwrap_or(&doc[field]);
                let word = value.to_string().replace('"', "");
                let is_searched = has(field, &["title", "code", "text", "html"]);
                if !value.is_null() {
                    let asked = json!({ "query": word, "filter": { "shop": doc["shop"] } });
                    let wanted = |own: &Value| is_searched && id(own) == id(doc);
                    same(find(&engine, asked), &wanted, &format!("the word of {field}"));
                }
                if field == "id" {
                    let is = |own: &Value| id(own) == id(doc);
                    let asked = json!({ "filter": { field: value } });
                    same(find(&engine, asked), &is, &format!("the value of {field}"));
                    let range = mapper.read_filter(json!({ field: { "min": word, "max": word } }));
                    assert!(range.is_err(), "{what}: range on {field}");
                } else if !has(field, &["filter", "number", "date"]) {
                    let asked = mapper.read_filter(json!({ field: value }));
                    assert!(asked.is_err(), "{what}: {field}");
                } else if !value.is_null() {
                    let is = |own: &Value| id(own) == id(doc);
                    let asked = json!({ "filter": { field: word } });
                    same(find(&engine, asked), &is, &format!("the value of {field}"));
                    if !has(field, &["filter"]) {
                        let range = json!({ "filter": { field: { "min": word, "max": word } } });
                        same(find(&engine, range), &is, &format!("a range of {field}"));
                    }
                }
            }
        }
        for field in
            ["a", "b"].into_iter().filter(|field| has(field, &["filter", "number", "date"]))
        {
            let asked = json!({ "filter": { field: { "exists": false } } });
            same(find(&engine, asked), &|doc| doc[field].is_null(), &format!("no {field}"));
            let number = |own: &u64| {
                let doc = all.iter().find(|doc| id(doc) == *own).unwrap();
                let value = doc[field].get(0).unwrap_or(&doc[field]);
                value.to_string().replace('"', "").parse::<u64>().unwrap_or(0)
            };
            let found = find(&engine, json!({ "sort": [format!("-{field}"), "id"] }));
            assert_eq!(found.len(), all.len());
            assert!(found.is_sorted_by(|a, b| number(a) >= number(b)), "{what}: order of {field}");
        }
    }
}
