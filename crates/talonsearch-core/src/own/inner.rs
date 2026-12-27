//! Conditions on own fields as JSON, on their way from one step of this process to the next.
//!
//! A caller names fields and never writes this form. So it carries a number that only this process
//! knows, and without it `own` is a field like any other that a filter does not have.

use super::OwnFilter;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::hash::{BuildHasher, RandomState};
use std::sync::LazyLock;

static MADE_HERE: LazyLock<u64> = LazyLock::new(|| RandomState::new().hash_one("own"));

#[derive(Serialize)]
struct Made<'a> {
    by: u64,
    filters: &'a [OwnFilter],
}

#[derive(Deserialize)]
struct Given {
    by: u64,
    filters: Vec<OwnFilter>,
}

pub(crate) fn serialize<S: Serializer>(filters: &[OwnFilter], s: S) -> Result<S::Ok, S::Error> {
    Made { by: *MADE_HERE, filters }.serialize(s)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<OwnFilter>, D::Error> {
    let given = Given::deserialize(d).ok().filter(|given| given.by == *MADE_HERE);
    given
        .map(|given| given.filters)
        .ok_or_else(|| serde::de::Error::unknown_field("own", &crate::mapping::FILTER_KEYS))
}
