//! `POST /search` and `POST /complete`, for several indexes together.
//!
//! These are routes of their own, and not several names in `/indexes/:name/search`, so that a proxy
//! which lets a caller reach one index by its path does not let through a second name behind it.

use crate::{
    mapper_for, method_not_allowed, parse_complete_body, parse_http_search_body, refuse,
    spelling_hint, write_found, write_json_err, write_unanswered, HttpReply, InFlight,
    IndexRegistry,
};
use rustc_hash::FxHashMap;
use serde::de::{Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use std::time::Instant;
use talonsearch_core::{CompleteRequest, SearchRequest, SeveralIndexes, MAX_INDEXES};

/// The index that their times are under in `GET /metrics`. It cannot be the name of an index.
pub(crate) const NAME: &str = "*";

/// The names in `indexes`. Reading stops at the first one too many.
struct Names(Vec<String>);

impl<'de> Deserialize<'de> for Names {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct List;
        impl<'de> Visitor<'de> for List {
            type Value = Names;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("`indexes` to be a list of names")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Names, A::Error> {
                let mut names = Vec::new();
                while let Some(name) = list.next_element()? {
                    if names.len() == MAX_INDEXES {
                        let why = format!(
                            "a search takes 1 to {MAX_INDEXES} indexes; this one names more"
                        );
                        return Err(A::Error::custom(why));
                    }
                    names.push(name);
                }
                Ok(Names(names))
            }
        }
        d.deserialize_seq(List)
    }
}

/// A body: the names in `indexes`, and those of its other fields.
struct NamesAndRest(Option<Names>, BTreeSet<String>);

impl<'de> Deserialize<'de> for NamesAndRest {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = NamesAndRest;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(EXAMPLE)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let (mut names, mut rest) = (None, BTreeSet::new());
                while let Some(key) = map.next_key::<String>()? {
                    let repeated = if key == "indexes" {
                        names.replace(map.next_value()?).is_some()
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                        !rest.insert(key.clone())
                    };
                    if repeated {
                        return Err(A::Error::custom(format!("duplicate field `{key}`")));
                    }
                }
                Ok(NamesAndRest(names, rest))
            }
        }
        d.deserialize_map(Object)
    }
}

const EXAMPLE: &str = r#"{"indexes":["first","second"],"q":"..."}"#;

/// The body with blanks in place of `indexes`, so that an error in the rest names its place in the body.
fn without_names(body: &[u8]) -> Result<Vec<u8>, String> {
    #[derive(Deserialize)]
    struct Body<'a> {
        #[serde(borrow)]
        indexes: &'a RawValue,
    }
    let Body { indexes } = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let list = indexes.get();
    let from = list.as_ptr().addr() - body.as_ptr().addr();
    let is_blank = |b: &u8| b.is_ascii_whitespace();
    // Before the list are a colon and the name, in which no quote can be.
    let quotes = (0..from).rev().filter(|&i| body[i] == b'"');
    let mut start = quotes.take(2).last().unwrap_or(from);
    let mut end = from + list.len();
    let next = end + body[end..].iter().take_while(|b| is_blank(b)).count();
    if body.get(next) == Some(&b',') {
        end = next + 1;
    } else if let Some(comma) = body[..start].iter().rposition(|b| !is_blank(b)) {
        // The last field: the comma before it goes, if there is one, but not the brace.
        start = if body[comma] == b',' { comma } else { start };
    }
    let mut rest = body.to_vec();
    rest[start..end].iter_mut().filter(|b| **b != b'\n').for_each(|b| *b = b' ');
    Ok(rest)
}

fn names_and_rest(body: &[u8]) -> Result<(Vec<String>, Vec<u8>), String> {
    let NamesAndRest(names, rest) =
        serde_json::from_slice(body).map_err(|e| format!("invalid search JSON: {e}"))?;
    let Some(Names(names)) = names else {
        let hint = |k: &String| spelling_hint(&format!("unknown field `{k}`, expected `indexes`"));
        return Err(rest.iter().find_map(hint).map_or_else(
            || format!("missing `indexes`; expected {EXAMPLE}"),
            |hint| format!("missing `indexes`: {hint}"),
        ));
    };
    Ok((names, without_names(body)?))
}

pub(crate) fn dispatch(
    method: &str,
    path: &str,
    query_str: &str,
    (body, js_numbers): (&[u8], bool),
    reg: &IndexRegistry,
    out: &mut Vec<u8>,
) -> HttpReply {
    if method != "POST" {
        let msg = "method not allowed; use POST, with the names of the indexes in `indexes`";
        return method_not_allowed(out, msg, "Allow: POST, OPTIONS");
    }
    let read = if query_str.is_empty() {
        names_and_rest(body)
    } else {
        Err("this route takes no query parameters; put them in the JSON body".to_owned())
    };
    let (names, rest) = match read {
        Ok(read) => read,
        Err(msg) => {
            write_json_err(out, "invalid_query", &msg);
            return refuse(reg);
        }
    };
    // All of them, or no answer: one that left out an index would look like a whole one.
    let hint_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    reg.refresh_read_only_live(&hint_refs);
    let guards: Vec<(&str, InFlight)> = 'resolve: loop {
        let cat = reg.catalog.load();
        let mut guards = Vec::with_capacity(names.len());
        let mut seen_targets: FxHashMap<&str, &str> = FxHashMap::default();
        for name in &names {
            let resolved = cat.resolve_name(name);
            let Some(index) = cat.indexes.get(resolved) else {
                return reg.write_missing(out, resolved, "");
            };
            if index.is_filling() {
                let msg = format!(
                    "index '{resolved}' has not been filled from its database yet; try again later"
                );
                write_json_err(out, "index_filling", &msg);
                return ("503 Service Unavailable", None);
            }
            if let Some(prev) = seen_targets.insert(resolved, name.as_str()) {
                if prev != name.as_str() {
                    let msg =
                        format!("indexes '{prev}' and '{name}' both resolve to index '{resolved}'");
                    write_json_err(out, "invalid_query", &msg);
                    return refuse(reg);
                }
            }
            let Some(guard) = InFlight::try_enter(Arc::clone(index)) else {
                continue 'resolve;
            };
            guards.push((name.as_str(), guard));
        }
        break guards;
    };
    let found: Vec<_> = guards.iter().map(|(name, guard)| (*name, &*guard.engine)).collect();
    let answered = SeveralIndexes::new(found).and_then(|indexes| {
        let mapper = &mapper_for(indexes.mapper(), js_numbers);
        if path == "/complete" {
            let asked = parse_complete_body(&rest, mapper)?;
            let asked = CompleteRequest { deadline: Some(reg.deadline()), ..asked };
            return Ok(match indexes.complete(&asked) {
                Ok(found) => {
                    let _ = serde_json::to_writer(&mut *out, &found);
                    ("200 OK", None)
                }
                Err(e) => write_unanswered(reg, out, &e),
            });
        }
        let req = parse_http_search_body(&rest, mapper)?;
        let req = SearchRequest { deadline: Some(reg.deadline()), ..req };
        let started = Instant::now();
        let found = indexes.search(&req);
        let took = started.elapsed();
        let hits = found.as_ref().map(|found| found.total_hits);
        reg.slow.add(&names.join(","), mapper, &req, took, hits);
        if found.is_ok() {
            reg.several.add(&req.query, took);
        }
        Ok(write_found(reg, out, found, mapper))
    });
    match answered {
        Ok(reply) => reply,
        Err(msg) => {
            write_json_err(out, "invalid_query", &msg);
            refuse(reg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_no_more_names_than_a_search_can_have() {
        let body = |names: &str| format!(r#"{{"q":"mug","indexes":[{names}],"limit":3}}"#);
        let (names, rest) = names_and_rest(body(&["\"a\""; 64].join(",")).as_bytes()).unwrap();
        let read: serde_json::Value = serde_json::from_slice(&rest).unwrap();
        assert_eq!((names.len(), read), (64, serde_json::json!({ "q": "mug", "limit": 3 })));
        // What follows the 65th name is not read: it is no JSON.
        let endless = ["\"none\"", &",\"none\"".repeat(64), ", then !!"].concat();
        let why = names_and_rest(body(&endless).as_bytes()).unwrap_err();
        assert!(why.contains("a search takes 1 to 64 indexes; this one names more"), "{why}");
    }

    #[test]
    fn leaves_the_rest_of_a_body_where_it_was() {
        for (body, rest) in [
            (r#"{"indexes":["a"]}"#, "{}"),
            (r#"{"indexes":["a"],"q":"b"}"#, r#"{"q":"b"}"#),
            (r#"{"q":"b" , "indexes" : ["a"] }"#, r#"{"q":"b"}"#),
            (r#"{"q":"\"indexes\":[","indexes":["a"],"z":1}"#, r#"{"q":"\"indexes\":[","z":1}"#),
            ("{\"q\":1,\n\"\\u0069ndexes\":[\n\"a\"],\"z\":2}", r#"{"q":1,"z":2}"#),
        ] {
            let (names, got) = names_and_rest(body.as_bytes()).unwrap();
            let read = |text: &[u8]| serde_json::from_slice::<serde_json::Value>(text).unwrap();
            assert_eq!((names.len(), read(&got)), (1, read(rest.as_bytes())), "{body}");
            let moved = |(b, g): (u8, &u8)| b != *g && (*g != b' ' || b == b'\n');
            assert!(got.len() == body.len() && !body.bytes().zip(&got).any(moved), "{body}");
        }
    }

    #[test]
    fn refuses_a_field_that_is_repeated() {
        for (field, first, second) in [
            ("indexes", r#"["b"]"#, r#"["b"]"#),
            ("q", r#""mug""#, r#""cup""#),
            ("filter", r#"{"shop":1}"#, "{}"),
            ("unset_filters", r#"["shop"]"#, "[]"),
        ] {
            let body = format!(r#"{{"indexes":["a"],"{field}":{first},"{field}":{second}}}"#);
            let why = names_and_rest(body.as_bytes()).unwrap_err();
            assert!(why.contains(&format!("duplicate field `{field}`")), "{why}");
        }
    }
}
