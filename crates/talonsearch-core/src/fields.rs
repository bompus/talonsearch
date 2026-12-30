//! The list that names each field of the documents once and says what it is:
//! `{ "name": "title", "brand": "text filter", "price": "number", "image": "keep" }`.

use crate::doc::FieldWeights;
use crate::mapping::closest;
use crate::own::{DiskOrder, FieldKind, OwnFields};
use serde::de::{Error, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::fmt;

/// Fields that an index can have.
pub const MAX_FIELDS: usize = 1024;

const WORDS: [&str; 13] = [
    "id", "text_id", "title", "heading", "code", "text", "html", "private", "customer", "filter",
    "number", "date", "keep",
];

/// The words of a field are searched together with those of the others in its group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    Title,
    Code,
    Text,
    Heading,
}

impl Group {
    pub(crate) const ALL: [Self; 4] = [Self::Title, Self::Code, Self::Text, Self::Heading];

    pub(crate) const fn word(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Code => "code",
            Self::Text => "text",
            Self::Heading => "heading",
        }
    }

    pub(crate) const fn weight(self, weights: &mut FieldWeights) -> &mut f32 {
        match self {
            Self::Title => &mut weights.title,
            Self::Code => &mut weights.code,
            Self::Text => &mut weights.body,
            Self::Heading => &mut weights.heading,
        }
    }
}

/// What a field is, which can be several things at once.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Role {
    pub(crate) is_id: bool,
    /// The IDs are texts, and otherwise whole numbers.
    pub(crate) has_text_ids: bool,
    pub(crate) is_customer: bool,
    pub(crate) group: Option<Group>,
    pub(crate) is_html: bool,
    /// Role-scoped text field: excluded from default search, `allow_typos`, `did_you_mean`,
    /// `complete`, and public `include_docs` unless the request opts in with `include_private`.
    pub(crate) is_private: bool,
    /// Of a field to filter, count and sort by.
    pub(crate) kind: Option<FieldKind>,
    weight: Option<f32>,
}

impl Role {
    /// Reads words such as `text filter`. The error does not name the field.
    fn read(words: &str) -> Result<Self, String> {
        let mut role = Self::default();
        let mut seen: Vec<&str> = Vec::new();
        for word in words.split_whitespace() {
            if seen.contains(&word) {
                return Err(format!("has `{word}` twice"));
            }
            seen.push(word);
            let before = role.group.is_some() || role.kind.is_some() || role.is_customer;
            match word {
                "id" | "text_id" => {
                    if role.is_id {
                        return Err("is `id` or `text_id`, not both".to_owned());
                    }
                    (role.is_id, role.has_text_ids) = (true, word == "text_id");
                }
                "html" => role.is_html = true,
                "private" => role.is_private = true,
                "keep" => {}
                "title" | "heading" | "code" | "text" => {
                    let group = Group::ALL.into_iter().find(|group| group.word() == word);
                    if let Some(other) = role.group {
                        return Err(format!("is `{}` or `{word}`, not both", other.word()));
                    }
                    role.group = group;
                }
                "customer" | "filter" | "number" | "date" => {
                    if before && (role.kind.is_some() || role.is_customer) {
                        let first = seen
                            .iter()
                            .find(|w| ["customer", "filter", "number", "date"].contains(w));
                        return Err(format!(
                            "is `{}` or `{word}`, not both; each of them can be filtered by",
                            first.unwrap_or(&"filter")
                        ));
                    }
                    role.is_customer = word == "customer";
                    role.kind = match word {
                        "filter" => Some(FieldKind::Text),
                        "number" => Some(FieldKind::Number),
                        "date" => Some(FieldKind::Date),
                        _ => None,
                    };
                }
                _ => {
                    let near = closest(word, WORDS.into_iter())
                        .map_or_else(String::new, |near| format!("; did you mean `{near}`?"));
                    return Err(format!("`{word}` is not one of {}{near}", WORDS.join(", ")));
                }
            }
        }
        if seen.is_empty() {
            return Err(format!("needs one or more of {}", WORDS.join(", ")));
        }
        if seen.contains(&"keep") && seen.len() > 1 {
            return Err("is returned anyway, so leave out `keep`".to_owned());
        }
        if role.is_private {
            if let Some(other) = role.group {
                return Err(format!("is `private` or `{}`, not both", other.word()));
            }
            if role.is_id {
                return Err("cannot be `private` and the ID".to_owned());
            }
            if role.is_customer {
                return Err("cannot be `private` and `customer`".to_owned());
            }
            if let Some(kind) = role.kind {
                let word = match kind {
                    FieldKind::Text => "filter",
                    FieldKind::Number => "number",
                    FieldKind::Date => "date",
                };
                return Err(format!(
                    "cannot be `private` and `{word}`: a filter field can be filtered or counted by any search"
                ));
            }
        }
        if role.is_html && role.kind.is_some() {
            return Err("cannot be `html` and one to filter by: a filter compares the value as it was sent, with its tags".to_owned());
        }
        if role.is_html && role.group.is_none() && !role.is_private {
            role.group = Some(Group::Text);
        }
        if role.is_customer && role.group.is_some() {
            return Err("is `customer`, which stands alone: to search the value too, send it in a second field as well".to_owned());
        }
        if role.is_id && role.group == Some(Group::Text) {
            return Err(format!(
                "cannot be `{words}`; did you mean `text_id`? Write `code` beside it to search the IDs too"
            ));
        }
        let by = ["customer", "filter", "number", "date", "html"]
            .into_iter()
            .find(|by| seen.contains(by));
        if let Some(by) = by.filter(|_| role.is_id) {
            return Err(format!(
                "cannot be the ID and `{by}`: `filter` and `sort` take the ID as it is, and for anything else send the value in a second field as well"
            ));
        }
        Ok(role)
    }

    fn words(&self) -> String {
        let kind = self.kind.map(|kind| match kind {
            FieldKind::Text => "filter",
            FieldKind::Number => "number",
            FieldKind::Date => "date",
        });
        let group = self.group.filter(|group| !(self.is_html && *group == Group::Text));
        let words: Vec<&str> = [
            self.is_id.then_some(if self.has_text_ids { "text_id" } else { "id" }),
            self.is_private.then_some("private"),
            group.map(Group::word),
            self.is_html.then_some("html"),
            self.is_customer.then_some("customer"),
            kind,
        ]
        .into_iter()
        .flatten()
        .collect();
        if words.is_empty() {
            "keep".to_owned()
        } else {
            words.join(" ")
        }
    }
}

/// The fields of the documents in the order in which they were written.
#[derive(Debug, Clone)]
pub struct FieldList {
    list: Vec<(String, Role)>,
    /// Those to filter, count and sort by.
    pub(crate) own: OwnFields,
    pub(crate) weights: FieldWeights,
    /// Whether somebody wrote it, and otherwise it stands for settings without `fields`.
    is_given: bool,
}

/// What an index has without settings.
impl Default for FieldList {
    fn default() -> Self {
        let words = [("id", "id"), ("title", "title"), ("body", "text")];
        // None of the rules is broken here.
        let list = Self::new(words).unwrap_or_else(|_| unreachable!());
        Self { is_given: false, ..list }
    }
}

/// Another order of the same fields is the same list, unless the index is made by it: the texts of those that
/// are searched together are joined in it, and it says which fields put equal hits in order.
impl PartialEq for FieldList {
    fn eq(&self, other: &Self) -> bool {
        self.list.len() == other.list.len()
            && self.list.iter().all(|(name, role)| other.role(name) == Some(role))
            && Group::ALL.into_iter().all(|group| self.group(group).eq(other.group(group)))
            && self.private_fields().eq(other.private_fields())
            && self.disk_names().eq(other.disk_names())
    }
}

impl FieldList {
    /// Fields with their words, such as `("brand", "text filter")`.
    pub fn new<'a>(fields: impl IntoIterator<Item = (&'a str, &'a str)>) -> Result<Self, String> {
        let read = |(name, words): (&str, &str)| {
            let role = Role::read(words).map_err(|why| format!("`fields.{name}` {why}"))?;
            Ok((name.to_owned(), role))
        };
        Self::of(fields.into_iter().map(read).collect::<Result<_, String>>()?)
    }

    fn of(mut list: Vec<(String, Role)>) -> Result<Self, String> {
        if !list.iter().any(|(_, role)| role.is_id) {
            if let Some((_, role)) = list.iter().find(|(name, _)| name == "id") {
                let searched = role.group.filter(|group| *group != Group::Text && !role.is_html);
                let searched =
                    searched.map_or_else(String::new, |group| format!(" {}", group.word()));
                return Err(format!(
                    "`fields` has no `id`; is it `\"id\": \"id{searched}\"`, or another field?"
                ));
            }
            list.insert(0, ("id".to_owned(), Role { is_id: true, ..Role::default() }));
        }
        if list.len() > MAX_FIELDS {
            return Err(format!("`fields` has more than {MAX_FIELDS} fields, with the ID"));
        }
        let mut weights = FieldWeights::default();
        let mut weighted = [None; 4];
        for (at, (name, role)) in list.iter().enumerate() {
            let has = |found: fn(&Role) -> bool| {
                list[..at].iter().find(|(_, role)| found(role)).map(|(other, _)| other)
            };
            if name.trim().is_empty() {
                return Err("the names in `fields` cannot be empty".to_owned());
            }
            if list[..at].iter().any(|(before, _)| before == name) {
                return Err(format!("duplicate field `{name}` in `fields`"));
            }
            let first = if role.is_id { has(|r| r.is_id) } else { None };
            let customer = if role.is_customer { has(|r| r.is_customer) } else { None };
            for (first, word) in [(first, "id"), (customer, "customer")] {
                if let Some(first) = first {
                    return Err(format!("`fields` has two of `{word}`: `{first}` and `{name}`"));
                }
            }
            // `sort` takes these: the score, and `-` before a name for the other direction.
            if (role.kind.is_some() || role.is_id) && (name == "relevance" || name.starts_with('-'))
            {
                return Err(format!(
                    "`fields.{name}`: the ID or a field to filter by cannot be named `relevance` or begin with `-`; rename it in your data"
                ));
            }
            // It takes `id` for the ID, whatever name that has.
            if role.kind.is_some() && name == "id" {
                return Err(
                    "`fields.id` is not the ID, and `sort` would take it for that; rename it in your data".to_owned(),
                );
            }
            let (Some(group), Some(weight)) = (role.group, role.weight) else { continue };
            let before = weighted[group as usize].replace((name, weight));
            if let Some((other, _)) =
                before.filter(|(_, other)| other.to_bits() != weight.to_bits())
            {
                return Err(format!(
                    "`{other}` and `{name}` are both `{}`, and fields of one word share a weight",
                    group.word()
                ));
            }
            *group.weight(&mut weights) = weight;
        }
        let own = list.iter().filter_map(|(name, role)| Some((name.clone(), role.kind?)));
        let own = OwnFields::new(own.collect())?;
        Ok(Self { list, own, weights, is_given: true })
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &Role)> {
        self.list.iter().map(|(name, role)| (name.as_str(), role))
    }

    /// The field at a place in the list.
    pub(crate) fn at(&self, at: usize) -> Option<(&str, &Role)> {
        self.list.get(at).map(|(name, role)| (name.as_str(), role))
    }

    /// The place of a field in the list, where `hint` is a guess.
    pub(crate) fn place_of(&self, name: &str, hint: usize) -> Option<usize> {
        let is_it = |at: &usize| self.list.get(*at).is_some_and(|(own, _)| own == name);
        Some(hint).filter(is_it).or_else(|| self.list.iter().position(|(own, _)| own == name))
    }

    /// The names in their order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.list.iter().map(|(name, _)| name.as_str())
    }

    pub(crate) fn role(&self, name: &str) -> Option<&Role> {
        self.list.iter().find(|(own, _)| own == name).map(|(_, role)| role)
    }

    /// Whether an index with other fields is to be refused.
    pub(crate) const fn is_given(&self) -> bool {
        self.is_given
    }

    /// The one field with the ID.
    pub fn id(&self) -> &str {
        self.iter().find(|(_, role)| role.is_id).map_or("id", |(name, _)| name)
    }

    /// What the values of a `filter`, `number` or `date` are.
    pub fn kind_of(&self, name: &str) -> Option<FieldKind> {
        self.role(name)?.kind
    }

    /// Whether the IDs are texts, and otherwise whole numbers.
    pub fn has_text_ids(&self) -> bool {
        self.list.iter().any(|(_, role)| role.has_text_ids)
    }

    /// The field that keeps customers apart.
    pub fn customer(&self) -> Option<&str> {
        self.iter().find(|(_, role)| role.is_customer).map(|(name, _)| name)
    }

    /// Which own fields decide where a document lies on disk, after the customer: the first `filter`, then
    /// the first `number` or `date`. Similar documents are then next to each other, which makes filters by
    /// these fields faster and the index smaller. Without the number, a filter by customer, text and a range
    /// of numbers has scattered documents, and takes many times as long.
    pub(crate) fn disk_places(&self) -> DiskOrder {
        let first =
            |is_text| self.own.iter().position(|(_, kind)| (kind == FieldKind::Text) == is_text);
        [first(true), first(false)]
    }

    fn disk_names(&self) -> impl Iterator<Item = Option<&str>> {
        let name = |at| self.own.iter().nth(at).map(|(name, _)| name);
        self.disk_places().into_iter().map(move |place| place.and_then(name))
    }

    /// The place in `own` of each field that is the only one with the words of a group.
    pub(crate) fn texts_in_filters(&self) -> [Option<usize>; 4] {
        Group::ALL.map(|group| {
            let mut fields = self.group(group);
            let (name, _) = fields.next()?;
            if fields.next().is_some() {
                return None;
            }
            self.own.find(name).map(|(at, _)| at)
        })
    }

    /// The fields whose words are searched together.
    pub(crate) fn group(&self, group: Group) -> impl Iterator<Item = (&str, &Role)> {
        self.iter().filter(move |(_, role)| role.group == Some(group))
    }

    /// Whether the schema defines any `private` text fields.
    pub fn has_private(&self) -> bool {
        self.list.iter().any(|(_, role)| role.is_private)
    }

    /// The `private` text fields in schema order.
    pub(crate) fn private_fields(&self) -> impl Iterator<Item = (&str, &Role)> {
        self.iter().filter(|(_, role)| role.is_private)
    }

    /// A copy of this field list with `private` fields promoted into `Group::Text`, for the
    /// companion full-view index used by `include_private: true` searches.
    pub(crate) fn with_private_searchable(&self) -> Self {
        let list = self
            .list
            .iter()
            .map(|(name, role)| {
                let mut role = role.clone();
                if role.is_private {
                    role.is_private = false;
                    role.group = Some(Group::Text);
                }
                (name.clone(), role)
            })
            .collect();
        Self { list, own: self.own.clone(), weights: self.weights, is_given: self.is_given }
    }
}

impl Serialize for FieldList {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Weighted {
            is: String,
            weight: f32,
        }
        let mut map = s.serialize_map(Some(self.list.len()))?;
        for (name, role) in &self.list {
            match role.weight {
                Some(weight) => {
                    map.serialize_entry(name, &Weighted { is: role.words(), weight })?;
                }
                None => map.serialize_entry(name, &role.words())?,
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for FieldList {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = FieldList;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    r#"`fields` as an object such as { "name": "title", "price": "number" }"#,
                )
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<FieldList, A::Error> {
                let mut list = Vec::new();
                while let Some(name) = map.next_key::<String>()? {
                    if list.len() == MAX_FIELDS {
                        return Err(A::Error::custom(format!(
                            "`fields` has more than {MAX_FIELDS} fields"
                        )));
                    }
                    let given: Value = map.next_value()?;
                    let role = read_role(&name, &given).map_err(A::Error::custom)?;
                    list.push((name, role));
                }
                FieldList::of(list).map_err(A::Error::custom)
            }
        }
        d.deserialize_map(Fields)
    }
}

/// Reads `"title"`, or `{ "is": "title", "weight": 5 }`.
fn read_role(name: &str, given: &Value) -> Result<Role, String> {
    let wrong = |why: String| format!("`fields.{name}` {why}");
    let (words, weight) = match given {
        Value::String(words) => (words, None),
        Value::Object(longer) => {
            let known = |key: &&String| *key == "is" || *key == "weight";
            if let Some(other) = longer.keys().find(|key| !known(key)) {
                return Err(wrong(format!("takes `is` and `weight`, not `{other}`")));
            }
            let Some(Value::String(words)) = longer.get("is") else {
                return Err(wrong("needs `is`, such as { \"is\": \"title\", \"weight\": 5 }".into()));
            };
            (words, longer.get("weight"))
        }
        // `{"title": ["name", "label"]}` was read the other way round.
        _ => {
            return Err(wrong(format!(
                "takes words such as \"title\" or \"text filter\", not {given}; the name of your field comes first: \"name\": \"title\""
            )))
        }
    };
    let mut role = Role::read(words).map_err(|why| {
        // `"title": "name"` has the name of a field where its word belongs.
        let turned = WORDS.contains(&name) && !words.contains(' ') && !WORDS.contains(&&**words);
        let hint = if turned && !why.contains("did you mean") {
            format!("; the name of your field comes first: \"{words}\": \"{name}\"")
        } else {
            String::new()
        };
        wrong(why + &hint)
    })?;
    if let Some(weight) = weight {
        if role.is_private {
            return Err(wrong(
                "has a `weight`, but `private` shares the weight of `text`".to_owned(),
            ));
        }
        if role.group.is_none() {
            return Err(wrong("has a `weight`, but is not searched".to_owned()));
        }
        let read = weight.as_f64().map(|w| w as f32).filter(|w| *w > 0.0 && w.is_finite());
        role.weight = Some(read.ok_or_else(|| {
            wrong(format!(
                "needs a `weight` above 0, not {weight}; for a field that is not searched, write `keep`"
            ))
        })?);
    }
    Ok(role)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(json: &str) -> Result<FieldList, String> {
        serde_json::from_str(json).map_err(|e| e.to_string())
    }

    #[test]
    fn a_list_is_written_as_it_was_read() {
        for (given, written) in [
            (
                r#"{"uuid":"code text_id","name":"html title","notes":"text html"}"#,
                r#"{"uuid":"text_id code","name":"title html","notes":"html"}"#,
            ),
            (
                r#"{"b":"filter text","a":" number ","c":"customer","d":"date","e":"keep"}"#,
                r#"{"id":"id","b":"text filter","a":"number","c":"customer","d":"date","e":"keep"}"#,
            ),
            (
                r#"{"id":"id","name":{"is":"title","weight":5}}"#,
                r#"{"id":"id","name":{"is":"title","weight":5.0}}"#,
            ),
            (
                r#"{"id":"id","notes":"private","rich":"html private"}"#,
                r#"{"id":"id","notes":"private","rich":"private html"}"#,
            ),
        ] {
            let list = read(given).unwrap();
            assert_eq!(serde_json::to_string(&list).unwrap(), written);
            assert_eq!(read(written).unwrap(), list);
        }
        let turned = read(r#"{"a":"text","b":"filter","id":"id"}"#).unwrap();
        assert_eq!(turned, read(r#"{"id":"id","b":"filter","a":"text"}"#).unwrap());
        assert_ne!(turned, read(r#"{"id":"id","b":"filter","a":"code"}"#).unwrap());
        // The texts of one group are joined in this order, so another one gives another text to search.
        for word in ["title", "code", "text", "html"] {
            let list = |order: [&str; 3]| {
                let of = |name| (name, if name == "c" { "filter" } else { word });
                FieldList::new(order.map(of)).unwrap()
            };
            assert_eq!(list(["a", "b", "c"]), list(["c", "a", "b"]), "{word}");
            assert_ne!(list(["a", "b", "c"]), list(["b", "a", "c"]), "{word}");
        }
        // The first filter and the first number or date put equal hits in order.
        for (a, b) in [("filter", "filter"), ("number", "date")] {
            let list = |fields: [(&str, &str); 3]| FieldList::new(fields).unwrap();
            let (a, b, c) = (("a", a), ("b", b), ("c", "keep"));
            assert_eq!(list([a, b, c]), list([c, a, b]));
            assert_ne!(list([a, b, c]), list([b, a, c]));
        }
        assert_eq!(
            serde_json::to_string(&FieldList::default()).unwrap(),
            r#"{"id":"id","title":"title","body":"text"}"#
        );
    }

    #[test]
    fn what_cannot_be_is_refused_by_the_name_of_the_field() {
        for (given, wanted) in [
            (r#"{"price":"numbr"}"#, "`fields.price` `numbr` is not one of id, text_id, title, heading, code, text, html, private, customer, filter, number, date, keep; did you mean `number`?"),
            (r#"{"a":"title heading"}"#, "`fields.a` is `title` or `heading`, not both"),
            (r#"{"a":"private heading"}"#, "`fields.a` is `private` or `heading`, not both"),
            (r#"{"price":"filter number"}"#, "`fields.price` is `filter` or `number`, not both"),
            (r#"{"a":"title text"}"#, "`fields.a` is `title` or `text`, not both"),
            (r#"{"a":"text text"}"#, "`fields.a` has `text` twice"),
            (r#"{"a":"keep text"}"#, "leave out `keep`"),
            (r#"{"a":"html filter"}"#, "`fields.a` cannot be `html` and one to filter by"),
            (r#"{"a":""}"#, "`fields.a` needs one or more of id"),
            (r#"{"":"text"}"#, "cannot be empty"),
            (r#"{"a":"text","a":"text"}"#, "duplicate field `a` in `fields`"),
            (r#"{"a":"id","b":"text_id"}"#, "`fields` has two of `id`: `a` and `b`"),
            (r#"{"a":"id text_id"}"#, "`fields.a` is `id` or `text_id`, not both"),
            (r#"{"uuid":"text id"}"#, "`fields.uuid` cannot be `text id`; did you mean `text_id`?"),
            (r#"{"uuid":"text_id html"}"#, "did you mean `text_id`?"),
            (r#"{"a":"customer","b":"customer"}"#, "`fields` has two of `customer`: `a` and `b`"),
            (r#"{"id":"keep"}"#, r#"`fields` has no `id`; is it `"id": "id"`"#),
            (r#"{"id":"number"}"#, r#"`fields` has no `id`; is it `"id": "id"`"#),
            (r#"{"id":"code filter"}"#, r#"`fields` has no `id`; is it `"id": "id code"`"#),
            (r#"{"sku":"id","id":"number"}"#, "`fields.id` is not the ID, and `sort` would take it for that; rename it"),
            (r#"{"sku":"text_id","id":"filter text"}"#, "`fields.id` is not the ID"),
            (r#"{"a":"id number"}"#, "`fields.a` cannot be the ID and `number`"),
            (r#"{"a":"date code id"}"#, "`fields.a` cannot be the ID and `date`"),
            (r#"{"a":"text_id filter"}"#, "`fields.a` cannot be the ID and `filter`"),
            (r#"{"a":"customer text_id"}"#, "`fields.a` cannot be the ID and `customer`"),
            (r#"{"a":"title customer"}"#, "`fields.a` is `customer`, which stands alone"),
            (r#"{"a":"customer code"}"#, "`fields.a` is `customer`, which stands alone"),
            (r#"{"a":"customer html"}"#, "`fields.a` is `customer`, which stands alone"),
            (r#"{"a":"customer number"}"#, "`fields.a` is `customer` or `number`, not both"),
            (r#"{"relevance":"number"}"#, "`fields.relevance`"),
            (r#"{"-price":"number"}"#, "`fields.-price`"),
            (r#"{"relevance":"id"}"#, "`fields.relevance`"),
            (r#"{"-sku":"text_id code"}"#, "`fields.-sku`"),
            (r#"{"a":"text_id title html"}"#, "`fields.a` cannot be the ID and `html`"),
            (r#"{"a":"code html id"}"#, "`fields.a` cannot be the ID and `html`"),
            (r#"{"title":"brand"}"#, r#"the name of your field comes first: "brand": "title""#),
            (r#"{"title":["name","label"]}"#, r#"the name of your field comes first: "name": "title""#),
            (r#"{"a":{"is":"title","wieght":5}}"#, "takes `is` and `weight`, not `wieght`"),
            (r#"{"a":{"weight":5}}"#, "`fields.a` needs `is`"),
            (r#"{"a":{"is":"title","weight":-1}}"#, "needs a `weight` above 0, not -1"),
            (r#"{"a":{"is":"title","weight":0}}"#, "not 0; for a field that is not searched, write `keep`"),
            (r#"{"a":{"is":"html filter","weight":0.0}}"#, "cannot be `html`"),
            (r#"{"a":{"is":"html","weight":1e-60}}"#, "needs a `weight` above 0"),
            (r#"{"a":{"is":"keep","weight":1}}"#, "has a `weight`, but is not searched"),
            (r#"{"a":{"is":"text","weight":1},"b":{"is":"html","weight":2}}"#, "`a` and `b` are both `text`, and fields of one word share a weight"),
            (r#"{"a":"private text"}"#, "`fields.a` is `private` or `text`, not both"),
            (r#"{"a":"private filter"}"#, "`fields.a` cannot be `private` and `filter`"),
            (r#"{"a":"private id"}"#, "`fields.a` cannot be `private` and the ID"),
            (r#"{"a":"private customer"}"#, "`fields.a` cannot be `private` and `customer`"),
            (r#"{"a":{"is":"private","weight":2}}"#, "`fields.a` has a `weight`, but `private` shares the weight of `text`"),
            (r#"["name"]"#, "`fields` as an object such as"),
        ] {
            let error = read(given).unwrap_err();
            assert!(error.contains(wanted), "{given}: {error}");
        }
        let many = |n: usize| {
            let fields: Vec<String> = (0..n).map(|i| format!(r#""f{i}":"filter""#)).collect();
            read(&format!("{{{}}}", fields.join(","))).map(drop)
        };
        assert_eq!(many(128), Ok(()));
        assert!(many(129).unwrap_err().contains("129 fields to filter by; the most is 128"));
        // The ID that is added counts too, however the list is made.
        for (count, has_id, is_right) in [
            (MAX_FIELDS, true, true),
            (MAX_FIELDS, false, false),
            (MAX_FIELDS - 1, false, true),
            (MAX_FIELDS + 1, true, false),
        ] {
            let mut names: Vec<String> = (0..count).map(|i| format!("f{i}")).collect();
            if has_id {
                names[0] = "id".to_owned();
            }
            let words = |name: &String| if name == "id" { "id" } else { "keep" };
            let list = FieldList::new(names.iter().map(|name| (name.as_str(), words(name))));
            let pairs: Vec<_> = names.iter().map(|n| format!(r#""{n}":"{}""#, words(n))).collect();
            let given = read(&format!("{{{}}}", pairs.join(",")));
            assert_eq!((list.is_ok(), given.is_ok()), (is_right, is_right), "{count}");
            if let Ok(list) = list {
                assert_eq!(read(&serde_json::to_string(&list).unwrap()).unwrap(), list);
            } else {
                assert!(list.unwrap_err().contains("`fields` has more than 1024 fields"));
            }
        }
        // What follows the last one is not read: it is no JSON.
        let endless: Vec<String> = (0..=MAX_FIELDS).map(|i| format!(r#""f{i}":"keep""#)).collect();
        let endless = read(&format!("{{{}, then !!", endless.join(","))).unwrap_err();
        assert!(endless.contains("`fields` has more than 1024 fields"), "{endless}");
    }
}
