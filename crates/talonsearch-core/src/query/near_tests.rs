//! Which documents and words a search with `allow_typos` finds, in memory and in segments.

use crate::parser::parse_query;
use crate::test_dir::TempDir;
use crate::{DocInput, FilterSpec, IndexSchema, SearchRequest, SimilarWords, TalonEngine};

/// Asks an index with `docs` in memory, one with them in segments, and one with half of them in each.
fn each(name: &str, schema: &IndexSchema, docs: &[DocInput], check: impl Fn(&TalonEngine, &str)) {
    for (place, flushed) in [("memory", 0), ("both", docs.len() / 2), ("segments", docs.len())] {
        let dir = TempDir::of("near", &format!("{name}_{place}"), false);
        let engine = TalonEngine::create_empty(&dir.0, schema.clone()).unwrap();
        engine.upsert_batch_live(docs[..flushed].to_vec()).unwrap();
        engine.flush_l0(1).unwrap();
        engine.upsert_batch_live(docs[flushed..].to_vec()).unwrap();
        check(&engine, place);
    }
}

/// Documents with these texts, and IDs from 1.
fn docs(texts: &[&str]) -> Vec<DocInput> {
    let doc =
        |(id, body): (u64, &&str)| DocInput { id, body: (*body).into(), ..DocInput::default() };
    (1..).zip(texts).map(doc).collect()
}

fn forgiving(query: &str) -> SearchRequest {
    SearchRequest { allow_typos: true, need_exact_total: true, ..parse_query(query, 100) }
}

/// The IDs that a search finds, best first, and the near words that it names.
fn found(engine: &TalonEngine, req: &SearchRequest) -> (Vec<u64>, Vec<(String, Vec<String>)>) {
    let answer = engine.search(req).unwrap();
    assert_eq!(answer.total_hits, answer.hits.len() as u64);
    let named = |s: SimilarWords| (s.word, s.similar);
    (
        answer.hits.iter().map(|h| h.id).collect(),
        answer.similar_words.into_iter().map(named).collect(),
    )
}

fn named(word: &str, similar: &[&str]) -> Vec<(String, Vec<String>)> {
    vec![(word.into(), similar.iter().map(|&s| s.into()).collect())]
}

#[test]
fn documents_with_the_word_as_typed_come_first() {
    let long = format!("horse {}", "and other things ".repeat(60));
    let texts = ["house", "house house house", "house", "house", &long, "chair"];
    each("first", &IndexSchema::default(), &docs(&texts), |engine, place| {
        let (ids, words) = found(engine, &forgiving("horse"));
        assert_eq!((ids[0], ids.len()), (5, 5), "{place}");
        assert_eq!(words, named("horse", &["house"]), "{place}");
        // Without the option, nothing else is found or named.
        let req = SearchRequest { allow_typos: false, ..forgiving("horse") };
        assert_eq!(found(engine, &req), (vec![5], vec![]), "{place}");
    });
}

/// `house` is in too few documents more than `horse`, and `chair` is no near word.
#[test]
fn a_word_about_as_common_as_the_typed_one_is_not_near() {
    let texts = ["house", "house", "horse", "chair"];
    each("common", &IndexSchema::default(), &docs(&texts), |engine, place| {
        assert_eq!(found(engine, &forgiving("horse")), (vec![3], vec![]), "{place}");
    });
}

#[test]
fn near_words_are_named_as_the_allowed_documents_write_them() {
    let mut all = docs(&["creme brulee", "Crème Brûlée", "coffee", "BRULEE"]);
    for (doc, tenant) in all.iter_mut().zip([1, 2, 3, 4]) {
        doc.tenant_id = tenant;
    }
    each("names", &IndexSchema::default(), &all, |engine, place| {
        let ask = |tenant| {
            let filter = FilterSpec { tenant_id: Some(tenant), ..FilterSpec::default() };
            found(engine, &SearchRequest { filter, ..forgiving("Brulle") })
        };
        assert_eq!(ask(1), (vec![1], named("brulle", &["brulee"])), "{place}");
        assert_eq!(ask(2), (vec![2], named("brulle", &["brûlée"])), "{place}");
        // This one learns nothing about the words of others.
        assert_eq!(ask(3), (vec![], vec![]), "{place}");
    });
}

/// Each near word is shown with its accents, also beside documents that have hardly any, and to an owner only
/// as its own documents write it.
#[test]
fn near_words_keep_their_accents_and_owners_beside_long_documents() {
    let plain = "and other things ".repeat(300);
    let accents = "et été déjà là où ".repeat(300);
    for (name, long) in [("plain", &plain), ("accents", &accents)] {
        let texts =
            ["Café", "Brulée", "Brûle", "Brulee", "sofa"].map(|word| format!("{word} {long}"));
        let mut all = docs(&texts.each_ref().map(String::as_str));
        for (doc, tenant) in all.iter_mut().zip([1, 1, 2, 3, 4]) {
            doc.tenant_id = tenant;
        }
        each(&format!("long_{name}"), &IndexSchema::default(), &all, |engine, place| {
            let ask = |tenant_id| {
                let filter = FilterSpec { tenant_id, ..FilterSpec::default() };
                found(engine, &SearchRequest { filter, ..forgiving("cafq | brulle") }).1
            };
            let names = |cafe: &str, brule: &str| {
                [named("cafq", &[cafe]), named("brulle", &[brule])].concat()
            };
            assert_eq!(ask(None), names("café", "brulée"), "{name} {place}");
            // `brule` is nearer and has the same stem, but only the other one has it.
            assert_eq!(ask(Some(1)), names("café", "brulée"), "{name} {place}");
            assert_eq!(ask(Some(2)), named("brulle", &["brûle"]), "{name} {place}");
            // That others write the word with accents shows nowhere.
            assert_eq!(ask(Some(3)), named("brulle", &["brulee"]), "{name} {place}");
            assert_eq!(ask(Some(4)), vec![], "{name} {place}");
        });
    }
}

/// No accent makes the search read a document here, but the form that is nearest is only in one of another
/// owner.
#[test]
fn a_form_without_accents_is_not_shown_to_an_owner_who_has_another() {
    let mut all = docs(&["he walks", "she was walking"]);
    all[1].tenant_id = 1;
    each("forms", &IndexSchema::default(), &all, |engine, place| {
        for (tenant_id, id, form) in
            [(None, None, "walks"), (Some(0), Some(1), "walks"), (Some(1), Some(2), "walking")]
        {
            let filter = FilterSpec { tenant_id, ..FilterSpec::default() };
            let (ids, names) = found(engine, &SearchRequest { filter, ..forgiving("walkz") });
            assert_eq!(names, named("walkz", &[form]), "{place}");
            assert!(id.is_none_or(|id| ids == [id]), "{place}");
        }
    });
}

#[test]
fn words_run_together_or_apart_are_found() {
    let mut texts = vec!["pay by credit card"; 10];
    texts.extend(["the card and the credit", "my notebook"]);
    each("apart", &IndexSchema::default(), &docs(&texts), |engine, place| {
        let (ids, words) = found(engine, &forgiving("creditcard"));
        assert!((1..=10).all(|id| ids.contains(&id)), "{place}: {ids:?}");
        assert_eq!(words, named("creditcard", &["credit card"]), "{place}");
        let as_one = (vec![12], named("note book", &["notebook"]));
        assert_eq!(found(engine, &forgiving("Note book")), as_one, "{place}");
        assert!(found(engine, &forgiving("\"note book\"")).0.is_empty(), "{place}");
    });
}

#[test]
fn only_plain_words_find_near_ones() {
    let texts = ["attendance policy", "attendance rules", "vacation", "holiday"];
    let schema = IndexSchema {
        synonyms: vec![vec!["vacatoin".into(), "holiday".into()]].into(),
        ..IndexSchema::default()
    };
    each("plain", &schema, &docs(&texts), |engine, place| {
        let ask = |query| found(engine, &forgiving(query));
        assert_eq!(ask("atendance").1, named("atendance", &["attendance"]), "{place}");
        for query in ["\"atendance policy\"", "atendanc*", "*tendence*"] {
            assert_eq!(ask(query), (vec![], vec![]), "{place}: {query}");
        }
        // What a search leaves out is not found by way of a near word, and stays as typed.
        assert_eq!(ask("atendance -attendance"), (vec![], vec![]), "{place}");
        assert_eq!(ask("policy -atendance"), (vec![1], vec![]), "{place}");
        // The owner of the index knows a word that has synonyms.
        assert_eq!(ask("vacatoin"), (vec![4], vec![]), "{place}");
    });
}

#[test]
fn near_words_are_looked_for_for_the_first_ten() {
    let words = [
        "attendance",
        "balance",
        "calendar",
        "department",
        "employee",
        "furniture",
        "gardening",
        "hospital",
        "insurance",
        "keyboard",
        "language",
        "mechanic",
    ];
    let typed = words.map(|w| w.replacen(&w[2..3], "x", 1)).join(" ");
    each("many", &IndexSchema::default(), &docs(&words), |engine, place| {
        let (mut ids, named) = found(engine, &forgiving(&typed));
        let named: Vec<_> = named.iter().map(|(_, similar)| similar[0].as_str()).collect();
        assert_eq!(named, words[..10], "{place}");
        ids.sort_unstable();
        assert!(ids.into_iter().eq(1..=10), "{place}");
    });
}
