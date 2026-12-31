//! Writes the answer of a search as JSON, the same bytes that serde writes but with less work for each: texts
//! are most of an answer, and few of their bytes need a look of their own.

use crate::doc::{DocInput, HitGroup, SearchHit, SearchResponse};
use crate::json::on_one_line;
use crate::mapping::{DocMapper, Sent};
use crate::query::push_number;
use serde::Serialize;

/// Appends `answer` with the field names of `mapper`, as [`crate::Mapped`] has them.
pub fn write_answer(out: &mut Vec<u8>, answer: &SearchResponse, mapper: &DocMapper) {
    if answer.groups.is_some() {
        write_grouped_answer(out, answer, mapper);
        return;
    }
    out.reserve(128 + answer.hits.iter().map(room).sum::<usize>());
    out.extend_from_slice(b"{\"hits\":[");
    for (i, hit) in answer.hits.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_hit(out, hit, mapper, answer.include_private);
    }
    write_tail(out, answer);
}

#[cold]
#[inline(never)]
fn write_grouped_answer(out: &mut Vec<u8>, answer: &SearchResponse, mapper: &DocMapper) {
    let groups = answer.groups.as_deref().map_or(&[][..], Vec::as_slice);
    out.reserve(128 + answer.hits.iter().map(room).sum::<usize>() + groups_room(groups));
    out.extend_from_slice(b"{\"hits\":[");
    write_grouped_hits(out, &answer.hits, groups, mapper, answer.include_private);
    write_tail(out, answer);
}

#[inline]
fn write_tail(out: &mut Vec<u8>, answer: &SearchResponse) {
    let SearchResponse {
        hits: _,
        total_hits,
        facets: _,
        counts,
        next,
        profile,
        similar_words,
        did_you_mean,
        no_hits,
        include_private: _,
        groups: _,
    } = answer;
    write_number(out, "],\"total_hits\":", *total_hits);
    write_some(out, ",\"facets\":", counts.as_ref());
    write_some(out, ",\"next\":", next.as_ref());
    write_some(out, ",\"profile\":", profile.as_ref());
    write_some(out, ",\"similar_words\":", Some(similar_words).filter(|words| !words.is_empty()));
    write_some(out, ",\"did_you_mean\":", did_you_mean.as_ref());
    write_some(out, ",\"no_hits\":", no_hits.as_ref());
    out.push(b'}');
}

/// About how many bytes a hit takes, so that the answer rarely has to move.
#[inline]
fn room(hit: &SearchHit) -> usize {
    let len = |text: &Option<String>| text.as_ref().map_or(0, |text| text.len() + 24);
    let doc = hit.doc.as_ref().map_or(0, |d| {
        128 + d.title.len() + d.heading.len() + d.code.len() + d.body.len() + d.extra.len()
    });
    64 + len(&hit.index) + len(&hit.key) + len(&hit.snippet) + len(&hit.highlighted_title) + doc
}

#[cold]
#[inline(never)]
fn groups_room(groups: &[HitGroup]) -> usize {
    groups.iter().map(|g| 24 + g.group_hits.iter().map(room).sum::<usize>()).sum()
}

#[cold]
#[inline(never)]
fn write_grouped_hits(
    out: &mut Vec<u8>,
    hits: &[SearchHit],
    groups: &[HitGroup],
    mapper: &DocMapper,
    include_private: bool,
) {
    for (i, hit) in hits.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_hit_body(out, hit, mapper, include_private);
        if let Some(group) = groups.get(i) {
            if !group.group_hits.is_empty() {
                out.extend_from_slice(b",\"group_hits\":[");
                for (j, sub) in group.group_hits.iter().enumerate() {
                    if j > 0 {
                        out.push(b',');
                    }
                    write_hit_body(out, sub, mapper, include_private);
                    out.push(b'}');
                }
                out.push(b']');
            }
            write_number(out, ",\"group_total\":", group.group_total);
        }
        out.push(b'}');
    }
}

#[expect(clippy::inline_always, reason = "keeps write_answer hit loop free of out-of-line calls")]
#[inline(always)]
fn write_hit(out: &mut Vec<u8>, hit: &SearchHit, mapper: &DocMapper, include_private: bool) {
    write_hit_body(out, hit, mapper, include_private);
    out.push(b'}');
}

#[expect(clippy::inline_always, reason = "keeps write_answer hit loop free of out-of-line calls")]
#[inline(always)]
fn write_hit_body(out: &mut Vec<u8>, hit: &SearchHit, mapper: &DocMapper, include_private: bool) {
    let SearchHit { index, id, key, score, snippet, highlighted_title, doc, explanation } = hit;
    out.push(b'{');
    if let Some(index) = index {
        write_text(out, "\"index\":", index);
        out.push(b',');
    }
    match key {
        Some(key) => write_text(out, "\"id\":", key),
        None => write_number(out, "\"id\":", *id),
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
        write_doc(out, doc, mapper, include_private);
    }
    write_some(out, ",\"explanation\":", explanation.as_ref());
}

/// Apart from `write_hit`, as most hits have no document.
#[inline(never)]
fn write_doc(out: &mut Vec<u8>, doc: &DocInput, mapper: &DocMapper, include_private: bool) {
    let start = out.len();
    mapper.each_sent_for(doc, include_private, |_, name, sent| match sent {
        Sent::Number(number) => write_number(out, name, number),
        Sent::Text(text) => write_text(out, name, text),
        Sent::Other { named: Some(named), .. } => {
            out.push(b',');
            out.extend_from_slice(named.as_bytes());
        }
        Sent::Other { json, named: None } => {
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(on_one_line(json).as_bytes());
        }
    });
    // Each name has a comma before it.
    if let Some(first) = out.get_mut(start) {
        *first = b'{';
    } else {
        out.push(b'{');
    }
    out.push(b'}');
}

#[expect(
    clippy::inline_always,
    reason = "keeps None check inline so write_answer makes no call when optional fields are absent"
)]
#[inline(always)]
fn write_some(out: &mut Vec<u8>, name: &str, value: Option<&impl Serialize>) {
    if let Some(value) = value {
        write_named_value(out, name, value);
    }
}

#[cold]
#[inline(never)]
fn write_named_value(out: &mut Vec<u8>, name: &str, value: &impl Serialize) {
    out.extend_from_slice(name.as_bytes());
    write_value(out, value);
}

fn write_value(out: &mut Vec<u8>, value: &impl Serialize) {
    // Writing to memory does not fail, and none of these values has a key that is no text.
    let _ = serde_json::to_writer(out, value);
}

fn write_number(out: &mut Vec<u8>, name: &str, number: u64) {
    out.extend_from_slice(name.as_bytes());
    push_number(out, number);
}

// The compiler works on all bytes of these at once.
type Sixteen = [u8; 16];

/// Below 0x21 for a quote and for what is below a space, and for no other byte.
#[inline]
fn near_quote(some: &Sixteen) -> Sixteen {
    some.map(|b| b ^ 2)
}

/// 0 for a backslash alone.
#[inline]
fn near_slash(some: &Sixteen) -> Sixteen {
    some.map(|b| b ^ b'\\')
}

#[inline]
fn least(mut a: Sixteen, b: Sixteen) -> Sixteen {
    for (a, b) in a.iter_mut().zip(b) {
        *a = b.min(*a);
    }
    a
}

#[inline]
fn are_plain(quotes: &Sixteen, slashes: &Sixteen) -> bool {
    let special = |any, (&a, &b): (&u8, &u8)| any | u8::from(a < 0x21) | u8::from(b == 0);
    quotes.iter().zip(slashes).fold(0, special) == 0
}

/// How many bytes `text` starts with that JSON has as they are.
#[inline]
pub(crate) fn plain_bytes(text: &[u8]) -> usize {
    // Most names and values are short.
    if let Some(&[first, second]) = text.as_chunks::<8>().0.first_chunk() {
        let found = first_special(first).or_else(|| Some(8 + first_special(second)?));
        if let Some(at) = found {
            return at;
        }
    }
    let (sixteens, tail) = text.as_chunks::<16>();
    let (fours, _) = sixteens.as_chunks::<4>();
    let of_four = |[a, b, c, d]: &&[Sixteen; 4]| {
        let quotes =
            least(least(near_quote(a), near_quote(b)), least(near_quote(c), near_quote(d)));
        let slashes =
            least(least(near_slash(a), near_slash(b)), least(near_slash(c), near_slash(d)));
        are_plain(&quotes, &slashes)
    };
    let of_one = |some: &&Sixteen| are_plain(&near_quote(some), &near_slash(some));
    let plain = fours.iter().take_while(of_four).count() * 4;
    let plain = plain + sixteens[plain..].iter().take_while(of_one).count();
    let (at, rest) = (plain * 16, sixteens.get(plain).map_or(tail, |some| some));
    let len = rest.len();
    // The first bytes and the last ones, which can be partly the same.
    if let (Some(first), Some(last)) = (rest.first_chunk::<8>(), rest.last_chunk::<8>()) {
        let first = first_special(*first).or_else(|| Some(len - 8 + first_special(*last)?));
        return at + first.unwrap_or(len);
    }
    if let (Some(&[a, b, c, d]), Some(&[e, f, g, h])) = (rest.first_chunk(), rest.last_chunk()) {
        let first = first_special([a, b, c, d, e, f, g, h]);
        return at + first.map_or(len, |at| if at < 4 { at } else { len + at - 8 });
    }
    at + rest.iter().take_while(|&&b| b >= b' ' && b != b'"' && b != b'\\').count()
}

/// The place of the first byte that JSON does not have as it is.
#[inline]
fn first_special(eight: [u8; 8]) -> Option<usize> {
    const ONES: u64 = u64::MAX / 255;
    let eight = u64::from_le_bytes(eight);
    // The highest bit of each byte that is less than `n`. Only the first one is sure.
    let below = |x: u64, n: u8| x.wrapping_sub(ONES * u64::from(n)) & !x;
    let is = |b: u8| below(eight ^ (ONES * u64::from(b)), 1);
    let special = (below(eight, b' ') | is(b'"') | is(b'\\')) & (ONES * 0x80);
    (special != 0).then(|| special.trailing_zeros() as usize / 8)
}

pub(crate) fn write_text(out: &mut Vec<u8>, name: &str, text: &str) {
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
    use crate::doc::{FacetCounts, NoHits, SimilarWords};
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
            heading: text.to_owned(),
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
        let sub = SearchHit {
            index: some(0),
            id: parts as u64 + 1,
            key: some(1),
            score,
            snippet: some(2),
            highlighted_title: some(3),
            doc: has(4).then_some(doc.clone()),
            explanation: has(5).then(|| from_value(explanation.clone()).unwrap()),
        };
        let hit = SearchHit {
            index: some(0),
            id: parts as u64,
            key: some(1),
            score,
            snippet: some(2),
            highlighted_title: some(3),
            doc: has(4).then_some(doc),
            explanation: has(5).then(|| from_value(explanation).unwrap()),
        };
        let group = HitGroup {
            group_hits: if has(0) && has(4) { vec![sub] } else { Vec::new() },
            group_total: 3,
        };
        let similar = SimilarWords { word: text.to_owned(), similar: vec![text.to_owned(); 2] };
        SearchResponse {
            hits: vec![hit; hits],
            total_hits: parts as u64 * 1_000_000_007,
            facets: has(6).then(FacetCounts::default),
            counts: has(11).then(|| [(text.to_owned(), from_value(counts).unwrap())].into()),
            next: has(12).then(|| vec![json!(text), json!(null), json!(0.1), json!(u64::MAX)]),
            profile: has(7).then(|| from_value(profile).unwrap()),
            similar_words: if has(8) { vec![similar] } else { Vec::new() },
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
            include_private: false,
            groups: has(0).then(|| Box::new(vec![group; hits])),
        }
    }

    #[test]
    fn plain_bytes_end_at_the_first_special_one() {
        for len in 0..50 {
            let plain: Vec<u8> =
                (0..len).map(|n| [b'a', b' ', 0x7f, 0xff, b'#', b'!'][n % 6]).collect();
            assert_eq!(plain_bytes(&plain), len);
            for at in 0..len {
                for (special, next) in [(b'"', b'"'), (b'\\', b'#'), (0, 1), (0x1f, b' ')] {
                    let mut text = plain.clone();
                    text[at] = special;
                    text[(at + 1).min(len - 1)] = if at + 1 < len { next } else { special };
                    assert_eq!(plain_bytes(&text), at, "{text:?}");
                }
            }
        }
    }

    #[test]
    fn an_answer_is_written_as_serde_writes_it() {
        const PARTS: usize = 1 << 13;
        let mappers = [
            "{}",
            r#"{"fields":{"id":"text_id","title":"title","text":"text"}}"#,
            r#"{"fields":{"id":"id","shop":"customer","state":"filter","color":"text filter","text":"html"}}"#,
            r#"{"fields":{"sku":"text_id","title":"title html","\"code\"":"code","color":"filter","price":"number"}}"#,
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

        // What `extra` can have when a program made it by itself, or when the list was another one.
        for extra in [
            "",
            "{}",
            r#"{"color":"red","price":1.5}"#,
            r#"{"price":1.5,"color":"red"}"#,
            r#"{"color":"red","other":1,"price":2}"#,
            r#"{"color":"red","color":"blue"}"#,
            r#"{ "color": "red" }"#,
            r#"{"color":"\"red\"","price":null}"#,
            r#"{"color":["red","blue"],"price":-0.5}"#,
            r#"{"colo":"red"}"#,
            r#"{"color":"red""#,
            r#"{"color":"red"}}"#,
            r#"{"color":red}"#,
            r#""color":"red"}"#,
        ] {
            let mut answer = answer("a", 0b10000, 2, 0.5);
            answer.hits[1].doc.as_mut().unwrap().extra = extra.to_owned();
            both(answer);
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
