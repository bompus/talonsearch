//! Reads the body of a request that can bring a very long list, of values to filter by or of IDs. The
//! list goes into its final form in parts, so that it is never in memory as JSON values.

use crate::doc::FilterSpec;
use crate::json::{changed_number, more_digits, Any};
use crate::mapping::{kind_of, DocMapper, DocRef, MAX_FILTER_BRANCHES, MAX_FILTER_DEPTH};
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

#[derive(Debug)]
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
    /// Total branches read across `any`/`all` combinators in this filter tree.
    branches: usize,
    #[cfg(test)]
    max_part_len: usize,
}

/// What a value is.
#[derive(Clone, Copy)]
enum At<'a> {
    /// The body that starts a sync.
    Sync,
    /// A filter object: `None` at root, `Some(combinator)` inside an `any`/`all` branch, with nesting depth.
    Filter(Option<&'a str>, usize),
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
    /// An `any` / `all` combinator array of nested filter objects at nesting `depth`.
    CombinatorList(&'a str, usize),
}

struct Reader<'a, const CAREFUL: bool> {
    mapper: &'a DocMapper,
    at: At<'a>,
    found: &'a mut Found,
}

/// Reads one branch inside an `any`/`all` array into its own branch-local filter accumulator so long
/// field value lists inside combinators stay bounded to `PART` temporary JSON values.
struct CombinatorBranch<'a, const CAREFUL: bool> {
    mapper: &'a DocMapper,
    found: &'a mut Found,
    name: &'a str,
    depth: usize,
    out: &'a mut Vec<FilterSpec>,
}

impl<'de, const CAREFUL: bool> DeserializeSeed<'de> for CombinatorBranch<'_, CAREFUL> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        if self.found.branches >= MAX_FILTER_BRANCHES {
            self.found.wrong = Some(format!(
                "filter has more than {MAX_FILTER_BRANCHES} branches across `any`/`all`"
            ));
            return Err(Error::custom("a wrong value"));
        }
        self.found.branches += 1;
        let parent_filter = std::mem::take(&mut self.found.filter);
        let res = Reader::<CAREFUL> {
            mapper: self.mapper,
            at: At::Filter(Some(self.name), self.depth),
            found: self.found,
        }
        .deserialize(d);
        let branch_chunked = std::mem::replace(&mut self.found.filter, parent_filter);
        let branch_tail = res?;
        let mut branch = self.mapper.read_filter(branch_tail).map_err(|why| {
            self.found.wrong = Some(why);
            Error::custom("a wrong value")
        })?;
        branch.append(branch_chunked);
        branch.settle().map_err(|why| {
            self.found.wrong = Some(why);
            Error::custom("a wrong value")
        })?;
        if branch.is_empty() {
            self.found.wrong = Some(format!(
                "each item in filter `{}` must have at least one filter condition",
                self.name
            ));
            return Err(Error::custom("a wrong value"));
        }
        self.out.push(branch);
        Ok(())
    }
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
            At::CombinatorList(name, _) => {
                Err(self
                    .wrong(format!("filter `{name}` must be a non-empty array of filter objects")))
            }
            At::Filter(Some(name), _) => Err(self.wrong(format!(
                "each item in filter `{name}` must be a filter object, not {}",
                kind_of(&value)
            ))),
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
            At::Filter(None, _) => {
                let why = self.mapper.read_filter(Value::Array(Vec::new())).err();
                Err(self.wrong(why.unwrap_or_default()))
            }
            At::Filter(Some(name), _) => Err(self
                .wrong(format!("each item in filter `{name}` must be a filter object, not array"))),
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
            At::CombinatorList(name, depth) => {
                let mut group = Vec::new();
                while items
                    .next_element_seed(CombinatorBranch::<CAREFUL> {
                        mapper: self.mapper,
                        found: self.found,
                        name,
                        depth: depth + 1,
                        out: &mut group,
                    })?
                    .is_some()
                {}
                if group.is_empty() {
                    return Err(self.wrong(format!(
                        "filter `{name}` must be a non-empty array of filter objects"
                    )));
                }
                if name == "any" {
                    self.found.filter.push_any_group(group);
                } else {
                    for branch in group {
                        if branch.has_only_own_local() && branch.own.is_empty() {
                            if let Some(groups) = branch.any {
                                self.found.filter.extend_any_groups(*groups);
                            }
                        } else {
                            self.found.filter.push_any_group(vec![branch]);
                        }
                    }
                }
                Ok(Value::Null)
            }
            At::Field(name) | At::Named(name, _) => {
                let mut part = Vec::new();
                while let Some(value) = items.next_element_seed(self.child(At::Single(name)))? {
                    if part.len() == PART {
                        #[cfg(test)]
                        {
                            self.found.max_part_len = self.found.max_part_len.max(part.len());
                        }
                        let list = Value::Array(std::mem::take(&mut part));
                        let list = match self.at {
                            At::Named(_, key) => Map::from_iter([(key.to_owned(), list)]).into(),
                            _ => list,
                        };
                        self.take_part(name, list)?;
                    }
                    part.push(value);
                }
                #[cfg(test)]
                {
                    self.found.max_part_len = self.found.max_part_len.max(part.len());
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
                    filter = Some(fields.next_value_seed(self.child(At::Filter(None, 0)))?);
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
            At::CombinatorList(name, _) => {
                Err(self
                    .wrong(format!("filter `{name}` must be a non-empty array of filter objects")))
            }
            At::Named(name, _) | At::Single(name) => {
                Err(self.wrong(format!("`{name}` cannot have an object here")))
            }
            At::Filter(_, depth) => {
                let mut out = Map::new();
                let (mut seen_any, mut seen_all) = (false, false);
                while let Some(key) = fields.next_key::<String>()? {
                    let is_combinator =
                        (key == "any" || key == "all") && !self.mapper.has_filter(&key);
                    if is_combinator {
                        let seen = if key == "any" { &mut seen_any } else { &mut seen_all };
                        if *seen {
                            return Err(twice(&key));
                        }
                        *seen = true;
                        if depth >= MAX_FILTER_DEPTH {
                            return Err(self.wrong(format!(
                                "filter `{key}` nesting exceeds the limit of {MAX_FILTER_DEPTH} levels"
                            )));
                        }
                        fields.next_value_seed(self.child(At::CombinatorList(&key, depth)))?;
                        continue;
                    }
                    if out.contains_key(&key) {
                        return Err(twice(&key));
                    }
                    let value = fields.next_value_seed(self.child(At::Field(&key)))?;
                    out.insert(key, value);
                    // So many are wrong, and need not all be in memory for the error.
                    if out.len() > FIELDS {
                        let read = self.mapper.read_filter(Value::Object(std::mem::take(&mut out)));
                        read.map_err(|why| self.wrong(why))?;
                    }
                }
                Ok(Value::Object(out))
            }
            At::Field(name) => {
                let mut out = Map::new();
                while let Some(key) = fields.next_key::<String>()? {
                    if out.contains_key(&key) {
                        return Err(twice(&key));
                    }
                    let value = fields.next_value_seed(self.child(At::Named(name, &key)))?;
                    out.insert(key, value);
                    // So many are wrong, and need not all be in memory for the error.
                    if out.len() > NAMES {
                        self.take_part(name, std::mem::take(&mut out).into())?;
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
        settle_filters(&mut self.own)?;
        if let Some(groups) = self.any.as_deref_mut() {
            for group in groups {
                for branch in group {
                    branch.settle()?;
                }
            }
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IndexSchema;

    fn mapper() -> DocMapper {
        let schema: IndexSchema = serde_json::from_value(serde_json::json!({
            "fields": { "shop": "customer", "kind": "filter", "title": "title" }
        }))
        .unwrap();
        DocMapper::new(&schema)
    }

    #[test]
    fn nested_sync_filter_streams_long_lists_in_bounded_chunks() {
        let m = mapper();
        // More than two 4096-item chunks, with duplicates and descending order to verify settling.
        let ids: Vec<u32> = (1..=9_000u32).rev().chain(1..=500u32).collect();
        let flat_body = serde_json::to_vec(&serde_json::json!({
            "filter": { "shop": ids }
        }))
        .unwrap();
        let nested_body = serde_json::to_vec(&serde_json::json!({
            "filter": { "any": [{ "shop": ids }] }
        }))
        .unwrap();

        let flat = m.read_sync_body(&flat_body).unwrap();
        let mut found = Found::default();
        let tail = m.read_lists(&nested_body, At::Sync, &mut found).unwrap();
        assert!(
            found.max_part_len <= PART,
            "nested list exceeded chunk bound: {} > {PART}",
            found.max_part_len
        );
        assert_eq!(found.max_part_len, PART, "test list must span at least one full chunk");
        let mut nested = m.read_filter(tail).unwrap();
        nested.append(found.filter);
        nested.settle().unwrap();

        assert_eq!(nested.any_groups().len(), 1);
        assert_eq!(nested.any_groups()[0].len(), 1);
        assert_eq!(nested.any_groups()[0][0].tenant_ids, flat.tenant_ids);
        assert_eq!(nested.any_groups()[0][0].tenant_ids.as_ref().unwrap().len(), 9_000);
    }

    #[test]
    fn nested_sync_filter_enforces_shared_branch_and_depth_budgets() {
        let m = mapper();
        // 32 + 33 = 65 branches across two nested combinators exceeds the shared 64-branch budget.
        let b1: Vec<_> = (1..=32).map(|i| serde_json::json!({ "shop": i })).collect();
        let b2: Vec<_> = (33..=65).map(|i| serde_json::json!({ "shop": i })).collect();
        let over_budget = serde_json::to_vec(&serde_json::json!({
            "filter": { "any": b1, "all": b2 }
        }))
        .unwrap();
        let err = m.read_sync_body(&over_budget).unwrap_err();
        assert!(err.contains("more than 64 branches"), "unexpected error: {err}");

        // Depth 5 exceeds MAX_FILTER_DEPTH = 4.
        let too_deep = serde_json::to_vec(&serde_json::json!({
            "filter": { "any": [{ "any": [{ "any": [{ "any": [{ "any": [{ "shop": 1 }] }] }] }] }] }
        }))
        .unwrap();
        let err = m.read_sync_body(&too_deep).unwrap_err();
        assert!(err.contains("nesting exceeds the limit of 4 levels"), "unexpected error: {err}");

        // Duplicate `any` key in a sync filter is still rejected.
        let dup = br#"{"filter":{"any":[{"shop":1}],"any":[{"shop":2}]}}"#;
        assert!(m.read_sync_body(dup).is_err());
    }
}
