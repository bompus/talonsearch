//! The memory that a snippet takes must not grow with the text it is of, or with a word in it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use talonsearch_core::analyzer::{lowercase, words};
use talonsearch_core::{DocInput, IndexSchema, ParsedSearchRequest, TalonEngine};

static NOW: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

struct Counted;

#[expect(unsafe_code, reason = "every call goes to the system's allocator as it is")]
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        MOST.fetch_max(NOW.fetch_add(layout.size(), Relaxed) + layout.size(), Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        NOW.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTED: Counted = Counted;

/// How much more memory a search takes at most with marks than without, and what they are.
fn more_with_marks(engine: &TalonEngine, query: &str) -> (usize, String, String) {
    let most = |highlight: bool| {
        let query = query.to_owned();
        // What a pattern stands for is kept for an explanation, too.
        let req = ParsedSearchRequest {
            query,
            highlight,
            explain: true,
            include_docs: true,
            snippet_chars: Some(40),
            search_timeout_ms: Some(0),
            ..ParsedSearchRequest::default()
        };
        let req = req.into_search_request(engine.mapper()).unwrap();
        let before = NOW.load(Relaxed);
        MOST.store(before, Relaxed);
        let hit = engine.search(&req).unwrap().hits.remove(0);
        let [title, snippet] = [hit.highlighted_title, hit.snippet].map(Option::unwrap_or_default);
        (MOST.load(Relaxed) - before, title, snippet)
    };
    let (without, ..) = most(false);
    let (with, title, snippet) = most(true);
    (with.saturating_sub(without), title, snippet)
}

fn a_snippet_of_a_huge_text_takes_little_memory() {
    let dir = std::env::temp_dir().join(format!("talon_snippet_memory_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    // The phrases of the last line stand closer together than all others.
    let mut body = "paid leave for all, 東京都 ".repeat(50_000);
    body += "paid leave paid leave paid leave";
    engine.upsert_live(DocInput { id: 1, body, ..DocInput::default() }).unwrap();
    for saved in [false, true] {
        if saved {
            engine.flush_l0(1).unwrap();
        }
        for query in [
            "\"paid leave\"",
            "\"paid leave\"~2",
            "paid leave",
            "lea*",
            "*eav*|*京*",
            "lea* OR \"for all\"",
            "lea* OR *京* OR \"all 東*\"",
        ] {
            let (more, _, snippet) = more_with_marks(&engine, query);
            assert!(more < 256 * 1024, "{query}, {saved}: {more} bytes more");
            if query.contains("paid") {
                let marks = snippet.matches("<mark>").count();
                let words = if query.starts_with('"') { 3 } else { 6 };
                assert_eq!(marks, words, "{query}: {snippet}");
            }
        }
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}

fn a_snippet_of_a_huge_word_takes_little_memory() {
    let dir = std::env::temp_dir().join(format!("talon_word_memory_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let n = 200_000;
    let is_dropped = |c: &char| {
        let word = format!("a{c}a");
        lowercase(&word) == "aa" && words(&word).count() == 1
    };
    let dropped: String = (char::MIN..=char::MAX).filter(is_dropped).collect();
    assert!(dropped.contains(['\u{640}', '\u{301}']) && dropped.chars().count() > 100);
    for (word, queries) in [
        ("a", &["*aa*", "*aaa*|*aa*", "aba*", "leave", "*aa* OR aba* OR \"leave ab*\""][..]),
        (
            "東京",
            &["*京東*", "*東京東*|*京*", "ab東*", "leave", "*京* OR ab* OR \"leave ab*\""][..],
        ),
        ("e\u{301}x", &["*éx*", "*xe*", "abe*", "leave", "*éx* OR abe* OR leav~1"][..]),
        // One letter with very many marks.
        ("\u{301}", &["*ab*", "a*", "leave"][..]),
        ("\u{e48}", &["*ab*", "a*", "leave", "*ab* OR a* OR \"leave a*\""][..]),
        // Signs of a word that are not indexed, so that nothing of it is: one, and all that there are.
        ("\u{640}", &["*ab*", "a*", "leave", "*ab* OR a* OR \"leave a*\""][..]),
        (&dropped, &["*ab*", "a*", "leave", "*ab* OR a* OR \"leave a*\""][..]),
    ] {
        let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
        let body = format!("Leave ab{}", word.repeat(n / word.chars().count()));
        engine.upsert_live(DocInput { id: 1, body, ..DocInput::default() }).unwrap();
        for saved in [false, true] {
            if saved {
                engine.flush_l0(1).unwrap();
            }
            for query in queries {
                let (more, _, snippet) = more_with_marks(&engine, query);
                assert!(more < 128 * 1024, "{query} in {word}, {saved}: {more} bytes more");
                assert!(snippet.contains("<mark>"), "{query} in {word}: {snippet}");
            }
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// One after another, because memory is counted for the whole program.
#[test]
fn marks_take_little_memory() {
    a_snippet_of_a_huge_text_takes_little_memory();
    a_snippet_of_a_huge_word_takes_little_memory();
}
