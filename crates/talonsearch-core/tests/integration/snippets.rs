//! The marks in snippets and titles, for every kind of search, in memory and in segments.

use std::collections::HashSet;
use talonsearch_core::analyzer::{lowercase, words, Analyzer};
use talonsearch_core::{
    DocInput, FieldMask, FieldWeights, IndexSchema, Mapped, ParsedSearchRequest, QueryKind,
    SearchHit, SearchRequest, SeveralIndexes, StemmerMode, TalonEngine,
};

use crate::dir;
use dir::TempDir;

fn temp_dir(name: &str) -> TempDir {
    TempDir::of("snip", name, false)
}

fn doc(id: u64, title: &str, code: &str, body: &str) -> DocInput {
    let [title, code, body] = [title, code, body].map(str::to_owned);
    DocInput { id, title, code, body, ..DocInput::default() }
}

fn search(engine: &TalonEngine, query: &str) -> Vec<SearchHit> {
    search_with(engine, query, ParsedSearchRequest::default())
}

fn search_with(engine: &TalonEngine, query: &str, req: ParsedSearchRequest) -> Vec<SearchHit> {
    let req = ParsedSearchRequest { query: query.to_owned(), highlight: true, ..req };
    engine.search(&req.into_search_request(engine.mapper()).unwrap()).unwrap().hits
}

#[test]
fn a_hit_has_its_title_and_a_piece_of_its_body_with_marks() {
    let dir = temp_dir("shape");
    let schema = IndexSchema {
        synonyms: vec![vec!["vacation".into(), "holiday".into()]].into(),
        ..IndexSchema::default()
    };
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = vec![
        doc(
            1,
            "Parental leave",
            "HR-7",
            "Leaving early? Ask first. Paid parental leave is 12 weeks.",
        ),
        doc(2, "Travel", "HR-8", "Book early."),
        doc(3, "Holiday calendar", "", ""),
        doc(4, "", "", "The leaves of the café are for a vacation in 東京都の公園で."),
    ];
    engine.upsert_batch_live(docs).unwrap();
    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let shown = |query: &str, id: u64| {
            let hits = search(&engine, query);
            let hit = hits.into_iter().find(|h| h.id == id).unwrap_or_else(|| panic!("{query}"));
            (hit.highlighted_title.unwrap_or_default(), hit.snippet.unwrap_or_default())
        };
        for (query, id, title, snippet) in [
            (
                "leave",
                1,
                "Parental <mark>leave</mark>",
                "<mark>Leaving</mark> early? Ask first. Paid parental <mark>leave</mark> is 12 weeks.",
            ),
            (
                "\"parental leave\"",
                1,
                "<mark>Parental leave</mark>",
                "Leaving early? Ask first. Paid <mark>parental leave</mark> is 12 weeks.",
            ),
            (
                "\"paid leave\"~2",
                1,
                "Parental leave",
                "Leaving early? Ask first. <mark>Paid parental leave</mark> is 12 weeks.",
            ),
            // The marks stand where the search looked.
            (
                "@title leave",
                1,
                "Parental <mark>leave</mark>",
                "Leaving early? Ask first. Paid parental leave is 12 weeks.",
            ),
            (
                "@body \"parental leave\"",
                1,
                "Parental leave",
                "Leaving early? Ask first. Paid <mark>parental leave</mark> is 12 weeks.",
            ),
            // Without a match in the body it is shown from its start, or else the code.
            ("travel", 2, "<mark>Travel</mark>", "Book early."),
            ("tra*", 2, "<mark>Travel</mark>", "Book early."),
            ("*rave*", 2, "<mark>Travel</mark>", "Book early."),
            ("travek~1", 2, "<mark>Travel</mark>", "Book early."),
            ("8", 2, "Travel", "HR-<mark>8</mark>"),
            ("vacation", 3, "<mark>Holiday</mark> calendar", ""),
            (
                "holiday",
                4,
                "",
                "The leaves of the café are for a <mark>vacation</mark> in 東京都の公園で.",
            ),
            // Only the letters searched for, where words are not written apart.
            (
                "*公園*",
                4,
                "",
                "The leaves of the café are for a vacation in 東京都の<mark>公園</mark>で.",
            ),
            (
                "東京*",
                4,
                "",
                "The leaves of the café are for a vacation in <mark>東京</mark>都の公園で.",
            ),
        ] {
            assert_eq!(shown(query, id), (title.into(), snippet.into()), "{query}, {flush}");
        }
        // What a document does not have is left out, also with a caller's own names.
        let fields = search(&engine, "vacation").remove(0);
        assert_eq!((fields.id, fields.snippet), (3, None));
    }
    let forgiving = ParsedSearchRequest { allow_typos: true, ..ParsedSearchRequest::default() };
    let hits = search_with(&engine, "parentel", forgiving);
    assert_eq!(hits[0].highlighted_title.as_deref(), Some("<mark>Parental</mark> leave"));
}

#[test]
fn a_caller_with_own_names_gets_the_title_under_the_same_name() {
    let dir = temp_dir("names");
    let schema = serde_json::json!({
        "fields": { "name": "title", "description": "text", "tags": "text" },
    });
    let engine =
        TalonEngine::create_empty(&dir.0, serde_json::from_value(schema).unwrap()).unwrap();
    let docs = br#"[{ "id": 1, "name": "Camping mug", "description": "Holds soup", "tags": "mug, camping" }]"#;
    engine.upsert_batch_live(engine.mapper().parse_docs(docs).unwrap()).unwrap();
    let req = ParsedSearchRequest {
        query: "camping".into(),
        highlight: true,
        ..ParsedSearchRequest::default()
    };
    let inner = engine.search(&req.into_search_request(engine.mapper()).unwrap()).unwrap();
    let json =
        serde_json::to_value(Mapped { mapper: std::sync::Arc::clone(engine.mapper()), inner })
            .unwrap();
    assert_eq!(json["hits"][0]["highlighted_title"], "<mark>Camping</mark> mug");
    assert_eq!(json["hits"][0]["snippet"], "Holds soup\nmug, <mark>camping</mark>");
}

/// Numbers that look random and are the same in every run.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
        (self.0 >> 33) as usize % n
    }

    fn text(&mut self, words: usize) -> String {
        const WORDS: [&str; 28] = [
            "leave",
            "leaves",
            "Policy",
            "policies",
            "overtime",
            "nurse",
            "Nurses",
            "paid",
            "naïve",
            "e\u{301}te\u{301}",
            "École",
            "ecole",
            "E\u{301}cole",
            "Müller",
            "Mueller",
            "Mu\u{308}llers",
            "हिन्दी",
            "co\u{ad}op",
            "İstanbul",
            "STRASSE",
            "24.5",
            "e-mail",
            "don't",
            "東京都",
            "公園",
            "🙂",
            "a",
            "handbook",
        ];
        const BETWEEN: [&str; 8] = [" ", " ", " ", " ", ". ", ", ", "\n", " – "];
        let mut text = String::new();
        for _ in 0..self.below(words) {
            text += WORDS[self.below(WORDS.len())];
            text += BETWEEN[self.below(BETWEEN.len())];
        }
        text.trim().to_owned()
    }
}

/// The text without its marks, which must be in pairs, apart from each other, and not empty.
fn unmarked(marked: &str) -> String {
    let mut plain = String::new();
    for (i, part) in marked.split("<mark>").enumerate() {
        if i == 0 {
            plain += part;
            continue;
        }
        let (inside, behind) = part.split_once("</mark>").expect(marked);
        assert!(!inside.is_empty() && !behind.contains("</mark>"), "{marked}");
        plain = plain + inside + behind;
    }
    plain
}

#[test]
fn random_searches_mark_pieces_of_the_texts_they_find() {
    let dir = temp_dir("random");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let mut dice = Dice(7);
    let docs: Vec<DocInput> =
        (1..=300).map(|id| doc(id, &dice.text(9), &dice.text(3), &dice.text(150))).collect();
    engine.upsert_batch_live(docs[..150].to_vec()).unwrap();
    engine.flush_l0(1).unwrap();
    engine.upsert_batch_live(docs[150..].to_vec()).unwrap();
    let queries = [
        "leave",
        "policy nurse",
        "paid AND overtime",
        "nurse -naïve",
        "@title leave | handbook",
        "@body policy",
        "@code paid",
        "\"paid leave\"",
        "\"nurse policy\"~3",
        "\"leave policy\"~1",
        "\"24 5\"",
        "pol*",
        "東*",
        "*urs*",
        "*eav* *oli*",
        "*京*",
        "*トム*|*園*",
        "leavx~1",
        "~policie",
        "istanbul",
        "i̇stanbul",
        "straße | strasse",
        "é",
        "ÉCOLE",
        "e\u{301}c*",
        "*çol*",
        "\"école müller\"",
        "हिन्दी",
    ];
    let mut before: Vec<Vec<(u64, String, String)>> = Vec::new();
    for merged in [false, true] {
        if merged {
            engine.compact(1).unwrap();
        }
        for (at, query) in queries.iter().enumerate() {
            let max = 24 + at * 13;
            let asked = ParsedSearchRequest {
                snippet_chars: Some(max),
                limit: 400,
                include_docs: at % 2 == 0,
                ..ParsedSearchRequest::default()
            };
            let mut shown = Vec::new();
            for hit in search_with(&engine, query, asked) {
                let doc = &docs[hit.id as usize - 1];
                let title = hit.highlighted_title.unwrap_or_default();
                let snippet = hit.snippet.unwrap_or_default();
                assert_eq!(unmarked(&title), doc.title, "{query}");
                let plain = unmarked(&snippet);
                let piece = plain.strip_prefix("...").unwrap_or(&plain);
                let piece = piece.strip_suffix("...").unwrap_or(piece);
                assert!(piece.chars().count() <= max, "{query}: {snippet}");
                // Between two characters of 東京都, too.
                let parts = |c: char| c.is_whitespace() || c >= '\u{3000}';
                let whole = [&doc.body, &doc.code].into_iter().any(|from| {
                    from.match_indices(piece).any(|(at, _)| {
                        from[..at].chars().next_back().is_none_or(parts)
                            && from[at + piece.len()..].chars().next().is_none_or(parts)
                    })
                });
                assert!(whole, "{query}: {snippet:?} of {doc:?}");
                let marks = [&title, &snippet].map(|text| text.contains("<mark>"));
                assert!(marks.contains(&true), "{query}: {title:?}, {snippet:?}");
                assert!(!query.starts_with("@title") || marks == [true, false], "{query}");
                assert!(!query.starts_with("@body") || marks == [false, true], "{query}");
                shown.push((hit.id, title, snippet));
            }
            shown.sort();
            if merged {
                assert_eq!(shown, before[at], "{query}");
            } else {
                before.push(shown);
            }
        }
        if !merged {
            let found = before.iter().filter(|hits| hits.len() > 10).count();
            assert!(found > 15, "{found}");
        }
    }
}

type Fits<'a> = Box<dyn Fn(&str) -> bool + 'a>;

/// `text` with a mark around every word that `fits`, worked out one word at a time.
fn with_marks(text: &str, fits: impl Fn(&str) -> bool) -> String {
    let (mut out, mut at) = (String::new(), 0);
    for word in words(text).filter(|word| fits(word)) {
        let start = word.as_ptr().addr() - text.as_ptr().addr();
        out = out + &text[at..start] + "<mark>" + word + "</mark>";
        at = start + word.len();
    }
    out + &text[at..]
}

#[test]
fn every_word_that_matches_is_marked_whole_however_its_accents_are_written() {
    for language in [StemmerMode::English, StemmerMode::German, StemmerMode::None] {
        let dir = temp_dir(&format!("accents_{language:?}"));
        let schema = IndexSchema { language, ..IndexSchema::default() };
        let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
        let mut dice = Dice(11);
        let docs: Vec<DocInput> =
            (1..=200).map(|id| doc(id, &dice.text(12), "", &dice.text(60))).collect();
        engine.upsert_batch_live(docs[..100].to_vec()).unwrap();
        engine.flush_l0(1).unwrap();
        engine.upsert_batch_live(docs[100..].to_vec()).unwrap();
        let analyzer = Analyzer::new(language);
        // A pattern stands for every form of the words that fit it somewhere.
        let stems_that = |fits: &dyn Fn(&str) -> bool| -> HashSet<String> {
            let texts = docs.iter().flat_map(|d| [&d.title, &d.body]);
            let fitting = texts.flat_map(|text| words(text)).filter(|w| fits(&lowercase(w)));
            fitting.map(|w| analyzer.stem_owned(w)).collect()
        };
        let mut marked = 0;
        for word in [
            "école",
            "E\u{301}COLE",
            "ecole",
            "mueller",
            "müller",
            "muller",
            "été",
            "हिन्दी",
            "coop",
        ] {
            let stem = analyzer.stem_owned(word);
            let start = lowercase(&word.chars().take(3).collect::<String>());
            let part = lowercase(&word.chars().skip(1).collect::<String>());
            let of_start = stems_that(&|w| w.starts_with(&start));
            let of_part = stems_that(&|w| w.contains(&part));
            let searches: [(String, Fits<'_>); 4] = [
                (word.to_owned(), Box::new(|w| analyzer.stem_owned(w) == stem)),
                (
                    format!("{word} paid"),
                    Box::new(|w| [&stem, "paid"].contains(&analyzer.stem_owned(w).as_str())),
                ),
                (format!("{start}*"), Box::new(|w| of_start.contains(&analyzer.stem_owned(w)))),
                (format!("*{part}*"), Box::new(|w| of_part.contains(&analyzer.stem_owned(w)))),
            ];
            for (query, fits) in searches {
                let all = ParsedSearchRequest { limit: 200, ..ParsedSearchRequest::default() };
                for hit in search_with(&engine, &query, all) {
                    let title = hit.highlighted_title.unwrap_or_default();
                    let whole = &docs[hit.id as usize - 1].title;
                    assert_eq!(title, with_marks(whole, &fits), "{language:?} {query}");
                    let snippet = hit.snippet.unwrap_or_default();
                    assert_eq!(snippet, with_marks(&unmarked(&snippet), &fits), "{query}");
                    marked += title.matches("<mark>").count();
                }
            }
        }
        assert!(marked > 500, "{marked}");
    }
}

#[test]
fn a_part_of_a_long_word_is_marked_with_all_its_accents() {
    let dir = temp_dir("parts");
    let schema = IndexSchema { language: StemmerMode::None, ..IndexSchema::default() };
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    // Longer than the snippet, or in a script without spaces.
    let long = "straßenbahnha\u{308}ltestellenüberdachungsträger";
    let bodies = [long, "น้ำดื่มสะอาด", "東京か\u{3099}くせい館", "ÉÉcaféน้ำ", "하\u{11ab}국公"];
    for (id, body) in (1..).zip(bodies) {
        engine.upsert_live(doc(id, "", "", body)).unwrap();
    }
    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        for (query, snippet) in [
            ("*haltes*", "straßenbahn<mark>ha\u{308}ltes</mark>tellenüberdachungsträger"),
            ("*sse*", "stra<mark>ße</mark>nbahnha\u{308}ltestellenüberdachungsträger"),
            ("*trager*", "straßenbahnha\u{308}ltestellenüberdachungs<mark>träger</mark>"),
            ("strass*", "<mark>straß</mark>enbahnha\u{308}ltestellenüberdachungsträger"),
            // The marks of a letter stay with it.
            ("*ดื*", "น้ำ<mark>ดื่</mark>มสะอาด"),
            ("*ื่ม*", "น้ำ<mark>ดื่ม</mark>สะอาด"),
            ("*がく*", "東京<mark>か\u{3099}く</mark>せい館"),
            ("*か\u{3099}く*", "東京<mark>か\u{3099}く</mark>せい館"),
            ("*cafe*", "ÉÉ<mark>café</mark>น้ำ"),
            ("*한*", "<mark>하\u{11ab}</mark>국公"),
        ] {
            let asked =
                ParsedSearchRequest { snippet_chars: Some(24), ..ParsedSearchRequest::default() };
            let hits = search_with(&engine, query, asked);
            assert_eq!(hits.len(), 1, "{query}");
            let shown = hits[0].snippet.as_deref().unwrap();
            // The long word is cut, but not what is marked of it.
            let marked = |text: &str| text.split_inclusive("mark>").nth(1).map(str::to_owned);
            assert_eq!(marked(shown), marked(snippet), "{query}: {shown}");
            assert!(shown == snippet || snippet.contains("bahn"), "{query}: {shown}");
        }
    }
}

#[test]
fn a_letter_in_html_is_found_and_marked_however_it_is_written() {
    let dir = temp_dir("html");
    let schema = serde_json::json!({ "fields": { "body": "html" } });
    let engine =
        TalonEngine::create_empty(&dir.0, serde_json::from_value(schema).unwrap()).unwrap();
    let body = "<p>cr&egrave;me <b>caf&eacute;</b> cafe&#769; Mu&#x308;sli</p>";
    engine
        .upsert_batch_live(
            engine
                .mapper()
                .parse_docs(serde_json::json!([{ "id": 1, "body": body }]).to_string().as_bytes())
                .unwrap(),
        )
        .unwrap();
    for (query, want) in [
        ("cafe", "crème <mark>café</mark> <mark>cafe\u{301}</mark> Mu\u{308}sli"),
        ("\"café müsli\"", "crème café <mark>cafe\u{301} Mu\u{308}sli</mark>"),
        ("cre*", "<mark>crème</mark> café cafe\u{301} Mu\u{308}sli"),
    ] {
        assert_eq!(search(&engine, query)[0].snippet.as_deref(), Some(want), "{query}");
    }
}

/// What each hit shows, in the order of the IDs: its title, and its snippet if it has one.
fn shown(
    engine: &TalonEngine,
    query: QueryKind,
    req: SearchRequest,
) -> Vec<(String, Option<String>)> {
    let mut hits = engine.search(&SearchRequest { query, ..req }).unwrap().hits;
    hits.sort_unstable_by_key(|h| h.id);
    hits.into_iter().map(|h| (h.highlighted_title.unwrap_or_default(), h.snippet)).collect()
}

fn typed(query: &str) -> QueryKind {
    let req = ParsedSearchRequest {
        query: query.to_owned(),
        highlight: true,
        ..ParsedSearchRequest::default()
    };
    req.into_search_request(&talonsearch_core::DocMapper::new(&IndexSchema::default()))
        .unwrap()
        .query
}

/// Runs `check` with `docs` in memory, and then in a segment.
fn in_memory_and_saved(name: &str, docs: &[DocInput], check: impl Fn(&TalonEngine)) {
    let dir = temp_dir(name);
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    engine.upsert_batch_live(docs.to_vec()).unwrap();
    check(&engine);
    engine.flush_l0(1).unwrap();
    check(&engine);
}

#[test]
fn a_pattern_marks_every_form_of_the_words_it_stands_for() {
    let docs = [doc(1, "Leaving", "", ""), doc(2, "Leave a lamp", "", "They leave.")];
    in_memory_and_saved("forms", &docs, |engine| {
        for query in ["leavin*", "*eaving*", "*eaving* *leav*", "leavingg~1"] {
            let want = [
                ("<mark>Leaving</mark>".to_owned(), None),
                ("<mark>Leave</mark> a lamp".to_owned(), Some("They <mark>leave</mark>.".into())),
            ];
            assert_eq!(shown(engine, typed(query), SearchRequest::default()), want, "{query}");
        }
        // In `InfixTerms`, a 1-byte needle falls back to exact-stem matching (marking standalone
        // `a`, not the `a` inside `lamp`), while an empty needle is ignored.
        let needles = vec!["a".into(), "leave".into()];
        let (require_all, field_mask, highlight) = (false, FieldMask::All, true);
        let query = QueryKind::InfixTerms { needles, require_all, field_mask, highlight };
        let titles: Vec<String> =
            shown(engine, query, SearchRequest::default()).into_iter().map(|h| h.0).collect();
        assert_eq!(titles, ["<mark>Leaving</mark>", "<mark>Leave</mark> <mark>a</mark> lamp"]);

        let empty_or = QueryKind::InfixTerms {
            needles: vec![String::new(), "leave".into()],
            require_all,
            field_mask,
            highlight,
        };
        let titles: Vec<String> =
            shown(engine, empty_or, SearchRequest::default()).into_iter().map(|h| h.0).collect();
        assert_eq!(titles, ["<mark>Leaving</mark>", "<mark>Leave</mark> a lamp"]);
    });
}

#[test]
fn a_field_of_weight_0_has_no_marks() {
    let docs = [doc(1, "Paid leave", "Paid leave 7", "The paid leave.")];
    in_memory_and_saved("weights", &docs, |engine| {
        for query in ["\"paid leave\"", "\"paid leave\"~2"] {
            for (title, code, body, want) in [
                (1.0, 0.0, 0.0, ("<mark>Paid leave</mark>", "The paid leave.")),
                (0.0, 1.0, 0.0, ("Paid leave", "<mark>Paid leave</mark> 7")),
                (0.0, 0.0, 1.0, ("Paid leave", "The <mark>paid leave</mark>.")),
            ] {
                let field_weights = Some(FieldWeights { title, code, body, heading: 0.0 });
                let req = SearchRequest { field_weights, ..SearchRequest::default() };
                let found = shown(engine, typed(query), req);
                assert_eq!(found, [(want.0.to_owned(), Some(want.1.to_owned()))], "{query}");
            }
        }
    });
}

#[test]
fn long_marks_do_not_make_an_answer_huge() {
    let title = "mug ".repeat(20_000);
    let docs = [doc(1, title.trim(), "", &title)];
    in_memory_and_saved("huge", &docs, |engine| {
        let marks = |tag: &str| SearchRequest {
            highlight_pre: Some(tag.into()),
            highlight_post: Some(tag.into()),
            snippet_chars: Some(4096),
            ..SearchRequest::default()
        };
        let [(marked, Some(snippet))] = &shown(engine, typed("mug"), marks(&"+".repeat(1024)))[..]
        else {
            panic!()
        };
        assert!(marked.len() < title.len() + 40_000, "{}", marked.len());
        assert!(snippet.len() < 4096 + 40_000, "{}", snippet.len());
        assert_eq!(marked.replace('+', ""), title.trim());
        // With ordinary marks, everything in the longest snippet has them.
        let [(_, Some(snippet))] = &shown(engine, typed("mug"), marks("+++++++"))[..] else {
            panic!()
        };
        assert_eq!(snippet.matches("mug").count() * 14, snippet.matches('+').count());
    });
}

#[test]
fn matches_that_overlap_have_one_mark() {
    let docs = [doc(1, "東京都", "", "大東京都庁と京都")];
    in_memory_and_saved("overlap", &docs, |engine| {
        let found = shown(engine, typed("*東京* *京都*"), SearchRequest::default());
        let snippet = "大<mark>東京都</mark>庁と<mark>京都</mark>";
        assert_eq!(found, [("<mark>東京都</mark>".into(), Some(snippet.into()))]);
    });
}

#[test]
fn letters_are_marked_behind_one_that_is_longer_in_lower_case() {
    let docs = [doc(1, "İ東京", "", "Ⱥİ東京都")];
    in_memory_and_saved("longer", &docs, |engine| {
        let found = shown(engine, typed("*東京*"), SearchRequest::default());
        assert_eq!(found, [("İ<mark>東京</mark>".into(), Some("Ⱥİ<mark>東京</mark>都".into()))]);
    });
}

#[test]
fn a_snippet_has_the_place_with_the_most_phrases() {
    let body = format!("Paid leave. {} paid leave paid leave", "Unrelated words. ".repeat(20));
    let docs = [doc(1, "", "", &body)];
    in_memory_and_saved("dense", &docs, |engine| {
        for query in ["\"paid leave\"", "\"paid leave\"~1"] {
            let req = SearchRequest { snippet_chars: Some(24), ..SearchRequest::default() };
            let snippet = shown(engine, typed(query), req).remove(0).1.unwrap();
            assert_eq!(snippet.matches("<mark>").count(), 2, "{query}: {snippet}");
        }
    });
}

#[test]
fn only_a_word_longer_than_the_snippet_is_marked_in_part() {
    // Of 23, 24 and 25 letters, each of two bytes.
    let words = [23, 24, 25].map(|n| format!("здравствующ{}", "и".repeat(n - 11)));
    let docs: Vec<_> = (1..).zip(&words).map(|(id, word)| doc(id, word, "", word)).collect();
    in_memory_and_saved("long", &docs, |engine| {
        for query in ["здрав*", "*дравс*"] {
            for snippet_chars in [Some(24), None] {
                let req = SearchRequest { snippet_chars, ..SearchRequest::default() };
                for (word, (title, snippet)) in words.iter().zip(shown(engine, typed(query), req)) {
                    let whole = format!("<mark>{word}</mark>");
                    assert_eq!(title, whole, "{query}");
                    let fits = word.chars().count() <= snippet_chars.unwrap_or(180);
                    assert_eq!(snippet.unwrap() == whole, fits, "{query} {word}");
                }
            }
        }
    });
}

/// `text` with the marks that a search for `needles` gives it, worked out without the engine's code
/// for marks: `stems` are those of all words that fit a needle, and `max` characters are shown.
fn marks_of_parts(
    text: &str,
    needles: &[&str],
    only_start: bool,
    stems: &HashSet<String>,
    max: usize,
) -> String {
    let analyzer = Analyzer::new(StemmerMode::English);
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for word in words(text) {
        let at = word.as_ptr().addr() - text.as_ptr().addr();
        let places: Vec<usize> = word.char_indices().map(|(i, _)| i).chain([word.len()]).collect();
        let mut letters = Vec::new();
        for (n, &from) in places.iter().enumerate() {
            for &to in &places[n + 1..] {
                let is_one = needles.contains(&lowercase(&word[from..to]).as_str());
                if is_one && (from == 0 || !only_start) {
                    letters.push((at + from, at + to));
                }
            }
        }
        let apart = !word.chars().any(|c| c >= '\u{3000}') && word.chars().count() <= max;
        if letters.is_empty() || apart {
            if !letters.is_empty() || stems.contains(&analyzer.stem_owned(word)) {
                spans.push((at, at + word.len()));
            }
            continue;
        }
        for (from, to) in letters {
            match spans.last_mut() {
                Some(last) if from < last.1 => last.1 = last.1.max(to),
                _ => spans.push((from, to)),
            }
        }
    }
    let (mut out, mut at) = (String::new(), 0);
    for (from, to) in spans {
        out = out + &text[at..from] + "<mark>" + &text[from..to] + "</mark>";
        at = to;
    }
    out + &text[at..]
}

#[test]
fn random_patterns_and_weights_mark_what_a_plain_look_at_each_word_finds() {
    const TEXTS: [&str; 18] = [
        "人人人",
        "大人人人人",
        "leaving",
        "Leave",
        "leaves",
        "nursing",
        "nurse",
        "policy",
        "policies",
        "a",
        "東京都",
        "大東京都庁",
        "İ東京",
        "京都",
        "здравствующий",
        "supercalifragilisticexpialidocious",
        "mice",
        "mouse",
    ];
    let mut dice = Dice(23);
    let mut text = |most: usize| {
        let words: Vec<&str> =
            (0..dice.below(most)).map(|_| TEXTS[dice.below(TEXTS.len())]).collect();
        words.join(" ")
    };
    let docs: Vec<DocInput> = (1..=120).map(|id| doc(id, &text(6), "", &text(9))).collect();
    let analyzer = Analyzer::new(StemmerMode::English);
    in_memory_and_saved("oracle", &docs, |engine| {
        let (mut marked, field_mask, highlight) = (0, FieldMask::All, true);
        for (needles, only_start) in [
            (vec!["leavin"], true),
            (vec!["mic"], true),
            (vec!["здравс"], true),
            (vec!["supercali"], true),
            (vec!["eaving"], false),
            (vec!["ouse"], false),
            (vec!["東京"], false),
            (vec!["人人"], false),
            (vec!["人人", "大人"], false),
            (vec!["東京", "京都"], false),
            (vec!["京都", "都庁", "olicie"], false),
            (vec!["agilis", "leave"], false),
            (vec!["a", "nursin"], false),
        ] {
            let fits = |word: &&str| {
                let word = lowercase(word);
                needles.iter().any(|n| {
                    if only_start {
                        word.starts_with(n)
                    } else if n.len() >= 2 {
                        word.contains(n)
                    } else {
                        !n.is_empty() && word == *n
                    }
                })
            };
            let looked_for: Vec<&str> = needles.iter().copied().filter(|n| n.len() >= 2).collect();
            let texts = docs.iter().flat_map(|d| [&d.title, &d.body]);
            let fitting = texts.flat_map(|text| words(text)).filter(fits);
            let stems: HashSet<String> = fitting.map(|w| analyzer.stem_owned(w)).collect();
            for weights in [None, Some((0.0, 1.0)), Some((1.0, 0.0))] {
                for max in [24, 4096] {
                    let query = if only_start {
                        QueryKind::Prefix {
                            prefix: needles[0].into(),
                            field_mask,
                            highlight,
                            prefer_exact: false,
                        }
                    } else {
                        let needles = needles.iter().map(|&n| n.into()).collect();
                        let require_all = false;
                        QueryKind::InfixTerms { needles, require_all, field_mask, highlight }
                    };
                    let field_weights = weights.map(|(title, body)| FieldWeights {
                        title,
                        code: 1.0,
                        body,
                        heading: 1.0,
                    });
                    let req = SearchRequest {
                        query,
                        field_weights,
                        limit: 200,
                        snippet_chars: Some(max),
                        ..SearchRequest::default()
                    };
                    let (in_title, in_body) =
                        weights.map_or((true, true), |w| (w.0 > 0., w.1 > 0.));
                    for hit in engine.search(&req).unwrap().hits {
                        let doc = &docs[hit.id as usize - 1];
                        let title = hit.highlighted_title.unwrap_or_default();
                        let parts = |text: &str, most| {
                            marks_of_parts(text, &looked_for, only_start, &stems, most)
                        };
                        let want = |on: bool, text: &str, most| {
                            if on {
                                parts(text, most)
                            } else {
                                text.to_owned()
                            }
                        };
                        assert_eq!(title, want(in_title, &doc.title, usize::MAX), "{needles:?}");
                        let snippet = hit.snippet.unwrap_or_default();
                        // A longer body can be cut in one of its words.
                        if doc.body.chars().count() <= max {
                            assert_eq!(snippet, want(in_body, &doc.body, max), "{needles:?}");
                        }
                        marked += title.matches("<mark>").count();
                    }
                }
            }
        }
        assert!(marked > 1000, "{marked}");
    });
}

#[test]
fn random_texts_are_shown_where_most_phrases_stand_together() {
    let mut dice = Dice(5);
    let docs: Vec<DocInput> = (1..=150)
        .map(|id| {
            let words = ["paid", "leave", "paid leave", "for", "everyone", "unpaid"];
            let all: Vec<&str> = (0..dice.below(120)).map(|_| words[dice.below(6)]).collect();
            doc(id, "", "", &all.join(" "))
        })
        .collect();
    in_memory_and_saved("together", &docs, |engine| {
        for (query, slop) in [("\"paid leave\"", 0), ("\"paid leave\"~2", 2)] {
            for max in [24, 40, 90] {
                let req = SearchRequest {
                    query: typed(query),
                    limit: 200,
                    snippet_chars: Some(max),
                    ..SearchRequest::default()
                };
                let hits = engine.search(&req).unwrap().hits;
                assert!(hits.len() > 100);
                for hit in hits {
                    // Where each phrase starts and ends, the first ones first, none over another.
                    let body = &docs[hit.id as usize - 1].body;
                    let all: Vec<&str> = body.split(' ').collect();
                    let place = |word: &str| word.as_ptr().addr() - body.as_ptr().addr();
                    let mut phrases: Vec<(usize, usize)> = Vec::new();
                    for (i, word) in all.iter().enumerate().filter(|(_, w)| **w == "paid") {
                        let near = all[i + 1..].iter().take(slop + 1).find(|w| **w == "leave");
                        let Some(last) = near else { continue };
                        if phrases.last().is_none_or(|before| place(word) >= before.1) {
                            phrases.push((place(word), place(last) + last.len()));
                        }
                    }
                    let within = |&(from, _): &(usize, usize)| {
                        phrases.iter().filter(|p| p.0 >= from && p.1 <= from + max).count()
                    };
                    let most = phrases.iter().map(within).max().unwrap();
                    // One that goes on behind the snippet is marked as far as it is shown, and so is
                    // a loose one that starts before it.
                    let snippet = hit.snippet.unwrap();
                    let whole = snippet.matches("leave</mark>").count();
                    assert!(whole == most || slop > 0 && whole > most, "{max}: {snippet}");
                }
            }
        }
    });
}

#[test]
fn places_of_one_part_that_overlap_are_all_marked() {
    let docs = [doc(1, "人人人", "", "大人人人人口 和 人人"), doc(2, "ฮาฮาฮา", "", "")];
    in_memory_and_saved("itself", &docs, |engine| {
        let found = shown(engine, typed("*人人*"), SearchRequest::default());
        let snippet = "大<mark>人人人人</mark>口 和 <mark>人人</mark>";
        assert_eq!(found, [("<mark>人人人</mark>".into(), Some(snippet.into()))]);
        let found = shown(engine, typed("*ฮาฮา*"), SearchRequest::default());
        assert_eq!(found, [("<mark>ฮาฮาฮา</mark>".into(), None)]);
    });
}

#[test]
fn a_form_found_by_another_part_counts_as_that_part() {
    let far = "nothing of note here ".repeat(20);
    let docs = [doc(1, "", "", &format!("lamp lamp lamp {far} lamp leave {far}"))];
    let other = doc(2, "Leaving", "", "");
    // Any number of parts, most of which no word has.
    let many = |n: usize| {
        let others = (2..n).map(|i| format!("|*zz{i}zz*")).collect::<Vec<_>>().concat();
        format!("*lamp*|*eaving*{others}")
    };
    let snippet = |engine: &dyn Fn(&SearchRequest) -> Vec<SearchHit>| {
        for (query, want) in [
            ("*lamp*|*eaving*", "<mark>lamp</mark> <mark>leave</mark>"),
            ("*eaving*|*lamp*", "<mark>lamp</mark> <mark>leave</mark>"),
            ("*zebra*|*lamp*|*eaving*", "<mark>lamp</mark> <mark>leave</mark>"),
            (&many(63), "<mark>lamp</mark> <mark>leave</mark>"),
            (&many(64), "<mark>lamp</mark> <mark>leave</mark>"),
            (&many(65), "<mark>lamp</mark> <mark>leave</mark>"),
            (&many(1024), "<mark>lamp</mark> <mark>leave</mark>"),
        ] {
            let req = SearchRequest { query: typed(query), ..SearchRequest::default() };
            let req = SearchRequest { snippet_chars: Some(30), explain: true, ..req };
            let hits = engine(&req);
            let hit = hits.into_iter().find(|h| h.highlighted_title.is_none()).unwrap();
            let text = hit.snippet.unwrap();
            assert!(text.contains(want), "{query}: {text}");
            // Each word still counts for the score, as only one part is needed.
            assert_eq!(hit.explanation.unwrap().terms.len(), 2, "{query}");
        }
    };
    in_memory_and_saved("other_part", &[docs[0].clone(), other.clone()], |engine| {
        snippet(&|req| engine.search(req).unwrap().hits);
    });
    // Also when only another index has the word that fits.
    in_memory_and_saved("other_index_a", &docs, |a| {
        in_memory_and_saved("other_index_b", std::slice::from_ref(&other), |b| {
            let all = SeveralIndexes::new(vec![("a", a), ("b", b)]).unwrap();
            snippet(&|req| all.search(req).unwrap().hits);
        });
    });
}

/// A word that fills `bytes`, of these letters.
fn word_of(bytes: usize, letters: &str) -> String {
    let word = letters.repeat(bytes / letters.len());
    let rest = "w".repeat(bytes - word.len());
    rest + &word
}

/// Every kind of part, in every place of a combined search, with a word around the size from which only
/// pieces of it are looked at.
#[test]
fn a_word_of_any_length_is_marked_in_every_place_of_a_search() {
    let mask = FieldMask::All;
    let highlight = false;
    let checked = std::cell::Cell::new(0);
    for letters in ["ab", "é", "กข"] {
        for bytes in [4_095, 4_096, 4_097, 200_000] {
            let huge = word_of(bytes, letters);
            let ends = |from_end: bool| -> String {
                let mut some: Vec<char> = if from_end {
                    huge.chars().rev().take(4).collect()
                } else {
                    huge.chars().take(4).collect()
                };
                if from_end {
                    some.reverse();
                }
                some.into_iter().collect()
            };
            let (start, end) = (ends(false), ends(true));
            // The words of a list or phrase with the huge one, or a piece of it, in this place.
            let with = |place: usize, of: &str| -> Vec<String> {
                let mut words = ["paid", "leave"].map(str::to_owned).to_vec();
                words.insert(place, of.to_owned());
                words
            };
            let in_order = |place: usize, of: &str| -> Vec<String> {
                match place {
                    0 => vec![of.to_owned(), "leave".to_owned()],
                    1 => vec!["paid".to_owned(), of.to_owned(), "leave".to_owned()],
                    _ => vec!["paid".to_owned(), of.to_owned()],
                }
            };
            // Each with whether it marks the word. Of a cut end only a word up to 4,096 bytes is known.
            let mut parts: Vec<(QueryKind, bool)> = Vec::new();
            for place in 0..3 {
                for require_all in [false, true] {
                    let terms = with(place, &huge);
                    parts.push((
                        QueryKind::Terms { terms, require_all, field_mask: mask, highlight },
                        true,
                    ));
                }
                for (slop, open_start, open_end) in
                    [(0, false, false), (2, false, false), (0, true, false), (0, false, true)]
                {
                    let is_cut = open_start && place == 0 || open_end && place == 2;
                    let of = match (is_cut, place) {
                        (true, 0) => &end,
                        (true, _) => &start,
                        _ => &huge,
                    };
                    let mut terms = in_order(place, of);
                    if open_start && !is_cut {
                        terms[0].remove(0);
                    }
                    if open_end && !is_cut {
                        terms.last_mut().unwrap().pop();
                    }
                    parts.push((
                        QueryKind::Phrase {
                            terms,
                            slop,
                            cjk_cont: Vec::new(),
                            open_start,
                            open_end,
                            field_mask: mask,
                            highlight,
                        },
                        !is_cut || bytes <= 4_096,
                    ));
                }
                let needles = with(place, &end);
                parts.push((
                    QueryKind::InfixTerms {
                        needles,
                        require_all: false,
                        field_mask: mask,
                        highlight,
                    },
                    true,
                ));
            }
            for prefix in [start.clone(), huge.clone()] {
                parts.push((
                    QueryKind::Prefix { prefix, field_mask: mask, highlight, prefer_exact: false },
                    true,
                ));
            }
            for needle in [end.clone(), huge.clone()] {
                parts.push((QueryKind::Infix { needle, field_mask: mask, highlight }, true));
            }
            for max_dist in [1, 2] {
                let term = huge.clone();
                parts
                    .push((QueryKind::Fuzzy { term, max_dist, field_mask: mask, highlight }, true));
            }
            let text = format!("Paid {huge} leave");
            let docs = [doc(1, &text, "", &text), doc(2, "Paid leave", "", "nothing")];
            let name = format!("huge_{bytes}_{}", letters.len());
            in_memory_and_saved(&name, &docs, |engine| {
                for (part, is_marked) in &parts {
                    let other = |prefix: &str| QueryKind::Prefix {
                        prefix: prefix.to_owned(),
                        field_mask: mask,
                        highlight,
                        prefer_exact: false,
                    };
                    // Before and behind others, required, one of several, and only raising.
                    for (all, any, prefer) in [
                        (vec![part.clone(), other("noth")], vec![], vec![]),
                        (vec![other("noth"), part.clone()], vec![], vec![]),
                        (vec![], vec![part.clone(), other("zz")], vec![]),
                        (vec![], vec![other("zz"), part.clone()], vec![]),
                        (vec![other("pa")], vec![], vec![other("zz"), part.clone()]),
                    ] {
                        let is_absent = all.len() == 2;
                        let query =
                            QueryKind::Combined { all, any, none: vec![], prefer, highlight: true };
                        for snippet_chars in [Some(24), Some(4_096)] {
                            let req = SearchRequest {
                                query: query.clone(),
                                snippet_chars,
                                search_timeout_ms: Some(0),
                                ..Default::default()
                            };
                            let hits = engine.search(&req).unwrap().hits;
                            let hit = hits.iter().find(|hit| hit.id == 1);
                            assert_eq!(hit.is_none(), is_absent, "{bytes} {letters}");
                            let Some(hit) = hit.filter(|_| *is_marked) else { continue };
                            let [title, snippet] = [&hit.highlighted_title, &hit.snippet]
                                .map(|t| t.as_deref().unwrap());
                            let what = || {
                                let part = format!("{part:?}").replace(&huge, "HUGE");
                                format!(
                                    "{bytes} {letters} {}",
                                    part.chars().take(300).collect::<String>()
                                )
                            };
                            assert!(marks_in(title, &huge), "title: {}", what());
                            assert!(snippet.contains("<mark>"), "snippet: {}", what());
                            checked.set(checked.get() + 1);
                        }
                    }
                }
            });
        }
    }
    assert!(checked.get() > 3_500, "{checked:?}");
}

/// Whether some of `word` is marked in a text that has it once.
fn marks_in(text: &str, word: &str) -> bool {
    let plain = unmarked(text);
    let start = plain.find(word).expect("the word");
    let (mut at, mut inside) = (0, false);
    for piece in text.split_inclusive('>') {
        let (shown, tag) = match piece {
            _ if piece.ends_with("</mark>") => (&piece[..piece.len() - 7], Some(false)),
            _ if piece.ends_with("<mark>") => (&piece[..piece.len() - 6], Some(true)),
            _ => (piece, None),
        };
        let end = at + shown.len();
        if inside && at < start + word.len() && end > start {
            return true;
        }
        at = end;
        inside = tag.unwrap_or(inside);
    }
    false
}

#[test]
fn possessive_s_and_default_operator_and_work_across_l0_and_segments() {
    use talonsearch_core::DefaultOperator;

    let dir = temp_dir("possessive_and_default_op");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    engine
        .upsert_batch_live(vec![
            doc(1, "Children's Running Shoes", "", "Durable children’s shoes for rain."),
            doc(2, "Children Guide", "", "Only mentions children without footwear."),
            doc(3, "Running Shoes", "", "Only mentions shoes without kids."),
            doc(4, "Cafe’s Espresso-Bar", "", "Freshly roasted beans at the cafe's espresso bar."),
        ])
        .unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        // Possessive `'s` and `’s` match bare words and phrases, and highlight cleanly.
        for q in [
            "\"children's shoes\"",
            "\"children’s shoes\"",
            "\"children shoes\"",
            "\"child's shoes\"",
        ] {
            let hits = search_with(&engine, q, ParsedSearchRequest::default());
            assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1], "{q} flush={flush}");
            assert_eq!(
                hits[0].snippet.as_deref(),
                Some("Durable <mark>children’s shoes</mark> for rain."),
                "{q} flush={flush}"
            );
        }
        // Single-word search marks the base word without marking stray `'s`.
        let single = search_with(&engine, "children's", ParsedSearchRequest::default());
        let doc1 = single.iter().find(|h| h.id == 1).expect("doc 1 matches children's");
        assert_eq!(
            doc1.highlighted_title.as_deref(),
            Some("<mark>Children</mark>'s Running Shoes")
        );

        // `default_operator: And` requires every whitespace- and punctuation-split token.
        let and_req = ParsedSearchRequest {
            default_operator: DefaultOperator::And,
            ..ParsedSearchRequest::default()
        };
        let or_hits = search_with(&engine, "children shoes", ParsedSearchRequest::default());
        assert_eq!(or_hits.len(), 3, "default OR should match all 3 docs");

        let and_hits = search_with(&engine, "children shoes", and_req.clone());
        assert_eq!(and_hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1]);

        let poss_and = search_with(&engine, "children's shoes", and_req.clone());
        assert_eq!(poss_and.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1]);

        let split_and = search_with(&engine, "espresso-bar", and_req.clone());
        assert_eq!(split_and.iter().map(|h| h.id).collect::<Vec<_>>(), vec![4]);

        let split_miss = search_with(&engine, "espresso-shoes", and_req);
        assert!(
            split_miss.is_empty(),
            "hyphen-split token must require both words under default AND"
        );
    }
}

#[test]
fn prefix_last_term_ranks_exact_first_and_preserves_monotonicity() {
    use talonsearch_core::{DefaultOperator, IdsRequest, IndexSchema, SearchBody, SeveralIndexes};

    let dir = temp_dir("prefix_last_term");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [["tv", "television"]],
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    engine
        .upsert_batch_live(vec![
            // Common exact word `bolt` in body (lower IDF, lower field weight than title).
            DocInput {
                id: 1,
                tenant_id: 1,
                title: "Hardware".into(),
                body: "stainless steel bolt for outdoor mounting".into(),
                ..DocInput::default()
            },
            // Rare prefix-only word `bolton` in title (higher IDF AND title boost).
            DocInput {
                id: 2,
                tenant_id: 1,
                title: "Bolton Industrial".into(),
                body: "steel supplier in bolton".into(),
                ..DocInput::default()
            },
            // Another `bolt` exact match so `bolt` is even more common than `bolton`.
            DocInput {
                id: 3,
                tenant_id: 1,
                title: "Bolts Catalog".into(),
                body: "assorted steel bolts and nuts".into(),
                ..DocInput::default()
            },
            // Stemming monotonicity: doc has `run` (stem of `running`), not `running*`.
            DocInput {
                id: 4,
                tenant_id: 1,
                title: "Operations".into(),
                body: "how to run a server cleanly".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 5,
                tenant_id: 1,
                title: "Runningback Drills".into(),
                body: "football runningback footwork".into(),
                ..DocInput::default()
            },
            // Synonym monotonicity: `tv` -> `television` alongside prefix-only `tvbox`.
            DocInput {
                id: 6,
                tenant_id: 1,
                title: "Living Room".into(),
                body: "smart television display".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 7,
                tenant_id: 1,
                title: "Tvbox Streaming".into(),
                body: "smart tvbox adapter".into(),
                ..DocInput::default()
            },
            // Partial word with no exact match (`widg` -> `widget`).
            DocInput {
                id: 8,
                tenant_id: 1,
                title: "Steel Widget".into(),
                body: "compact widget assembly".into(),
                ..DocInput::default()
            },
            // Second customer that only has prefix-only `bolton`.
            DocInput {
                id: 9,
                tenant_id: 2,
                title: "Bolton Hardware".into(),
                body: "bolton parts".into(),
                ..DocInput::default()
            },
        ])
        .unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let ask = |q: &str, opts: ParsedSearchRequest| {
            let req = ParsedSearchRequest { query: q.into(), highlight: true, ..opts }
                .into_search_request(engine.mapper())
                .unwrap();
            engine.search(&req).unwrap()
        };
        let plt = ParsedSearchRequest { prefix_last_term: true, ..ParsedSearchRequest::default() };

        // 1. Exact/stemmed `bolt` (even in body) ranks strictly ahead of rare title `bolton`.
        let res = ask("bolt", ParsedSearchRequest { explain: true, ..plt.clone() });
        let ids: Vec<u64> = res.hits.iter().map(|h| h.id).collect();
        assert_eq!(ids.len(), 4, "flush={flush} ids={ids:?}");
        assert!(ids[..2].contains(&1) && ids[..2].contains(&3), "exact first: {ids:?}");
        assert!(ids[2..].contains(&2) && ids[2..].contains(&9), "prefix below: {ids:?}");
        for hit in &res.hits {
            let ex = hit.explanation.as_ref().unwrap();
            assert!((ex.total_score - hit.score).abs() < 1e-4, "{hit:?}");
        }

        // 2. Trailing space disables prefix expansion on the finished word.
        let spaced = ask("bolt ", plt.clone());
        let spaced_ids: Vec<u64> = spaced.hits.iter().map(|h| h.id).collect();
        assert!(spaced_ids.contains(&1) && spaced_ids.contains(&3));
        assert!(!spaced_ids.contains(&2), "trailing space must not match bolton: {spaced_ids:?}");

        // 3. Single-letter trailing word does not prefix-expand.
        let short = ask(
            "steel b",
            ParsedSearchRequest { default_operator: DefaultOperator::And, ..plt.clone() },
        );
        assert!(short.hits.is_empty(), "single-letter tail must not prefix-expand");

        // 4. Stemming monotonicity: `running` matches both `run` (exact stem, ranked first)
        //    and `runningback` (prefix-only, ranked below), and highlights both.
        let run = ask("running", plt.clone());
        let run_ids: Vec<u64> = run.hits.iter().map(|h| h.id).collect();
        assert_eq!(run_ids, vec![4, 5], "flush={flush}");
        assert!(run.hits[0].snippet.as_deref().unwrap().contains("<mark>run</mark>"));
        assert!(
            run.hits[1].highlighted_title.as_deref().unwrap().contains("<mark>Runningback</mark>")
                || run.hits[1].snippet.as_deref().unwrap().contains("<mark>runningback</mark>")
        );

        // 5. Synonym monotonicity: `tv` matches `television` (ranked first) and `tvbox` (below).
        let tv = ask("tv", plt.clone());
        let tv_ids: Vec<u64> = tv.hits.iter().map(|h| h.id).collect();
        assert_eq!(tv_ids, vec![6, 7], "flush={flush}");

        // 6. Partial word with no exact match (`widg` -> `widget`, `assemb` -> `assembly`) does
        //    NOT trigger bogus typos or did_you_mean on the partial tail, while still fixing a
        //    typo on an earlier completed word (`compcat` -> `compact`).
        let partial = ask(
            "compcat widg",
            ParsedSearchRequest {
                default_operator: DefaultOperator::And,
                allow_typos: true,
                suggest_spelling: true,
                ..plt.clone()
            },
        );
        assert_eq!(partial.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![8], "flush={flush}");
        assert_eq!(partial.did_you_mean.as_deref(), Some("compact widg"));
        assert!(
            partial.similar_words.iter().all(|s| s.word != "widg"),
            "trailing prefix must not be typo-expanded: {:?}",
            partial.similar_words
        );
        // Even a 6-letter partial prefix (`assemb` -> `assembly`) must not trigger did_you_mean or typos.
        let six_char_prefix = ask(
            "assemb",
            ParsedSearchRequest { allow_typos: true, suggest_spelling: true, ..plt.clone() },
        );
        assert_eq!(
            six_char_prefix.hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![8],
            "flush={flush}"
        );
        assert_eq!(six_char_prefix.did_you_mean, None);
        assert!(six_char_prefix.similar_words.is_empty(), "{:?}", six_char_prefix.similar_words);

        // 7. Customer-filtered search keeps customer 2's prefix-only `bolton` working cleanly.
        let mut cust2 = plt.clone();
        cust2.filter.tenant_id = Some(2);
        let c2 = ask("bolt", cust2);
        assert_eq!(c2.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![9]);

        // 8. `search_ids` matches exact stem + prefix (`running` -> 4, 5) and refuses structured.
        let ids_req: IdsRequest =
            serde_json::from_value(serde_json::json!({ "q": "running", "prefix_last_term": true }))
                .unwrap();
        let (sreq, lim) = ids_req.into_search(engine.mapper()).unwrap();
        let mut buf = Vec::new();
        engine.search_ids(&sreq, lim).unwrap().write_json(&mut buf, usize::MAX).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(v["total_hits"], 2, "flush={flush}");
        let bad_struct: SearchBody = serde_json::from_value(serde_json::json!({
            "query": { "kind": "terms", "terms": ["bolt"] },
            "prefix_last_term": true
        }))
        .unwrap();
        assert!(bad_struct
            .into_search_request(engine.mapper())
            .unwrap_err()
            .contains("`prefix_last_term` is for a search as text"));

        // 8b. Bare `Prefix { prefer_exact: true }` in `no_hits` (after `no_hits::one_by_one`
        //     unwraps `Combined`) still counts exact stems (`running` -> `run`) and synonyms
        //     (`tv` -> `television`), rather than falsely reporting 0 documents and blaming them.
        let miss_run = ask(
            "missing running",
            ParsedSearchRequest {
                default_operator: DefaultOperator::And,
                explain: true,
                ..plt.clone()
            },
        );
        assert!(miss_run.hits.is_empty(), "flush={flush}");
        let nh_run = miss_run.no_hits.as_ref().expect("no_hits for missing running");
        let run_count = nh_run.words.iter().find(|w| w.word == "running*").map(|w| w.documents);
        assert_eq!(run_count, Some(2), "flush={flush} {nh_run:?}");
        assert!(!nh_run.reason.contains("running*"), "flush={flush} {nh_run:?}");

        let excl_run =
            ask("-server -football running", ParsedSearchRequest { explain: true, ..plt.clone() });
        assert!(excl_run.hits.is_empty(), "flush={flush}");
        let nh_excl = excl_run.no_hits.as_ref().expect("no_hits for excluded running");
        assert_eq!(nh_excl.without_excluded, Some(2), "flush={flush} {nh_excl:?}");
        let excl_count = nh_excl.words.iter().find(|w| w.word == "running*").map(|w| w.documents);
        assert_eq!(excl_count, Some(2), "flush={flush} {nh_excl:?}");

        let miss_tv = ask(
            "missing tv",
            ParsedSearchRequest {
                default_operator: DefaultOperator::And,
                explain: true,
                ..plt.clone()
            },
        );
        assert!(miss_tv.hits.is_empty(), "flush={flush}");
        let nh_tv = miss_tv.no_hits.as_ref().expect("no_hits for missing tv");
        let tv_count = nh_tv.words.iter().find(|w| w.word == "tv*").map(|w| w.documents);
        assert_eq!(tv_count, Some(2), "flush={flush} {nh_tv:?}");
        assert!(!nh_tv.reason.contains("tv*"), "flush={flush} {nh_tv:?}");
    }

    // 9. Multi-index (`SeveralIndexes`): exact `bolt` in index A outranks rare title `bolton` in index B,
    //    and `no_hits` counts exact stems (`running` -> `run`) and synonyms (`tv` -> `television`) cleanly.
    let dir_a = temp_dir("prefix_last_term_a");
    let dir_b = temp_dir("prefix_last_term_b");
    let many_schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [["tv", "television"]],
    }))
    .unwrap();
    let eng_a = TalonEngine::create_empty(&dir_a.0, many_schema.clone()).unwrap();
    let eng_b = TalonEngine::create_empty(&dir_b.0, many_schema).unwrap();
    eng_a
        .upsert_batch_live(vec![
            DocInput {
                id: 10,
                title: "Parts".into(),
                body: "steel bolt".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 11,
                title: "Server".into(),
                body: "how to run a server cleanly".into(),
                ..DocInput::default()
            },
        ])
        .unwrap();
    eng_b
        .upsert_batch_live(vec![
            DocInput {
                id: 20,
                title: "Bolton Industrial".into(),
                body: "bolton parts".into(),
                ..DocInput::default()
            },
            DocInput {
                id: 21,
                title: "Screen".into(),
                body: "widescreen television display".into(),
                ..DocInput::default()
            },
        ])
        .unwrap();
    eng_a.flush_l0(1).unwrap();
    eng_b.flush_l0(1).unwrap();
    let req = ParsedSearchRequest {
        query: "bolt".into(),
        prefix_last_term: true,
        ..ParsedSearchRequest::default()
    }
    .into_search_request(eng_a.mapper())
    .unwrap();
    let several = SeveralIndexes::new(vec![("a", &eng_a), ("b", &eng_b)]).unwrap();
    let many = several.search(&req).unwrap();
    assert_eq!(many.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![10, 20]);

    for (q, word) in [("missing running", "running*"), ("missing tv", "tv*")] {
        let req = ParsedSearchRequest {
            query: q.into(),
            default_operator: DefaultOperator::And,
            prefix_last_term: true,
            explain: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(eng_a.mapper())
        .unwrap();
        let resp = several.search(&req).unwrap();
        assert!(resp.hits.is_empty(), "{q}");
        let nh = resp.no_hits.as_ref().expect("no_hits on SeveralIndexes");
        assert_eq!(
            nh.words.iter().find(|w| w.word == word).map(|w| w.documents),
            Some(1),
            "{q}: {nh:?}"
        );
        assert!(!nh.reason.contains(word), "{q}: {nh:?}");
    }
    let excl_many_req = ParsedSearchRequest {
        query: "-server running".into(),
        prefix_last_term: true,
        explain: true,
        ..ParsedSearchRequest::default()
    }
    .into_search_request(eng_a.mapper())
    .unwrap();
    let excl_many = several.search(&excl_many_req).unwrap();
    assert!(excl_many.hits.is_empty());
    let nh_em = excl_many.no_hits.as_ref().expect("no_hits for running -server");
    assert_eq!(nh_em.without_excluded, Some(1), "{nh_em:?}");
    assert_eq!(
        nh_em.words.iter().find(|w| w.word == "running*").map(|w| w.documents),
        Some(1),
        "{nh_em:?}"
    );
}

#[test]
fn prefix_last_term_falls_back_to_typos_when_prefix_matches_nothing() {
    use talonsearch_core::doc::DefaultOperator;
    use talonsearch_core::{IdsRequest, IndexSchema, SeveralIndexes};

    let dir = temp_dir("prefix_last_term_typo_fallback");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": {
            "id": "id",
            "title": "title",
            "body": "text",
            "secret": "private",
        }
    }))
    .unwrap();
    let engine = TalonEngine::open_or_create(&dir.0, schema.clone()).unwrap();
    let docs: Vec<serde_json::Value> = (1..=35)
        .map(|i| {
            serde_json::json!({
                "id": i,
                "title": if i == 1 { "Compound Microscope Pro" } else { "Student Microscope Kit" },
                "body": "Optical laboratory microscope with precision lenses",
                "secret": if i == 2 { "mikroscope private token" } else { "" },
            })
        })
        .collect();
    let parsed: Vec<DocInput> = docs
        .into_iter()
        .map(|v| engine.mapper().read_doc(v.as_object().unwrap()).unwrap())
        .collect();
    engine.upsert_batch_live(parsed).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let ask = |q: &str, default_and: bool| {
            let req = ParsedSearchRequest {
                query: q.into(),
                default_operator: if default_and {
                    DefaultOperator::And
                } else {
                    DefaultOperator::Or
                },
                prefix_last_term: true,
                allow_typos: true,
                suggest_spelling: true,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            engine.search(&req).unwrap()
        };

        // 1. Single-word trailing typo with 0 public prefix matches falls back to allow_typos + did_you_mean.
        //    Even though `mikroscope` exists in a `private` field, public search does not see it.
        let single = ask("mikroscope", false);
        assert_eq!(single.total_hits, 35, "flush={flush}: {single:?}");
        assert_eq!(single.did_you_mean.as_deref(), Some("microscope"), "flush={flush}");
        assert!(
            single.similar_words.iter().any(|s| s.word == "mikroscope"),
            "flush={flush}: {:?}",
            single.similar_words
        );

        // 2. Multi-word AND query where both earlier and trailing words are typos matches rank #1.
        let multi = ask("Compund Mikroscope", true);
        assert_eq!(multi.hits.first().map(|h| h.id), Some(1), "flush={flush}: {multi:?}");
        assert_eq!(multi.total_hits, 1, "flush={flush}");
        assert_eq!(multi.did_you_mean.as_deref(), Some("compound microscope"), "flush={flush}");
        assert!(
            multi.similar_words.iter().any(|s| s.word == "mikroscope"),
            "flush={flush}: {:?}",
            multi.similar_words
        );

        // 3. Valid trailing prefix (`micro`) stays a prefix (no typo/did_you_mean on tail),
        //    while earlier completed typo (`compund`) still gets corrected.
        let live_prefix = ask("compund micro", true);
        assert_eq!(live_prefix.hits.first().map(|h| h.id), Some(1), "flush={flush}");
        assert_eq!(live_prefix.did_you_mean.as_deref(), Some("compound micro"), "flush={flush}");
        assert!(
            live_prefix.similar_words.iter().all(|s| s.word != "micro"),
            "flush={flush}: {:?}",
            live_prefix.similar_words
        );

        // 4. Explicit trailing wildcard `*` (`prefer_exact: false`) stays untouched (no typo fallback).
        let explicit_wild = ask("mikroscope*", false);
        assert_eq!(explicit_wild.total_hits, 0, "flush={flush}");
        assert_eq!(explicit_wild.did_you_mean, None, "flush={flush}");
        assert!(explicit_wild.similar_words.is_empty(), "flush={flush}");

        // 5. `search_ids` and `first_hits` (`HitPages`) with `prefix_last_term: true` + `allow_typos: true`
        //    also fall back identically to `search` / `search_unclamped`.
        let (ids_req, ids_limit) = serde_json::from_value::<IdsRequest>(serde_json::json!({
            "q": "Compund Mikroscope",
            "default_operator": "and",
            "prefix_last_term": true,
            "allow_typos": true,
        }))
        .unwrap()
        .into_search(engine.mapper())
        .unwrap();
        let mut ids = engine.search_ids(&ids_req, ids_limit).unwrap();
        let mut got = Vec::new();
        while ids.left() > 0 {
            ids.read_numbers(&mut got);
        }
        assert_eq!(got, vec![1], "flush={flush}");
        let (paged_hits, _) = engine.first_hits(ids_req.clone(), None).unwrap();
        let unclamped_hits = engine.search_unclamped(&ids_req).unwrap().hits;
        assert_eq!(paged_hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1], "flush={flush}");
        assert_eq!(
            paged_hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            unclamped_hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            "flush={flush}"
        );

        // `mikroscope` with `prefix_last_term: true` + `allow_typos: true` returns the same 35 IDs
        // and `similar_words` for both `include_scores: false` and `include_scores: true`.
        let run_ids_json = |include_scores: bool| -> serde_json::Value {
            let (req, lim, scored) = serde_json::from_value::<IdsRequest>(serde_json::json!({
                "q": "mikroscope",
                "prefix_last_term": true,
                "allow_typos": true,
                "include_scores": include_scores,
            }))
            .unwrap()
            .into_search_with_scores(engine.mapper())
            .unwrap();
            assert_eq!(scored, include_scores);
            let mut found = if scored {
                engine.search_ids_scored(&req, lim).unwrap()
            } else {
                engine.search_ids(&req, lim).unwrap()
            };
            let mut bytes = Vec::new();
            while found.write_json(&mut bytes, usize::MAX).unwrap() {}
            serde_json::from_slice(&bytes).unwrap()
        };
        let unscored = run_ids_json(false);
        let scored = run_ids_json(true);
        let mut unscored_ids: Vec<u64> =
            unscored["ids"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap()).collect();
        let mut scored_ids: Vec<u64> =
            scored["ids"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap()).collect();
        unscored_ids.sort_unstable();
        scored_ids.sort_unstable();
        let expected_ids: Vec<u64> = (1..=35).collect();
        assert_eq!(unscored["total_hits"], 35, "flush={flush}");
        assert_eq!(scored["total_hits"], 35, "flush={flush}");
        assert_eq!(unscored_ids, expected_ids, "flush={flush}");
        assert_eq!(scored_ids, expected_ids, "flush={flush}");
        assert_eq!(scored["scores"].as_array().unwrap().len(), 35, "flush={flush}");
        assert_eq!(scored["similar_words"], unscored["similar_words"], "flush={flush}");
        assert!(
            scored["similar_words"].as_array().unwrap().iter().any(|s| s["word"] == "mikroscope"),
            "flush={flush}: {scored}"
        );
    }

    // 6. Multi-index `SeveralIndexes`: if another index HAS a prefix match for the tail, keep it as a
    //    prefix across all indexes; if neither index has one, fall back to typos/suggestions.
    let dir_b = temp_dir("prefix_last_term_typo_fallback_b");
    let eng_b = TalonEngine::open_or_create(&dir_b.0, schema).unwrap();
    let doc_b_val = serde_json::json!({
        "id": 100,
        "title": "Mikroscopist Handbook",
        "body": "Notes from a mikroscopist",
    });
    let doc_b = eng_b.mapper().read_doc(doc_b_val.as_object().unwrap()).unwrap();
    eng_b.upsert_live(doc_b).unwrap();
    let both = SeveralIndexes::new(vec![("a", &engine), ("b", &eng_b)]).unwrap();
    let req_b_matches = ParsedSearchRequest {
        query: "mikroscop".into(),
        prefix_last_term: true,
        allow_typos: true,
        suggest_spelling: true,
        ..ParsedSearchRequest::default()
    }
    .into_search_request(engine.mapper())
    .unwrap();
    let res_b = both.search(&req_b_matches).unwrap();
    assert_eq!(res_b.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![100]);
    assert_eq!(res_b.did_you_mean, None);

    // 7. Field-scoped masks (`@title`, `@text`) respect `field_mask` on both exact stems and prefixes
    //    across L0 and flushed segments.
    let field_dir = temp_dir("prefix_last_term_field_mask");
    let field_schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": {
            "id": "id",
            "title": "title",
            "code": "code",
            "body": "text",
        }
    }))
    .unwrap();
    let field_eng = TalonEngine::open_or_create(&field_dir.0, field_schema).unwrap();
    let mut field_docs: Vec<serde_json::Value> = (1..=35)
        .map(|i| {
            serde_json::json!({
                "id": i,
                "title": "Compound Microscope",
                "code": "LAB-100",
                "body": "Precision optical microscope",
            })
        })
        .collect();
    field_docs.push(serde_json::json!({
        "id": 36,
        "title": "Lab Notes",
        "code": "mikroscopist",
        "body": "mikroscope",
    }));
    field_docs.push(serde_json::json!({
        "id": 37,
        "title": "mikroscopes guide",
        "code": "LAB-200",
        "body": "general notes",
    }));
    let parsed_field: Vec<DocInput> = field_docs
        .into_iter()
        .map(|v| field_eng.mapper().read_doc(v.as_object().unwrap()).unwrap())
        .collect();
    field_eng.upsert_batch_live(parsed_field).unwrap();
    for flush in [false, true] {
        if flush {
            field_eng.flush_l0(1).unwrap();
        }
        // `@title mikroscope`: doc 36 only has `mikroscope`/`mikroscopist` in body/code; doc 37 has
        // `mikroscopist` in title so `@title mikroscope` must still match doc 37 as a live prefix.
        let req_title_live = ParsedSearchRequest {
            query: "@title mikroscope".into(),
            prefix_last_term: true,
            allow_typos: true,
            suggest_spelling: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(field_eng.mapper())
        .unwrap();
        let res_title_live = field_eng.search(&req_title_live).unwrap();
        assert_eq!(
            res_title_live.hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![37],
            "flush={flush}"
        );
    }
    // Delete doc 37 without compacting: now neither L0 nor the flushed segment has a live `title` match
    // for `mikroscope*` (doc 36 only has it in `code`/`body`), so `@title mikroscope` must demote!
    field_eng.delete_live(37).unwrap();
    let req_title_demoted = ParsedSearchRequest {
        query: "@title mikroscope".into(),
        prefix_last_term: true,
        allow_typos: true,
        suggest_spelling: true,
        ..ParsedSearchRequest::default()
    }
    .into_search_request(field_eng.mapper())
    .unwrap();
    let res_title_demoted = field_eng.search(&req_title_demoted).unwrap();
    assert_eq!(
        res_title_demoted.total_hits, 35,
        "deleted title prefix + body/code-only must demote"
    );
    assert!(res_title_demoted.similar_words.iter().any(|s| s.word == "mikroscope"));

    // Now delete doc 36 too (without compacting) and verify `@title mikroscope`, `@text mikroscope`,
    // and plain `mikroscope` all demote to typo/spelling fallback when the only flushed-segment doc
    // is tombstoned.
    field_eng.delete_live(36).unwrap();
    for q in ["@title mikroscope", "@text mikroscope", "mikroscope"] {
        let req = ParsedSearchRequest {
            query: q.into(),
            prefix_last_term: true,
            allow_typos: true,
            suggest_spelling: true,
            need_exact_total: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(field_eng.mapper())
        .unwrap();
        let baseline_req = ParsedSearchRequest {
            query: q.into(),
            prefix_last_term: false,
            allow_typos: true,
            suggest_spelling: true,
            need_exact_total: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(field_eng.mapper())
        .unwrap();
        let res = field_eng.search(&req).unwrap();
        let baseline = field_eng.search(&baseline_req).unwrap();
        assert_eq!(res.total_hits, 35, "q={q}: {res:?}");
        assert_eq!(res.total_hits, baseline.total_hits, "q={q}");
        assert_eq!(res.did_you_mean, baseline.did_you_mean, "q={q}");
        assert!(res.similar_words.iter().any(|s| s.word == "mikroscope"), "q={q}");
    }
    assert!(res_b.similar_words.is_empty(), "{:?}", res_b.similar_words);

    let req_neither = ParsedSearchRequest {
        query: "mikroscope".into(),
        prefix_last_term: true,
        allow_typos: true,
        suggest_spelling: true,
        ..ParsedSearchRequest::default()
    }
    .into_search_request(engine.mapper())
    .unwrap();
    let res_neither = both.search(&req_neither).unwrap();
    assert_eq!(res_neither.total_hits, 35);
    assert_eq!(res_neither.did_you_mean.as_deref(), Some("microscope"));
}

#[test]
fn private_text_fields_stay_isolated_unless_opted_in() {
    use talonsearch_core::{
        freeze, write_answer, CompleteBody, CompleteRequest, IdsRequest, IndexSchema, Mapped,
        SearchBody, SeveralIndexes,
    };

    let dir = temp_dir("private_text_fields");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": {
            "id": "id",
            "name": "title",
            "notes": "text",
            "internal_notes": "private",
            "internal_html": "private html",
            "sku": "code",
            "tag": "filter"
        }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema.clone()).unwrap();
    let raw_docs = [
        serde_json::json!({
            "id": 1,
            "name": "Blue Widget",
            "sku": "BW-100",
            "notes": "durable outdoor plastic widget",
            "internal_notes": "supplied by xylophonecorp margin secretalpha",
            "internal_html": "<p>confidential <b>quasarnotes</b> memo</p>",
            "tag": "hardware"
        }),
        serde_json::json!({
            "id": 2,
            "name": "Red Gasket",
            "sku": "RG-200",
            "notes": "rubber sealing gasket",
            "internal_notes": "regular vendor",
            "internal_html": "",
            "tag": "hardware"
        }),
    ];
    let docs: Vec<DocInput> = raw_docs
        .iter()
        .map(|v| engine.mapper().read_doc(v.as_object().unwrap()).unwrap())
        .collect();
    engine.upsert_batch_live(docs).unwrap();

    let reader = TalonEngine::open_read_only_live(&dir.0).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        for target in [&engine, &reader] {
            let ask = |body: serde_json::Value| -> serde_json::Value {
                let parsed: SearchBody = serde_json::from_value(body).unwrap();
                let req = parsed.into_search_request(target.mapper()).unwrap();
                let resp = target.search(&req).unwrap();
                let mut fast = Vec::new();
                write_answer(&mut fast, &resp, target.mapper());
                let from_fast = String::from_utf8(fast).unwrap();
                let from_serde = serde_json::to_string(&Mapped {
                    mapper: std::sync::Arc::clone(target.mapper()),
                    inner: resp,
                })
                .unwrap();
                assert_eq!(from_fast, from_serde, "write_answer and Mapped must agree");
                serde_json::from_str(&from_fast).unwrap()
            };

            // 1. Default (public) search cannot match private text or private HTML.
            let pub_miss = ask(serde_json::json!({
                "q": "secretalpha",
                "allow_typos": true,
                "suggest_spelling": true,
                "explain": true
            }));
            assert_eq!(pub_miss["hits"].as_array().unwrap().len(), 0, "flush={flush}");
            assert!(pub_miss.get("did_you_mean").is_none());
            assert!(pub_miss.get("similar_words").is_none());
            // Public no_hits must not reveal private field names.
            let not_searched = pub_miss["no_hits"]["not_searched"].as_array().unwrap();
            assert!(
                !not_searched.iter().any(|v| v == "internal_notes" || v == "internal_html"),
                "no_hits leaked private field name: {not_searched:?}"
            );

            // 2. Public typo & spelling suggestion must not see private vocabulary.
            let pub_typo = ask(serde_json::json!({
                "q": "xylophonecorq",
                "allow_typos": true,
                "suggest_spelling": true
            }));
            assert_eq!(pub_typo["hits"].as_array().unwrap().len(), 0);
            assert!(pub_typo.get("did_you_mean").is_none());
            assert!(pub_typo.get("similar_words").is_none());

            // 3. Public complete must not autocomplete private words.
            let pub_comp = target.complete(&CompleteRequest::new("secretal")).unwrap();
            assert!(pub_comp.completions.is_empty(), "public complete leaked: {pub_comp:?}");

            // 4. Public include_docs omits private fields while preserving public fields.
            let pub_hit = ask(serde_json::json!({ "q": "widget", "include_docs": true }));
            assert_eq!(pub_hit["hits"][0]["id"], 1);
            let pub_doc = pub_hit["hits"][0]["doc"].as_object().unwrap();
            assert_eq!(pub_doc["notes"], "durable outdoor plastic widget");
            assert!(!pub_doc.contains_key("internal_notes"));
            assert!(!pub_doc.contains_key("internal_html"));

            // 5. get_doc still returns the full stored document for backend ownership.
            let stored = target.get_doc(1).unwrap().unwrap();
            let stored_json = serde_json::to_value(Mapped {
                mapper: std::sync::Arc::clone(target.mapper()),
                inner: stored,
            })
            .unwrap();
            assert_eq!(
                stored_json["internal_notes"],
                "supplied by xylophonecorp margin secretalpha"
            );

            // 6. Opt-in include_private: true matches private text, private HTML (stripped),
            //    and cross-field AND (public + private), while keeping public `notes` intact.
            let priv_and = ask(serde_json::json!({
                "q": "widget secretalpha quasarnotes",
                "default_operator": "and",
                "include_private": true,
                "include_docs": true,
                "highlight": true
            }));
            assert_eq!(priv_and["hits"].as_array().unwrap().len(), 1, "flush={flush}");
            assert_eq!(priv_and["hits"][0]["id"], 1);
            let priv_doc = priv_and["hits"][0]["doc"].as_object().unwrap();
            assert_eq!(priv_doc["notes"], "durable outdoor plastic widget");
            assert_eq!(priv_doc["internal_notes"], "supplied by xylophonecorp margin secretalpha");
            assert_eq!(priv_doc["internal_html"], "<p>confidential <b>quasarnotes</b> memo</p>");
            assert!(priv_and["hits"][0]["snippet"]
                .as_str()
                .unwrap()
                .contains("<mark>secretalpha</mark>"));

            // 7. Opt-in include_private works for allow_typos, suggest_spelling, complete, search_ids.
            let priv_typo = ask(serde_json::json!({
                "q": "xylophonecorq",
                "allow_typos": true,
                "suggest_spelling": true,
                "include_private": true
            }));
            assert_eq!(priv_typo["hits"][0]["id"], 1);
            assert_eq!(priv_typo["did_you_mean"], "xylophonecorp");

            let comp_body: CompleteBody = serde_json::from_value(serde_json::json!({
                "q": "secretal",
                "include_private": true
            }))
            .unwrap();
            let priv_comp = target
                .complete(&comp_body.into_complete_request(target.mapper()).unwrap())
                .unwrap();
            assert_eq!(priv_comp.completions, vec!["secretalpha"]);

            let pub_ids: IdsRequest =
                serde_json::from_value(serde_json::json!({ "q": "secretalpha" })).unwrap();
            let (req_pub, lim) = pub_ids.into_search(target.mapper()).unwrap();
            let mut buf = Vec::new();
            target.search_ids(&req_pub, lim).unwrap().write_json(&mut buf, usize::MAX).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
            assert_eq!(v["total_hits"], 0);

            let priv_ids: IdsRequest = serde_json::from_value(serde_json::json!({
                "q": "secretalpha",
                "include_private": true
            }))
            .unwrap();
            let (req_priv, lim) = priv_ids.into_search(target.mapper()).unwrap();
            buf.clear();
            target.search_ids(&req_priv, lim).unwrap().write_json(&mut buf, usize::MAX).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
            assert_eq!(v["total_hits"], 1);
        }
    }

    // 8. SeveralIndexes respects include_private on search and complete.
    let dir2 = temp_dir("private_text_fields_b");
    let eng2 = TalonEngine::create_empty(&dir2.0, schema.clone()).unwrap();
    let many = SeveralIndexes::new(vec![("a", &engine), ("b", &eng2)]).unwrap();
    let req_pub: SearchBody =
        serde_json::from_value(serde_json::json!({ "q": "secretalpha" })).unwrap();
    assert!(many
        .search(&req_pub.into_search_request(many.mapper()).unwrap())
        .unwrap()
        .hits
        .is_empty());
    let req_priv: SearchBody = serde_json::from_value(serde_json::json!({
        "q": "secretalpha",
        "include_private": true,
        "include_docs": true
    }))
    .unwrap();
    let found_many = many.search(&req_priv.into_search_request(many.mapper()).unwrap()).unwrap();
    assert_eq!(found_many.hits.len(), 1);
    assert_eq!(found_many.hits[0].doc.as_ref().unwrap().body, "durable outdoor plastic widget");

    // 9. freeze() and foreign_file() handle private/ cleanly.
    assert_eq!(talonsearch_core::foreign_file(&dir.0, false).unwrap(), None);
    let frozen_dir = temp_dir("private_text_fields_frozen");
    let frozen = freeze::freeze(&dir.0, &frozen_dir.0).unwrap();
    assert_eq!(frozen.documents, 2);
    assert!(frozen.files.iter().any(|p| p.starts_with("private")));

    // 10. Deleting a document removes it from both public and private views.
    engine.delete_live(1).unwrap();
    let after_del: SearchBody = serde_json::from_value(serde_json::json!({
        "q": "secretalpha",
        "include_private": true
    }))
    .unwrap();
    assert!(engine
        .search(&after_del.into_search_request(engine.mapper()).unwrap())
        .unwrap()
        .hits
        .is_empty());

    // 11. `first_hits` / `next_hits` honor `include_private: true` and hydrate primary+private docs.
    let page_dir = temp_dir("private_text_fields_pages");
    let page_eng = TalonEngine::create_empty(&page_dir.0, schema.clone()).unwrap();
    let page_docs = page_eng
        .mapper()
        .parse_docs(
            serde_json::to_vec(&serde_json::json!([
                {"id": 1, "name": "One", "notes": "pub one", "internal_notes": "privtoken alpha"},
                {"id": 2, "name": "Two", "notes": "pub two", "internal_notes": "privtoken beta"},
                {"id": 3, "name": "Three", "notes": "pub three", "internal_notes": "privtoken gamma"}
            ]))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
    page_eng.upsert_batch_live(page_docs).unwrap();
    let priv_page_req = SearchRequest {
        query: QueryKind::Terms {
            terms: vec!["privtoken".into()],
            require_all: true,
            field_mask: FieldMask::All,
            highlight: false,
        },
        include_docs: true,
        include_private: true,
        ..Default::default()
    };
    let (mut all_paged, mut next) = page_eng.first_hits(priv_page_req.clone(), Some(2)).unwrap();
    while let Some(pages) = next {
        let (more, rest) = page_eng.next_hits(pages).unwrap();
        all_paged.extend(more);
        next = rest;
    }
    assert_eq!(all_paged.len(), 2);
    for h in &all_paged {
        let d = h.doc.as_ref().expect("hydrated doc");
        assert!(d.body.starts_with("pub "), "primary body must stay intact: {}", d.body);
        assert!(d.extra.contains("privtoken"), "private field must be present: {}", d.extra);
    }
    let (all_three, _) = page_eng.first_hits(priv_page_req, None).unwrap();
    assert_eq!(all_three.len(), 3);

    // 12. `Deadline::with_most_bytes` is enforced during private `include_docs` hydration across
    //     `search`, `search_now`, `search_unclamped`, and `SeveralIndexes::search`.
    let big_dir = temp_dir("private_text_fields_budget");
    let big_eng = TalonEngine::create_empty(&big_dir.0, schema.clone()).unwrap();
    let pad = "x".repeat(4_096);
    let big_docs = big_eng
        .mapper()
        .parse_docs(
            serde_json::to_vec(&serde_json::json!([
                {"id": 1, "name": "Big 1", "notes": pad, "internal_notes": "budgetneedle"},
                {"id": 2, "name": "Big 2", "notes": pad, "internal_notes": "budgetneedle"},
                {"id": 3, "name": "Big 3", "notes": pad, "internal_notes": "budgetneedle"}
            ]))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
    big_eng.upsert_batch_live(big_docs).unwrap();
    let budgeted_req = || SearchRequest {
        query: QueryKind::Terms {
            terms: vec!["budgetneedle".into()],
            require_all: true,
            field_mask: FieldMask::All,
            highlight: false,
        },
        include_docs: true,
        include_private: true,
        deadline: Some(talonsearch_core::Deadline::after(2_000).with_most_bytes(4_096)),
        ..Default::default()
    };
    let err = big_eng.search(&budgeted_req()).unwrap_err();
    assert!(talonsearch_core::is_answer_too_large(&err), "search: {err}");
    let err = big_eng.search_unclamped(&budgeted_req()).unwrap_err();
    assert!(talonsearch_core::is_answer_too_large(&err), "search_unclamped: {err}");
    let now_fn = big_eng.search_now().unwrap();
    let err = now_fn(&budgeted_req()).unwrap_err();
    assert!(talonsearch_core::is_answer_too_large(&err), "search_now: {err}");
    let many_big = SeveralIndexes::new(vec![("big", &big_eng)]).unwrap();
    let err = many_big.search(&budgeted_req()).unwrap_err();
    assert!(talonsearch_core::is_answer_too_large(&err), "SeveralIndexes::search: {err}");

    // 13. Concurrent `freeze()` under live in-place updates captures one consistent moment across
    //     primary and `private/` views.
    let live_dir = temp_dir("private_text_fields_live_freeze");
    let live_eng = std::sync::Arc::new(TalonEngine::create_empty(&live_dir.0, schema).unwrap());
    let writer = std::sync::Arc::clone(&live_eng);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_w = std::sync::Arc::clone(&stop);
    let t = std::thread::spawn(move || {
        for round in 1u64..=60 {
            if stop_w.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let docs = writer
                .mapper()
                .parse_docs(
                    serde_json::to_vec(&serde_json::json!([
                        {"id": 1, "name": format!("roundpub{round}"), "notes": "ok", "internal_notes": format!("roundpriv{round}")},
                        {"id": round + 1, "name": format!("extra{round}"), "notes": "ok", "internal_notes": format!("privextra{round}")}
                    ]))
                    .unwrap()
                    .as_slice(),
                )
                .unwrap();
            writer.upsert_batch_live(docs).unwrap();
        }
    });
    for i in 0..4 {
        let snap_dir = temp_dir(&format!("private_text_fields_live_snap_{i}"));
        let frozen = freeze::freeze(&live_dir.0, &snap_dir.0).unwrap();
        let ro = TalonEngine::open_read_only_live(&snap_dir.0).unwrap();
        assert_eq!(ro.sizes().documents, frozen.documents);
        let priv_ro = TalonEngine::open_read_only_live(&snap_dir.0.join("private")).unwrap();
        assert_eq!(priv_ro.sizes().documents, frozen.documents);
        if let Some(d1) = ro.get_doc(1).unwrap() {
            let round = d1.title.strip_prefix("roundpub").expect("roundpubN");
            let req = SearchRequest {
                query: QueryKind::Terms {
                    terms: vec![format!("roundpriv{round}")],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                include_private: true,
                include_docs: true,
                ..Default::default()
            };
            let found = ro.search(&req).unwrap();
            assert_eq!(found.hits.len(), 1, "frozen private view must match primary round {round}");
            assert_eq!(found.hits[0].doc.as_ref().unwrap().title, d1.title);
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    t.join().unwrap();
}

#[test]
fn prefix_last_term_typo_fallback_respects_filter_and_isolates_tenants() {
    let dir = temp_dir("prefix_last_term_filter_isolation");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": { "shop": "customer", "title": "title", "body": "text" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let mut docs = Vec::new();
    for id in 1..=35 {
        docs.push(serde_json::json!({
            "id": id,
            "shop": 1,
            "title": format!("Compound Microscope {id}"),
            "body": "optical instrument for lab work"
        }));
    }
    // Tenant 2 owns the misspelled word and a prefix extension of it.
    docs.push(serde_json::json!({
        "id": 100,
        "shop": 2,
        "title": "Mikroscope Manual",
        "body": "mikroscopist notes"
    }));
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    let assert_tenant_1_falls_back = |stage: &str| {
        let with_prefix: talonsearch_core::SearchBody = serde_json::from_value(serde_json::json!({
            "q": "mikroscope",
            "filter": { "shop": 1 },
            "prefix_last_term": true,
            "allow_typos": true,
            "suggest_spelling": true,
            "limit": 5
        }))
        .unwrap();
        let without_prefix: talonsearch_core::SearchBody =
            serde_json::from_value(serde_json::json!({
                "q": "mikroscope",
                "filter": { "shop": 1 },
                "prefix_last_term": false,
                "allow_typos": true,
                "suggest_spelling": true,
                "limit": 5
            }))
            .unwrap();
        let got =
            engine.search(&with_prefix.into_search_request(engine.mapper()).unwrap()).unwrap();
        let expected =
            engine.search(&without_prefix.into_search_request(engine.mapper()).unwrap()).unwrap();
        assert!(!got.hits.is_empty(), "{stage}: tenant 1 must fall back to microscope");
        assert_eq!(
            got.hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            expected.hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            "{stage}: hits must match prefix_last_term: false"
        );
        assert_eq!(got.did_you_mean, expected.did_you_mean, "{stage}: did_you_mean mismatch");
    };

    // 1. L0 memtable only
    assert_tenant_1_falls_back("l0");

    // 2. Flushed segment
    engine.flush_l0(1).unwrap();
    assert_tenant_1_falls_back("flushed");
}

#[test]
fn highlight_escape_html_escapes_document_text_and_preserves_tags() {
    use talonsearch_core::SearchBody;

    let docs = [
        doc(
            1,
            r#"<script>alert("x")</script> & 'quoted'"#,
            "",
            r#"<script>alert("x")</script> & 'quoted'"#,
        ),
        doc(
            2,
            r#"<b>Safe & "clean"</b>"#,
            "",
            "Intro <i>tag</i> & 'apostrophe' with matching needle here",
        ),
    ];
    in_memory_and_saved("escape_html", &docs, |engine| {
        // Default (`highlight_escape_html: false`) stays raw.
        let raw_hits = search(engine, "alert");
        assert_eq!(raw_hits.len(), 1);
        assert_eq!(
            raw_hits[0].highlighted_title.as_deref(),
            Some(r#"<script><mark>alert</mark>("x")</script> & 'quoted'"#)
        );
        assert_eq!(
            raw_hits[0].snippet.as_deref(),
            Some(r#"<script><mark>alert</mark>("x")</script> & 'quoted'"#)
        );

        // `highlight_escape_html: true` escapes `<`, `>`, `&`, `"`, `'` while leaving `<mark>`/`</mark>` raw.
        let esc_req =
            ParsedSearchRequest { highlight_escape_html: true, ..ParsedSearchRequest::default() };
        let esc_hits = search_with(engine, "alert", esc_req);
        assert_eq!(esc_hits.len(), 1);
        let expected_default =
            "&lt;script&gt;<mark>alert</mark>(&quot;x&quot;)&lt;/script&gt; &amp; &#39;quoted&#39;";
        assert_eq!(esc_hits[0].highlighted_title.as_deref(), Some(expected_default));
        assert_eq!(esc_hits[0].snippet.as_deref(), Some(expected_default));

        // Custom `highlight_pre` and `highlight_post` remain unescaped in both title and snippet.
        let custom_req = ParsedSearchRequest {
            highlight_pre: Some(r#"<span class="hl">"#.into()),
            highlight_post: Some("</span>".into()),
            highlight_escape_html: true,
            ..ParsedSearchRequest::default()
        };
        let custom_hits = search_with(engine, "alert", custom_req);
        let expected_custom = r#"&lt;script&gt;<span class="hl">alert</span>(&quot;x&quot;)&lt;/script&gt; &amp; &#39;quoted&#39;"#;
        assert_eq!(custom_hits[0].highlighted_title.as_deref(), Some(expected_custom));
        assert_eq!(custom_hits[0].snippet.as_deref(), Some(expected_custom));

        // Unmatched title still escapes when match is only in body, and opening snippet escapes when match is only in title.
        let body_only = search_with(
            engine,
            "needle",
            ParsedSearchRequest { highlight_escape_html: true, ..ParsedSearchRequest::default() },
        );
        assert_eq!(
            body_only[0].highlighted_title.as_deref(),
            Some("&lt;b&gt;Safe &amp; &quot;clean&quot;&lt;/b&gt;")
        );
        assert_eq!(
            body_only[0].snippet.as_deref(),
            Some("Intro &lt;i&gt;tag&lt;/i&gt; &amp; &#39;apostrophe&#39; with matching <mark>needle</mark> here")
        );

        let title_only = search_with(
            engine,
            "clean",
            ParsedSearchRequest { highlight_escape_html: true, ..ParsedSearchRequest::default() },
        );
        assert_eq!(
            title_only[0].highlighted_title.as_deref(),
            Some("&lt;b&gt;Safe &amp; &quot;<mark>clean</mark>&quot;&lt;/b&gt;")
        );
        assert_eq!(
            title_only[0].snippet.as_deref(),
            Some(
                "Intro &lt;i&gt;tag&lt;/i&gt; &amp; &#39;apostrophe&#39; with matching needle here"
            )
        );

        // `SearchBody` JSON deserialization forwards `highlight_escape_html` for both text and structured queries.
        for body in [
            serde_json::json!({
                "q": "alert",
                "highlight": true,
                "highlight_escape_html": true
            }),
            serde_json::json!({
                "query": { "kind": "terms", "terms": ["alert"], "highlight": true },
                "highlight_escape_html": true
            }),
        ] {
            let parsed: SearchBody = serde_json::from_value(body).unwrap();
            let req = parsed.into_search_request(engine.mapper()).unwrap();
            let hits = engine.search(&req).unwrap().hits;
            assert_eq!(hits[0].highlighted_title.as_deref(), Some(expected_default));
            assert_eq!(hits[0].snippet.as_deref(), Some(expected_default));
        }
    });
}

#[test]
fn infix_terms_mixed_length_tokens_fallback_to_exact_stem() {
    let docs = [
        doc(1, "a.queen", "I-9", "Contact a queen or mcqueen about form I-9."),
        doc(2, "lamp queen", "ID-90", "A lamp beside queen without standalone digit nine."),
        doc(3, "a solo", "I-8", "Just a standalone letter, e, and roman i."),
        doc(4, "queen only", "Q-9", "Only queen, café, and digit 9 appear here."),
        doc(5, "中国 queen", "C-1", "Multibyte single char 中 inside 中国 with queen."),
    ];

    let infix_terms =
        |needles: &[&str], require_all: bool, field_mask: FieldMask, highlight: bool| {
            QueryKind::InfixTerms {
                needles: needles.iter().map(|&s| s.to_owned()).collect(),
                require_all,
                field_mask,
                highlight,
            }
        };

    let collect_ids = |engine: &TalonEngine, req: &SearchRequest| -> Vec<u64> {
        let mut ids: Vec<u64> =
            engine.search(req).unwrap().hits.into_iter().map(|h| h.id).collect();
        ids.sort_unstable();
        let mut stream_ids = Vec::new();
        let mut reader = engine.search_ids(req, None).unwrap();
        while reader.left() > 0 {
            reader.read_numbers(&mut stream_ids);
        }
        stream_ids.sort_unstable();
        assert_eq!(ids, stream_ids, "search_ids must match search for {:?}", req.query);
        ids
    };

    in_memory_and_saved("infix_mixed", &docs, |engine| {
        // 1. Mixed 1-char + 2+ char AND: "a" + "queen" matches "a.queen" (doc 1) and doc 2 (body
        //    has standalone "A" + "queen"), NOT doc 4 ("queen only" without standalone "a").
        let req_aq = SearchRequest {
            query: infix_terms(&["a", "queen"], true, FieldMask::All, true),
            ..Default::default()
        };
        assert_eq!(collect_ids(engine, &req_aq), [1, 2]);
        let hits = engine.search(&req_aq).unwrap().hits;
        let hit1 = hits.iter().find(|h| h.id == 1).unwrap();
        assert_eq!(hit1.highlighted_title.as_deref(), Some("<mark>a</mark>.<mark>queen</mark>"));
        let hit2 = hits.iter().find(|h| h.id == 2).unwrap();
        // `lamp` contains 'a' as a substring, so it must NOT be marked by exact-stem fallback `a`.
        assert_eq!(hit2.highlighted_title.as_deref(), Some("lamp <mark>queen</mark>"));
        assert!(
            hit2.snippet.as_deref().unwrap().contains("<mark>A</mark> lamp"),
            "body standalone `A` should be marked without marking `lamp`: {:?}",
            hit2.snippet
        );

        // 2. Title-only field mask: doc 1 has "a.queen" in title; doc 2 only has "lamp queen"
        //    in title ("A" is in body), so only doc 1 matches.
        let req_title = SearchRequest {
            query: infix_terms(&["a", "queen"], true, FieldMask::Title, true),
            ..Default::default()
        };
        assert_eq!(collect_ids(engine, &req_title), [1]);

        // 3. Field weights: zeroing body weight excludes doc 2 (whose only "a" is in body).
        let req_weighted = SearchRequest {
            query: infix_terms(&["a", "queen"], true, FieldMask::All, true),
            field_weights: Some(FieldWeights { title: 1.0, heading: 1.0, code: 1.0, body: 0.0 }),
            ..Default::default()
        };
        assert_eq!(collect_ids(engine, &req_weighted), [1]);

        // 4. Both 1-char needles: "i" + "9" matches "I-9" (doc 1), not "I-8" (doc 3) or "Q-9" (doc 4).
        let req_i9 = SearchRequest {
            query: infix_terms(&["I", "9"], true, FieldMask::Code, true),
            ..Default::default()
        };
        assert_eq!(collect_ids(engine, &req_i9), [1]);
        let hit_i9 = &engine.search(&req_i9).unwrap().hits[0];
        assert_eq!(hit_i9.snippet.as_deref(), Some("<mark>I</mark>-<mark>9</mark>"));

        // 5. OR mode (`require_all: false`): "a" | "ueen" matches docs with exact "a" or `*ueen*`.
        let req_or = SearchRequest {
            query: infix_terms(&["a", "ueen"], false, FieldMask::Title, true),
            ..Default::default()
        };
        assert_eq!(collect_ids(engine, &req_or), [1, 2, 3, 4, 5]);
        let hits_or = engine.search(&req_or).unwrap().hits;
        let hit3 = hits_or.iter().find(|h| h.id == 3).unwrap();
        assert_eq!(hit3.highlighted_title.as_deref(), Some("<mark>a</mark> solo"));

        // 6. Empty needles: AND with "" returns 0 hits; OR ignores "" and matches the rest.
        let req_empty_and = SearchRequest {
            query: infix_terms(&["", "queen"], true, FieldMask::All, false),
            ..Default::default()
        };
        assert_eq!(collect_ids(engine, &req_empty_and), [] as [u64; 0]);
        let req_empty_or = SearchRequest {
            query: infix_terms(&["", "a"], false, FieldMask::Title, true),
            ..Default::default()
        };
        assert_eq!(collect_ids(engine, &req_empty_or), [1, 3]);

        // 7. Single-needle `QueryKind::Infix` preserves existing 0-hit behavior for 1-byte needles.
        let req_single_infix = SearchRequest {
            query: QueryKind::Infix {
                needle: "a".into(),
                field_mask: FieldMask::All,
                highlight: false,
            },
            ..Default::default()
        };
        assert_eq!(collect_ids(engine, &req_single_infix), [] as [u64; 0]);

        // 8. Byte-length threshold applies after case and accent folding: multibyte `"中"` stays
        //    3 bytes (bigram infix), while `"é"` folds to 1-byte `"e"` (exact-stem: matches
        //    standalone `e` in doc 3, excludes `café` in doc 4).
        let req_cjk = SearchRequest {
            query: infix_terms(&["中", "ueen"], true, FieldMask::Title, true),
            ..Default::default()
        };
        assert_eq!(collect_ids(engine, &req_cjk), [5]);
        let req_accent = SearchRequest {
            query: infix_terms(&["é"], true, FieldMask::Body, true),
            ..Default::default()
        };
        assert_eq!(collect_ids(engine, &req_accent), [3]);
        let hit_accent = &engine.search(&req_accent).unwrap().hits[0];
        assert!(
            hit_accent.snippet.as_deref().unwrap().contains("<mark>e</mark>"),
            "accent-folded 1-byte needle `é` should highlight standalone `e`: {:?}",
            hit_accent.snippet
        );

        // 9. Combined query containing mixed-length `InfixTerms` (all, none, highlight).
        let req_combined = SearchRequest {
            query: QueryKind::Combined {
                all: vec![infix_terms(&["a", "ueen"], true, FieldMask::All, false)],
                any: vec![],
                none: vec![infix_terms(&["i", "9"], true, FieldMask::Code, false)],
                prefer: vec![],
                highlight: true,
            },
            ..Default::default()
        };
        assert_eq!(collect_ids(engine, &req_combined), [2]);
        let hit_comb = &engine.search(&req_combined).unwrap().hits[0];
        assert_eq!(hit_comb.highlighted_title.as_deref(), Some("lamp <mark>queen</mark>"));
        assert!(
            hit_comb.snippet.as_deref().unwrap().contains("<mark>A</mark> lamp"),
            "combined highlight must mark exact `A` without marking `lamp`: {:?}",
            hit_comb.snippet
        );

        // 10. `no_hits` explanation reports accurate counts for 1-byte exact needles.
        let req_no_hits = SearchRequest {
            query: infix_terms(&["a", "zzzz"], true, FieldMask::Title, false),
            explain: true,
            ..Default::default()
        };
        let resp = engine.search(&req_no_hits).unwrap();
        assert!(resp.hits.is_empty());
        let why = resp.no_hits.expect("no_hits explanation");
        assert_eq!(why.words.len(), 2);
        assert_eq!(why.words[0].word, "=a");
        assert_eq!(why.words[0].documents, 2);
        assert_eq!(why.words[1].word, "*zzzz*");
        assert_eq!(why.words[1].documents, 0);
        assert!(why.reason.contains("`*zzzz*`"), "unexpected reason: {}", why.reason);
        assert!(!why.reason.contains("`=a`"), "unexpected blame for `=a`: {}", why.reason);
    });

    // 11. Multi-segment + live L0 split parity (seg 0 + seg 1 + L0).
    let split_dir = temp_dir("infix_mixed_multi_seg");
    let split_eng = TalonEngine::create_empty(&split_dir.0, IndexSchema::default()).unwrap();
    split_eng.upsert_batch_live(docs[..2].to_vec()).unwrap();
    split_eng.flush_l0(1).unwrap();
    split_eng.upsert_batch_live(docs[2..4].to_vec()).unwrap();
    split_eng.flush_l0(1).unwrap();
    split_eng.upsert_batch_live(docs[4..].to_vec()).unwrap();
    assert_eq!(
        collect_ids(
            &split_eng,
            &SearchRequest {
                query: infix_terms(&["a", "queen"], true, FieldMask::All, true),
                ..Default::default()
            }
        ),
        [1, 2]
    );
    assert_eq!(
        collect_ids(
            &split_eng,
            &SearchRequest {
                query: infix_terms(&["a", "ueen"], false, FieldMask::Title, true),
                ..Default::default()
            }
        ),
        [1, 2, 3, 4, 5]
    );

    // 12. `SeveralIndexes` parity (split across two indexes, both L0 and flushed, AND/OR + highlight).
    let dir_a = temp_dir("infix_mixed_many_a");
    let dir_b = temp_dir("infix_mixed_many_b");
    let eng_a = TalonEngine::create_empty(&dir_a.0, IndexSchema::default()).unwrap();
    let eng_b = TalonEngine::create_empty(&dir_b.0, IndexSchema::default()).unwrap();
    eng_a.upsert_batch_live(docs[..2].to_vec()).unwrap();
    eng_b.upsert_batch_live(docs[2..].to_vec()).unwrap();
    for flush in [false, true] {
        if flush {
            eng_a.flush_l0(1).unwrap();
            eng_b.flush_l0(1).unwrap();
        }
        let many = SeveralIndexes::new(vec![("a", &eng_a), ("b", &eng_b)]).unwrap();
        for req in [
            SearchRequest {
                query: infix_terms(&["a", "queen"], true, FieldMask::All, true),
                ..Default::default()
            },
            SearchRequest {
                query: infix_terms(&["i", "9"], true, FieldMask::Code, true),
                ..Default::default()
            },
            SearchRequest {
                query: infix_terms(&["a", "ueen"], false, FieldMask::Title, true),
                ..Default::default()
            },
            SearchRequest {
                query: QueryKind::Combined {
                    all: vec![infix_terms(&["a", "ueen"], true, FieldMask::All, false)],
                    any: vec![],
                    none: vec![],
                    prefer: vec![],
                    highlight: true,
                },
                ..Default::default()
            },
        ] {
            let res = many.search(&req).unwrap();
            let mut ids: Vec<u64> = res.hits.iter().map(|h| h.id).collect();
            ids.sort_unstable();
            match &req.query {
                QueryKind::InfixTerms { needles, require_all: true, .. } if needles[0] == "a" => {
                    assert_eq!(ids, [1, 2]);
                    let h1 = res.hits.iter().find(|h| h.id == 1).unwrap();
                    assert_eq!(
                        h1.highlighted_title.as_deref(),
                        Some("<mark>a</mark>.<mark>queen</mark>")
                    );
                }
                QueryKind::InfixTerms { require_all: true, .. } => {
                    assert_eq!(ids, [1]);
                    assert_eq!(
                        res.hits[0].snippet.as_deref(),
                        Some("<mark>I</mark>-<mark>9</mark>")
                    );
                }
                QueryKind::InfixTerms { require_all: false, .. } => {
                    assert_eq!(ids, [1, 2, 3, 4, 5]);
                }
                QueryKind::Combined { .. } => {
                    assert_eq!(ids, [1, 2]);
                }
                _ => unreachable!(),
            }
        }
    }
}

#[test]
fn infix_terms_no_hits_combined_synonym_clause_order() {
    let dir = temp_dir("infix_mixed_no_hits_syn");
    let schema = IndexSchema {
        synonyms: vec![vec!["v".into(), "volt".into()]].into(),
        ..IndexSchema::default()
    };
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    engine.upsert_batch_live(vec![doc(1, "volt cell", "", "volt cell")]).unwrap();

    let plain_v = QueryKind::Terms {
        terms: vec!["v".into()],
        require_all: true,
        field_mask: FieldMask::All,
        highlight: false,
    };
    let infix_v_cell = QueryKind::InfixTerms {
        needles: vec!["v".into(), "cell".into()],
        require_all: true,
        field_mask: FieldMask::All,
        highlight: false,
    };

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        for all in [
            vec![plain_v.clone(), infix_v_cell.clone()],
            vec![infix_v_cell.clone(), plain_v.clone()],
        ] {
            let req = SearchRequest {
                query: QueryKind::Combined {
                    all,
                    any: vec![],
                    none: vec![],
                    prefer: vec![],
                    highlight: false,
                },
                explain: true,
                ..Default::default()
            };
            let resp = engine.search(&req).unwrap();
            assert_eq!(resp.hits.len(), 0);
            let why = resp.no_hits.expect("no_hits explanation");
            let count_of = |label: &str| {
                why.words
                    .iter()
                    .find(|w| w.word == label)
                    .unwrap_or_else(|| panic!("missing `{label}` in {:?}", why.words))
                    .documents
            };
            assert_eq!(count_of("v"), 1, "plain Terms `v` must expand synonym `volt`: {why:?}");
            assert_eq!(
                count_of("=v"),
                0,
                "1-byte InfixTerms `v` must not expand synonyms: {why:?}"
            );
            assert_eq!(count_of("*cell*"), 1, "{why:?}");
            assert!(why.reason.contains("`=v`"), "must blame missing `=v`: {}", why.reason);
            assert!(!why.reason.contains("`v`"), "must not blame plain `v`: {}", why.reason);
        }
    }
}

#[test]
fn infix_terms_no_hits_combined_single_infix_clause_order() {
    let dir = temp_dir("infix_mixed_no_hits_single_infix");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    engine.upsert_batch_live(vec![doc(1, "v cell", "", "v cell")]).unwrap();

    let infix_v_cell = QueryKind::InfixTerms {
        needles: vec!["v".into(), "cell".into()],
        require_all: true,
        field_mask: FieldMask::All,
        highlight: false,
    };
    let single_infix_v =
        QueryKind::Infix { needle: "v".into(), field_mask: FieldMask::All, highlight: false };

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        for all in [
            vec![infix_v_cell.clone(), single_infix_v.clone()],
            vec![single_infix_v.clone(), infix_v_cell.clone()],
        ] {
            let req = SearchRequest {
                query: QueryKind::Combined {
                    all,
                    any: vec![],
                    none: vec![],
                    prefer: vec![],
                    highlight: false,
                },
                explain: true,
                ..Default::default()
            };
            let resp = engine.search(&req).unwrap();
            assert_eq!(resp.hits.len(), 0);
            let why = resp.no_hits.expect("no_hits explanation");
            let count_of = |label: &str| {
                why.words
                    .iter()
                    .find(|w| w.word == label)
                    .unwrap_or_else(|| panic!("missing `{label}` in {:?}", why.words))
                    .documents
            };
            assert_eq!(count_of("=v"), 1, "1-byte InfixTerms `=v` must match `v`: {why:?}");
            assert_eq!(count_of("*cell*"), 1, "{why:?}");
            assert_eq!(count_of("*v*"), 0, "single-needle Infix `*v*` must report 0: {why:?}");
            assert!(why.reason.contains("`*v*`"), "must blame missing `*v*`: {}", why.reason);
            assert!(!why.reason.contains("`=v`"), "must not blame exact `=v`: {}", why.reason);
        }
    }
}

#[test]
fn primary_id_filter_works_for_numeric_text_and_several_indexes() {
    use talonsearch_core::{CompleteBody, IdsRequest, IndexSchema, SearchBody, SeveralIndexes};

    // 1. Numeric IDs (L0 + flushed segment), combined with customer & own filters.
    let dir = temp_dir("primary_id_filter_num");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": {
            "id": "id",
            "title": "title",
            "body": "text",
            "shop": "customer",
            "tag": "filter",
        }
    }))
    .unwrap();
    let engine = TalonEngine::open_or_create(&dir.0, schema).unwrap();
    let docs: Vec<DocInput> = [
        serde_json::json!({"id": 1, "title": "Blue mug", "body": "ceramic", "shop": 7, "tag": "a"}),
        serde_json::json!({"id": 2, "title": "Red mug", "body": "ceramic", "shop": 7, "tag": "b"}),
        serde_json::json!({"id": 3, "title": "Green mug", "body": "ceramic", "shop": 8, "tag": "a"}),
        serde_json::json!({"id": 4, "title": "Yellow mug", "body": "ceramic", "shop": 7, "tag": "a"}),
    ]
    .into_iter()
    .map(|v| engine.mapper().read_doc(v.as_object().unwrap()).unwrap())
    .collect();
    engine.upsert_batch_live(docs).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let search_ids = |filter: serde_json::Value| -> Vec<u64> {
            let body: SearchBody = serde_json::from_value(serde_json::json!({
                "q": "mug",
                "filter": filter,
                "sort": ["id"]
            }))
            .unwrap();
            let req = body.into_search_request(engine.mapper()).unwrap();
            engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect()
        };
        assert_eq!(search_ids(serde_json::json!({ "id": 2 })), vec![2], "flush={flush}");
        assert_eq!(search_ids(serde_json::json!({ "id": [4, 1] })), vec![1, 4], "flush={flush}");
        assert_eq!(search_ids(serde_json::json!({ "id": [] })), Vec::<u64>::new(), "flush={flush}");
        assert_eq!(
            search_ids(serde_json::json!({ "id": { "not": 2 } })),
            vec![1, 3, 4],
            "flush={flush}"
        );
        assert_eq!(
            search_ids(serde_json::json!({ "id": { "not": [1, 3] } })),
            vec![2, 4],
            "flush={flush}"
        );
        assert_eq!(
            search_ids(serde_json::json!({ "id": { "not": [] } })),
            vec![1, 2, 3, 4],
            "flush={flush}"
        );
        assert_eq!(
            search_ids(serde_json::json!({ "id": { "not": 1 }, "shop": 7, "tag": "a" })),
            vec![4],
            "flush={flush}"
        );
        assert_eq!(
            search_ids(serde_json::json!({ "id": [1, 2, 3], "shop": 7 })),
            vec![1, 2],
            "flush={flush}"
        );

        // `search_ids` honors primary `id` filter too.
        let (ids_req, lim) = serde_json::from_value::<IdsRequest>(serde_json::json!({
            "q": "mug",
            "filter": { "id": { "not": [2, 4] } }
        }))
        .unwrap()
        .into_search(engine.mapper())
        .unwrap();
        let mut found = engine.search_ids(&ids_req, lim).unwrap();
        let mut out = Vec::new();
        while found.left() > 0 {
            found.read_numbers(&mut out);
        }
        assert_eq!(out, vec![1, 3], "flush={flush}");
    }

    // Invalid primary ID filter shapes are rejected cleanly.
    for bad in [
        serde_json::json!({ "id": {} }),
        serde_json::json!({ "id": { "min": 1 } }),
        serde_json::json!({ "id": null }),
        serde_json::json!({ "id": "abc" }),
    ] {
        assert!(engine.mapper().read_filter(bad.clone()).is_err(), "expected error for {bad}");
    }

    // 2. Custom-named `text_id` across two `SeveralIndexes` engines (each has its own random `IdKey`).
    let text_schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": { "sku": "text_id", "title": "title", "body": "text" }
    }))
    .unwrap();
    let dir_a = temp_dir("primary_id_filter_text_a");
    let dir_b = temp_dir("primary_id_filter_text_b");
    let eng_a = TalonEngine::open_or_create(&dir_a.0, text_schema.clone()).unwrap();
    let eng_b = TalonEngine::open_or_create(&dir_b.0, text_schema).unwrap();
    let put = |eng: &TalonEngine, rows: &[serde_json::Value]| {
        let docs: Vec<DocInput> =
            rows.iter().map(|v| eng.mapper().read_doc(v.as_object().unwrap()).unwrap()).collect();
        eng.upsert_batch_live(docs).unwrap();
    };
    put(
        &eng_a,
        &[
            serde_json::json!({"sku": "a-1", "title": "Alpha mug", "body": "alabaster"}),
            serde_json::json!({"sku": "a-2", "title": "Alpine mug", "body": "cobalt"}),
        ],
    );
    put(
        &eng_b,
        &[
            serde_json::json!({"sku": "b-1", "title": "Beta mug", "body": "basalt"}),
            serde_json::json!({"sku": "b-2", "title": "Beryl mug", "body": "emerald"}),
        ],
    );

    // `prefix_last_term: true` + `allow_typos: true` with a `text_id` filter across
    // `SeveralIndexes` probes each index with its own `IdKey` in both `[A, B]` and `[B, A]`
    // orders, both in L0 and after flushing to disk segments.
    for flush in [false, true] {
        if flush {
            eng_a.flush_l0(1).unwrap();
            eng_b.flush_l0(1).unwrap();
        }
        let ab = SeveralIndexes::new(vec![("a", &eng_a), ("b", &eng_b)]).unwrap();
        let ba = SeveralIndexes::new(vec![("b", &eng_b), ("a", &eng_a)]).unwrap();
        for (order, multi) in [("AB", &ab), ("BA", &ba)] {
            let body: SearchBody = serde_json::from_value(serde_json::json!({
                "q": "emer",
                "prefix_last_term": true,
                "allow_typos": true,
                "filter": { "sku": ["b-2"] }
            }))
            .unwrap();
            let res = multi.search(&body.into_search_request(multi.mapper()).unwrap()).unwrap();
            let keys: Vec<String> = res.hits.into_iter().map(|h| h.key.unwrap()).collect();
            assert_eq!(keys, vec!["b-2"], "order={order}, flush={flush}");
            assert!(
                res.similar_words.is_empty(),
                "live prefix `emer` must not demote to typos (order={order}, flush={flush}): {:?}",
                res.similar_words
            );
        }
    }

    let both = SeveralIndexes::new(vec![("a", &eng_a), ("b", &eng_b)]).unwrap();
    let req_in: SearchBody = serde_json::from_value(serde_json::json!({
        "q": "mug",
        "filter": { "sku": ["a-1", "b-2"] }
    }))
    .unwrap();
    let mut keys: Vec<String> = both
        .search(&req_in.into_search_request(both.mapper()).unwrap())
        .unwrap()
        .hits
        .into_iter()
        .map(|h| h.key.unwrap())
        .collect();
    keys.sort();
    assert_eq!(keys, vec!["a-1", "b-2"]);

    let req_not: SearchBody = serde_json::from_value(serde_json::json!({
        "q": "mug",
        "filter": { "sku": { "not": ["a-1", "b-1"] } }
    }))
    .unwrap();
    let mut keys_not: Vec<String> = both
        .search(&req_not.into_search_request(both.mapper()).unwrap())
        .unwrap()
        .hits
        .into_iter()
        .map(|h| h.key.unwrap())
        .collect();
    keys_not.sort();
    assert_eq!(keys_not, vec!["a-2", "b-2"]);

    // `complete` across `SeveralIndexes` also re-hashes `text_id` filters per index.
    let comp_body: CompleteBody = serde_json::from_value(serde_json::json!({
        "q": "em",
        "filter": { "sku": ["b-2"] }
    }))
    .unwrap();
    let comp = both.complete(&comp_body.into_complete_request(both.mapper()).unwrap()).unwrap();
    assert_eq!(comp.completions, vec!["emerald"]);

    // `suggest_spelling` across `SeveralIndexes` also re-hashes `text_id` filters in either order.
    let both_rev = SeveralIndexes::new(vec![("b", &eng_b), ("a", &eng_a)]).unwrap();
    for multi in [&both, &both_rev] {
        let sug_body: SearchBody = serde_json::from_value(serde_json::json!({
            "q": "emrald",
            "suggest_spelling": true,
            "filter": { "sku": ["b-2"] }
        }))
        .unwrap();
        let sug = multi.search(&sug_body.into_search_request(multi.mapper()).unwrap()).unwrap();
        assert_eq!(sug.did_you_mean.as_deref(), Some("emerald"));
    }

    // Chunked HTTP filter reading (`> 4096` IDs) keeps chunk 2+ entries and preserves them in `sync`.
    let big_num: Vec<u64> = (1..=4_100).collect();
    let raw_in = serde_json::to_vec(&serde_json::json!({ "filter": { "id": big_num } })).unwrap();
    let parsed_in = engine.mapper().read_sync_body(&raw_in).unwrap();
    let idf_in = parsed_in.id_filter().unwrap();
    assert_eq!(idf_in.ids.as_ref().unwrap().len(), 4_100);
    assert!(idf_in.ids.as_ref().unwrap().contains(&4_100));

    let raw_ex =
        serde_json::to_vec(&serde_json::json!({ "filter": { "id": { "not": big_num } } })).unwrap();
    let parsed_ex = engine.mapper().read_sync_body(&raw_ex).unwrap();
    let idf_ex = parsed_ex.id_filter().unwrap();
    assert_eq!(idf_ex.exclude_ids.as_ref().unwrap().len(), 4_100);
    assert!(idf_ex.exclude_ids.as_ref().unwrap().contains(&4_100));

    let big_keys: Vec<String> = (1..=4_100).map(|i| format!("k-{i}")).collect();
    let raw_t = serde_json::to_vec(&serde_json::json!({ "filter": { "sku": big_keys } })).unwrap();
    let parsed_t = eng_a.mapper().read_sync_body(&raw_t).unwrap();
    let idf_t = parsed_t.id_filter().unwrap();
    assert_eq!(idf_t.ids.as_ref().unwrap().len(), 4_100);
    assert_eq!(idf_t.id_keys.as_ref().unwrap().len(), 4_100);
    assert!(idf_t.id_keys.as_ref().unwrap().iter().any(|k| k == "k-4100"));

    // Verify a scoped sync whose primary-ID exclusion list spans >4,096 entries preserves doc 4100.
    let sdir = temp_dir("primary_id_sync_chunks");
    let seng = TalonEngine::open_or_create(&sdir.0, IndexSchema::default()).unwrap();
    seng.upsert_batch_live(vec![
        DocInput { id: 1, title: "one".into(), ..Default::default() },
        DocInput { id: 4_100, title: "kept".into(), ..Default::default() },
        DocInput { id: 5_000, title: "stale".into(), ..Default::default() },
    ])
    .unwrap();
    let scope = seng.mapper().read_sync_body(&raw_ex).unwrap();
    let sync_id = seng.sync_begin(scope).unwrap();
    seng.sync_commit(&sync_id, true).unwrap();
    assert!(seng.get_doc(1).unwrap().is_some(), "chunk-0 excluded doc must survive sync");
    assert!(seng.get_doc(4_100).unwrap().is_some(), "chunk-1 excluded doc must survive sync");
    assert!(seng.get_doc(5_000).unwrap().is_none(), "in-scope stale doc must be removed");
}

#[test]
fn l0_and_l1_id_filter_matrix_sorted_unsorted_any_and_text_id() {
    use talonsearch_core::{FieldMask, FilterSpec, IndexSchema, QueryKind, SearchBody, SortBy};

    // 1. L0 numeric engine with updates, deletes, and varied ID-set sizes (linear, bsearch, bitset).
    let l0_dir = temp_dir("l0_id_filter_matrix");
    let l0_eng = TalonEngine::open_or_create(&l0_dir.0, IndexSchema::default()).unwrap();
    let make_doc = |id: u64, title_suffix: &str| DocInput {
        id,
        tenant_id: ((id % 4) + 1) as u32,
        status: if id % 3 == 0 { "active".into() } else { "draft".into() },
        category: if id % 5 == 0 { "news".into() } else { "docs".into() },
        year: 2020 + (id % 6) as u32,
        title: format!("shared item {id} {title_suffix}"),
        body: format!("shared body content {}", id % 11),
        ..Default::default()
    };
    let mut live_map: std::collections::BTreeMap<u64, DocInput> =
        (1..=200u64).map(|id| (id, make_doc(id, "v1"))).collect();
    l0_eng.upsert_batch_live(live_map.values().cloned().collect()).unwrap();

    // Overwrite 20 docs and delete 15 docs in L0 so retired slots exist alongside live slots.
    let updated: Vec<DocInput> = (1..=200u64).step_by(10).map(|id| make_doc(id, "v2")).collect();
    for d in &updated {
        live_map.insert(d.id, d.clone());
    }
    let deleted: Vec<u64> = (3..=198u64).step_by(13).filter(|id| id % 10 != 1).collect();
    for &id in &deleted {
        live_map.remove(&id);
    }
    l0_eng.write_batch_live(updated, &deleted).unwrap();
    assert_eq!(l0_eng.stats().unwrap().1.memory_documents, live_map.len());

    let check_filter = |eng: &TalonEngine,
                        live: &std::collections::BTreeMap<u64, DocInput>,
                        label: &str,
                        filter: FilterSpec| {
        let mut expected: Vec<u64> =
            live.values().filter(|d| filter.matches_doc(d)).map(|d| d.id).collect();
        expected.sort_unstable();

        for (qname, query) in [
            ("match_all", QueryKind::MatchAll),
            (
                "terms",
                QueryKind::Terms {
                    terms: vec!["shared".into()],
                    require_all: false,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
            ),
        ] {
            let req = SearchRequest {
                query,
                filter: filter.clone(),
                sort_by: SortBy::IdAsc,
                limit: 500,
                need_exact_total: true,
                need_facets: true,
                ..Default::default()
            };
            let res = eng.search(&req).unwrap();
            let got: Vec<u64> = res.hits.iter().map(|h| h.id).collect();
            assert_eq!(got, expected, "label={label} query={qname}");
            assert_eq!(res.total_hits as usize, expected.len(), "total label={label} q={qname}");
        }
    };

    // Small (<= 8), medium (12), large (100 -> dense PlaceBits), empty, unsorted + duplicates.
    let mut f_small = FilterSpec::default();
    f_small.id_filter_mut().ids = Some(vec![1, 3, 11, 200, 999]);
    check_filter(&l0_eng, &live_map, "l0_small_sorted", f_small);

    let mut f_med = FilterSpec::default();
    f_med.id_filter_mut().ids = Some((1..=120u64).step_by(10).collect());
    check_filter(&l0_eng, &live_map, "l0_med_bsearch", f_med);

    let mut f_large = FilterSpec::default();
    f_large.id_filter_mut().ids = Some((1..=200u64).step_by(2).collect());
    check_filter(&l0_eng, &live_map, "l0_large_bitset", f_large);

    let mut f_empty = FilterSpec::default();
    f_empty.id_filter_mut().ids = Some(vec![]);
    check_filter(&l0_eng, &live_map, "l0_empty_ids", f_empty);

    let mut f_unsorted = FilterSpec::default();
    f_unsorted.id_filter_mut().ids = Some(vec![191, 1, 51, 191, 11, 9999, 2, 100, 2]);
    f_unsorted.id_filter_mut().exclude_ids = Some(vec![100, 11, 555]);
    check_filter(&l0_eng, &live_map, "l0_unsorted_with_exclude", f_unsorted);

    let mut f_ex_large = FilterSpec::default();
    f_ex_large.id_filter_mut().exclude_ids = Some((1..=200u64).rev().step_by(2).collect());
    check_filter(&l0_eng, &live_map, "l0_large_unsorted_exclude", f_ex_large);

    let mut f_combo = {
        let mut s = FilterSpec::default();
        s.tenant_id = Some(2);
        s.status = Some("active".into());
        s
    };
    f_combo.id_filter_mut().ids = Some((1..=200u64).step_by(3).collect());
    check_filter(&l0_eng, &live_map, "l0_ids_with_tenant_status", f_combo);

    // Nested `any` groups combining large unsorted `ids` and `exclude_ids`.
    let mut br1 = FilterSpec::default();
    br1.id_filter_mut().ids = Some((2..=140u64).rev().step_by(2).collect());
    let mut br2 = {
        let mut s = FilterSpec::default();
        s.status = Some("active".into());
        s
    };
    br2.id_filter_mut().exclude_ids = Some((1..=100u64).collect());
    let mut f_any = FilterSpec::default();
    f_any.push_any_group(vec![br1, br2]);
    check_filter(&l0_eng, &live_map, "l0_nested_any_ids", f_any.clone());

    // Top-level `ids` AND nested `any` with `id_filter`.
    f_any.id_filter_mut().ids = Some((1..=200u64).step_by(3).collect());
    check_filter(&l0_eng, &live_map, "l0_top_ids_and_nested_any", f_any);

    // 2. L0 `text_id` engine with MatchAll, Terms, `exclude_ids`, and nested `any`.
    let text_dir = temp_dir("l0_text_id_matrix");
    let text_schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": { "sku": "text_id", "title": "title", "body": "text", "tag": "filter" }
    }))
    .unwrap();
    let text_eng = TalonEngine::open_or_create(&text_dir.0, text_schema).unwrap();
    let text_docs: Vec<DocInput> = (1..=80u64)
        .map(|i| {
            text_eng
                .mapper()
                .read_doc(
                    serde_json::json!({
                        "sku": format!("sku-{i:03}"),
                        "title": format!("widget {i}"),
                        "body": "common text",
                        "tag": if i % 2 == 0 { "even" } else { "odd" }
                    })
                    .as_object()
                    .unwrap(),
                )
                .unwrap()
        })
        .collect();
    text_eng.upsert_batch_live(text_docs).unwrap();
    assert_eq!(text_eng.stats().unwrap().1.memory_documents, 80);

    let want_skus: Vec<String> = (1..=80u64).step_by(3).map(|i| format!("sku-{i:03}")).collect();
    for q in ["", "common"] {
        let body: SearchBody = serde_json::from_value(serde_json::json!({
            "q": q,
            "filter": { "sku": want_skus },
            "limit": 100
        }))
        .unwrap();
        let req = body.into_search_request(text_eng.mapper()).unwrap();
        let mut got: Vec<String> =
            text_eng.search(&req).unwrap().hits.into_iter().map(|h| h.key.unwrap()).collect();
        got.sort();
        assert_eq!(got, want_skus, "text_id L0 q={q:?}");

        let any_body: SearchBody = serde_json::from_value(serde_json::json!({
            "q": q,
            "filter": {
                "any": [
                    { "sku": ["sku-001", "sku-003", "sku-079"] },
                    { "tag": "even", "sku": { "not": (2..=76u64).step_by(2).map(|i| format!("sku-{i:03}")).collect::<Vec<_>>() } }
                ]
            },
            "limit": 100
        }))
        .unwrap();
        let any_req = any_body.into_search_request(text_eng.mapper()).unwrap();
        let mut got_any: Vec<String> =
            text_eng.search(&any_req).unwrap().hits.into_iter().map(|h| h.key.unwrap()).collect();
        got_any.sort();
        assert_eq!(got_any, vec!["sku-001", "sku-003", "sku-078", "sku-079", "sku-080"]);
    }

    // 3. Multi-segment L1 engine (3 segments with disjoint & overlapping ranges + tombstones).
    let l1_dir = temp_dir("l1_multiseg_id_matrix");
    let l1_eng = TalonEngine::open_or_create(&l1_dir.0, IndexSchema::default()).unwrap();
    let mut l1_live = std::collections::BTreeMap::new();
    let seg_batches: [Vec<u64>; 3] = [
        (1..=100u64).collect(),
        (75..=175u64).map(|k| k * 2).collect(),
        (500..=600u64).map(|k| k * 10).collect(),
    ];
    for (idx, ids) in seg_batches.into_iter().enumerate() {
        let batch: Vec<DocInput> =
            ids.into_iter().map(|id| make_doc(id, &format!("s{idx}"))).collect();
        for d in &batch {
            l1_live.insert(d.id, d.clone());
        }
        l1_eng.upsert_batch_live(batch).unwrap();
        l1_eng.flush_l0(1).unwrap();
    }
    l1_eng.write_batch_live(vec![], &[1, 100, 150, 5000]).unwrap();
    for dead in [1, 100, 150, 5000] {
        l1_live.remove(&dead);
    }
    l1_eng.flush_l0(1).unwrap();
    assert_eq!(l1_eng.stats().unwrap().1.memory_documents, 0);

    let mut f_l1_sorted = FilterSpec::default();
    f_l1_sorted.id_filter_mut().ids = Some(
        (0..=105u64).chain((150..=350u64).step_by(2)).chain((5000..=6010u64).step_by(20)).collect(),
    );
    check_filter(&l1_eng, &l1_live, "l1_multiseg_large_sorted", f_l1_sorted);

    let mut f_l1_unsorted = FilterSpec::default();
    f_l1_unsorted.id_filter_mut().ids = Some(vec![6000, 2, 152, 5010, 99, 150, 1, 350, 152]);
    check_filter(&l1_eng, &l1_live, "l1_multiseg_unsorted", f_l1_unsorted);

    let mut f_l1_excl = FilterSpec::default();
    f_l1_excl.id_filter_mut().exclude_ids =
        Some((1..=100u64).chain((150..=250u64).step_by(2)).collect());
    check_filter(&l1_eng, &l1_live, "l1_multiseg_large_exclude", f_l1_excl);
}

#[test]
fn search_ids_include_scores_ranks_by_relevance_and_streams_json() {
    use talonsearch_core::{command, IdsRequest, IndexSchema};

    // Numeric IDs + `private` field + `typed_words_first`.
    let dir = temp_dir("search_ids_scored_num");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": { "id": "id", "title": "title", "body": "text", "notes": "private" },
        "typed_words_first": true
    }))
    .unwrap();
    let engine = TalonEngine::open_or_create(&dir.0, schema).unwrap();
    let docs: Vec<DocInput> = [
        serde_json::json!({"id": 1, "title": "Kitchen supply", "body": "has a mug inside", "notes": ""}),
        serde_json::json!({"id": 5, "title": "Travel mug", "body": "insulated mug", "notes": ""}),
        serde_json::json!({"id": 10, "title": "Private only", "body": "plain cup", "notes": "secretmug"}),
    ]
    .into_iter()
    .map(|v| engine.mapper().read_doc(v.as_object().unwrap()).unwrap())
    .collect();
    engine.upsert_batch_live(docs).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let asked = serde_json::json!({
            "q": "mug",
            "include_scores": true,
            "typed_words_first": false
        });
        let (req, lim, scored) = serde_json::from_value::<IdsRequest>(asked.clone())
            .unwrap()
            .into_search_with_scores(engine.mapper())
            .unwrap();
        assert!(scored);
        let mut found = engine.search_ids_scored(&req, lim).unwrap();
        assert!(found.has_scores());
        assert_eq!(found.total(), 2, "flush={flush}");
        // Stream in tiny 24-byte pieces to exercise chunk boundary logic thoroughly.
        let mut json_bytes = Vec::new();
        loop {
            let mut piece = Vec::new();
            let more = found.write_json(&mut piece, 24).unwrap();
            assert!(piece.len() <= 24, "piece exceeded budget: {}", piece.len());
            json_bytes.extend(piece);
            if !more {
                break;
            }
        }
        let v: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
        assert_eq!(v["total_hits"], 2);
        // Doc 5 (title + body match) must outrank Doc 1 (body-only match), reversing numeric ID order!
        assert_eq!(v["ids"], serde_json::json!([5, 1]), "flush={flush}");
        let scores = v["scores"].as_array().unwrap();
        assert_eq!(scores.len(), 2);
        assert!(scores[0].as_f64().unwrap() > scores[1].as_f64().unwrap());

        // `limit: 1` returns top-1 while keeping exact `total_hits: 2`; `limit: 0` returns empty arrays.
        let (req1, lim1, _) = serde_json::from_value::<IdsRequest>(serde_json::json!({
            "q": "mug", "include_scores": true, "limit": 1
        }))
        .unwrap()
        .into_search_with_scores(engine.mapper())
        .unwrap();
        let mut f1 = engine.search_ids_scored(&req1, lim1).unwrap();
        let mut b1 = Vec::new();
        while f1.write_json(&mut b1, usize::MAX).unwrap() {}
        let v1: serde_json::Value = serde_json::from_slice(&b1).unwrap();
        assert_eq!(v1["total_hits"], 2);
        assert_eq!(v1["ids"], serde_json::json!([5]));
        assert_eq!(v1["scores"].as_array().unwrap().len(), 1);

        let (req0, lim0, _) = serde_json::from_value::<IdsRequest>(serde_json::json!({
            "q": "mug", "include_scores": true, "limit": 0
        }))
        .unwrap()
        .into_search_with_scores(engine.mapper())
        .unwrap();
        let mut f0 = engine.search_ids_scored(&req0, lim0).unwrap();
        let mut b0 = Vec::new();
        while f0.write_json(&mut b0, usize::MAX).unwrap() {}
        let v0: serde_json::Value = serde_json::from_slice(&b0).unwrap();
        assert_eq!(v0["total_hits"], 2);
        assert_eq!(v0["ids"], serde_json::json!([]));
        assert_eq!(v0["scores"], serde_json::json!([]));

        // `command::search_ids` packed round-trip (used by FFI/N-API/WASM) puts `scores` in the JSON
        // head and streams the ranked `u64` IDs in the binary tail.
        let packed = command::search_ids(&engine, engine.mapper(), &asked.to_string());
        let json_len = packed[0] as usize;
        let bytes: Vec<u8> = packed[1..].iter().flat_map(|w| w.to_ne_bytes()).collect();
        let parsed: serde_json::Value = serde_json::from_slice(&bytes[..json_len]).unwrap();
        assert!(parsed.get("ids").is_none());
        assert_eq!(parsed["scores"].as_array().unwrap().len(), 2);
        let tail_ids: Vec<u64> =
            bytes[json_len..].as_chunks::<8>().0.iter().map(|&w| u64::from_le_bytes(w)).collect();
        assert_eq!(tail_ids, vec![5, 1]);

        // `include_private: true` with `include_scores: true`.
        let (req_p, lim_p, _) = serde_json::from_value::<IdsRequest>(serde_json::json!({
            "q": "secretmug", "include_scores": true, "include_private": true
        }))
        .unwrap()
        .into_search_with_scores(engine.mapper())
        .unwrap();
        let mut fp = engine.search_ids_scored(&req_p, lim_p).unwrap();
        let mut bp = Vec::new();
        while fp.write_json(&mut bp, usize::MAX).unwrap() {}
        let vp: serde_json::Value = serde_json::from_slice(&bp).unwrap();
        assert_eq!(vp["ids"], serde_json::json!([10]));
        assert_eq!(vp["scores"].as_array().unwrap().len(), 1);
    }

    // Legacy `into_search` rejects `include_scores: true` cleanly instead of dropping it.
    let legacy_err = serde_json::from_value::<IdsRequest>(serde_json::json!({
        "q": "mug", "include_scores": true
    }))
    .unwrap()
    .into_search(engine.mapper())
    .unwrap_err();
    assert!(legacy_err.contains("include_scores"), "{legacy_err}");

    // `typed_words_first` without `include_scores: true` is refused.
    let err = serde_json::from_value::<IdsRequest>(serde_json::json!({
        "q": "mug", "typed_words_first": true
    }))
    .unwrap()
    .into_search_with_scores(engine.mapper())
    .unwrap_err();
    assert!(err.contains("include_scores"), "{err}");

    // Text IDs with `include_scores: true`.
    let tdir = temp_dir("search_ids_scored_text");
    let tschema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": { "sku": "text_id", "title": "title", "body": "text" }
    }))
    .unwrap();
    let teng = TalonEngine::open_or_create(&tdir.0, tschema).unwrap();
    let tdocs: Vec<DocInput> = [
        serde_json::json!({"sku": "low", "title": "Other", "body": "one kettle"}),
        serde_json::json!({"sku": "high", "title": "Kettle Pro", "body": "electric kettle"}),
    ]
    .into_iter()
    .map(|v| teng.mapper().read_doc(v.as_object().unwrap()).unwrap())
    .collect();
    teng.upsert_batch_live(tdocs).unwrap();
    teng.flush_l0(1).unwrap();
    let (mut treq, tlim, _) = serde_json::from_value::<IdsRequest>(serde_json::json!({
        "q": "kettle", "include_scores": true
    }))
    .unwrap()
    .into_search_with_scores(teng.mapper())
    .unwrap();
    // Scored text-ID responses must not inherit the ordinary search-hit byte budget.
    treq.deadline = Some(talonsearch_core::Deadline::after(5_000).with_most_bytes(1));
    let mut tf = teng.search_ids_scored(&treq, tlim).unwrap();
    let mut tb = Vec::new();
    while tf.write_json(&mut tb, usize::MAX).unwrap() {}
    let tv: serde_json::Value = serde_json::from_slice(&tb).unwrap();
    assert_eq!(tv["ids"], serde_json::json!(["high", "low"]));
    let ts = tv["scores"].as_array().unwrap();
    assert!(ts[0].as_f64().unwrap() > ts[1].as_f64().unwrap());

    // A piece size smaller than the next scored ID item fails cleanly instead of looping forever.
    let mut tiny = teng.search_ids_scored(&treq, tlim).unwrap();
    let mut piece = Vec::new();
    assert!(tiny.write_json(&mut piece, 64).is_ok());
    piece.clear();
    let mut too_small = teng.search_ids_scored(&treq, tlim).unwrap();
    let _ = too_small.write_json(&mut piece, 100).unwrap();
    let mut small = teng.search_ids_scored(&treq, tlim).unwrap();
    let mut p = Vec::new();
    // First call emits the header; second call on empty buffer with budget 4 cannot fit `"high"`.
    let _ = small.write_json(&mut p, 4);
    p.clear();
    assert_eq!(small.write_json(&mut p, 4).unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn several_indexes_private_doc_hydration_rehashes_text_id_filter_per_index() {
    use talonsearch_core::{IndexSchema, SearchBody, SeveralIndexes};

    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": {
            "sku": "text_id",
            "title": "title",
            "body": "text",
            "notes": "private"
        }
    }))
    .unwrap();
    let dir_a = temp_dir("several_priv_text_id_a");
    let dir_b = temp_dir("several_priv_text_id_b");
    let eng_a = TalonEngine::open_or_create(&dir_a.0, schema.clone()).unwrap();
    let eng_b = TalonEngine::open_or_create(&dir_b.0, schema).unwrap();
    let put = |eng: &TalonEngine, rows: &[serde_json::Value]| {
        let docs: Vec<DocInput> =
            rows.iter().map(|v| eng.mapper().read_doc(v.as_object().unwrap()).unwrap()).collect();
        eng.upsert_batch_live(docs).unwrap();
    };
    put(
        &eng_a,
        &[serde_json::json!({
            "sku": "a-1",
            "title": "Alpha mug",
            "body": "ceramic",
            "notes": "classified alpha"
        })],
    );
    put(
        &eng_b,
        &[serde_json::json!({
            "sku": "b-2",
            "title": "Beryl mug",
            "body": "emerald",
            "notes": "classified beryl"
        })],
    );

    for flush in [false, true] {
        if flush {
            eng_a.flush_l0(1).unwrap();
            eng_b.flush_l0(1).unwrap();
        }
        let ab = SeveralIndexes::new(vec![("a", &eng_a), ("b", &eng_b)]).unwrap();
        let ba = SeveralIndexes::new(vec![("b", &eng_b), ("a", &eng_a)]).unwrap();
        for (order, multi) in [("AB", &ab), ("BA", &ba)] {
            let body: SearchBody = serde_json::from_value(serde_json::json!({
                "q": "beryl",
                "include_private": true,
                "include_docs": true,
                "filter": { "sku": ["b-2"] }
            }))
            .unwrap();
            let res = multi.search(&body.into_search_request(multi.mapper()).unwrap()).unwrap();
            assert_eq!(res.hits.len(), 1, "order={order}, flush={flush}");
            let hit = &res.hits[0];
            assert_eq!(hit.index.as_deref(), Some("b"), "order={order}, flush={flush}");
            assert_eq!(hit.key.as_deref(), Some("b-2"), "order={order}, flush={flush}");
            let doc = hit.doc.as_ref().unwrap_or_else(|| {
                panic!(
                    "expected hydrated private doc for non-first index (order={order}, flush={flush})"
                )
            });
            assert_eq!(doc.title, "Beryl mug", "order={order}, flush={flush}");
            let mapped = serde_json::to_value(Mapped {
                mapper: std::sync::Arc::clone(multi.mapper()),
                inner: res,
            })
            .unwrap();
            assert_eq!(
                mapped["hits"][0]["doc"]["notes"], "classified beryl",
                "order={order}, flush={flush}"
            );
        }
    }
}

#[test]
fn disjunctive_any_and_all_filters_work_across_l0_segments_and_validation() {
    let dir = temp_dir("disjunctive_any_all_filters");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": {
            "shop": "customer",
            "title": "title",
            "kind": "filter",
            "owner": "number",
            "visible_from": "date"
        }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs_1 = engine
        .mapper()
        .parse_docs(
            serde_json::to_vec(&serde_json::json!([
                {"id": 1, "shop": 1, "title": "handbook", "kind": "public", "owner": 10},
                {"id": 2, "shop": 1, "title": "handbook", "kind": "draft", "owner": 42, "visible_from": "2026-01-15"},
                {"id": 3, "shop": 1, "title": "handbook", "kind": "draft", "owner": 99, "visible_from": "2026-01-15"},
                {"id": 4, "shop": 2, "title": "handbook", "kind": "public", "owner": 42}
            ]))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
    engine.upsert_batch_live(docs_1).unwrap();
    engine.flush_l0(1).unwrap();

    // Second batch stays in L0 to exercise segment + L0 together.
    let docs_2 = engine
        .mapper()
        .parse_docs(
            serde_json::to_vec(&serde_json::json!([
                {"id": 5, "shop": 1, "title": "handbook", "kind": "public", "visible_from": "2027-01-01"},
                {"id": 6, "shop": 1, "title": "handbook", "kind": "draft", "owner": 42},
                {"id": 7, "shop": 1, "title": "handbook", "kind": "archived", "owner": 42, "visible_from": "2026-02-01"}
            ]))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
    engine.upsert_batch_live(docs_2).unwrap();

    let run = |filter_json: serde_json::Value| -> Vec<u64> {
        let body: talonsearch_core::SearchBody = serde_json::from_value(serde_json::json!({
            "q": "handbook",
            "filter": filter_json,
            "limit": 20,
            "sort": ["id"]
        }))
        .unwrap();
        let req = body.into_search_request(engine.mapper()).unwrap();
        engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect()
    };

    // 1. Mixed ACL OR scoped to shop=1: (kind = public) OR (kind = draft AND owner = 42).
    assert_eq!(
        run(serde_json::json!({
            "shop": 1,
            "any": [
                { "kind": "public" },
                { "kind": "draft", "owner": 42 }
            ]
        })),
        vec![1, 2, 5, 6]
    );

    // 2. Nullable date gate: (visible_from exists false) OR (visible_from <= 2026-06-01).
    assert_eq!(
        run(serde_json::json!({
            "shop": 1,
            "any": [
                { "visible_from": { "exists": false } },
                { "visible_from": { "max": "2026-06-01" } }
            ]
        })),
        vec![1, 2, 3, 6, 7]
    );

    // 3. Combining TWO OR groups via `all`: mixed ACL AND nullable date gate.
    assert_eq!(
        run(serde_json::json!({
            "shop": 1,
            "all": [
                { "any": [{ "kind": "public" }, { "kind": "draft", "owner": 42 }] },
                { "any": [{ "visible_from": { "exists": false } }, { "visible_from": { "max": "2026-06-01" } }] }
            ]
        })),
        vec![1, 2, 6]
    );

    // 4. Top-level customer cannot be widened by an `any` branch naming another shop.
    assert_eq!(
        run(serde_json::json!({
            "shop": 1,
            "any": [{ "shop": 2 }, { "kind": "archived" }]
        })),
        vec![7]
    );

    // 5. Validation errors: empty array, empty branch, non-object branch, unknown field, depth, branch count.
    for bad in [
        serde_json::json!({ "any": [] }),
        serde_json::json!({ "all": [] }),
        serde_json::json!({ "any": [{}] }),
        serde_json::json!({ "any": "public" }),
        serde_json::json!({ "any": [123] }),
        serde_json::json!({ "any": [{ "unknown_field": "x" }] }),
        serde_json::json!({ "any": [{ "any": [{ "any": [{ "any": [{ "any": [{ "kind": "public" }] }] }] }] }] }),
    ] {
        assert!(engine.mapper().read_filter(bad.clone()).is_err(), "expected error for {bad}");
    }
    let too_many: Vec<_> = (0..65).map(|i| serde_json::json!({ "owner": i })).collect();
    assert!(engine.mapper().read_filter(serde_json::json!({ "any": too_many })).is_err());

    // 6. Schema with a real field literally named `any` still filters that field normally.
    let shadow_dir = temp_dir("disjunctive_any_field_shadow");
    let shadow_schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": { "title": "title", "any": "filter" }
    }))
    .unwrap();
    let shadow_eng = TalonEngine::create_empty(&shadow_dir.0, shadow_schema).unwrap();
    let sdocs = shadow_eng
        .mapper()
        .parse_docs(
            serde_json::to_vec(&serde_json::json!([
                {"id": 1, "title": "item", "any": "yes"},
                {"id": 2, "title": "item", "any": "no"}
            ]))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
    shadow_eng.upsert_batch_live(sdocs).unwrap();
    let sreq: talonsearch_core::SearchBody = serde_json::from_value(serde_json::json!({
        "q": "item",
        "filter": { "any": "yes" }
    }))
    .unwrap();
    let hits = shadow_eng.search(&sreq.into_search_request(shadow_eng.mapper()).unwrap()).unwrap();
    assert_eq!(hits.hits.len(), 1);
    assert_eq!(hits.hits[0].id, 1);

    // 7. Facets ignore their own field in nested `all`/`any` just like flat filters while keeping `shop`.
    let facet_counts = |filter_json: serde_json::Value| {
        let body: talonsearch_core::SearchBody = serde_json::from_value(serde_json::json!({
            "q": "handbook",
            "filter": filter_json,
            "facets": ["kind"]
        }))
        .unwrap();
        let req = body.into_search_request(engine.mapper()).unwrap();
        engine.search(&req).unwrap().counts.unwrap()
    };
    let flat_facets = facet_counts(serde_json::json!({ "shop": 1, "kind": "public" }));
    let nested_facets =
        facet_counts(serde_json::json!({ "shop": 1, "all": [{ "kind": "public" }] }));
    assert_eq!(flat_facets, nested_facets);
    // Must only count shop=1 docs (6 total across public/draft/archived), never shop=2 (doc 4).
    let kind_sum: u64 =
        nested_facets["kind"].values.as_deref().unwrap().iter().map(|v| v.count).sum();
    assert_eq!(kind_sum, 6);

    // 8. HTTP sync body reader (`read_sync_body`) accepts `any`/`all` and preserves out-of-scope docs.
    let sync_raw = serde_json::to_vec(&serde_json::json!({
        "filter": { "any": [{ "shop": 2 }] }
    }))
    .unwrap();
    let sync_scope = engine.mapper().read_sync_body(&sync_raw).unwrap();
    let tok = engine.sync_begin(sync_scope).unwrap();
    engine.sync_commit(&tok, true).unwrap();
    assert!(engine.get_doc(4).unwrap().is_none(), "in-scope shop=2 doc removed on empty sync");
    assert!(engine.get_doc(1).unwrap().is_some(), "out-of-scope shop=1 doc preserved");

    // 9. Cross-index `sync_begin` / `sync_begin_held` rejects incompatible nested own fields without
    // clobbering an active sync token.
    let bad_scope = engine
        .mapper()
        .read_filter(serde_json::json!({ "any": [{ "owner": { "not": 1 } }] }))
        .unwrap();
    let active_tok = shadow_eng.sync_begin(talonsearch_core::FilterSpec::default()).unwrap();
    assert!(shadow_eng.sync_begin(bad_scope.clone()).is_err());
    assert!(shadow_eng.sync_begin_held(bad_scope).is_err());
    // Prior active sync token on `shadow_eng` remains usable after rejected open.
    shadow_eng.sync_abort(&active_tok).unwrap();
}

#[test]
fn second_facet_excludes_l0_and_segment_docs_failing_nested_filter() {
    let dir = temp_dir("second_facet_l0_nested_filter");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": { "title": "title", "kind": "filter", "brand": "filter" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let parse = |val: serde_json::Value| {
        engine.mapper().parse_docs(serde_json::to_vec(&val).unwrap().as_slice()).unwrap()
    };
    let brand_counts = |eng: &TalonEngine| -> Vec<(String, u64)> {
        let body: talonsearch_core::SearchBody = serde_json::from_value(serde_json::json!({
            "q": "handbook",
            "filter": { "all": [{ "kind": "draft" }] },
            "facets": ["kind", "brand"]
        }))
        .unwrap();
        let req = body.into_search_request(eng.mapper()).unwrap();
        let counts = eng.search(&req).unwrap().counts.unwrap();
        counts["brand"]
            .values
            .as_deref()
            .unwrap()
            .iter()
            .map(|v| (v.value.as_str().unwrap().to_owned(), v.count))
            .collect()
    };

    // 1. All documents in L0 (before flush): public brands must not leak into `brand` facet.
    engine
        .upsert_batch_live(parse(serde_json::json!([
            { "id": 1, "title": "handbook one", "kind": "public", "brand": "PublicOnly" },
            { "id": 2, "title": "handbook two", "kind": "draft", "brand": "DraftAlpha" }
        ])))
        .unwrap();
    assert_eq!(brand_counts(&engine), vec![("DraftAlpha".to_owned(), 1)]);

    // 2. Split across segment + L0: flush batch 1, add batch 2 into L0.
    engine.flush_l0(1).unwrap();
    engine
        .upsert_batch_live(parse(serde_json::json!([
            { "id": 3, "title": "handbook three", "kind": "public", "brand": "PublicL0" },
            { "id": 4, "title": "handbook four", "kind": "draft", "brand": "DraftBeta" }
        ])))
        .unwrap();
    let mut split = brand_counts(&engine);
    split.sort();
    assert_eq!(split, vec![("DraftAlpha".to_owned(), 1), ("DraftBeta".to_owned(), 1)]);

    // 3. All documents in segments (after flush).
    engine.flush_l0(1).unwrap();
    let mut flushed = brand_counts(&engine);
    flushed.sort();
    assert_eq!(flushed, vec![("DraftAlpha".to_owned(), 1), ("DraftBeta".to_owned(), 1)]);
}

#[test]
fn empty_rust_any_group_stays_unsatisfiable_during_facet_widening() {
    let dir = temp_dir("empty_rust_any_group_facets");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": { "shop": "customer", "title": "title", "brand": "filter" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = engine
        .mapper()
        .parse_docs(
            serde_json::to_vec(&serde_json::json!([
                { "id": 1, "shop": 1, "title": "handbook one", "brand": "Acme" },
                { "id": 2, "shop": 2, "title": "handbook two", "brand": "Beta" }
            ]))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
    engine.upsert_batch_live(docs).unwrap();

    let run = |eng: &TalonEngine| {
        let mut filter = eng.mapper().read_filter(serde_json::json!({ "brand": "Acme" })).unwrap();
        // Public Rust API: empty OR group (e.g. zero allowed shops) must match nothing.
        filter.push_any_group(Vec::new());
        let facets = eng.mapper().read_facets(&serde_json::json!(["brand"])).unwrap();
        let req = talonsearch_core::SearchRequest {
            query: talonsearch_core::QueryKind::Terms {
                terms: vec!["handbook".to_owned()],
                require_all: false,
                field_mask: talonsearch_core::FieldMask::default(),
                highlight: false,
            },
            filter,
            facets: facets.into(),
            ..Default::default()
        };
        eng.search(&req).unwrap()
    };

    // Before flush (L0).
    let l0_res = run(&engine);
    assert!(l0_res.hits.is_empty());
    assert!(
        l0_res.counts.as_ref().unwrap()["brand"].values.as_deref().unwrap_or(&[]).is_empty(),
        "empty Rust OR group must not widen to leak brands from L0: {:?}",
        l0_res.counts
    );

    // After flush (segments).
    engine.flush_l0(1).unwrap();
    let seg_res = run(&engine);
    assert!(seg_res.hits.is_empty());
    assert!(
        seg_res.counts.as_ref().unwrap()["brand"].values.as_deref().unwrap_or(&[]).is_empty(),
        "empty Rust OR group must not widen to leak brands from segments: {:?}",
        seg_res.counts
    );
}

#[test]
fn cjk_bigrams_search_phrases_and_highlights_in_l0_and_segments() {
    use talonsearch_core::DefaultOperator;

    let docs = [
        doc(
            1,
            "東京タワー観光ガイド",
            "JP-01",
            "これは東京タワーの展望台について説明する記事です。",
        ),
        doc(
            2,
            "Rust検索エンジンv2の設計",
            "JP-02",
            "高速な全文検索エンジンをRustで実装し、日本語と中国語に対応します。",
        ),
        doc(
            3,
            "서울특별시 관광 안내",
            "KR-01",
            "서울특별시에서 열리는 축제와 검색엔진 개발 이야기.",
        ),
        doc(4, "搜索引擎优化指南", "ZH-01", "中华人民共和国的中文搜索引擎技术与单字 茶 匹配。"),
        doc(5, "東京 タワー 分離", "JP-03", "東京駅とソウルタワーは別の場所にあります。"),
        doc(6, "東京都庁", "JP-04", "大東京都と東京 京都を区別します。"),
        doc(7, "東京 京都", "JP-05", "東京 京都の旅行計画。"),
        doc(8, "ﾊﾟﾝ屋", "JP-06", "焼きたてのﾊﾟﾝとﾎﾟﾝ酢。"),
        doc(9, "ﾎﾟﾝ酢", "JP-07", "さっぱりﾎﾟﾝ酢の鍋。"),
    ];

    in_memory_and_saved("cjk_bigrams", &docs, |engine| {
        let ids = |query: &str, op: DefaultOperator| -> Vec<u64> {
            let req = ParsedSearchRequest {
                default_operator: op,
                limit: 20,
                ..ParsedSearchRequest::default()
            };
            let mut found: Vec<u64> =
                search_with(engine, query, req).into_iter().map(|h| h.id).collect();
            found.sort_unstable();
            found
        };

        // Sub-term queries match inside contiguous Chinese, Japanese, and Korean runs.
        assert_eq!(ids("東京", DefaultOperator::Or), [1, 5, 6, 7]);
        assert_eq!(ids("検索", DefaultOperator::Or), [2]);
        assert_eq!(ids("エンジン", DefaultOperator::And), [2]);
        assert_eq!(ids("서울", DefaultOperator::Or), [3]);
        assert_eq!(ids("특별시", DefaultOperator::And), [3]);
        assert_eq!(ids("검색", DefaultOperator::Or), [3]);
        assert_eq!(ids("엔진", DefaultOperator::Or), [3]);
        assert_eq!(ids("搜索", DefaultOperator::Or), [4]);
        assert_eq!(ids("引擎", DefaultOperator::Or), [4]);
        assert_eq!(ids("中国語", DefaultOperator::And), [2]);
        assert_eq!(ids("中华人民", DefaultOperator::And), [4]);
        // Single CJK character run emits a unigram and matches.
        assert_eq!(ids("茶", DefaultOperator::And), [4]);

        // Mixed Latin + CJK + digits split cleanly at script boundaries.
        assert_eq!(ids("rust 検索 v2", DefaultOperator::And), [2]);

        // `default_operator: "and"` requires all bigrams of a compound run, excluding partial hits.
        assert_eq!(ids("東京タワー", DefaultOperator::And), [1]);
        assert_eq!(ids("検索エンジン", DefaultOperator::And), [2]);
        assert_eq!(ids("서울특별시", DefaultOperator::And), [3]);
        assert_eq!(ids("搜索引擎", DefaultOperator::And), [4]);

        // Exact phrases distinguish contiguous overlapping CJK bigrams (`東京都`) from
        // space-separated CJK runs (`東京 京都`) in both search and highlighting.
        assert_eq!(ids("\"東京都\"", DefaultOperator::Or), [6]);
        assert_eq!(ids("\"東京 京都\"", DefaultOperator::Or), [6, 7]);
        assert_eq!(ids("\"東京タワー\"", DefaultOperator::Or), [1]);
        assert_eq!(ids("\"東京 タワー\"", DefaultOperator::Or), [5]);
        assert_eq!(ids("\"Rust検索エンジンv2\"", DefaultOperator::Or), [2]);
        assert_eq!(ids("\"서울특별시\"", DefaultOperator::Or), [3]);
        assert_eq!(ids("\"搜索引擎优化\"", DefaultOperator::Or), [4]);

        // Halfwidth Katakana voicing marks attach to their base Kana (`ﾊﾟﾝ` does not match `ﾎﾟﾝ`).
        assert_eq!(ids("ﾊﾟﾝ", DefaultOperator::Or), [8]);
        assert_eq!(ids("ﾎﾟﾝ", DefaultOperator::Or), [8, 9]);

        // Highlighting merges overlapping CJK bigrams into clean UTF-8 spans in titles & snippets.
        let hit_for = |query: &str, id: u64, op: DefaultOperator, snippet_chars: Option<usize>| {
            let req = ParsedSearchRequest {
                default_operator: op,
                snippet_chars,
                ..ParsedSearchRequest::default()
            };
            search_with(engine, query, req)
                .into_iter()
                .find(|h| h.id == id)
                .unwrap_or_else(|| panic!("missing doc {id} for {query}"))
        };

        let h1 = hit_for("\"東京タワー\"", 1, DefaultOperator::Or, None);
        assert_eq!(h1.highlighted_title.as_deref(), Some("<mark>東京タワー</mark>観光ガイド"));
        assert_eq!(
            h1.snippet.as_deref(),
            Some("これは<mark>東京タワー</mark>の展望台について説明する記事です。")
        );

        let h1_sub = hit_for("東京", 1, DefaultOperator::Or, None);
        assert_eq!(h1_sub.highlighted_title.as_deref(), Some("<mark>東京</mark>タワー観光ガイド"));
        assert_eq!(
            h1_sub.snippet.as_deref(),
            Some("これは<mark>東京</mark>タワーの展望台について説明する記事です。")
        );

        let h2 = hit_for("検索エンジン", 2, DefaultOperator::And, None);
        assert_eq!(h2.highlighted_title.as_deref(), Some("Rust<mark>検索エンジン</mark>v2の設計"));
        assert_eq!(
            h2.snippet.as_deref(),
            Some("高速な全文<mark>検索エンジン</mark>をRustで実装し、日本語と中国語に対応します。")
        );

        let h3 = hit_for("서울특별시", 3, DefaultOperator::And, Some(24));
        assert_eq!(h3.highlighted_title.as_deref(), Some("<mark>서울특별시</mark> 관광 안내"));
        let snip3 = h3.snippet.as_deref().unwrap();
        assert!(snip3.contains("<mark>서울특별시</mark>"), "{snip3}");
        assert!(unmarked(snip3).strip_suffix("...").unwrap().chars().count() <= 24, "{snip3}");

        let h4 = hit_for("\"搜索引擎优化\"", 4, DefaultOperator::Or, Some(24));
        assert_eq!(h4.highlighted_title.as_deref(), Some("<mark>搜索引擎优化</mark>指南"));
        // Body doesn't have "优化" so snippet shows valid UTF-8 opening of body.
        let snip4 = h4.snippet.as_deref().unwrap();
        assert_ne!(snip4, "");
        assert!(unmarked(snip4).strip_suffix("...").unwrap().chars().count() <= 24, "{snip4}");

        // Exact-phrase highlighting distinguishes contiguous `東京都` from space-separated `東京 京都`
        // even when both occur in the same body (doc 6).
        let h6_contig = hit_for("\"東京都\"", 6, DefaultOperator::Or, None);
        assert_eq!(h6_contig.highlighted_title.as_deref(), Some("<mark>東京都</mark>庁"));
        assert_eq!(
            h6_contig.snippet.as_deref(),
            Some("大<mark>東京都</mark>と東京 京都を区別します。")
        );

        let h6_sep = hit_for("\"東京 京都\"", 6, DefaultOperator::Or, None);
        assert_eq!(h6_sep.highlighted_title.as_deref(), Some("東京都庁"));
        assert_eq!(
            h6_sep.snippet.as_deref(),
            Some("大東京都と<mark>東京 京都</mark>を区別します。")
        );

        let h7_sep = hit_for("\"東京 京都\"", 7, DefaultOperator::Or, None);
        assert_eq!(h7_sep.highlighted_title.as_deref(), Some("<mark>東京 京都</mark>"));
        assert_eq!(h7_sep.snippet.as_deref(), Some("<mark>東京 京都</mark>の旅行計画。"));

        // Prefix highlight on halfwidth Katakana includes the attached voicing mark `ﾟ`.
        let h8_hw = hit_for("ﾊ*", 8, DefaultOperator::Or, None);
        assert_eq!(h8_hw.highlighted_title.as_deref(), Some("<mark>ﾊﾟ</mark>ﾝ屋"));
        assert_eq!(h8_hw.snippet.as_deref(), Some("焼きたての<mark>ﾊﾟ</mark>ﾝとﾎﾟﾝ酢。"));

        // JSON round-trip preserves `cjk_cont` for contiguous phrases while keeping separated
        // phrases compact (omitting empty `cjk_cont`) and preserving distinct hit sets.
        let contig_q = typed("\"東京都\"");
        let sep_q = typed("\"東京 京都\"");
        let contig_json = serde_json::to_string(&contig_q).unwrap();
        let sep_json = serde_json::to_string(&sep_q).unwrap();
        assert!(contig_json.contains("cjk_cont"), "{contig_json}");
        assert!(!sep_json.contains("cjk_cont"), "{sep_json}");
        let contig_rt: QueryKind = serde_json::from_str(&contig_json).unwrap();
        let sep_rt: QueryKind = serde_json::from_str(&sep_json).unwrap();
        let mut contig_ids: Vec<u64> = engine
            .search(&SearchRequest { query: contig_rt, limit: 20, ..SearchRequest::default() })
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.id)
            .collect();
        contig_ids.sort_unstable();
        let mut sep_ids: Vec<u64> = engine
            .search(&SearchRequest { query: sep_rt, limit: 20, ..SearchRequest::default() })
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.id)
            .collect();
        sep_ids.sort_unstable();
        assert_eq!(contig_ids, [6]);
        assert_eq!(sep_ids, [6, 7]);
    });
}

#[test]
fn cjk_phrase_matches_across_other_field_interleaving_linear_and_binary_search() {
    // `東京` at logical pos 1 in `title` (`cont=1`, enc=12) while `body` has `東京` at pos 1
    // (`cont=0`, enc=10), which lies strictly between `t0=8` and `t1=12`.
    let many_body = "x 東京 ".repeat(12);
    let docs = [
        doc(1, "大東京都", "", &many_body),
        doc(2, "大東京都", "", "x 東京"),
        doc(3, "大東京 京都", "", &many_body),
    ];
    in_memory_and_saved("cjk_any_cont_interleave", &docs, |engine| {
        let req =
            SearchRequest { query: typed("\"東京都\""), limit: 10, ..SearchRequest::default() };
        let mut ids: Vec<u64> =
            engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2]);
        let mut matched_ids = Vec::new();
        let mut reader = engine.search_ids(&req, None).unwrap();
        while reader.left() > 0 {
            reader.read_numbers(&mut matched_ids);
        }
        matched_ids.sort_unstable();
        assert_eq!(matched_ids, [1, 2]);
    });
}

#[test]
fn cjk_structured_queries_exclude_terms_and_synonyms_work_in_l0_and_segments() {
    let dir = temp_dir("cjk_structured_and_synonyms");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [["korea", "한국어"]],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = serde_json::json!([
        { "id": 1, "title": "Visit Korea", "body": "Travel guide for Korea." },
        { "id": 2, "title": "한국어 공부", "body": "매일 한국어 연습." },
        { "id": 3, "title": "한국 국어", "body": "한국 국어 분리 문서." },
        { "id": 4, "title": "東京都庁", "body": "rust 東京都 案内" },
        { "id": 5, "title": "東京 京都", "body": "rust 東京 京都 旅行" },
    ]);
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let search_ids_both = |req: &SearchRequest| -> Vec<u64> {
            let mut from_search: Vec<u64> =
                engine.search(req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_search, from_ids, "search vs search_ids mismatch flush={flush}");
            from_search
        };

        // Structured `Terms` with `require_all: true` requires all bigrams (`東京` AND `京都`),
        // matching both contiguous `東京都` (doc 4) and separated `東京 京都` (doc 5), while
        // structured `Phrase` requires contiguous `東京都` only (doc 4).
        let struct_terms = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["東京都".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: true,
            },
            ..SearchRequest::default()
        };
        assert_eq!(search_ids_both(&struct_terms), [4, 5], "structured Terms flush={flush}");

        let struct_phrase = SearchRequest {
            query: QueryKind::Phrase {
                terms: vec!["東京都".into()],
                slop: 0,
                cjk_cont: Vec::new(),
                open_start: false,
                open_end: false,
                field_mask: FieldMask::All,
                highlight: true,
            },
            ..SearchRequest::default()
        };
        assert_eq!(search_ids_both(&struct_phrase), [4], "structured Phrase flush={flush}");

        // Explicit `exclude_terms` and `-東京都` exclude contiguous `東京都` without excluding
        // space-separated `東京 京都`.
        let excl_req = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["rust".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            exclude_terms: vec!["東京都".into()],
            ..SearchRequest::default()
        };
        assert_eq!(search_ids_both(&excl_req), [5], "exclude_terms flush={flush}");

        let parsed_excl = ParsedSearchRequest {
            query: "rust".into(),
            exclude_terms: vec!["東京都".into()],
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        assert_eq!(search_ids_both(&parsed_excl), [5], "parsed exclude_terms flush={flush}");

        let text_excl = ParsedSearchRequest {
            query: "rust -東京都".into(),
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        assert_eq!(search_ids_both(&text_excl), [5], "text -東京都 flush={flush}");

        // Bidirectional CJK compound synonyms (`korea` <-> `한국어`):
        // - `korea` expands `한국어` as a contiguous phrase, matching doc 1 (`Korea`) and doc 2
        //   (`한국어`) while excluding doc 3 (`한국 국어`).
        // - plain `한국어` expands to its bigrams + `korea`, matching docs 1, 2, and 3.
        for (q, want) in [("korea", vec![1u64, 2]), ("한국어", vec![1, 2, 3])] {
            let req = ParsedSearchRequest {
                query: q.into(),
                highlight: true,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            assert_eq!(search_ids_both(&req), want, "synonym text `{q}` flush={flush}");
            let hits = engine.search(&req).unwrap().hits;
            let h1 = hits.iter().find(|h| h.id == 1).unwrap();
            let h2 = hits.iter().find(|h| h.id == 2).unwrap();
            assert_eq!(h1.highlighted_title.as_deref(), Some("Visit <mark>Korea</mark>"));
            assert_eq!(h2.highlighted_title.as_deref(), Some("<mark>한국어</mark> 공부"));

            let struct_syn = SearchRequest {
                query: QueryKind::Terms {
                    terms: vec![q.into()],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: true,
                },
                ..SearchRequest::default()
            };
            assert_eq!(search_ids_both(&struct_syn), want, "synonym struct `{q}` flush={flush}");
        }
    }

    // Mismatched `cjk_cont` length is rejected by `check_size`.
    let bad = SearchRequest {
        query: QueryKind::Phrase {
            terms: vec!["東京".into(), "京都".into()],
            slop: 0,
            cjk_cont: vec![false, true, true],
            open_start: false,
            open_end: false,
            field_mask: FieldMask::All,
            highlight: false,
        },
        ..SearchRequest::default()
    };
    assert!(bad.check_size().is_err());
}

#[test]
fn cjk_plain_or_and_vs_quoted_phrase_semantics_in_l0_and_segments() {
    use talonsearch_core::DefaultOperator;

    let docs = [
        doc(1, "東京都庁", "", "東京都庁のご案内"),
        doc(2, "東京駅と京都駅", "", "東京から京都への新幹線"),
        doc(3, "東京ガイド", "", "東京だけの観光案内"),
    ];
    in_memory_and_saved("cjk_plain_or_and_phrase", &docs, |engine| {
        // Plain OR `東京都` matches docs with any bigram (`東京` or `京都`) and ranks contiguous
        // `東京都` (doc 1) strictly above single-bigram `東京` (doc 3).
        let or_hits = search_with(
            engine,
            "東京都",
            ParsedSearchRequest {
                default_operator: DefaultOperator::Or,
                limit: 10,
                ..ParsedSearchRequest::default()
            },
        );
        let or_ids: Vec<u64> = or_hits.iter().map(|h| h.id).collect();
        assert!(or_ids.contains(&1) && or_ids.contains(&2) && or_ids.contains(&3), "{or_ids:?}");
        let pos1 = or_ids.iter().position(|&id| id == 1).unwrap();
        let pos3 = or_ids.iter().position(|&id| id == 3).unwrap();
        assert!(pos1 < pos3, "contiguous 東京都 must rank above partial 東京: {or_ids:?}");

        // Plain AND `東京都` matches both contiguous `東京都` (doc 1) and separated `東京 ... 京都`
        // (doc 2), excluding single-bigram doc 3.
        let mut and_ids: Vec<u64> = search_with(
            engine,
            "東京都",
            ParsedSearchRequest {
                default_operator: DefaultOperator::And,
                limit: 10,
                ..ParsedSearchRequest::default()
            },
        )
        .into_iter()
        .map(|h| h.id)
        .collect();
        and_ids.sort_unstable();
        assert_eq!(and_ids, [1, 2]);

        // Quoted `"東京都"` requires contiguous `東京都` (doc 1 only).
        let phrase_ids: Vec<u64> =
            search_with(engine, "\"東京都\"", ParsedSearchRequest::default())
                .into_iter()
                .map(|h| h.id)
                .collect();
        assert_eq!(phrase_ids, [1]);
    });
}

#[test]
fn cjk_compound_synonyms_do_not_chain_second_hop_in_l0_and_segments() {
    use talonsearch_core::DefaultOperator;

    let dir = temp_dir("cjk_synonym_no_second_hop");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [["韓国語", "korean"], ["korean", "hangul"]],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = serde_json::json!([
        { "id": 1, "title": "韓国語 入門", "body": "韓国語の文法" },
        { "id": 2, "title": "korean guide", "body": "learn korean" },
        { "id": 3, "title": "hangul alphabet", "body": "hangul chart" },
    ]);
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let check = |req: &SearchRequest, want: &[u64], label: &str| {
            let mut from_search: Vec<u64> =
                engine.search(req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            assert_eq!(from_search, want, "search {label} flush={flush}");

            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_ids, want, "search_ids {label} flush={flush}");

            let (page_hits, _) = engine.first_hits(req.clone(), Some(10)).unwrap();
            let mut from_pages: Vec<u64> = page_hits.into_iter().map(|h| h.id).collect();
            from_pages.sort_unstable();
            assert_eq!(from_pages, want, "first_hits {label} flush={flush}");
        };

        for op in [DefaultOperator::Or, DefaultOperator::And] {
            let req_kr = ParsedSearchRequest {
                query: "韓国語".into(),
                default_operator: op,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            check(&req_kr, &[1, 2], &format!("韓国語 {op:?}"));

            let req_en = ParsedSearchRequest {
                query: "korean".into(),
                default_operator: op,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            check(&req_en, &[1, 2, 3], &format!("korean {op:?}"));

            let req_hg = ParsedSearchRequest {
                query: "hangul".into(),
                default_operator: op,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            check(&req_hg, &[2, 3], &format!("hangul {op:?}"));
        }
    }
}

#[test]
fn cjk_prefix_infix_infix_terms_and_fuzzy_match_compounds_and_do_not_leak_distance() {
    let docs = [
        doc(1, "東京都庁", "", "東京都庁のご案内"),
        doc(2, "東京 京都", "", "東京 京都の旅行"),
        doc(3, "1", "", "1 only digit"),
    ];
    in_memory_and_saved("cjk_pattern_and_fuzzy", &docs, |engine| {
        let check = |req: &SearchRequest, label: &str| {
            let mut from_search: Vec<u64> =
                engine.search(req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            assert_eq!(from_search, [1], "search {label}");

            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_ids, [1], "search_ids {label}");
        };

        for text in ["東京都*", "*東京都*", "東京都~1"] {
            let req = ParsedSearchRequest { query: text.into(), ..ParsedSearchRequest::default() }
                .into_search_request(engine.mapper())
                .unwrap();
            check(&req, text);
        }

        let structured: &[(&str, QueryKind)] = &[
            (
                "Prefix",
                QueryKind::Prefix {
                    prefix: "東京都".into(),
                    field_mask: FieldMask::All,
                    highlight: true,
                    prefer_exact: false,
                },
            ),
            (
                "Infix",
                QueryKind::Infix {
                    needle: "東京都".into(),
                    field_mask: FieldMask::All,
                    highlight: true,
                },
            ),
            (
                "InfixTerms",
                QueryKind::InfixTerms {
                    needles: vec!["東京都".into()],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: true,
                },
            ),
            (
                "Fuzzy",
                QueryKind::Fuzzy {
                    term: "東京都".into(),
                    max_dist: 1,
                    field_mask: FieldMask::All,
                    highlight: true,
                },
            ),
        ];
        for (name, query) in structured {
            let req = SearchRequest { query: query.clone(), ..SearchRequest::default() };
            check(&req, name);
        }
    });
}

#[test]
fn cjk_expanded_phrase_size_limits_agree_across_text_structured_combined_and_excludes() {
    let dir = temp_dir("cjk_phrase_limits");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    engine.upsert_batch_live(vec![doc(1, "rust", "", "rust 東京")]).unwrap();

    // `n` bigrams come from `n + 1` contiguous CJK characters.
    let cjk_of_bigrams = |n: usize| "東".repeat(n + 1);

    for (bigrams, ok) in [(255usize, true), (256, true), (257, false)] {
        let compound = cjk_of_bigrams(bigrams);
        let text_phrase = ParsedSearchRequest {
            query: format!("\"{compound}\""),
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper());
        assert_eq!(text_phrase.is_ok(), ok, "text phrase {bigrams}");

        let struct_phrase = SearchRequest {
            query: QueryKind::Phrase {
                terms: vec![compound.clone()],
                slop: 0,
                cjk_cont: Vec::new(),
                open_start: false,
                open_end: false,
                field_mask: FieldMask::All,
                highlight: false,
            },
            ..SearchRequest::default()
        };
        let nested_combined = SearchRequest {
            query: QueryKind::Combined {
                all: vec![struct_phrase.query.clone()],
                any: Vec::new(),
                none: Vec::new(),
                prefer: Vec::new(),
                highlight: false,
            },
            ..SearchRequest::default()
        };
        let excluded_compound = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["rust".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            exclude_terms: vec![compound.clone()],
            ..SearchRequest::default()
        };

        for (label, req) in [
            ("structured phrase", &struct_phrase),
            ("nested combined", &nested_combined),
            ("exclude_terms", &excluded_compound),
        ] {
            assert_eq!(req.check_size().is_ok(), ok, "check_size {label} {bigrams}");
            let s_res = engine.search(req);
            assert_eq!(s_res.is_ok(), ok, "search {label} {bigrams}");
            if let Err(e) = s_res {
                assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{label} {bigrams}");
            }
            let i_res = engine.search_ids(req, None);
            assert_eq!(i_res.is_ok(), ok, "search_ids {label} {bigrams}");
            if let Err(e) = i_res {
                assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{label} {bigrams}");
            }
            let p_res = engine.first_hits(req.clone(), Some(5));
            assert_eq!(p_res.is_ok(), ok, "first_hits {label} {bigrams}");
            if let Err(e) = p_res {
                assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{label} {bigrams}");
            }
        }
    }
}

#[test]
fn cjk_complete_recovers_full_compounds_and_respects_filters_in_l0_and_segments() {
    use talonsearch_core::CompleteRequest;

    let dir = temp_dir("cjk_complete_filtered");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "fields": { "shop": "customer", "title": "title", "body": "text" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = serde_json::json!([
        { "id": 1, "shop": 1, "title": "한국어 교재", "body": "서울특별시 여행" },
        { "id": 2, "shop": 1, "title": "東京タワー", "body": "東京タワー観光" },
        { "id": 3, "shop": 2, "title": "한국사 정리", "body": "東京駅ガイド" },
    ]);
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    let filter1 = engine.mapper().read_filter(serde_json::json!({ "shop": 1 })).unwrap();
    let filter2 = engine.mapper().read_filter(serde_json::json!({ "shop": 2 })).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let ask = |q: &str, filter: &talonsearch_core::FilterSpec| {
            let mut req = CompleteRequest::new(q);
            req.filter = filter.clone();
            req.limit = 5;
            engine.complete(&req).unwrap().completions
        };
        assert_eq!(ask("한국", &filter1), ["한국어"], "flush={flush}");
        assert_eq!(ask("hello 한국", &filter1), ["hello 한국어"], "flush={flush}");
        assert_eq!(ask("한국", &filter2), ["한국사"], "flush={flush}");
        assert_eq!(ask("東京タ", &filter1), ["東京タワー", "東京タワー観光"], "flush={flush}");
        assert_eq!(ask("東京", &filter2), ["東京駅ガイド"], "flush={flush}");
        assert_eq!(ask("서울", &filter1), ["서울특별시"], "flush={flush}");
        assert_eq!(ask("서울", &filter2), Vec::<String>::new(), "flush={flush}");
    }
}

#[test]
fn cjk_complete_does_not_exhaust_budget_on_exact_only_docs_in_same_or_later_segment() {
    use talonsearch_core::CompleteRequest;

    // 1. 257 exact-only `東京` docs + 1 `東京駅` doc in the same segment (and L0).
    let dir_same = temp_dir("cjk_complete_exact_only_same");
    let engine_same = TalonEngine::create_empty(&dir_same.0, IndexSchema::default()).unwrap();
    let mut batch: Vec<DocInput> = (1..=257).map(|id| doc(id, "東京", "", "東京")).collect();
    batch.push(doc(258, "東京駅", "", "東京駅"));
    engine_same.upsert_batch_live(batch).unwrap();
    for flush in [false, true] {
        if flush {
            engine_same.flush_l0(1).unwrap();
        }
        let got = engine_same.complete(&CompleteRequest::new("東京")).unwrap().completions;
        assert_eq!(got, ["東京駅"], "same segment flush={flush}");
    }

    // 2. 257 exact-only `東京` docs in segment 1, followed by 1 `東京駅` doc in segment 2.
    let dir_later = temp_dir("cjk_complete_exact_only_later");
    let engine_later = TalonEngine::create_empty(&dir_later.0, IndexSchema::default()).unwrap();
    let exact_batch: Vec<DocInput> = (1..=257).map(|id| doc(id, "東京", "", "東京")).collect();
    engine_later.upsert_batch_live(exact_batch).unwrap();
    engine_later.flush_l0(1).unwrap();
    engine_later.upsert_batch_live(vec![doc(258, "東京駅", "", "東京駅")]).unwrap();
    engine_later.flush_l0(2).unwrap();
    let got = engine_later.complete(&CompleteRequest::new("東京")).unwrap().completions;
    assert_eq!(got, ["東京駅"], "later segment");
}

#[test]
fn mixed_script_cjk_synonyms_work_bidirectionally_and_keep_spaced_queries_distinct() {
    use talonsearch_core::DefaultOperator;

    let dir = temp_dir("cjk_mixed_script_synonyms");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [["Rust検索", "finder"]],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = serde_json::json!([
        { "id": 1, "title": "Rust検索ガイド", "body": "高速なRust検索エンジン" },
        { "id": 2, "title": "Fast finder", "body": "A fast finder utility" },
        { "id": 3, "title": "Rust language", "body": "Systems programming in Rust" },
    ]);
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let ids = |q: &str, op: DefaultOperator| -> Vec<u64> {
            let req = ParsedSearchRequest {
                query: q.into(),
                default_operator: op,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            let mut from_search: Vec<u64> =
                engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(&req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_search, from_ids, "{q} {op:?} flush={flush}");
            from_search
        };

        // Contiguous `Rust検索` triggers the `[Rust検索, finder]` synonym in both directions.
        assert_eq!(ids("Rust検索", DefaultOperator::And), [1, 2], "Rust検索 AND flush={flush}");
        assert_eq!(ids("Rust検索", DefaultOperator::Or), [1, 2, 3], "Rust検索 OR flush={flush}");
        assert_eq!(ids("finder", DefaultOperator::And), [1, 2], "finder AND flush={flush}");
        assert_eq!(ids("finder", DefaultOperator::Or), [1, 2], "finder OR flush={flush}");

        // Spaced `Rust 検索` does NOT trigger the contiguous `Rust検索` synonym (`finder` doc 2 excluded).
        assert_eq!(ids("Rust 検索", DefaultOperator::And), [1], "spaced AND flush={flush}");
        assert_eq!(ids("Rust 検索", DefaultOperator::Or), [1, 3], "spaced OR flush={flush}");
    }
}

#[test]
fn cjk_complete_concurrent_with_live_upserts_does_not_deadlock() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use talonsearch_core::CompleteRequest;

    let dir = temp_dir("cjk_complete_concurrent");
    let engine = Arc::new(TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap());
    engine.upsert_batch_live(vec![doc(1, "東京タワー", "", "東京タワー案内")]).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let writer_engine = Arc::clone(&engine);
    let writer_stop = Arc::clone(&stop);
    let writer = std::thread::spawn(move || {
        let mut id = 2u64;
        while !writer_stop.load(Ordering::Relaxed) && id < 250 {
            writer_engine.upsert_batch_live(vec![doc(id, "東京駅", "", "東京駅ホーム")]).unwrap();
            id += 1;
        }
    });

    for _ in 0..120 {
        let got = engine.complete(&CompleteRequest::new("東京")).unwrap().completions;
        assert!(!got.is_empty(), "expected CJK completions during concurrent writes");
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().expect("writer thread completed without deadlock");
}

#[test]
fn cjk_complete_ranks_dominant_completion_across_segments_and_long_runs() {
    use talonsearch_core::CompleteRequest;

    // 1. Multi-segment in both orders: 256 `東京駅` in one segment vs 500 `東京大学` in the other.
    for station_first in [true, false] {
        let dir = temp_dir(&format!("cjk_complete_order_{station_first}"));
        let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
        let stations: Vec<DocInput> = (1..=256).map(|id| doc(id, "東京駅", "", "東京駅")).collect();
        let universities: Vec<DocInput> =
            (1001..=1500).map(|id| doc(id, "東京大学", "", "東京大学")).collect();
        if station_first {
            engine.upsert_batch_live(stations).unwrap();
            engine.flush_l0(1).unwrap();
            engine.upsert_batch_live(universities).unwrap();
            engine.flush_l0(2).unwrap();
        } else {
            engine.upsert_batch_live(universities).unwrap();
            engine.flush_l0(1).unwrap();
            engine.upsert_batch_live(stations).unwrap();
            engine.flush_l0(2).unwrap();
        }
        let got = engine.complete(&CompleteRequest::new("東京")).unwrap().completions;
        assert_eq!(
            got.first().map(String::as_str),
            Some("東京大学"),
            "station_first={station_first}: {got:?}"
        );
    }

    // 2. Single segment / L0 with 255, 256, and 257 earlier `東京駅` docs followed by 500 `東京大学`.
    for earlier in [255u64, 256, 257] {
        let dir = temp_dir(&format!("cjk_complete_single_{earlier}"));
        let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
        let mut batch: Vec<DocInput> =
            (1..=earlier).map(|id| doc(id, "東京駅", "", "東京駅")).collect();
        batch.extend((1001..=1500).map(|id| doc(id, "東京大学", "", "東京大学")));
        engine.upsert_batch_live(batch).unwrap();
        for flush in [false, true] {
            if flush {
                engine.flush_l0(1).unwrap();
            }
            let got = engine.complete(&CompleteRequest::new("東京")).unwrap().completions;
            assert_eq!(
                got.first().map(String::as_str),
                Some("東京大学"),
                "earlier={earlier} flush={flush}: {got:?}"
            );
        }
    }
}

#[test]
fn unrelated_cjk_synonym_group_keeps_large_ascii_synonyms_linear_and_working() {
    let dir = temp_dir("cjk_unrelated_large_ascii_syns");
    let big_group: Vec<String> = (0..1_000).map(|i| format!("synword{i}")).collect();
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [
            ["韓国語", "korean"],
            big_group,
        ],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = serde_json::json!([
        { "id": 1, "title": "synword999 guide", "body": "body" },
        { "id": 2, "title": "korean lesson", "body": "body" },
        { "id": 3, "title": "韓国語入門", "body": "body" },
    ]);
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let ascii_req =
            ParsedSearchRequest { query: "synword0".into(), ..ParsedSearchRequest::default() }
                .into_search_request(engine.mapper())
                .unwrap();
        let ascii_hits: Vec<u64> =
            engine.search(&ascii_req).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(ascii_hits, [1], "large ASCII group flush={flush}");

        let cjk_req =
            ParsedSearchRequest { query: "韓国語".into(), ..ParsedSearchRequest::default() }
                .into_search_request(engine.mapper())
                .unwrap();
        let mut cjk_hits: Vec<u64> =
            engine.search(&cjk_req).unwrap().hits.into_iter().map(|h| h.id).collect();
        cjk_hits.sort_unstable();
        assert_eq!(cjk_hits, [2, 3], "CJK group flush={flush}");
    }
}

#[test]
fn cjk_fuzzy_compound_distinguishes_byte_edit_distances_in_l0_and_segments() {
    let dir = temp_dir("cjk_fuzzy_compound_dist");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    // UTF-8 byte distances from `大阪布` (`布` = E5 B8 83):
    // - `大阪布`: 0 bytes
    // - `大阪市` (`市` = E5 B8 82): 1 byte
    // - `大阪府` (`府` = E5 BA 9C): 2 bytes
    // - `大阪都` (`都` = E9 83 BD): 3 bytes
    engine
        .upsert_batch_live(vec![
            doc(1, "大阪布ガイド", "", "大阪布"),
            doc(2, "大阪市ガイド", "", "大阪市"),
            doc(3, "大阪府ガイド", "", "大阪府"),
            doc(4, "大阪都ガイド", "", "大阪都"),
            doc(5, "大阪 市", "", "大阪 市"),
            doc(6, "numbers", "", "only 1 2"),
        ])
        .unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let check = |req: &SearchRequest, expected: &[u64], label: &str| {
            let mut from_search: Vec<u64> =
                engine.search(req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_search, expected, "search {label} flush={flush}");
            assert_eq!(from_ids, expected, "search_ids {label} flush={flush}");
        };

        let text_d1 =
            ParsedSearchRequest { query: "大阪布~1".into(), ..ParsedSearchRequest::default() }
                .into_search_request(engine.mapper())
                .unwrap();
        check(&text_d1, &[1, 2], "text ~1");

        let text_d2 =
            ParsedSearchRequest { query: "大阪布~2".into(), ..ParsedSearchRequest::default() }
                .into_search_request(engine.mapper())
                .unwrap();
        check(&text_d2, &[1, 2, 3], "text ~2");

        for (dist, expected) in [(0u8, &[1u64][..]), (1, &[1, 2][..]), (2, &[1, 2, 3][..])] {
            let req = SearchRequest {
                query: QueryKind::Fuzzy {
                    term: "大阪布".into(),
                    max_dist: dist,
                    field_mask: FieldMask::All,
                    highlight: true,
                },
                ..SearchRequest::default()
            };
            check(&req, expected, &format!("structured max_dist={dist}"));
        }
    }
}

#[test]
fn mixed_script_wildcards_require_physical_adjacency_in_l0_and_segments() {
    let dir = temp_dir("cjk_mixed_script_wildcards");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    engine
        .upsert_batch_live(vec![
            doc(1, "rust検索エンジン", "", "rust検索エンジン"),
            doc(2, "myrust検索ツール", "", "myrust検索ツール"),
            doc(3, "rust 検索", "", "rust 検索"),
            doc(4, "rust / 検索", "", "rust / 検索"),
            doc(5, "rust-検索", "", "rust-検索"),
        ])
        .unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let check = |req: &SearchRequest, expected: &[u64], label: &str| {
            let mut from_search: Vec<u64> =
                engine.search(req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_search, expected, "search {label} flush={flush}");
            assert_eq!(from_ids, expected, "search_ids {label} flush={flush}");
        };

        let text_prefix =
            ParsedSearchRequest { query: "rust検索*".into(), ..ParsedSearchRequest::default() }
                .into_search_request(engine.mapper())
                .unwrap();
        check(&text_prefix, &[1], "text rust検索*");

        let struct_prefix = SearchRequest {
            query: QueryKind::Prefix {
                prefix: "rust検索".into(),
                prefer_exact: false,
                field_mask: FieldMask::All,
                highlight: true,
            },
            ..SearchRequest::default()
        };
        check(&struct_prefix, &[1], "structured Prefix");

        let text_infix =
            ParsedSearchRequest { query: "*rust検索*".into(), ..ParsedSearchRequest::default() }
                .into_search_request(engine.mapper())
                .unwrap();
        check(&text_infix, &[1, 2], "text *rust検索*");

        let struct_infix = SearchRequest {
            query: QueryKind::Infix {
                needle: "rust検索".into(),
                field_mask: FieldMask::All,
                highlight: true,
            },
            ..SearchRequest::default()
        };
        check(&struct_infix, &[1, 2], "structured Infix");

        let struct_infix_terms = SearchRequest {
            query: QueryKind::InfixTerms {
                needles: vec!["rust検索".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: true,
            },
            ..SearchRequest::default()
        };
        check(&struct_infix_terms, &[1, 2], "structured InfixTerms");
    }
}

#[test]
fn cjk_prefix_last_term_preserves_trailing_latin_prefix_in_l0_and_segments() {
    use talonsearch_core::DefaultOperator;

    let dir = temp_dir("cjk_prefix_last_term_mixed");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    engine
        .upsert_batch_live(vec![
            doc(1, "東京tower", "", "東京tower展望台"),
            doc(2, "東京タワー", "", "東京の景色"),
            doc(3, "tower guide", "", "tower notes"),
        ])
        .unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let and_req = ParsedSearchRequest {
            query: "東京tow".into(),
            default_operator: DefaultOperator::And,
            prefix_last_term: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        let explicit_req = ParsedSearchRequest {
            query: "東京tow*".into(),
            default_operator: DefaultOperator::And,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        let and_ids: Vec<u64> =
            engine.search(&and_req).unwrap().hits.into_iter().map(|h| h.id).collect();
        let explicit_ids: Vec<u64> =
            engine.search(&explicit_req).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(and_ids, [1], "東京tow prefix_last_term AND flush={flush}");
        assert_eq!(and_ids, explicit_ids, "agrees with 東京tow* flush={flush}");

        let or_req = ParsedSearchRequest {
            query: "東京tow".into(),
            default_operator: DefaultOperator::Or,
            prefix_last_term: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        let or_hits: Vec<u64> =
            engine.search(&or_req).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(or_hits.first().copied(), Some(1), "東京tow OR rank #1 flush={flush}");
        let mut or_sorted = or_hits;
        or_sorted.sort_unstable();
        assert_eq!(or_sorted, [1, 2, 3], "東京tow OR hits flush={flush}");
    }
}

#[test]
fn cjk_synonym_does_not_second_hop_when_typo_correction_fires() {
    use talonsearch_core::DefaultOperator;

    let dir = temp_dir("cjk_synonym_typo_no_second_hop");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [
            ["韓国語", "korean"],
            ["korean", "hangul"],
        ],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let mut raw_docs = vec![
        serde_json::json!({ "id": 1, "title": "韓国語 attendance", "body": "attendance record" }),
        serde_json::json!({ "id": 2, "title": "korean attendance", "body": "attendance record" }),
        serde_json::json!({ "id": 3, "title": "hangul attendance", "body": "attendance record" }),
    ];
    for id in 4..=40u64 {
        raw_docs.push(serde_json::json!({
            "id": id,
            "title": "general attendance",
            "body": "attendance log",
        }));
    }
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&raw_docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let req = ParsedSearchRequest {
            query: "韓国語 atendance".into(),
            default_operator: DefaultOperator::And,
            allow_typos: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();

        let resp = engine.search(&req).unwrap();
        assert!(
            resp.similar_words.iter().any(|s| s.word == "atendance"),
            "expected typo correction for atendance flush={flush}: {:?}",
            resp.similar_words
        );
        let mut from_search: Vec<u64> = resp.hits.into_iter().map(|h| h.id).collect();
        from_search.sort_unstable();
        assert_eq!(from_search, [1, 2], "search must exclude second-hop hangul flush={flush}");

        let mut from_ids = Vec::new();
        let mut reader = engine.search_ids(&req, None).unwrap();
        while reader.left() > 0 {
            reader.read_numbers(&mut from_ids);
        }
        from_ids.sort_unstable();
        assert_eq!(from_ids, [1, 2], "search_ids must exclude second-hop hangul flush={flush}");

        let mut from_scored_ids = Vec::new();
        let mut scored_reader = engine.search_ids_scored(&req, None).unwrap();
        while scored_reader.left() > 0 {
            scored_reader.read_numbers(&mut from_scored_ids);
        }
        from_scored_ids.sort_unstable();
        assert_eq!(
            from_scored_ids,
            [1, 2],
            "search_ids_scored must exclude second-hop hangul flush={flush}"
        );

        let (paged_hits, _) = engine.first_hits(req, Some(10)).unwrap();
        let mut from_pages: Vec<u64> = paged_hits.into_iter().map(|h| h.id).collect();
        from_pages.sort_unstable();
        assert_eq!(from_pages, [1, 2], "first_hits must exclude second-hop hangul flush={flush}");
    }
}

#[test]
fn cjk_fuzzy_compound_preserves_exact_and_near_matches_past_256_dictionary_combos() {
    let dir = temp_dir("cjk_fuzzy_past_256_combos");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    // Index 25 standalone letters `a`..`y` so `z東京z~2` has > 256 dictionary combinations
    // lexically preceding `z`, plus exact `z東京z` and valid near compounds.
    let mut batch: Vec<DocInput> = (b'a'..=b'y')
        .enumerate()
        .map(|(i, b)| {
            let s = (b as char).to_string();
            doc(i as u64 + 1, &s, "", &s)
        })
        .collect();
    batch.push(doc(100, "z東京z", "", "z東京z"));
    batch.push(doc(101, "a東京z", "", "a東京z"));
    batch.push(doc(102, "y東京y", "", "y東京y"));
    // Deleting both `z`s from `z東京z` is distance 2 (`東京`), whereas `z 東 京 z` is > 2 bytes away.
    batch.push(doc(103, "z 東 京 z", "", "z 東 京 z"));
    engine.upsert_batch_live(batch).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let req =
            ParsedSearchRequest { query: "z東京z~2".into(), ..ParsedSearchRequest::default() }
                .into_search_request(engine.mapper())
                .unwrap();
        let mut from_search: Vec<u64> =
            engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
        from_search.sort_unstable();
        let mut from_ids = Vec::new();
        let mut reader = engine.search_ids(&req, None).unwrap();
        while reader.left() > 0 {
            reader.read_numbers(&mut from_ids);
        }
        from_ids.sort_unstable();
        assert_eq!(from_search, [100, 101, 102], "search flush={flush}");
        assert_eq!(from_ids, [100, 101, 102], "search_ids flush={flush}");
    }
}

#[test]
fn cjk_fuzzy_compound_matches_boundary_changing_edits_at_dist_1_only() {
    let run_case =
        |name: &str, docs: Vec<DocInput>, term: &str, d0: &[u64], d1: &[u64], d2: &[u64]| {
            let dir = temp_dir(name);
            let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
            engine.upsert_batch_live(docs).unwrap();
            for flush in [false, true] {
                if flush {
                    engine.flush_l0(1).unwrap();
                }
                for (dist, expected) in [(0u8, d0), (1, d1), (2, d2)] {
                    let req = SearchRequest {
                        query: QueryKind::Fuzzy {
                            term: term.to_owned(),
                            max_dist: dist,
                            field_mask: FieldMask::All,
                            highlight: true,
                        },
                        ..SearchRequest::default()
                    };
                    let mut from_search: Vec<u64> =
                        engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
                    from_search.sort_unstable();
                    let mut from_ids = Vec::new();
                    let mut reader = engine.search_ids(&req, None).unwrap();
                    while reader.left() > 0 {
                        reader.read_numbers(&mut from_ids);
                    }
                    from_ids.sort_unstable();
                    assert_eq!(from_search, expected, "{name} {term}~{dist} search flush={flush}");
                    assert_eq!(from_ids, expected, "{name} {term}~{dist} search_ids flush={flush}");
                }
            }
        };

    // 1. Deleting trailing 1-byte Latin token drops a slot (`東京x~1` -> `東京`).
    run_case(
        "cjk_fuzzy_drop_slot",
        vec![doc(1, "東京", "", "東京"), doc(2, "大阪", "", "大阪")],
        "東京x",
        &[],
        &[1],
        &[1],
    );
    // 2. Deleting intervening 1-byte Latin token merges two CJK runs (`東京x駅~1` -> `東京駅`).
    run_case(
        "cjk_fuzzy_merge_runs",
        vec![doc(1, "東京駅", "", "東京駅"), doc(2, "東京 駅", "", "東京 駅")],
        "東京x駅",
        &[],
        &[1],
        &[1],
    );
    // 3. Inserting 1- or 2-byte Latin token inside a CJK run (`東京駅~1` -> `東京x駅`, `~2` -> `東京xy駅`).
    run_case(
        "cjk_fuzzy_split_run",
        vec![
            doc(1, "東京x駅", "", "東京x駅"),
            doc(2, "東京 x 駅", "", "東京 x 駅"),
            doc(3, "東京xy駅", "", "東京xy駅"),
        ],
        "東京駅",
        &[],
        &[1],
        &[1, 3],
    );
}

#[test]
fn cjk_fuzzy_mixed_compound_uses_surface_spelling_under_english_stemming() {
    let dir = temp_dir("cjk_fuzzy_surface_stemming");
    let schema = IndexSchema { language: StemmerMode::English, ..IndexSchema::default() };
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    engine
        .upsert_batch_live(vec![
            doc(1, "leaving東京", "", "leaving東京"),
            doc(2, "leave東京", "", "leave東京"),
            doc(3, "leaving 東京", "", "leaving 東京"),
            doc(4, "other東京", "", "other東京"),
        ])
        .unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let text_req = ParsedSearchRequest {
            query: "leavinx東京~1".into(),
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        let mut from_search: Vec<u64> =
            engine.search(&text_req).unwrap().hits.into_iter().map(|h| h.id).collect();
        from_search.sort_unstable();
        let mut from_ids = Vec::new();
        let mut reader = engine.search_ids(&text_req, None).unwrap();
        while reader.left() > 0 {
            reader.read_numbers(&mut from_ids);
        }
        from_ids.sort_unstable();
        assert_eq!(from_search, [1, 2], "search leavinx東京~1 flush={flush}");
        assert_eq!(from_ids, [1, 2], "search_ids leavinx東京~1 flush={flush}");

        let d0_req = SearchRequest {
            query: QueryKind::Fuzzy {
                term: "leavinx東京".into(),
                max_dist: 0,
                field_mask: FieldMask::All,
                highlight: false,
            },
            ..SearchRequest::default()
        };
        assert!(engine.search(&d0_req).unwrap().hits.is_empty(), "d0 flush={flush}");
    }
}

#[test]
fn cjk_complete_heavy_hitter_ranks_first_past_512_distinct_singletons() {
    use talonsearch_core::{CompleteRequest, SeveralIndexes};

    let make_singletons = |count: usize, start_id: u64| -> Vec<DocInput> {
        (0..count)
            .map(|i| {
                // Distinct Han suffixes starting at U+4E00 so every doc has a unique spelling.
                let ch = char::from_u32(0x4E00 + i as u32).unwrap();
                let s = format!("東京{ch}案");
                doc(start_id + i as u64, &s, "", &s)
            })
            .collect()
    };

    // 1. Multi-segment in both orders across 511, 512, and 513 distinct earlier singletons.
    for count in [511usize, 512, 513] {
        for singletons_first in [true, false] {
            let dir = temp_dir(&format!("cjk_hh_{count}_{singletons_first}"));
            let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
            let singles = make_singletons(count, 1);
            let dominant: Vec<DocInput> =
                (2000..2500).map(|id| doc(id, "東京大学", "", "東京大学")).collect();
            if singletons_first {
                engine.upsert_batch_live(singles).unwrap();
                engine.flush_l0(1).unwrap();
                engine.upsert_batch_live(dominant).unwrap();
                engine.flush_l0(2).unwrap();
            } else {
                engine.upsert_batch_live(dominant).unwrap();
                engine.flush_l0(1).unwrap();
                engine.upsert_batch_live(singles).unwrap();
                engine.flush_l0(2).unwrap();
            }
            let got = engine.complete(&CompleteRequest::new("東京")).unwrap().completions;
            assert_eq!(
                got.first().map(String::as_str),
                Some("東京大学"),
                "count={count} singletons_first={singletons_first}: {got:?}"
            );
        }
    }

    // 2. Across SeveralIndexes: index A has 513 distinct singletons, index B has 500 `東京大学`.
    let dir_a = temp_dir("cjk_hh_several_a");
    let dir_b = temp_dir("cjk_hh_several_b");
    let eng_a = TalonEngine::create_empty(&dir_a.0, IndexSchema::default()).unwrap();
    let eng_b = TalonEngine::create_empty(&dir_b.0, IndexSchema::default()).unwrap();
    eng_a.upsert_batch_live(make_singletons(513, 1)).unwrap();
    eng_a.flush_l0(1).unwrap();
    let dom: Vec<DocInput> = (1..=500).map(|id| doc(id, "東京大学", "", "東京大学")).collect();
    eng_b.upsert_batch_live(dom).unwrap();
    eng_b.flush_l0(1).unwrap();
    let several = SeveralIndexes::new(vec![("a", &eng_a), ("b", &eng_b)]).unwrap();
    let got = several.complete(&CompleteRequest::new("東京")).unwrap().completions;
    assert_eq!(got.first().map(String::as_str), Some("東京大学"), "several: {got:?}");
}

#[test]
fn cjk_complete_samples_dominant_tail_past_16384_earlier_matches() {
    use talonsearch_core::CompleteRequest;

    // After Phase 1 (128 helpful docs), test 16_383, 16_384, and 16_385 earlier `東京駅` docs
    // followed by 20_000 tail `東京大学` docs, in both L0 (memory) and flushed segment (disk).
    for after_p1 in [16_383usize, 16_384, 16_385] {
        let dir = temp_dir(&format!("cjk_complete_tail_{after_p1}"));
        let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
        let earlier = 128 + after_p1;
        let tail = 20_000usize;
        let mut batch = Vec::with_capacity(earlier + tail);
        for id in 1..=(earlier as u64) {
            batch.push(doc(id, "東京駅", "", ""));
        }
        for id in 1..=(tail as u64) {
            batch.push(doc(earlier as u64 + id, "東京大学", "", ""));
        }
        engine.upsert_batch_live(batch).unwrap();

        for flush in [false, true] {
            if flush {
                engine.flush_l0(1).unwrap();
            }
            let got = engine.complete(&CompleteRequest::new("東京")).unwrap().completions;
            assert_eq!(
                got.first().map(String::as_str),
                Some("東京大学"),
                "after_p1={after_p1} flush={flush}: {got:?}"
            );
        }
    }
}

#[test]
fn cjk_aggregate_phrase_and_part_limits_agree_across_all_entry_points() {
    let dir = temp_dir("cjk_aggregate_limits");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    engine.upsert_batch_live(vec![doc(1, "rust", "", "rust")]).unwrap();

    let check_all = |req: &SearchRequest, ok: bool, label: &str| {
        assert_eq!(req.check_size().is_ok(), ok, "check_size {label}");
        assert_eq!(engine.search(req).is_ok(), ok, "search {label}");
        assert_eq!(engine.search_ids(req, None).is_ok(), ok, "search_ids {label}");
        assert_eq!(engine.search_ids_scored(req, None).is_ok(), ok, "search_ids_scored {label}");
        assert_eq!(engine.first_hits(req.clone(), Some(5)).is_ok(), ok, "first_hits {label}");
    };

    // 1. Aggregate phrase totals 255 / 256 / 257 across query phrase + CJK compound exclude.
    for (total, ok) in [(255usize, true), (256, true), (257, false)] {
        let ascii_words: Vec<String> = (0..(total - 2)).map(|i| format!("w{i}")).collect();
        let text_q = format!("\"{}\" -東京都", ascii_words.join(" "));
        let text_res = ParsedSearchRequest { query: text_q, ..ParsedSearchRequest::default() }
            .into_search_request(engine.mapper());
        assert_eq!(text_res.is_ok(), ok, "text aggregate phrase {total}");

        let struct_excl = SearchRequest {
            query: QueryKind::Phrase {
                terms: ascii_words.clone(),
                slop: 0,
                cjk_cont: Vec::new(),
                open_start: false,
                open_end: false,
                field_mask: FieldMask::All,
                highlight: false,
            },
            exclude_terms: vec!["東京都".into()],
            ..SearchRequest::default()
        };
        check_all(&struct_excl, ok, &format!("phrase + exclude_terms total={total}"));

        let struct_none = SearchRequest {
            query: QueryKind::Combined {
                all: vec![QueryKind::Phrase {
                    terms: ascii_words,
                    slop: 0,
                    cjk_cont: Vec::new(),
                    open_start: false,
                    open_end: false,
                    field_mask: FieldMask::All,
                    highlight: false,
                }],
                any: Vec::new(),
                none: vec![QueryKind::Terms {
                    terms: vec!["東京都".into()],
                    require_all: false,
                    field_mask: FieldMask::All,
                    highlight: false,
                }],
                prefer: Vec::new(),
                highlight: false,
            },
            ..SearchRequest::default()
        };
        check_all(&struct_none, ok, &format!("combined phrase + none total={total}"));
    }

    // 2. Generated part counts 31 / 32 / 33 (1 query part + 30/31/32 excluded CJK compounds).
    for (parts, ok) in [(31usize, true), (32, true), (33, false)] {
        let excl_count = parts - 1;
        let compounds: Vec<String> = vec!["東京都".into(); excl_count];

        let text_q = format!("rust {}", vec!["-東京都"; excl_count].join(" "));
        let text_res = ParsedSearchRequest { query: text_q, ..ParsedSearchRequest::default() }
            .into_search_request(engine.mapper());
        assert_eq!(text_res.is_ok(), ok, "text parts={parts}");

        let struct_excl = SearchRequest {
            query: QueryKind::Terms {
                terms: vec!["rust".into()],
                require_all: true,
                field_mask: FieldMask::All,
                highlight: false,
            },
            exclude_terms: compounds.clone(),
            ..SearchRequest::default()
        };
        check_all(&struct_excl, ok, &format!("exclude_terms parts={parts}"));

        let struct_none = SearchRequest {
            query: QueryKind::Combined {
                all: vec![QueryKind::Terms {
                    terms: vec!["rust".into()],
                    require_all: true,
                    field_mask: FieldMask::All,
                    highlight: false,
                }],
                any: Vec::new(),
                none: vec![QueryKind::Terms {
                    terms: compounds,
                    require_all: false,
                    field_mask: FieldMask::All,
                    highlight: false,
                }],
                prefer: Vec::new(),
                highlight: false,
            },
            ..SearchRequest::default()
        };
        check_all(&struct_none, ok, &format!("combined.none parts={parts}"));
    }

    // 3. Compound synonym expansion is bounded during expansion without penalizing ASCII groups.
    let dir_syn = temp_dir("cjk_syn_phrase_budget");
    let mut syn_group = vec!["trigger".to_owned()];
    for i in 0..33u32 {
        let ch = char::from_u32(0x4E00 + i).unwrap();
        syn_group.push(format!("東京{ch}"));
    }
    let syn_schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [syn_group],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();
    let syn_eng = TalonEngine::create_empty(&dir_syn.0, syn_schema).unwrap();
    syn_eng.upsert_batch_live(vec![doc(1, "trigger", "", "trigger")]).unwrap();
    let trig_req = SearchRequest {
        query: QueryKind::Terms {
            terms: vec!["trigger".into()],
            require_all: true,
            field_mask: FieldMask::All,
            highlight: false,
        },
        ..SearchRequest::default()
    };
    assert_eq!(syn_eng.search(&trig_req).unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        syn_eng.search_ids(&trig_req, None).unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert_eq!(
        syn_eng.search_ids_scored(&trig_req, None).unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert_eq!(
        syn_eng.first_hits(trig_req, Some(5)).unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput
    );
}

#[test]
fn cjk_prefix_last_term_preserves_mixed_script_synonyms_and_distinguishes_spaced() {
    use talonsearch_core::DefaultOperator;

    let dir = temp_dir("cjk_prefix_last_term_mixed_syn");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [["東京tower", "landmark"]],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = serde_json::json!([
        { "id": 1, "title": "東京tower", "body": "東京tower 観光" },
        { "id": 2, "title": "東京towering", "body": "東京towering 高層" },
        { "id": 3, "title": "famous landmark", "body": "city landmark" },
        { "id": 4, "title": "東京案内", "body": "東京の地図" },
        { "id": 5, "title": "towering sky", "body": "towering clouds" },
    ]);
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let run = |q: &str, op: DefaultOperator, allow_typos: bool| -> Vec<u64> {
            let req = ParsedSearchRequest {
                query: q.into(),
                default_operator: op,
                prefix_last_term: true,
                allow_typos,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            let mut ids: Vec<u64> =
                engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
            ids.sort_unstable();
            ids
        };

        for allow_typos in [false, true] {
            // Contiguous `東京tower` matches exact, longer prefix (`東京towering`), AND synonym (`landmark`).
            assert_eq!(
                run("東京tower", DefaultOperator::And, allow_typos),
                [1, 2, 3],
                "contiguous AND typos={allow_typos} flush={flush}"
            );
            assert_eq!(
                run("@title 東京tower", DefaultOperator::And, allow_typos),
                [1, 2, 3],
                "field-scoped contiguous AND typos={allow_typos} flush={flush}"
            );
            assert_eq!(
                run("東京tower", DefaultOperator::Or, allow_typos),
                [1, 2, 3, 4, 5],
                "contiguous OR typos={allow_typos} flush={flush}"
            );
            // Explicitly spaced `東京 tower` stays distinct and does NOT trigger `landmark`.
            assert_eq!(
                run("東京 tower", DefaultOperator::And, allow_typos),
                [1, 2],
                "spaced AND typos={allow_typos} flush={flush}"
            );
            assert_eq!(
                run("東京 tower", DefaultOperator::Or, allow_typos),
                [1, 2, 4, 5],
                "spaced OR typos={allow_typos} flush={flush}"
            );
        }
    }
}

#[test]
fn cjk_default_and_preserved_across_explicit_or_and_parentheses() {
    use talonsearch_core::DefaultOperator;

    let dir = temp_dir("cjk_default_and_or_parens");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [["Rust検索", "finder"]],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = serde_json::json!([
        { "id": 1, "title": "東京都庁", "body": "東京都の案内" },
        { "id": 2, "title": "東京", "body": "東京のみ" },
        { "id": 3, "title": "Osaka", "body": "Osaka guide" },
        { "id": 4, "title": "Rust検索", "body": "Rust検索エンジン" },
        { "id": 5, "title": "Rust", "body": "Rust language only" },
        { "id": 6, "title": "finder", "body": "fast finder utility" },
    ]);
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let check = |q: &str, expected: &[u64]| {
            let req = ParsedSearchRequest {
                query: q.into(),
                default_operator: DefaultOperator::And,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            let mut from_search: Vec<u64> =
                engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(&req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            let mut from_scored = Vec::new();
            let mut scored_reader = engine.search_ids_scored(&req, None).unwrap();
            while scored_reader.left() > 0 {
                scored_reader.read_numbers(&mut from_scored);
            }
            from_scored.sort_unstable();
            assert_eq!(from_search, expected, "search `{q}` flush={flush}");
            assert_eq!(from_ids, expected, "search_ids `{q}` flush={flush}");
            assert_eq!(from_scored, expected, "search_ids_scored `{q}` flush={flush}");
        };

        check("東京都 OR Osaka", &[1, 3]);
        check("(東京都) OR Osaka", &[1, 3]);
        check("((東京都)) OR Osaka", &[1, 3]);
        check("Rust検索 OR Osaka", &[3, 4, 6]);
        check("(Rust検索) OR Osaka", &[3, 4, 6]);
    }
}

#[test]
fn cjk_dead_mixed_prefix_last_term_preserves_and_with_typos_and_suggestions() {
    use talonsearch_core::DefaultOperator;

    let dir = temp_dir("cjk_dead_mixed_prefix_and");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let mut batch: Vec<DocInput> =
        (1..=35).map(|id| doc(id, "general attendance", "", "attendance log")).collect();
    batch.push(doc(100, "東京", "", "東京のみの文書"));
    batch.push(doc(101, "東京attendance", "", "東京attendanceの記録"));
    batch.push(doc(102, "attendance guide to 東京", "", "notes"));
    batch.push(doc(103, "東京", "", "attendance"));
    batch.push(doc(104, "東京 attendance", "", "notes"));
    engine.upsert_batch_live(batch).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        // Dead tail `東京zzzz` under prefix_last_term + default AND MUST exclude Tokyo-only doc 100
        // whether allow_typos or suggest_spelling is enabled.
        for (allow_typos, suggest_spelling) in [(true, false), (false, true), (true, true)] {
            let dead = ParsedSearchRequest {
                query: "東京zzzz".into(),
                default_operator: DefaultOperator::And,
                prefix_last_term: true,
                allow_typos,
                suggest_spelling,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            let hits: Vec<u64> =
                engine.search(&dead).unwrap().hits.into_iter().map(|h| h.id).collect();
            assert!(
                hits.is_empty(),
                "東京zzzz must exclude Tokyo-only doc (typos={allow_typos}, suggest={suggest_spelling}, flush={flush}): {hits:?}"
            );
        }

        // Valid corrected tail `東京atendance` finds ONLY contiguous doc 101, rejecting reversed
        // (102), cross-field (103), separated (104), and Tokyo-only (100) in ranked and ID search.
        let near_req = ParsedSearchRequest {
            query: "東京atendance".into(),
            default_operator: DefaultOperator::And,
            prefix_last_term: true,
            allow_typos: true,
            suggest_spelling: true,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        let resp = engine.search(&near_req).unwrap();
        let hits: Vec<u64> = resp.hits.iter().map(|h| h.id).collect();
        assert_eq!(hits, [101], "corrected tail ranked flush={flush}");
        assert_eq!(
            resp.did_you_mean.as_deref(),
            Some("東京attendance"),
            "did_you_mean flush={flush}"
        );

        let mut from_ids = Vec::new();
        let mut reader = engine.search_ids(&near_req, None).unwrap();
        while reader.left() > 0 {
            reader.read_numbers(&mut from_ids);
        }
        assert_eq!(from_ids, [101], "corrected tail ids flush={flush}");

        let struct_near = SearchRequest {
            query: QueryKind::Prefix {
                prefix: "東京atendance".into(),
                field_mask: FieldMask::All,
                highlight: false,
                prefer_exact: true,
            },
            allow_typos: true,
            limit: 10,
            ..SearchRequest::default()
        };
        let struct_hits: Vec<u64> =
            engine.search(&struct_near).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(struct_hits, [101], "structured corrected tail ranked flush={flush}");
        let mut struct_ids = Vec::new();
        let mut reader = engine.search_ids(&struct_near, None).unwrap();
        while reader.left() > 0 {
            reader.read_numbers(&mut struct_ids);
        }
        assert_eq!(struct_ids, [101], "structured corrected tail ids flush={flush}");
    }
}

#[test]
fn cjk_fuzzy_mixed_compound_shares_surface_matches_across_several_indexes() {
    use talonsearch_core::SeveralIndexes;

    let dir_a = temp_dir("cjk_fuzzy_multi_a");
    let dir_b = temp_dir("cjk_fuzzy_multi_b");
    let dir_all = temp_dir("cjk_fuzzy_multi_all");
    let schema = IndexSchema { language: StemmerMode::English, ..IndexSchema::default() };
    let eng_a = TalonEngine::create_empty(&dir_a.0, schema.clone()).unwrap();
    let eng_b = TalonEngine::create_empty(&dir_b.0, schema.clone()).unwrap();
    let eng_all = TalonEngine::create_empty(&dir_all.0, schema).unwrap();

    let doc_a = doc(1, "leaving東京", "", "leaving東京");
    let doc_b = doc(2, "leave東京", "", "leave東京");
    eng_a.upsert_batch_live(vec![doc_a.clone()]).unwrap();
    eng_b.upsert_batch_live(vec![doc_b.clone()]).unwrap();
    eng_all.upsert_batch_live(vec![doc_a, doc_b]).unwrap();

    for flush in [false, true] {
        if flush {
            eng_a.flush_l0(1).unwrap();
            eng_b.flush_l0(1).unwrap();
            eng_all.flush_l0(1).unwrap();
        }
        let req = ParsedSearchRequest {
            query: "leavinx東京~1".into(),
            ..ParsedSearchRequest::default()
        }
        .into_search_request(eng_all.mapper())
        .unwrap();
        let several = SeveralIndexes::new(vec![("a", &eng_a), ("b", &eng_b)]).unwrap();
        let mut multi_ids: Vec<u64> =
            several.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
        multi_ids.sort_unstable();
        let mut single_ids: Vec<u64> =
            eng_all.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
        single_ids.sort_unstable();
        assert_eq!(multi_ids, [1, 2], "SeveralIndexes flush={flush}");
        assert_eq!(multi_ids, single_ids, "agrees with single index flush={flush}");
    }
}

#[test]
fn cjk_synonym_or_branch_does_not_suppress_explicitly_typed_peer_synonyms() {
    let dir = temp_dir("cjk_syn_peer_no_suppress");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [
            ["韓国語", "korean"],
            ["korean", "hangul"],
            ["hangul", "alphabet"],
        ],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = serde_json::json!([
        { "id": 1, "title": "韓国語", "body": "韓国語の本" },
        { "id": 2, "title": "korean", "body": "korean guide" },
        { "id": 3, "title": "hangul", "body": "hangul chart" },
        { "id": 4, "title": "alphabet", "body": "alphabet primer" },
    ]);
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let check = |q: &str, expected: &[u64]| {
            let req = ParsedSearchRequest { query: q.into(), ..ParsedSearchRequest::default() }
                .into_search_request(engine.mapper())
                .unwrap();
            let mut from_search: Vec<u64> =
                engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(&req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_search, expected, "search `{q}` flush={flush}");
            assert_eq!(from_ids, expected, "search_ids `{q}` flush={flush}");
        };

        // `korean` alone still blocks the 2nd hop to `alphabet`.
        check("korean", &[1, 2, 3]);
        // Explicitly typing `korean OR hangul` preserves `hangul -> alphabet`.
        check("korean OR hangul", &[1, 2, 3, 4]);
    }
}

#[test]
fn cjk_fuzzy_compound_composes_two_distinct_boundary_insertions_at_dist_2() {
    let dir = temp_dir("cjk_fuzzy_two_boundary_ins");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    engine
        .upsert_batch_live(vec![
            doc(1, "東x京y駅", "", "東x京y駅"),
            doc(2, "東 x 京 y 駅", "", "東 x 京 y 駅"),
            doc(3, "東京駅", "", "東京駅"),
        ])
        .unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let check = |dist: u8, expected: &[u64]| {
            let req = SearchRequest {
                query: QueryKind::Fuzzy {
                    term: "東京駅".into(),
                    max_dist: dist,
                    field_mask: FieldMask::All,
                    highlight: true,
                },
                ..SearchRequest::default()
            };
            let mut from_search: Vec<u64> =
                engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(&req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_search, expected, "search 東京駅~{dist} flush={flush}");
            assert_eq!(from_ids, expected, "search_ids 東京駅~{dist} flush={flush}");
        };
        check(1, &[3]);
        check(2, &[1, 3]);
    }
}

#[test]
fn cjk_match_all_parts_infix_terms_part_limits_and_duplicate_infix_dedup() {
    let dir = temp_dir("cjk_match_all_and_infix_limits");
    let engine = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    engine.upsert_batch_live(vec![doc(1, "東京都庁", "", "東京都庁")]).unwrap();

    // 1. `MatchAll` inside `Combined` charges 1 part: 32 pass, 33 fail.
    for (n, ok) in [(32usize, true), (33, false)] {
        let req = SearchRequest {
            query: QueryKind::Combined {
                all: Vec::new(),
                any: vec![QueryKind::MatchAll; n],
                none: Vec::new(),
                prefer: Vec::new(),
                highlight: false,
            },
            ..SearchRequest::default()
        };
        assert_eq!(req.check_size().is_ok(), ok, "combined.any MatchAll n={n}");
    }

    // 2. Top-level `InfixTerms` with CJK compounds enforces the same 32-part limit as `Combined`,
    //    including weighted cut-end costs (`a東京` has open_start 1-char `a` => cut_end = 8).
    for (n, ok) in [(31usize, true), (32, true), (33, false)] {
        let needles: Vec<String> = (0..n)
            .map(|i| {
                let ch = char::from_u32(0x4E00 + i as u32).unwrap();
                format!("東京{ch}")
            })
            .collect();
        let top = SearchRequest {
            query: QueryKind::InfixTerms {
                needles: needles.clone(),
                require_all: false,
                field_mask: FieldMask::All,
                highlight: false,
            },
            ..SearchRequest::default()
        };
        let comb = SearchRequest {
            query: QueryKind::Combined {
                all: Vec::new(),
                any: needles
                    .into_iter()
                    .map(|needle| QueryKind::Infix {
                        needle,
                        field_mask: FieldMask::All,
                        highlight: false,
                    })
                    .collect(),
                none: Vec::new(),
                prefer: Vec::new(),
                highlight: false,
            },
            ..SearchRequest::default()
        };
        assert_eq!(top.check_size().is_ok(), ok, "top infix_terms n={n}");
        assert_eq!(comb.check_size().is_ok(), ok, "combined infix n={n}");
        assert_eq!(engine.search(&top).is_ok(), ok, "search top infix_terms n={n}");
        assert_eq!(engine.search_ids(&top, None).is_ok(), ok, "ids top infix_terms n={n}");
    }
    // Weighted cut-end cost: 4 x `a東京<ch>` => 4 * 8 = 32 parts (ok), 5 x => 40 parts (err).
    for (n, ok) in [(4usize, true), (5, false)] {
        let needles: Vec<String> = (0..n)
            .map(|i| {
                let ch = char::from_u32(0x4E00 + i as u32).unwrap();
                format!("a東京{ch}")
            })
            .collect();
        let top = SearchRequest {
            query: QueryKind::InfixTerms {
                needles,
                require_all: false,
                field_mask: FieldMask::All,
                highlight: false,
            },
            ..SearchRequest::default()
        };
        assert_eq!(top.check_size().is_ok(), ok, "weighted cut-end infix_terms n={n}");
        assert_eq!(engine.search(&top).is_ok(), ok, "search weighted infix_terms n={n}");
    }

    // 3. Duplicate CJK infix needles (1, 2, and 129 copies of `東京都`) deduplicate before sizing
    //    and scoring so validation, hits, and BM25 scores are identical.
    let mut scores = Vec::new();
    for copies in [1usize, 2, 129] {
        let req = SearchRequest {
            query: QueryKind::InfixTerms {
                needles: vec!["東京都".into(); copies],
                require_all: false,
                field_mask: FieldMask::All,
                highlight: false,
            },
            ..SearchRequest::default()
        };
        assert!(req.check_size().is_ok(), "copies={copies} should pass after dedup");
        let resp = engine.search(&req).unwrap();
        assert_eq!(resp.hits.len(), 1, "copies={copies}");
        assert_eq!(resp.hits[0].id, 1, "copies={copies}");
        scores.push(resp.hits[0].score);
    }
    assert_eq!(scores[0], scores[1], "1 vs 2 copies score");
    assert_eq!(scores[0], scores[2], "1 vs 129 copies score");
}

#[test]
fn cjk_parenthesized_compound_under_default_or_and_explicit_and_in_l0_and_segments() {
    use talonsearch_core::DefaultOperator;

    let docs = [
        doc(1, "東京 Osaka", "", "東京とOsaka"),
        doc(2, "京都 Osaka", "", "京都とOsaka"),
        doc(3, "東京都 Osaka", "", "東京都とOsaka"),
        doc(4, "東京ガイド", "", "東京だけ"),
        doc(5, "Rust Osaka", "", "RustとOsaka"),
        doc(6, "検索 Osaka", "", "検索とOsaka"),
    ];
    in_memory_and_saved("cjk_paren_or_and", &docs, |engine| {
        let ids_for = |q: &str| {
            let req = ParsedSearchRequest {
                query: q.into(),
                default_operator: DefaultOperator::Or,
                limit: 10,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            let mut from_search: Vec<u64> =
                engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(&req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_search, from_ids, "ranked vs ids mismatch for `{q}`");
            from_search
        };

        let grouped_cjk = ids_for("(東京都) AND Osaka");
        let explicit_cjk = ids_for("(東京 OR 京都) AND Osaka");
        assert_eq!(grouped_cjk, [1, 2, 3]);
        assert_eq!(grouped_cjk, explicit_cjk);

        let grouped_mixed = ids_for("(Rust検索) AND Osaka");
        let explicit_mixed = ids_for("(Rust OR 検索) AND Osaka");
        assert_eq!(grouped_mixed, [5, 6]);
        assert_eq!(grouped_mixed, explicit_mixed);
    });
}

#[test]
fn cjk_compound_bigram_synonym_survives_request_level_skip_in_l0_and_segments() {
    let dir = temp_dir("cjk_compound_bigram_synonym_skip");
    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [
            ["首都圏", "capital"],
            ["capital", "東京"],
            ["東京", "tokyo"]
        ],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let docs = serde_json::json!([
        { "id": 1, "title": "首都圏 ガイド", "body": "首都圏" },
        { "id": 2, "title": "capital guide", "body": "capital" },
        { "id": 3, "title": "東京 ガイド", "body": "東京" },
        { "id": 4, "title": "tokyo guide", "body": "tokyo" },
        { "id": 5, "title": "京駅 ガイド", "body": "京駅" },
        { "id": 6, "title": "capital 京駅 tokyo", "body": "capital 京駅 tokyo" },
    ]);
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let check = |q: &str, want: &[u64]| {
            let req = ParsedSearchRequest {
                query: q.into(),
                limit: 20,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            let mut from_search: Vec<u64> =
                engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            assert_eq!(from_search, want, "search `{q}` flush={flush}");

            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(&req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_ids, want, "ids `{q}` flush={flush}");
        };

        // `capital` alone expands 1 hop (`首都圏`, `東京`) and excludes `tokyo`-only doc 4.
        check("capital", &[1, 2, 3, 6]);
        // `capital OR 東京駅` retains the `tokyo`-only hit (doc 4) from typed `東京駅`'s `東京` bigram.
        check("capital OR 東京駅", &[1, 2, 3, 4, 5, 6]);
        // `capital AND 東京駅` matches doc 6 (`capital` + `tokyo` + `京駅`) without leaking 2nd-hop
        // `capital -> tokyo` onto doc 4.
        check("capital AND 東京駅", &[6]);
    }
}

#[test]
fn cjk_two_char_bigram_fuzzy_matches_internal_insertion_across_ranked_ids_and_several_indexes() {
    use talonsearch_core::SeveralIndexes;

    let docs = [
        doc(1, "東x京 ガイド", "", "東x京"),
        doc(2, "東 x 京 ガイド", "", "東 x 京"),
        doc(3, "東京 ガイド", "", "東京"),
        doc(4, "other", "", "unrelated"),
    ];
    in_memory_and_saved("cjk_bigram_fuzzy_insertion", &docs, |engine| {
        let check = |req: &SearchRequest, want: &[u64], label: &str| {
            let mut from_search: Vec<u64> =
                engine.search(req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            assert_eq!(from_search, want, "search {label}");

            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_ids, want, "ids {label}");
        };

        let text_d1 = ParsedSearchRequest {
            query: "東京~1".into(),
            limit: 10,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        check(&text_d1, &[1, 3], "text 東京~1");

        let struct_d1 = SearchRequest {
            query: QueryKind::Fuzzy {
                term: "東京".into(),
                max_dist: 1,
                field_mask: FieldMask::All,
                highlight: true,
            },
            limit: 10,
            ..SearchRequest::default()
        };
        check(&struct_d1, &[1, 3], "struct 東京~1");

        let struct_d0 = SearchRequest {
            query: QueryKind::Fuzzy {
                term: "東京".into(),
                max_dist: 0,
                field_mask: FieldMask::All,
                highlight: false,
            },
            limit: 10,
            ..SearchRequest::default()
        };
        check(&struct_d0, &[3], "struct 東京~0");
    });

    // Multi-index (`SeveralIndexes`): `東x京` in index A, `東京` in index B, spaced `東 x 京` in A.
    let dir_a = temp_dir("cjk_bigram_fuzzy_multi_a");
    let dir_b = temp_dir("cjk_bigram_fuzzy_multi_b");
    let a = TalonEngine::create_empty(&dir_a.0, IndexSchema::default()).unwrap();
    let b = TalonEngine::create_empty(&dir_b.0, IndexSchema::default()).unwrap();
    a.upsert_batch_live(vec![doc(1, "東x京", "", "東x京"), doc(2, "東 x 京", "", "東 x 京")])
        .unwrap();
    b.upsert_batch_live(vec![doc(3, "東京", "", "東京")]).unwrap();

    for flush in [false, true] {
        if flush {
            a.flush_l0(1).unwrap();
            b.flush_l0(1).unwrap();
        }
        let multi = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
        let req_d1 = ParsedSearchRequest {
            query: "東京~1".into(),
            limit: 10,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(a.mapper())
        .unwrap();
        let mut hits: Vec<u64> =
            multi.search(&req_d1).unwrap().hits.into_iter().map(|h| h.id).collect();
        hits.sort_unstable();
        assert_eq!(hits, [1, 3], "multi 東京~1 flush={flush}");

        let req_d0 = SearchRequest {
            query: QueryKind::Fuzzy {
                term: "東京".into(),
                max_dist: 0,
                field_mask: FieldMask::All,
                highlight: false,
            },
            limit: 10,
            ..SearchRequest::default()
        };
        let mut hits0: Vec<u64> =
            multi.search(&req_d0).unwrap().hits.into_iter().map(|h| h.id).collect();
        hits0.sort_unstable();
        assert_eq!(hits0, [3], "multi 東京~0 flush={flush}");
    }
}

#[test]
fn cjk_fuzzy_grouped_slots_handle_17x17_shared_middle_variants_without_stopped_words() {
    // 17 valid Han chars within 1 UTF-8 byte of `東` (U+6771, E6 9D B1): U+6768..=U+6778.
    let left_chars: Vec<char> =
        (0x6768u32..=0x6778u32).map(|c| char::from_u32(c).unwrap()).collect();
    // 17 valid Han chars within 1 UTF-8 byte of `都` (U+90FD, E9 83 BD): U+90ED..=U+90FD.
    let right_chars: Vec<char> =
        (0x90EDu32..=0x90FDu32).map(|c| char::from_u32(c).unwrap()).collect();
    assert_eq!(left_chars.len(), 17);
    assert_eq!(right_chars.len(), 17);
    assert!(left_chars.contains(&'東'));
    assert!(right_chars.contains(&'都'));

    let mut docs = Vec::new();
    let mut id = 1u64;
    // Populate all 34 bigrams (`17` left + `17` right sharing middle char `京` = 289 combinations)
    // as standalone 2-char docs that do NOT form a 3-char compound.
    for &lc in &left_chars {
        let s = format!("{lc}京");
        docs.push(doc(id, &s, "", &s));
        id += 1;
    }
    for &rc in &right_chars {
        let s = format!("京{rc}");
        docs.push(doc(id, &s, "", &s));
        id += 1;
    }
    let exact_id = id;
    docs.push(doc(exact_id, "東京都", "", "東京都"));
    id += 1;
    let near1_id = id;
    let near1 = format!("{}京都", char::from_u32(0x6770).unwrap());
    docs.push(doc(near1_id, &near1, "", &near1));
    id += 1;
    let near2_id = id;
    let near2 = format!("{}京{}", char::from_u32(0x6770).unwrap(), char::from_u32(0x90FC).unwrap());
    docs.push(doc(near2_id, &near2, "", &near2));
    id += 1;
    let spaced_id = id;
    docs.push(doc(spaced_id, "東京 京都", "", "東京 京都"));

    in_memory_and_saved("cjk_fuzzy_17x17_grouped", &docs, |engine| {
        let req = ParsedSearchRequest {
            query: "東京都~2".into(),
            limit: 20,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();

        let mut from_search: Vec<u64> =
            engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
        from_search.sort_unstable();
        assert_eq!(from_search, [exact_id, near1_id, near2_id]);

        let mut from_ids = Vec::new();
        let mut reader = engine.search_ids(&req, None).unwrap();
        while reader.left() > 0 {
            reader.read_numbers(&mut from_ids);
        }
        from_ids.sort_unstable();
        assert_eq!(from_ids, [exact_id, near1_id, near2_id]);
    });
}

#[test]
fn cjk_pure_compound_prefer_exact_prefix_stays_live_under_suggest_spelling() {
    let docs = [
        doc(1, "東京都", "", "東京都のご案内"),
        doc(2, "東京 京都", "", "東京と京都の旅行"),
        doc(3, "大阪", "", "大阪ガイド"),
    ];
    in_memory_and_saved("cjk_pure_compound_prefer_exact_prefix", &docs, |engine| {
        for (suggest_spelling, allow_typos) in [(false, false), (true, false), (false, true)] {
            let req = SearchRequest {
                query: QueryKind::Prefix {
                    prefix: "東京都".into(),
                    field_mask: FieldMask::All,
                    highlight: true,
                    prefer_exact: true,
                },
                suggest_spelling,
                allow_typos,
                limit: 10,
                ..SearchRequest::default()
            };
            let mut from_search: Vec<u64> =
                engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            assert_eq!(
                from_search,
                [1],
                "search suggest_spelling={suggest_spelling} allow_typos={allow_typos}"
            );

            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(&req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(
                from_ids,
                [1],
                "ids suggest_spelling={suggest_spelling} allow_typos={allow_typos}"
            );
        }
    });

    // When only separated `東京 京都` exists (no contiguous `東京都`), `suggest_spelling: true`
    // must not broaden a zero-hit compound prefix into a hit on `東京 京都`.
    let sep_only = [doc(1, "東京 京都", "", "東京と京都の旅行")];
    in_memory_and_saved("cjk_pure_compound_prefer_exact_prefix_sep_only", &sep_only, |engine| {
        for suggest_spelling in [false, true] {
            let req = SearchRequest {
                query: QueryKind::Prefix {
                    prefix: "東京都".into(),
                    field_mask: FieldMask::All,
                    highlight: false,
                    prefer_exact: true,
                },
                suggest_spelling,
                limit: 10,
                ..SearchRequest::default()
            };
            assert!(
                engine.search(&req).unwrap().hits.is_empty(),
                "suggest_spelling={suggest_spelling} must not broaden to separated 東京 京都"
            );
        }
    });
}

#[test]
fn cjk_prefix_last_term_trailing_cjk_compound_matches_rust_prefix_and_structured_prefix() {
    use talonsearch_core::DefaultOperator;

    let docs = [
        doc(1, "Rust東京", "", "Rust東京 ガイド"),
        doc(2, "Rust 東京", "", "Rust 東京 ガイド"),
        doc(3, "東京都", "", "東京都 ガイド"),
        doc(4, "東京 京都", "", "東京 京都 ガイド"),
        doc(5, "京都", "", "京都 ガイド"),
    ];
    in_memory_and_saved("cjk_prefix_last_term_trailing_cjk", &docs, |engine| {
        let ids_for = |req: &SearchRequest, label: &str| {
            let mut from_search: Vec<u64> =
                engine.search(req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_search, from_ids, "ranked vs ids {label}");
            from_search
        };

        // `Rust東` with `prefix_last_term: true` matches `Rust東京` under both AND and OR
        // (matching explicit `Rust東*`), while rejecting spaced `Rust 東京`.
        let explicit_rust = ParsedSearchRequest {
            query: "Rust東*".into(),
            limit: 10,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        let want_rust = ids_for(&explicit_rust, "Rust東*");
        assert_eq!(want_rust, [1]);

        for op in [DefaultOperator::And, DefaultOperator::Or] {
            let plt_rust = ParsedSearchRequest {
                query: "Rust東".into(),
                default_operator: op,
                prefix_last_term: true,
                limit: 10,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            assert_eq!(ids_for(&plt_rust, &format!("Rust東 {op:?}")), want_rust);
        }

        // `東京都` with `prefix_last_term: true` agrees with structured
        // `Prefix { prefix: "東京都", prefer_exact: true }` on contiguous, separated, and partial
        // docs under both AND and OR.
        let structured_tokyo = SearchRequest {
            query: QueryKind::Prefix {
                prefix: "東京都".into(),
                field_mask: FieldMask::All,
                highlight: false,
                prefer_exact: true,
            },
            limit: 10,
            ..SearchRequest::default()
        };
        let want_tokyo = ids_for(&structured_tokyo, "structured Prefix 東京都");
        assert_eq!(want_tokyo, [3]);

        for op in [DefaultOperator::And, DefaultOperator::Or] {
            let plt_tokyo = ParsedSearchRequest {
                query: "東京都".into(),
                default_operator: op,
                prefix_last_term: true,
                limit: 10,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            assert_eq!(ids_for(&plt_tokyo, &format!("東京都 {op:?}")), want_tokyo);
        }
    });
}

#[test]
fn cjk_demote_collapse_pair_preserves_compound_and_inside_combined_any() {
    let docs = [doc(1, "Osaka", "", "Osaka guide"), doc(2, "東京", "", "東京 guide")];
    in_memory_and_saved("cjk_collapse_pair_combined_any", &docs, |engine| {
        let osaka = QueryKind::Terms {
            terms: vec!["Osaka".into()],
            require_all: false,
            field_mask: FieldMask::All,
            highlight: false,
        };
        let dead_prefix = QueryKind::Prefix {
            prefix: "東京zzzz".into(),
            field_mask: FieldMask::All,
            highlight: false,
            prefer_exact: true,
        };

        for any in [vec![osaka.clone(), dead_prefix.clone()], vec![dead_prefix, osaka]] {
            for (allow_typos, suggest_spelling) in [(false, false), (true, false), (false, true)] {
                let req = SearchRequest {
                    query: QueryKind::Combined {
                        all: Vec::new(),
                        any: any.clone(),
                        none: Vec::new(),
                        prefer: Vec::new(),
                        highlight: false,
                    },
                    allow_typos,
                    suggest_spelling,
                    limit: 10,
                    ..SearchRequest::default()
                };
                let mut from_search: Vec<u64> =
                    engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
                from_search.sort_unstable();
                assert_eq!(
                    from_search,
                    [1],
                    "search allow_typos={allow_typos} suggest_spelling={suggest_spelling}"
                );

                let mut from_ids = Vec::new();
                let mut reader = engine.search_ids(&req, None).unwrap();
                while reader.left() > 0 {
                    reader.read_numbers(&mut from_ids);
                }
                from_ids.sort_unstable();
                assert_eq!(
                    from_ids,
                    [1],
                    "ids allow_typos={allow_typos} suggest_spelling={suggest_spelling}"
                );
            }
        }
    });
}

#[test]
fn cjk_did_you_mean_replaces_misspelled_latin_inside_mixed_script_compound() {
    use talonsearch_core::DefaultOperator;

    let mut docs = Vec::new();
    for id in 1..=5u64 {
        docs.push(doc(
            id,
            &format!("東京attendance guide {id}"),
            "",
            &format!("東京attendance policy {id}"),
        ));
    }
    in_memory_and_saved("cjk_did_you_mean_mixed", &docs, |engine| {
        for (query, want) in [
            ("東京atendance", "東京attendance"),
            ("東京atendance, guide!", "東京attendance, guide!"),
            ("atendance東京!", "attendance東京!"),
        ] {
            let req = ParsedSearchRequest {
                query: query.into(),
                default_operator: DefaultOperator::And,
                suggest_spelling: true,
                limit: 10,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            let resp = engine.search(&req).unwrap();
            assert_eq!(resp.did_you_mean.as_deref(), Some(want), "did_you_mean for `{query}`");
        }
    });
}

#[test]
fn cjk_structured_mixed_prefix_enforces_order_adjacency_and_field_colocation() {
    use talonsearch_core::DefaultOperator;

    let docs = [
        doc(1, "東京tower", "", "notes"),
        doc(2, "tower guide to 東京", "", "notes"),
        doc(3, "東京", "", "tower"),
        doc(4, "東京 tower", "", "notes"),
        doc(5, "東京 / tower", "", "notes"),
    ];
    in_memory_and_saved("cjk_structured_mixed_prefix_positional", &docs, |engine| {
        for prefer_exact in [false, true] {
            for suggest_spelling in [false, true] {
                let req = SearchRequest {
                    query: QueryKind::Prefix {
                        prefix: "東京tow".into(),
                        field_mask: FieldMask::All,
                        highlight: true,
                        prefer_exact,
                    },
                    suggest_spelling,
                    limit: 10,
                    ..SearchRequest::default()
                };
                let resp = engine.search(&req).unwrap();
                let ids: Vec<u64> = resp.hits.iter().map(|h| h.id).collect();
                assert_eq!(
                    ids,
                    [1],
                    "structured prefix 東京tow prefer_exact={prefer_exact} suggest={suggest_spelling}"
                );
                assert_eq!(
                    resp.hits[0].highlighted_title.as_deref(),
                    Some("<mark>東京tower</mark>"),
                    "highlight prefer_exact={prefer_exact}"
                );

                let mut from_ids = Vec::new();
                let mut reader = engine.search_ids(&req, None).unwrap();
                while reader.left() > 0 {
                    reader.read_numbers(&mut from_ids);
                }
                assert_eq!(
                    from_ids,
                    [1],
                    "ids 東京tow prefer_exact={prefer_exact} suggest={suggest_spelling}"
                );
            }
        }

        // Text search-as-you-type under default AND also enforces positional adjacency.
        let plt_and = ParsedSearchRequest {
            query: "東京tow".into(),
            default_operator: DefaultOperator::And,
            prefix_last_term: true,
            limit: 10,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        let ids: Vec<u64> =
            engine.search(&plt_and).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(ids, [1], "text 東京tow AND prefix_last_term");
    });

    // Under English stemming, `prefer_exact: true` on `東京running` matches exact/stemmed
    // `東京run` and prefix `東京runningman` while still rejecting reversed/separated/cross-field.
    let dir = temp_dir("cjk_structured_mixed_prefix_stemmed");
    let schema = IndexSchema { language: StemmerMode::English, ..IndexSchema::default() };
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    engine
        .upsert_batch_live(vec![
            doc(1, "東京run", "", "notes"),
            doc(2, "東京runningman", "", "notes"),
            doc(3, "run 東京", "", "notes"),
            doc(4, "東京", "", "running"),
        ])
        .unwrap();
    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let req = SearchRequest {
            query: QueryKind::Prefix {
                prefix: "東京running".into(),
                field_mask: FieldMask::All,
                highlight: false,
                prefer_exact: true,
            },
            limit: 10,
            ..SearchRequest::default()
        };
        let ids: Vec<u64> = engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(ids, [1, 2], "stemmed 東京running prefer_exact flush={flush}");
    }
}

#[test]
fn cjk_compound_prefer_exact_ranks_exact_above_rare_prefix_completion() {
    use talonsearch_core::{DefaultOperator, SeveralIndexes};

    // 1. CJK-ending compound: 20 exact `Rust東` + 1 rare `Rust東京`, identical body.
    let mut rust_docs: Vec<DocInput> =
        (1..=20u64).map(|id| doc(id, "Rust東", "", "same body")).collect();
    rust_docs.push(doc(21, "Rust東京", "", "same body"));

    in_memory_and_saved("cjk_prefer_exact_rust_cjk", &rust_docs, |engine| {
        for op in [DefaultOperator::And, DefaultOperator::Or] {
            let top1_req = ParsedSearchRequest {
                query: "Rust東".into(),
                default_operator: op,
                prefix_last_term: true,
                limit: 1,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            let top1 = engine.search(&top1_req).unwrap().hits;
            assert_eq!(top1.len(), 1);
            assert!(
                top1[0].id <= 20,
                "text Rust東 ({op:?}) limit=1 must return exact Rust東, got id={}",
                top1[0].id
            );

            let all_req = SearchRequest { limit: 25, ..top1_req };
            let all_hits = engine.search(&all_req).unwrap().hits;
            assert_eq!(all_hits.len(), 21);
            assert_eq!(
                all_hits.last().map(|h| h.id),
                Some(21),
                "rare prefix-only Rust東京 must rank behind all 20 exact Rust東 ({op:?})"
            );
        }

        let struct_req = SearchRequest {
            query: QueryKind::Prefix {
                prefix: "Rust東".into(),
                field_mask: FieldMask::All,
                highlight: true,
                prefer_exact: true,
            },
            limit: 25,
            ..SearchRequest::default()
        };
        let struct_hits = engine.search(&struct_req).unwrap().hits;
        assert_eq!(struct_hits.len(), 21);
        assert!(struct_hits[0].id <= 20, "structured Rust東 top hit must be exact");
        assert_eq!(struct_hits[0].highlighted_title.as_deref(), Some("<mark>Rust東</mark>"));
        assert_eq!(struct_hits.last().map(|h| h.id), Some(21));
    });

    // 2. Non-CJK-ending compound: 20 exact `東京tow` + 1 rare `東京tower`, identical body.
    let mut tow_docs: Vec<DocInput> =
        (1..=20u64).map(|id| doc(id, "東京tow", "", "same body")).collect();
    tow_docs.push(doc(21, "東京tower", "", "same body"));

    in_memory_and_saved("cjk_prefer_exact_tokyo_tow", &tow_docs, |engine| {
        for op in [DefaultOperator::And, DefaultOperator::Or] {
            let req = ParsedSearchRequest {
                query: "東京tow".into(),
                default_operator: op,
                prefix_last_term: true,
                limit: 25,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            let hits = engine.search(&req).unwrap().hits;
            assert_eq!(hits.len(), 21);
            assert!(hits[0].id <= 20, "text 東京tow ({op:?}) top hit must be exact");
            assert_eq!(hits.last().map(|h| h.id), Some(21));
        }

        let struct_req = SearchRequest {
            query: QueryKind::Prefix {
                prefix: "東京tow".into(),
                field_mask: FieldMask::All,
                highlight: false,
                prefer_exact: true,
            },
            limit: 25,
            ..SearchRequest::default()
        };
        let hits = engine.search(&struct_req).unwrap().hits;
        assert_eq!(hits.len(), 21);
        assert!(hits[0].id <= 20, "structured 東京tow top hit must be exact");
        assert_eq!(hits.last().map(|h| h.id), Some(21));
    });

    // 3. Multi-index (`SeveralIndexes`): 20 exact `Rust東` in index A, 1 rare `Rust東京` in index B.
    let dir_a = temp_dir("cjk_prefer_exact_multi_a");
    let dir_b = temp_dir("cjk_prefer_exact_multi_b");
    let a = TalonEngine::create_empty(&dir_a.0, IndexSchema::default()).unwrap();
    let b = TalonEngine::create_empty(&dir_b.0, IndexSchema::default()).unwrap();
    a.upsert_batch_live((1..=20u64).map(|id| doc(id, "Rust東", "", "same body")).collect())
        .unwrap();
    b.upsert_batch_live(vec![doc(21, "Rust東京", "", "same body")]).unwrap();

    for flush in [false, true] {
        if flush {
            a.flush_l0(1).unwrap();
            b.flush_l0(1).unwrap();
        }
        let multi = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
        let req = SearchRequest {
            query: QueryKind::Prefix {
                prefix: "Rust東".into(),
                field_mask: FieldMask::All,
                highlight: false,
                prefer_exact: true,
            },
            limit: 25,
            ..SearchRequest::default()
        };
        let hits = multi.search(&req).unwrap().hits;
        assert_eq!(hits.len(), 21, "multi flush={flush}");
        assert!(hits[0].id <= 20, "multi top hit must be exact Rust東 flush={flush}");
        assert_eq!(hits.last().map(|h| h.id), Some(21), "multi rare Rust東京 last flush={flush}");
    }
}

#[test]
fn cjk_mixed_prefix_tail_resolves_direct_synonyms_in_positional_slot() {
    use talonsearch_core::{DefaultOperator, SeveralIndexes};

    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [["tower", "spire"]],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();

    let dir = temp_dir("cjk_mixed_prefix_tail_syn");
    let engine = TalonEngine::create_empty(&dir.0, schema.clone()).unwrap();
    let docs = serde_json::json!([
        { "id": 1, "title": "東京spire", "body": "notes" },
        { "id": 2, "title": "東京 spire", "body": "notes" },
        { "id": 3, "title": "spire 東京", "body": "notes" },
        { "id": 4, "title": "東京tower", "body": "notes" },
    ]);
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        let text_req = ParsedSearchRequest {
            query: "東京tower".into(),
            default_operator: DefaultOperator::And,
            prefix_last_term: true,
            limit: 10,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        let struct_req = SearchRequest {
            query: QueryKind::Prefix {
                prefix: "東京tower".into(),
                field_mask: FieldMask::All,
                highlight: false,
                prefer_exact: true,
            },
            limit: 10,
            ..SearchRequest::default()
        };
        for (label, req) in [("text", &text_req), ("struct", &struct_req)] {
            let mut from_search: Vec<u64> =
                engine.search(req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            assert_eq!(from_search, [1, 4], "{label} search flush={flush}");

            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_ids, [1, 4], "{label} ids flush={flush}");
        }
    }

    // Multi-index (`SeveralIndexes`): `東京spire` in index A, `東京tower` in index B.
    let dir_a = temp_dir("cjk_mixed_prefix_tail_syn_a");
    let dir_b = temp_dir("cjk_mixed_prefix_tail_syn_b");
    let a = TalonEngine::create_empty(&dir_a.0, schema.clone()).unwrap();
    let b = TalonEngine::create_empty(&dir_b.0, schema).unwrap();
    let docs_a = serde_json::json!([
        { "id": 1, "title": "東京spire", "body": "notes" },
        { "id": 2, "title": "東京 spire", "body": "notes" },
    ]);
    let docs_b = serde_json::json!([
        { "id": 3, "title": "spire 東京", "body": "notes" },
        { "id": 4, "title": "東京tower", "body": "notes" },
    ]);
    a.upsert_batch_live(a.mapper().parse_docs(&serde_json::to_vec(&docs_a).unwrap()).unwrap())
        .unwrap();
    b.upsert_batch_live(b.mapper().parse_docs(&serde_json::to_vec(&docs_b).unwrap()).unwrap())
        .unwrap();

    for flush in [false, true] {
        if flush {
            a.flush_l0(1).unwrap();
            b.flush_l0(1).unwrap();
        }
        let multi = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
        let req = ParsedSearchRequest {
            query: "東京tower".into(),
            default_operator: DefaultOperator::And,
            prefix_last_term: true,
            limit: 10,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(a.mapper())
        .unwrap();
        let mut ids: Vec<u64> =
            multi.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 4], "multi 東京tower tail synonym flush={flush}");
    }
}

#[test]
fn cjk_compound_prefix_tail_synonyms_survive_compound_suppression() {
    use talonsearch_core::{DefaultOperator, SeveralIndexes};

    let schema: IndexSchema = serde_json::from_value(serde_json::json!({
        "synonyms": [["東京tower", "tower"], ["tower", "spire"]],
        "fields": { "title": "title", "body": "text" }
    }))
    .unwrap();

    let dir = temp_dir("cjk_compound_prefix_tail_syn_collision");
    let engine = TalonEngine::create_empty(&dir.0, schema.clone()).unwrap();
    let docs = serde_json::json!([
        { "id": 1, "title": "東京spire", "body": "notes" },
        { "id": 2, "title": "東京tower", "body": "notes" },
        { "id": 3, "title": "spire", "body": "notes" },
        { "id": 4, "title": "tower", "body": "notes" },
        { "id": 5, "title": "東京 spire", "body": "notes" },
        { "id": 6, "title": "spire 東京", "body": "notes" },
    ]);
    let parsed = engine.mapper().parse_docs(&serde_json::to_vec(&docs).unwrap()).unwrap();
    engine.upsert_batch_live(parsed).unwrap();

    let text_req = ParsedSearchRequest {
        query: "東京tower".into(),
        default_operator: DefaultOperator::And,
        prefix_last_term: true,
        limit: 10,
        ..ParsedSearchRequest::default()
    }
    .into_search_request(engine.mapper())
    .unwrap();
    let struct_req = SearchRequest {
        query: QueryKind::Prefix {
            prefix: "東京tower".into(),
            field_mask: FieldMask::All,
            highlight: false,
            prefer_exact: true,
        },
        limit: 10,
        ..SearchRequest::default()
    };

    for flush in [false, true] {
        if flush {
            engine.flush_l0(1).unwrap();
        }
        for (label, req) in [("text", &text_req), ("structured", &struct_req)] {
            let mut ids: Vec<u64> =
                engine.search(req).unwrap().hits.into_iter().map(|h| h.id).collect();
            ids.sort_unstable();
            assert_eq!(ids, [1, 2, 4], "{label} ranked flush={flush}");

            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_ids, [1, 2, 4], "{label} ids flush={flush}");
        }
    }

    // Multi-index (`SeveralIndexes`): `東京spire` and `spire`-alone in A, `東京tower` and `tower` in B.
    let dir_a = temp_dir("cjk_compound_prefix_tail_syn_collision_a");
    let dir_b = temp_dir("cjk_compound_prefix_tail_syn_collision_b");
    let a = TalonEngine::create_empty(&dir_a.0, schema.clone()).unwrap();
    let b = TalonEngine::create_empty(&dir_b.0, schema).unwrap();
    let docs_a = serde_json::json!([
        { "id": 1, "title": "東京spire", "body": "notes" },
        { "id": 3, "title": "spire", "body": "notes" },
        { "id": 5, "title": "東京 spire", "body": "notes" },
    ]);
    let docs_b = serde_json::json!([
        { "id": 2, "title": "東京tower", "body": "notes" },
        { "id": 4, "title": "tower", "body": "notes" },
        { "id": 6, "title": "spire 東京", "body": "notes" },
    ]);
    a.upsert_batch_live(a.mapper().parse_docs(&serde_json::to_vec(&docs_a).unwrap()).unwrap())
        .unwrap();
    b.upsert_batch_live(b.mapper().parse_docs(&serde_json::to_vec(&docs_b).unwrap()).unwrap())
        .unwrap();

    for flush in [false, true] {
        if flush {
            a.flush_l0(1).unwrap();
            b.flush_l0(1).unwrap();
        }
        let multi = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
        for (label, req) in [("text", &text_req), ("structured", &struct_req)] {
            let mut ids: Vec<u64> =
                multi.search(req).unwrap().hits.into_iter().map(|h| h.id).collect();
            ids.sort_unstable();
            assert_eq!(ids, [1, 2, 4], "multi {label} flush={flush}");
        }
    }
}

#[test]
fn cjk_bigram_ending_prefer_exact_prefix_ranks_complete_compound_ahead_of_extension() {
    use talonsearch_core::{DefaultOperator, SeveralIndexes};

    // Equal 3-token titles and identical bodies, with id=1 tie-break favoring `東京都市`.
    let docs = [doc(1, "東京都市", "", "same body"), doc(2, "東京都 案内", "", "same body")];
    in_memory_and_saved("cjk_bigram_exact_end_pref", &docs, |engine| {
        for op in [DefaultOperator::And, DefaultOperator::Or] {
            let req = ParsedSearchRequest {
                query: "東京都".into(),
                default_operator: op,
                prefix_last_term: true,
                limit: 1,
                ..ParsedSearchRequest::default()
            }
            .into_search_request(engine.mapper())
            .unwrap();
            let top1 = engine.search(&req).unwrap().hits;
            assert_eq!(top1.len(), 1);
            assert_eq!(top1[0].id, 2, "text 東京都 ({op:?}) limit=1 must rank 東京都 案内 first");

            let all = engine.search(&SearchRequest { limit: 10, ..req }).unwrap().hits;
            let ids: Vec<u64> = all.iter().map(|h| h.id).collect();
            assert_eq!(ids, [2, 1], "text 東京都 ({op:?}) order");
        }

        let struct_req = SearchRequest {
            query: QueryKind::Prefix {
                prefix: "東京都".into(),
                field_mask: FieldMask::All,
                highlight: false,
                prefer_exact: true,
            },
            limit: 1,
            ..SearchRequest::default()
        };
        let top1 = engine.search(&struct_req).unwrap().hits;
        assert_eq!(top1.len(), 1);
        assert_eq!(top1[0].id, 2, "structured 東京都 limit=1 must rank 東京都 案内 first");

        let all = engine.search(&SearchRequest { limit: 10, ..struct_req }).unwrap().hits;
        let ids: Vec<u64> = all.iter().map(|h| h.id).collect();
        assert_eq!(ids, [2, 1], "structured 東京都 order");
    });

    // 2-character CJK bigram (`東京`) also ranks exact `東京 案内 地図` ahead of `東京駅 案内`.
    let bigram_docs =
        [doc(1, "東京駅 案内", "", "same body"), doc(2, "東京 案内 地図", "", "same body")];
    in_memory_and_saved("cjk_two_char_exact_end_pref", &bigram_docs, |engine| {
        let req = ParsedSearchRequest {
            query: "東京".into(),
            default_operator: DefaultOperator::And,
            prefix_last_term: true,
            limit: 10,
            ..ParsedSearchRequest::default()
        }
        .into_search_request(engine.mapper())
        .unwrap();
        let ids: Vec<u64> = engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(ids, [2, 1], "2-char 東京 exact-end preference");
    });

    // Multi-index (`SeveralIndexes`): `東京都市` in index A, `東京都 案内` in index B.
    let dir_a = temp_dir("cjk_bigram_exact_end_multi_a");
    let dir_b = temp_dir("cjk_bigram_exact_end_multi_b");
    let a = TalonEngine::create_empty(&dir_a.0, IndexSchema::default()).unwrap();
    let b = TalonEngine::create_empty(&dir_b.0, IndexSchema::default()).unwrap();
    a.upsert_batch_live(vec![doc(1, "東京都市", "", "same body")]).unwrap();
    b.upsert_batch_live(vec![doc(2, "東京都 案内", "", "same body")]).unwrap();
    for flush in [false, true] {
        if flush {
            a.flush_l0(1).unwrap();
            b.flush_l0(1).unwrap();
        }
        let multi = SeveralIndexes::new(vec![("a", &a), ("b", &b)]).unwrap();
        let req = SearchRequest {
            query: QueryKind::Prefix {
                prefix: "東京都".into(),
                field_mask: FieldMask::All,
                highlight: false,
                prefer_exact: true,
            },
            limit: 10,
            ..SearchRequest::default()
        };
        let ids: Vec<u64> = multi.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
        assert_eq!(ids, [2, 1], "multi 東京都 exact-end flush={flush}");
    }
}

#[test]
fn cjk_fuzzy_compound_enforces_global_variant_and_slot_budget() {
    // 257 distinct CJK characters -> 256 bigrams (at the `MAX_PHRASE_WORDS` limit, passes
    // `check_size`) plus a 1-byte non-CJK token `"a"` that enables internal insertion variants.
    let long_cjk: String = (0..257u32).map(|i| char::from_u32(0x4E00 + i).unwrap()).collect();
    let docs = [
        doc(1, &long_cjk, "", "a"),
        doc(2, "東x京y駅", "", "notes"),
        doc(3, "東京駅", "", "notes"),
    ];
    in_memory_and_saved("cjk_fuzzy_global_budget", &docs, |engine| {
        for max_dist in [1u8, 2] {
            let req = SearchRequest {
                query: QueryKind::Fuzzy {
                    term: long_cjk.clone(),
                    max_dist,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                limit: 10,
                ..SearchRequest::default()
            };
            req.check_size().expect("257-cluster (256-bigram) fuzzy term passes check_size");

            let err = engine.search(&req).expect_err(&format!(
                "257-cluster max_dist={max_dist} search must hit word budget"
            ));
            assert!(
                talonsearch_core::is_search_too_large(&err),
                "expected is_search_too_large for max_dist={max_dist}, got {err:?}"
            );

            let Err(id_err) = engine.search_ids(&req, None) else {
                panic!("257-cluster max_dist={max_dist} search_ids must hit word budget");
            };
            assert!(
                talonsearch_core::is_search_too_large(&id_err),
                "expected is_search_too_large in search_ids for max_dist={max_dist}, got {id_err:?}"
            );
        }

        // Existing short two-insertion case (`東京駅~2` -> `東x京y駅`) stays well within budget.
        let short_req = SearchRequest {
            query: QueryKind::Fuzzy {
                term: "東京駅".into(),
                max_dist: 2,
                field_mask: FieldMask::All,
                highlight: false,
            },
            limit: 10,
            ..SearchRequest::default()
        };
        let mut ids: Vec<u64> =
            engine.search(&short_req).unwrap().hits.into_iter().map(|h| h.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [2, 3], "short 3-cluster distance-2 two-insertion match");
    });
}

#[test]
fn cjk_fuzzy_long_compound_over_63_bytes_finds_near_match_at_dist_2() {
    // 22 distinct CJK characters = 66 bytes, over the old 63-byte exact-only fallback
    // threshold. The near doc carries one 1-byte insertion after the first cluster,
    // so only a real fuzzy plan (not an exact-only fallback) finds it at dist 1 or 2.
    let clusters: Vec<char> = (0..22u32).map(|i| char::from_u32(0x4E00 + i).unwrap()).collect();
    let term: String = clusters.iter().collect();
    assert!(term.len() > 63);
    let mut near = String::new();
    near.push(clusters[0]);
    near.push('x');
    near.extend(clusters[1..].iter().copied());
    let docs = [doc(1, &near, "", &near)];
    in_memory_and_saved("cjk_fuzzy_long_over_63", &docs, |engine| {
        for (dist, expected) in [(1u8, &[1][..]), (2, &[1][..])] {
            let req = SearchRequest {
                query: QueryKind::Fuzzy {
                    term: term.clone(),
                    max_dist: dist,
                    field_mask: FieldMask::All,
                    highlight: false,
                },
                limit: 10,
                ..SearchRequest::default()
            };
            req.check_size().expect("66-byte fuzzy term passes check_size");
            let mut from_search: Vec<u64> =
                engine.search(&req).unwrap().hits.into_iter().map(|h| h.id).collect();
            from_search.sort_unstable();
            assert_eq!(from_search, expected, "search 66-byte term ~{dist}");
            let mut from_ids = Vec::new();
            let mut reader = engine.search_ids(&req, None).unwrap();
            while reader.left() > 0 {
                reader.read_numbers(&mut from_ids);
            }
            from_ids.sort_unstable();
            assert_eq!(from_ids, expected, "search_ids 66-byte term ~{dist}");
        }
    });
}
