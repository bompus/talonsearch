//! Writes the answer of a search as JSON, the same bytes that serde writes but with less work for each: texts
//! are most of an answer, and few of their bytes need a look of their own.

use crate::doc::{DocInput, SearchHit, SearchResponse};
use crate::mapping::DocMapper;
use crate::query::push_number;
use serde::Serialize;

/// Appends `answer` with the field names of `mapper`, as [`crate::Mapped`] has them.
pub fn write_answer(out: &mut Vec<u8>, answer: &SearchResponse, mapper: &DocMapper) {
    // Without `..`, so that a new field cannot be forgotten here.
    let SearchResponse {
        hits,
        total_hits,
        facets,
        counts,
        profile,
        corrected,
        did_you_mean,
        no_hits,
    } = answer;
    out.reserve(128 + hits.iter().map(room).sum::<usize>());
    out.extend_from_slice(b"{\"hits\":[");
    for (i, hit) in hits.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_hit(out, hit, mapper);
    }
    write_number(out, "],\"total_hits\":", *total_hits);
    write_some(out, ",\"facets\":", facets.as_ref());
    write_some(out, ",\"counts\":", counts.as_ref());
    write_some(out, ",\"profile\":", profile.as_ref());
    write_some(out, ",\"corrected\":", Some(corrected).filter(|words| !words.is_empty()));
    write_some(out, ",\"did_you_mean\":", did_you_mean.as_ref());
    write_some(out, ",\"no_hits\":", no_hits.as_ref());
    out.push(b'}');
}

/// About how many bytes a hit takes, so that the answer rarely has to move.
fn room(hit: &SearchHit) -> usize {
    let len = |text: &Option<String>| text.as_ref().map_or(0, |text| text.len() + 24);
    let doc = hit.doc.as_ref().map_or(0, |d| {
        128 + d.category.len() + d.status.len() + d.title.len() + d.code.len() + d.body.len()
    });
    64 + len(&hit.index) + len(&hit.key) + len(&hit.snippet) + len(&hit.highlighted_title) + doc
}

fn write_hit(out: &mut Vec<u8>, hit: &SearchHit, mapper: &DocMapper) {
    let SearchHit { index, id, key, score, snippet, highlighted_title, sort, doc, explanation } =
        hit;
    out.push(b'{');
    if let Some(index) = index {
        write_text(out, "\"index\":", index);
        out.push(b',');
    }
    match key {
        // With names of its own, an index knows a document by the ID of the caller alone.
        Some(key) if !mapper.is_plain() => write_text(out, "\"id\":", key),
        _ => write_number(out, "\"id\":", *id),
    }
    if let Some(key) = key.as_ref().filter(|_| mapper.is_plain()) {
        write_text(out, ",\"key\":", key);
    }
    out.extend_from_slice(b",\"score\":");
    write_value(out, score);
    if let Some(snippet) = snippet {
        write_text(out, ",\"snippet\":", snippet);
    }
    if let Some(title) = highlighted_title {
        write_text(out, ",\"highlighted_title\":", title);
    }
    if let Some(doc) = doc {
        out.extend_from_slice(b",\"doc\":");
        if mapper.is_plain() {
            write_doc(out, doc);
        } else {
            write_value(out, &mapper.write_doc(doc));
        }
    }
    write_some(out, ",\"explanation\":", explanation.as_ref());
    write_some(out, ",\"sort\":", sort.as_ref());
    out.push(b'}');
}

fn write_doc(out: &mut Vec<u8>, doc: &DocInput) {
    // The last two are not for the caller.
    let DocInput { id, tenant_id, category, status, year, code, title, body, key: _, extra: _ } =
        doc;
    write_number(out, "{\"id\":", *id);
    write_number(out, ",\"tenant_id\":", u64::from(*tenant_id));
    write_text(out, ",\"category\":", category);
    write_text(out, ",\"status\":", status);
    write_number(out, ",\"year\":", u64::from(*year));
    write_text(out, ",\"code\":", code);
    write_text(out, ",\"title\":", title);
    write_text(out, ",\"body\":", body);
    out.push(b'}');
}

fn write_some(out: &mut Vec<u8>, name: &str, value: Option<&impl Serialize>) {
    if let Some(value) = value {
        out.extend_from_slice(name.as_bytes());
        write_value(out, value);
    }
}

fn write_value(out: &mut Vec<u8>, value: &impl Serialize) {
    // Writing to memory does not fail, and none of these values has a key that is no text.
    let _ = serde_json::to_writer(out, value);
}

fn write_number(out: &mut Vec<u8>, name: &str, number: u64) {
    out.extend_from_slice(name.as_bytes());
    push_number(out, number);
}

/// How many bytes `text` starts with that JSON has as they are.
#[inline]
fn plain_bytes(text: &[u8]) -> usize {
    const ONES: u64 = u64::MAX / 255;
    let (sixteens, _) = text.as_chunks::<16>();
    let is_plain = |some: &&[u8; 16]| {
        // Without a branch for each, so that the compiler takes all of them at once.
        let special = |b: u8| u8::from(b < b' ') | u8::from(b == b'"') | u8::from(b == b'\\');
        some.iter().fold(0, |any, &b| any | special(b)) == 0
    };
    let mut at = sixteens.iter().take_while(is_plain).count() * 16;
    while at < text.len() {
        let some = &text[at..text.len().min(at + 8)];
        let mut eight = [b' '; 8];
        eight[..some.len()].copy_from_slice(some);
        let eight = u64::from_le_bytes(eight);
        // The highest bit of each byte that is less than `n`. Only the first one is sure.
        let below = |x: u64, n: u8| x.wrapping_sub(ONES * u64::from(n)) & !x;
        let is = |b: u8| below(eight ^ (ONES * u64::from(b)), 1);
        let special = (below(eight, b' ') | is(b'"') | is(b'\\')) & (ONES * 0x80);
        if special != 0 {
            return at + special.trailing_zeros() as usize / 8;
        }
        at += some.len();
    }
    at
}

fn write_text(out: &mut Vec<u8>, name: &str, text: &str) {
    out.extend_from_slice(name.as_bytes());
    out.push(b'"');
    let mut rest = text.as_bytes();
    loop {
        let (plain, special) = rest.split_at(plain_bytes(rest));
        out.extend_from_slice(plain);
        let Some((&special, behind)) = special.split_first() else { break };
        let short = match special {
            b'"' | b'\\' => special,
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            0x08 => b'b',
            0x0c => b'f',
            _ => 0,
        };
        if short == 0 {
            let digit = |by: u8| b"0123456789abcdef"[usize::from(special >> by & 15)];
            out.extend_from_slice(&[b'\\', b'u', b'0', b'0', digit(4), digit(0)]);
        } else {
            out.extend_from_slice(&[b'\\', short]);
        }
        rest = behind;
    }
    out.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{Correction, FacetCounts, NoHits};
    use crate::mapping::Mapped;
    use serde_json::{from_value, json};
    use std::sync::Arc;

    /// Has the parts of an answer that `parts` has a bit for, with `text` wherever a text goes.
    fn answer(text: &str, parts: usize, hits: usize, score: f32) -> SearchResponse {
        let has = |n: usize| (parts >> n) & 1 == 1;
        let some = |n: usize| has(n).then(|| text.to_owned());
        let doc = DocInput {
            id: u64::MAX - parts as u64,
            tenant_id: u32::MAX,
            category: text.to_owned(),
            status: "active".to_owned(),
            year: 2024,
            code: text.to_owned(),
            title: text.to_owned(),
            body: text.repeat(3),
            key: text.to_owned(),
            extra: r#"{"color":"red"}"#.to_owned(),
        };
        let explanation = json!({"total_score": 1.5, "base_score": 0.1, "proximity_or_phrase_boost": 0.0,
            "matched_fields": [text], "terms": []});
        let profile = json!({"total_ms": 0.25, "prepare_ms": 0.0, "segments_ms": 0.0, "memory_ms": 0.0,
            "finish_ms": 0.0, "parallel": true, "memory_docs": 0, "segments": []});
        let counts = json!({"values": [{"value": text, "count": 2}, {"value": 0.1, "count": 1}], "lowest": -1.5e-9,
            "left_out": {"values": 1, "documents": 2}, "without_value": 3});
        let hit = SearchHit {
            index: some(0),
            id: parts as u64,
            key: some(1),
            score,
            snippet: some(2),
            highlighted_title: some(3),
            sort: has(12).then(|| vec![json!(text), json!(null), json!(0.1), json!(u64::MAX)]),
            doc: has(4).then_some(doc),
            explanation: has(5).then(|| from_value(explanation).unwrap()),
        };
        let correction = Correction { word: text.to_owned(), taken_for: text.to_owned() };
        SearchResponse {
            hits: vec![hit; hits],
            total_hits: parts as u64 * 1_000_000_007,
            facets: has(6).then(FacetCounts::default),
            counts: has(11).then(|| [(text.to_owned(), from_value(counts).unwrap())].into()),
            profile: has(7).then(|| from_value(profile).unwrap()),
            corrected: if has(8) { vec![correction] } else { Vec::new() },
            did_you_mean: some(9),
            no_hits: has(10).then(|| {
                Box::new(NoHits {
                    reason: text.to_owned(),
                    documents: 3,
                    words: Vec::new(),
                    without_excluded: None,
                    fields: vec![text.to_owned()],
                    not_searched: Vec::new(),
                })
            }),
        }
    }

    #[test]
    fn an_answer_is_written_as_serde_writes_it() {
        const PARTS: usize = 1 << 13;
        let mappers = [
            "{}",
            r#"{"id_type":"string"}"#,
            r#"{"fields":{"status":"state"},"unknown_fields":"store"}"#,
            r#"{"id_type":"string","fields":{"id":"sku","status":"state"}}"#,
            r#"{"filters":{"color":"text"}}"#,
        ]
        .map(|schema| Arc::new(DocMapper::new(&serde_json::from_str(schema).unwrap())));
        let both = |inner: SearchResponse| {
            mappers.each_ref().map(|mapper| {
                let mut ours = Vec::new();
                write_answer(&mut ours, &inner, mapper);
                let ours = String::from_utf8(ours).unwrap();
                let mapped = Mapped { mapper: Arc::clone(mapper), inner: inner.clone() };
                assert_eq!(ours, serde_json::to_string(&mapped).unwrap());
                ours
            })
        };
        for parts in 0..PARTS {
            for hits in 0..3 {
                both(answer("a \"b\"", parts, hits, 0.5));
            }
        }

        let every: String = (0..=0x2ff).filter_map(char::from_u32).collect();
        let plain = "Paid leave is granted after twelve months, and é is one letter. ".repeat(3);
        // A sign that needs a look of its own at every place of sixteen, and two beside each other.
        let mut texts: Vec<String> =
            (0..40).map(|n| format!("{}\"{plain}\n\n", "x".repeat(n))).collect();
        texts.extend([String::new(), every, plain, "\u{0}".to_owned()]);
        for (i, text) in texts.iter().enumerate() {
            let score = [0.0, 1.0, 1.5e-9, 3.4e38, f32::NAN, 7.123_456][i % 6];
            both(answer(text, PARTS - 1, 1, score));
        }
    }
}
