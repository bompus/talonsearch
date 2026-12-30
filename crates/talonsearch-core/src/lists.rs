//! Reads the body of a request that can bring a very long list, of values to filter by or of IDs. The
//! list goes into its final form in parts, so that it is never in memory as JSON values.

use crate::doc::FilterSpec;
use crate::json::{changed_number, more_digits, Any};
use crate::mapping::{kind_of, DocMapper, DocRef};
use crate::own::{merge_filters, settle_filters, MAX_OWN_FIELDS};
use serde::de::{DeserializeSeed, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserializer;
use serde_json::{Map, Value};
use std::fmt;

/// The most values of a list that are JSON values at a time.
const PART: usize = 4096;

/// More than the names that a condition can have, so one of so many is a wrong one.
const NAMES: usize = 8;

/// The same for the names in a filter.
const FIELDS: usize = MAX_OWN_FIELDS + 32;

impl DocMapper {
    /// Reads the body that starts a sync: `{"filter": {..}}`. Without a filter, it is about all documents.
    pub fn read_sync_body(&self, raw: &[u8]) -> Result<FilterSpec, String> {
        let mut found = Found::default();
        let filter = self.read_lists(raw, At::Sync, &mut found).map_err(|why| match why {
            Why::Json(e) => format!("invalid sync body: {e}. Expected {{\"filter\":{{...}}}}"),
            Why::Value(why) => why,
        })?;
        let mut filter = self.read_filter(filter)?;
        filter.append(found.filter);
        filter.settle()?;
        Ok(filter)
    }

    /// Reads a list of IDs, or an object that has it as `ids`.
    pub fn read_ids_body(&self, raw: &[u8]) -> Result<Vec<DocRef>, String> {
        let mut found = Found::default();
        self.read_lists(raw, At::Ids, &mut found).map_err(|why| match why {
            Why::Json(e) => format!("invalid JSON: {e}. Expected {{\"ids\":[...]}}"),
            Why::Value(why) => why,
        })?;
        Ok(found.ids)
    }

    fn read_lists(&self, raw: &[u8], at: At<'_>, found: &mut Found) -> Result<Value, Why> {
        let first = self.read_once::<false>(raw, at, found);
        if first.is_ok() || found.wrong.is_some() {
            return first.map_err(|e| found.wrong.take().map_or(Why::Json(e), Why::Value));
        }
        // As `read_json` does: the names of repeated fields are only for a text that is wrong.
        if let Some(number) = changed_number(raw) {
            return Err(Why::Json(Error::custom(more_digits(number))));
        }
        *found = Found::default();
        self.read_once::<true>(raw, at, found)
            .map_err(|e| found.wrong.take().map_or(Why::Json(e), Why::Value))
    }

    fn read_once<const CAREFUL: bool>(
        &self,
        raw: &[u8],
        at: At<'_>,
        found: &mut Found,
    ) -> serde_json::Result<Value> {
        let mut text = serde_json::Deserializer::from_slice(raw);
        let value = Reader::<CAREFUL> { mapper: self, at, found }.deserialize(&mut text)?;
        text.end().map(|()| value)
    }
}

enum Why {
    Json(serde_json::Error),
    /// The JSON is right, and a value in it is not. Says so without its place.
    Value(String),
}

/// What was read so far.
#[derive(Default)]
struct Found {
    /// From the parts of long lists. The last part of each stays in the JSON value.
    filter: FilterSpec,
    ids: Vec<DocRef>,
    /// Why a value cannot be taken.
    wrong: Option<String>,
}

/// What a value is.
#[derive(Clone, Copy)]
enum At<'a> {
    /// The body that starts a sync.
    Sync,
    /// Its filter.
    Filter,
    /// What the filter wants of a field.
    Field(&'a str),
    /// The same under a name such as `not`.
    Named(&'a str, &'a str),
    /// A list of IDs, or an object with them in `ids`.
    Ids,
    /// The list in that object.
    IdList,
    /// A value in a list, or next to one.
    Single(&'a str),
    /// An `any` / `all` combinator array of nested filter objects.
    CombinatorList(&'a str),
    /// A nested filter object inside an `any` / `all` combinator.
    CombinatorFilter,
    /// Any JSON value inside a combinator branch (preserving duplicate-field detection).
    CombinatorValue,
}

struct Reader<'a, const CAREFUL: bool> {
    mapper: &'a DocMapper,
    at: At<'a>,
    found: &'a mut Found,
}

impl<const CAREFUL: bool> Reader<'_, CAREFUL> {
    fn child<'b>(&'b mut self, at: At<'b>) -> Reader<'b, CAREFUL> {
        Reader { mapper: self.mapper, at, found: self.found }
    }

    fn wrong<E: Error>(&mut self, why: String) -> E {
        self.found.wrong = Some(why);
        E::custom("a wrong value")
    }

    /// Takes a part of what the filter wants of the field `name`.
    fn take_part<E: Error>(&mut self, name: &str, part: Value) -> Result<(), E> {
        let read =
            self.mapper.read_filter(Value::Object(Map::from_iter([(name.to_owned(), part)])));
        read.map(|part| self.found.filter.append(part)).map_err(|why| self.wrong(why))
    }

    /// A value that is not a list or an object.
    fn single<E: Error>(mut self, value: Value) -> Result<Value, E> {
        match self.at {
            At::Sync => Err(E::custom(format!("expected an object, got {}", kind_of(&value)))),
            At::Ids | At::IdList => {
                Err(self.wrong(format!("expected an array of IDs, got {}", kind_of(&value))))
            }
            _ => Ok(value),
        }
    }
}

impl<'de, const CAREFUL: bool> DeserializeSeed<'de> for Reader<'_, CAREFUL> {
    type Value = Value;

    #[inline]
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de, const CAREFUL: bool> Visitor<'de> for Reader<'_, CAREFUL> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_bool<E: Error>(self, v: bool) -> Result<Value, E> {
        self.single(Any::<CAREFUL>.visit_bool(v)?)
    }

    #[inline]
    fn visit_i64<E: Error>(self, v: i64) -> Result<Value, E> {
        self.single(Any::<CAREFUL>.visit_i64(v)?)
    }

    #[inline]
    fn visit_u64<E: Error>(self, v: u64) -> Result<Value, E> {
        self.single(Any::<CAREFUL>.visit_u64(v)?)
    }

    fn visit_f64<E: Error>(self, v: f64) -> Result<Value, E> {
        self.single(Any::<CAREFUL>.visit_f64(v)?)
    }

    #[inline]
    fn visit_str<E: Error>(self, v: &str) -> Result<Value, E> {
        self.single(Any::<CAREFUL>.visit_str(v)?)
    }

    fn visit_unit<E: Error>(self) -> Result<Value, E> {
        self.single(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut items: A) -> Result<Value, A::Error> {
        match self.at {
            At::Sync => Err(A::Error::custom("expected an object, got an array")),
            At::Filter => {
                let why = self.mapper.read_filter(Value::Array(Vec::new())).err();
                Err(self.wrong(why.unwrap_or_default()))
            }
            At::Single(name) => Err(self.wrong(format!("`{name}` cannot have a list here"))),
            At::Ids | At::IdList => {
                while let Some(id) = items.next_element_seed(self.child(At::Single("ids")))? {
                    match self.mapper.parse_ref(&id) {
                        Ok(id) => self.found.ids.push(id),
                        Err(why) => return Err(self.wrong(why)),
                    }
                }
                Ok(Value::Null)
            }
            At::CombinatorList(name) => {
                let mut part = Vec::new();
                while let Some(value) = items.next_element_seed(self.child(At::CombinatorFilter))? {
                    if part.len() >= 64 {
                        return Err(self.wrong(format!(
                            "filter has more than 64 branches across `any`/`all` (in `{name}`)"
                        )));
                    }
                    part.push(value);
                }
                Ok(Value::Array(part))
            }
            At::CombinatorFilter | At::CombinatorValue => {
                let mut part = Vec::new();
                while let Some(value) = items.next_element_seed(self.child(At::CombinatorValue))? {
                    part.push(value);
                }
                Ok(Value::Array(part))
            }
            At::Field(name) | At::Named(name, _) => {
                let mut part = Vec::new();
                while let Some(value) = items.next_element_seed(self.child(At::Single(name)))? {
                    if part.len() == PART {
                        let list = Value::Array(std::mem::take(&mut part));
                        let list = match self.at {
                            At::Named(_, key) => Map::from_iter([(key.to_owned(), list)]).into(),
                            _ => list,
                        };
                        self.take_part(name, list)?;
                    }
                    part.push(value);
                }
                Ok(Value::Array(part))
            }
        }
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut fields: A) -> Result<Value, A::Error> {
        let twice = |name: &str| {
            A::Error::custom(if CAREFUL {
                format!("duplicate field `{name}`")
            } else {
                "duplicate field".to_owned()
            })
        };
        match self.at {
            At::Sync => {
                let mut filter = None;
                while let Some(name) = fields.next_key::<String>()? {
                    if name != "filter" {
                        let why = format!("unknown field `{name}`, expected `filter`");
                        return Err(A::Error::custom(why));
                    }
                    if filter.is_some() {
                        return Err(twice(&name));
                    }
                    filter = Some(fields.next_value_seed(self.child(At::Filter))?);
                }
                Ok(filter.unwrap_or_else(|| Map::new().into()))
            }
            At::Ids => {
                let mut has_ids = false;
                while let Some(name) = fields.next_key::<String>()? {
                    if name != "ids" {
                        fields.next_value::<IgnoredAny>()?;
                        continue;
                    }
                    if has_ids {
                        return Err(twice(&name));
                    }
                    has_ids = true;
                    fields.next_value_seed(self.child(At::IdList))?;
                }
                if !has_ids {
                    return Err(self.wrong("missing `ids`. Expected {\"ids\":[...]}".to_owned()));
                }
                Ok(Value::Null)
            }
            At::IdList => Err(self.wrong("expected an array of IDs, got an object".to_owned())),
            At::CombinatorList(_) | At::CombinatorValue => {
                let mut out = Map::new();
                while let Some(key) = fields.next_key::<String>()? {
                    if out.contains_key(&key) {
                        return Err(twice(&key));
                    }
                    let value = fields.next_value_seed(self.child(At::CombinatorValue))?;
                    out.insert(key, value);
                }
                Ok(Value::Object(out))
            }
            At::CombinatorFilter => {
                let mut out = Map::new();
                while let Some(key) = fields.next_key::<String>()? {
                    if out.contains_key(&key) {
                        return Err(twice(&key));
                    }
                    let at = if (key == "any" || key == "all") && !self.mapper.has_filter(&key) {
                        At::CombinatorList(&key)
                    } else {
                        At::CombinatorValue
                    };
                    let value = fields.next_value_seed(self.child(at))?;
                    out.insert(key, value);
                }
                Ok(Value::Object(out))
            }
            At::Named(name, _) | At::Single(name) => {
                Err(self.wrong(format!("`{name}` cannot have an object here")))
            }
            At::Filter | At::Field(_) => {
                let mut out = Map::new();
                while let Some(key) = fields.next_key::<String>()? {
                    if out.contains_key(&key) {
                        return Err(twice(&key));
                    }
                    let at = match self.at {
                        At::Field(name) => At::Named(name, &key),
                        _ if (key == "any" || key == "all") && !self.mapper.has_filter(&key) => {
                            At::CombinatorList(&key)
                        }
                        _ => At::Field(&key),
                    };
                    let value = fields.next_value_seed(self.child(at))?;
                    out.insert(key, value);
                    // So many are wrong, and need not all be in memory for the error.
                    match self.at {
                        At::Field(name) if out.len() > NAMES => {
                            self.take_part(name, std::mem::take(&mut out).into())?;
                        }
                        At::Filter if out.len() > FIELDS => {
                            let read =
                                self.mapper.read_filter(Value::Object(std::mem::take(&mut out)));
                            read.map_err(|why| self.wrong(why))?;
                        }
                        _ => {}
                    }
                }
                Ok(Value::Object(out))
            }
        }
    }
}

impl FilterSpec {
    /// Adds the values in the lists of `more`, which are about the same fields.
    fn append(&mut self, more: Self) {
        fn join<T: Ord>(list: &mut Option<Vec<T>>, more: Option<Vec<T>>) {
            let Some(more) = more else { return };
            match list {
                Some(list) => add_all(list, more),
                None => *list = Some(more),
            }
        }
        join(&mut self.tenant_ids, more.tenant_ids);
        if let Some(more_ids) = more.id_filter {
            let dst = self.id_filter_mut();
            join(&mut dst.ids, more_ids.ids);
            join(&mut dst.exclude_ids, more_ids.exclude_ids);
            join(&mut dst.id_keys, more_ids.id_keys);
            join(&mut dst.exclude_id_keys, more_ids.exclude_id_keys);
        }
        if let Some(groups) = more.any {
            self.extend_any_groups(*groups);
        }
        merge_filters(&mut self.own, more.own);
    }
}

impl FilterSpec {
    /// Ends the work of `append`: every list is in order, has a value once, and takes no more memory than
    /// it needs. A filter can be kept for as long as a sync takes.
    fn settle(&mut self) -> Result<(), String> {
        self.tenant_ids.iter_mut().for_each(settle);
        if let Some(ref mut idf) = self.id_filter {
            idf.ids.iter_mut().for_each(settle);
            idf.exclude_ids.iter_mut().for_each(settle);
            idf.id_keys.iter_mut().for_each(settle);
            idf.exclude_id_keys.iter_mut().for_each(settle);
        }
        settle_filters(&mut self.own)
    }
}

/// Adds `more` to a list that is about to be sorted. Values that are there already go away before the
/// list gets a larger place.
pub(crate) fn add_all<T: Ord>(list: &mut Vec<T>, mut more: Vec<T>) {
    if more.len() > list.len() {
        std::mem::swap(list, &mut more);
    }
    if list.len() + more.len() > list.capacity() {
        list.sort_unstable();
        list.dedup();
        if list.len() + more.len() > list.capacity() / 2 {
            list.reserve(list.len().max(more.len()));
        }
    }
    list.append(&mut more);
}

pub(crate) fn settle<T: Ord>(list: &mut Vec<T>) {
    list.sort_unstable();
    list.dedup();
    list.shrink_to_fit();
}
