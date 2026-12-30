//! Most requests are read in a way that is short and refuses what needs a closer look. The other way reads
//! everything as JSON first and says what is wrong. Both get the same odd inputs here and must agree.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::PathBuf;
use std::sync::Arc;
use talonsearch_core::{
    read_json, write_answer, DocInput, DocMapper, IndexSchema, Mapped, SearchBody, StoredDocs,
    TalonEngine,
};

struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_889);
        (self.0 >> 33) as usize % n
    }

    /// Once in `n` times.
    fn once_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn of<'a, T: ?Sized>(&mut self, all: &[&'a T]) -> &'a T {
        all[self.below(all.len())]
    }
}

const ODD: &[&str] = &[
    "null",
    "\"\"",
    "\" \"",
    "\"mug\"",
    "\" tea  pot \"",
    "\"a\\u0000b\"",
    "\"a\u{0}b\"",
    "\"\\ud83d\\ude00\"",
    "\"\\ud800\"",
    "\"two\\nlines\"",
    "\"two\nlines\"",
    "\"Größe 茶\"",
    "\"<b>mug</b> &amp; tea\"",
    "true",
    "false",
    "0",
    "-0",
    "-0.0",
    "7",
    "007",
    "+7",
    "7.",
    "1.0",
    "1e2",
    "1E400",
    "2.50",
    "0.1234567890123456789",
    "4294967295",
    "4294967296",
    "9007199254740991",
    "9007199254740993",
    "18446744073709551615",
    "18446744073709551616",
    "-1",
    "920525.4452405323",
    "1.5e18",
    "[]",
    "[null]",
    "[[]]",
    "[\"a\",\"b\"]",
    "[\"a\", [\"b\"]]",
    "[1,2.5]",
    "{}",
    "{\"a\":{\"b\":[]}}",
    "{\"a\":1,\"a\":2}",
    "{\"a\":1,\"\\u0061\":2}",
    "\"2026-01-01\"",
    "\"2026-13-01\"",
    "\"2026\"",
    "1700000000",
    "\"7\"",
    "\"007\"",
    "\"1.5\"",
    "\"9007199254740993\"",
    "'x'",
    "nul",
    "",
    "NaN",
    "{\"min\":1}",
    "{\"min\":null}",
    "{\"not\":7}",
    "{\"all\":[\"a\"]}",
];

const TEXTS: &[&str] = &[
    "\"mug\"",
    "\"Tea pot\"",
    "\"a \\\"b\\\" \\\\ c\"",
    "\"é\\u00e9\"",
    "\"\"",
    "null",
    "\"<p>a</p>b\"",
];
const GAPS: &[&str] = &["", "", "", " ", "\t", "\r", "  "];

fn schema_of(fields: &Value) -> IndexSchema {
    let is_plain = *fields == lists()[0];
    serde_json::from_value(if is_plain { json!({}) } else { json!({ "fields": fields }) }).unwrap()
}

fn lists() -> Vec<Value> {
    vec![
        // What an index without settings has.
        json!({ "id": "id", "title": "title", "body": "text" }),
        json!({ "id": "id", "shop": "customer", "name": "title", "more": "text", "page": "html", "kind": "filter",
            "both": "text filter", "price": "number", "at": "date", "kept": "keep" }),
        json!({ "sku": "text_id code", "name": "title", "more": "text", "again": "text", "price": "number" }),
        json!({ "id": "id code", "page": "html", "size": "code number", "at": "text date", "shop": "customer" }),
        json!({ "nr": "id", "id": "keep", "name": "title filter", "kept": "keep", "shop": "customer" }),
        json!({ "name": "title", "more": "text" }),
        // More than fit into the numbers that note which were there.
        (0..150).map(|at| (format!("f{at}"), LONG[at % LONG.len()])).collect(),
    ]
}

const LONG: &[&str] =
    &["keep", "filter", "number", "text", "date", "filter", "code", "keep", "number", "keep"];

/// How much more a document of this list is than one of a short list. There are as many fewer of them, and as many
/// fewer odd values in each field, so that some are right.
fn length(fields: &Value) -> usize {
    1 + fields.as_object().unwrap().len() / 20
}

/// A value that the field takes, for the most part.
fn value(dice: &mut Dice, is: &str, odd: usize) -> String {
    if dice.once_in(odd) {
        return dice.of(ODD).to_owned();
    }
    match is.split(' ').next_back().unwrap() {
        "id" => (dice.below(40) + 1).to_string(),
        "text_id" => format!("\"s-{}\"", dice.below(40)),
        "customer" => dice.of(&["1", "2", "\"3\"", "4294967295"]).to_owned(),
        "filter" => {
            dice.of(&["\"b\"", "[\"c\",\"a\"]", "7", "true", "\"Ä \\\"q\\\"\"", "null"]).to_owned()
        }
        "number" => {
            dice.of(&["5", "\"2.50\"", "-1.5", "[3, 123456789.25]", "1.5e18", "null"]).to_owned()
        }
        "date" => dice.of(&["\"2026-01-01\"", "1700000000", "1704067199.999", "\"\""]).to_owned(),
        "keep" => {
            dice.of(&["{\"a\":[1,{\"b\":null}]}", "\"},{\"", "[]", "1.0", "\"x\""]).to_owned()
        }
        "code" if is.starts_with("id") => (dice.below(40) + 1).to_string(),
        "code" if is.starts_with("text_id") => format!("\"s-{}\"", dice.below(40)),
        _ => dice.of(TEXTS).to_owned(),
    }
}

fn document(dice: &mut Dice, fields: &Value, odd: usize) -> String {
    let mut names: Vec<(&str, &str)> = fields
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, is)| (name.as_str(), is.as_str().unwrap()))
        .collect();
    if !names.iter().any(|(_, is)| is.contains("id")) {
        names.push(("id", "id"));
    }
    for at in (1..names.len()).rev() {
        names.swap(at, dice.below(at + 1));
    }
    let mut out = String::from("{");
    let gap = |out: &mut String, dice: &mut Dice| out.push_str(dice.of(GAPS));
    for (name, is) in names {
        let is_needed = is.contains("id") || is == "customer";
        if !dice.once_in(if is_needed { 4 * odd } else { 3 }) {
            for _ in 0..if dice.once_in(4 * odd) { 2 } else { 1 } {
                if out.len() > 1 {
                    out.push(',');
                }
                gap(&mut out, dice);
                let name = match dice.below(4 * odd) {
                    0 => format!("{name}x"),
                    1 => String::new(),
                    2..5 => format!("\\u{:04x}{}", name.as_bytes()[0], &name[1..]),
                    _ => name.to_owned(),
                };
                write!(out, "\"{name}\"").unwrap();
                gap(&mut out, dice);
                out.push(':');
                gap(&mut out, dice);
                out.push_str(&value(dice, is, odd));
                gap(&mut out, dice);
            }
        }
    }
    out.push('}');
    if dice.once_in(4 * odd) {
        let mut at = dice.below(out.len());
        while !out.is_char_boundary(at) {
            at -= 1;
        }
        match dice.below(3) {
            0 => out.truncate(at),
            1 => out.insert_str(at, dice.of(&[",", "}", "{", "[", "\"", " x"])),
            _ => out.push_str(dice.of(&[",", "}", " x", "{}"])),
        }
    }
    out
}

fn line(dice: &mut Dice, fields: &Value, odd: usize) -> String {
    let doc = |dice: &mut Dice| document(dice, fields, odd);
    match dice.below(4 * odd) {
        0 => dice.of(ODD).to_owned(),
        1 => format!("[[{}]]", doc(dice)),
        2 => format!("[{},[{}]]", doc(dice), doc(dice)),
        3 => format!("[{},]", doc(dice)),
        4..9 => String::new(),
        n if n % 4 == 0 => {
            let docs: Vec<_> = (0..dice.below(4)).map(|_| doc(dice)).collect();
            format!("{}[{}]{}", dice.of(GAPS), docs.join(" ,"), dice.of(GAPS))
        }
        _ => format!("{}{}{}", dice.of(GAPS), doc(dice), dice.of(GAPS)),
    }
}

/// The documents of a text by the long way.
fn as_values(mapper: &DocMapper, text: &str) -> Result<Vec<DocInput>, String> {
    let value =
        read_json(text.trim().as_bytes()).map_err(|e| format!("invalid JSON document: {e}"))?;
    mapper.docs_from_value(value)
}

const NO_OBJECT: &str = ": expected an object, got ";

/// The long way does not say whether a text was a list, or which of its documents was the only one.
fn same_error(a: &str, b: &str) -> bool {
    let bare = |why: &str| {
        why.replacen("invalid JSON array: ", "invalid JSON document: ", 1).replacen(
            "document 1",
            "document",
            1,
        )
    };
    // Of a list with several wrong documents, one looks for those that are no object first.
    bare(a) == bare(b)
        || a.contains(NO_OBJECT) && b.contains("document ")
        || b.contains(NO_OBJECT) && a.contains("document ")
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("talon_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn documents_are_the_same_read_as_text_and_as_values() {
    let mut dice = Dice(3);
    let (mut right, mut wrong) = (0, 0);
    for fields in lists() {
        let schema = schema_of(&fields);
        let mapper = DocMapper::new(&schema);
        for round in 0..6_000 / length(&fields) {
            let text = line(&mut dice, &fields, [2, 8, 40][round % 3] * length(&fields));
            for mapper in [&mapper, &**mapper.for_javascript()] {
                let (short, long) = (mapper.parse_docs(text.as_bytes()), as_values(mapper, &text));
                match (&short, &long) {
                    (Ok(short), Ok(long)) => assert_eq!(short, long, "{text}"),
                    // Nothing at all is no document in one, and no JSON in the other.
                    _ if text.trim().is_empty() => {}
                    (Err(short), Err(long)) => {
                        assert!(same_error(short, long), "{text}\n{short}\n{long}");
                    }
                    _ => panic!("{fields}\n{text}\n{short:?}\n{long:?}"),
                }
                *(if long.is_ok() { &mut right } else { &mut wrong }) += 1;
            }
        }
    }
    assert!(right > 10_000 && wrong > 10_000, "{right} {wrong}");
}

/// A large list is cut into pieces for several threads, which can also happen inside a text.
#[test]
fn a_large_list_is_the_same_read_in_pieces() {
    let mut dice = Dice(9);
    let (mut right, mut wrong) = (0, 0);
    for fields in lists() {
        let mapper = DocMapper::new(&schema_of(&fields));
        for round in 0..24 / length(&fields) {
            let mut docs = Vec::new();
            while docs.len() < 1_300 {
                let doc = document(&mut dice, &fields, 60 * length(&fields));
                if as_values(&mapper, &doc).is_ok() {
                    docs.push(doc);
                }
            }
            if round % 2 == 0 {
                docs[dice.below(1_300)] = dice.of(ODD).to_owned();
            } else if round % 3 == 0 {
                docs[dice.below(1_300)] = document(&mut dice, &fields, 2);
            }
            let text = format!("[{}]", docs.join(","));
            assert!(text.len() > 40_000, "{}", text.len());
            match (mapper.parse_docs(text.as_bytes()), as_values(&mapper, &text)) {
                (Ok(short), Ok(long)) => {
                    assert!(short == long, "{fields}");
                    right += 1;
                }
                (Err(short), Err(long)) => {
                    assert!(same_error(&short, &long), "{short}\n{long}");
                    wrong += 1;
                }
                (short, long) => {
                    panic!("{fields}\n{:?}\n{:?}", short.map(|_| ()), long.map(|_| ()))
                }
            }
        }
    }
    assert!(right > 40 && wrong > 40, "{right} {wrong}");
}

#[test]
fn a_file_becomes_the_index_that_its_lines_say() {
    let dir = folder("both_ways");
    let path = dir.join("in.jsonl");
    let mut dice = Dice(5);
    let (mut right, mut wrong) = (0, 0);
    // An index without settings takes one document on a line, and nothing else.
    for fields in lists().into_iter().skip(1) {
        let schema = schema_of(&fields);
        let mapper = DocMapper::new(&schema);
        for round in 0..60 / length(&fields) {
            let (count, odd) = [(3, 4), (40, 20), (400, 100)][round % 3];
            let mut lines: Vec<String> =
                (0..count).map(|_| line(&mut dice, &fields, odd * length(&fields))).collect();
            if round % 2 == 0 {
                lines.retain(|line| line.trim().is_empty() || as_values(&mapper, line).is_ok());
            }
            // A line feed inside a text ends the line.
            let text = lines.join("\n");
            let mut last = BTreeMap::new();
            let mut first_error = None;
            for (at, line) in
                text.split('\n').enumerate().filter(|(_, line)| !line.trim().is_empty())
            {
                match as_values(&mapper, line) {
                    Ok(docs) => last.extend(docs.into_iter().map(|doc| (doc.id, doc))),
                    Err(why) => {
                        first_error = Some((at + 1, why));
                        break;
                    }
                }
            }
            std::fs::write(&path, &text).unwrap();
            let index = dir.join(format!("index_{round}"));
            let _ = std::fs::remove_dir_all(&index);
            let built = TalonEngine::build_and_open_with_schema(&path, &index, schema.clone(), 3);
            match (built, first_error) {
                (Ok((engine, meta)), None) => {
                    assert_eq!(meta.doc_count as usize, last.len());
                    for mut wanted in last.into_values() {
                        if !wanted.key.is_empty() {
                            wanted.id = engine.mapper().parse_id(&json!(wanted.key)).unwrap().0;
                        }
                        let found = engine.get_doc(wanted.id).unwrap();
                        assert_eq!(found, Some(wanted), "{fields}");
                    }
                    right += 1;
                }
                (Err(got), Some((number, why))) => {
                    let got = got.to_string();
                    let said = got.strip_prefix(&format!("line {number}: "));
                    assert!(
                        said.is_some_and(|said| same_error(said, &why)),
                        "{got}\nline {number}: {why}"
                    );
                    wrong += 1;
                }
                (built, first_error) => {
                    panic!("{fields}\n{text}\n{:?}\n{first_error:?}", built.map(|(_, meta)| meta));
                }
            }
        }
    }
    assert!(right > 100 && wrong > 50, "{right} {wrong}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Every value comes back as it was sent, wherever its document is, and whether the document is read as a whole,
/// written with a hit or written with all others.
#[test]
fn documents_come_back_as_they_were_sent() {
    let dir = folder("sent_ways");
    let mut dice = Dice(13);
    for (at, fields) in lists().into_iter().enumerate().skip(1) {
        let engine =
            TalonEngine::create_empty(&dir.join(at.to_string()), schema_of(&fields)).unwrap();
        let mapper = engine.mapper();
        let id = mapper.id_name().to_owned();
        let mut sent = BTreeMap::new();
        for round in 0..6 {
            let mut docs = Vec::new();
            while docs.len() < 200 {
                let text = document(&mut dice, &fields, 6 * length(&fields));
                if let Ok(read) = as_values(mapper, &text) {
                    sent.insert(read[0].id, read_json(text.as_bytes()).unwrap());
                    docs.push(text);
                }
            }
            engine.upsert(mapper.parse_docs(docs.join("\n").as_bytes()).unwrap()).unwrap();
            match round {
                0 | 1 => assert!(engine.l0_len() > 0),
                4 => engine.compact(2).map(drop).unwrap(),
                _ => engine.flush_l0(1).map(drop).unwrap(),
            }
            let check = |what: &str, found: Vec<Value>| {
                assert_eq!(found.len(), sent.len(), "{what}");
                for got in found {
                    let (key, _) = mapper.parse_id(&got[&id]).unwrap();
                    let mut wanted = sent[&key].clone();
                    // An ID is a text or a whole number, as its word says and however it was sent.
                    if wanted[&id].is_number() || got[&id].is_number() {
                        let text = wanted[&id].to_string();
                        let text = text.trim_matches(|c| "\" ".contains(c));
                        let number =
                            text.parse().ok().or_else(|| text.parse().ok().map(|n: f64| n as u64));
                        wanted[&id] = match number {
                            Some(number) if got[&id].is_number() => number.into(),
                            _ => text.into(),
                        };
                    }
                    assert_eq!(got.to_string(), sorted(&wanted).to_string(), "{what}, {fields}");
                }
            };
            let read = |text: &[u8]| -> Value { serde_json::from_slice(text).unwrap() };
            let ids: Vec<u64> = sent.keys().copied().collect();
            let docs = engine.get_docs(&ids).unwrap().into_iter().flatten();
            let docs = docs.map(|doc| Mapped { mapper: Arc::clone(mapper), inner: doc });
            check("read", docs.map(|doc| serde_json::to_value(doc).unwrap()).collect());
            let all = r#"{"q":"*","limit":1000,"include_docs":true}"#;
            let all: SearchBody = serde_json::from_str(all).unwrap();
            let found = engine.search(&all.into_search_request(mapper).unwrap()).unwrap();
            let mut answer = Vec::new();
            write_answer(&mut answer, &found, mapper);
            let hits = read(&answer)["hits"].as_array().unwrap().clone();
            check("with a hit", hits.into_iter().map(|mut hit| hit["doc"].take()).collect());
            if engine.l0_len() == 0 {
                let mut lines = Vec::new();
                let stored = StoredDocs::open(&dir.join(at.to_string())).unwrap();
                stored.write_jsonl(&mut lines, |e| panic!("{e}\n{sent:#?}")).unwrap();
                let lines = lines.split(|&b| b == b'\n').filter(|line| !line.is_empty());
                check("with all others", lines.map(read).collect());
            }
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With its fields in the order of `serde_json`.
fn sorted(value: &Value) -> Value {
    let fields: BTreeMap<_, _> = value.as_object().unwrap().iter().collect();
    json!(fields)
}

/// What stands beside `filter` in a search, as text and as a value.
#[test]
fn a_filter_is_the_same_read_as_text_and_as_a_value() {
    let mut dice = Dice(7);
    let (mut right, mut wrong) = (0, 0);
    for fields in lists() {
        let schema = schema_of(&fields);
        let mapper = DocMapper::new(&schema);
        let names: Vec<&str> = fields.as_object().unwrap().keys().map(String::as_str).collect();
        for _ in 0..12_000 / length(&fields) {
            let mut filter = String::from("{");
            for at in 0..dice.below(4) {
                let name = if dice.once_in(20) { "nothing" } else { dice.of(&names) };
                let value = match dice.below(3) {
                    0 => value(&mut dice, fields[name].as_str().unwrap_or("filter"), 9),
                    1 => dice.of(ODD).to_owned(),
                    _ => {
                        let mut part = || {
                            let key =
                                dice.of(&["min", "max", "not", "all", "over", "under", "min", "x"]);
                            let gap = dice.of(GAPS);
                            let value = if dice.once_in(4) {
                                dice.of(ODD)
                            } else {
                                dice.of(&["1", "\"b\"", "\"2026\"", "[\"b\"]"])
                            };
                            format!("\"{key}\":{gap}{value}")
                        };
                        let parts = [part(), part()];
                        format!(
                            "{{{}}}",
                            if dice.once_in(2) { parts.join(",") } else { parts[0].clone() }
                        )
                    }
                };
                let comma = if at > 0 { "," } else { "" };
                write!(filter, "{comma}{}\"{name}\":{value}", dice.of(GAPS)).unwrap();
            }
            filter.push('}');
            if dice.once_in(30) {
                filter = dice.of(ODD).to_owned();
            }
            let text = format!("{{\"q\":\"mug\",\"filter\":{filter}}}");
            for mapper in [&mapper, &**mapper.for_javascript()] {
                let read = |body: serde_json::Result<SearchBody>| {
                    let body = body.map_err(|e| {
                        // Only a text has a place.
                        let why = e.to_string();
                        why.split(" at line ").next().unwrap().to_owned()
                    })?;
                    body.into_search_request(mapper).map(|request| request.filter)
                };
                let short = read(serde_json::from_slice(text.as_bytes()));
                let long = read(read_json(text.as_bytes()).and_then(serde_json::from_value));
                assert_eq!(short, long, "{fields}\n{text}");
                *(if long.is_ok() { &mut right } else { &mut wrong }) += 1;
            }
        }
    }
    assert!(right > 10_000 && wrong > 10_000, "{right} {wrong}");
}

/// Also when there are so many that the place of each is not kept until the end.
#[test]
fn of_many_documents_with_the_same_id_the_last_one_counts() {
    const LINES: u64 = 200_000;
    let dir = folder("same_id");
    let path = dir.join("in.jsonl");
    let index = dir.join("index");
    for (fields, ids) in [
        (json!(null), 1000),
        (json!({ "title": "title", "price": "number" }), 1),
        (json!({ "title": "title", "price": "number" }), 1000),
        (json!({ "title": "title", "price": "number" }), LINES / 2),
    ] {
        let id_of = |line: u64| line * 7919 % ids;
        let write = |wrong: Option<u64>| {
            let line = |line: u64| {
                let price = if wrong == Some(line) { ",\"price\":\"x\"" } else { "" };
                format!("{{\"id\":{},\"title\":\"t{line}\"{price}}}\n", id_of(line))
            };
            std::fs::write(&path, (0..LINES).map(line).collect::<String>()).unwrap();
            let _ = std::fs::remove_dir_all(&index);
            TalonEngine::build_and_open_with_schema(&path, &index, schema_of(&fields), 3)
        };
        let (engine, meta) = write(None).unwrap();
        assert_eq!(u64::from(meta.doc_count), ids);
        for line in LINES - ids..LINES {
            assert_eq!(engine.get_doc(id_of(line)).unwrap().unwrap().title, format!("t{line}"));
        }
        drop(engine);
        // One that is replaced has to be right too.
        for wrong in [4, LINES / 2, LINES - ids - 1] {
            let error = write(Some(wrong)).err().unwrap().to_string();
            assert!(fields.is_null() || error.contains(&format!("line {}", wrong + 1)), "{error}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
