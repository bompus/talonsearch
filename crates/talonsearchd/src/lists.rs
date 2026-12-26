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
    look(body, At::Body)
}

/// The same for the IDs of documents to get.
pub(crate) fn too_many_ids(body: &[u8]) -> Option<TooLong> {
    look(body, At::Get)
}

fn look(body: &[u8], at: At) -> Option<TooLong> {
    if body.len() < LEAST_BYTES {
        return None;
    }
    let found = Cell::new(None);
    let mut text = serde_json::Deserializer::from_slice(body);
    let _ = Look { at, found: &found }.deserialize(&mut text);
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
    found: &'a Cell<Option<TooLong>>,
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
        let (list, most, item) = match self.at {
            At::Body => (TooLong::Batch, MAX_MSEARCH_BATCH, Some(At::Search)),
            At::List(list @ TooLong::Batch) => (list, MAX_MSEARCH_BATCH, Some(At::Search)),
            At::Get | At::List(TooLong::Ids) => (TooLong::Ids, MAX_GET_DOCS, None),
            At::List(list) => (list, MAX_QUERY_WORDS, None),
            At::Search | At::Query => return Err(A::Error::custom("no list")),
        };
        for count in 0.. {
            let more = match item {
                Some(at) if count < most => items.next_element_seed(Self { at, ..self })?.is_some(),
                _ => items.next_element::<IgnoredAny>()?.is_some(),
            };
            if !more {
                break;
            }
            if count == most {
                self.found.set(Some(list));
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
                (At::Query, "terms") => At::List(TooLong::Words("terms")),
                (At::Query, "needles") => At::List(TooLong::Words("needles")),
                _ => {
                    fields.next_value::<IgnoredAny>()?;
                    continue;
                }
            };
            fields.next_value_seed(Self { at, ..self })?;
        }
        Ok(())
    }

    // `query` can be a text, and any field can be wrong.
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
            ("{\"exclude_terms\":[", "\"a\"", 1024, TooLong::Words("exclude_terms")),
            ("[{\"exclude_terms\":[", "\"a\"", 1024, TooLong::Words("exclude_terms")),
            ("{\"q\":\"a\",\"query\":{\"terms\":[", "\"a\"", 1024, TooLong::Words("terms")),
            ("{\"requests\":[{},{\"query\":{\"needles\":[", "0", 1024, TooLong::Words("needles")),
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
    }
}
