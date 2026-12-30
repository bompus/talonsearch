//! What a search asks of the caller's own fields.

use super::values::{self, span, text_of, Values};
use super::{Few, FieldKind, OwnCount, MAX_VALUES_PER_FIELD};
use crate::json::{Key, Wish};
use crate::lists::{add_all, settle};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

/// Which documents a condition lets through, by their values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum How {
    /// Those with one of the wanted values.
    Any,
    /// Those with all of them.
    All,
    /// Those with none of them, also when they have no value.
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Wanted {
    Texts(OneOrMore<String>),
    /// From a number up to and including another one, each as its bits: JSON has no infinity, and
    /// filters are compared.
    Numbers(OneOrMore<(u64, u64)>),
}

impl Wanted {
    /// How many values or ranges it names.
    fn count(&self) -> usize {
        match self {
            Self::Texts(texts) => texts.len(),
            Self::Numbers(spans) => spans.len(),
        }
    }

    /// Each value of `all` is a look of its own, and no document has more.
    fn check_count(&self, how: How) -> Result<(), String> {
        let count = self.count();
        if how == How::All && count > MAX_VALUES_PER_FIELD {
            return Err(format!(
                "has {count} different values in `all`; the most is {MAX_VALUES_PER_FIELD}"
            ));
        }
        Ok(())
    }
}

/// A list in order, with each value once. Most have one, and need no memory of their own for it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum OneOrMore<T> {
    One(T),
    /// None, or more than one.
    Many(Vec<T>),
}

impl<T: Ord> From<Vec<T>> for OneOrMore<T> {
    fn from(mut list: Vec<T>) -> Self {
        crate::sort::unstable(&mut list);
        list.dedup();
        match <[T; 1]>::try_from(list) {
            Ok([one]) => Self::One(one),
            Err(list) => Self::Many(list),
        }
    }
}

impl<T: Ord> OneOrMore<T> {
    fn into_list(self) -> Vec<T> {
        match self {
            Self::One(one) => vec![one],
            Self::Many(list) => list,
        }
    }

    fn append(&mut self, more: Self) {
        let mut list = std::mem::replace(self, Self::Many(Vec::new())).into_list();
        add_all(&mut list, more.into_list());
        *self = Self::Many(list);
    }

    fn settle(&mut self) {
        if let Self::Many(list) = self {
            settle(list);
            if list.len() == 1 {
                *self = Self::One(list.remove(0));
            }
        }
    }
}

impl<T> Deref for OneOrMore<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match self {
            Self::One(one) => std::slice::from_ref(one),
            Self::Many(list) => list,
        }
    }
}

/// One condition on a field of the caller's own. [`crate::DocMapper::read_filter`] makes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnFilter {
    name: Arc<str>,
    kind: FieldKind,
    how: How,
    wanted: Wanted,
}

/// Every segment looks for a filter among those that it keeps. What is wanted tells nearly all of them apart, and
/// comparing them looks at all.
impl Hash for OwnFilter {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.wanted.hash(state);
    }
}

/// Every value there is.
const ANY_VALUE: (f64, f64) = (f64::NEG_INFINITY, f64::INFINITY);

impl OwnFilter {
    /// Lets through the documents with one of the values that were counted.
    pub(super) fn any_text(of: &OwnCount, texts: impl Iterator<Item = String>) -> Self {
        Self::any(of, Wanted::Texts(texts.collect::<Vec<_>>().into()))
    }

    /// As `any_text`, for numbers from one up to and including another.
    pub(super) fn any_number(of: &OwnCount, spans: impl Iterator<Item = (f64, f64)>) -> Self {
        Self::any(of, numbers(spans))
    }

    fn any(of: &OwnCount, wanted: Wanted) -> Self {
        Self { name: of.name.as_str().into(), kind: of.kind, how: How::Any, wanted }
    }

    /// Whether it lets through all but some documents.
    pub(crate) const fn is_exclusion(&self) -> bool {
        matches!(self.how, How::None)
    }

    /// The name of the field that it is about.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The field that it is about. Its place differs between indexes, so everything looks for these.
    pub(crate) fn field(&self) -> (&str, FieldKind) {
        (&self.name, self.kind)
    }

    /// Steps of a search to compare a document with it.
    pub(crate) fn steps(&self) -> u32 {
        // `all` looks for each value in the document, the others for each value of that in the list.
        1 + if self.how == How::All { (self.wanted.count() / 16) as u32 } else { 0 }
    }

    /// About how much memory it takes.
    pub(crate) fn size(&self) -> usize {
        let wanted = match &self.wanted {
            Wanted::Texts(texts) => texts.iter().map(|t| size_of::<String>() + t.len()).sum(),
            Wanted::Numbers(spans) => size_of_val(&**spans),
        };
        size_of::<Self>() + self.name.len() + wanted
    }

    /// Whether a document with these extra fields passes. Reads them again for every call, so
    /// this is only for documents that are not in a table yet.
    pub(crate) fn passes(&self, extra: &Map<String, Value>) -> bool {
        let values = values::read(self.kind, extra.get(&*self.name).unwrap_or(&Value::Null), false);
        match values {
            Ok(Values::Texts(texts)) => {
                let places: Vec<f64> = (0..texts.len()).map(|at| at as f64).collect();
                let find = |text: &str| texts.binary_search_by(|t| (**t).cmp(text)).ok();
                Check::new(self, find).passes(&places)
            }
            Ok(Values::Numbers(numbers)) => Check::new(self, |_| None).passes(&numbers),
            Err(_) => false,
        }
    }
}

/// A condition on the numbers of one table or segment.
#[derive(Debug)]
pub(crate) struct Check {
    how: How,
    /// In order and apart, but for `All`.
    pub(super) spans: Vec<(f64, f64)>,
}

/// A text that no document has. No number is in this.
const NOWHERE: (f64, f64) = (f64::NAN, f64::NAN);

#[cfg(test)]
thread_local! {
    /// How many values `all` was compared with.
    static LOOKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl Check {
    /// `find` gives the number that stands for a text.
    pub(super) fn new(filter: &OwnFilter, find: impl Fn(&str) -> Option<usize>) -> Self {
        let mut spans: Vec<(f64, f64)> = match &filter.wanted {
            Wanted::Texts(texts) => {
                let place = |text: &String| find(text).map_or(NOWHERE, |at| (at as f64, at as f64));
                texts.iter().map(place).collect()
            }
            Wanted::Numbers(spans) => {
                spans.iter().map(|&(a, b)| (f64::from_bits(a), f64::from_bits(b))).collect()
            }
        };
        if filter.how != How::All {
            spans.retain(|(from, to)| from <= to);
            crate::sort::unstable_by(&mut spans, |a, b| a.0.total_cmp(&b.0));
            spans.dedup_by(|next, kept| {
                let touch = next.0 <= kept.1;
                if touch {
                    kept.1 = kept.1.max(next.1);
                }
                touch
            });
        }
        Self { how: filter.how, spans }
    }

    /// Steps of a search to compare a document with it. None when it only goes through the values of that.
    pub(super) fn steps(&self) -> u32 {
        if self.wants_all() {
            (self.spans.len() / 16) as u32
        } else {
            0
        }
    }

    /// For a field that is not there. No document passes.
    pub(super) const fn nothing() -> Self {
        Self { how: How::Any, spans: Vec::new() }
    }

    /// The condition to have a number in one of `spans`, which are in order and apart.
    pub(super) const fn any_of(spans: Vec<(f64, f64)>) -> Self {
        Self { how: How::Any, spans }
    }

    pub(super) fn without_value() -> Self {
        Self { how: How::None, spans: vec![ANY_VALUE] }
    }

    /// Whether it lets through those that `has_any` is wrong for.
    pub(super) const fn is_exclusion(&self) -> bool {
        matches!(self.how, How::None)
    }

    pub(super) const fn wants_all(&self) -> bool {
        matches!(self.how, How::All)
    }

    /// Whether the number is one that is wanted. Not for `All`.
    #[inline]
    pub(super) fn wants(&self, number: f64) -> bool {
        if let [(from, to)] = self.spans[..] {
            return from <= number && number <= to;
        }
        let after = self.spans.partition_point(|&(from, _)| from <= number);
        after > 0 && number <= self.spans[after - 1].1
    }

    /// Whether a document with these values passes.
    #[inline]
    pub(crate) fn passes(&self, values: &[f64]) -> bool {
        match self.how {
            How::Any => values.iter().any(|&value| self.wants(value)),
            How::None => !values.iter().any(|&value| self.wants(value)),
            How::All => {
                // Of texts in memory, the places are not in order.
                let mut in_order = Cow::Borrowed(values);
                if !values.is_sorted() {
                    crate::sort::unstable_by(in_order.to_mut(), f64::total_cmp);
                }
                self.spans.iter().all(|&(from, to)| {
                    let is_before = |value: &f64| {
                        #[cfg(test)]
                        LOOKS.set(LOOKS.get() + 1);
                        *value < from
                    };
                    in_order.get(in_order.partition_point(is_before)).is_some_and(|&v| v <= to)
                })
            }
        }
    }
}

/// Adds conditions that parts of longer lists gave. `settle_filters` ends this.
pub(crate) fn merge_filters(filters: &mut Few<OwnFilter>, more: Few<OwnFilter>) {
    for new in more {
        let is_part = |f: &&mut OwnFilter| f.how == new.how && f.name == new.name;
        let same =
            filters.iter_mut().filter(is_part).find_map(|f| match (&mut f.wanted, &new.wanted) {
                (Wanted::Texts(_), Wanted::Texts(_)) | (Wanted::Numbers(_), Wanted::Numbers(_)) => {
                    Some(&mut f.wanted)
                }
                _ => None,
            });
        match (same, new.wanted) {
            (Some(Wanted::Texts(list)), Wanted::Texts(more)) => list.append(more),
            (Some(Wanted::Numbers(list)), Wanted::Numbers(more)) => list.append(more),
            (_, wanted) => filters.extend([OwnFilter { wanted, ..new }]),
        }
    }
}

/// Puts the values of each condition in order, as `read_filter` does.
pub(crate) fn settle_filters(filters: &mut Few<OwnFilter>) -> Result<(), String> {
    for filter in filters.iter_mut() {
        match &mut filter.wanted {
            Wanted::Texts(list) => list.settle(),
            Wanted::Numbers(list) => list.settle(),
        }
        filter
            .wanted
            .check_count(filter.how)
            .map_err(|why| format!("filter `{}` {why}", filter.name))?;
    }
    Ok(())
}

/// Reads what a filter wants of the field `name`: a value, a list of which one is enough, or an
/// object with `all`, `not`, `min`, `max` and `exists`, of which all must hold. Adds the conditions to `out`.
pub(crate) fn read_filter(
    name: &Arc<str>,
    kind: FieldKind,
    given: Wish,
    js: bool,
    out: &mut Vec<OwnFilter>,
) -> Result<(), String> {
    let read = Reading { kind, js };
    let add = |how, wanted| out.push(OwnFilter { name: Arc::clone(name), kind, how, wanted });
    read.conditions(given, add).map_err(|why| format!("filter `{name}` {why}"))
}

struct Reading {
    kind: FieldKind,
    js: bool,
}

impl Reading {
    fn conditions(&self, given: Wish, mut add: impl FnMut(How, Wanted)) -> Result<(), String> {
        let given = match given {
            Wish::All(given) => given,
            Wish::One(value) => {
                add(How::Any, self.wanted(value)?);
                return Ok(());
            }
        };
        if given.is_empty() {
            return Err(self.takes());
        }
        let (mut min, mut max) = (None, None);
        for (key, value) in given {
            match key {
                Key::All => {
                    if matches!(&value, Value::Array(list) if list.is_empty()) {
                        return Err("needs at least one value in `all`".to_owned());
                    }
                    let all = self.wanted(value)?;
                    all.check_count(How::All)?;
                    add(How::All, all);
                }
                Key::Not => add(How::None, self.wanted(value)?),
                Key::Exists => {
                    let Value::Bool(exists) = value else {
                        return Err(format!("takes true or false for `exists`, not {value}"));
                    };
                    let how = if exists { How::Any } else { How::None };
                    add(how, one_span(ANY_VALUE));
                }
                Key::Min if self.kind.has_ranges() => min = Some(value),
                Key::Max if self.kind.has_ranges() => max = Some(value),
                _ => return Err(self.takes()),
            }
        }
        if min.is_none() && max.is_none() {
            return Ok(());
        }
        let end = |value: Option<Value>| value.map(|value| self.span(&value)).transpose();
        let from = end(min)?.map_or(ANY_VALUE.0, |span| span.0);
        let to = end(max)?.map_or(ANY_VALUE.1, |span| span.1);
        add(How::Any, one_span((from, to)));
        Ok(())
    }

    fn takes(&self) -> String {
        let range = if self.kind.has_ranges() { ", {\"min\": .., \"max\": ..}" } else { "" };
        format!(
            "takes a value, an array of values{range}, {{\"all\": [..]}}, {{\"not\": [..]}} or {{\"exists\": true}}"
        )
    }

    fn wanted(&self, value: Value) -> Result<Wanted, String> {
        let is_text = self.kind == FieldKind::Text;
        Ok(match value {
            Value::Array(list) if is_text => {
                let texts = list.into_iter().map(|v| self.text(v));
                Wanted::Texts(texts.collect::<Result<Vec<_>, _>>()?.into())
            }
            Value::Array(list) => {
                numbers(list.iter().map(|v| self.span(v)).collect::<Result<Vec<_>, _>>()?)
            }
            value if is_text => Wanted::Texts(OneOrMore::One(self.text(value)?)),
            value => one_span(self.span(&value)?),
        })
    }

    fn text(&self, value: Value) -> Result<String, String> {
        if value.is_null() || value == "" {
            return Err(empty(&value));
        }
        text_of(value, self.js)
    }

    fn span(&self, value: &Value) -> Result<(f64, f64), String> {
        if value.is_null() {
            return Err(empty(value));
        }
        span(self.kind, value, self.js)?.ok_or_else(|| empty(value))
    }
}

/// Reading it as "no filter" would find too much when a caller's variable is empty.
fn empty(value: &Value) -> String {
    let what = if value.is_null() { "null" } else { "an empty text" };
    format!("cannot be {what}; {{\"exists\": false}} finds the documents without a value")
}

fn numbers(spans: impl IntoIterator<Item = (f64, f64)>) -> Wanted {
    Wanted::Numbers(spans.into_iter().map(bits_of).collect::<Vec<_>>().into())
}

const fn one_span(span: (f64, f64)) -> Wanted {
    Wanted::Numbers(OneOrMore::One(bits_of(span)))
}

const fn bits_of((from, to): (f64, f64)) -> (u64, u64) {
    (from.to_bits(), to.to_bits())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields::FieldList;
    use serde::Deserialize;
    use serde_json::json;

    fn fields() -> crate::own::OwnFields {
        let fields =
            [("tags", "filter"), ("price", "number"), ("made", "date"), ("sold", "filter")];
        FieldList::new(fields).unwrap().own
    }

    fn read(name: &str, given: &Value) -> Result<Vec<OwnFilter>, String> {
        let mut found = Vec::new();
        let fields = fields();
        let (name, kind) = fields.named(name).unwrap();
        let given = Wish::deserialize(given).unwrap();
        read_filter(name, kind, given, false, &mut found).map(|()| found)
    }

    #[test]
    fn a_document_passes_when_every_condition_holds() {
        let doc = json!({"tags": ["new", "sale"], "price": 12.5, "made": "2026-03-01T09:30:00Z", "sold": false});
        let none = json!({"title": "x"});
        for (name, given, passes, none_passes) in [
            ("tags", json!("sale"), true, false),
            ("tags", json!(["old", "sale"]), true, false),
            ("tags", json!([]), false, false),
            ("tags", json!({"all": ["sale", "new"]}), true, false),
            ("tags", json!({"all": ["sale", "old"]}), false, false),
            ("tags", json!({"not": "old"}), true, true),
            ("tags", json!({"not": ["old", "new"]}), false, true),
            ("tags", json!({"not": []}), true, true),
            ("tags", json!({"all": ["sale"], "not": ["new"]}), false, false),
            ("tags", json!({"exists": true}), true, false),
            ("tags", json!({"exists": false}), false, true),
            ("price", json!(12.5), true, false),
            ("price", json!("12.50"), true, false),
            ("price", json!({"min": 12.5}), true, false),
            ("price", json!({"min": 12.6}), false, false),
            ("price", json!({"min": 10, "max": 12}), false, false),
            ("price", json!({"min": 20, "max": 10}), false, false),
            ("price", json!({"min": 10, "max": 20, "not": 12.5}), false, false),
            ("made", json!("2026-03-01"), true, false),
            ("made", json!({"max": "2026-02"}), false, false),
            ("made", json!({"max": "2026-03"}), true, false),
            ("made", json!(["2025", "2026"]), true, false),
            ("sold", json!(false), true, false),
            ("sold", json!([true]), false, false),
        ] {
            let found = read(name, &given).unwrap();
            let check = |doc: &Value| found.iter().all(|f| f.passes(doc.as_object().unwrap()));
            assert_eq!((check(&doc), check(&none)), (passes, none_passes), "{name}: {given}");
        }
    }

    #[test]
    fn errors_name_the_field_and_what_it_takes() {
        for (name, given, wanted) in [
            (
                "tags",
                json!({"min": 1}),
                "filter `tags` takes a value, an array of values, {\"all\"",
            ),
            (
                "price",
                json!({"from": 1}),
                "filter `price` takes a value, an array of values, {\"min\"",
            ),
            ("tags", json!({}), "filter `tags` takes a value"),
            ("tags", json!({"all": []}), "filter `tags` needs at least one value in `all`"),
            ("tags", json!(null), "filter `tags` cannot be null; {\"exists\": false}"),
            ("tags", json!([""]), "filter `tags` cannot be an empty text"),
            ("tags", json!({"exists": 1}), "filter `tags` takes true or false for `exists`, not 1"),
            ("price", json!("cheap"), "filter `price` must be a number, got \"cheap\""),
            ("price", json!({"min": null}), "filter `price` cannot be null"),
            ("price", json!(""), "filter `price` cannot be an empty text"),
            ("made", json!("soon"), "filter `made` must be a date, got \"soon\""),
            ("made", json!(2026), "filter `made` must be a date, got 2026; a number is"),
        ] {
            let error = read(name, &given).unwrap_err();
            assert!(error.starts_with(wanted), "{given}: {error}");
        }
    }

    #[test]
    fn equal_filters_are_written_alike() {
        let same = |a: Value, b: Value| assert_eq!(read("tags", &a), read("tags", &b));
        same(json!(["b", "a", "b"]), json!(["a", "b"]));
        same(json!("a"), json!(["a"]));
        assert_eq!(read("price", &json!([2, 1.0])), read("price", &json!([1, 2.0, 2])));
    }
    /// A document with as many values as it can have, which are all wanted.
    #[test]
    fn all_of_many_values_is_no_look_at_each_for_each() {
        let count = MAX_VALUES_PER_FIELD as u32;
        let texts: Vec<String> = (0..count).map(|n| format!("tag {n}")).collect();
        for (name, value) in
            [("price", json!((0..count).collect::<Vec<_>>())), ("tags", json!(texts))]
        {
            let filter = &read(name, &json!({ "all": value })).unwrap()[0];
            // The places of texts in memory are in the order in which they came.
            let find =
                |text: &str| text[4..].parse().map(|n: usize| (n * 1009) % count as usize).ok();
            let check = Check::new(filter, find);
            let mut values: Vec<f64> = (0..count).map(|n| f64::from(n * 1009 % count)).collect();
            if name == "price" {
                values.sort_unstable_by(f64::total_cmp);
            }
            LOOKS.set(0);
            assert!(check.passes(&values));
            assert!(LOOKS.get() < 100 * u64::from(count), "{name}: {} looks", LOOKS.get());
            values.remove(7);
            assert!(!check.passes(&values));
        }
    }
}
