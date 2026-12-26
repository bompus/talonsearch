//! `POST /search` and `POST /complete`, for several indexes together.
//!
//! These are routes of their own, and not several names in `/indexes/:name/search`, so that a proxy
//! which lets a caller reach one index by its path does not let through a second name behind it.

use crate::{
    method_not_allowed, parse_complete_body, parse_http_search_body, refuse, spelling_hint,
    write_json_err, write_search_response_json, HttpReply, IndexRegistry,
};
use serde::de::{Error, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::fmt;
use std::time::Instant;
use talonsearch_core::{SeveralIndexes, MAX_INDEXES};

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

/// A body: the names in `indexes`, and the rest, which is that of a search in one index. Its fields stay
/// text here, because that search reads them.
struct NamesAndRest<'a>(Option<Names>, BTreeMap<String, &'a RawValue>);

impl<'de> Deserialize<'de> for NamesAndRest<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = NamesAndRest<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(EXAMPLE)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let (mut names, mut rest) = (None, BTreeMap::new());
                while let Some(key) = map.next_key::<String>()? {
                    let repeated = if key == "indexes" {
                        names.replace(map.next_value()?).is_some()
                    } else {
                        rest.insert(key.clone(), map.next_value()?).is_some()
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

fn names_and_rest(body: &[u8]) -> Result<(Vec<String>, Vec<u8>), String> {
    let NamesAndRest(names, rest) =
        serde_json::from_slice(body).map_err(|e| format!("invalid search JSON: {e}"))?;
    let Some(Names(names)) = names else {
        let hint = |k: &String| spelling_hint(&format!("unknown field `{k}`, expected `indexes`"));
        return Err(rest.keys().find_map(hint).map_or_else(
            || format!("missing `indexes`; expected {EXAMPLE}"),
            |hint| format!("missing `indexes`: {hint}"),
        ));
    };
    Ok((names, serde_json::to_vec(&rest).map_err(|e| e.to_string())?))
}

pub(crate) fn dispatch(
    method: &str,
    path: &str,
    query_str: &str,
    body: &[u8],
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
    let map = reg.indexes.load();
    let mut found = Vec::with_capacity(names.len());
    for name in &names {
        let Some(index) = map.get(name) else {
            write_json_err(out, "index_not_found", &format!("index '{name}' not found"));
            return ("404 Not Found", None);
        };
        if index.is_filling() {
            let msg = format!(
                "index '{name}' has not been filled from its database yet; try again later"
            );
            write_json_err(out, "index_filling", &msg);
            return ("503 Service Unavailable", None);
        }
        found.push((name.as_str(), &*index.engine));
    }
    let answered = SeveralIndexes::new(found).and_then(|indexes| {
        if path == "/complete" {
            let asked = parse_complete_body(&rest, indexes.mapper())?;
            let _ = serde_json::to_writer(&mut *out, &indexes.complete(&asked));
            return Ok(());
        }
        let req = parse_http_search_body(&rest, indexes.mapper())?;
        let started = Instant::now();
        let resp = indexes.search(&req);
        let took = started.elapsed();
        reg.several.add(&req.query, took);
        reg.slow.add(&names.join(","), &req, took, resp.total_hits);
        write_search_response_json(out, resp, indexes.mapper());
        Ok(())
    });
    match answered {
        Ok(()) => ("200 OK", None),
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
        assert_eq!((names.len(), rest.as_slice()), (64, br#"{"limit":3,"q":"mug"}"#.as_slice()));
        // What follows the 65th name is not read: it is no JSON.
        let endless = ["\"none\"", &",\"none\"".repeat(64), ", then !!"].concat();
        let why = names_and_rest(body(&endless).as_bytes()).unwrap_err();
        assert!(why.contains("a search takes 1 to 64 indexes; this one names more"), "{why}");
    }

    #[test]
    fn refuses_a_field_that_is_repeated() {
        for (field, first, second) in [
            ("indexes", r#"["b"]"#, r#"["b"]"#),
            ("q", r#""mug""#, r#""cup""#),
            ("filter", r#"{"tenant_id":1}"#, "{}"),
            ("unset_filters", r#"["tenant_id"]"#, "[]"),
        ] {
            let body = format!(r#"{{"indexes":["a"],"{field}":{first},"{field}":{second}}}"#);
            let why = names_and_rest(body.as_bytes()).unwrap_err();
            assert!(why.contains(&format!("duplicate field `{field}`")), "{why}");
        }
    }
}
