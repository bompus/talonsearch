//! Accents make no difference to what a search finds, and what is shown has those of the documents.
//! `conformance/accents.test.ts` goes through all ways to search and all clients.

use serde_json::json;
use std::time::Duration;
use talonsearch_core::parser::parse_query;
use talonsearch_core::{
    CompleteRequest, DocInput, FieldMask, IndexSchema, QueryKind, SearchRequest, TalonEngine,
};

use crate::dir;
use dir::TempDir;

/// Calls `check` with the documents of these titles, numbered from 1, in memory, for a live reader, in
/// segments, and merged.
fn everywhere(
    name: &str,
    schema: serde_json::Value,
    titles: &[&str],
    check: impl Fn(&TalonEngine),
) {
    let dir = TempDir::of("accents", name, false);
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
fn near_words_are_named_as_typed_and_as_documents_write_them() {
    let titles = ["crème brûlée", "crème brûlée", "creme brulee"];
    everywhere("corrected", json!({}), &titles, |engine| {
        for typed in ["Brulée", "BRÛLÉE", "bru\u{302}le\u{301}e"] {
            let query = format!("creme x{typed}");
            let asked = SearchRequest { allow_typos: true, ..parse_query(&query, 10) };
            // The first letter has to be right.
            assert_eq!(engine.search(&asked).unwrap().similar_words, [], "{query}");

            let query = format!("creme {typed}x");
            let asked = SearchRequest { allow_typos: true, ..parse_query(&query, 10) };
            let answer = engine.search(&asked).unwrap();
            let [near] = answer.similar_words.as_slice() else { panic!("{query}: {answer:?}") };
            assert_eq!(
                (near.word.clone(), near.similar.join(" ")),
                (format!("{typed}x").to_lowercase(), "brûlée".into())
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
    engine.complete(&CompleteRequest::new(typed)).unwrap().completions
}

#[test]
fn german_words_with_an_e_for_the_dots_are_completed() {
    let titles = [
        "Mueller Oesterreich Goethe aktuell Aerger ausgeuebt",
        "Baeuerin neuer Treue Abenteuer Quelle",
        // Their stems start as that of `Mueller` does.
        "Musik muss Museum Mutter Mus murmeln Mut munter",
    ];
    everywhere("dots", json!({ "language": "german" }), &titles, |engine| {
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
            ("crème -(mênu brûlée)", &[4]),
        ] {
            assert_eq!(found(engine, query), ids, "{query}");
        }
        let query = parse_query("\"crème brûlée\" OR Carámxl", 10);
        let answer = engine.search(&SearchRequest { allow_typos: true, ..query }).unwrap();
        let words: Vec<_> =
            answer.similar_words.iter().map(|n| (&*n.word, n.similar.join(" "))).collect();
        assert_eq!(words, [("carámxl", "caramel".into())]);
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
        "か\u{309a}くせい",
        "かくせい",
        "ﾊﾟﾝ",
        "ﾊﾝ",
    ];
    everywhere("cut_marks", json!({ "language": "none" }), &titles, |engine| {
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
                cjk_cont: Vec::new(),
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
            ("*\u{309a}*", &[7, 9]),
            ("\"*\u{309a}くせい\"", &[9]),
            ("\"*くせい\"", &[9, 10]),
            ("\"*ﾟﾝ\"", &[11]),
            ("\"*ﾝ\"", &[11, 12]),
        ] {
            assert_eq!(found(engine, query), ids, "{query}");
        }
    });
}

#[test]
fn cut_phrase_starting_with_mark_preserves_continuation_across_script_boundaries() {
    let titles = [
        "か\u{309a}くx",
        "か\u{309a}く x",
        "かくx",
        "e\u{301}abc東京",
        "e\u{301}abc 東京",
        "हिन्दी東京",
        "हिन्दी 東京",
        "हिदी東京",
        "ﾊﾟx",
        "ﾊﾟ x",
        "ﾊx",
    ];
    everywhere("cut_marks_cont", json!({ "language": "none" }), &titles, |engine| {
        for (raw, want) in [
            ("\u{309a}くx", &[1][..]),
            ("\u{309a}く x", &[2][..]),
            ("\u{301}abc東京", &[4][..]),
            ("\u{301}abc 東京", &[5][..]),
            ("\u{94d}दी東京", &[6][..]),
            ("\u{94d}दी 東京", &[7][..]),
            ("ﾟx", &[9][..]),
            ("ﾟ x", &[10][..]),
        ] {
            let text_q = format!("\"*{raw}\"");
            assert_eq!(found(engine, &text_q), want, "text {text_q}");

            let query = QueryKind::Phrase {
                terms: vec![raw.to_owned()],
                slop: 0,
                cjk_cont: Vec::new(),
                open_start: true,
                open_end: false,
                field_mask: FieldMask::All,
                highlight: false,
            };
            let asked = SearchRequest { query, ..SearchRequest::default() };
            let mut ids: Vec<u64> =
                engine.search(&asked).unwrap().hits.into_iter().map(|h| h.id).collect();
            ids.sort_unstable();
            assert_eq!(ids, want, "structured {raw}");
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
        everywhere("pairs", json!({ "language": "german" }), &[dots, with_e, &plain], |engine| {
            for typed in [dots, with_e, &plain] {
                assert_eq!(found(engine, typed), [1, 2, 3], "{typed}");
            }
        });
    }
    // Here the letters are what they look like.
    let titles = ["neuer", "Steuer", "Frauen", "bauen", "Quelle", "Treue", "Abenteuer"];
    everywhere("vowels", json!({ "language": "german" }), &titles, |engine| {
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
        // With a vowel, which stands before or behind the other mark.
        (
            "arabic",
            vec!["امان", "أ\u{64e}مان", "ا\u{654}\u{64e}مان", "ا\u{64e}\u{654}مان"],
            "أ\u{64e}م",
            "أ\u{64e}مان",
        ),
        ("korean", vec!["한국어", "\u{1112}\u{1161}\u{11ab}국어"], "한국", "한국어"),
        // Unicode has no such letter in one character.
        ("none", vec!["xylo", "x\u{304}ylo"], "x\u{304}y", "x\u{304}ylo"),
    ] {
        let schema = json!({ "language": "none" });
        everywhere(name, schema, &[titles.join(" ").as_str()], |engine| {
            assert_eq!(complete(engine, typed), [want], "{name}");
        });
    }
    // NFC and NFD Hangul syllables fold to the same CJK bigrams and find each other.
    everywhere(
        "korean_nfc_nfd",
        json!({ "language": "none" }),
        &["한국어", "\u{1112}\u{1161}\u{11ab}국어"],
        |engine| {
            assert_eq!(found(engine, "한국"), [1, 2]);
            assert_eq!(found(engine, "\"한국어\""), [1, 2]);
            assert_eq!(found(engine, "\"\u{1112}\u{1161}\u{11ab}국어\""), [1, 2]);
        },
    );
    let titles = ["fiancee fiancée fiance\u{301}e soup"];
    everywhere("spelled", json!({}), &titles, |engine| {
        let asked = SearchRequest { suggest_spelling: true, ..parse_query("fianceex soup", 10) };
        assert_eq!(engine.search(&asked).unwrap().did_you_mean.as_deref(), Some("fiancée soup"));
    });
}

/// Against the time for as many plain letters, and the best of several runs of each, so that a busy machine does
/// not matter.
#[test]
fn a_text_far_too_long_to_complete_takes_no_time_for_its_accents() {
    everywhere("long", json!({}), &["crème"], |engine| {
        let time = |typed: &str| {
            let run = || {
                let start = std::time::Instant::now();
                assert_eq!(complete(engine, typed).len(), 0);
                start.elapsed()
            };
            (0..5).map(|_| run()).min().unwrap()
        };
        let letters = "a".repeat(200_000);
        let plain = time(&letters);
        for marked in [format!("{letters}e\u{301}"), format!("e{}", "\u{301}".repeat(100_000))] {
            let took = time(&marked);
            assert!(took < plain * 100 + Duration::from_millis(20), "{took:?}, plain {plain:?}");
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
    everywhere("german", json!({ "language": "german" }), &titles, |engine| {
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
        ("polish", "książkami", ["książki", "ksiazki", "książka"]),
        ("polish", "możliwości", ["mozliwosc", "możliwość", "mozliwosci"]),
        ("czech", "městům", ["mestum", "města", "mesta"]),
        ("ukrainian", "книгами", ["книги", "книга", "книг"]),
        ("lithuanian", "knygų", ["knygu", "knyga", "knygos"]),
        ("estonian", "raamatud", ["raamat", "raamatut", "raamatute"]),
        ("catalan", "gats", ["gat", "GAT", "gats"]),
        ("hindi", "लड़कियों", ["लड़की", "लड़कियां", "लड\u{93c}की"]),
        ("indonesian", "permainan", ["bermain", "main", "mainan"]),
        ("persian", "کتاب‌ها", ["کتاب", "كتاب", "کتاب"]),
        ("serbian", "књигама", ["књига", "knjiga", "knjigama"]),
    ];
    for (stemmer, word, forms) in cases {
        everywhere(stemmer, json!({ "language": stemmer }), &[word], |engine| {
            for form in forms {
                assert_eq!(found(engine, form), [1], "{stemmer} {form}");
            }
        });
    }
}

#[test]
fn letters_that_are_others_stay_others() {
    let titles = ["мой", "мои", "か", "が", "мои\u{306}", "か\u{3099}"];
    everywhere("letters", json!({ "language": "none" }), &titles, |engine| {
        let same =
            [("мой", [1, 5]), ("мои\u{306}", [1, 5]), ("が", [4, 6]), ("か\u{3099}", [4, 6])];
        for (typed, ids) in same {
            assert_eq!(found(engine, typed), ids, "{typed}");
        }
        assert_eq!(found(engine, "мои"), [2]);
        assert_eq!(found(engine, "か"), [3]);
    });
}

#[test]
fn words_that_are_all_ending_are_words_of_their_own() {
    for (stemmer, words) in
        [("greek", ["ίδιο", "έως", "ήσουν"]), ("turkish", ["ları", "leri", "siniz"])]
    {
        everywhere("ending", json!({ "language": stemmer }), &words, |engine| {
            for (id, word) in (1..).zip(words) {
                assert_eq!(found(engine, word), [id], "{word}");
            }
        });
    }
}

/// What the rules of Snowball 3 join and part, other than those before them.
#[test]
fn forms_of_a_word_are_found_together_and_other_words_are_not() {
    for (stemmer, words, same) in [
        ("english", ["university", "universe"], false),
        ("english", ["international", "internal"], false),
        ("english", ["organic", "organizations"], false),
        ("english", ["added", "ads"], false),
        ("english", ["adding", "add"], true),
        ("english", ["archaeologists", "archaeology"], true),
        ("german", ["bietet", "bieten"], true),
        ("german", ["Regeln", "Regel"], true),
        ("german", ["Lehrerinnen", "Lehrer"], true),
        ("dutch", ["goede", "goed"], true),
        ("dutch", ["gezondheid", "zon"], false),
        ("finnish", ["100", "10"], false),
        ("french", ["bijoux", "bijou"], true),
        ("spanish", ["participación", "participar"], true),
        ("swedish", ["priset", "priser"], true),
    ] {
        everywhere("forms", json!({ "language": stemmer }), &words, |engine| {
            let want: &[u64] = if same { &[1, 2] } else { &[1] };
            assert_eq!(found(engine, words[0]), want, "{stemmer} {words:?}");
        });
    }
}

#[test]
fn words_whose_stem_starts_otherwise_are_completed() {
    let titles = ["العالم المدينة", "عالم الدولة", "مدينة المدن"];
    everywhere("arabic_completion", json!({ "language": "arabic" }), &titles, |engine| {
        for word in titles.iter().flat_map(|title| title.split(' ')) {
            for end in word.char_indices().map(|(at, _)| at).skip(2) {
                let got = complete(engine, &word[..end]);
                assert!(!got.is_empty(), "{}", &word[..end]);
                assert!(got.iter().all(|w| w.starts_with(&word[..end])), "{got:?}");
            }
        }
        assert_eq!(complete(engine, "العا"), ["العالم"]);
    });
    everywhere(
        "serbian_completion",
        json!({ "language": "serbian" }),
        &["књига школа", "knjiga škola"],
        |engine| {
            assert_eq!(complete(engine, "књи"), ["књига"]);
            assert_eq!(complete(engine, "шк"), ["школа"]);
            assert_eq!(complete(engine, "šk"), ["škola"]);
        },
    );
    everywhere(
        "indonesian_completion",
        json!({ "language": "indonesian" }),
        &["bermain permainan"],
        |engine| {
            assert_eq!(complete(engine, "ber"), ["bermain"]);
            assert_eq!(complete(engine, "perm"), ["permainan"]);
        },
    );
}

/// The half-space U+200C parts the words of a compound, as a space does, but not a plural from its word.
#[test]
fn a_plural_with_a_half_space_is_a_form_of_its_word() {
    let titles =
        ["کتاب\u{200c}ها", "خانه\u{200c}ها", "کتابها", "خانه\u{200c}های", "شده\u{200c}است"];
    everywhere("plurals", json!({ "language": "persian" }), &titles, |engine| {
        for typed in ["کتاب", "کتاب\u{200c}ها", "کتابها", "\"کتاب\u{200c}ها\"", "کتاب\u{200c}های"]
        {
            assert_eq!(found(engine, typed), [1, 3], "{typed}");
        }
        assert_eq!(found(engine, "خانه\u{200c}ها"), [2, 4]);
        for typed in ["شده است", "\"شده است\"", "شده", "شده\u{200c}است"] {
            assert_eq!(found(engine, typed), [5], "{typed}");
        }
        assert_eq!(complete(engine, "کتا").len(), 1);
    });
    // Elsewhere it only keeps letters from being written as one, and nobody sees it.
    let titles = ["Auf\u{200c}lage", "Auflage", "श\u{200c}िव", "शिव", "सन्\u{200c} 1990"];
    everywhere("unseen", json!({ "language": "none" }), &titles, |engine| {
        assert_eq!(found(engine, "auflage"), [1, 2]);
        assert_eq!(found(engine, "Auf\u{200c}lage"), [1, 2]);
        assert_eq!(found(engine, "auf"), [0; 0]);
        assert_eq!(found(engine, "शिव"), [3, 4]);
        assert_eq!(found(engine, "सन्"), [5]);
    });
}

/// `می` stands before nearly every verb of the present, so it says nothing of which one is meant.
#[test]
fn a_persian_verb_does_not_find_the_others_by_its_prefix() {
    let titles =
        ["می\u{200c}روم", "می\u{200c}خوانم", "می روم", "می خوانم", "نمی\u{200c}روم", "می ناب"];
    everywhere("verbs", json!({ "language": "persian" }), &titles, |engine| {
        for typed in ["می\u{200c}روم", "نمی\u{200c}روم", "مي\u{200c}روم", "می\u{200c}\u{200c}روم"]
        {
            assert_eq!(found(engine, typed), [1, 3, 5], "{typed}");
        }
        assert_eq!(found(engine, "می\u{200c}خوانم"), [2, 4]);
        assert_eq!(found(engine, "می -می\u{200c}روم"), [2, 4, 6]);
        // A phrase is what stands there, and the word alone is a word too: wine.
        assert_eq!(found(engine, "\"می\u{200c}روم\""), [1, 3]);
        for typed in ["می", "می\u{200c}"] {
            assert_eq!(found(engine, typed), [1, 2, 3, 4, 6], "{typed}");
        }
    });
}

#[test]
fn a_serbian_word_is_the_same_in_both_scripts() {
    let titles =
        ["у Београду", "u Beogradu", "играч и тренер", "igrač i trener", "уређају", "uređaju"];
    everywhere("scripts", json!({ "language": "serbian" }), &titles, |engine| {
        for (typed, want) in [
            ("у", [1, 2]),
            ("u", [1, 2]),
            ("\"у Београду\"", [1, 2]),
            ("\"u Beogradu\"", [1, 2]),
            ("и", [3, 4]),
            ("i", [3, 4]),
            ("играч", [3, 4]),
            ("igrač", [3, 4]),
            ("igrac", [3, 4]),
            ("уређај", [5, 6]),
            ("uredjaj | uređaj", [5, 6]),
        ] {
            assert_eq!(found(engine, typed), want, "{typed}");
        }
    });
}

#[test]
fn an_apostrophe_in_a_ukrainian_word_does_not_part_it() {
    let titles =
        ["об'єкт", "об’єкта", "обʼєкти", "об`єктом", "обєкт", "м'яч", "об єкт", "ім'я 'я'"];
    for stemmer in ["ukrainian", "none"] {
        everywhere("apostrophe", json!({ "language": stemmer }), &titles, |engine| {
            let want: &[u64] = if stemmer == "none" { &[1, 5] } else { &[1, 2, 3, 4, 5] };
            for typed in ["об'єкт", "об’єкт", "обʼєкт", "об`єкт", "обєкт", "\"об'єкт\""]
            {
                assert_eq!(found(engine, typed), want, "{typed}");
            }
            assert_eq!(found(engine, "об'є*"), [1, 2, 3, 4, 5]);
            assert_eq!(found(engine, "м’яч"), [6]);
            assert_eq!(found(engine, "єкт"), [7]);
            assert_eq!(found(engine, "ім’я"), [8]);
        });
    }
    // Quotes, and what stands before a name, are no part of a word.
    let titles = ["Д'Артаньян", "rock'n'roll", "l'home", "'слово'"];
    everywhere("quotes", json!({ "language": "none" }), &titles, |engine| {
        for (typed, id) in [("Артаньян", 1), ("roll", 2), ("home", 3), ("слово", 4)] {
            assert_eq!(found(engine, typed), [id], "{typed}");
        }
    });
}

#[test]
fn a_catalan_double_l_is_one_however_it_is_written() {
    let titles = [
        "col·lecció",
        "COL·LECCIÓ",
        "col•lecció",
        "coŀlecció",
        "collecció",
        "la lliçó de col",
        "5 mmol·l",
    ];
    everywhere("middle_dots", json!({ "language": "catalan" }), &titles, |engine| {
        for typed in ["col·lecció", "col·leccio", "collecció", "colleccio", "col·lec*"] {
            assert_eq!(found(engine, typed), [1, 2, 3, 4, 5], "{typed}");
        }
        assert_eq!(found(engine, "col"), [6]);
        // Units and names stay apart.
        assert_eq!(found(engine, "mmol"), [7]);
    });
    everywhere("units", json!({}), &["约翰·史密斯", "kg·m mol·L"], |engine| {
        assert_eq!(found(engine, "约翰"), [1]);
        assert_eq!(found(engine, "mol"), [2]);
    });
}

/// The ways to write a nasal sound, and the dot that many leave out.
#[test]
fn a_hindi_word_is_the_same_in_each_of_its_spellings() {
    let pairs = [
        ("हिन्दी", "हिंदी"),
        ("सम्बन्ध", "संबंध"),
        ("अङ्क", "अंक"),
        ("पाँच", "पांच"),
        ("फ़िल्म", "फिल्म"),
        ("अंग्रेज़ी", "अंग्रेजी"),
        ("राज्\u{200d}य", "राज्य"),
    ];
    for (one, other) in pairs {
        everywhere(
            "hindi_spellings",
            json!({ "language": "hindi" }),
            &[one, other, "जन्म"],
            |engine| {
                for typed in [one, other] {
                    assert_eq!(found(engine, typed), [1, 2], "{typed}");
                    let letters = typed.chars().count() - 1;
                    let start: String = typed.chars().take(letters.min(3)).collect();
                    assert!(!complete(engine, &start).is_empty(), "{typed}");
                }
                // Here the letter is no nasal before another sound.
                assert_eq!(found(engine, "जन्म"), [3]);
            },
        );
    }
}
