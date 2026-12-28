//! A file of an index can say that it has billions of something. Without checksums, nothing else finds that, so no
//! memory may be reserved for more than the file has bytes for.

#[path = "support/dir.rs"]
mod dir;
use dir::TempDir;

use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use talonsearch_core::{IdsRequest, IndexSchema, SearchBody, TalonEngine};

static LARGEST: AtomicUsize = AtomicUsize::new(0);

/// Notes the most that was reserved at once.
struct Noted;

#[expect(unsafe_code, reason = "every call goes to the system's allocator as it is")]
unsafe impl GlobalAlloc for Noted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static NOTED: Noted = Noted;

/// Many enough to be seen, and few enough for any machine to reserve them.
const WRONG: u32 = 50_000_000;
const MOST: usize = 16 << 20;

/// An index of a version without checksums, with one segment of `count` documents. Also gives the segment.
fn old_index_with(name: &str, count: u64) -> (TempDir, PathBuf) {
    let root = TempDir::of("counts", name, false);
    let schema: IndexSchema =
        serde_json::from_value(json!({ "fields": { "id": "id", "title": "title", "body": "text", "tenant_id": "customer", "sizes": "number" } })).unwrap();
    let engine = TalonEngine::create_empty(&root.0, schema).unwrap();
    let doc = |n: u64| json!({ "id": n, "tenant_id": 1, "title": "mug", "body": format!("cup{n} tea"), "sizes": [n, 100] });
    let docs = Value::from((1..=count).map(doc).collect::<Vec<_>>());
    engine.upsert(engine.mapper().parse_docs(docs.to_string().as_bytes()).unwrap()).unwrap();
    engine.flush_l0(1).unwrap();
    drop(engine);
    let all = fs::read_dir(&root.0).unwrap().map(|e| e.unwrap().path());
    let segment = all.filter(|p| p.join("meta.json").exists()).max().unwrap();
    fs::remove_file(segment.join("sums.bin")).unwrap();
    change_meta(&segment, |meta| {
        meta.remove("has_sums").unwrap();
    });
    (root, segment)
}

/// An index of a version without checksums, with one segment of 32 documents. Also gives the segment.
fn old_index(name: &str) -> (TempDir, PathBuf) {
    old_index_with(name, 32)
}

fn change_meta(segment: &Path, change: impl FnOnce(&mut serde_json::Map<String, Value>)) {
    let path = segment.join("meta.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    change(meta.as_object_mut().unwrap());
    fs::write(&path, meta.to_string()).unwrap();
}

fn number(bytes: &[u8], at: usize) -> usize {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

fn put(bytes: &mut [u8], at: usize, number: u32) {
    bytes[at..at + 4].copy_from_slice(&number.to_le_bytes());
}

fn change(segment: &Path, name: &str, change: impl FnOnce(&mut Vec<u8>)) {
    let path = segment.join(name);
    let mut bytes = fs::read(&path).unwrap();
    change(&mut bytes);
    fs::write(&path, bytes).unwrap();
}

/// Changes what is packed in a part of `dict.zst`: its only chunk of words, or the words of titles.
fn change_words(segment: &Path, titles: bool, change_part: impl FnOnce(&mut Vec<u8>)) {
    change(segment, "dict.zst", |file| {
        assert_eq!(number(file, 8), 1, "chunks");
        let (title_at, title_len) = (number(file, 16), number(file, 24));
        let chunk = title_at - number(file, 32 + 4)..title_at;
        let place = if titles { title_at..title_at + title_len } else { chunk };
        let mut raw = zstd::decode_all(&file[place.clone()]).unwrap();
        change_part(&mut raw);
        let packed = zstd::encode_all(&raw[..], 3).unwrap();
        file.splice(place.clone(), packed.iter().copied());
        if titles {
            put(file, 24, packed.len() as u32);
        } else {
            put(file, 32 + 4, packed.len() as u32);
            put(file, 16, (place.start + packed.len()) as u32);
        }
    });
}

/// How many documents a search finds. One for `*` gives all their IDs, as many as the segment says it has.
fn ask(root: &Path, asked: &Value) -> std::io::Result<u64> {
    let engine = TalonEngine::open(root)?;
    if asked["q"] == "*" {
        let asked = IdsRequest { q: Some("*".into()), ..IdsRequest::default() };
        let (req, limit) = asked.into_search(engine.mapper()).unwrap();
        return Ok(engine.search_ids(&req, limit)?.into_packed()?.len() as u64);
    }
    let asked: SearchBody = serde_json::from_value(asked.clone()).unwrap();
    Ok(engine.search(&asked.into_search_request(engine.mapper()).unwrap())?.total_hits)
}

/// One after another, because memory is counted for the whole program.
#[test]
fn a_wrong_count_in_a_file_reserves_nothing_and_is_an_error() {
    type Change = Box<dyn Fn(&Path)>;
    let words = |titles, at: usize| -> Change {
        Box::new(move |s| change_words(s, titles, |raw| put(raw, at, WRONG)))
    };
    let (tea, in_titles) = (json!({ "q": "tea" }), json!({ "q": "@title mug" }));
    let all = json!({ "q": "*" });
    let of_customer = json!({ "q": "tea", "filter": { "tenant_id": 1 } });
    let sized = json!({ "q": "tea", "filter": { "sizes": { "min": 3, "max": 90 } } });
    let by_size = json!({ "q": "tea", "sort": ["sizes"] });
    let cases: Vec<(&str, &Value, Change)> = vec![
        (
            "roaring.bin",
            &of_customer,
            Box::new(|s| {
                change(s, "roaring.bin", |file| {
                    let mut raw = zstd::decode_all(&file[4..]).unwrap();
                    put(&mut raw, 0, WRONG);
                    file.splice(4.., zstd::encode_all(&raw[..], 3).unwrap());
                });
            }),
        ),
        // How many words there are, and how many blocks of them.
        ("dict.zst", &tea, words(false, 0)),
        ("dict.zst", &tea, words(false, 4)),
        (
            "dict.zst",
            &tea,
            Box::new(|s| {
                change_words(s, false, |raw| {
                    // The offsets of the blocks have a byte or two each. The bytes of the words come after them.
                    let (mut at, blocks) = (8, number(raw, 4));
                    for _ in 0..blocks {
                        at += raw[at..].iter().position(|b| b & 0x80 == 0).unwrap() + 1;
                    }
                    put(raw, at, WRONG);
                });
            }),
        ),
        ("dict.zst", &in_titles, words(true, 0)),
        (
            "docstore.idx",
            &all,
            Box::new(|s| {
                change_meta(s, |meta| {
                    meta.insert("doc_count".into(), json!(WRONG));
                });
                change(s, "docids.bin", |file| {
                    assert_eq!(file.len(), 32, "IDs that follow each other");
                    put(file, 4, WRONG);
                });
            }),
        ),
        ("fields.bin", &sized, Box::new(|s| change(s, "fields.bin", |file| wrong_ends(file)))),
        ("fields.bin", &by_size, Box::new(|s| change(s, "fields.bin", |file| wrong_ends(file)))),
        (
            "fields.bin",
            &sized,
            Box::new(|s| change(s, "fields.bin", |file| wrong_part_len(file, 1))),
        ),
        (
            "fields.bin",
            &by_size,
            Box::new(|s| change(s, "fields.bin", |file| wrong_part_len(file, 1))),
        ),
        (
            "fields.bin",
            &sized,
            Box::new(|s| change(s, "fields.bin", |file| wrong_part_len(file, 2))),
        ),
        (
            "fields.bin",
            &by_size,
            Box::new(|s| change(s, "fields.bin", |file| wrong_part_len(file, 2))),
        ),
    ];
    for (n, (name, asked, damage)) in cases.into_iter().enumerate() {
        let (root, segment) = old_index(&n.to_string());
        assert!(ask(&root.0, asked).unwrap() > 0, "{n}: {name}, {asked}");
        damage(&segment);
        LARGEST.store(0, Relaxed);
        let got = ask(&root.0, asked);
        let largest = LARGEST.load(Relaxed);
        assert!(largest < MOST, "{n}: {name}, {asked}: {largest} bytes at once");
        let e = got.map(|_| "an answer").expect_err(name);
        assert!(talonsearch_core::is_damaged(&e), "{n}: {name}, {asked}: {e}");
        assert!(e.to_string().contains(name), "{n}: {name}, {asked}: {e}");
    }
    // Segments over 128 documents have multiple `Is::Ends` blocks; damaging block 0 while leaving
    // block 1's upper bound intact must still fail with Damaged rather than panicking on sort.
    for (label, asked) in [("multi_sized", &sized), ("multi_by_size", &by_size)] {
        let (root, segment) = old_index_with(label, 129);
        assert!(ask(&root.0, asked).unwrap() > 0, "{label}");
        change(&segment, "fields.bin", |file| wrong_ends(file));
        LARGEST.store(0, Relaxed);
        let got = ask(&root.0, asked);
        let largest = LARGEST.load(Relaxed);
        assert!(largest < MOST, "{label}: {largest} bytes at once");
        let e = got.map(|_| "an answer").expect_err("fields.bin");
        assert!(talonsearch_core::is_damaged(&e), "{label}: {e}");
        assert!(e.to_string().contains("fields.bin"), "{label}: {e}");
    }
}

/// Offset of part `kind` (1 = Values, 2 = Ends) in a one-field `fields.bin`.
fn field_part_offset(file: &[u8], kind: u8) -> usize {
    let (fields, parts) = (number(file, 8), number(file, 12));
    assert_eq!(fields, 1);
    let list = 20 + 3 + usize::from(file[21]);
    let mut at = list + parts * 12;
    for part in 0..parts {
        let entry = list + part * 12;
        if file[entry + 2] == kind {
            return at;
        }
        at += number(file, entry + 4);
    }
    panic!("no column part {kind}");
}

/// Overwrites the 4-byte column `len` of part `kind` with `WRONG`.
fn wrong_part_len(file: &mut [u8], kind: u8) {
    let at = field_part_offset(file, kind);
    put(file, at, WRONG);
}

/// Makes block 0 of `Is::Ends` say its documents have values far beyond the values column.
fn wrong_ends(file: &mut [u8]) {
    let at = field_part_offset(file, 2);
    // The column of ends: how many there are, then the least and the largest of block 0, each 8 bytes.
    for (at, to) in [(at + 4, f64::from(WRONG)), (at + 12, f64::from(WRONG) + 62.0)] {
        file[at..at + 8].copy_from_slice(&to.to_le_bytes());
    }
}
