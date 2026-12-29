//! Turns database rows into documents of an index.

use serde_json::{Map, Value};
use std::borrow::Cow;
use std::io;
use std::sync::Arc;
use talonsearch_core::{changed_number, with_all_digits, DocInput, DocMapper, DocRef, FieldKind};

/// One followed table (`schema.table`).
#[derive(Debug, Clone, Default)]
pub struct TableMapping {
    pub schema: String,
    pub table: String,
    /// Column marking a deleted row. Such rows are skipped, and removed when they change. Any value does,
    /// except NULL, empty, and the usual ways to write "no".
    pub soft_delete_col: Option<String>,
}

/// How a column's text form becomes JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    Text,
    Number,
    Bool,
    Json,
    /// Lists as PostgreSQL writes them, such as `{red,"dark blue"}`.
    TextList,
    NumberList,
    BoolList,
    /// A field to filter by. MariaDB has JSON as text, so a list there looks like one of JSON.
    TextOrList,
}

/// The texts in a PostgreSQL array, those of inner arrays one after another. `None` when it is none.
fn list_items(text: &str) -> Option<Vec<Option<String>>> {
    // One whose numbers do not start with 1 says so before it: `[0:1]={a,b}`.
    let text = if text.starts_with('[') { text.split_once('=')?.1 } else { text };
    let (mut items, mut depth, mut chars) = (Vec::new(), 0usize, text.chars().peekable());
    while let Some(c) = chars.next() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return chars.next().is_none().then_some(items);
                }
            }
            _ if depth == 0 => return None,
            ',' => {}
            '"' => {
                let mut item = String::new();
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => item.push(chars.next()?),
                        c => item.push(c),
                    }
                }
                items.push(Some(item));
            }
            c => {
                let mut item = String::from(c);
                while let Some(c) = chars.next_if(|c| !matches!(c, ',' | '}')) {
                    item.push(if c == '\\' { chars.next()? } else { c });
                }
                // Between quotes it is a text like any other.
                items.push((item != "NULL").then_some(item));
            }
        }
    }
    None
}

impl ColumnKind {
    fn value(self, text: &str) -> Value {
        let json = |text| -> Option<Value> { serde_json::from_str(&with_all_digits(text)).ok() };
        let parsed = match self {
            Self::Text => None,
            Self::Bool => match text {
                "t" | "true" | "1" => Some(Value::Bool(true)),
                "f" | "false" | "0" => Some(Value::Bool(false)),
                _ => return Self::Number.value(text),
            },
            Self::Number => {
                // A database keeps more digits than a number here. As text they stay.
                let is_kept = |_: &Value| changed_number(text.as_bytes()).is_none();
                serde_json::from_str(text).ok().filter(Value::is_number).filter(is_kept)
            }
            Self::TextOrList if !text.starts_with('[') => None,
            Self::TextOrList => json(text).filter(Value::is_array),
            Self::Json => json(text),
            Self::TextList => Self::Text.list(text),
            Self::NumberList => Self::Number.list(text),
            Self::BoolList => Self::Bool.list(text),
        };
        parsed.unwrap_or_else(|| Value::String(text.to_owned()))
    }

    fn list(self, text: &str) -> Option<Value> {
        let item = |item: Option<String>| item.map_or(Value::Null, |item| self.value(&item));
        Some(list_items(text)?.into_iter().map(item).collect())
    }
}

/// A result-set or table column.
#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub kind: ColumnKind,
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Reads documents from rows of one table or query.
#[derive(Debug, Clone)]
pub struct RowReader {
    mapper: Arc<DocMapper>,
    /// `(column, required, kind of filter)`.
    wanted: Vec<(String, bool, Option<FieldKind>)>,
    soft_delete_col: Option<String>,
}

/// Positions of a `RowReader`'s columns inside one row layout.
#[derive(Debug, Clone)]
pub struct RowLayout {
    id: usize,
    cols: Vec<(usize, Column)>,
    soft_delete: Option<usize>,
}

impl RowLayout {
    /// Position of the ID column.
    pub const fn id_index(&self) -> usize {
        self.id
    }
}

impl RowReader {
    /// Reads rows in the shape described by the index's own schema.
    pub fn for_index(mapper: &Arc<DocMapper>, soft_delete_col: Option<String>) -> Self {
        let wanted = mapper
            .source_columns()
            .into_iter()
            .map(|(name, required)| {
                let kind = mapper.kind_of(&name);
                (name, required, kind)
            })
            .collect();
        Self { mapper: Arc::clone(mapper), wanted, soft_delete_col }
    }

    /// Column names to select from a table that has `have`, in a stable order.
    pub fn select_list(
        &self,
        label: &str,
        have: &[Column],
        ignore_case: bool,
    ) -> io::Result<Vec<Column>> {
        let layout = self.places(label, have, ignore_case)?;
        let mut out: Vec<Column> = layout.cols.iter().map(|(i, _)| have[*i].clone()).collect();
        if let Some(i) = layout.soft_delete {
            if !out.iter().any(|c| c.name == have[i].name) {
                out.push(have[i].clone());
            }
        }
        Ok(out)
    }

    /// Fails when the IDs of the index are numbers and its column has texts. Some of them could look like
    /// numbers, and the first that does not may come long after the first copy.
    pub fn check_id(&self, label: &str, kind: ColumnKind) -> io::Result<()> {
        if self.mapper.has_string_ids() || kind == ColumnKind::Number {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{label}: the column `{}` is not a number; {}",
                self.id_name(),
                self.mapper.text_id_hint()
            ),
        ))
    }

    /// Name of the ID column.
    pub fn id_name(&self) -> &str {
        self.mapper.id_name()
    }

    /// Finds this reader's columns in a row layout. `label` names the table or query in errors.
    pub fn layout(&self, label: &str, have: &[Column], ignore_case: bool) -> io::Result<RowLayout> {
        let layout = self.places(label, have, ignore_case)?;
        self.check_id(label, have[layout.id].kind)?;
        Ok(layout)
    }

    fn places(&self, label: &str, have: &[Column], ignore_case: bool) -> io::Result<RowLayout> {
        // The first occurrence wins, including when two names differ only in case.
        let positions = (have.len() > 32).then(|| {
            let mut positions = std::collections::HashMap::with_capacity(have.len());
            for (i, column) in have.iter().enumerate() {
                let name = if ignore_case {
                    Cow::Owned(column.name.to_ascii_lowercase())
                } else {
                    Cow::Borrowed(column.name.as_str())
                };
                positions.entry(name).or_insert(i);
            }
            positions
        });
        let find = |name: &str| {
            if let Some(positions) = &positions {
                return if ignore_case {
                    positions.get(name.to_ascii_lowercase().as_str())
                } else {
                    positions.get(name)
                }
                .copied();
            }
            have.iter().position(|c| {
                if ignore_case {
                    c.name.eq_ignore_ascii_case(name)
                } else {
                    c.name == name
                }
            })
        };
        let missing = |name: &str| {
            let names: Vec<&str> = have.iter().map(|c| c.name.as_str()).collect();
            invalid(format!("{label} has no column `{name}` (it has {})", names.join(", ")))
        };
        let id = self.mapper.id_name();
        let mut cols = Vec::with_capacity(self.wanted.len());
        for (name, required, kind) in &self.wanted {
            match find(name) {
                Some(i) => {
                    let kind = match have[i].kind {
                        // An ID keeps its exact text, which deletes and updates arrive with.
                        _ if name == id => ColumnKind::Text,
                        ColumnKind::Text if kind.is_some() => ColumnKind::TextOrList,
                        // MySQL has `tinyint(1)` for yes and no, and for small numbers.
                        ColumnKind::Bool if *kind == Some(FieldKind::Number) => ColumnKind::Number,
                        kind => kind,
                    };
                    cols.push((i, Column { name: name.clone(), kind }));
                }
                None if *required => return Err(missing(name)),
                None => {}
            }
        }
        let id = find(id).ok_or_else(|| missing(id))?;
        let soft_delete = match &self.soft_delete_col {
            Some(c) => Some(find(c).ok_or_else(|| missing(c))?),
            None => None,
        };
        Ok(RowLayout { id, cols, soft_delete })
    }

    /// `true` when the row is marked deleted. `cell` returns a column's text, or `None` for NULL.
    pub fn is_deleted<'a>(
        &self,
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
    ) -> bool {
        let Some(v) = layout.soft_delete.and_then(cell) else {
            return false;
        };
        let no = ["", "0", "f", "n", "no", "false"];
        !no.iter().any(|w| v.eq_ignore_ascii_case(w)) && !v.starts_with("0000-00-00")
    }

    /// The document a row stands for.
    pub fn read_id<'a>(
        &self,
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
    ) -> io::Result<DocRef> {
        let name = self.mapper.id_name();
        let value = cell(layout.id).ok_or_else(|| invalid(format!("row has no `{name}`")))?;
        self.mapper
            .parse_ref(&Value::String(value.into_owned()))
            .map_err(|_| invalid(format!("column `{name}` must be a valid ID")))
    }

    // The mapper explains errors to the sender with the value. Database errors go to the log.
    fn row_error(&self, row: &Map<String, Value>, previous: Option<u64>, why: &str) -> io::Error {
        let id = self.mapper.id_name();
        let number = match row.get(id) {
            None if previous.is_none() => return invalid(format!("row has no `{id}`")),
            Some(Value::Null) => return invalid(format!("row has no `{id}`")),
            _ if self.mapper.has_string_ids() => None,
            Some(value) => self.mapper.parse_ref(value).ok().map(|r| r.id),
            None => previous,
        };
        let prefix = number.map_or_else(String::new, |n| format!("row {n}: "));
        let Some((name, ..)) =
            self.wanted.iter().find(|(name, ..)| why.starts_with(&format!("`{name}` ")))
        else {
            let problem = if why.starts_with("its stored fields cannot be read") {
                "cannot read stored fields for this update; send the whole document"
            } else if why == "the document cannot be read" {
                "cannot read the stored document for this update"
            } else {
                "cannot convert the database columns to a document"
            };
            return invalid(format!("{prefix}{problem}"));
        };
        let expected = match self.mapper.kind_of(name) {
            Some(FieldKind::Date) => "a date",
            Some(FieldKind::Number) => "a number",
            None if name == id => "a valid ID",
            None if self.mapper.has_filter(name) => "a whole number from 0 to 4294967295",
            Some(FieldKind::Text) | None => "text",
        };
        invalid(format!("{prefix}column `{name}` must be {expected}"))
    }

    fn row_map<'a>(
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
        skip: impl Fn(usize) -> bool,
    ) -> Map<String, Value> {
        layout
            .cols
            .iter()
            .filter(|(i, _)| !skip(*i))
            .map(|(i, c)| (c.name.clone(), cell(*i).map_or(Value::Null, |t| c.kind.value(&t))))
            .collect()
    }

    pub fn read_doc<'a>(
        &self,
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
    ) -> io::Result<DocInput> {
        let row = Self::row_map(layout, cell, |_| false);
        self.mapper.read_doc(&row).map_err(|e| self.row_error(&row, None, &e))
    }

    /// `true` when any column this reader uses satisfies `f`.
    pub fn any_column(&self, layout: &RowLayout, f: impl Fn(usize) -> bool) -> bool {
        layout.cols.iter().any(|(i, _)| f(*i))
    }

    /// Builds a document from a row in which some columns are `unchanged` and not sent, keeping
    /// their values from `prev`.
    pub fn read_partial<'a>(
        &self,
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>> + Copy,
        unchanged: impl Fn(usize) -> bool,
        prev: &DocInput,
    ) -> io::Result<DocInput> {
        let row = Self::row_map(layout, cell, unchanged);
        let mut doc = prev.clone();
        self.mapper
            .apply_row(&mut doc, &row)
            .map_err(|e| self.row_error(&row, Some(prev.id), &e))?;
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use talonsearch_core::IndexSchema;

    #[test]
    fn wide_layouts_keep_the_first_matching_column() {
        let schema = serde_json::from_value(json!({"fields":{"name":"title"}})).unwrap();
        let reader = RowReader::for_index(&Arc::new(DocMapper::new(&schema)), None);
        let mut columns: Vec<_> =
            (0..40).map(|i| Column { name: format!("c{i}"), kind: ColumnKind::Text }).collect();
        columns[1].name = "NAME".into();
        columns[2].name = "name".into();
        columns[39] = Column { name: "id".into(), kind: ColumnKind::Number };
        for (ignore_case, expected) in [(true, 1), (false, 2)] {
            let layout = reader.layout("t", &columns, ignore_case).unwrap();
            assert_eq!(layout.id_index(), 39);
            assert!(reader.any_column(&layout, |i| i == expected));
        }
    }

    #[test]
    fn a_list_of_postgresql_becomes_one_of_json() {
        for (kind, text, wanted) in [
            (ColumnKind::TextList, r"{}", "[]"),
            (
                ColumnKind::TextList,
                r#"{red,"dark blue","a\"b\\c","NULL",NULL,""}"#,
                r#"["red","dark blue","a\"b\\c","NULL",null,""]"#,
            ),
            (ColumnKind::TextList, r#"[0:1]={"a,b","{c}"}"#, r#"["a,b","{c}"]"#),
            (ColumnKind::TextList, r"{{a,b},{c,d}}", r#"["a","b","c","d"]"#),
            (ColumnKind::TextList, r"{ä,2026-03-01}", r#"["ä","2026-03-01"]"#),
            (ColumnKind::NumberList, r"{1,2.50,NULL}", "[1,2.50,null]"),
            (ColumnKind::BoolList, r"{t,f}", "[true,false]"),
            // A long number is one of the texts, and by itself becomes one in a list of numbers.
            (
                ColumnKind::TextList,
                "{9400111899223197428490,shipped}",
                r#"["9400111899223197428490","shipped"]"#,
            ),
            (ColumnKind::NumberList, "{1,18446744073709551617}", r#"[1,"18446744073709551617"]"#),
            // What is no list stays a text.
            (ColumnKind::TextList, r"{a", r#""{a""#),
            (ColumnKind::TextList, r"plain", r#""plain""#),
        ] {
            let wanted: Value = serde_json::from_str(wanted).unwrap();
            assert_eq!(kind.value(text), wanted, "{text}");
        }
    }

    /// A row whose ID changed is searched by the new one, also when a large value is not sent.
    #[test]
    fn a_changed_id_is_changed_wherever_it_is() {
        for (words, old, new) in [("id code", "1700", "1800"), ("text_id title", "ab", "cd")] {
            let schema = json!({ "fields": { "id": words, "body": "text", "shop": "customer" } });
            let schema: IndexSchema = serde_json::from_value(schema).unwrap();
            let mapper = Arc::new(DocMapper::new(&schema));
            let reader = RowReader::for_index(&mapper, None);
            let kind = |name| if name == "body" { ColumnKind::Text } else { ColumnKind::Number };
            let columns = ["id", "body", "shop"].map(|n| Column { name: n.into(), kind: kind(n) });
            let layout = reader.layout("t", &columns, false).unwrap();
            let row = |id, body| [Some(id), Some(body), Some("7")];
            let read = |row: [Option<&str>; 3]| {
                reader.read_doc(&layout, |i| row[i].map(|v| Cow::Owned(v.to_owned()))).unwrap()
            };
            let changed = row(new, "");
            let cell = |i: usize| changed[i].map(|v| Cow::Owned(v.to_owned()));
            let before = read(row(old, "long"));
            let wrong = [if words == "id code" { old } else { "735" }, "long", "private"];
            let error = reader.read_doc(&layout, |i| Some(Cow::Borrowed(wrong[i]))).unwrap_err();
            assert_eq!(
                error.to_string(),
                if words == "id code" {
                    "row 1700: column `shop` must be a whole number from 0 to 4294967295"
                } else {
                    "column `shop` must be a whole number from 0 to 4294967295"
                }
            );
            let after = reader.read_partial(&layout, cell, |i| i == 1, &before).unwrap();
            assert_eq!(after, read(row(new, "long")), "{words}");
            assert!([&after.code, &after.title].contains(&&new.to_owned()), "{after:?}");
        }
    }

    /// Own fields are read from a table as every other field, in the kinds that databases have.
    #[test]
    fn own_fields_of_a_row_are_read_by_their_kind() {
        let schema = r#"{"fields": {"price": "number", "tags": "filter", "sold_at": "date", "sale": "filter"}}"#;
        let schema: IndexSchema = serde_json::from_str(schema).unwrap();
        let reader = RowReader::for_index(&Arc::new(DocMapper::new(&schema)), None);
        let column = |(name, kind): (&str, ColumnKind)| Column { name: name.to_owned(), kind };
        let columns = [
            ("id", ColumnKind::Number),
            ("price", ColumnKind::Number),
            ("tags", ColumnKind::TextList),
            ("sold_at", ColumnKind::Text),
            ("sale", ColumnKind::Bool),
        ]
        .map(column);
        let layout = reader.layout("t", &columns, false).unwrap();
        let read = |row: [Option<&str>; 5]| {
            let doc = reader.read_doc(&layout, |i| row[i].map(|v| Cow::Owned(v.to_owned())));
            doc.map(|doc| doc.extra).map_err(|e| e.to_string())
        };
        assert_eq!(
            read([
                Some("7"),
                Some("19.90"),
                Some("{a,b}"),
                Some("2026-03-01 09:30:00.123456+00"),
                Some("t")
            ])
            .unwrap(),
            r#"{"price":19.9,"sale":true,"sold_at":"2026-03-01 09:30:00.123456+00","tags":["a","b"]}"#
        );
        let mut as_text = columns.clone();
        as_text[2].kind = ColumnKind::Text;
        let layout_of_text = reader.layout("t", &as_text, false).unwrap();
        for (given, wanted) in
            [(r#"["a","b"]"#, r#"["a","b"]"#), ("[a", r#""[a""#), ("a", r#""a""#)]
        {
            let row = ["7", "1", given, "2026-03-01", "0"];
            let doc = reader.read_doc(&layout_of_text, |i| Some(Cow::Borrowed(row[i]))).unwrap();
            assert!(doc.extra.contains(&format!(r#""tags":{wanted}"#)), "{}", doc.extra);
        }
        // MySQL has this date for none.
        read([Some("7"), None, None, Some("0000-00-00 00:00:00"), Some("0")]).unwrap();
        let wrong = read([Some("7"), None, None, Some("infinity"), None]).unwrap_err();
        assert_eq!(wrong, "row 7: column `sold_at` must be a date");
        let row = ["735", "private", "", "", ""];
        let cell = |i: usize| Some(Cow::Borrowed(row[i]));
        let before =
            reader.read_doc(&layout, |i| (i == 0).then_some(Cow::Borrowed("735"))).unwrap();
        for error in [
            reader.read_doc(&layout, cell).unwrap_err(),
            reader.read_partial(&layout, cell, |i| i > 1, &before).unwrap_err(),
            reader.read_partial(&layout, cell, |i| i != 1, &before).unwrap_err(),
        ] {
            assert_eq!(error.to_string(), "row 735: column `price` must be a number");
        }
        assert_eq!(read([None; 5]).unwrap_err(), "row has no `id`");
        assert_eq!(
            read([Some("private"), None, None, None, None]).unwrap_err(),
            "column `id` must be a valid ID"
        );
        let broken = DocInput { extra: "{".into(), ..before };
        let error = reader.read_partial(&layout, cell, |_| true, &broken).unwrap_err();
        assert_eq!(
            error.to_string(),
            "row 735: cannot read stored fields for this update; send the whole document"
        );
        let error = reader.read_id(&layout, |_| Some(Cow::Borrowed("private"))).unwrap_err();
        assert_eq!(error.to_string(), "column `id` must be a valid ID");
        assert!(reader
            .layout("t", &columns[..2], false)
            .unwrap_err()
            .to_string()
            .contains("no column `tags`"));
    }

    /// Otherwise a text that is no number would stop the first copy at any row, or a change long after it.
    #[test]
    fn a_column_of_texts_is_refused_as_the_id_of_an_index_with_numbers() {
        let layout = |fields: &str, kind| -> Result<ColumnKind, String> {
            let schema: IndexSchema = serde_json::from_str(fields).unwrap();
            let reader = RowReader::for_index(&Arc::new(DocMapper::new(&schema)), None);
            let column = |name: &str, kind| Column { name: name.to_owned(), kind };
            let columns = [column("uuid", kind), column("id", kind), column("n", ColumnKind::Bool)];
            // A selection of the columns has their kinds.
            let selected = reader.select_list("app.t", &columns, false).unwrap();
            let layout = reader.layout("app.t", &selected, false).map_err(|e| e.to_string())?;
            let (_, n) = layout.cols.into_iter().find(|(_, c)| c.name == "n").unwrap();
            Ok(n.kind)
        };
        let number = r#"{"fields": {"uuid": "id", "n": "number"}}"#;
        assert_eq!(layout(number, ColumnKind::Number), Ok(ColumnKind::Number));
        assert_eq!(
            layout(number, ColumnKind::Text).unwrap_err(),
            r#"app.t: the column `uuid` is not a number; for text IDs, write "uuid": "text_id" in `fields`"#
        );
        let plain = layout("{}", ColumnKind::Text).unwrap_err();
        assert!(plain.contains(r#""id": "text_id", "title": "title", "body": "text""#), "{plain}");
        let text = r#"{"fields": {"uuid": "text_id", "n": "filter"}}"#;
        for kind in [ColumnKind::Text, ColumnKind::Number] {
            assert_eq!(layout(text, kind), Ok(ColumnKind::Bool));
        }
    }
    /// What a database sends becomes the number that it has, or stays a text for the index to refuse.
    #[test]
    fn a_number_of_a_database_never_becomes_another_one() {
        for limit in [1u128 << 53, 1 << 63, 1 << 64, 1 << 127] {
            for whole in [limit - 1, limit, limit + 1] {
                for text in [whole.to_string(), format!("-{whole}"), format!("{whole}.0")] {
                    for (kind, given) in [
                        (ColumnKind::Number, text.clone()),
                        (ColumnKind::Json, text.clone()),
                        (ColumnKind::Json, format!("[{text}]")),
                    ] {
                        let value = kind.value(&given);
                        let value = value.get(0).unwrap_or(&value);
                        let is_same = match value {
                            Value::Number(n) if n.is_f64() => {
                                format!("{:.0}", n.as_f64().unwrap()) == text.trim_end_matches(".0")
                            }
                            Value::Number(n) => n.to_string() == text,
                            other => other.as_str() == Some(&text),
                        };
                        assert!(is_same, "{given}: {value}");
                    }
                }
            }
        }
    }

    #[test]
    fn numbers_with_more_digits_than_a_float_stay_as_they_are() {
        let long = "18446744073709551617";
        for kind in [ColumnKind::Number, ColumnKind::Json] {
            assert_eq!(kind.value(long), Value::from(long));
            assert_eq!(kind.value("18446744073709551616"), Value::from(2f64.powi(64)));
            assert_eq!(kind.value("18446744073709551615"), Value::from(u64::MAX));
        }
        // Only the number itself becomes a text.
        let read = |json: &str| ColumnKind::Json.value(json);
        assert_eq!(read(&format!("[\"sale\", {long}, 1]")), json!(["sale", long, 1]));
        let nested = format!(r#"{{"a \" {long}": {{"b": [-{long}, null]}}, "c": "{long}"}}"#);
        let name = format!("a \" {long}");
        assert_eq!(read(&nested), json!({ name: { "b": [format!("-{long}"), null] }, "c": long }));
        assert_eq!(read("not JSON"), json!("not JSON"));
    }
}
