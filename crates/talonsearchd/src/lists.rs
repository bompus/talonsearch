//! Finds a list that is longer than a search may have before the search is read, which would keep all
//! of the list in memory first.

use crate::{MAX_GET_DOCS, MAX_MSEARCH_BATCH};
use serde::de::{DeserializeSeed, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserializer;
use std::cell::Cell;
use std::fmt;
use talonsearch_core::doc::MAX_QUERY_WORDS;

/// Bytes that a body has at least when it has more words than a search may have. A smaller one is read
/// without this look at it.
const LEAST_BYTES: usize = 2 * MAX_QUERY_WORDS;

/// A list with too many items.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TooLong {
    /// The searches of an `msearch`.
    Batch,
    /// The IDs of documents to get.
    Ids,
    /// The words in the field of this name.
    Words(&'static str),
}

impl TooLong {
    /// For the `code` of the answer.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Batch | Self::Ids => "batch_too_large",
            Self::Words(_) => "invalid_query",
        }
    }
}

impl fmt::Display for TooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Batch => {
                write!(f, "msearch batch exceeds maximum of {MAX_MSEARCH_BATCH} requests")
            }
            Self::Ids => write!(
                f,
                "one call gets at most {MAX_GET_DOCS} documents, and this one has more IDs; split them over several calls"
            ),
            Self::Words(field) => write!(
                f,
                "invalid search: `{field}` has more than {MAX_QUERY_WORDS} words, which is the most that a search can have"
            ),
        }
    }
}

/// The first list in the body of a search or an `msearch` that is too long. Reads no further, and
/// leaves all other faults to the reader of the search.
pub(crate) fn too_long(body: &[u8]) -> Option<TooLong> {
    look(body, At::Body).map(|(list, _)| list)
}

/// Like [`too_long`], also reporting the 0-based `msearch` request index when a word list inside a
/// batch item exceeds `MAX_QUERY_WORDS`.
pub(crate) fn too_long_at(body: &[u8]) -> Option<(TooLong, Option<usize>)> {
    look(body, At::Body)
}

/// The same for the IDs of documents to get.
pub(crate) fn too_many_ids(body: &[u8]) -> Option<TooLong> {
    look(body, At::Get).map(|(list, _)| list)
}

fn look(body: &[u8], at: At) -> Option<(TooLong, Option<usize>)> {
    if body.len() < LEAST_BYTES {
        return None;
    }
    let found = Cell::new(None);
    let mut text = serde_json::Deserializer::from_slice(body);
    let _ = Look { at, item: None, found: &found }.deserialize(&mut text);
    found.get()
}

/// What a value is. Lists are only counted where a search has them: a filter can be on a field that is
/// called `terms`.
#[derive(Clone, Copy)]
enum At {
    /// One search, a list of them, or an object with them in `requests`.
    Body,
    Search,
    Query,
    /// A list of IDs, or an object with them in `ids`.
    Get,
    List(TooLong),
}

#[derive(Clone, Copy)]
struct Look<'a> {
    at: At,
    item: Option<usize>,
    found: &'a Cell<Option<(TooLong, Option<usize>)>>,
}

impl<'de> DeserializeSeed<'de> for Look<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Look<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a search")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        let (list, most, child, is_batch) = match self.at {
            At::Body => (TooLong::Batch, MAX_MSEARCH_BATCH, Some(At::Search), true),
            At::List(list @ TooLong::Batch) => (list, MAX_MSEARCH_BATCH, Some(At::Search), true),
            At::Get | At::List(TooLong::Ids) => (TooLong::Ids, MAX_GET_DOCS, None, false),
            At::List(list) => (list, MAX_QUERY_WORDS, None, false),
            // serde also reads a search from a list of its values, and one of them is a list of words.
            At::Search => {
                (TooLong::Words("exclude_terms"), MAX_QUERY_WORDS, Some(At::Search), false)
            }
            At::Query => {
                while items.next_element::<IgnoredAny>()?.is_some() {}
                return Ok(());
            }
        };
        for count in 0.. {
            let more = match child {
                Some(at) if count < most => {
                    let item = if is_batch { Some(count) } else { self.item };
                    items.next_element_seed(Self { at, item, ..self })?.is_some()
                }
                _ => items.next_element::<IgnoredAny>()?.is_some(),
            };
            if !more {
                break;
            }
            if count == most {
                let item = if is_batch { None } else { self.item };
                self.found.set(Some((list, item)));
                return Err(A::Error::custom("too long"));
            }
        }
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<(), A::Error> {
        while let Some(name) = fields.next_key::<String>()? {
            let at = match (self.at, name.as_str()) {
                (At::Body, "requests") => At::List(TooLong::Batch),
                (At::Body | At::Search, "exclude_terms") => {
                    At::List(TooLong::Words("exclude_terms"))
                }
                (At::Body | At::Search, "query") => At::Query,
                (At::Get, "ids") => At::List(TooLong::Ids),
                // In a list of values, the query has no name.
                (At::Search | At::Query, "terms") => At::List(TooLong::Words("terms")),
                (At::Search | At::Query, "needles") => At::List(TooLong::Words("needles")),
                _ => {
                    fields.next_value::<IgnoredAny>()?;
                    continue;
                }
            };
            fields.next_value_seed(Self { at, ..self })?;
        }
        Ok(())
    }

    // Any field can hold a value of the wrong kind. The look goes on after it: an error here would
    // leave the lists that follow to the reader, which keeps all of them.
    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_first_item_too_many_and_reads_no_further() {
        let list = |item: &str, n: usize| vec![item; n].join(",");
        let pad = " ".repeat(LEAST_BYTES);
        // What follows the last item is no JSON, so nothing after it was read.
        for (start, item, most, long) in [
            ("[", "{}", 128, TooLong::Batch),
            ("{\"requests\":[", "{}", 128, TooLong::Batch),
            ("{\"requests\":[", "{\"index\":\"a\",\"q\":\"x\"}", 128, TooLong::Batch),
            ("{\"exclude_terms\":[", "\"a\"", 1024, TooLong::Words("exclude_terms")),
            ("[{\"exclude_terms\":[", "\"a\"", 1024, TooLong::Words("exclude_terms")),
            ("{\"q\":\"a\",\"query\":{\"terms\":[", "\"a\"", 1024, TooLong::Words("terms")),
            ("{\"requests\":[{},{\"query\":{\"needles\":[", "0", 1024, TooLong::Words("needles")),
            (
                "{\"requests\":[{\"index\":\"a\",\"query\":{\"terms\":[",
                "\"a\"",
                1024,
                TooLong::Words("terms"),
            ),
        ] {
            let body = |n: usize| [&pad, start, &list(item, n), "!"].concat();
            assert_eq!(too_long(body(most + 1).as_bytes()), Some(long), "{start}");
            assert_eq!(too_long(body(most).as_bytes()), None, "{start}");
        }
        // A value of the wrong kind before the list.
        for (start, item, most, long) in [
            ("[0,", "{}", 127, TooLong::Batch),
            ("[[],", "{}", 127, TooLong::Batch),
            ("{\"requests\":[true,", "{}", 127, TooLong::Batch),
            ("{\"query\":0,\"exclude_terms\":[", "\"a\"", 1024, TooLong::Words("exclude_terms")),
            ("{\"query\":[],\"exclude_terms\":[", "\"a\"", 1024, TooLong::Words("exclude_terms")),
            ("{\"exclude_terms\":1,\"query\":{\"terms\":[", "\"a\"", 1024, TooLong::Words("terms")),
            // A search as a list of its values.
            ("[null,{\"kind\":\"terms\",\"terms\":[", "\"a\"", 1024, TooLong::Words("terms")),
            ("[[null,{\"kind\":\"terms\",\"terms\":[", "\"a\"", 1024, TooLong::Words("terms")),
            ("[[null,null,1,0,{},[],[", "\"a\"", 1024, TooLong::Words("exclude_terms")),
        ] {
            let body = |n: usize| [&pad, start, &list(item, n), "!"].concat();
            assert_eq!(too_long(body(most + 1).as_bytes()), Some(long), "{start}");
            assert_eq!(too_long(body(most).as_bytes()), None, "{start}");
        }
        for start in ["[", "{\"ids\":["] {
            let body = |n: usize| [&pad, start, &list("7", n), "!"].concat();
            assert_eq!(too_many_ids(body(1001).as_bytes()), Some(TooLong::Ids), "{start}");
            assert_eq!(too_many_ids(body(1000).as_bytes()), None, "{start}");
        }
        for other in [
            format!(r#"{{"filter":{{"terms":[{}]}}}}"#, list("\"a\"", 2000)),
            format!(r#"{{"query":"text","filter":{{"exclude_terms":[{}]}}}}"#, list("1", 2000)),
            format!(r#"{{"exclude_terms":null,"query":null,"x":[{}]}}"#, list("1", 2000)),
        ] {
            assert_eq!(too_long(other.as_bytes()), None, "{other}");
        }
        // `too_long_at` preserves the batch item index for oversized word lists.
        let batch_item1 = format!(
            r#"{{"requests":[{{"index":"a","q":"x"}},{{"index":"b","exclude_terms":[{}]}}!]}}"#,
            list("\"w\"", 1025)
        );
        assert_eq!(
            too_long_at(batch_item1.as_bytes()),
            Some((TooLong::Words("exclude_terms"), Some(1)))
        );
        let bare_item1 = format!(
            r#"[{{"index":"a","q":"x"}},{{"index":"b","query":{{"kind":"terms","terms":[{}]}}!}}]"#,
            list("\"w\"", 1025)
        );
        assert_eq!(too_long_at(bare_item1.as_bytes()), Some((TooLong::Words("terms"), Some(1))));
        let batch_many = format!(r#"{{"requests":[{}!]}}"#, list(r#"{"index":"a","q":"x"}"#, 129));
        assert_eq!(too_long_at(batch_many.as_bytes()), Some((TooLong::Batch, None)));
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 =
                self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963);
            (self.0 >> 33) as usize % n
        }

        /// Any JSON, also where a search has something else.
        fn json(&mut self, depth: usize) -> String {
            let scalars = [
                "0",
                "-7",
                "1.5",
                "1e300",
                "true",
                "false",
                "null",
                "\"\"",
                "\"a\\n\\u00e9\"",
                "[]",
                "{}",
            ];
            let kind = self.below(if depth == 0 { 6 } else { 9 });
            let count = self.below(4);
            match kind {
                0..=5 => scalars[self.below(scalars.len())].to_owned(),
                6 => format!("[{}]", self.many(count, |r| r.json(depth - 1))),
                _ => format!("{{{}}}", self.many(count, |r| r.field(depth - 1))),
            }
        }

        fn field(&mut self, depth: usize) -> String {
            let names = ["q", "query", "terms", "needles", "exclude_terms", "requests", "ids", "x"];
            format!("\"{}\" : {}", names[self.below(names.len())], self.json(depth))
        }

        fn many(&mut self, count: usize, mut one: impl FnMut(&mut Self) -> String) -> String {
            (0..count).map(|_| one(self)).collect::<Vec<_>>().join(",")
        }

        /// Up to three fields, then `last`.
        fn after_fields(&mut self, last: &str) -> String {
            let before = self.below(4);
            let before = self.many(before, |r| r.field(3) + ",").replace(",,", ",");
            format!("{{{before}{last}")
        }
    }

    /// Whatever comes before a list that is too long, it is found at its first item too many. Nothing
    /// after that item is JSON.
    #[test]
    fn finds_a_long_list_after_any_json() {
        let mut rng = Rng(5);
        for round in 0..2_000 {
            let item = |rng: &mut Rng| rng.json(1);
            let is_get = round % 7 == 0;
            let (most, long, start) = match rng.below(4) {
                _ if is_get => (MAX_GET_DOCS, TooLong::Ids, rng.after_fields("\"ids\":[")),
                0 => (MAX_MSEARCH_BATCH, TooLong::Batch, "[".to_owned()),
                1 => (MAX_MSEARCH_BATCH, TooLong::Batch, rng.after_fields("\"requests\":[")),
                2 => {
                    let long = TooLong::Words("exclude_terms");
                    (MAX_QUERY_WORDS, long, rng.after_fields("\"exclude_terms\":["))
                }
                _ => {
                    let name = ["terms", "needles"][rng.below(2)];
                    let query = rng.after_fields(&format!("\"{name}\":["));
                    (
                        MAX_QUERY_WORDS,
                        TooLong::Words(name),
                        rng.after_fields(&format!("\"query\":{query}")),
                    )
                }
            };
            // A search can stand alone or among others.
            let count = rng.below(5);
            let others = rng.many(count, |r| r.json(3) + ",").replace(",,", ",");
            let start = match (long, rng.below(3)) {
                (TooLong::Words(_), 0) => format!("[{others}{start}"),
                (TooLong::Words(_), 1) => {
                    rng.after_fields(&format!("\"requests\":[{others}{start}"))
                }
                _ => start,
            };
            let body = |rng: &mut Rng, n: usize| {
                [&" ".repeat(LEAST_BYTES), &start, &rng.many(n, item), "!"].concat()
            };
            let find = if is_get { too_many_ids } else { too_long };
            let (more, all) = (body(&mut rng, most + 1), body(&mut rng, most));
            assert_eq!(find(more.as_bytes()), Some(long), "{}", more.trim_start());
            assert_eq!(find(all.as_bytes()), None, "{}", all.trim_start());
        }
    }
}
