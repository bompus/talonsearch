//! Conditions on own fields as JSON, on their way from one step of this process to the next.
//!
//! A caller names fields and never writes this form. So it carries a number that only this process
//! knows, and without it `own` is a field like any other that a filter does not have.

use super::{Few, OwnFilter};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::hash::{BuildHasher, RandomState};
use std::sync::LazyLock;

static MADE_HERE: LazyLock<u64> = LazyLock::new(|| RandomState::new().hash_one("own"));

/// The filters are a text of their own, so that they are read and written by one function only and not by one
/// for each way that a request comes in.
#[derive(Serialize, Deserialize)]
struct Made {
    by: u64,
    filters: String,
}

pub(crate) fn serialize<S: Serializer>(filters: &[OwnFilter], s: S) -> Result<S::Ok, S::Error> {
    let filters = serde_json::to_string(filters).map_err(serde::ser::Error::custom)?;
    Made { by: *MADE_HERE, filters }.serialize(s)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Few<OwnFilter>, D::Error> {
    let made = Made::deserialize(d).ok().filter(|made| made.by == *MADE_HERE);
    let filters: Option<Vec<_>> = made.and_then(|made| serde_json::from_str(&made.filters).ok());
    filters
        .map(Few::from)
        .ok_or_else(|| serde::de::Error::unknown_field("own", &crate::mapping::FILTER_KEYS))
}
