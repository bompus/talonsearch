//! Getting the documents out of an index, also of an earlier format, a damaged one, and one that a
//! program is writing to.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use talonsearch_core::{DocInput, IndexSchema, Mapped, StoredDocs, TalonEngine};

#[path = "support/dir.rs"]
mod dir;
use dir::TempDir;

impl TempDir {
    fn new(name: &str) -> Self {
        Self::of("export", name, true)
    }
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// The documents in the order of their IDs, and the errors.
fn read(dir: &Path) -> (Vec<DocInput>, Vec<String>) {
    let stored = StoredDocs::open(dir).unwrap();
    let (mut docs, mut errors) = (Vec::new(), stored.problems().to_vec());
    let take = |doc: std::io::Result<DocInput>| {
        doc.map_or_else(|e| errors.push(e.to_string()), |doc| docs.push(doc));
        Ok(())
    };
    stored.each(take).unwrap();
    docs.sort_by_key(|doc| doc.id);
    (docs, errors)
}

/// Without the numbers that an index gives text IDs, which are its own.
fn as_in_any_index(mut docs: Vec<DocInput>) -> Vec<DocInput> {
    for doc in &mut docs {
        doc.id = 0;
    }
    docs.sort_by(|a, b| a.key.cmp(&b.key));
    docs
}

fn formats() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/formats")
}

/// What the program of that time read from the index.
fn documents_of(format: &Path) -> Vec<DocInput> {
    let text = fs::read_to_string(format.join("documents.jsonl")).unwrap();
    let mut docs: Vec<DocInput> = text
        .lines()
        .map(|line| {
            let mut doc: serde_json::Value = serde_json::from_str(line).unwrap();
            let mut own = |name: &str| {
                let text = doc.as_object_mut().unwrap().remove(name).unwrap();
                text.as_str().unwrap().to_owned()
            };
            let (key, extra) = (own("key"), own("extra"));
            DocInput { key, extra, ..serde_json::from_value(doc).unwrap() }
        })
        .collect();
    docs.sort_by_key(|doc| doc.id);
    docs
}

#[test]
fn an_index_of_every_earlier_format_gives_its_documents_to_a_new_one() {
    let dir = TempDir::new("formats");
    let mut tried = 0;
    for entry in fs::read_dir(formats()).unwrap() {
        let format = entry.unwrap().path();
        // `1` is from before the list of fields; `2` has text IDs from before per-index keys.
        if !format.is_dir() || format.ends_with("1") || format.ends_with("2") {
            continue;
        }
        tried += 1;
        let (old, new) = (dir.0.join("old"), dir.0.join("new"));
        copy(&format.join("index"), &old);
        let want = documents_of(&format);
        assert!(want.len() > 50);

        let refused = TalonEngine::open_read_only_live(&old).unwrap_err().to_string();
        let way = format!("`talonsearch upgrade '{}'`", old.display());
        assert!(refused.contains(&way), "{refused}");

        assert_eq!(read(&old), (want.clone(), vec![]));
        // A copy that lacks what programs share.
        fs::remove_file(old.join("state.shm")).unwrap();
        fs::remove_file(old.join("writer.lock")).unwrap();
        assert_eq!(read(&old), (want.clone(), vec![]));

        let stored = StoredDocs::open(&old).unwrap();
        assert_eq!(stored.len(), want.len());
        let mut lines = Vec::new();
        let written = stored.write_jsonl(&mut lines, |e| panic!("{e}")).unwrap();
        assert_eq!(written as usize, want.len());
        let eng = TalonEngine::create_empty(&new, stored.schema().clone()).unwrap();
        eng.upsert(eng.mapper().parse_docs(&lines).unwrap()).unwrap();
        let want = as_in_any_index(want);
        let has = || {
            let (docs, errors) = read(&new);
            (as_in_any_index(docs), errors)
        };
        assert_eq!(has(), (want.clone(), vec![]));
        eng.flush_l0(1).unwrap();
        assert_eq!(has(), (want, vec![]));
        assert_eq!(eng.search_parsed("creme jose", 10).unwrap().total_hits, 70);
        drop(eng);
        fs::remove_dir_all(&old).unwrap();
        fs::remove_dir_all(&new).unwrap();
    }
    assert!(tried > 0);
}

/// Documents of many sizes, in two segments and the log.
fn make(dir: &Path) -> TalonEngine {
    let schema =
        serde_json::json!({ "fields": { "title": "title", "body": "text", "shop": "customer" } });
    let eng = TalonEngine::create_empty(dir, serde_json::from_value(schema).unwrap()).unwrap();
    let doc = |id: u64, word: &str| DocInput {
        id,
        title: format!("{word} {id}"),
        body: format!("{id} text ")
            .repeat((id * id % 97) as usize * if id % 50 == 0 { 400 } else { 1 }),
        tenant_id: (id % 3) as u32,
        ..DocInput::default()
    };
    eng.upsert((1..=400).map(|id| doc(id, "one")).collect()).unwrap();
    eng.flush_l0(2).unwrap();
    eng.upsert((300..=600).map(|id| doc(id, "two")).collect()).unwrap();
    eng.flush_l0(2).unwrap();
    eng.upsert((590..=650).map(|id| doc(id, "three")).collect()).unwrap();
    eng.delete_batch_live(&[7, 350, 595, 649]).unwrap();
    eng
}

#[test]
fn every_document_comes_out_once_in_its_last_version_while_a_program_has_it_open() {
    let dir = TempDir::new("open");
    let eng = make(&dir.0);
    let (docs, errors) = read(&dir.0);
    assert_eq!(errors, [""; 0]);
    let ids: Vec<u64> = (1..=650).filter(|id| ![7, 350, 595, 649].contains(id)).collect();
    assert_eq!(docs.iter().map(|doc| doc.id).collect::<Vec<_>>(), ids);
    let found: Vec<DocInput> = eng.get_docs(&ids).unwrap().into_iter().flatten().collect();
    assert_eq!(docs, found);
    // The same lines as an answer with documents.
    let mut lines = Vec::new();
    StoredDocs::open(&dir.0).unwrap().write_jsonl(&mut lines, |e| panic!("{e}")).unwrap();
    let mut lines: Vec<&[u8]> = lines.split_inclusive(|&b| b == b'\n').collect();
    lines.sort_unstable();
    let mut want: Vec<Vec<u8>> = found
        .into_iter()
        .map(|inner| {
            let mapped = Mapped { mapper: Arc::clone(eng.mapper()), inner };
            [serde_json::to_vec(&mapped).unwrap(), vec![b'\n']].concat()
        })
        .collect();
    want.sort_unstable();
    assert_eq!(lines, want);
}

/// Each write puts one number into all documents, so a mix of two moments would show.
#[test]
fn it_is_one_moment_of_an_index_that_is_written_to() {
    let dir = TempDir::new("moment");
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let write = |round: u32| {
        let doc = |id| DocInput { id, year: round, ..DocInput::default() };
        eng.upsert((1..=200).map(doc).collect()).unwrap();
        eng.delete_batch_live(&[1000 + u64::from(round)]).unwrap();
        eng.upsert_live(doc(1001 + u64::from(round))).unwrap();
    };
    write(1);
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            for round in 2.. {
                write(round);
                match round % 7 {
                    0 => drop(eng.flush_l0(1).unwrap()),
                    1 if round % 3 == 0 => drop(eng.compact(1).unwrap()),
                    _ => {}
                }
                if done.load(Ordering::Relaxed) {
                    break;
                }
            }
        });
        let mut rounds = std::collections::BTreeSet::new();
        let mut tries = 0;
        // The writer can have to wait on a busy machine.
        while tries < 150 || (rounds.len() <= 5 && tries < 20_000) {
            tries += 1;
            let (docs, errors) = read(&dir.0);
            assert_eq!(errors, [""; 0]);
            let round = docs[0].year;
            assert!(docs[..200].iter().all(|doc| doc.year == round), "{round}");
            // The one beside them can be between its two writes.
            assert!(docs.len() == 200 || docs.len() == 201, "{}", docs.len());
            rounds.insert(round);
        }
        done.store(true, Ordering::Relaxed);
        assert!(rounds.len() > 5, "{rounds:?}");
    });
}

#[test]
fn a_damaged_document_is_named_and_the_rest_comes_out() {
    let dir = TempDir::new("damaged");
    let whole = dir.0.join("whole");
    drop(make(&whole));
    let (want, _) = read(&whole);
    let named = |errors: &[String]| -> Vec<u64> {
        let id = |e: &String| e.strip_prefix("document ")?.split(' ').next()?.parse().ok();
        errors.iter().map(|e| id(e).unwrap_or_else(|| panic!("{e}"))).collect()
    };
    let hurt = dir.0.join("hurt");
    let mut seen = 0;
    for round in 0..60usize {
        let _ = fs::remove_dir_all(&hurt);
        copy(&whole, &hurt);
        let segments: Vec<PathBuf> = fs::read_dir(&hurt)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|path| path.join("docstore.bin").exists())
            .collect();
        let file = segments[round % segments.len()].join("docstore.bin");
        let mut bytes = fs::read(&file).unwrap();
        if bytes.is_empty() {
            continue;
        }
        let at = round * 7919 % bytes.len();
        for byte in bytes.iter_mut().skip(at).take(1 + round % 3 * 20) {
            *byte ^= 0x55;
        }
        fs::write(&file, bytes).unwrap();
        let (docs, errors) = read(&hurt);
        let mut ids = named(&errors);
        seen += ids.len();
        ids.extend(docs.iter().map(|doc| doc.id));
        ids.sort_unstable();
        assert_eq!(ids, want.iter().map(|doc| doc.id).collect::<Vec<_>>(), "{round}");
        // Two blocks can be hurt, with up to eight documents each.
        assert!(errors.len() <= 16, "{errors:?}");
    }
    assert!(seen > 100, "{seen}");
}

#[test]
fn a_damaged_file_costs_only_its_own_documents() {
    let dir = TempDir::new("files");
    let whole = dir.0.join("whole");
    drop(make(&whole));
    let (want, _) = read(&whole);
    let hurt = dir.0.join("hurt");
    let fresh = || {
        let _ = fs::remove_dir_all(&hurt);
        copy(&whole, &hurt);
    };
    let segments: Vec<String> = fs::read_dir(&whole)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| whole.join(name).join("docstore.bin").exists())
        .collect();
    let largest = segments
        .iter()
        .max_by_key(|name| fs::metadata(whole.join(name).join("docstore.bin")).unwrap().len())
        .unwrap();

    // Nothing that only a search needs has to be there, but whoever moves the index should know.
    fresh();
    for name in &segments {
        for file in ["dict.zst", "infix.zst", "postings.bin", "positions.bin", "roaring.bin"] {
            fs::remove_file(hurt.join(name).join(file)).unwrap();
        }
    }
    assert_eq!(read(&hurt), (want.clone(), vec![]));
    let lists = StoredDocs::open(&hurt).unwrap().damaged_lists().to_vec();
    assert_eq!(lists.len(), segments.len(), "{lists:?}");
    for name in &segments {
        let named = format!("damaged in {name}: ");
        assert!(lists.iter().any(|said| said.starts_with(&named)), "{lists:?}");
    }

    fresh();
    fs::write(hurt.join(largest).join("docids.bin"), "x").unwrap();
    let (docs, errors) = read(&hurt);
    assert!(!docs.is_empty() && docs.len() < want.len());
    assert!(errors.len() == 1 && errors[0].contains(largest.as_str()), "{errors:?}");

    // One change in the log, whose last byte is wrong.
    fresh();
    let wal = fs::read(hurt.join("l0.wal")).unwrap();
    let mut broken = wal.clone();
    let title = b"three 620";
    let at = wal.windows(title.len()).position(|part| part == title).unwrap();
    broken[at] ^= 1;
    fs::write(hurt.join("l0.wal"), broken).unwrap();
    let (docs, errors) = read(&hurt);
    let rest: Vec<DocInput> = want.iter().filter(|doc| doc.id != 620).cloned().collect();
    assert_eq!(docs, rest);
    assert!(errors.len() == 1 && errors[0].contains("of document 620,"), "{errors:?}");

    // A write that was stopped halfway was never there, but one that a program was told of was.
    fresh();
    let mut longer = wal;
    longer.extend_from_slice(&[200, 0, 0, 0, 1, 2, 3, 4, 1, b'{']);
    fs::write(hurt.join("l0.wal"), &longer).unwrap();
    assert_eq!(read(&hurt), (want.clone(), vec![]));
    longer.truncate(longer.len() - 60);
    fs::write(hurt.join("l0.wal"), &longer).unwrap();
    let (_, errors) = read(&hurt);
    assert_eq!(errors.len(), 1, "{errors:?}");
}

/// The checksums find what looks right: a letter in a text, an ID, a number in a list.
#[test]
fn one_wrong_byte_in_any_file_is_named_and_no_wrong_document_comes_out() {
    let dir = TempDir::new("bytes");
    let whole = dir.0.join("whole");
    drop(make(&whole));
    let (want, _) = read(&whole);
    let hurt = dir.0.join("hurt");
    copy(&whole, &hurt);
    let mut files = 0;
    for segment in fs::read_dir(&whole).unwrap().map(|e| e.unwrap().path()) {
        if !segment.is_dir() {
            continue;
        }
        for file in fs::read_dir(&segment).unwrap().map(|e| e.unwrap().path()) {
            let bytes = fs::read(&file).unwrap();
            let there = hurt.join(file.strip_prefix(&whole).unwrap());
            for part in 0..5 {
                if bytes.is_empty() {
                    continue;
                }
                let mut wrong = bytes.clone();
                wrong[(bytes.len() - 1) * part / 4] ^= 4;
                fs::write(&there, wrong).unwrap();
                let (docs, errors) = read(&hurt);
                let lists = StoredDocs::open(&hurt).unwrap().damaged_lists().to_vec();
                let what = format!("{part} of {}: {errors:?} {lists:?}", file.display());
                // Nothing is lost with a block whose documents were all deleted or written again.
                let is_deleted = file.ends_with("docstore.bin") && docs == want;
                assert!(!errors.is_empty() || !lists.is_empty() || is_deleted, "{what}");
                assert!(docs.iter().all(|doc| want.contains(doc)), "{what}");
                let name = file.file_name().unwrap().to_str().unwrap();
                if name == "docstore.dict" {
                    assert!(
                        errors.iter().all(|e| e.contains("docstore.dict is damaged")),
                        "{what}"
                    );
                }
                if !["docstore.bin", "docids.bin", "docstore.idx", "docstore.dict", "meta.json"]
                    .contains(&name)
                {
                    // Without its checksums, nobody knows whether a text is right.
                    let named = if name == "sums.bin" { &errors } else { &lists };
                    assert_eq!((docs.len(), errors.len() + lists.len()), (want.len(), 1), "{what}");
                    assert!(named.len() == 1 && named[0].contains(name), "{what}");
                }
            }
            fs::write(&there, bytes).unwrap();
            files += 1;
        }
    }
    assert!(files > 20, "{files}");
    assert_eq!(read(&hurt), (want, vec![]));
}

/// The log has one write of three documents, and nothing behind it.
#[test]
fn the_end_of_the_log_is_missed_when_it_is_damaged_or_gone() {
    let dir = TempDir::new("log");
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let doc = |id| DocInput { id, title: format!("title {id}"), ..DocInput::default() };
    eng.upsert(vec![doc(1), doc(2), doc(3)]).unwrap();
    drop(eng);
    let log = dir.0.join("l0.wal");
    let whole = fs::read(&log).unwrap();
    let place =
        |text: &str| whole.windows(text.len()).position(|part| part == text.as_bytes()).unwrap();

    let mut broken = whole.clone();
    broken[place("title 3")] ^= 1;
    fs::write(&log, broken).unwrap();
    let (docs, errors) = read(&dir.0);
    assert_eq!(docs, [doc(1), doc(2)]);
    assert!(errors.len() == 1 && errors[0].contains("of document 3,"), "{errors:?}");

    // Between two documents, and all of it. Nine bytes stand before each document.
    for (end, left) in [(place("{\"id\":3") - 9, vec![doc(1), doc(2)]), (0, vec![])] {
        fs::write(&log, &whole[..end]).unwrap();
        let (docs, errors) = read(&dir.0);
        assert_eq!(docs, left);
        assert!(errors.len() == 1 && errors[0].contains("the end of l0.wal"), "{errors:?}");
    }
}

/// How much of the log was there for others stands in `state.shm`. Without that, a broken end is a write that
/// was stopped, which is no loss, or damage, which is one.
#[test]
fn a_broken_end_of_the_log_is_named_when_nobody_knows_whether_it_is_a_loss() {
    let dir = TempDir::new("unsure");
    let index = dir.0.join("index");
    let eng = TalonEngine::create_empty(&index, IndexSchema::default()).unwrap();
    let doc = |id| DocInput { id, title: format!("title {id}"), ..DocInput::default() };
    eng.upsert(vec![doc(1)]).unwrap();
    eng.upsert(vec![doc(2), doc(3)]).unwrap();
    drop(eng);
    let whole = fs::read(index.join("l0.wal")).unwrap();
    let place =
        |text: &str| whole.windows(text.len()).position(|part| part == text.as_bytes()).unwrap();
    let changed = |at: usize, byte: u8| {
        let mut log = whole.clone();
        log[at] = byte;
        log
    };
    let third = place("{\"id\":3") - 9;
    let logs = [
        ("whole", whole.clone(), 3),
        ("a wrong letter", changed(place("title 3"), b'T'), 2),
        ("a wrong length", changed(third + 2, 9), 2),
        ("cut in a document", whole[..place("title 3")].to_vec(), 2),
        ("cut between the documents of a write", whole[..third].to_vec(), 2),
        (
            "a write that was stopped",
            [&whole[..], &[200, 0, 0, 0, 1, 2, 3, 4, 1, b'{']].concat(),
            3,
        ),
    ];
    let state = fs::read(index.join("state.shm")).unwrap();
    // Of a manifest that was put in place just before the program was stopped.
    let of_other_generation = [&state[..8], &99_u64.to_le_bytes(), &state[16..]].concat();
    for state in [None, Some(vec![]), Some(vec![0; 64]), Some(of_other_generation)] {
        // Every program that writes to an index makes one.
        let _ = fs::remove_file(index.join("l0.wal"));
        match &state {
            Some(state) => fs::write(index.join("state.shm"), state).unwrap(),
            None => drop(fs::remove_file(index.join("state.shm"))),
        }
        let (docs, errors) = read(&index);
        assert_eq!(docs, []);
        assert!(errors.len() == 1 && errors[0].contains("there is no l0.wal"), "{errors:?}");
        for (what, log, left) in &logs {
            let what = format!("{what}, state {:?}", state.as_ref().map(Vec::len));
            fs::write(index.join("l0.wal"), log).unwrap();
            let (docs, errors) = read(&index);
            assert_eq!(docs, (1..=*left).map(doc).collect::<Vec<_>>(), "{what}");
            if what.starts_with("whole") {
                assert_eq!(errors, [""; 0]);
                continue;
            }
            assert!(
                errors.len() == 1 && errors[0].contains("cannot be told"),
                "{what}: {errors:?}"
            );
        }
    }
}

/// The length of a change says where the next one begins.
#[test]
fn a_change_with_a_wrong_length_costs_only_itself() {
    let dir = TempDir::new("length");
    let eng = TalonEngine::create_empty(&dir.0, IndexSchema::default()).unwrap();
    let doc = |id| DocInput { id, title: format!("title {id}"), ..DocInput::default() };
    for id in 1..=5 {
        eng.upsert(vec![doc(id)]).unwrap();
    }
    eng.delete_live(1).unwrap();
    drop(eng);
    let log = dir.0.join("l0.wal");
    let mut bytes = fs::read(&log).unwrap();
    let second = 9 + u32::from_le_bytes(*bytes.first_chunk().unwrap()) as usize;
    bytes[second + 2] ^= 8;
    fs::write(&log, bytes).unwrap();
    let (docs, errors) = read(&dir.0);
    assert_eq!(docs, [doc(3), doc(4), doc(5)]);
    assert!(
        errors.len() == 1 && errors[0].contains("of document 2 is")
            || errors[0].contains("of document 2,"),
        "{errors:?}"
    );
}

/// The text of two fields is only known by what was sent for each.
#[test]
fn a_document_that_the_settings_cannot_give_is_written_and_named() {
    let dir = TempDir::new("contradicts");
    let schema = serde_json::json!({ "fields": { "name": "text", "notes": "text" } });
    let eng = TalonEngine::create_empty(&dir.0, serde_json::from_value(schema).unwrap()).unwrap();
    let doc = |id, body: &str| DocInput {
        id,
        body: body.into(),
        extra: r#"{"name":"Mug"}"#.into(),
        ..DocInput::default()
    };
    eng.upsert(vec![doc(1, "Mug"), doc(2, "Cup")]).unwrap();
    let (mut lines, mut errors) = (Vec::new(), Vec::new());
    let stored = StoredDocs::open(&dir.0).unwrap();
    let written = stored.write_jsonl(&mut lines, |e| errors.push(e.to_string())).unwrap();
    assert_eq!((written, lines.split(|&b| b == b'\n').count()), (2, 3));
    assert!(errors.len() == 1 && errors[0].starts_with("document 2 is written, but"), "{errors:?}");
}

/// The values to filter by come out as they were sent, from the log and from a segment, and also without the
/// file that a filter reads.
#[test]
fn own_fields_come_out_as_they_were_sent_and_do_not_need_their_file() {
    let dir = TempDir::new("own");
    let schema = serde_json::json!({ "fields": {
        "price": "number", "brand": "filter", "at": "date", "new": "filter"
    } });
    let schema: IndexSchema = serde_json::from_value(schema).unwrap();
    let (old, new) = (dir.0.join("old"), dir.0.join("new"));
    let eng = TalonEngine::create_empty(&old, schema.clone()).unwrap();
    let sent = [
        r#"{"id":1,"price":9223372036854775808,"at":"1704067199.999999999","brand":["b","A","b"]}"#,
        r#"{"id":2,"price":"9223372036854775808","at":1704067199.999,"new":"t"}"#,
        r#"{"id":3,"price":920525.4452405323,"at":1704067199999,"brand":" x "}"#,
        r#"{"id":4,"price":9007199254740992,"at":"2023-12-31T23:59:59.9999+02:00","new":false}"#,
        r#"{"id":5,"price":["12.50",-1e18,0.1],"at":"2024-02-01","brand":7}"#,
        r#"{"id":6,"price":1e19,"at":["2024-03-01",1704067200]}"#,
    ];
    let values = |lines: &[u8]| -> Vec<serde_json::Value> {
        let lines = lines.split(|&b| b == b'\n').filter(|line| !line.is_empty());
        let mut docs: Vec<serde_json::Value> =
            lines.map(|line| serde_json::from_slice(line).unwrap()).collect();
        docs.sort_by_key(|doc| doc["id"].as_u64());
        docs
    };
    let exported = |dir: &Path| {
        let (mut lines, stored) = (Vec::new(), StoredDocs::open(dir).unwrap());
        stored.write_jsonl(&mut lines, |e| panic!("{e}")).unwrap();
        assert_eq!(stored.problems(), [""; 0]);
        (lines, stored.damaged_lists().to_vec())
    };
    let right = values(sent.join("\n").as_bytes());
    eng.upsert(eng.mapper().parse_docs(sent.join("\n").as_bytes()).unwrap()).unwrap();
    assert_eq!(values(&exported(&old).0), right);
    eng.flush_l0(1).unwrap();
    drop(eng);
    let (lines, damaged) = exported(&old);
    assert_eq!((values(&lines), damaged), (right.clone(), vec![]));

    let file = fs::read_dir(&old).unwrap().map(|e| e.unwrap().path().join("fields.bin"));
    let file = file.into_iter().find(|file| file.exists()).unwrap();
    let mut broken = fs::read(&file).unwrap();
    *broken.last_mut().unwrap() ^= 1;
    fs::write(&file, broken).unwrap();
    for state in ["damaged", "gone"] {
        let (lines, damaged) = exported(&old);
        assert_eq!(values(&lines), right, "{state}");
        assert!(damaged.len() == 1 && damaged[0].contains("fields.bin;"), "{state}: {damaged:?}");
        let _ = fs::remove_file(&file);
    }

    // A new index has the same values to filter by.
    let eng = TalonEngine::create_empty(&new, schema).unwrap();
    eng.upsert(eng.mapper().parse_docs(&lines).unwrap()).unwrap();
    for (filter, ids) in [
        (serde_json::json!({ "price": 9_223_372_036_854_775_808_u64 }), vec![1, 2]),
        (serde_json::json!({ "at": "2023-12-31" }), vec![1, 2, 3, 4]),
        (serde_json::json!({ "brand": "A" }), vec![1]),
    ] {
        let filter = eng.mapper().read_filter(filter).unwrap();
        let docs = eng.get_docs(&[1, 2, 3, 4, 5, 6]).unwrap().into_iter().flatten();
        let found: Vec<u64> =
            docs.filter(|doc| filter.matches_doc(doc)).map(|doc| doc.id).collect();
        assert_eq!(found, ids);
    }
}

#[test]
fn says_when_it_cannot_read_an_index_at_all() {
    let dir = TempDir::new("none");
    let error = StoredDocs::open(&dir.0).unwrap_err().to_string();
    assert!(error.contains("there is no index in"), "{error}");
    drop(make(&dir.0));
    for entry in fs::read_dir(&dir.0).unwrap() {
        let meta = entry.unwrap().path().join("meta.json");
        if let Ok(text) = fs::read_to_string(&meta) {
            fs::write(&meta, text.replace("\"word_rules\": ", "\"word_rules\": 9")).unwrap();
        }
    }
    let error = StoredDocs::open(&dir.0).unwrap_err().to_string();
    assert!(error.contains("later version"), "{error}");
}

/// A Rust program can write the JSON of `extra` over several lines. A line of the file is still one document.
#[test]
fn values_with_line_breaks_between_them_stay_on_one_line() {
    let tmp = TempDir::new("line_breaks");
    let fields = r#"{"fields": {"id": "id", "title": "title", "brand": "filter", "more": "keep"}}"#;
    let schema: IndexSchema = serde_json::from_str(fields).unwrap();
    let path = tmp.0.join("index");
    let mut eng = TalonEngine::create_empty(&path, schema.clone()).unwrap();
    let doc = |(at, end): (usize, &str)| {
        let extra =
            format!("{{\"brand\":{end}[\"a\",{end}\"b\\n\"],\"more\":{{\"x\":{end}1{end}}}{end}}}");
        DocInput { id: at as u64 + 1, title: "mug".into(), extra, ..DocInput::default() }
    };
    eng.upsert(["\n", "\r\n", "\r"].into_iter().enumerate().map(doc).collect()).unwrap();
    // In memory, from the log, and in a segment.
    for stage in 0..3 {
        if stage == 1 {
            drop(eng);
            eng = TalonEngine::open(&path).unwrap();
        } else if stage == 2 {
            eng.flush_l0(1).unwrap();
        }
        let mut lines = Vec::new();
        let stored = StoredDocs::open(&path).unwrap();
        assert_eq!(stored.write_jsonl(&mut lines, |e| panic!("{e}")).unwrap(), 3);
        let lines = String::from_utf8(lines).unwrap();
        assert_eq!((lines.matches('\n').count(), lines.matches('\r').count()), (3, 0), "{lines}");
        let file = tmp.0.join("docs.jsonl");
        fs::write(&file, &lines).unwrap();
        let again = tmp.0.join(format!("again{stage}"));
        let built = TalonEngine::build_and_open_with_schema(&file, &again, schema.clone(), 1);
        let built = built.unwrap().0;
        for id in 1..4 {
            let doc = built.get_doc(id).unwrap().unwrap();
            let extra: serde_json::Value = serde_json::from_str(&doc.extra).unwrap();
            assert_eq!(extra, serde_json::json!({"brand": ["a", "b\n"], "more": {"x": 1}}));
        }
        let asked = serde_json::json!({ "query": "mug", "include_docs": true });
        let asked: talonsearch_core::SearchBody = serde_json::from_value(asked).unwrap();
        let request = asked.into_search_request(eng.mapper()).unwrap();
        let answer = eng.search(&request).unwrap();
        let mut out = Vec::new();
        talonsearch_core::write_answer(&mut out, &answer, eng.mapper());
        assert!(!out.iter().any(|b| matches!(b, b'\n' | b'\r')));
    }
}
