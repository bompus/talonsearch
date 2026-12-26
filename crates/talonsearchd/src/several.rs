//! `POST /search` and `POST /complete`, for several indexes together.
//!
//! These are routes of their own, and not several names in `/indexes/:name/search`, so that a proxy
//! which lets a caller reach one index by its path does not let through a second name behind it.

use crate::{
    method_not_allowed, parse_complete_body, parse_http_search_body, refuse, spelling_hint,
    write_json_err, write_search_response_json, HttpReply, IndexRegistry,
};
use serde_json::{Map, Value};
use std::time::Instant;
use talonsearch_core::SeveralIndexes;

/// The index that their times are under in `GET /metrics`. It cannot be the name of an index.
pub(crate) const NAME: &str = "*";

/// Splits a body into the names in `indexes` and the rest, which is that of a search in one index.
fn names_and_rest(body: &[u8]) -> Result<(Vec<String>, Vec<u8>), String> {
    let mut fields: Map<String, Value> =
        serde_json::from_slice(body).map_err(|e| format!("invalid JSON object: {e}"))?;
    let example = r#"expected {"indexes":["first","second"],"q":"..."}"#;
    let names = fields.remove("indexes").ok_or_else(|| {
        match fields
            .keys()
            .find_map(|k| spelling_hint(&format!("unknown field `{k}`, expected `indexes`")))
        {
            Some(hint) => format!("missing `indexes`: {hint}"),
            None => format!("missing `indexes`; {example}"),
        }
    })?;
    let names = serde_json::from_value(names)
        .map_err(|_| format!("`indexes` must be a list of names; {example}"))?;
    Ok((names, serde_json::to_vec(&fields).map_err(|e| e.to_string())?))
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
