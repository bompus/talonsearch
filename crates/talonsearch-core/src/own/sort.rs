//! Asking for hits in the order of own fields.

use super::values::{span, text_of};
use super::{FieldKind, OwnFields};
use crate::mapping::kind_of;
use crate::mapping::DocRef;
use crate::several::MAX_INDEXES;
use serde_json::Value;
use std::fmt;

/// What one search can be sorted by, one after the other.
pub const MAX_SORTS: usize = 8;

/// One part of an order. [`crate::DocMapper`] makes them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OwnSort {
    pub(crate) by: SortBy,
    /// The largest first, the latest, or the last of the alphabet.
    pub(crate) descending: bool,
}

/// As a caller writes it: `price`, or `-price` for the other direction.
impl fmt::Display for OwnSort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.descending { "-" } else { "" };
        let name = if let SortBy::Field(name, _) = &self.by { name } else { "id" };
        write!(f, "{sign}{name}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum SortBy {
    /// Its name and its kind.
    Field(String, FieldKind),
    /// Only at the end, as no two documents have the same.
    Id,
}

/// A value that a page begins after. [`crate::DocMapper`] reads them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum After {
    None,
    /// As its bits.
    Number(u64),
    /// Of a field, or a text ID of one of several indexes, which that index makes an `Id`.
    Text(String),
    Id(u64),
    /// The number of the index, after the ID, which two indexes can have.
    Index(usize),
}

/// Reads `sort`: `["price", "-created_at", "id"]`. `id_name` is the caller's name of the ID. Nothing for
/// the order by relevance alone.
pub(crate) fn read_sort(
    fields: &OwnFields,
    id_name: &str,
    given: &Value,
) -> Result<Vec<OwnSort>, String> {
    let list = match given {
        Value::Array(list) => list,
        Value::String(_) => std::slice::from_ref(given),
        _ => return Err(format!("`sort` must be an array of fields, not {}", kind_of(given))),
    };
    if list.len() > MAX_SORTS {
        return Err(format!("`sort` has {} parts; the most is {MAX_SORTS}", list.len()));
    }
    let mut sorts: Vec<OwnSort> = Vec::with_capacity(list.len());
    for (at, given) in list.iter().enumerate() {
        let Value::String(given) = given else {
            return Err(format!("`sort` takes names of fields, not {}", kind_of(given)));
        };
        let (name, descending) =
            given.strip_prefix('-').map_or((given.as_str(), false), |name| (name, true));
        let is_last = at + 1 == list.len();
        if name == "relevance" || name == "id" || name == id_name {
            if !is_last {
                return Err(format!(
                    "`sort` has more after `{given}`, which leaves nothing to sort; put it last"
                ));
            }
            if name == "relevance" {
                if descending {
                    return Err("`sort` takes `relevance`, not `-relevance`".to_owned());
                }
                // It decides between equal ones anyway.
                continue;
            }
            sorts.push(OwnSort { by: SortBy::Id, descending });
            continue;
        }
        let Some((_, kind)) = fields.find(name) else {
            let names = fields.iter().map(|(name, _)| name).chain(["id", "relevance"]);
            return Err(format!(
                "`sort` names `{name}`, which is no field to sort by; it takes {}, with `-` before a name for the other direction",
                names.collect::<Vec<_>>().join(", ")
            ));
        };
        let by = SortBy::Field(name.to_owned(), kind);
        if sorts.iter().any(|sort| sort.by == by) {
            return Err(format!("`sort` has `{name}` twice"));
        }
        sorts.push(OwnSort { by, descending });
    }
    Ok(sorts)
}

/// Reads `after`: the values in `next` of the page before. `read_id` reads an ID.
pub(crate) fn read_after(
    sorts: &[OwnSort],
    given: &Value,
    js: bool,
    read_id: impl Fn(&Value) -> Result<DocRef, String>,
) -> Result<Vec<After>, String> {
    if !sorts.last().is_some_and(|sort| sort.by == SortBy::Id) {
        // Scores change with every write, so a page after one could repeat or miss documents.
        return Err("`after` needs a `sort` that ends with `id` or `-id`".to_owned());
    }
    // A hit of several indexes has the number of its index too.
    let index = |list: &[Value]| list.get(sorts.len()).and_then(Value::as_u64);
    let is_right = |list: &&Vec<Value>| {
        list.len() == sorts.len() + usize::from(index(list).is_some_and(|n| n < MAX_INDEXES as u64))
    };
    let list = given.as_array().filter(is_right).ok_or_else(|| {
        format!(
            "`after` takes the {} values that the page before has in `next`, got {given}",
            sorts.len()
        )
    })?;
    let one = |(sort, value): (&OwnSort, &Value)| match &sort.by {
        // Its number depends on the index.
        SortBy::Id if index(list).is_some() => read_id(value).map(|id| {
            if id.key.is_empty() {
                After::Id(id.id)
            } else {
                After::Text(id.key)
            }
        }),
        SortBy::Id => read_id(value).map(|id| After::Id(id.id)),
        _ if value.is_null() => Ok(After::None),
        SortBy::Field(name, FieldKind::Text) => text_of(value.clone(), js)
            .map(After::Text)
            .map_err(|why| format!("`after`: `{name}` {why}")),
        SortBy::Field(name, kind) => match span(*kind, value, js) {
            Ok(Some((first, _))) => Ok(After::Number(first.to_bits())),
            Ok(None) => Ok(After::None),
            Err(why) => Err(format!("`after`: `{name}` {why}")),
        },
    };
    let index = index(list).map(|index| Ok(After::Index(index as usize)));
    sorts.iter().zip(list).map(one).chain(index).collect()
}
