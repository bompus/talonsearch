//! Says why a search found nothing.

use crate::analyzer::lowercase;
use crate::doc::{FieldMask, FieldWeights, NoHits, QueryKind, SearchRequest, WordCount};
use crate::schema::IndexSchema;
use rustc_hash::FxHashSet;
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
    let ask = |query: QueryKind| SearchRequest {
        query: query.with_marks(false),
        filter: req.filter.clone(),
        field_weights: req.field_weights,
        need_exact_total: true,
        enable_proximity_boost: false,
        limit: 1,
        ..SearchRequest::default()
    };
    let documents = count(ask(QueryKind::MatchAll))?;
    let (field_mask, words) = one_by_one(&req.query);
    let mut seen = FxHashSet::default();
    let words: Vec<WordCount> = words
        .into_iter()
        .filter(|(word, _)| seen.insert(lowercase(word)))
        .take(MAX_WORDS)
        .map(|(word, query)| Ok(WordCount { word, documents: count(ask(query))? }))
        .collect::<io::Result<_>>()?;
    let without_excluded = (!req.exclude_terms.is_empty() && documents > 0)
        .then(|| count(ask(req.query.clone())))
        .transpose()?;

    let weights = req.field_weights.map(FieldWeights::sanitized);
    let f = &schema.fields;
    let fields: Vec<String> = [
        ("title", &f.title, weights.map(|w| w.title)),
        ("code", &f.code, weights.map(|w| w.code)),
        ("body", &f.body, weights.map(|w| w.body)),
    ]
    .into_iter()
    .zip(0..)
    .filter(|((_, _, weight), place)| field_mask.has(*place) && weight.is_none_or(|w| w > 0.0))
    .flat_map(
        |((name, sources, _), _)| {
            if sources.is_empty() {
                vec![name.to_owned()]
            } else {
                sources.0.clone()
            }
        },
    )
    .collect();

    // A field can be stored under its own name and be part of a text that is searched.
    let in_text = |name: &String| [&f.title, &f.code, &f.body].iter().any(|s| s.0.contains(name));
    let not_searched = schema.stored.iter().filter(|name| !in_text(name)).cloned().collect();

    let missing: Vec<String> =
        words.iter().filter(|w| w.documents == 0).map(|w| format!("`{}`", w.word)).collect();
    // One word is enough where any will do.
    let any = matches!(
        req.query,
        QueryKind::Terms { require_all: false, .. }
            | QueryKind::InfixTerms { require_all: false, .. }
    );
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
    } else if !missing.is_empty() && (!any || missing.len() == words.len()) {
        format!("no document{allowed} has {} in {}", missing.join(" or "), fields.join(", "))
    } else if matches!(req.query, QueryKind::Phrase { .. }) {
        format!("no document{allowed} has the words of the phrase next to each other in this order")
    } else {
        format!("no document{allowed} has all the words together")
    };
    Ok(NoHits { reason, documents, words, without_excluded, fields, not_searched })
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
        QueryKind::Phrase { terms, field_mask, .. } => {
            let one = |term: &String| QueryKind::Phrase {
                terms: vec![term.clone()],
                slop: 0,
                field_mask: *field_mask,
                highlight: false,
            };
            (*field_mask, terms.iter().map(|t| (t.clone(), one(t))).collect())
        }
        QueryKind::Prefix { prefix, field_mask, .. } => {
            (*field_mask, vec![(format!("{prefix}*"), query.clone())])
        }
        QueryKind::Infix { needle, field_mask, .. } => {
            (*field_mask, vec![(format!("*{needle}*"), query.clone())])
        }
        QueryKind::InfixTerms { needles, field_mask, .. } => {
            let part = |needle: &String| {
                let one = QueryKind::Infix {
                    needle: needle.clone(),
                    field_mask: *field_mask,
                    highlight: false,
                };
                (format!("*{needle}*"), one)
            };
            (*field_mask, needles.iter().map(part).collect())
        }
        QueryKind::Fuzzy { term, max_dist, field_mask, .. } => {
            (*field_mask, vec![(format!("{term}~{max_dist}"), query.clone())])
        }
        QueryKind::MatchAll => (FieldMask::All, Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use crate::parser::parse_query;
    use crate::{
        FieldWeights, IndexSchema, Mapped, ParsedSearchRequest, SearchRequest, TalonEngine,
    };
    use serde_json::{json, Value};

    #[test]
    fn a_search_without_hits_says_why() {
        let dir = std::env::temp_dir().join(format!("talon_no_hits_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema = json!({
            "fields": { "title": "name", "body": ["about", "use"], "tenant_id": "account" },
            "stored": ["price", "use"],
            "synonyms": [["lantern", "lamp"]],
        });
        let schema: IndexSchema = serde_json::from_value(schema).unwrap();
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        let ask = |q: &str, filter: Value, explain: bool| -> Value {
            let mut asked = json!({ "q": q, "filter": filter, "explain": explain });
            engine.mapper().rewrite_search(&mut asked).unwrap();
            let asked: ParsedSearchRequest = serde_json::from_value(asked).unwrap();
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
                    "reason": "no document that the filter allows has `hiking` in name, code, about, use",
                    "documents": 2,
                    "words": [
                        { "word": "mug", "documents": 2 },
                        { "word": "hiking", "documents": 0 },
                    ],
                    "without_excluded": 0,
                    "fields": ["name", "code", "about", "use"],
                    "not_searched": ["price"],
                })
            );
            // A word that only another customer has is one that nobody has.
            let secret = ask("secret", one.clone(), true);
            assert_eq!(secret["words"], json!([{ "word": "secret", "documents": 0 }]));
            assert_eq!(secret["documents"], 2);
            for (q, reason) in [
                (
                    "hiking camping",
                    "no document has `hiking` or `camping` in name, code, about, use",
                ),
                ("@name coffee", "no document has `coffee` in name"),
                (
                    "\"mug red\"",
                    "no document has the words of the phrase next to each other in this order",
                ),
                ("red AND blue", "no document has all the words together"),
                ("*ed* *lue*", "no document has all the words together"),
                ("mug hiking -red -blue", "every document that matches has an excluded word"),
                ("* -mug -lamp", "every document that matches has an excluded word"),
                ("hik*", "no document has `hik*` in name, code, about, use"),
                ("*iki*", "no document has `*iki*` in name, code, about, use"),
                ("hiking~1", "no document has `hiking~1` in name, code, about, use"),
                ("?!", "the search has no word to look for"),
                ("\"\" -tea", "the search has no word to look for"),
                ("\"lantern\"", "no document has `lantern` in name, code, about, use"),
            ] {
                assert_eq!(ask(q, json!({}), true)["reason"], reason, "{q}");
            }
            let absent = ["absent"; 16].iter().zip(0..).map(|(w, n)| format!("{w}{n}"));
            let absent = absent.collect::<Vec<_>>().join(" ");
            let many = ask(&format!("{absent} mug -red -blue"), json!({}), true);
            assert_eq!(many["reason"], "every document that matches has an excluded word");
            let weightless = SearchRequest {
                field_weights: Some(FieldWeights { title: 0.0, code: 1.0, body: 1.0 }),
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
