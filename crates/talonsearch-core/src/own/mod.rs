//! Fields of the caller's own that a search can be narrowed by, such as a brand or a price.
//!
//! The settings name them with their kind. A document keeps their values as it was sent, in
//! `DocInput::extra`, and from there they are read once for each table in memory (`table`) and for each
//! segment (`file`). There every value is a number: a text is its place in a list of texts, a date its
//! seconds since 1970, and yes and no are 1 and 0. So all filters end as ranges of numbers (`filter`).

mod bits;
mod counts;
mod few;
pub(crate) mod file;
mod filter;
pub mod inner;
pub(crate) mod order;
pub(crate) mod segment;
mod sort;
mod table;
pub(crate) mod tally;
#[cfg(test)]
mod tests;
mod values;

pub(crate) use counts::{read_counts, to_value};
pub use counts::{FieldCounts, LeftOut, OwnCount, RangeCount, ValueCount};
pub use counts::{MAX_COUNTED_FIELDS, MAX_COUNTS};
pub use few::Few;
pub use filter::OwnFilter;
pub(crate) use filter::{read_filter, Check};
pub(crate) use sort::{read_after, read_sort, SortBy};
pub use sort::{After, OwnSort, MAX_SORTS};
pub(crate) use table::Table;
pub(crate) use values::{check, plain_values, read_new, sort_key_of, SortKey};

use serde::de::{Error, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Fields that an index can have in `filters`.
pub const MAX_OWN_FIELDS: usize = 128;
/// Bytes of one text value.
pub const MAX_TEXT_VALUE_BYTES: usize = 4096;
/// Different values that one document can have in one field.
pub const MAX_VALUES_PER_FIELD: usize = 4096;

/// How many fields `disk_order` can name.
pub(crate) const SORTED_BY: usize = 2;

/// The places in `filters` of the fields in `disk_order`.
pub(crate) type DiskOrder = [Option<usize>; SORTED_BY];

/// What the values of a field are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum FieldKind {
    Text = 1,
    Number = 2,
    Date = 3,
    Boolean = 4,
}

impl FieldKind {
    const ALL: [(&'static str, Self); 4] = [
        ("text", Self::Text),
        ("number", Self::Number),
        ("date", Self::Date),
        ("boolean", Self::Boolean),
    ];

    /// Whether `min` and `max` make sense.
    const fn has_ranges(self) -> bool {
        matches!(self, Self::Number | Self::Date)
    }
}

/// The caller's fields to filter by, in the order of the settings:
/// `{ "brand": "text", "price": "number", "created_at": "date", "in_stock": "boolean" }`.
#[derive(Debug, Clone, Default, Eq)]
pub struct OwnFields(Vec<(String, FieldKind)>);

/// Another order of the same fields makes no difference: everything finds a field by its name.
impl PartialEq for OwnFields {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.0.iter().all(|field| other.0.contains(field))
    }
}

impl<const N: usize> From<[(&str, FieldKind); N]> for OwnFields {
    fn from(fields: [(&str, FieldKind); N]) -> Self {
        Self(fields.map(|(name, kind)| (name.to_owned(), kind)).into())
    }
}

impl OwnFields {
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// The fields in their order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, FieldKind)> + Clone {
        self.0.iter().map(|(name, kind)| (name.as_str(), *kind))
    }

    /// The place and the kind of the field `name`.
    pub(crate) fn find(&self, name: &str) -> Option<(usize, FieldKind)> {
        let at = self.0.iter().position(|(own, _)| own == name)?;
        Some((at, self.0[at].1))
    }

    /// The error names a condition on a field that is not one of these. No document may pass it.
    pub(crate) fn check(&self, filters: &[OwnFilter]) -> Result<(), String> {
        let is_there = |filter: &&OwnFilter| self.iter().any(|field| field == filter.field());
        filters.iter().find(|filter| !is_there(filter)).map_or(Ok(()), |filter| {
            let (name, kind) = filter.field();
            Err(format!("the filter on `{name}` is for another index: this one has no such field of the kind {kind:?}"))
        })
    }

    /// `is_taken` says of a name what it already stands for.
    pub(crate) fn validate(&self, is_taken: impl Fn(&str) -> Option<String>) -> Result<(), String> {
        if self.len() > MAX_OWN_FIELDS {
            return Err(format!(
                "`filters` has {} fields; the most is {MAX_OWN_FIELDS}",
                self.len()
            ));
        }
        for (at, (name, _)) in self.iter().enumerate() {
            if self.0[..at].iter().any(|(before, _)| before == name) {
                return Err(format!("`filters` has `{name}` twice"));
            }
            if name.is_empty() {
                return Err("field names in `filters` cannot be empty".to_owned());
            }
            // `sort` will take these: the score, and `-` before a name for the other direction.
            if name == "relevance" || name.starts_with('-') {
                return Err(format!(
                    "`filters.{name}`: a field cannot be named `relevance` or begin with `-`; rename it in your data"
                ));
            }
            if let Some(why) = is_taken(name) {
                return Err(format!("`filters.{name}`: {why}"));
            }
        }
        Ok(())
    }

    /// Checks the setting `disk_order`.
    pub(crate) fn validate_order(&self, order: &[String]) -> Result<(), String> {
        if order.len() > SORTED_BY {
            return Err(format!("`disk_order` has {} names; the most is {SORTED_BY}", order.len()));
        }
        for (at, name) in order.iter().enumerate() {
            if self.find(name).is_none() {
                let names: Vec<&str> = self.iter().map(|(name, _)| name).collect();
                return Err(if names.is_empty() {
                    format!("`disk_order` names `{name}`, but the index has no `filters`")
                } else {
                    format!(
                        "`disk_order` names `{name}`, which is not in `filters`; it takes up to {SORTED_BY} of {}",
                        names.join(", ")
                    )
                });
            }
            if order[..at].contains(name) {
                return Err(format!("`disk_order` names `{name}` twice"));
            }
        }
        Ok(())
    }
}

impl Serialize for OwnFields {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.len()))?;
        for (name, kind) in &self.0 {
            map.serialize_entry(name, kind)?;
        }
        map.end()
    }
}

/// Keeps the order, and names the field that is wrong.
impl<'de> Deserialize<'de> for OwnFields {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = OwnFields;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    r#"`filters` as an object such as { "brand": "text", "price": "number" }"#,
                )
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OwnFields, A::Error> {
                let mut fields = OwnFields::default();
                while let Some(name) = map.next_key::<String>()? {
                    if fields.len() == MAX_OWN_FIELDS {
                        return Err(A::Error::custom(format!(
                            "`filters` has more than {MAX_OWN_FIELDS} fields"
                        )));
                    }
                    let given: serde_json::Value = map.next_value()?;
                    let known = FieldKind::ALL.iter().find(|(kind, _)| given == *kind);
                    let Some(&(_, kind)) = known else {
                        return Err(A::Error::custom(format!(
                            r#"`filters.{name}` takes "text", "number", "date" or "boolean", not {given}"#
                        )));
                    };
                    if fields.find(&name).is_some() {
                        return Err(A::Error::custom(format!("`filters` has `{name}` twice")));
                    }
                    fields.0.push((name, kind));
                }
                Ok(fields)
            }
        }
        d.deserialize_map(Fields)
    }
}
