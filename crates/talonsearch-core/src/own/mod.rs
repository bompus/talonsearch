//! Fields of the caller's own that a search can be narrowed by, such as a brand or a price.
//!
//! The settings say of each what it is (`crate::fields`). A document keeps their values as it was sent, in
//! `DocInput::extra`, and from there they are read once for each table in memory (`table`) and for each
//! segment (`file`). There every value is a number: a text is its place in a list of texts, a date its
//! seconds since 1970. Yes and no are the texts `true` and `false`. So all filters end as ranges of numbers (`filter`).

pub(crate) mod bits;
mod counts;
mod few;
pub(crate) mod file;
mod filter;
pub(crate) mod order;
pub(crate) mod segment;
mod sort;
mod table;
pub(crate) mod tally;
#[cfg(test)]
mod tests;
mod values;

pub(crate) use counts::{read_counts, text_value, to_value};
pub use counts::{FieldCounts, LeftOut, OwnCount, RangeCount, ValueCount};
pub use counts::{MAX_COUNTED_FIELDS, MAX_COUNTS};
pub use few::Few;
pub use filter::OwnFilter;
pub(crate) use filter::{merge_filters, read_filter, settle_filters, Check};
pub(crate) use sort::{read_after, read_sort, SortBy};
pub use sort::{After, OwnSort, MAX_SORTS};
pub(crate) use table::{OwnFirst, Table};
pub(crate) use values::{
    check, empty_key, is_plain_text, key_of_value, plain_values, read_new, sort_key_of, text_key,
    Extras, SortKey,
};

use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Fields that an index can have in `filters`.
pub const MAX_OWN_FIELDS: usize = 128;
/// Bytes of one text value.
pub const MAX_TEXT_VALUE_BYTES: usize = 4096;
/// Different values that one document can have in one field.
pub const MAX_VALUES_PER_FIELD: usize = 4096;

/// How many fields decide where a document lies on disk.
pub(crate) const SORTED_BY: usize = 2;

/// Their places among the fields to filter by.
pub(crate) type DiskOrder = [Option<usize>; SORTED_BY];

/// What the values of a field are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum FieldKind {
    Text = 1,
    Number = 2,
    Date = 3,
}

impl FieldKind {
    const ALL: [Self; 3] = [Self::Text, Self::Number, Self::Date];

    /// Whether `min` and `max` make sense.
    const fn has_ranges(self) -> bool {
        matches!(self, Self::Number | Self::Date)
    }
}

/// The fields to filter, count and sort by, in the order of the settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnFields(Vec<(Arc<str>, FieldKind)>);

impl OwnFields {
    pub(crate) fn new(fields: Vec<(String, FieldKind)>) -> Result<Self, String> {
        if fields.len() > MAX_OWN_FIELDS {
            return Err(format!(
                "`fields` has {} fields to filter by; the most is {MAX_OWN_FIELDS}",
                fields.len()
            ));
        }
        Ok(Self(fields.into_iter().map(|(name, kind)| (name.into(), kind)).collect()))
    }

    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// The fields in their order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, FieldKind)> + Clone {
        self.0.iter().map(|(name, kind)| (&**name, *kind))
    }

    /// The place and the kind of the field `name`.
    pub(crate) fn find(&self, name: &str) -> Option<(usize, FieldKind)> {
        let at = self.0.iter().position(|(own, _)| **own == *name)?;
        Some((at, self.0[at].1))
    }

    /// The same with the name as a filter keeps it.
    pub(crate) fn named(&self, name: &str) -> Option<(&Arc<str>, FieldKind)> {
        self.0.iter().find(|(own, _)| **own == *name).map(|(own, kind)| (own, *kind))
    }

    /// The error names a condition on a field that is not one of these. No document may pass it.
    pub(crate) fn check(&self, filters: &[OwnFilter]) -> Result<(), String> {
        let is_there = |filter: &&OwnFilter| self.iter().any(|field| field == filter.field());
        filters.iter().find(|filter| !is_there(filter)).map_or(Ok(()), |filter| {
            let (name, kind) = filter.field();
            Err(format!("the filter on `{name}` is for another index: this one has no such field of the kind {kind:?}"))
        })
    }
}
