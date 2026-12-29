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

#[test]
fn filtered_near_words_are_found_past_256_skipped_documents() {
    let mut all: Vec<DocInput> = (0..600u64)
        .map(|i| {
            let (category, body) = if i == 599 {
                ("memo", "attendance")
            } else if i % 2 == 0 {
                ("form", "attendance")
            } else {
                ("memo", "other")
            };
            DocInput {
                id: i + 1,
                category: category.into(),
                body: body.into(),
                ..DocInput::default()
            }
        })
        .collect();
    // Ensure ids are in order and test across memory, mixed, and flushed segments.
    all.sort_by_key(|d| d.id);
    each("past_256", &IndexSchema::default(), &all, |engine, place| {
        let filter = FilterSpec { category: Some("memo".into()), ..FilterSpec::default() };
        let req = SearchRequest { filter, ..forgiving("atendance") };
        assert_eq!(
            found(engine, &req),
            (vec![600], named("atendance", &["attendance"])),
            "{place}"
        );
    });
}

#[test]
fn apart_and_joined_respect_exclusions_and_already_typed_words() {
    let mut texts = vec!["pay by credit card"; 10];
    texts.extend(["credit alone", "my notebook", "note and book"]);
    each("exclude_space", &IndexSchema::default(), &docs(&texts), |engine, place| {
        assert_eq!(found(engine, &forgiving("creditcard -card")), (vec![], vec![]), "{place}");
        assert_eq!(found(engine, &forgiving("note book -notebook")), (vec![13], vec![]), "{place}");
        let (_, words) = found(engine, &forgiving("note book notebook"));
        assert!(words.is_empty(), "{place}: {words:?}");
    });
}

#[test]
fn joined_word_in_another_tenant_does_not_disable_proximity_boost() {
    let all = vec![
        DocInput { id: 1, tenant_id: 1, body: "note book".into(), ..DocInput::default() },
        DocInput {
            id: 2,
            tenant_id: 1,
            body: "note a b c d e f g h book".into(),
            ..DocInput::default()
        },
        DocInput { id: 3, tenant_id: 2, body: "notebook".into(), ..DocInput::default() },
    ];
    each("joined_tenant", &IndexSchema::default(), &all, |engine, place| {
        let base = SearchRequest {
            filter: FilterSpec { tenant_id: Some(1), ..FilterSpec::default() },
            explain: true,
            ..forgiving("note book")
        };
        let with_typos = engine.search(&base).unwrap();
        let plain = engine.search(&SearchRequest { allow_typos: false, ..base }).unwrap();
        assert_eq!(with_typos.hits.len(), 2, "{place}");
        assert!(
            with_typos.hits[0].explanation.as_ref().unwrap().proximity_or_phrase_boost > 0.0,
            "{place}"
        );
        let scores = |r: &crate::SearchResponse| {
            r.hits.iter().map(|h| (h.id, h.score.to_bits())).collect::<Vec<_>>()
        };
        assert_eq!(scores(&with_typos), scores(&plain), "{place}");
        assert!(with_typos.similar_words.is_empty(), "{place}");
    });
}

#[test]
fn single_field_queries_do_not_split_or_join_from_other_fields() {
    let mut all: Vec<DocInput> = (1..=10)
        .map(|id| DocInput {
            id,
            title: "payment".into(),
            body: "pay by credit card".into(),
            ..DocInput::default()
        })
        .collect();
    all.push(DocInput {
        id: 11,
        title: "credit union".into(),
        body: "info".into(),
        ..DocInput::default()
    });
    all.push(DocInput {
        id: 12,
        title: "other".into(),
        body: "notebook".into(),
        ..DocInput::default()
    });
    each("field_space", &IndexSchema::default(), &all, |engine, place| {
        assert_eq!(found(engine, &forgiving("@title creditcard")), (vec![], vec![]), "{place}");
        assert_eq!(found(engine, &forgiving("@title note book")), (vec![], vec![]), "{place}");
    });
}

#[test]
fn explain_uses_scaled_near_word_idfs() {
    let texts = ["house", "house", "house", "house", "horse", "attendance policy", "policy"];
    let check_explain = |resp: &crate::SearchResponse, label: &str| {
        assert!(!resp.hits.is_empty(), "{label}");
        for hit in &resp.hits {
            let exp = hit.explanation.as_ref().expect("explanation");
            let sum: f32 = exp.terms.iter().map(|t| t.score).sum();
            assert!(
                exp.base_score <= exp.total_score + 1e-4,
                "{label} hit {}: base {} > total {}",
                hit.id,
                exp.base_score,
                exp.total_score
            );
            assert!(
                (sum - exp.base_score).abs() < 1e-3,
                "{label} hit {}: sum {sum} != base {}",
                hit.id,
                exp.base_score
            );
            assert!(
                (exp.base_score + exp.proximity_or_phrase_boost - exp.total_score).abs() < 1e-3,
                "{label} hit {}: total mismatch {:?}",
                hit.id,
                exp
            );
        }
    };
    each("explain", &IndexSchema::default(), &docs(&texts), |engine, place| {
        for q in ["horse", "atendance policy"] {
            let req = SearchRequest { explain: true, ..forgiving(q) };
            check_explain(&engine.search(&req).unwrap(), &format!("{place} {q}"));
        }
    });
    let dir = TempDir::of("near", "explain_many", false);
    let a = TalonEngine::create_empty(&dir.0.join("a"), IndexSchema::default()).unwrap();
    let b = TalonEngine::create_empty(&dir.0.join("b"), IndexSchema::default()).unwrap();
    a.upsert_batch_live(docs(&texts[..4])).unwrap();
    b.upsert_batch_live(docs(&texts[4..])).unwrap();
    a.flush_l0(1).unwrap();
    b.flush_l0(1).unwrap();
    let many = crate::SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
    for q in ["horse", "atendance policy"] {
        let req = SearchRequest { explain: true, ..forgiving(q) };
        check_explain(&many.search(&req).unwrap(), &format!("many {q}"));
    }
}

#[test]
fn explain_preserves_apart_and_joined_typos() {
    let mut texts = vec!["pay by credit card"; 10];
    texts.push("my notebook");
    each("explain_space", &IndexSchema::default(), &docs(&texts), |engine, place| {
        for q in ["creditcard", "note book"] {
            let bare = forgiving(q);
            let wrapped = SearchRequest {
                query: crate::QueryKind::Combined {
                    all: vec![bare.query.clone()],
                    any: Vec::new(),
                    none: Vec::new(),
                    prefer: Vec::new(),
                    highlight: false,
                },
                ..bare.clone()
            };
            let plain_res = found(engine, &bare);
            assert!(!plain_res.0.is_empty() && !plain_res.1.is_empty(), "{place} {q}");
            for (kind, base) in [("bare", bare), ("wrapped", wrapped)] {
                let req = SearchRequest { explain: true, ..base };
                let resp = engine.search(&req).unwrap();
                let ids: Vec<u64> = resp.hits.iter().map(|h| h.id).collect();
                let words: Vec<(String, Vec<String>)> = resp
                    .similar_words
                    .iter()
                    .map(|s| (s.word.clone(), s.similar.clone()))
                    .collect();
                assert_eq!((ids, words), plain_res, "{place} {kind} {q}");
                assert!(
                    resp.hits.iter().all(|h| h.explanation.is_some()),
                    "{place} {kind} {q} missing explanation"
                );
            }
        }
    });
}

#[test]
fn deleted_only_near_and_joined_words_are_not_named() {
    let all = docs(&["attendance policy", "my notebook", "unrelated chair"]);
    each("deleted_only", &IndexSchema::default(), &all, |engine, place| {
        assert_eq!(
            found(engine, &forgiving("atendance")),
            (vec![1], named("atendance", &["attendance"])),
            "{place}"
        );
        assert_eq!(
            found(engine, &forgiving("note book")),
            (vec![2], named("note book", &["notebook"])),
            "{place}"
        );
        engine.delete_live(1).unwrap();
        engine.delete_live(2).unwrap();
        assert_eq!(found(engine, &forgiving("atendance")), (vec![], vec![]), "{place}");
        assert_eq!(found(engine, &forgiving("note book")), (vec![], vec![]), "{place}");
    });
}

#[test]
fn filtered_apart_tries_later_splits_when_global_best_is_filtered_out() {
    let mut all: Vec<DocInput> = (1..=30)
        .map(|id| DocInput { id, tenant_id: 2, body: "not ebook".into(), ..DocInput::default() })
        .collect();
    all.extend((31..=40).map(|id| DocInput {
        id,
        tenant_id: 1,
        body: "note book".into(),
        ..DocInput::default()
    }));
    each("filtered_apart", &IndexSchema::default(), &all, |engine, place| {
        let req = SearchRequest {
            filter: FilterSpec { tenant_id: Some(1), ..FilterSpec::default() },
            ..forgiving("notebook")
        };
        let (mut ids, words) = found(engine, &req);
        ids.sort_unstable();
        assert_eq!(ids, (31..=40).collect::<Vec<_>>(), "{place}");
        assert_eq!(words, named("notebook", &["note book"]), "{place}");
    });
}

#[test]
fn common_unindexed_inflections_keep_exact_stem_hits_and_ranking() {
    let mut texts: Vec<String> = (0..30).map(|_| "notebook".to_owned()).collect();
    texts.extend((0..12).map(|_| "note books".to_owned()));
    texts.push("noteboks".to_owned());
    texts.extend((0..10).map(|_| "fire wall".to_owned()));
    texts.push("firewall".to_owned());
    texts.extend((0..10).map(|_| "fireball".to_owned()));
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let all = docs(&refs);
    each("unindexed_inflections", &IndexSchema::default(), &all, |engine, place| {
        let mut req = forgiving("notebooks");
        req.limit = 50;
        let (ids, words) = found(engine, &req);
        assert!(
            ids.len() == 31 && ids.iter().take(30).all(|&id| id <= 30) && ids[30] == 43,
            "{place}: exact-stem notebook docs must come before near word: {ids:?}"
        );
        assert_eq!(words, named("notebooks", &["noteboks"]), "{place}");

        let (fw_ids, fw_words) = found(engine, &forgiving("firewall"));
        assert_eq!(fw_ids.first(), Some(&54), "{place}: exact rare word must come first");
        assert_eq!(fw_words, named("firewall", &["fireball"]), "{place}");
    });
}
