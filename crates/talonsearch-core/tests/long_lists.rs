//! A very long list in the body of a request goes into its final form without being JSON values first.

use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;
use talonsearch_core::{DocMapper, FilterSpec, IndexSchema};

static NOW: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

/// The counts are of the whole process, so one test at a time.
static ALONE: Mutex<()> = Mutex::new(());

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

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // As for large ones on Linux, which move without a copy.
        NOW.fetch_sub(layout.size(), Relaxed);
        MOST.fetch_max(NOW.fetch_add(size, Relaxed) + size, Relaxed);
        unsafe { System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static COUNTED: Counted = Counted;

fn mapper() -> DocMapper {
    let schema: IndexSchema = serde_json::from_value(json!({
        "fields": { "id": "id", "shop": "customer", "state": "filter", "ref": "number", "sku": "filter" },
    }))
    .unwrap();
    DocMapper::new(&schema)
}

/// What `work` gives, and the most memory that it took meanwhile, for each byte of `body`.
fn memory<T>(body: &str, work: impl FnOnce() -> T) -> (T, f64) {
    let before = NOW.load(Relaxed);
    MOST.store(before, Relaxed);
    let made = work();
    (made, (MOST.load(Relaxed) - before) as f64 / body.len() as f64)
}

fn list(count: usize, item: impl Fn(usize) -> String) -> String {
    (0..count).map(item).collect::<Vec<_>>().join(",")
}

#[test]
fn a_long_list_takes_little_more_memory_than_its_final_form() {
    let _alone = ALONE.lock();
    let mapper = mapper();
    let numbers = list(100_000, |n| (10_000_000 + n).to_string());
    let texts = list(50_000, |n| format!("\"part-number-{n:06}\""));
    let one = list(400_000, |_| "1".to_owned());
    let small = "[1],".repeat(100_000);
    for (what, body, is_ok, most) in [
        ("tenants", format!(r#"{{"filter":{{"shop":[{numbers}]}}}}"#), true, 1.2),
        ("numbers", format!(r#"{{"filter":{{"ref":[{numbers}]}}}}"#), true, 4.0),
        ("all but", format!(r#"{{"filter":{{"ref":{{"not":[{numbers}]}}}}}}"#), true, 4.0),
        ("texts", format!(r#"{{"filter":{{"sku":[{texts}]}}}}"#), true, 5.0),
        ("states", format!(r#"{{"filter":{{"state":[{texts}]}}}}"#), true, 5.0),
        ("one number", format!(r#"{{"filter":{{"ref":[{one}]}}}}"#), true, 1.0),
        ("one text", format!(r#"{{"filter":{{"sku":[{one}]}}}}"#), true, 1.0),
        ("no field", format!(r#"{{"filter":{{"other":[{one}]}}}}"#), false, 1.0),
        ("no name", format!(r#"{{"filter":{{"ref":{{"other":[{one}]}}}}}}"#), false, 1.0),
        ("no filter", format!(r#"{{"filter":[{one}]}}"#), false, 1.0),
        ("other name", format!(r#"{{"other":[{one}]}}"#), false, 1.0),
        ("lists", format!(r#"{{"filter":{{"sku":[{small}1]}}}}"#), false, 1.0),
        ("a list in it", format!(r#"{{"filter":{{"state":[[{one}]]}}}}"#), false, 1.0),
        ("no JSON", format!(r#"{{"filter":{{"ref":[{one}],}}}}"#), false, 1.0),
        ("last is wrong", format!(r#"{{"filter":{{"ref":[{numbers},"x"]}}}}"#), false, 4.0),
    ] {
        let (read, took) = memory(&body, || mapper.read_sync_body(body.as_bytes()));
        assert_eq!(read.is_ok(), is_ok, "{what}: {:?}", read.err());
        assert!(took < most, "{what}: {took:.2} times the body");
    }
    // An ID has a place for a text, which is most of this.
    for (what, body, is_ok, most) in [
        ("IDs", format!(r#"{{"ids":[{numbers}]}}"#), true, 8.0),
        ("a list", format!("[{numbers}]"), true, 8.0),
        ("other name", format!(r#"{{"other":[{one}]}}"#), false, 1.0),
        ("lists", format!("[{small}1]"), false, 1.0),
    ] {
        let (read, took) = memory(&body, || mapper.read_ids_body(body.as_bytes()));
        assert_eq!(read.is_ok(), is_ok, "{what}: {:?}", read.err().map(|e| e.len()));
        assert!(took < most, "{what}: {took:.2} times the body");
    }
}

/// The filter of a sync, read as every other filter is.
fn plainly(mapper: &DocMapper, filter: &Value) -> Result<FilterSpec, String> {
    mapper.read_filter(filter.clone())
}

#[test]
fn a_long_list_means_what_a_filter_with_it_means() {
    let _alone = ALONE.lock();
    let mapper = mapper();
    let many: Vec<usize> = (0..20_000).map(|n| n * 7 % 9_973).collect();
    let texts: Vec<String> = many.iter().map(|n| format!("p{n}")).collect();
    let few = [3, 1, 3];
    let sorted = |mut filter: FilterSpec| {
        if let Some(ids) = &mut filter.tenant_ids {
            ids.sort_unstable();
            ids.dedup();
        }
        filter
    };
    for filter in [
        json!({}),
        json!({ "shop": 7, "ref": 3 }),
        json!({ "shop": many, "ref": many, "sku": texts, "state": texts }),
        json!({ "shop": few, "ref": few, "sku": ["b", "a", "b"], "state": { "not": texts } }),
        json!({ "shop": many, "sku": texts, "state": { "not": texts }, "ref": { "min": 1 } }),
        json!({ "ref": { "not": many, "exists": true }, "sku": { "not": texts, "exists": false } }),
        json!({ "ref": { "not": many, "min": 5, "max": 900 }, "sku": { "all": texts[..4096] } }),
        json!({ "ref": { "all": [1, 2] , "not": many } }),
        json!({ "ref": [] , "shop": [] }),
    ] {
        let body = json!({ "filter": filter }).to_string();
        let read = mapper.read_sync_body(body.as_bytes()).unwrap();
        assert_eq!(sorted(read), sorted(plainly(&mapper, &filter).unwrap()));
    }
    // As many as 4,096 different values, however often they are in the list.
    let again = [&texts[..4096], &texts[..4096], &texts[..9]].concat();
    let body = json!({ "filter": { "sku": { "all": again } } }).to_string();
    mapper.read_sync_body(body.as_bytes()).unwrap();
    for filter in [
        json!({ "sku": { "all": texts } }),
        json!({ "ref": { "all": [] } }),
        json!({ "ref": many, "colour": 1 }),
        json!({ "ref": { "nott": many } }),
        json!({ "ref": { "exists": [1] } }),
        json!({ "shop": many, "tenant_ids": many }),
        json!({ "shop": [1, "", 2] }),
        json!({ "ref": [1, "x", 2] }),
        json!(7),
        json!([1]),
        json!(null),
    ] {
        let body = json!({ "filter": filter }).to_string();
        let error = mapper.read_sync_body(body.as_bytes()).unwrap_err();
        assert_eq!(error, plainly(&mapper, &filter).unwrap_err());
    }
    for (body, wanted) in [
        (r#"{"filter":{"ref":1},"filter":{}}"#, "duplicate field `filter` at line 1 column"),
        (r#"{"filter":{"ref":1,"ref":2}}"#, "duplicate field `ref` at line 1 column"),
        (r#"{"filter":{"ref":{"min":1,"min":2}}}"#, "duplicate field `min` at line 1 column"),
        (r#"{"filter":{"ref":[18446744073709551617]}}"#, "18446744073709551617 has more digits"),
        (r#"{"filtre":{}}"#, "unknown field `filtre`, expected `filter`"),
        (r#"{"filter":{"ref":1}} x"#, "trailing characters"),
        ("[]", "expected an object, got an array"),
        (r#"{"filter":{"ref":[[1]]}}"#, "`ref` cannot have a list here"),
        (r#"{"filter":{"ref":{"min":{"a":1}}}}"#, "`ref` cannot have an object here"),
    ] {
        let error = mapper.read_sync_body(body.as_bytes()).unwrap_err();
        assert!(error.contains(wanted), "{body}: {error}");
    }
}

#[test]
fn ids_are_read_from_a_list_or_an_object() {
    let _alone = ALONE.lock();
    let mapper = mapper();
    let ids = |body: &str| {
        let read = mapper.read_ids_body(body.as_bytes());
        read.map(|ids| ids.iter().map(|id| id.id).collect::<Vec<_>>())
    };
    for body in [r#"[3,"1",3]"#, r#"{"ids":[3,"1",3]}"#, r#"{"a":[{}],"ids":[3,1.0,3],"b":1}"#] {
        assert_eq!(ids(body).unwrap(), [3, 1, 3], "{body}");
    }
    assert_eq!(ids("[]").unwrap(), [0; 0]);
    for (body, wanted) in [
        ("", "invalid JSON: EOF"),
        ("7", "expected an array of IDs, got a number"),
        ("{}", "missing `ids`"),
        (r#"{"ids":{}}"#, "expected an array of IDs, got an object"),
        (r#"{"ids":null}"#, "expected an array of IDs, got null"),
        (r#"{"ids":[1],"ids":[2]}"#, "duplicate field `ids` at line 1 column"),
        ("[1,-1]", "must be a non-negative whole number, got -1"),
        ("[1,18446744073709551617]", "18446744073709551617 has more digits"),
    ] {
        let error = ids(body).unwrap_err();
        assert!(error.contains(wanted), "{body}: {error}");
    }
}
