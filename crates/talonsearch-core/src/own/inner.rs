//! What a caller asks of own fields as JSON, on its way from one step of this process to the next.
//!
//! A caller names fields, and [`crate::DocMapper`] makes these forms from that. A caller never writes
//! them itself. So they carry a number that only this process knows, and without it they are refused.

use super::{After, Few, OwnCount, OwnSort};
use crate::doc::FieldWeights;
use serde::de::{DeserializeOwned, Error};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::hash::{BuildHasher, RandomState};
use std::sync::LazyLock;

pub(crate) static MADE_HERE: LazyLock<u64> = LazyLock::new(|| RandomState::new().hash_one("own"));

pub trait Inner: Serialize + DeserializeOwned {
    fn refused<E: Error>() -> E;
}

impl Inner for FieldWeights {
    fn refused<E: Error>() -> E {
        E::custom("`weights` takes the names of fields")
    }
}

impl Inner for OwnCount {
    fn refused<E: Error>() -> E {
        E::custom("`facets` takes names of fields, or objects with `field`")
    }
}

impl Inner for OwnSort {
    fn refused<E: Error>() -> E {
        E::custom("`sort` takes names of fields")
    }
}

impl Inner for After {
    fn refused<E: Error>() -> E {
        E::custom("`after` takes the values that the page before has in `next`")
    }
}

/// The list is a text of its own, so that a list of each kind is read and written by one function only and not
/// by one for each way that a request comes in.
#[derive(Serialize, Deserialize)]
struct Made {
    by: u64,
    list: String,
}

pub fn serialize<T: Inner, S: Serializer>(list: &[T], s: S) -> Result<S::Ok, S::Error> {
    let list = serde_json::to_string(list).map_err(serde::ser::Error::custom)?;
    Made { by: *MADE_HERE, list }.serialize(s)
}

pub(crate) fn to_value<T: Inner>(list: &[T]) -> Result<serde_json::Value, String> {
    serialize(list, serde_json::value::Serializer).map_err(|e| e.to_string())
}

pub fn deserialize<'de, T: Inner, D: Deserializer<'de>>(d: D) -> Result<Few<T>, D::Error> {
    let made = Made::deserialize(d).ok().filter(|made| made.by == *MADE_HERE);
    let list: Option<Vec<T>> = made.and_then(|made| serde_json::from_str(&made.list).ok());
    list.map(Few::from).ok_or_else(T::refused)
}

/// The same for one or none.
pub mod one {
    use super::{Deserializer, Inner, Serializer};

    pub fn serialize<T: Inner, S: Serializer>(one: &Option<T>, s: S) -> Result<S::Ok, S::Error> {
        super::serialize(one.as_slice(), s)
    }

    pub fn deserialize<'de, T: Inner, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
        super::deserialize(d).map(|list| list.into_iter().next())
    }
}
