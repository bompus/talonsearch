//! The marks in snippets and titles, for every kind of search, in memory and in segments.

use std::path::PathBuf;
use talonsearch_core::{
    DocInput, IndexSchema, Mapped, ParsedSearchRequest, SearchHit, TalonEngine,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("talon_snip_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn doc(id: u64, title: &str, code: &str, body: &str) -> DocInput {
    let [title, code, body] = [title, code, body].map(str::to_owned);
    DocInput { id, title, code, body, ..DocInput::default() }
}

fn search(engine: &TalonEngine, query: &str) -> Vec<SearchHit> {
    search_with(engine, query, ParsedSearchRequest::default())
}

fn search_with(engine: &TalonEngine, query: &str, req: ParsedSearchRequest) -> Vec<SearchHit> {
    let req = ParsedSearchRequest { query: query.to_owned(), highlight_body: true, ..req };
    engine.search(&req.into_search_request(engine.mapper()).unwrap()).hits
}

#[test]
fn a_hit_has_its_title_and_a_piece_of_its_body_with_marks() {
    let dir = TempDir::new("shape");
    let schema = IndexSchema {
        synonyms: vec![vec!["vacation".into(), "holiday".into()]],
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
    let corrected = ParsedSearchRequest { correct_typos: true, ..ParsedSearchRequest::default() };
    let hits = search_with(&engine, "parentel", corrected);
    assert_eq!(hits[0].highlighted_title.as_deref(), Some("<mark>Parental</mark> leave"));
}

#[test]
fn a_caller_with_own_names_gets_the_title_under_the_same_name() {
    let dir = TempDir::new("names");
    let schema = serde_json::json!({
        "fields": { "title": "name", "body": ["description", "tags"] },
        "stored": ["description", "tags"],
    });
    let engine =
        TalonEngine::create_empty(&dir.0, serde_json::from_value(schema).unwrap()).unwrap();
    let docs = br#"[{ "id": 1, "name": "Camping mug", "description": "Holds soup", "tags": "mug, camping" }]"#;
    engine.upsert_batch_live(engine.mapper().parse_docs(docs).unwrap()).unwrap();
    let req = ParsedSearchRequest {
        query: "camping".into(),
        highlight_body: true,
        ..ParsedSearchRequest::default()
    };
    let inner = engine.search(&req.into_search_request(engine.mapper()).unwrap());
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
        const WORDS: [&str; 20] = [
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
    let dir = TempDir::new("random");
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
