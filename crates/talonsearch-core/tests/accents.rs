//! Accents make no difference to what a search finds, and what is shown has those of the documents.
//! `conformance/accents.test.ts` goes through all ways to search and all clients.

use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use talonsearch_core::parser::parse_query;
use talonsearch_core::{
    CompleteRequest, DocInput, FieldMask, FilterSpec, IndexSchema, QueryKind, SearchRequest,
    TalonEngine,
};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Calls `check` with the documents of these titles, numbered from 1, in memory, for a live reader, in
/// segments, and merged.
fn everywhere(
    name: &str,
    schema: serde_json::Value,
    titles: &[&str],
    check: impl Fn(&TalonEngine),
) {
    let dir =
        TempDir(std::env::temp_dir().join(format!("talon_accents_{name}_{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    let schema: IndexSchema = serde_json::from_value(schema).unwrap();
    let engine = TalonEngine::create_empty(&dir.0, schema).unwrap();
    let reader = TalonEngine::open_read_only_live(&dir.0).unwrap();
    for (id, title) in (1..).zip(titles) {
        let doc = DocInput { id, title: (*title).to_owned(), ..DocInput::default() };
        engine.upsert_live(doc).unwrap();
        if id == 1 {
            engine.flush_l0(1).unwrap();
        }
    }
    check(&engine);
    check(&reader);
    engine.flush_l0(1).unwrap();
    check(&engine);
    engine.compact(1).unwrap();
    assert_eq!(engine.segment_count(), 1);
    check(&engine);
    check(&reader);
}

fn found(engine: &TalonEngine, query: &str) -> Vec<u64> {
    let mut ids: Vec<u64> =
        engine.search(&parse_query(query, 100)).unwrap().hits.iter().map(|h| h.id).collect();
    ids.sort_unstable();
    let (mut all, mut matching) =
        (Vec::new(), engine.search_ids(&parse_query(query, 1), None).unwrap());
    while matching.left() > 0 {
        matching.read_numbers(&mut all);
    }
    assert_eq!(all, ids, "{query}");
    ids
}

#[test]
fn a_correction_names_the_word_as_typed_and_as_documents_write_it() {
    let titles = ["crème brûlée", "crème brûlée", "creme brulee"];
    everywhere("corrected", json!({}), &titles, |engine| {
        for typed in ["Brulée", "BRÛLÉE", "bru\u{302}le\u{301}e"] {
            let query = format!("creme x{typed}");
            let asked = SearchRequest { correct_typos: true, ..parse_query(&query, 10) };
            // The first letter has to be right.
            assert_eq!(engine.search(&asked).unwrap().corrected, [], "{query}");

            let query = format!("creme {typed}x");
            let asked = SearchRequest { correct_typos: true, ..parse_query(&query, 10) };
            let answer = engine.search(&asked).unwrap();
            let [c] = answer.corrected.as_slice() else { panic!("{query}: {answer:?}") };
            assert_eq!(
                (c.word.clone(), c.taken_for.as_str()),
                (format!("{typed}x").to_lowercase(), "brûlée")
            );
            assert_eq!(answer.hits.len(), 3);

            let asked = SearchRequest { suggest_spelling: true, ..parse_query(&query, 10) };
            assert_eq!(
                engine.search(&asked).unwrap().did_you_mean.as_deref(),
                Some("creme brûlée")
            );
        }
        let nothing = SearchRequest { explain: true, ..parse_query("fiancée", 10) };
        let why = engine.search(&nothing).unwrap().no_hits.unwrap().reason;
        assert!(why.contains("`fiancée`"), "{why}");
    });
}

fn complete(engine: &TalonEngine, typed: &str) -> Vec<String> {
    let (q, filter) = (typed.to_owned(), FilterSpec::default());
    engine.complete(&CompleteRequest { q, filter, limit: 5 }).unwrap().completions
}

#[test]
fn german_words_with_an_e_for_the_dots_are_completed() {
    let titles = [
        "Mueller Oesterreich Goethe aktuell Aerger ausgeuebt",
        "Baeuerin neuer Treue Abenteuer Quelle",
        // Their stems start as that of `Mueller` does.
        "Musik muss Museum Mutter Mus murmeln Mut munter",
    ];
    everywhere("dots", json!({ "stemmer": "german" }), &titles, |engine| {
        for word in titles[..2].iter().flat_map(|t| t.split(' ')).map(str::to_lowercase) {
            for end in 2..word.len() {
                let typed = &word[..end];
                let got = complete(engine, typed);
                assert!(got.contains(&word) || typed == "mu", "{typed}: {got:?}");
                assert!(got.iter().all(|w| w.starts_with(typed)), "{typed}: {got:?}");
            }
        }
        assert_eq!(complete(engine, "muel"), ["mueller"]);
        assert_eq!(complete(engine, "aktue"), ["aktuell"]);
    });
}

#[test]
fn phrases_with_cut_ends_and_combined_searches_find_every_spelling() {
    let titles = [
        "crème brûlée menü",
        "cre\u{300}me bru\u{302}le\u{301}e menu\u{308}",
        "creme brulee menu",
        "crème caramel",
        "हिन्दी भाषा",
    ];
    everywhere("combined", json!({}), &titles, |engine| {
        for (query, ids) in [
            ("\"*rème brûl*\"", &[1, 2, 3][..]),
            ("\"*reme bru\u{302}l*\"", &[1, 2, 3]),
            ("\"*lée menü\"", &[1, 2, 3]),
            ("\"*ûlée crè*\"", &[]),
            ("\"*न्दी भा*\"", &[5]),
            ("\"crème brûlée\" OR *áram*", &[1, 2, 3, 4]),
            ("crème AND NOT \"brûlée mén*\"", &[4]),
            ("(BRÛLÉE OR caramel) AND cre\u{300}*", &[1, 2, 3, 4]),
            ("crème AND brûlxe~1", &[1, 2, 3]),
            ("crème -(mênu AND brûlée)", &[4]),
        ] {
            assert_eq!(found(engine, query), ids, "{query}");
        }
        let query = parse_query("\"crème brûlée\" OR Carámxl", 10);
        let answer = engine.search(&SearchRequest { correct_typos: true, ..query }).unwrap();
        let words: Vec<_> = answer.corrected.iter().map(|c| (&*c.word, &*c.taken_for)).collect();
        assert_eq!(words, [("carámxl", "caramel")]);
    });
}

/// A word can be cut before a mark that is more than an accent. The mark then says which word it is.
#[test]
fn a_phrase_cut_before_a_mark_keeps_the_mark() {
    let titles = [
        "हिन्दी भाषा",
        "बन्दी भाषा",
        "हिदी भाषा",
        "भाषा हिन्दी",
        "கல்லூரி மாணவர்",
        "கலலூரி மாணவர்",
        "か\u{309a}く 東京",
        "かく 東京",
    ];
    everywhere("cut_marks", json!({ "stemmer": "none" }), &titles, |engine| {
        for (cut, next, ids) in [
            ("िन्दी", "भाषा", &[1][..]),
            ("\u{94d}दी", "भाषा", &[1, 2]),
            ("दी", "भाषा", &[1, 2, 3]),
            ("ी", "भाषा", &[1, 2, 3]),
            ("\u{bcd}லூரி", "மாணவர்", &[5]),
            ("லூரி", "மாணவர்", &[5, 6]),
            ("\u{309a}く", "東京", &[7]),
            ("く", "東京", &[7, 8]),
        ] {
            assert_eq!(found(engine, &format!("\"*{cut} {next}\"")), ids, "{cut}");
            let query = QueryKind::Phrase {
                terms: vec![cut.to_owned(), next.to_owned()],
                slop: 0,
                open_start: true,
                open_end: false,
                field_mask: FieldMask::All,
                highlight: false,
            };
            let asked = SearchRequest { query, ..SearchRequest::default() };
            let hits = engine.search(&asked).unwrap().hits;
            let mut same: Vec<u64> = hits.iter().map(|hit| hit.id).collect();
            same.sort_unstable();
            assert_eq!(same, ids, "{cut}");
        }
        for (query, ids) in [
            ("\"भाषा हि*\"", &[4][..]),
            ("\"भाषा हिन\u{94d}*\"", &[4]),
            ("\"भाषा ब*\"", &[]),
            ("*\u{94d}दी*", &[1, 2, 4]),
            ("\"*\u{94d}दी*\"", &[1, 2, 4]),
            ("\"*\u{94d}दी\"", &[1, 2, 4]),
            ("हिन\u{94d}*", &[1, 4]),
            ("*\u{bcd}லூ*", &[5]),
            ("*\u{309a}*", &[7]),
        ] {
            assert_eq!(found(engine, query), ids, "{query}");
        }
    });
}

#[test]
fn a_completion_has_the_accents_that_were_typed_if_a_document_has_them() {
    let titles = ["creme creme", "creme", "crème"];
    everywhere("complete", json!({}), &titles, |engine| {
        for (typed, want) in
            [("cre", "creme"), ("crè", "crème"), ("cre\u{300}", "crème"), ("Crê", "crème")]
        {
            assert_eq!(complete(engine, typed), [want], "{typed}");
        }
        assert_eq!(complete(engine, "crème"), <[String; 0]>::default());
    });
    everywhere("completed", json!({}), &["crème", "crème"], |engine| {
        assert_eq!(complete(engine, "cre"), ["crème"]);
    });
}

/// Pairs from German texts, among them those with three vowels in a row, and `über` and `üben` behind one.
#[test]
fn german_words_are_the_same_with_an_e_for_the_dots() {
    let pairs = [
        ("Bäuerin", "Baeuerin"),
        ("Knäuel", "Knaeuel"),
        ("bäuerlich", "baeuerlich"),
        ("Allgäuer", "Allgaeuer"),
        ("Europäer", "Europaeer"),
        ("säen", "saeen"),
        ("Trophäe", "Trophaee"),
        ("Böen", "Boeen"),
        ("ausgeübt", "ausgeuebt"),
        ("geübte", "geuebte"),
        ("Wärmeübertragung", "Waermeuebertragung"),
        ("Kameraüberwachung", "Kameraueberwachung"),
        ("auszuüben", "auszuueben"),
        ("Videoüberwachung", "Videoueberwachung"),
    ];
    for (dots, with_e) in pairs {
        let plain = dots.replace(['ä', 'Ä'], "a").replace('ö', "o").replace('ü', "u");
        everywhere("pairs", json!({ "stemmer": "german" }), &[dots, with_e, &plain], |engine| {
            for typed in [dots, with_e, &plain] {
                assert_eq!(found(engine, typed), [1, 2, 3], "{typed}");
            }
        });
    }
    // Here the letters are what they look like.
    let titles = ["neuer", "Steuer", "Frauen", "bauen", "Quelle", "Treue", "Abenteuer"];
    everywhere("vowels", json!({ "stemmer": "german" }), &titles, |engine| {
        for (id, title) in (1..).zip(titles) {
            assert_eq!(found(engine, title), [id], "{title}");
        }
        for other in ["neur", "steur", "fraun", "baun", "qulle", "treu", "abenteur"] {
            let ids = found(engine, other);
            assert!(ids.is_empty() || other == "treu", "{other} {ids:?}");
        }
    });
}

#[test]
fn both_ways_to_write_an_accent_are_one_word_in_what_is_shown() {
    let [apart, other] = ["cre\u{300}me", "cre\u{302}me"];
    // What is typed, the documents, and what is shown, which has the accent in one character.
    for (name, titles, typed, want) in [
        ("apart", vec!["creme", "creme", apart], "crè", "crème"),
        ("whole", vec!["crême", "crême", "crème"], "cre\u{300}", "crème"),
        ("both", vec!["crême", other, "crème"], "cre", "crême"),
        // Two spellings of one word are more than one of another.
        ("sum", vec!["creme", "creme", "crème", apart, "crème"], "cr", "crème"),
        ("two", vec!["ma", "mậu", "ma\u{323}\u{302}u", "ma\u{302}\u{323}u"], "mậ", "mậu"),
        ("greek", vec!["καλημερα", "καλημε\u{301}ρα"], "καλημέ", "καλημέρα"),
        ("cyrillic", vec!["елка", "е\u{308}лка"], "ёл", "ёлка"),
        ("korean", vec!["한국어", "\u{1112}\u{1161}\u{11ab}국어"], "한국", "한국어"),
        // With a vowel, which stands before or behind the other mark.
        (
            "arabic",
            vec!["امان", "أ\u{64e}مان", "ا\u{654}\u{64e}مان", "ا\u{64e}\u{654}مان"],
            "أ\u{64e}م",
            "أ\u{64e}مان",
        ),
        // Unicode has no such letter in one character.
        ("none", vec!["xylo", "x\u{304}ylo"], "x\u{304}y", "x\u{304}ylo"),
    ] {
        let schema = json!({ "stemmer": "none" });
        everywhere(name, schema, &[titles.join(" ").as_str()], |engine| {
            assert_eq!(complete(engine, typed), [want], "{name}");
        });
    }
    let titles = ["fiancee fiancée fiance\u{301}e soup"];
    everywhere("spelled", json!({}), &titles, |engine| {
        let asked = SearchRequest { correct_typos: true, ..parse_query("fianceex soup", 10) };
        assert_eq!(engine.search(&asked).unwrap().corrected[0].taken_for, "fiancée");
    });
}

/// Against the time for as many plain letters, so that a busy machine does not matter.
#[test]
fn a_text_far_too_long_to_complete_takes_no_time_for_its_accents() {
    everywhere("long", json!({}), &["crème"], |engine| {
        let time = |typed: &str| {
            let start = std::time::Instant::now();
            assert_eq!(complete(engine, typed).len(), 0);
            start.elapsed()
        };
        let letters = "a".repeat(200_000);
        let plain: Duration = (0..5).map(|_| time(&letters)).sum();
        for marked in [format!("{letters}e\u{301}"), format!("e{}", "\u{301}".repeat(100_000))] {
            let took = time(&marked);
            assert!(took < plain * 20 + Duration::from_millis(20), "{took:?}, plain {plain:?}");
        }
        let typed = format!("cre{}", "\u{300}".repeat(3));
        assert_eq!(complete(engine, &typed), ["crème"]);
    });
}

#[test]
fn a_word_typed_with_and_without_its_accents_is_counted_once_when_nothing_is_found() {
    everywhere("counted", json!({}), &["soup"], |engine| {
        let query = "fiancé fiance fiance\u{301} Fiancé the\u{301}";
        let asked = SearchRequest { explain: true, ..parse_query(query, 10) };
        let why = engine.search(&asked).unwrap().no_hits.unwrap();
        let words: Vec<&str> = why.words.iter().map(|w| w.word.as_str()).collect();
        assert_eq!(words, ["fiancé", "the\u{301}"]);
    });
}

#[test]
fn german_vowels_can_be_written_with_an_e() {
    let titles = ["Müller", "Mueller", "Muller", "Größe", "Groesse", "Bauer", "Quelle", "Neue"];
    everywhere("german", json!({ "stemmer": "german" }), &titles, |engine| {
        for same in ["müller", "mueller", "muller", "MÜLLER"] {
            assert_eq!(found(engine, same), [1, 2, 3], "{same}");
        }
        for same in ["größe", "groesse", "grosse"] {
            assert_eq!(found(engine, same), [4, 5], "{same}");
        }
        for (typed, id) in [("bauer", 6), ("quelle", 7), ("neue", 8)] {
            assert_eq!(found(engine, typed), [id], "{typed}");
        }
        for other in ["baur", "qulle", "nue"] {
            assert!(found(engine, other).is_empty(), "{other}");
        }
    });
    // Elsewhere these are two letters.
    everywhere("english", json!({}), &titles[..3], |engine| {
        assert_eq!(found(engine, "müller"), [1, 3]);
        assert_eq!(found(engine, "mueller"), [2]);
    });
}

#[test]
fn endings_with_accents_are_still_endings() {
    let cases = [
        ("hungarian", "házról", ["ház", "hazrol", "haz"]),
        ("turkish", "kitapları", ["kitaplar", "kitaplari", "kitap"]),
        ("romanian", "națiune", ["natiune", "națiunea", "natiunea"]),
        ("russian", "зелёный", ["зеленый", "зелёная", "зеленая"]),
        ("spanish", "canción", ["cancion", "canciones", "CANCIÓN"]),
        ("french", "élèves", ["eleves", "élève", "eleve"]),
    ];
    for (stemmer, word, forms) in cases {
        everywhere(stemmer, json!({ "stemmer": stemmer }), &[word], |engine| {
            for form in forms {
                assert_eq!(found(engine, form), [1], "{stemmer} {form}");
            }
        });
    }
}

#[test]
fn letters_that_are_others_stay_others() {
    let titles = ["мой", "мои", "か", "が", "мои\u{306}", "か\u{3099}"];
    everywhere("letters", json!({ "stemmer": "none" }), &titles, |engine| {
        let same =
            [("мой", [1, 5]), ("мои\u{306}", [1, 5]), ("が", [4, 6]), ("か\u{3099}", [4, 6])];
        for (typed, ids) in same {
            assert_eq!(found(engine, typed), ids, "{typed}");
        }
        assert_eq!(found(engine, "мои"), [2]);
        assert_eq!(found(engine, "か"), [3]);
    });
}
