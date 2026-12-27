//! The memory that a snippet takes must not grow with the text it is of.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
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

#[test]
fn a_snippet_of_a_huge_text_takes_little_memory() {
    let dir = std::env::temp_dir().join(format!("talon_snippet_memory_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap();
    // The phrases of the last line stand closer together than all others.
    let mut body = "paid leave for all, 東京都 ".repeat(100_000);
    body += "paid leave paid leave paid leave";
    engine.upsert_live(DocInput { id: 1, body, ..DocInput::default() }).unwrap();
    let most = |query: &str, highlight: bool| {
        let query = query.to_owned();
        let req = ParsedSearchRequest {
            query,
            highlight,
            include_docs: true,
            snippet_chars: Some(40),
            ..ParsedSearchRequest::default()
        };
        let req = req.into_search_request(engine.mapper()).unwrap();
        let before = NOW.load(Relaxed);
        MOST.store(before, Relaxed);
        let hits = engine.search(&req).unwrap().hits;
        assert_eq!(hits.len(), 1, "{query}", query = req.typed.as_deref().unwrap_or_default());
        (MOST.load(Relaxed) - before, hits[0].snippet.clone())
    };
    for saved in [false, true] {
        if saved {
            engine.flush_l0(1).unwrap();
        }
        for query in ["\"paid leave\"", "\"paid leave\"~2", "paid leave", "lea*", "*eav*|*京*"] {
            let (without, _) = most(query, false);
            let (with, snippet) = most(query, true);
            let more = with.saturating_sub(without);
            assert!(more < 256 * 1024, "{query}, {saved}: {more} bytes more");
            if query.contains("paid") {
                let marks = snippet.as_ref().unwrap().matches("<mark>").count();
                let words = if query.starts_with('"') { 3 } else { 6 };
                assert_eq!(marks, words, "{query}: {snippet:?}");
            }
        }
    }
    drop(engine);
    let _ = std::fs::remove_dir_all(&dir);
}
