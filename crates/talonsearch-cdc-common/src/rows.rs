//! Turns database rows into documents of an index.

use crate::followed::Dialect;
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use talonsearch_core::{changed_number, with_all_digits, DocInput, DocMapper, DocRef, FieldKind};

/// An exact finite JSON decimal number stored in canonical normalized form
/// `(negative, significant_digits, base10_exponent)` with no leading or trailing zeros (`0` is
/// `(false, "", 0)`). Avoids `f64` rounding so arbitrary-precision `NUMERIC` values compare and
/// hash faithfully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecimalLiteral {
    negative: bool,
    digits: String,
    exp: i64,
}

impl DecimalLiteral {
    /// Parses a finite decimal string (optional sign, integer/fractional digits, optional `e`/`E`
    /// exponent) into canonical form without binary floating-point rounding.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let (negative, rest) = if let Some(r) = s.strip_prefix('-') {
            (true, r)
        } else if let Some(r) = s.strip_prefix('+') {
            (false, r)
        } else {
            (false, s)
        };
        if rest.is_empty() {
            return None;
        }
        let (mantissa, exp) = match rest.find(['e', 'E']) {
            Some(idx) => {
                let exp = rest[idx + 1..].parse::<i64>().ok()?;
                (&rest[..idx], exp)
            }
            None => (rest, 0i64),
        };
        let (int_part, frac_part) = match mantissa.split_once('.') {
            Some((i, f)) => (i, f),
            None => (mantissa, ""),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return None;
        }
        if !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let frac_len = i64::try_from(frac_part.len()).ok()?;
        let exp = exp.checked_sub(frac_len)?;
        let mut digits = String::with_capacity(int_part.len() + frac_part.len());
        digits.push_str(int_part);
        digits.push_str(frac_part);
        let trimmed = digits.trim_start_matches('0');
        if trimmed.is_empty() {
            return Some(Self { negative: false, digits: String::new(), exp: 0 });
        }
        let trailing = trimmed.bytes().rev().take_while(|&b| b == b'0').count();
        let sig = &trimmed[..trimmed.len() - trailing];
        let exp = exp.checked_add(i64::try_from(trailing).ok()?)?;
        Some(Self { negative, digits: sig.to_owned(), exp })
    }
}

impl Serialize for DecimalLiteral {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.digits.is_empty() {
            serializer.serialize_str("0")
        } else {
            let sign = if self.negative { "-" } else { "" };
            serializer.serialize_str(&format!("{sign}{}e{}", self.digits, self.exp))
        }
    }
}

/// A scalar literal value in a `source.where` column condition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PredicateValue {
    Bool(bool),
    Number(DecimalLiteral),
    String(String),
}

/// A predicate evaluated against one column in `source.where`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnPredicate {
    /// Exact equality with a single scalar value (`"published": true`).
    Eq(PredicateValue),
    /// Membership in a non-empty list of scalar values (`"status": ["active", "pending"]`).
    In(Vec<PredicateValue>),
    /// Operator map combining optional `not` and/or `exists` checks (all present keys ANDed).
    Ops {
        #[serde(skip_serializing_if = "Option::is_none")]
        not: Option<Vec<PredicateValue>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        exists: Option<bool>,
    },
}

/// Structured `source.where` row filter evaluated on initial table copies and live CDC streams.
/// All column conditions are combined with logical AND.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct RowPredicate {
    conditions: BTreeMap<String, ColumnPredicate>,
}

fn is_valid_sql_ident(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn invalid_predicate(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn parse_scalar(path: &str, value: &Value) -> io::Result<PredicateValue> {
    match value {
        Value::Bool(b) => Ok(PredicateValue::Bool(*b)),
        Value::Number(n) => DecimalLiteral::parse(&n.to_string())
            .map(PredicateValue::Number)
            .ok_or_else(|| invalid_predicate(format!("`{path}` number is out of range"))),
        Value::String(s) => {
            if s.contains('\0') {
                return Err(invalid_predicate(format!(
                    "`{path}` string values cannot contain NUL bytes"
                )));
            }
            Ok(PredicateValue::String(s.clone()))
        }
        _ => {
            Err(invalid_predicate(format!("`{path}` values must be booleans, numbers, or strings")))
        }
    }
}

fn parse_scalar_list(path: &str, arr: &[Value]) -> io::Result<Vec<PredicateValue>> {
    if arr.is_empty() {
        return Err(invalid_predicate(format!("`{path}` cannot be an empty array")));
    }
    arr.iter().map(|v| parse_scalar(path, v)).collect()
}

fn parse_column_predicate(col: &str, value: &Value) -> io::Result<ColumnPredicate> {
    let path = format!("where.{col}");
    match value {
        Value::Null => Err(invalid_predicate(format!(
            "`{path}` cannot be null; use {{\"exists\": false}} to match NULL"
        ))),
        Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            Ok(ColumnPredicate::Eq(parse_scalar(&path, value)?))
        }
        Value::Array(arr) => Ok(ColumnPredicate::In(parse_scalar_list(&path, arr)?)),
        Value::Object(ops) => {
            if ops.is_empty() {
                return Err(invalid_predicate(format!(
                    "`{path}` cannot be an empty object; use `not` or `exists`"
                )));
            }
            let mut not = None;
            let mut exists = None;
            for (op, op_val) in ops {
                match op.as_str() {
                    "not" => {
                        let op_path = format!("{path}.not");
                        let list = match op_val {
                            Value::Array(arr) => parse_scalar_list(&op_path, arr)?,
                            Value::Bool(_) | Value::Number(_) | Value::String(_) => {
                                vec![parse_scalar(&op_path, op_val)?]
                            }
                            _ => {
                                return Err(invalid_predicate(format!(
                                    "`{op_path}` must be a boolean, number, string, or non-empty array of them (use {{\"exists\": true}} to exclude NULL)"
                                )));
                            }
                        };
                        not = Some(list);
                    }
                    "exists" => {
                        let Some(b) = op_val.as_bool() else {
                            return Err(invalid_predicate(format!(
                                "`{path}.exists` must be true or false"
                            )));
                        };
                        exists = Some(b);
                    }
                    other => {
                        return Err(invalid_predicate(format!(
                            "unknown operator `{other}` in `{path}` (supported operators: `not`, `exists`)"
                        )));
                    }
                }
            }
            Ok(ColumnPredicate::Ops { not, exists })
        }
    }
}

/// Deserializes a JSON object into a map of raw JSON values while rejecting duplicate keys.
struct UniqueRawMap<'a>(BTreeMap<String, &'a RawValue>);

impl<'de: 'a, 'a> Deserialize<'de> for UniqueRawMap<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor;
        impl<'de> Visitor<'de> for MapVisitor {
            type Value = UniqueRawMap<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = BTreeMap::new();
                while let Some((k, v)) = map.next_entry::<String, &'de RawValue>()? {
                    if out.insert(k.clone(), v).is_some() {
                        return Err(A::Error::custom(format!("duplicate field `{k}`")));
                    }
                }
                Ok(UniqueRawMap(out))
            }
        }
        deserializer.deserialize_map(MapVisitor)
    }
}

fn parse_raw_scalar(path: &str, raw: &RawValue) -> io::Result<PredicateValue> {
    let text = raw.get().trim();
    match text.as_bytes().first().copied() {
        Some(b't') if text == "true" => Ok(PredicateValue::Bool(true)),
        Some(b'f') if text == "false" => Ok(PredicateValue::Bool(false)),
        Some(b'"') => {
            let s: String = serde_json::from_str(text)
                .map_err(|e| invalid_predicate(format!("`{path}`: {e}")))?;
            if s.contains('\0') {
                return Err(invalid_predicate(format!(
                    "`{path}` string values cannot contain NUL bytes"
                )));
            }
            Ok(PredicateValue::String(s))
        }
        Some(b'-' | b'0'..=b'9') => {
            let dec = DecimalLiteral::parse(text)
                .ok_or_else(|| invalid_predicate(format!("`{path}` number is out of range")))?;
            Ok(PredicateValue::Number(dec))
        }
        _ => {
            Err(invalid_predicate(format!("`{path}` values must be booleans, numbers, or strings")))
        }
    }
}

fn parse_raw_scalar_list(path: &str, raw: &RawValue) -> io::Result<Vec<PredicateValue>> {
    let arr: Vec<&RawValue> =
        serde_json::from_str(raw.get()).map_err(|e| invalid_predicate(format!("`{path}`: {e}")))?;
    if arr.is_empty() {
        return Err(invalid_predicate(format!("`{path}` cannot be an empty array")));
    }
    arr.iter().map(|v| parse_raw_scalar(path, v)).collect()
}

fn parse_raw_column_predicate(col: &str, raw: &RawValue) -> io::Result<ColumnPredicate> {
    let path = format!("where.{col}");
    let text = raw.get().trim();
    match text.as_bytes().first().copied() {
        Some(b'n') if text == "null" => Err(invalid_predicate(format!(
            "`{path}` cannot be null; use {{\"exists\": false}} to match NULL"
        ))),
        Some(b'[') => Ok(ColumnPredicate::In(parse_raw_scalar_list(&path, raw)?)),
        Some(b'{') => {
            let ops: UniqueRawMap<'_> = serde_json::from_str(text)
                .map_err(|e| invalid_predicate(format!("`{path}`: {e}")))?;
            if ops.0.is_empty() {
                return Err(invalid_predicate(format!(
                    "`{path}` cannot be an empty object; use `not` or `exists`"
                )));
            }
            let mut not = None;
            let mut exists = None;
            for (op, op_raw) in ops.0 {
                let op_text = op_raw.get().trim();
                match op.as_str() {
                    "not" => {
                        let op_path = format!("{path}.not");
                        let list = match op_text.as_bytes().first().copied() {
                            Some(b'[') => parse_raw_scalar_list(&op_path, op_raw)?,
                            Some(b't' | b'f' | b'"' | b'-' | b'0'..=b'9') => {
                                vec![parse_raw_scalar(&op_path, op_raw)?]
                            }
                            _ => {
                                return Err(invalid_predicate(format!(
                                    "`{op_path}` must be a boolean, number, string, or non-empty array of them (use {{\"exists\": true}} to exclude NULL)"
                                )));
                            }
                        };
                        not = Some(list);
                    }
                    "exists" => {
                        let b = match op_text {
                            "true" => true,
                            "false" => false,
                            _ => {
                                return Err(invalid_predicate(format!(
                                    "`{path}.exists` must be true or false"
                                )));
                            }
                        };
                        exists = Some(b);
                    }
                    other => {
                        return Err(invalid_predicate(format!(
                            "unknown operator `{other}` in `{path}` (supported operators: `not`, `exists`)"
                        )));
                    }
                }
            }
            Ok(ColumnPredicate::Ops { not, exists })
        }
        _ => Ok(ColumnPredicate::Eq(parse_raw_scalar(&path, raw)?)),
    }
}

fn quote_sql_ident(name: &str, dialect: Dialect) -> String {
    match dialect {
        Dialect::Postgres => format!("\"{}\"", name.replace('"', "\"\"")),
        Dialect::MySql => format!("`{}`", name.replace('`', "``")),
    }
}

fn parse_bool_cell(s: &str) -> Option<bool> {
    if s.eq_ignore_ascii_case("t") || s.eq_ignore_ascii_case("true") || s == "1" {
        Some(true)
    } else if s.eq_ignore_ascii_case("f") || s.eq_ignore_ascii_case("false") || s == "0" {
        Some(false)
    } else {
        None
    }
}

fn matches_value(cell: &str, target: &PredicateValue) -> bool {
    match target {
        PredicateValue::Bool(want) => parse_bool_cell(cell) == Some(*want),
        PredicateValue::Number(want) => DecimalLiteral::parse(cell).as_ref() == Some(want),
        PredicateValue::String(want) => cell == want,
    }
}

impl ColumnPredicate {
    /// `true` when this predicate compares column values (`=`, `IN`, or `not`) rather than only
    /// checking NULL-ness (`exists`).
    pub const fn has_value_check(&self) -> bool {
        !matches!(self, Self::Ops { not: None, .. })
    }

    /// Evaluates this column condition against a single database cell (`None` for SQL NULL).
    pub fn matches_cell(&self, cell: Option<&str>) -> bool {
        match self {
            Self::Eq(target) => cell.is_some_and(|v| matches_value(v, target)),
            Self::In(targets) => cell.is_some_and(|v| targets.iter().any(|t| matches_value(v, t))),
            Self::Ops { not, exists } => {
                if let Some(want_exists) = exists {
                    if cell.is_some() != *want_exists {
                        return false;
                    }
                }
                if let Some(excluded) = not {
                    if let Some(v) = cell {
                        if excluded.iter().any(|t| matches_value(v, t)) {
                            return false;
                        }
                    }
                }
                true
            }
        }
    }

    /// Formats only the universally type- and collation-safe NULL filter (`IS NULL` /
    /// `IS NOT NULL`) for SQL `WHERE` pushdown. All value checks run in the shared Rust matcher so
    /// initial copy, resync, and live CDC always agree regardless of database collations, float
    /// rounding, UUID casing, or cross-type column coercions.
    pub fn to_sql_null_filter(&self, column: &str, dialect: Dialect) -> Option<String> {
        let col = quote_sql_ident(column, dialect);
        let (not_null, is_null) = match dialect {
            // In PostgreSQL, `ROW('Paris', NULL) IS NOT NULL` evaluates to FALSE even though the
            // composite value is non-NULL in WAL; `IS DISTINCT FROM NULL` matches WAL semantics.
            Dialect::Postgres => ("IS DISTINCT FROM NULL", "IS NOT DISTINCT FROM NULL"),
            Dialect::MySql => ("IS NOT NULL", "IS NULL"),
        };
        match self {
            Self::Eq(_) | Self::In(_) | Self::Ops { exists: Some(true), .. } => {
                Some(format!("{col} {not_null}"))
            }
            Self::Ops { exists: Some(false), .. } => Some(format!("{col} {is_null}")),
            Self::Ops { exists: None, .. } => None,
        }
    }
}

impl RowPredicate {
    /// Parses and validates a structured `source.where` JSON object from raw JSON text, preserving
    /// exact decimal digits without routing numbers through `f64`.
    pub fn from_raw_json(raw: &str) -> io::Result<Self> {
        let text = raw.trim();
        if !text.starts_with('{') {
            return Err(invalid_predicate(
                "`where` must be a JSON object mapping column names to conditions",
            ));
        }
        let map: UniqueRawMap<'_> =
            serde_json::from_str(text).map_err(|e| invalid_predicate(e.to_string()))?;
        if map.0.is_empty() {
            return Err(invalid_predicate(
                "`where` cannot be an empty object; omit `where` to include all rows",
            ));
        }
        let mut conditions = BTreeMap::new();
        for (col, cond) in map.0 {
            if !is_valid_sql_ident(&col) {
                return Err(invalid_predicate(format!(
                    "invalid column name {col:?} in `where` (must start with an ASCII letter or `_` and contain only ASCII letters, digits, or `_`, max 64 bytes)"
                )));
            }
            conditions.insert(col.clone(), parse_raw_column_predicate(&col, cond)?);
        }
        Ok(Self { conditions })
    }

    /// Parses and validates a structured `source.where` JSON object.
    pub fn from_json(value: &Value) -> io::Result<Self> {
        let Some(map) = value.as_object() else {
            return Err(invalid_predicate(
                "`where` must be a JSON object mapping column names to conditions",
            ));
        };
        if map.is_empty() {
            return Err(invalid_predicate(
                "`where` cannot be an empty object; omit `where` to include all rows",
            ));
        }
        let mut conditions = BTreeMap::new();
        for (col, cond) in map {
            if !is_valid_sql_ident(col) {
                return Err(invalid_predicate(format!(
                    "invalid column name {col:?} in `where` (must start with an ASCII letter or `_` and contain only ASCII letters, digits, or `_`, max 64 bytes)"
                )));
            }
            conditions.insert(col.clone(), parse_column_predicate(col, cond)?);
        }
        Ok(Self { conditions })
    }

    /// Column names referenced by this predicate, in deterministic order.
    pub fn columns(&self) -> impl Iterator<Item = &str> {
        self.conditions.keys().map(String::as_str)
    }

    /// Column names whose condition checks column values (`=`, `IN`, or `not`), in deterministic
    /// order.
    pub fn value_columns(&self) -> impl Iterator<Item = &str> {
        self.conditions.iter().filter(|(_, pred)| pred.has_value_check()).map(|(k, _)| k.as_str())
    }

    /// `true` when any condition requires Rust post-filtering beyond SQL `IS NULL`/`IS NOT NULL`.
    pub fn has_value_check(&self) -> bool {
        self.conditions.values().any(ColumnPredicate::has_value_check)
    }

    /// Column name and condition pairs, in deterministic order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &ColumnPredicate)> {
        self.conditions.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Builds a SQL `WHERE` predicate expression (without the leading `WHERE` keyword) containing
    /// only universally safe `IS NULL` / `IS NOT NULL` checks. Value predicates are evaluated in
    /// `RowReader::is_excluded`.
    pub fn to_sql_where(&self, dialect: Dialect) -> Option<String> {
        let parts: Vec<String> = self
            .conditions
            .iter()
            .filter_map(|(col, pred)| pred.to_sql_null_filter(col, dialect))
            .collect();
        (!parts.is_empty()).then(|| parts.join(" AND "))
    }

    /// Evaluates every column condition against a row lookup closure (`None` for SQL NULL).
    pub fn matches_row<'a>(&self, cell: impl Fn(&str) -> Option<Cow<'a, str>>) -> bool {
        self.conditions.iter().all(|(col, pred)| pred.matches_cell(cell(col).as_deref()))
    }
}

impl<'de> Deserialize<'de> for RowPredicate {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        Self::from_raw_json(raw.get()).map_err(D::Error::custom)
    }
}

/// One followed table (`schema.table`).
#[derive(Debug, Clone, Default)]
pub struct TableMapping {
    pub schema: String,
    pub table: String,
    /// Column marking a deleted row. Such rows are skipped, and removed when they change. Any value does,
    /// except NULL, empty, and the usual ways to write "no".
    pub soft_delete_col: Option<String>,
    /// Optional structured `source.where` predicate. Rows failing it are excluded on initial copy
    /// and deleted if a live update transitions them out of the matching subset.
    pub row_predicate: Option<RowPredicate>,
    /// Counts the rows that the index leaves out.
    pub skipped: SkippedRows,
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

fn is_list_of_values(value: &Value) -> bool {
    value.as_array().is_some_and(|list| !list.iter().any(|v| v.is_array() || v.is_object()))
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
            // A list of anything else is no list of values, so it is a text that looks like one.
            Self::TextOrList => json(text).filter(is_list_of_values),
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

/// Says that one row cannot become a document. Nothing is wrong with the others.
#[derive(Debug)]
struct BadRow(String);

impl fmt::Display for BadRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadRow {}

fn bad_row(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, BadRow(msg))
}

/// Counts the rows that an index leaves out since its source was last read whole.
#[derive(Debug, Clone, Default)]
pub struct SkippedRows {
    count: Arc<AtomicU64>,
    /// All since a read of the whole source left out none. A source can be read each second.
    seen: Arc<AtomicU64>,
}

impl SkippedRows {
    /// How many skipped rows the log names. After that, one each time their number doubles.
    const NAMED: u64 = 10;

    /// Counts the row that `e` is about. Any other error is given back.
    pub fn skip(&self, label: &str, e: io::Error) -> io::Result<()> {
        if e.get_ref().and_then(|e| e.downcast_ref::<BadRow>()).is_none() {
            return Err(e);
        }
        let n = self.count.fetch_add(1, Ordering::Relaxed) + 1;
        let seen = self.seen.fetch_add(1, Ordering::Relaxed) + 1;
        if seen <= Self::NAMED || seen.is_power_of_two() {
            talonsearch_core::log!(
                "talonsearch: {label}: {e}, so the index leaves this row out ({n} left out)"
            );
        }
        Ok(())
    }

    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// A count of its own for a new read of the whole source.
    #[must_use]
    pub fn for_read(&self) -> Self {
        Self { count: Arc::default(), seen: Arc::clone(&self.seen) }
    }

    /// Takes the count of that read, which is done.
    pub fn take(&self, read: &Self) {
        let n = read.count();
        self.count.store(n, Ordering::Relaxed);
        if n == 0 {
            self.seen.store(0, Ordering::Relaxed);
        }
    }

    /// The count itself, for the status of a server.
    pub fn counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.count)
    }
}

/// Reads documents from rows of one table or query.
#[derive(Debug, Clone)]
pub struct RowReader {
    mapper: Arc<DocMapper>,
    /// `(column, required, kind of filter)`.
    wanted: Vec<(String, bool, Option<FieldKind>)>,
    soft_delete_col: Option<String>,
    row_predicate: Option<RowPredicate>,
}

/// Positions of a `RowReader`'s columns inside one row layout.
#[derive(Debug, Clone)]
pub struct RowLayout {
    id: usize,
    cols: Vec<(usize, Column)>,
    soft_delete: Option<usize>,
    predicates: Vec<(usize, ColumnPredicate)>,
}

impl RowLayout {
    /// Position of the ID column.
    pub const fn id_index(&self) -> usize {
        self.id
    }

    /// Positions of all filter columns (`soft_delete` and `source.where` predicates).
    pub fn filter_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.soft_delete.into_iter().chain(self.predicates.iter().map(|(i, _)| *i))
    }

    /// Positions of all mapped columns (ID and indexed fields).
    pub fn mapped_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.cols.iter().map(|(i, _)| *i)
    }
}

impl RowReader {
    /// Reads rows in the shape described by the index's own schema.
    pub fn for_index(mapper: &Arc<DocMapper>, soft_delete_col: Option<String>) -> Self {
        Self::for_index_with_where(mapper, soft_delete_col, None)
    }

    /// Reads rows in the shape described by the index's own schema, including any `source.where`
    /// filter columns even when they are not indexed fields.
    pub fn for_index_with_where(
        mapper: &Arc<DocMapper>,
        soft_delete_col: Option<String>,
        row_predicate: Option<RowPredicate>,
    ) -> Self {
        let wanted = mapper
            .source_columns()
            .into_iter()
            .map(|(name, required)| {
                let kind = mapper.kind_of(&name);
                (name, required, kind)
            })
            .collect();
        Self { mapper: Arc::clone(mapper), wanted, soft_delete_col, row_predicate }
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
        for (i, _) in &layout.predicates {
            if !out.iter().any(|c| c.name == have[*i].name) {
                out.push(have[*i].clone());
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

    /// All column names this reader may read for a document (ID, explicit fields, optional
    /// default fields, and `soft_delete` when configured).
    pub fn mapped_columns(&self) -> impl Iterator<Item = &str> + '_ {
        self.wanted.iter().map(|(name, _, _)| name.as_str()).chain(self.soft_delete_col.as_deref())
    }

    /// The column that marks deleted rows, if any.
    pub fn soft_delete_column(&self) -> Option<&str> {
        self.soft_delete_col.as_deref()
    }

    /// Configured `source.where` predicate, if any.
    pub const fn row_predicate(&self) -> Option<&RowPredicate> {
        self.row_predicate.as_ref()
    }

    /// `true` when `soft_delete` or `source.where` filtering is active for this reader.
    pub const fn has_row_filter(&self) -> bool {
        self.soft_delete_col.is_some() || self.row_predicate.is_some()
    }

    /// `true` when any optional default mapped column (such as `title` or `body`) is absent from
    /// `have`, so a live WAL consumer may refresh SQL catalog column names to detect unpublished
    /// generated columns.
    pub fn has_missing_optional_column(&self, have: &[Column], ignore_case: bool) -> bool {
        let id = self.mapper.id_name();
        self.wanted.iter().any(|(name, required, _)| {
            !*required
                && name != id
                && !have.iter().any(|c| {
                    if ignore_case {
                        c.name.eq_ignore_ascii_case(name)
                    } else {
                        c.name == *name
                    }
                })
        })
    }

    /// Finds this reader's columns in a row layout. `label` names the table or query in errors.
    pub fn layout(&self, label: &str, have: &[Column], ignore_case: bool) -> io::Result<RowLayout> {
        let (layout, _) = self.places_inner(label, have, ignore_case, false, None)?;
        self.check_id(label, have[layout.id].kind)?;
        Ok(layout)
    }

    /// Like `layout`, but tolerates non-ID mapped, `soft_delete`, or `source.where` columns
    /// missing from `have` (for example, PostgreSQL generated columns or publication column lists).
    /// When `known_sql_cols` is provided (from the table's SQL catalog), an optional default mapped
    /// column that exists in the SQL table but is absent from `have` also sets the returned
    /// `has_missing_column` flag so callers defer to a full-row SQL fetch instead of silently
    /// dropping it.
    pub fn layout_allowing_missing_filters(
        &self,
        label: &str,
        have: &[Column],
        ignore_case: bool,
        known_sql_cols: Option<&[String]>,
    ) -> io::Result<(RowLayout, bool)> {
        let (layout, missing_filter) =
            self.places_inner(label, have, ignore_case, true, known_sql_cols)?;
        self.check_id(label, have[layout.id].kind)?;
        Ok((layout, missing_filter))
    }

    fn places(&self, label: &str, have: &[Column], ignore_case: bool) -> io::Result<RowLayout> {
        self.places_inner(label, have, ignore_case, false, None).map(|(layout, _)| layout)
    }

    fn places_inner(
        &self,
        label: &str,
        have: &[Column],
        ignore_case: bool,
        allow_missing_filters: bool,
        known_sql_cols: Option<&[String]>,
    ) -> io::Result<(RowLayout, bool)> {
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
        // `where` compares the whole text, so it must not stand for several values in the index.
        let is_compared = |i: usize| {
            self.row_predicate
                .as_ref()
                .is_some_and(|pred| pred.value_columns().any(|name| find(name) == Some(i)))
        };
        let mut cols = Vec::with_capacity(self.wanted.len());
        let mut missing_filter = false;
        for (name, required, kind) in &self.wanted {
            match find(name) {
                Some(i) => {
                    let kind = match have[i].kind {
                        // An ID keeps its exact text, which deletes and updates arrive with.
                        _ if name == id => ColumnKind::Text,
                        ColumnKind::Text if kind.is_some() && !is_compared(i) => {
                            ColumnKind::TextOrList
                        }
                        // MySQL has `tinyint(1)` for yes and no, and for small numbers.
                        ColumnKind::Bool if *kind == Some(FieldKind::Number) => ColumnKind::Number,
                        kind => kind,
                    };
                    cols.push((i, Column { name: name.clone(), kind }));
                }
                None if allow_missing_filters
                    && name != id
                    && (*required
                        || known_sql_cols.is_some_and(|known| {
                            known.iter().any(|c| {
                                if ignore_case {
                                    c.eq_ignore_ascii_case(name)
                                } else {
                                    c == name
                                }
                            })
                        })) =>
                {
                    missing_filter = true;
                }
                None if *required => return Err(missing(name)),
                None => {}
            }
        }
        let id = find(id).ok_or_else(|| missing(id))?;
        let soft_delete = match &self.soft_delete_col {
            Some(c) => match find(c) {
                Some(pos) => Some(pos),
                None if allow_missing_filters => {
                    missing_filter = true;
                    None
                }
                None => return Err(missing(c)),
            },
            None => None,
        };
        let mut predicates = Vec::new();
        if let Some(pred) = &self.row_predicate {
            for (col_name, cond) in pred.iter() {
                match find(col_name) {
                    Some(pos) => {
                        let has_many = matches!(
                            have[pos].kind,
                            ColumnKind::Json
                                | ColumnKind::TextList
                                | ColumnKind::NumberList
                                | ColumnKind::BoolList
                        );
                        if has_many && cond.has_value_check() {
                            return Err(invalid(format!(
                                "{label}: `where.{col_name}` only supports `exists` on JSON and array columns"
                            )));
                        }
                        predicates.push((pos, cond.clone()));
                    }
                    None if allow_missing_filters => missing_filter = true,
                    None => return Err(missing(col_name)),
                }
            }
        }
        Ok((RowLayout { id, cols, soft_delete, predicates }, missing_filter))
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

    /// `true` when the row satisfies `source.where` (or when no `where` predicate is configured).
    pub fn matches_where<'a>(
        &self,
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
    ) -> bool {
        layout.predicates.iter().all(|(i, pred)| pred.matches_cell(cell(*i).as_deref()))
    }

    /// `true` when the row should be excluded from the index (soft-deleted or failing `where`).
    pub fn is_excluded<'a>(
        &self,
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>> + Copy,
    ) -> bool {
        self.is_deleted(layout, cell) || !self.matches_where(layout, cell)
    }

    /// `true` when the soft-delete column or any `where` predicate column satisfies `f`.
    pub fn any_filter_column(&self, layout: &RowLayout, f: impl Fn(usize) -> bool) -> bool {
        layout.soft_delete.is_some_and(&f) || layout.predicates.iter().any(|(i, _)| f(*i))
    }

    /// The document a row stands for.
    pub fn read_id<'a>(
        &self,
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
    ) -> io::Result<DocRef> {
        let name = self.mapper.id_name();
        let value = cell(layout.id).ok_or_else(|| bad_row(format!("row has no `{name}`")))?;
        self.mapper
            .parse_ref(&Value::String(value.into_owned()))
            .map_err(|_| bad_row(format!("column `{name}` must be a valid ID")))
    }

    // The mapper explains errors to the sender with the value. Database errors go to the log.
    fn row_error(&self, row: &Map<String, Value>, previous: Option<u64>, why: &str) -> io::Error {
        let id = self.mapper.id_name();
        let number = match row.get(id) {
            None if previous.is_none() => return bad_row(format!("row has no `{id}`")),
            Some(Value::Null) => return bad_row(format!("row has no `{id}`")),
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
            return bad_row(format!("{prefix}{problem}"));
        };
        let expected = match self.mapper.kind_of(name) {
            Some(FieldKind::Date) => "a date",
            Some(FieldKind::Number) => "a number",
            None if name == id => "a valid ID",
            None if self.mapper.has_filter(name) => "a whole number from 0 to 4294967295",
            Some(FieldKind::Text) | None => "text",
        };
        bad_row(format!("{prefix}column `{name}` must be {expected}"))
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
        self.mapper.with_row(prev, &row).map_err(|e| self.row_error(&row, Some(prev.id), &e))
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
    fn a_text_is_a_list_only_when_it_lists_values() {
        for text in [r#"["a","b"]"#, r#"["a",1,true,null]"#, "[]"] {
            assert!(ColumnKind::TextOrList.value(text).is_array(), "{text}");
        }
        let schema = serde_json::from_value(json!({"fields":{"brand":"filter"}})).unwrap();
        let reader = RowReader::for_index(&Arc::new(DocMapper::new(&schema)), None);
        let columns = [("id", ColumnKind::Number), ("brand", ColumnKind::Text)];
        let columns = columns.map(|(name, kind)| Column { name: name.into(), kind });
        let layout = reader.layout("t", &columns, false).unwrap();
        for text in ["[{}]", "[[]]", r#"["a",{"b":1}]"#, r#"[["a"]]"#, "[a]", "["] {
            assert_eq!(ColumnKind::TextOrList.value(text), json!(text));
            let cell = |i| Some(Cow::from(["1", text][i]));
            reader.read_doc(&layout, cell).unwrap();
        }
    }

    #[test]
    fn a_text_that_where_compares_is_one_value() {
        let schema =
            serde_json::from_value(json!({"fields":{"shop":"filter","tags":"filter"}})).unwrap();
        let pred =
            RowPredicate::from_json(&json!({"SHOP": {"not": "b"}, "tags": {"exists": true}}));
        let mapper = Arc::new(DocMapper::new(&schema));
        let reader = RowReader::for_index_with_where(&mapper, None, Some(pred.unwrap()));
        let columns =
            [("id", ColumnKind::Number), ("shop", ColumnKind::Text), ("tags", ColumnKind::Text)]
                .map(|(name, kind)| Column { name: name.into(), kind });
        let layout = reader.layout("t", &columns, true).unwrap();
        let list = r#"["a","b"]"#;
        let cell = |i| Some(Cow::from(["1", list, list][i]));
        assert!(!reader.is_excluded(&layout, cell));
        let row = RowReader::row_map(&layout, cell, |_| false);
        assert_eq!((&row["shop"], &row["tags"]), (&json!(list), &json!(["a", "b"])));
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

    #[test]
    fn row_predicate_evaluates_operators_types_and_null_semantics() {
        let pred = RowPredicate::from_json(&json!({
            "published": true,
            "status": ["active", "pending"],
            "tenant_id": 7,
            "score": 1.5,
            "region": {"not": ["blocked", "test"]},
            "verified_at": {"exists": true},
            "archived_at": {"exists": false},
            "tier": {"not": "free", "exists": true}
        }))
        .unwrap();

        let eval = |row: &[(&str, Option<&str>)]| {
            pred.matches_row(|col| {
                row.iter().find(|(k, _)| *k == col).and_then(|(_, v)| *v).map(Cow::Borrowed)
            })
        };

        // Matches with PG boolean ("t"), numeric formatting ("7.00"), and NULL passing `not`.
        assert!(eval(&[
            ("published", Some("t")),
            ("status", Some("active")),
            ("tenant_id", Some("7.00")),
            ("score", Some("1.50")),
            ("region", None),
            ("verified_at", Some("2026-01-01")),
            ("archived_at", None),
            ("tier", Some("pro")),
        ]));
        // Matches with MySQL boolean ("1") and second IN element.
        assert!(eval(&[
            ("published", Some("1")),
            ("status", Some("pending")),
            ("tenant_id", Some("7")),
            ("score", Some("1.5")),
            ("region", Some("us")),
            ("verified_at", Some("2026-01-01")),
            ("archived_at", None),
            ("tier", Some("enterprise")),
        ]));
        // Fails when boolean is false ("f" / "0") or non-boolean ("2").
        for bad_bool in [Some("f"), Some("0"), Some("false"), Some("2"), None] {
            assert!(!eval(&[
                ("published", bad_bool),
                ("status", Some("active")),
                ("tenant_id", Some("7")),
                ("score", Some("1.5")),
                ("region", Some("us")),
                ("verified_at", Some("2026-01-01")),
                ("archived_at", None),
                ("tier", Some("pro")),
            ]));
        }
        // Fails when `not` matches an excluded value, or when `exists: true` gets NULL.
        assert!(!eval(&[
            ("published", Some("t")),
            ("status", Some("active")),
            ("tenant_id", Some("7")),
            ("score", Some("1.5")),
            ("region", Some("blocked")),
            ("verified_at", Some("2026-01-01")),
            ("archived_at", None),
            ("tier", Some("pro")),
        ]));
        assert!(!eval(&[
            ("published", Some("t")),
            ("status", Some("active")),
            ("tenant_id", Some("7")),
            ("score", Some("1.5")),
            ("region", None),
            ("verified_at", Some("2026-01-01")),
            ("archived_at", None),
            ("tier", None),
        ]));
        // Fails when `exists: false` sees a non-NULL value.
        assert!(!eval(&[
            ("published", Some("t")),
            ("status", Some("active")),
            ("tenant_id", Some("7")),
            ("score", Some("1.5")),
            ("region", None),
            ("verified_at", Some("2026-01-01")),
            ("archived_at", Some("2026-02-01")),
            ("tier", Some("pro")),
        ]));

        // Large 64-bit integer and high-precision NUMERIC(20,16) comparisons must never lose
        // precision through f64 rounding on either cell or predicate target.
        let big = RowPredicate::from_raw_json(r#"{"big_id": 9007199254740993}"#).unwrap();
        assert!(big.matches_row(|_| Some(Cow::Borrowed("9007199254740993"))));
        assert!(!big.matches_row(|_| Some(Cow::Borrowed("9007199254740992"))));

        let exact_one = RowPredicate::from_raw_json(r#"{"amount": 1}"#).unwrap();
        let exact_one_dec =
            RowPredicate::from_raw_json(r#"{"amount": 1.0000000000000000}"#).unwrap();
        let exact_tiny = RowPredicate::from_raw_json(r#"{"amount": 1.0000000000000001}"#).unwrap();
        let not_one = RowPredicate::from_raw_json(r#"{"amount": {"not": 1}}"#).unwrap();
        assert_eq!(exact_one, exact_one_dec);
        assert_ne!(exact_one, exact_tiny);
        assert!(exact_one.matches_row(|_| Some(Cow::Borrowed("1.0000000000000000"))));
        assert!(!exact_one.matches_row(|_| Some(Cow::Borrowed("1.0000000000000001"))));
        assert!(exact_tiny.matches_row(|_| Some(Cow::Borrowed("1.0000000000000001"))));
        assert!(!exact_tiny.matches_row(|_| Some(Cow::Borrowed("1.0000000000000000"))));
        assert!(!not_one.matches_row(|_| Some(Cow::Borrowed("1.0000000000000000"))));
        assert!(not_one.matches_row(|_| Some(Cow::Borrowed("1.0000000000000001"))));
        assert!(not_one.matches_row(|_| None));
        let exact_hundred = RowPredicate::from_raw_json(r#"{"amount": 100}"#).unwrap();
        assert!(exact_hundred.matches_row(|_| Some(Cow::Borrowed("1e2"))));
        assert!(exact_hundred.matches_row(|_| Some(Cow::Borrowed("+100.0000000000000000"))));
        let exact_zero = RowPredicate::from_raw_json(r#"{"amount": 0}"#).unwrap();
        assert!(exact_zero.matches_row(|_| Some(Cow::Borrowed("-0.0000000000000000"))));

        // Direct `serde_json::from_str::<RowPredicate>` also preserves exact large integers and
        // high-precision decimals without f64 rounding.
        let p_big_a: RowPredicate = serde_json::from_str(
            r#"{"big_id": 18446744073709551617, "amount": 1.0000000000000001}"#,
        )
        .unwrap();
        let p_big_b: RowPredicate =
            serde_json::from_str(r#"{"big_id": 18446744073709551616, "amount": 1.0}"#).unwrap();
        assert_ne!(p_big_a, p_big_b);
        assert!(p_big_a.matches_row(|col| match col {
            "big_id" => Some(Cow::Borrowed("18446744073709551617")),
            "amount" => Some(Cow::Borrowed("1.0000000000000001")),
            _ => None,
        }));
        assert!(!p_big_a.matches_row(|col| match col {
            "big_id" => Some(Cow::Borrowed("18446744073709551616")),
            "amount" => Some(Cow::Borrowed("1.0000000000000001")),
            _ => None,
        }));
        assert!(!p_big_a.matches_row(|col| match col {
            "big_id" => Some(Cow::Borrowed("18446744073709551617")),
            "amount" => Some(Cow::Borrowed("1.0000000000000000")),
            _ => None,
        }));
        assert!(!exact_zero.matches_row(|_| Some(Cow::Borrowed("0.0000000000000001"))));
    }

    #[test]
    fn row_predicate_pushes_down_only_null_checks_to_sql() {
        let pred = RowPredicate::from_json(&json!({
            "published": true,
            "status": ["active", "O'Brien"],
            "archived_at": {"exists": false},
            "tier": {"not": "free"},
            "region": {"not": ["a", "b"], "exists": true},
            "tenant_id": 7
        }))
        .unwrap();

        assert_eq!(
            pred.to_sql_where(Dialect::Postgres).as_deref(),
            Some(concat!(
                "\"archived_at\" IS NOT DISTINCT FROM NULL",
                " AND \"published\" IS DISTINCT FROM NULL",
                " AND \"region\" IS DISTINCT FROM NULL",
                " AND \"status\" IS DISTINCT FROM NULL",
                " AND \"tenant_id\" IS DISTINCT FROM NULL",
            ))
        );
        assert_eq!(
            pred.to_sql_where(Dialect::MySql).as_deref(),
            Some(concat!(
                "`archived_at` IS NULL",
                " AND `published` IS NOT NULL",
                " AND `region` IS NOT NULL",
                " AND `status` IS NOT NULL",
                " AND `tenant_id` IS NOT NULL",
            ))
        );

        // `not` without `exists` lets NULL pass, so no SQL WHERE clause is emitted.
        let not_only = RowPredicate::from_json(&json!({"tier": {"not": "free"}})).unwrap();
        assert_eq!(not_only.to_sql_where(Dialect::Postgres), None);
        assert_eq!(not_only.to_sql_where(Dialect::MySql), None);
    }

    #[test]
    fn json_columns_allow_exists_and_reject_value_predicates() {
        let schema: IndexSchema =
            serde_json::from_value(json!({"fields": {"title": "title"}})).unwrap();
        let cols = [
            Column { name: "id".into(), kind: ColumnKind::Number },
            Column { name: "title".into(), kind: ColumnKind::Text },
            Column { name: "meta".into(), kind: ColumnKind::Json },
        ];
        let exists_only = RowPredicate::from_json(&json!({"meta": {"exists": true}})).unwrap();
        let reader_ok = RowReader::for_index_with_where(
            &Arc::new(DocMapper::new(&schema)),
            None,
            Some(exists_only),
        );
        let layout = reader_ok.layout("t", &cols, false).unwrap();
        assert!(!reader_ok
            .is_excluded(&layout, |i| [Some("1"), Some("a"), Some("{}")][i].map(Cow::Borrowed)));
        assert!(
            reader_ok.is_excluded(&layout, |i| [Some("1"), Some("a"), None][i].map(Cow::Borrowed))
        );

        for bad in [
            json!({"meta": "{\"a\":1}"}),
            json!({"meta": ["{\"a\":1}"]}),
            json!({"meta": {"not": "{\"a\":1}"}}),
        ] {
            let pred = RowPredicate::from_json(&bad).unwrap();
            let reader = RowReader::for_index_with_where(
                &Arc::new(DocMapper::new(&schema)),
                None,
                Some(pred),
            );
            let err = reader.layout("t", &cols, false).unwrap_err().to_string();
            assert!(err.contains("only supports `exists` on JSON and array"), "{bad}: {err}");
        }

        // Nor is `{internal}`, as PostgreSQL writes an array, compared with `internal`.
        for kind in [ColumnKind::TextList, ColumnKind::NumberList, ColumnKind::BoolList] {
            let mut cols = cols.clone();
            cols[2].kind = kind;
            assert!(reader_ok.layout("t", &cols, false).is_ok());
            let pred = RowPredicate::from_json(&json!({"meta": {"not": "internal"}})).unwrap();
            let mapper = Arc::new(DocMapper::new(&schema));
            let reader = RowReader::for_index_with_where(&mapper, None, Some(pred));
            let err = reader.layout("t", &cols, false).unwrap_err().to_string();
            assert!(err.contains("only supports `exists` on JSON and array"), "{err}");
        }
    }

    #[test]
    fn row_predicate_rejects_malformed_inputs_and_invalid_identifiers() {
        for (bad, want) in [
            (json!("status = 'active'"), "must be a JSON object"),
            (json!({}), "cannot be an empty object"),
            (json!({"": "active"}), "invalid column name"),
            (json!({"1col": "active"}), "invalid column name"),
            (json!({"a; DROP TABLE x": 1}), "invalid column name"),
            (json!({"a.b": 1}), "invalid column name"),
            (json!({"status": null}), "cannot be null"),
            (json!({"status": {}}), "cannot be an empty object"),
            (json!({"status": []}), "cannot be an empty array"),
            (json!({"status": ["active", null]}), "booleans, numbers, or strings"),
            (json!({"status": {"gt": 5}}), "unknown operator `gt`"),
            (json!({"status": {"exists": "yes"}}), "must be true or false"),
            (json!({"status": {"not": null}}), "exclude NULL"),
            (json!({"status": {"not": []}}), "cannot be an empty array"),
            (json!({"status": "bad\0val"}), "NUL"),
        ] {
            let err = RowPredicate::from_json(&bad).unwrap_err().to_string();
            assert!(err.contains(want), "{bad}: {err}");
        }
    }

    #[test]
    fn row_reader_includes_non_indexed_where_columns_in_select_list_and_layout() {
        let schema: IndexSchema =
            serde_json::from_value(json!({"fields": {"title": "title"}})).unwrap();
        let pred =
            RowPredicate::from_json(&json!({"published": true, "status": "active"})).unwrap();
        let reader = RowReader::for_index_with_where(
            &Arc::new(DocMapper::new(&schema)),
            Some("deleted_at".into()),
            Some(pred),
        );
        let cols = [
            Column { name: "id".into(), kind: ColumnKind::Number },
            Column { name: "title".into(), kind: ColumnKind::Text },
            Column { name: "published".into(), kind: ColumnKind::Bool },
            Column { name: "status".into(), kind: ColumnKind::Text },
            Column { name: "deleted_at".into(), kind: ColumnKind::Text },
            Column { name: "unused_blob".into(), kind: ColumnKind::Text },
        ];
        let selected: Vec<String> =
            reader.select_list("t", &cols, false).unwrap().into_iter().map(|c| c.name).collect();
        assert_eq!(selected, ["id", "title", "deleted_at", "published", "status"]);
        let layout = reader.layout("t", &cols, false).unwrap();
        let matching = [Some("1"), Some("Mug"), Some("t"), Some("active"), None, Some("blob")];
        assert!(!reader.is_excluded(&layout, |i| matching[i].map(Cow::Borrowed)));
        let excluded = [Some("1"), Some("Mug"), Some("f"), Some("active"), None, Some("blob")];
        assert!(reader.is_excluded(&layout, |i| excluded[i].map(Cow::Borrowed)));
        // Missing `where` column fails loudly.
        let missing = reader.layout("t", &cols[..3], false).unwrap_err().to_string();
        assert!(
            missing.contains("no column `status`") || missing.contains("no column `deleted_at`")
        );
    }

    /// A source that is read each second would fill the log with its bad rows.
    #[test]
    fn skipped_rows_are_counted_for_each_read_and_named_once() {
        let skipped = SkippedRows::default();
        let seen = || skipped.seen.load(Ordering::Relaxed);
        for round in 1..=3 {
            let read = skipped.for_read();
            (0..4).for_each(|_| read.skip("table t", bad_row("no".into())).unwrap());
            skipped.take(&read);
            assert_eq!((skipped.count(), seen()), (4, round * 4));
        }
        assert!(skipped.skip("table t", invalid("not a row".into())).is_err());
        skipped.take(&skipped.for_read());
        assert_eq!((skipped.count(), seen()), (0, 0));
    }
}
