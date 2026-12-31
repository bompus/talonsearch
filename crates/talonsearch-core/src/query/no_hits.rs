//! Says why a search found nothing.

use crate::analyzer::lowercase;
use crate::combined::{in_fields, text_of, Lists};
use crate::doc::{FieldMask, FieldWeights, NoHits, QueryKind, SearchRequest, WordCount};
use crate::fields::Group;
use crate::keyed::KeyedSet;
use crate::schema::IndexSchema;
use std::io;

/// Only the first words of a search are counted on their own.
const MAX_WORDS: usize = 16;

/// `count` says how many documents a search finds. Every search here has the filter of `req`, so
/// that the answer says nothing about documents which the caller may not see.
pub(super) fn explain(
    schema: &IndexSchema,
    req: &SearchRequest,
    count: impl Fn(SearchRequest) -> io::Result<u64>,
) -> io::Result<NoHits> {
    // To mark matches takes the stored documents, and nobody sees them here.
    let ask = |mut query: QueryKind| {
        query.set_highlight(false);
        SearchRequest {
            query,
            filter: req.filter.clone(),
            field_weights: req.field_weights,
            need_exact_total: true,
            enable_proximity_boost: false,
            limit: 1,
            ..SearchRequest::default()
        }
    };
    let documents = count(ask(QueryKind::MatchAll))?;
    let (field_mask, words) = one_by_one(&req.query);
    let mut seen = KeyedSet::default();
    let words: Vec<WordCount> = words
        .into_iter()
        .filter(|(word, _)| seen.insert(lowercase(word)))
        .take(MAX_WORDS)
        .map(|(word, query)| Ok(WordCount { word, documents: count(ask(query))? }))
        .collect::<io::Result<_>>()?;
    let (wanted, has_none) = without_none(&req.query);
    let excludes = has_none || !req.exclude_terms.is_empty();
    let without_excluded = (excludes && documents > 0).then(|| count(ask(wanted))).transpose()?;

    let mut weights = req.field_weights.map(FieldWeights::sanitized);
    let fields: Vec<String> = Group::ALL
        .into_iter()
        .zip(0..)
        .filter(|(_, place)| field_mask.has(*place))
        .filter(|(group, _)| weights.as_mut().is_none_or(|w| *group.weight(w) > 0.0))
        .flat_map(|(group, _)| schema.fields.group(group))
        .map(|(name, _)| name.to_owned())
        .collect();
    let not_searched = schema
        .fields
        .iter()
        .filter(|(_, role)| {
            role.group.is_none() && !role.is_id && !role.is_customer && !role.is_private
        })
        .map(|(name, _)| name.to_owned())
        .collect();

    let missing: Vec<&str> =
        words.iter().filter(|w| w.documents == 0).map(|w| w.word.as_str()).collect();
    let is_missing = |word: &str| missing.contains(&word);
    let to_blame: Vec<String> =
        to_blame(&req.query, &is_missing).iter().map(|w| format!("`{w}`")).collect();
    let allowed = if req.filter.is_empty() { "" } else { " that the filter allows" };
    let reason = if documents == 0 && req.filter.is_empty() {
        "the index has no documents".to_owned()
    } else if documents == 0 {
        "the filter allows no document".to_owned()
    } else if without_excluded.is_some_and(|n| n > 0) {
        format!("every document{allowed} that matches has an excluded word")
    } else if words.is_empty() {
        "the search has no word to look for".to_owned()
    } else if fields.is_empty() {
        "every field to search in has weight 0".to_owned()
    } else if !to_blame.is_empty() {
        format!("no document{allowed} has {} in {}", to_blame.join(" or "), fields.join(", "))
    } else if matches!(req.query, QueryKind::Phrase { .. }) {
        format!("no document{allowed} has the words of the phrase next to each other in this order")
    } else if matches!(req.query, QueryKind::Combined { .. }) {
        format!("no document{allowed} has all the parts together")
    } else {
        format!("no document{allowed} has all the words together")
    };
    Ok(NoHits { reason, documents, words, without_excluded, fields, not_searched })
}

/// The search without its exclusions at any depth, and whether it has some.
fn without_none(query: &QueryKind) -> (QueryKind, bool) {
    let QueryKind::Combined { all, any, none, prefer, .. } = query else {
        return (query.clone(), false);
    };
    let mut found = !none.is_empty();
    let mut each = |list: &[QueryKind]| -> Vec<QueryKind> {
        let of = list.iter().map(without_none);
        of.map(|(query, has_none)| {
            found |= has_none;
            query
        })
        .collect()
    };
    let (all, any) = (each(all), each(any));
    if all.is_empty() && any.is_empty() {
        return (QueryKind::MatchAll, found);
    }
    // What only raises a document can have any exclusion.
    let query = Lists { all, any, prefer: prefer.clone(), none: Vec::new() }.into_query(false);
    (query, found)
}

/// The words or patterns without which `query` finds nothing, of those that no document has.
fn to_blame(query: &QueryKind, is_missing: &impl Fn(&str) -> bool) -> Vec<String> {
    if let QueryKind::Combined { all, any, .. } = query {
        let of = |part: &QueryKind| match part {
            QueryKind::Combined { .. } => to_blame(part, is_missing),
            _ => blame_words(part, words_of_part(part), is_missing),
        };
        let mut parts: Vec<Vec<String>> = all.iter().map(of).collect();
        let any: Vec<Vec<String>> = any.iter().map(of).collect();
        // One of these is enough, so all must be missing.
        if any.iter().all(|missing| !missing.is_empty()) {
            parts.extend(any);
        }
        let mut seen = KeyedSet::default();
        return parts.into_iter().flatten().filter(|w| seen.insert(w.clone())).collect();
    }
    blame_words(query, one_by_one(query).1, is_missing)
}

fn blame_words(
    part: &QueryKind,
    words: Vec<(String, QueryKind)>,
    is_missing: &impl Fn(&str) -> bool,
) -> Vec<String> {
    let any = matches!(
        part,
        QueryKind::Terms { require_all: false, .. }
            | QueryKind::InfixTerms { require_all: false, .. }
    );
    let count = words.len();
    let missing: Vec<String> =
        words.into_iter().map(|(word, _)| word).filter(|w| is_missing(w)).collect();
    if any && missing.len() < count {
        return Vec::new();
    }
    missing
}

/// What is counted of a part of a combined search. Each says its fields, which can differ.
fn words_of_part(part: &QueryKind) -> Vec<(String, QueryKind)> {
    // The words of a phrase mean little on their own.
    if let QueryKind::Phrase { .. } = part {
        return vec![(text_of(part), part.clone())];
    }
    let words = one_by_one(part).1.into_iter();
    words.map(|(word, query)| (in_fields(part.field_mask(), &word), query)).collect()
}

/// The parts of a combined search that are not left out.
pub(super) fn parts_of<'a>(query: &'a QueryKind, out: &mut Vec<&'a QueryKind>) {
    if let QueryKind::Combined { all, any, prefer, .. } = query {
        all.iter().chain(any).chain(prefer).for_each(|q| parts_of(q, out));
    } else {
        out.push(query);
    }
}

/// The fields that `query` searches in, and its words, each as a search of its own.
fn one_by_one(query: &QueryKind) -> (FieldMask, Vec<(String, QueryKind)>) {
    match query {
        QueryKind::Terms { terms, field_mask, .. } => {
            let one = |term: &String| QueryKind::Terms {
                terms: vec![term.clone()],
                require_all: false,
                field_mask: *field_mask,
                highlight: false,
            };
            (*field_mask, terms.iter().map(|t| (t.clone(), one(t))).collect())
        }
        // Also as a phrase, because a phrase does not find synonyms.
        QueryKind::Phrase { terms, open_start, open_end, field_mask, .. } => {
            let one = |(i, term): (usize, &String)| {
                let open_start = *open_start && i == 0;
                let open_end = *open_end && i + 1 == terms.len();
                let [start, end] = [open_start, open_end].map(|open| if open { "*" } else { "" });
                let one = QueryKind::Phrase {
                    terms: vec![term.clone()],
                    slop: 0,
                    cjk_cont: Vec::new(),
                    open_start,
                    open_end,
                    field_mask: *field_mask,
                    highlight: false,
                };
                (format!("{start}{term}{end}"), one)
            };
            (*field_mask, terms.iter().enumerate().map(one).collect())
        }
        QueryKind::Prefix { prefix, field_mask, .. } => {
            (*field_mask, vec![(format!("{prefix}*"), query.clone())])
        }
        QueryKind::Infix { needle, field_mask, .. } => {
            (*field_mask, vec![(format!("*{needle}*"), query.clone())])
        }
        QueryKind::InfixTerms { needles, field_mask, .. } => {
            let part = |needle: &String| {
                let lower = lowercase(needle);
                if !lower.is_empty() && lower.len() < 2 {
                    let one = QueryKind::InfixTerms {
                        needles: vec![needle.clone()],
                        require_all: true,
                        field_mask: *field_mask,
                        highlight: false,
                    };
                    // Keep `=needle` distinct from both plain `Terms` (`needle`, which expands
                    // synonyms) and single-needle `Infix` (`*needle*`, which rejects 1-byte needles).
                    (format!("={needle}"), one)
                } else {
                    let one = QueryKind::Infix {
                        needle: needle.clone(),
                        field_mask: *field_mask,
                        highlight: false,
                    };
                    (format!("*{needle}*"), one)
                }
            };
            (*field_mask, needles.iter().map(part).collect())
        }
        QueryKind::Fuzzy { term, max_dist, field_mask, .. } => {
            (*field_mask, vec![(format!("{term}~{max_dist}"), query.clone())])
        }
        QueryKind::Combined { .. } => {
            let mut parts = Vec::new();
            parts_of(query, &mut parts);
            let fields = parts.first().map_or(FieldMask::All, |q| q.field_mask());
            let same = parts.iter().all(|q| q.field_mask() == fields);
            let words = parts.into_iter().flat_map(words_of_part);
            (if same { fields } else { FieldMask::All }, words.collect())
        }
        QueryKind::MatchAll => (FieldMask::All, Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use crate::parser::parse_query;
    use crate::{FieldWeights, IndexSchema, Mapped, SearchBody, SearchRequest, TalonEngine};
    use serde_json::{json, Value};

    #[test]
    fn a_search_without_hits_says_why() {
        let dir = std::env::temp_dir().join(format!("talon_no_hits_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema = json!({
            "fields": {
                "id": "id", "name": "title", "about": "text", "use": "text", "account": "customer", "price": "keep",
            },
            "synonyms": [["lantern", "lamp"]],
        });
        let schema: IndexSchema = serde_json::from_value(schema).unwrap();
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        let ask = |q: &str, filter: Value, explain: bool| -> Value {
            let asked = json!({ "q": q, "filter": filter, "explain": explain });
            let asked: SearchBody = serde_json::from_value(asked).unwrap();
            let inner =
                engine.search(&asked.into_search_request(engine.mapper()).unwrap()).unwrap();
            let mapper = std::sync::Arc::clone(engine.mapper());
            serde_json::to_value(Mapped { mapper, inner }).unwrap()["no_hits"].take()
        };
        assert_eq!(ask("mug", json!({}), true)["reason"], "the index has no documents");
        let docs = json!([
            { "id": 1, "name": "red mug", "about": "hot coffee", "account": 1, "price": 5 },
            { "id": 2, "name": "blue mug", "use": "tea", "account": 1 },
            { "id": 3, "name": "secret lamp", "account": 2 },
        ]);
        engine
            .upsert_batch_live(engine.mapper().parse_docs(docs.to_string().as_bytes()).unwrap())
            .unwrap();
        for flush in [false, true] {
            if flush {
                engine.flush_l0(1).unwrap();
            }
            let one = json!({ "account": 1 });
            assert_eq!(
                ask("mug AND hiking -tea", one.clone(), true),
                json!({
                    "reason": "no document that the filter allows has `hiking` in name, about, use",
                    "documents": 2,
                    "words": [
                        { "word": "mug", "documents": 2 },
                        { "word": "hiking", "documents": 0 },
                    ],
                    "without_excluded": 0,
                    "fields": ["name", "about", "use"],
                    "not_searched": ["price"],
                })
            );
            // A word that only another customer has is one that nobody has.
            let secret = ask("secret", one.clone(), true);
            assert_eq!(secret["words"], json!([{ "word": "secret", "documents": 0 }]));
            assert_eq!(secret["documents"], 2);
            for (q, reason) in [
                ("hiking camping", "no document has `hiking` or `camping` in name, about, use"),
                ("@name coffee", "no document has `coffee` in name"),
                (
                    "\"mug red\"",
                    "no document has the words of the phrase next to each other in this order",
                ),
                ("red AND blue", "no document has all the words together"),
                ("*ed* *lue*", "no document has all the words together"),
                ("mug hiking -red -blue", "every document that matches has an excluded word"),
                ("* -mug -lamp", "every document that matches has an excluded word"),
                ("hik*", "no document has `hik*` in name, about, use"),
                ("*iki*", "no document has `*iki*` in name, about, use"),
                ("hiking~1", "no document has `hiking~1` in name, about, use"),
                ("?!", "the search has no word to look for"),
                ("\"\"", "the search has no word to look for"),
                ("\"lantern\"", "no document has `lantern` in name, about, use"),
            ] {
                assert_eq!(ask(q, json!({}), true)["reason"], reason, "{q}");
            }
            let part = |kind: &str, key: &str, value: Value| json!({ "kind": kind, key: value });
            let terms = |words: Value| part("terms", "terms", words);
            for (query, reason, without) in [
                (
                    json!({ "all": [terms(json!(["mug"])), part("phrase", "terms", json!(["red", "tea"]))] }),
                    "no document has `\"red tea\"` in name, about, use",
                    Value::Null,
                ),
                (
                    json!({ "all": [part("phrase", "terms", json!(["red", "mug"])), part("prefix", "prefix", json!("te"))] }),
                    "no document has all the parts together",
                    Value::Null,
                ),
                (
                    json!({ "any": [terms(json!(["hiking", "tent"])), part("infix", "needle", json!("zz"))] }),
                    "no document has `hiking` or `tent` or `*zz*` in name, about, use",
                    Value::Null,
                ),
                (
                    json!({ "all": [{ "kind": "terms", "terms": ["coffee"], "field_mask": "title" }, terms(json!(["mug"]))] }),
                    "no document has `@title coffee` in name, about, use",
                    Value::Null,
                ),
                (
                    json!({ "all": [part("prefix", "prefix", json!("mu"))], "none": [part("prefix", "prefix", json!("m"))] }),
                    "every document that matches has an excluded word",
                    json!(2),
                ),
            ] {
                let mut query = query;
                query["kind"] = json!("combined");
                let query = serde_json::from_value(query).unwrap();
                let asked = SearchRequest { query, explain: true, ..SearchRequest::default() };
                asked.check_size().unwrap();
                let why = serde_json::to_value(engine.search(&asked).unwrap().no_hits).unwrap();
                assert_eq!(why["reason"], reason, "{asked:?}");
                assert_eq!(why["without_excluded"], without, "{asked:?}");
            }
            let absent = ["absent"; 16].iter().zip(0..).map(|(w, n)| format!("{w}{n}"));
            let absent = absent.collect::<Vec<_>>().join(" ");
            let many = ask(&format!("{absent} mug -red -blue"), json!({}), true);
            assert_eq!(many["reason"], "every document that matches has an excluded word");
            let weightless = SearchRequest {
                field_weights: Some(FieldWeights {
                    title: 0.0,
                    code: 1.0,
                    body: 1.0,
                    heading: 1.0,
                }),
                explain: true,
                ..parse_query("@title mug", 5)
            };
            let why = engine.search(&weightless).unwrap().no_hits.unwrap();
            assert_eq!(why.reason, "every field to search in has weight 0");
            let none = ask("mug", json!({ "account": 9 }), true);
            assert_eq!(none["reason"], "the filter allows no document");
            assert_eq!(ask("mug", json!({}), true), Value::Null);
            assert_eq!(ask("hiking", json!({}), false), Value::Null);
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
