//! Asking for the counts of own fields, and the answer.

use super::values::{iso_text, span, Period};
use super::{FieldKind, OwnFields};
use crate::mapping::kind_of;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The most values, ranges or periods of one field in an answer.
pub const MAX_COUNTS: usize = 1000;
/// Fields that one search can count.
pub const MAX_COUNTED_FIELDS: usize = 32;
const DEFAULT_COUNTS: usize = 10;

/// What to count of an own field. [`crate::DocMapper::rewrite_search`] makes them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnCount {
    pub(crate) name: String,
    pub(crate) kind: FieldKind,
    pub(crate) limit: usize,
    pub(crate) by: By,
}

impl OwnCount {
    /// The field that is counted.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn field(&self) -> (&str, FieldKind) {
        (&self.name, self.kind)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum By {
    Value,
    /// Between these numbers, each as its bits, below the first and from the last on.
    Ranges(Vec<u64>),
    Period(Period),
}

/// How many documents of a search have each value of a field.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FieldCounts {
    /// The most common first, and equally common ones in order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<ValueCount>>,
    /// In order. For `buckets` all of them, for `every` those that have documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranges: Option<Vec<RangeCount>>,
    /// Of a number or date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lowest: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highest: Option<Value>,
    pub left_out: LeftOut,
    /// Documents of the search that have no value in the field.
    pub without_value: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValueCount {
    pub value: Value,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RangeCount {
    /// The first value of the range, or nothing for all that are lower than `to`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Value>,
    /// The first value after the range, or nothing for all from `from` on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Value>,
    pub count: u64,
}

/// What an answer does not list, because it lists only so many.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOut {
    /// Values or periods.
    pub values: u64,
    /// Documents that have none of the listed ones.
    pub documents: u64,
}

/// A text of a field as its documents have it. Yes and no are texts too.
pub(crate) fn text_value(text: &str) -> Value {
    match text {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => Value::from(text),
    }
}

/// A number of a field as its documents have it.
pub(crate) fn to_value(kind: FieldKind, number: f64) -> Value {
    match kind {
        FieldKind::Date => Value::String(iso_text(number)),
        // So that 5 is not written as 5.0, and 2^63 not in fewer digits than it has. All fit in 64 bits.
        _ if number.fract() == 0.0 && number < 0.0 => Value::from(number as i64),
        _ if number.fract() == 0.0 => Value::from(number as u64),
        _ => Value::from(number),
    }
}

/// Reads `facets`: `["brand", { "field": "brand", "limit": 50 }, { "field": "price", "buckets": [0, 20,
/// 50] }, { "field": "created_at", "every": "month" }]`.
pub(crate) fn read_counts(
    fields: &OwnFields,
    given: &Value,
    js: bool,
) -> Result<Vec<OwnCount>, String> {
    let Value::Array(list) = given else {
        return Err(format!("`facets` must be an array of fields, not {}", kind_of(given)));
    };
    if list.len() > MAX_COUNTED_FIELDS {
        return Err(format!(
            "`facets` has {} fields; the most is {MAX_COUNTED_FIELDS}",
            list.len()
        ));
    }
    let mut found: Vec<OwnCount> = Vec::with_capacity(list.len());
    for given in list {
        let count = read_count(fields, given, js)?;
        if found.iter().any(|other| other.name == count.name) {
            return Err(format!("`facets` has `{}` twice", count.name));
        }
        found.push(count);
    }
    Ok(found)
}

fn read_count(fields: &OwnFields, given: &Value, js: bool) -> Result<OwnCount, String> {
    let name = match given {
        Value::String(name) => name,
        Value::Object(given) => match given.get("field") {
            Some(Value::String(name)) => name,
            _ => return Err("a facet needs the name of a field in `field`".to_owned()),
        },
        _ => {
            return Err(format!(
                "a facet is the name of a field or an object with `field`, not {}",
                kind_of(given)
            ))
        }
    };
    let Some((_, kind)) = fields.find(name) else {
        let names: Vec<&str> = fields.iter().map(|(name, _)| name).collect();
        return Err(if names.is_empty() {
            format!("facet `{name}`: the index has no `filter`, `number` or `date` in `fields`, which are the ones to count")
        } else {
            format!("facet `{name}` is no field to count; those are {}", names.join(", "))
        });
    };
    let mut count = OwnCount { name: name.clone(), kind, limit: DEFAULT_COUNTS, by: By::Value };
    let Value::Object(given) = given else { return Ok(count) };
    for (key, value) in given {
        match key.as_str() {
            "field" => {}
            "limit" => {
                let limit = value.as_u64().filter(|n| (1..=MAX_COUNTS as u64).contains(n));
                count.limit = limit.ok_or_else(|| {
                    format!("facet `{name}`: `limit` must be 1 to {MAX_COUNTS}, got {value}")
                })? as usize;
            }
            "buckets" if kind.has_ranges() => {
                let edges = value.as_array().filter(|e| (1..MAX_COUNTS).contains(&e.len()));
                let edges = edges.ok_or_else(|| {
                    format!(
                        "facet `{name}`: `buckets` must be an array of 1 to {} values",
                        MAX_COUNTS - 1
                    )
                })?;
                let read = |edge: &Value| match span(kind, edge, js) {
                    Ok(Some((first, _))) => Ok(first),
                    Ok(None) => Err(format!("facet `{name}`: a bucket cannot be empty")),
                    Err(why) => Err(format!("facet `{name}` {why}")),
                };
                let edges = edges.iter().map(read).collect::<Result<Vec<f64>, _>>()?;
                if !edges.is_sorted_by(|a, b| a < b) {
                    return Err(format!("facet `{name}`: `buckets` must rise"));
                }
                count.by = By::Ranges(edges.into_iter().map(f64::to_bits).collect());
            }
            "every" if kind == FieldKind::Date => {
                let period = serde_json::from_value(value.clone()).map_err(|_| {
                    format!(
                        "facet `{name}`: `every` takes \"hour\", \"day\", \"week\", \"month\", \"quarter\" or \"year\", not {value}"
                    )
                })?;
                (count.by, count.limit) = (By::Period(period), MAX_COUNTS);
            }
            _ => {
                let more = match kind {
                    FieldKind::Date => ", `buckets` or `every`",
                    FieldKind::Number => " or `buckets`",
                    FieldKind::Text => "",
                };
                return Err(format!("facet `{name}` takes `field`, `limit`{more}, not `{key}`"));
            }
        }
    }
    if given.contains_key("every") && given.contains_key("buckets") {
        return Err(format!("facet `{name}` has both `buckets` and `every`; choose one"));
    }
    if let Some(limit) = given.get("limit").and_then(Value::as_u64) {
        count.limit = limit as usize;
    }
    if given.contains_key("limit") && matches!(count.by, By::Ranges(_)) {
        return Err(format!("facet `{name}`: `buckets` are all in the answer, without a `limit`"));
    }
    Ok(count)
}
