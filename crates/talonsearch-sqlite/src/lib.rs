//! Zero-dependency loadable SQLite virtual-table extension backed by TalonSearch.
//!
//! Load from `sqlite3` CLI, Python `sqlite3`, Bun `bun:sqlite`, or Node `better-sqlite3`:
//! ```sql
//! .load ./libtalonsearch_sqlite
//! CREATE VIRTUAL TABLE docs USING talonsearch(path='/tmp/my-idx',
//!   fields='{"title": "title", "law": "code", "body": "text", "status": "filter", "year": "number"}');
//! INSERT INTO docs(rowid, title, law, body, status, year)
//!   VALUES (1, 'Paid Family Leave', 'LAW-1', 'Registered nurses qualify...', 'active', 2026);
//! SELECT rowid, title, score, snippet FROM docs WHERE docs MATCH 'family leave' AND year > 2024 LIMIT 10;
//! ```
#![expect(unsafe_code, reason = "SQLite C-ABI loadable virtual-table extension")]

mod sys;

use crate::sys::{
    sqlite3, sqlite3_api_routines, sqlite3_context, sqlite3_index_info, sqlite3_int64,
    sqlite3_module, sqlite3_value, sqlite3_vtab, sqlite3_vtab_cursor, sqlite_transient, VtabMore,
    SQLITE_BLOB, SQLITE_CONSTRAINT, SQLITE_ERROR, SQLITE_FLOAT, SQLITE_INDEX_CONSTRAINT_EQ,
    SQLITE_INDEX_CONSTRAINT_GE, SQLITE_INDEX_CONSTRAINT_GT, SQLITE_INDEX_CONSTRAINT_ISNOTNULL,
    SQLITE_INDEX_CONSTRAINT_ISNULL, SQLITE_INDEX_CONSTRAINT_LE, SQLITE_INDEX_CONSTRAINT_LIMIT,
    SQLITE_INDEX_CONSTRAINT_LT, SQLITE_INDEX_CONSTRAINT_MATCH, SQLITE_INDEX_CONSTRAINT_OFFSET,
    SQLITE_INDEX_SCAN_UNIQUE, SQLITE_INTEGER, SQLITE_NOMEM, SQLITE_NULL, SQLITE_OK,
    SQLITE_OK_LOAD_PERMANENTLY, SQLITE_READONLY, SQLITE_TEXT, SQLITE_UTF8,
};
use serde_json::{json, Map, Number, Value};
use std::collections::HashMap;
use std::error::Error;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};
use talonsearch_core::doc::{DocInput, FilterSpec, ParsedSearchRequest, SearchHit, SearchRequest};
use talonsearch_core::own::OwnSort;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::{
    read_json_object, with_all_digits, DocMapper, FieldKind, HitPages, IndexState, TalonEngine,
    HUGE_BATCH_DOCS,
};

static SQLITE_API: AtomicPtr<sqlite3_api_routines> = AtomicPtr::new(ptr::null_mut());

/// The hidden columns, which come after those of the fields.
const HIDDEN: [(&str, &str); 8] = [
    ("query", "TEXT"),
    ("score", "REAL"),
    ("snippet", "TEXT"),
    ("filter", "TEXT"),
    ("sort_by", "TEXT"),
    ("highlighted_title", "TEXT"),
    ("allow_typos", "INTEGER"),
    ("typed_words_first", "INTEGER"),
];
const COL_QUERY: usize = 0;
const COL_SCORE: usize = 1;
const COL_SNIPPET: usize = 2;
const COL_FILTER: usize = 3;
const COL_SORT_BY: usize = 4;
const COL_HIGHLIGHTED_TITLE: usize = 5;
const COL_ALLOW_TYPOS: usize = 6;
const COL_TYPED_WORDS_FIRST: usize = 7;
/// `WHERE docs MATCH ..` needs a column with the name of the table.
const COL_TABLE_MATCH: usize = 8;
/// SQLite's names of the ID, which a column would hide.
const ROW_IDS: [&str; 3] = ["rowid", "_rowid_", "oid"];

/// What SQL can do with the column of a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Customer,
    /// Compare and order, as with any column.
    Own(FieldKind),
    /// `MATCH` at most.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Column {
    name: String,
    kind: Kind,
}

/// A column for each field of the index but its ID, which is the row ID. SQLite does not tell capitals
/// apart in names, and some are taken: such a field has no column.
fn columns_of(schema: &IndexSchema, table_name: &str) -> (Vec<Column>, Option<String>) {
    let fields = &schema.fields;
    let mut columns: Vec<Column> = Vec::new();
    let mut missing = None;
    let id = fields.id();
    for name in fields.names().filter(|name| *name != id) {
        let hidden = HIDDEN.iter().map(|(name, _)| *name).chain([table_name]).chain(ROW_IDS);
        let is_taken = hidden
            .chain(columns.iter().map(|c| c.name.as_str()))
            .any(|taken| taken.eq_ignore_ascii_case(name));
        if is_taken || name.contains('\0') {
            missing.get_or_insert_with(|| name.to_owned());
            continue;
        }
        let kind = match fields.kind_of(name) {
            Some(kind) => Kind::Own(kind),
            None if fields.customer() == Some(name) => Kind::Customer,
            None => Kind::Other,
        };
        columns.push(Column { name: name.to_owned(), kind });
    }
    (columns, missing)
}

fn build_vtab_schema(table_name: &str, columns: &[Column]) -> std::ffi::CString {
    let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    let of_field = |column: &Column| {
        let affinity = match column.kind {
            Kind::Customer => " INTEGER",
            Kind::Own(FieldKind::Number) => " NUMERIC",
            Kind::Own(_) | Kind::Other => " TEXT",
        };
        quoted(&column.name) + affinity
    };
    let mut all: Vec<String> = columns.iter().map(of_field).collect();
    all.extend(HIDDEN.iter().map(|(name, kind)| format!("{name} HIDDEN {kind}")));
    if has_table_column(table_name) {
        all.push(quoted(table_name) + " HIDDEN TEXT");
    }
    // No name has a zero byte.
    std::ffi::CString::new(format!("CREATE TABLE x({})", all.join(", "))).unwrap_or_default()
}

fn has_table_column(table_name: &str) -> bool {
    let mut taken = HIDDEN.iter().map(|(name, _)| *name).chain(ROW_IDS);
    !table_name.is_empty() && !taken.any(|name| name.eq_ignore_ascii_case(table_name))
}

const IDX_NEED_DOCS: c_int = 1 << 0;
const IDX_NEED_MARKS: c_int = 1 << 1;
const IDX_BY_ROWID: c_int = 1 << 2;
const IDX_NEED_SCORES: c_int = 1 << 3;
const IDX_BY_ID: c_int = 1 << 4;
const IDX_BY_ID_DESC: c_int = 1 << 5;
const IDX_MANY_COLUMNS: c_int = 1 << 6;

const TAG_QUERY: u8 = b'q';
/// `MATCH` with the column of a field.
const TAG_QUERY_IN: u8 = b'T';
const TAG_ROWID: u8 = b'r';
const TAG_CUSTOMER: u8 = b't';
const TAG_FILTER_JSON: u8 = b'f';
const TAG_SORT_BY: u8 = b'o';
const TAG_ALLOW_TYPOS: u8 = b'n';
const TAG_TYPED_WORDS_FIRST: u8 = b'w';
/// Rows that these leave out cannot match. SQLite compares the others with what their column shows.
const TAG_OWN_EQ: u8 = b'E';
const TAG_OWN_FROM: u8 = b'A';
const TAG_OWN_TO: u8 = b'Z';
const TAG_OWN_NULL: u8 = b'U';
const TAG_OWN_NOT_NULL: u8 = b'V';
/// After those with a value: the column that the rows come in the order of.
const TAG_OWN_ORDER: u8 = b'S';
const TAG_OWN_ORDER_DESC: u8 = b'D';
const TAG_LIMIT: u8 = b'k';
/// The rows to leave out here.
const TAG_OFFSET: u8 = b'p';

/// What the arguments of `xFilter` are, from `xBestIndex`: a tag for each, and the place of its column.
fn plan_text(args: &[(u8, usize)]) -> String {
    let one = |(tag, at): &(u8, usize)| format!("{}{at:03x}", char::from(*tag));
    args.iter().map(one).collect::<Vec<_>>().concat()
}

fn read_plan(text: &[u8]) -> Vec<(u8, usize)> {
    let place = |at: &[u8]| usize::from_str_radix(std::str::from_utf8(at).ok()?, 16).ok();
    let one = |[tag, at @ ..]: &[u8; 4]| (*tag, place(at).unwrap_or(usize::MAX));
    text.as_chunks().0.iter().map(one).collect()
}

/// Before SQLite 3.46.0, `sqlite3WhereAddLimit` also gives LIMIT/OFFSET to a virtual table when a
/// same-table comparison (such as `price >= in_stock`) is omitted from `aConstraint`, and gives a
/// `UNION ALL`'s shared OFFSET to a leg that is only one part of it.
const SQLITE_TRUSTS_LIMIT: c_int = 3_046_000;

#[inline]
unsafe fn api() -> Option<&'static sqlite3_api_routines> {
    let p = SQLITE_API.load(Ordering::Acquire);
    if p.is_null() {
        None
    } else {
        Some(&*p)
    }
}

unsafe fn sqlite_strdup(a: &sqlite3_api_routines, s: &str) -> *mut c_char {
    let bytes = s.as_bytes();
    let p = (a.malloc)((bytes.len() + 1) as c_int).cast::<u8>();
    if p.is_null() {
        return ptr::null_mut();
    }
    ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
    *p.add(bytes.len()) = 0;
    p.cast::<c_char>()
}

unsafe fn set_err(a: &sqlite3_api_routines, pz_err: *mut *mut c_char, msg: &str) {
    if !pz_err.is_null() {
        *pz_err = sqlite_strdup(a, msg);
    }
}

unsafe fn set_vtab_err(a: &sqlite3_api_routines, vtab: *mut sqlite3_vtab, msg: &str) {
    if !vtab.is_null() {
        if !(*vtab).zErrMsg.is_null() {
            (a.free)((*vtab).zErrMsg.cast::<c_void>());
        }
        (*vtab).zErrMsg = sqlite_strdup(a, msg);
    }
}

#[inline]
unsafe fn is_null_val(a: &sqlite3_api_routines, val: *mut sqlite3_value) -> bool {
    val.is_null() || (a.value_type)(val) == SQLITE_NULL
}

unsafe fn val_to_string(a: &sqlite3_api_routines, val: *mut sqlite3_value) -> String {
    if is_null_val(a, val) {
        return String::new();
    }
    let ptr = (a.value_text)(val);
    if ptr.is_null() {
        return String::new();
    }
    let len = (a.value_bytes)(val).max(0) as usize;
    let slice = std::slice::from_raw_parts(ptr, len);
    String::from_utf8_lossy(slice).into_owned()
}

/// A value as JSON.
unsafe fn val_to_json(a: &sqlite3_api_routines, val: *mut sqlite3_value) -> Value {
    if is_null_val(a, val) {
        return Value::Null;
    }
    match (a.value_type)(val) {
        SQLITE_INTEGER => (a.value_int64)(val).into(),
        SQLITE_FLOAT => {
            let number = (a.value_double)(val);
            // JSON has no infinity. As a text it is refused, where null would be stored.
            Number::from_f64(number).map_or_else(|| number.to_string().into(), Value::Number)
        }
        _ => Value::String(val_to_string(a, val)),
    }
}

/// `'["a","b"]'` in a column that is written is two texts, as in a document.
fn with_lists(value: Value) -> Value {
    let text = value.as_str().filter(|text| text.trim_start().starts_with('['));
    let list = text.and_then(|text| serde_json::from_str(&with_all_digits(text)).ok());
    list.filter(Value::is_array).unwrap_or(value)
}

/// The whole number that `val` is equal to. As in SQLite, nothing is rounded, and a text of a number is that
/// number.
unsafe fn whole_number(a: &sqlite3_api_routines, val: *mut sqlite3_value) -> Option<i64> {
    match (a.value_numeric_type)(val) {
        SQLITE_INTEGER => Some((a.value_int64)(val)),
        SQLITE_FLOAT => {
            let number = (a.value_double)(val);
            // As `i64`, the largest one becomes another number.
            let is_whole =
                number.fract() == 0.0 && (-(2f64.powi(63))..2f64.powi(63)).contains(&number);
            is_whole.then_some(number as i64)
        }
        _ => None,
    }
}

/// The number that a customer or a row ID is to be.
unsafe fn number_to_write(
    a: &sqlite3_api_routines,
    val: *mut sqlite3_value,
    name: &str,
    most: i64,
) -> Result<i64, String> {
    if let Some(number) = whole_number(a, val).filter(|number| (0..=most).contains(number)) {
        return Ok(number);
    }
    Err(format!("`{name}` must be a whole number in 0..={most}, got {}", val_to_string(a, val)))
}

/// Lets through only documents of these customers. `false` when that leaves none.
fn narrow_customers(filter: &mut FilterSpec, only: Vec<u32>) -> bool {
    let allowed = filter.tenant_ids.get_or_insert_with(|| only.clone());
    allowed.retain(|customer| only.contains(customer));
    !allowed.is_empty()
}

/// Reads the column `filter` of a query.
fn read_filter_json(mapper: &DocMapper, raw: &str) -> Result<FilterSpec, String> {
    // A field that is repeated could narrow the search less than its first value.
    let given = read_json_object(raw.as_bytes()).map_err(|e| e.to_string());
    let filter = given.and_then(|given| mapper.read_filter(Value::Object(given)));
    filter.map_err(|e| format!("invalid filter JSON: {e}"))
}

/// Intersects a sorted, deduplicated list `src` into `dst` in O(|dst| + |src|) time.
fn intersect_sorted<T: Ord>(dst: &mut Option<Vec<T>>, mut src: Vec<T>) -> bool {
    src.sort_unstable();
    src.dedup();
    let Some(existing) = dst.as_mut() else {
        let ok = !src.is_empty();
        *dst = Some(src);
        return ok;
    };
    existing.sort_unstable();
    existing.dedup();
    let mut merged = Vec::with_capacity(existing.len().min(src.len()));
    let mut a = std::mem::take(existing).into_iter().peekable();
    let mut b = src.into_iter().peekable();
    while let (Some(x), Some(y)) = (a.peek(), b.peek()) {
        match x.cmp(y) {
            std::cmp::Ordering::Less => {
                a.next();
            }
            std::cmp::Ordering::Greater => {
                b.next();
            }
            std::cmp::Ordering::Equal => {
                merged.push(a.next().unwrap());
                b.next();
            }
        }
    }
    *existing = merged;
    !existing.is_empty()
}

/// `false` when no document passes both. Always merges every constraint (including customer scope)
/// so callers can still run `check_customer_filter` on empty or disjoint intersections.
fn merge_filter_spec(dst: &mut FilterSpec, src: FilterSpec) -> bool {
    let mut non_empty = true;
    if let Some(src_ids) = src.id_filter() {
        let dst_ids = dst.id_filter_mut();
        if let Some(ex) = &src_ids.exclude_ids {
            let dst_ex = dst_ids.exclude_ids.get_or_insert_with(Vec::new);
            dst_ex.extend(ex.iter().copied());
            dst_ex.sort_unstable();
            dst_ex.dedup();
        }
        if let Some(ex_keys) = &src_ids.exclude_id_keys {
            let dst_ex = dst_ids.exclude_id_keys.get_or_insert_with(Vec::new);
            dst_ex.extend(ex_keys.iter().cloned());
            dst_ex.sort_unstable();
            dst_ex.dedup();
        }
        if let Some(ids) = &src_ids.ids {
            non_empty &= intersect_sorted(&mut dst_ids.ids, ids.clone());
        }
        if let Some(keys) = &src_ids.id_keys {
            non_empty &= intersect_sorted(&mut dst_ids.id_keys, keys.clone());
        }
    }
    dst.extend_any_groups(src.any_groups().to_vec());
    dst.own.extend(src.own);
    let customer = src.tenant_id.map(|customer| vec![customer]);
    if let Some(only) = src.tenant_ids.or(customer) {
        non_empty &= narrow_customers(dst, only);
    }
    non_empty
}

enum PendingWrite {
    Upsert(DocInput),
    Delete(u64),
}

impl PendingWrite {
    const fn id(&self) -> u64 {
        match self {
            Self::Upsert(doc) => doc.id,
            Self::Delete(id) => *id,
        }
    }
}

/// The writes of a transaction, in order.
#[derive(Default)]
struct Pending {
    writes: Vec<PendingWrite>,
    /// The place of the last one for each document.
    last: HashMap<u64, usize>,
}

impl Pending {
    fn push(&mut self, write: PendingWrite) {
        self.last.insert(write.id(), self.writes.len());
        self.writes.push(write);
    }

    fn last_of(&self, id: u64) -> Option<&PendingWrite> {
        self.last.get(&id).map(|&at| &self.writes[at])
    }

    fn truncate(&mut self, len: usize) {
        self.writes.truncate(len);
        self.last = (0..).zip(&self.writes).map(|(at, write)| (write.id(), at)).collect();
    }
}

#[repr(C)]
struct TalonVtab {
    base: sqlite3_vtab,
    engine: TalonEngine,
    columns: Vec<Column>,
    missing_column: Option<String>,
    /// Of each search, 2,000 when it is not set.
    search_timeout_ms: Option<u64>,
    read_only: bool,
    in_tx: bool,
    pending: Pending,
    /// The index as it was before `xSync` wrote to it, and the IDs it wrote, until the transaction ends.
    written: Option<(IndexState, Vec<u64>)>,
    savepoints: Vec<(c_int, usize)>,
}

#[repr(C)]
struct TalonCursor {
    base: sqlite3_vtab_cursor,
    hits: Vec<SearchHit>,
    pos: usize,
    /// Decoded only if the statement reads several columns of this row.
    many_columns: bool,
    read_column: bool,
    values: Option<Value>,
    /// The hits after `hits`, if there are more. Holds the state of the index that the statement reads,
    /// so it goes as soon as the last row is read or the statement ends.
    more: Option<HitPages>,
    /// The search for the hits after those, if it is another one.
    then: Option<(IndexState, SearchRequest)>,
}

impl TalonCursor {
    /// Finds the first rows. `own` has what the columns are compared with, `order` the one that SQLite wants
    /// the rows in the order of, and whether from the last on.
    fn search(
        &mut self,
        vt: &TalonVtab,
        mut request: SearchRequest,
        limit: Option<usize>,
        mut own: Vec<(u8, usize, Value)>,
        order: Option<(&Column, bool)>,
    ) -> Result<(), Box<dyn Error>> {
        let state = vt.engine.state()?;
        let has_lists = |own: &Column| matches!(own.kind, Kind::Own(kind) if state.has_several(&own.name, kind));
        let ask = |own: &Column, asked: Value| {
            vt.engine.mapper().read_filter(json!({ &own.name: asked })).map(|filter| filter.own)
        };
        // A row with several values shows a text that comes after every number and date.
        let mut has_end = Vec::new();
        own.sort_by_key(|&(tag, ..)| tag == TAG_OWN_FROM);
        for (tag, at, value) in own {
            let own = vt.columns.get(at).ok_or("no such column")?;
            let asked = match (tag, vt.comparable(own, value)) {
                (TAG_OWN_NULL, _) => json!({ "exists": false }),
                (TAG_OWN_NOT_NULL, _) => json!({ "exists": true }),
                (TAG_OWN_EQ, Some(value)) => value,
                (TAG_OWN_TO, Some(value)) => {
                    has_end.push(at);
                    json!({ "max": value })
                }
                (TAG_OWN_FROM, Some(value)) if has_end.contains(&at) || !has_lists(own) => {
                    json!({ "min": value })
                }
                _ => continue,
            };
            // An error is for a value that no row has, such as an empty text. SQLite can compare with it.
            if let Ok(asked) = ask(own, asked) {
                request.filter.own.extend(asked);
            }
        }
        if let Some((own, descending)) = order {
            let sign = if descending { "-" } else { "" };
            request.sort =
                vt.engine.mapper().read_sort(&json!([format!("{sign}{}", own.name)]))?.into();
            if !descending && !has_lists(own) {
                // SQL has the rows without a value first, the index has them last.
                let mut then = request.clone();
                then.filter.own.extend(ask(own, json!({ "exists": true }))?);
                self.then = Some((state.clone(), then));
                request.filter.own.extend(ask(own, json!({ "exists": false }))?);
            }
        }
        let Some((own, descending)) = order.filter(|(own, _)| has_lists(own)) else {
            (self.hits, self.more) = vt.engine.first_hits_in(state, request, limit)?;
            return Ok(self.read_on(vt)?);
        };
        // A list that came after SQLite made its plan. The index has another place for it: SQL has nothing
        // first, then numbers and dates, which are in order, and then the texts of lists.
        let place = |hit: &SearchHit| match hit.doc.as_ref().map(|doc| vt.shown(doc, own)) {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) if text.starts_with('[') => text,
            Some(_) => "0".to_owned(),
        };
        (self.hits, self.more) = vt.engine.first_hits_by(state, request, &place, descending)?;
        Ok(self.read_on(vt)?)
    }

    /// Reads on until there are hits, or nothing is left.
    fn read_on(&mut self, vt: &TalonVtab) -> std::io::Result<()> {
        loop {
            if !self.hits.is_empty() {
                return Ok(());
            }
            (self.hits, self.more) = if let Some(more) = self.more.take() {
                vt.engine.next_hits(more)?
            } else if let Some((state, request)) = self.then.take() {
                vt.engine.first_hits_in(state, request, None)?
            } else {
                return Ok(());
            };
        }
    }
}

impl TalonVtab {
    /// The place of a hidden column among them.
    fn hidden(&self, column: c_int) -> Option<usize> {
        usize::try_from(column).ok()?.checked_sub(self.columns.len())
    }

    fn column(&self, column: c_int) -> Option<(usize, &Column)> {
        let at = usize::try_from(column).ok()?;
        self.columns.get(at).map(|column| (at, column))
    }

    /// One that SQL can compare and order by.
    fn own(&self, column: c_int) -> Option<(usize, &Column, FieldKind)> {
        let (at, column) = self.column(column)?;
        let Kind::Own(kind) = column.kind else { return None };
        Some((at, column, kind))
    }

    /// What a row shows in a column. The values to compare are those that a search compares: each once
    /// and in order, and every date in the same form. A list is JSON, which an `INSERT` takes too.
    fn shown(&self, doc: &DocInput, column: &Column) -> Value {
        let mapper = self.engine.mapper();
        let value = if let Kind::Own(_) = column.kind {
            mapper.filter_values(doc, &column.name)
        } else {
            return Self::as_column(doc, column, mapper.value_of(doc, &column.name));
        };
        Self::as_column(doc, column, Self::one_or_list(value))
    }

    fn one_or_list(mut values: Vec<Value>) -> Value {
        match values.len() {
            0 => Value::Null,
            1 => values.remove(0),
            _ => values.into(),
        }
    }

    fn as_column(doc: &DocInput, column: &Column, value: Value) -> Value {
        match value {
            Value::String(ref text) if column.kind == Kind::Customer => {
                let digits = text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    doc.tenant_id.into()
                } else {
                    value
                }
            }
            Value::Bool(_) | Value::Array(_) | Value::Object(_) => value.to_string().into(),
            other => other,
        }
    }

    /// The value in a comparison with a column, if the index can leave out rows by it. It does so for one
    /// that rows can show: a text of several values begins with `[`, and a date has one form, of which this
    /// can be the beginning. SQLite turns texts into numbers, and the other way round, by rules of its own.
    fn comparable(&self, own: &Column, value: Value) -> Option<Value> {
        let fits = match own.kind {
            Kind::Own(FieldKind::Text) => value.as_str().is_some_and(|text| !text.starts_with('[')),
            Kind::Own(FieldKind::Date) => value.as_str().is_some_and(|text| {
                let shown = self.engine.mapper().plain_values(&own.name, &value);
                shown.iter().any(|date| date.as_str().is_some_and(|date| date.starts_with(text)))
            }),
            Kind::Own(FieldKind::Number) => value.is_number(),
            Kind::Customer | Kind::Other => false,
        };
        fits.then_some(value)
    }

    /// A document as this transaction has it so far.
    fn doc_so_far(&self, id: u64) -> std::io::Result<Option<DocInput>> {
        match self.pending.last_of(id) {
            Some(PendingWrite::Upsert(doc)) => Ok(Some(doc.clone())),
            Some(PendingWrite::Delete(_)) => Ok(None),
            None => self.engine.get_doc(id),
        }
    }
}

/// The text of an argument. In quotes, two of them are one, as everywhere in SQL.
fn unquote_arg(s: &str) -> String {
    let t = s.trim();
    let inside = |quote: &str| {
        let text = t.strip_prefix(quote)?.strip_suffix(quote)?;
        Some(text.replace(&quote.repeat(2), quote))
    };
    inside("'").or_else(|| inside("\"")).unwrap_or_else(|| t.to_owned())
}

/// Reads the column `sort_by`: names of fields as in `sort`, `-price,id`.
fn read_sort_by(mapper: &DocMapper, given: &str) -> Result<Vec<OwnSort>, String> {
    if matches!(given.trim().to_ascii_lowercase().as_str(), "" | "relevance") {
        return Ok(Vec::new());
    }
    mapper.read_sort(&given.split(',').map(str::trim).collect())
}

unsafe fn connect_or_create(
    db: *mut sqlite3,
    argc: c_int,
    argv: *const *const c_char,
    pp_vtab: *mut *mut sqlite3_vtab,
    pz_err: *mut *mut c_char,
) -> c_int {
    let Some(a) = api() else {
        return SQLITE_ERROR;
    };
    let mut index_path: Option<PathBuf> = None;
    let mut schema = IndexSchema::default();
    let mut read_only_live = false;
    let mut search_timeout_ms = None;

    for i in 3..argc {
        let raw = CStr::from_ptr(*argv.offset(i as isize)).to_string_lossy();
        let Some((k, v)) = raw.split_once('=') else {
            set_err(a, pz_err, &format!("expected key=value argument, got: {raw}"));
            return SQLITE_ERROR;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = unquote_arg(v);
        match key.as_str() {
            "path" | "index_dir" => index_path = Some(PathBuf::from(val)),
            "language" | "fields" => {
                let read = if key == "fields" {
                    serde_json::from_str(&val).map(|fields| schema.fields = fields)
                } else {
                    serde_json::from_value(val.into()).map(|language| schema.language = language)
                };
                if let Err(e) = read {
                    set_err(a, pz_err, &format!("invalid {key}: {e}"));
                    return SQLITE_ERROR;
                }
            }
            "mode" => match val.to_ascii_lowercase().as_str() {
                "rw" | "read_write" => read_only_live = false,
                "ro" | "ro_live" | "read_only_live" => read_only_live = true,
                other => {
                    set_err(a, pz_err, &format!("invalid mode '{other}' (expected rw or ro_live)"));
                    return SQLITE_ERROR;
                }
            },
            "search_timeout_ms" => {
                search_timeout_ms = val.parse::<u64>().ok();
                if search_timeout_ms.is_none() {
                    let why = format!("invalid search_timeout_ms '{val}' (expected whole milliseconds, 0 for no limit)");
                    set_err(a, pz_err, &why);
                    return SQLITE_ERROR;
                }
            }
            other => {
                let why = format!("unknown talonsearch option: {other} (the options are path, fields, language, mode and search_timeout_ms)");
                set_err(a, pz_err, &why);
                return SQLITE_ERROR;
            }
        }
    }

    let Some(dir) = index_path else {
        set_err(a, pz_err, "talonsearch virtual table requires path='<index_dir>'");
        return SQLITE_ERROR;
    };

    let has_text_ids =
        "SQLite row IDs are whole numbers; the IDs of this index are texts (`text_id`)";
    // Before it makes a folder.
    if schema.fields.has_text_ids() {
        set_err(a, pz_err, has_text_ids);
        return SQLITE_ERROR;
    }
    let engine = if read_only_live {
        TalonEngine::open_read_only_live(&dir)
    } else {
        TalonEngine::open_or_create(&dir, schema)
    };
    let engine = match engine {
        Ok(e) => e,
        Err(e) => {
            set_err(
                a,
                pz_err,
                &format!("failed to open TalonSearch index '{}': {e}", dir.display()),
            );
            return SQLITE_ERROR;
        }
    };
    if engine.mapper().has_string_ids() {
        set_err(a, pz_err, has_text_ids);
        return SQLITE_ERROR;
    }

    let table_name = if argc >= 3 && !(*argv.add(2)).is_null() {
        CStr::from_ptr(*argv.add(2)).to_string_lossy().into_owned()
    } else {
        String::new()
    };
    let (columns, missing_column) = columns_of(engine.schema(), &table_name);
    let schema_sql = build_vtab_schema(&table_name, &columns);
    let rc = (a.declare_vtab)(db, schema_sql.as_ptr());
    if rc != SQLITE_OK {
        return rc;
    }

    let boxed = Box::new(TalonVtab {
        base: sqlite3_vtab { pModule: ptr::null(), nRef: 0, zErrMsg: ptr::null_mut() },
        engine,
        columns,
        missing_column,
        search_timeout_ms,
        read_only: read_only_live,
        in_tx: false,
        pending: Pending::default(),
        written: None,
        savepoints: Vec::new(),
    });
    *pp_vtab = Box::into_raw(boxed).cast::<sqlite3_vtab>();
    SQLITE_OK
}

unsafe extern "C" fn x_create(
    db: *mut sqlite3,
    _aux: *mut c_void,
    argc: c_int,
    argv: *const *const c_char,
    pp_vtab: *mut *mut sqlite3_vtab,
    pz_err: *mut *mut c_char,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| connect_or_create(db, argc, argv, pp_vtab, pz_err)))
        .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_connect(
    db: *mut sqlite3,
    _aux: *mut c_void,
    argc: c_int,
    argv: *const *const c_char,
    pp_vtab: *mut *mut sqlite3_vtab,
    pz_err: *mut *mut c_char,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| connect_or_create(db, argc, argv, pp_vtab, pz_err)))
        .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_disconnect(vtab: *mut sqlite3_vtab) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if !vtab.is_null() {
            drop(Box::from_raw(vtab.cast::<TalonVtab>()));
        }
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_best_index(vtab: *mut sqlite3_vtab, info: *mut sqlite3_index_info) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(a) = api() else {
            return SQLITE_ERROR;
        };
        let vt = &*vtab.cast::<TalonVtab>();
        // SQLite's function gets the whole of `info`, so it is not borrowed then.
        let api = SQLITE_API.load(Ordering::Acquire);
        let more = VtabMore::of(api);
        let rhs = ((a.libversion_number)() >= 3_038_000).then(|| {
            api.cast::<usize>().add(sys::VTAB_RHS_VALUE).cast::<sys::VtabRhsValue>().read()
        });
        // Whether texts are compared as they are, as the index does. Another collation is left to SQLite.
        let exact: Vec<_> = (0..(*info).nConstraint)
            .map(|at| {
                let name = more.map(|api| (api.collation)(info, at)).filter(|name| !name.is_null());
                let binary = name.is_some_and(|name| {
                    CStr::from_ptr(name).to_bytes().eq_ignore_ascii_case(b"BINARY")
                });
                // Customer 0 also holds blank and missing values. SQLite must compare those,
                // and any operand not known to be a positive customer, before it counts rows.
                let c = &*(*info).aConstraint.offset(at as isize);
                let customer = c.op == SQLITE_INDEX_CONSTRAINT_EQ
                    && matches!(
                        vt.column(c.iColumn),
                        Some((_, Column { kind: Kind::Customer, .. }))
                    )
                    && rhs.is_some_and(|value| {
                        let mut val = ptr::null_mut();
                        value(info, at, &raw mut val) == SQLITE_OK
                            && !val.is_null()
                            && whole_number(a, val)
                                .is_some_and(|n| (1..=i64::from(u32::MAX)).contains(&n))
                    });
                (binary, customer)
            })
            .collect();
        let info = &mut *info;
        let mut idx_num: c_int = 0;
        // The last bit stands for all columns from the 64th on.
        let count = vt.columns.len();
        let is_used = |column: usize| info.colUsed >> column.min(63) & 1 != 0;
        if (0..count).any(is_used) {
            idx_num |= IDX_NEED_DOCS;
            if info.colUsed.count_ones() > 1 {
                idx_num |= IDX_MANY_COLUMNS;
            }
        }
        if is_used(count + COL_SNIPPET) || is_used(count + COL_HIGHLIGHTED_TITLE) {
            idx_num |= IDX_NEED_MARKS;
        }
        if is_used(count + COL_SCORE) {
            idx_num |= IDX_NEED_SCORES;
        }

        let mut plan: Vec<(u8, usize)> = Vec::new();
        let mut argc = 0i32;
        let mut has_query = false;
        let mut has_rowid = false;
        let mut has_sort_by = false;
        let mut has_usable_customer_scope = false;
        let mut has_unusable_customer_scope = false;
        let mut all_where_omitted = true;
        let mut limit_idx: Option<c_int> = None;
        let mut offset_idx: Option<c_int> = None;

        for i in 0..info.nConstraint {
            let c = &*info.aConstraint.offset(i as isize);
            if c.op == SQLITE_INDEX_CONSTRAINT_LIMIT {
                if c.usable != 0 {
                    limit_idx = Some(i);
                }
                continue;
            }
            if c.op == SQLITE_INDEX_CONSTRAINT_OFFSET {
                if c.usable != 0 {
                    offset_idx = Some(i);
                }
                continue;
            }
            if c.usable == 0 {
                let is_customer_scope = c.op == SQLITE_INDEX_CONSTRAINT_EQ
                    && (matches!(
                        vt.column(c.iColumn),
                        Some((_, Column { kind: Kind::Customer, .. }))
                    ) || vt.hidden(c.iColumn) == Some(COL_FILTER));
                has_unusable_customer_scope |= is_customer_scope;
                all_where_omitted = false;
                continue;
            }
            let has_value =
                !matches!(c.op, SQLITE_INDEX_CONSTRAINT_ISNULL | SQLITE_INDEX_CONSTRAINT_ISNOTNULL);
            // The words of a field are searched as those of any other.
            let own = vt.own(c.iColumn).filter(|_| c.op != SQLITE_INDEX_CONSTRAINT_MATCH);
            if own.is_some() && has_value && !exact[i as usize].0 {
                all_where_omitted = false;
                continue;
            }
            let usage = &mut *info.aConstraintUsage.offset(i as isize);
            if let Some((at, _, kind)) = own {
                all_where_omitted = false;
                let has_ranges = kind != FieldKind::Text;
                let tag = match c.op {
                    SQLITE_INDEX_CONSTRAINT_EQ => TAG_OWN_EQ,
                    SQLITE_INDEX_CONSTRAINT_GE | SQLITE_INDEX_CONSTRAINT_GT if has_ranges => {
                        TAG_OWN_FROM
                    }
                    SQLITE_INDEX_CONSTRAINT_LE | SQLITE_INDEX_CONSTRAINT_LT if has_ranges => {
                        TAG_OWN_TO
                    }
                    SQLITE_INDEX_CONSTRAINT_ISNULL => TAG_OWN_NULL,
                    SQLITE_INDEX_CONSTRAINT_ISNOTNULL => TAG_OWN_NOT_NULL,
                    _ => continue,
                };
                argc += 1;
                usage.argvIndex = argc;
                plan.push((tag, at));
                continue;
            }
            let is_match = c.op == SQLITE_INDEX_CONSTRAINT_MATCH;
            let is_equal = c.op == SQLITE_INDEX_CONSTRAINT_EQ;
            let tag = match (vt.column(c.iColumn), vt.hidden(c.iColumn)) {
                (Some((at, _)), _) if is_match && !has_query => Some((TAG_QUERY_IN, at)),
                (Some((at, Column { kind: Kind::Customer, .. })), _) if is_equal => {
                    Some((TAG_CUSTOMER, at))
                }
                (_, Some(COL_QUERY | COL_TABLE_MATCH)) if (is_equal || is_match) && !has_query => {
                    Some((TAG_QUERY, 0))
                }
                (_, Some(COL_FILTER)) if is_equal => Some((TAG_FILTER_JSON, 0)),
                (_, Some(COL_SORT_BY)) if is_equal => Some((TAG_SORT_BY, 0)),
                (_, Some(COL_ALLOW_TYPOS)) if is_equal => Some((TAG_ALLOW_TYPOS, 0)),
                (_, Some(COL_TYPED_WORDS_FIRST)) if is_equal => Some((TAG_TYPED_WORDS_FIRST, 0)),
                (None, None) if is_equal => Some((TAG_ROWID, 0)),
                (None, None) if is_match && !has_query => Some((TAG_QUERY, 0)),
                _ => None,
            };
            let Some(tag) = tag else {
                all_where_omitted = false;
                continue;
            };
            has_query |= matches!(tag.0, TAG_QUERY | TAG_QUERY_IN);
            has_rowid |= tag.0 == TAG_ROWID;
            has_sort_by |= tag.0 == TAG_SORT_BY;
            has_usable_customer_scope |= matches!(tag.0, TAG_CUSTOMER | TAG_FILTER_JSON);
            argc += 1;
            let omit = tag.0 != TAG_CUSTOMER || exact[i as usize].1;
            all_where_omitted &= omit;
            (usage.argvIndex, usage.omit) = (argc, u8::from(omit));
            plan.push(tag);
        }

        if vt.engine.schema().require_customer_filter
            && has_unusable_customer_scope
            && !has_usable_customer_scope
        {
            return SQLITE_CONSTRAINT;
        }

        if has_rowid && !has_query {
            idx_num |= IDX_BY_ROWID;
            info.idxFlags |= SQLITE_INDEX_SCAN_UNIQUE;
            info.estimatedCost = 1.0;
            info.estimatedRows = 1;
        } else if has_query {
            info.estimatedCost = 10.0;
            info.estimatedRows = 20;
        } else {
            info.estimatedCost = 1000.0;
            info.estimatedRows = 100;
        }

        if !has_sort_by && info.nOrderBy == 1 {
            let ob = &*info.aOrderBy;
            let is_id = ob.iColumn < 0;
            // The order of the index is that of SQL where every row shows a number, a date or nothing. When
            // SQLite reads many rows, for want of a limit or for conditions of its own, it is faster to sort them.
            let limits = c_int::from(limit_idx.is_some()) + c_int::from(offset_idx.is_some());
            let own_sort = vt.own(ob.iColumn).filter(|(_, own, kind)| {
                limit_idx.is_some()
                    && argc + limits == info.nConstraint
                    && *kind != FieldKind::Text
                    && vt.engine.state().is_ok_and(|s| !s.has_several(&own.name, *kind))
            });
            if is_id {
                info.orderByConsumed = 1;
                idx_num |= if ob.desc == 0 { IDX_BY_ID } else { IDX_BY_ID_DESC };
            } else if vt.hidden(ob.iColumn) == Some(COL_SCORE) && ob.desc != 0 {
                info.orderByConsumed = 1;
            } else if let Some((at, ..)) = own_sort {
                info.orderByConsumed = 1;
                plan.push((if ob.desc == 0 { TAG_OWN_ORDER } else { TAG_OWN_ORDER_DESC }, at));
            }
        }

        // Only push LIMIT/OFFSET down when SQLite guarantees every WHERE term is in `aConstraint`
        // (3.46.0+), every WHERE constraint is enforced by us, ORDER BY is absent or natively
        // satisfied, and we are not scanning for a single rowid inside a MATCH query. The order of
        // an own column can take two searches.
        let can_push_limit = (a.libversion_number)() >= SQLITE_TRUSTS_LIMIT
            && all_where_omitted
            && plan.len() == argc as usize
            && !has_rowid
            && (info.nOrderBy == 0 || info.orderByConsumed != 0);
        if can_push_limit {
            if let Some(li) = limit_idx {
                let usage = &mut *info.aConstraintUsage.offset(li as isize);
                argc += 1;
                usage.argvIndex = argc;
                usage.omit = 0;
                plan.push((TAG_LIMIT, 0));
            }
            if let Some(oi) = offset_idx {
                let usage = &mut *info.aConstraintUsage.offset(oi as isize);
                argc += 1;
                usage.argvIndex = argc;
                usage.omit = 1;
                plan.push((TAG_OFFSET, 0));
            }
        }

        info.idxNum = idx_num;
        if !plan.is_empty() {
            let p = sqlite_strdup(a, &plan_text(&plan));
            if p.is_null() {
                return SQLITE_NOMEM;
            }
            info.idxStr = p;
            info.needToFreeIdxStr = 1;
        }
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_open(
    vtab: *mut sqlite3_vtab,
    pp_cursor: *mut *mut sqlite3_vtab_cursor,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let cur = Box::new(TalonCursor {
            base: sqlite3_vtab_cursor { pVtab: vtab },
            hits: Vec::new(),
            pos: 0,
            many_columns: false,
            read_column: false,
            values: None,
            more: None,
            then: None,
        });
        *pp_cursor = Box::into_raw(cur).cast::<sqlite3_vtab_cursor>();
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_close(cursor: *mut sqlite3_vtab_cursor) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if !cursor.is_null() {
            drop(Box::from_raw(cursor.cast::<TalonCursor>()));
        }
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_filter(
    cursor: *mut sqlite3_vtab_cursor,
    idx_num: c_int,
    idx_str: *const c_char,
    argc: c_int,
    argv: *mut *mut sqlite3_value,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(a) = api() else {
            return SQLITE_ERROR;
        };
        let cur = &mut *cursor.cast::<TalonCursor>();
        let vt = &mut *cur.base.pVtab.cast::<TalonVtab>();
        cur.hits.clear();
        cur.many_columns = idx_num & IDX_MANY_COLUMNS != 0;
        cur.read_column = false;
        cur.values = None;
        cur.pos = 0;
        cur.more = None;
        cur.then = None;

        let plan = if idx_str.is_null() {
            Vec::new()
        } else {
            read_plan(CStr::from_ptr(idx_str).to_bytes())
        };
        // What the columns are compared with.
        let mut own: Vec<(u8, usize, Value)> = Vec::new();
        // The order of SQL when it is by row ID or relevance, or that of the column `sort_by`.
        let mut sort_by = match idx_num & (IDX_BY_ID | IDX_BY_ID_DESC) {
            0 => None,
            IDX_BY_ID => Some(vt.engine.mapper().id_name().to_owned()),
            _ => Some(format!("-{}", vt.engine.mapper().id_name())),
        };

        let mut query = String::new();
        let mut rowid_lookup: Option<u64> = None;
        let mut filter = FilterSpec::default();
        let mut empty = false;
        let mut allow_typos = false;
        let mut typed_words_first = None;
        let mut pushed_limit: Option<usize> = None;
        let mut pushed_offset: usize = 0;

        // First pass: parse & intersect JSON `filter` predicates so explicit column predicates
        // always AND-intersect cleanly regardless of SQLite's constraint ordering.
        for (i, &(tag, _)) in plan.iter().enumerate() {
            if (i as c_int) >= argc {
                break;
            }
            if tag == TAG_FILTER_JSON {
                let val = *argv.add(i);
                if is_null_val(a, val) {
                    empty = true;
                    continue;
                }
                let raw = val_to_string(a, val);
                if !raw.is_empty() {
                    match read_filter_json(vt.engine.mapper(), &raw) {
                        Ok(parsed) => {
                            empty |= !merge_filter_spec(&mut filter, parsed);
                        }
                        Err(e) => {
                            set_vtab_err(a, &raw mut vt.base, &e);
                            return SQLITE_ERROR;
                        }
                    }
                }
            }
        }

        for (i, &(tag, at)) in plan.iter().enumerate() {
            if (i as c_int) >= argc {
                break;
            }
            let val = *argv.add(i);
            if tag == TAG_FILTER_JSON {
                continue;
            }
            if matches!(tag, TAG_OWN_NULL | TAG_OWN_NOT_NULL) {
                own.push((tag, at, Value::Null));
                continue;
            }
            if is_null_val(a, val) {
                // In SQL, NULL in MATCH / = / < / <= / > / >= evaluates to UNKNOWN (0 rows),
                // while NULL LIMIT / OFFSET / sort_by or a NULL switch means empty or default.
                if matches!(tag, TAG_SORT_BY | TAG_ALLOW_TYPOS | TAG_TYPED_WORDS_FIRST) {
                    continue;
                }
                empty = true;
                continue;
            }
            match tag {
                TAG_ROWID => {
                    let Some(id) = whole_number(a, val) else {
                        empty = true;
                        continue;
                    };
                    let id = id as u64;
                    if rowid_lookup.is_some_and(|prev| prev != id) {
                        empty = true;
                    } else {
                        rowid_lookup = Some(id);
                    }
                }
                TAG_QUERY => query = val_to_string(a, val),
                TAG_QUERY_IN => {
                    let Some(column) = vt.columns.get(at) else { return SQLITE_ERROR };
                    if !vt.engine.mapper().is_searched_alone(&column.name) {
                        let why = format!(
                            "a search cannot be in the column `{}` alone: only one that has its word, `title`, `code` or `text`, for itself; use `@title`, `@code` or `@text` in the text of a search of the table",
                            column.name
                        );
                        set_vtab_err(a, cur.base.pVtab, &why);
                        return SQLITE_ERROR;
                    }
                    let raw = val_to_string(a, val);
                    if !raw.trim().is_empty() {
                        query = format!("@{} {raw}", column.name);
                    }
                }
                TAG_CUSTOMER => {
                    let customer = whole_number(a, val).and_then(|n| u32::try_from(n).ok());
                    if let Some(customer) = customer {
                        if !narrow_customers(&mut filter, vec![customer]) {
                            empty = true;
                        }
                    }
                }
                // For SQLite, bytes are equal to no text and come after all of them.
                TAG_OWN_EQ | TAG_OWN_FROM | TAG_OWN_TO if (a.value_type)(val) == SQLITE_BLOB => {}
                TAG_OWN_EQ | TAG_OWN_FROM | TAG_OWN_TO => own.push((tag, at, val_to_json(a, val))),
                TAG_SORT_BY => sort_by = Some(val_to_string(a, val)),
                TAG_ALLOW_TYPOS | TAG_TYPED_WORDS_FIRST => {
                    let Some(given @ (0 | 1)) = whole_number(a, val) else {
                        let given = val_to_string(a, val);
                        let name = if tag == TAG_ALLOW_TYPOS {
                            "allow_typos"
                        } else {
                            "typed_words_first"
                        };
                        let why = format!("`{name}` has to be 0 or 1, but it is `{given}`");
                        set_vtab_err(a, cur.base.pVtab, &why);
                        return SQLITE_ERROR;
                    };
                    if tag == TAG_ALLOW_TYPOS {
                        allow_typos = given == 1;
                    } else {
                        typed_words_first = Some(given == 1);
                    }
                }
                TAG_LIMIT => {
                    // A negative limit means none.
                    pushed_limit = usize::try_from((a.value_int64)(val)).ok();
                }
                TAG_OFFSET => {
                    // A negative offset means none.
                    pushed_offset = usize::try_from((a.value_int64)(val).max(0)).unwrap_or(usize::MAX);
                }
                _ => {}
            }
        }

        if let Err(e) = vt.engine.schema().check_customer_filter(&filter) {
            set_vtab_err(a, cur.base.pVtab, &e.to_string());
            return SQLITE_ERROR;
        }
        if empty || pushed_limit == Some(0) {
            return SQLITE_OK;
        }

        if (idx_num & IDX_BY_ROWID) != 0 {
            if let Some(id) = rowid_lookup {
                let doc = match vt.doc_so_far(id) {
                    Ok(doc) => doc,
                    Err(e) => {
                        set_vtab_err(a, cur.base.pVtab, &e.to_string());
                        return SQLITE_ERROR;
                    }
                };
                if let Some(doc) = doc {
                    if filter.matches_doc(&doc) {
                        cur.hits.push(SearchHit {
                            index: None,
                            id,
                            key: None,
                            score: 1.0,
                            snippet: None,
                            highlighted_title: None,
                            doc: Some(doc),
                            explanation: None,
                        });
                    }
                }
            }
            return SQLITE_OK;
        }

        // If both MATCH and `rowid = ?` are present, verify the doc exists and passes filters
        // in O(1) before running any search scan.
        if let Some(id) = rowid_lookup {
            match vt.engine.get_doc(id) {
                Ok(Some(doc)) if filter.matches_doc(&doc) => {}
                Ok(_) => return SQLITE_OK,
                Err(e) => {
                    set_vtab_err(a, cur.base.pVtab, &e.to_string());
                    return SQLITE_ERROR;
                }
            }
        }

        // One row has no order.
        let order = plan.get(argc as usize).filter(|_| rowid_lookup.is_none());
        let order = order.and_then(|&(tag, at)| Some((vt.columns.get(at)?, tag == TAG_OWN_ORDER_DESC)));
        let need_marks = (idx_num & IDX_NEED_MARKS) != 0;
        // Read with the search, so that a row's columns, score and snippet are of one version.
        let need_docs = (idx_num & IDX_NEED_DOCS) != 0;
        let sort = match read_sort_by(vt.engine.mapper(), &sort_by.unwrap_or_default()) {
            // One row has no order.
            Ok(_) if rowid_lookup.is_some() => Vec::new(),
            Ok(sort) => sort,
            Err(e) => {
                set_vtab_err(a, cur.base.pVtab, &e);
                return SQLITE_ERROR;
            }
        };
        let parsed = ParsedSearchRequest {
            query: if query.trim().is_empty() { "*".to_owned() } else { query },
            filter,
            sort: sort.into(),
            limit: 20,
            offset: 0,
            include_docs: need_docs,
            highlight: need_marks,
            allow_typos,
            typed_words_first,
            search_timeout_ms: vt.search_timeout_ms,
            ..ParsedSearchRequest::default()
        };
        let mut request = match parsed.into_search_request(vt.engine.mapper()) {
            Ok(request) => request,
            Err(msg) => {
                set_vtab_err(a, cur.base.pVtab, &msg);
                return SQLITE_ERROR;
            }
        };
        // A lookup by row ID passes other hits on the way, and needs none of their documents.
        request.only_doc = rowid_lookup;
        request.need_scores = (idx_num & IDX_NEED_SCORES) != 0;
        request.offset = pushed_offset;
        if let Err(e) = cur.search(vt, request, pushed_limit, own, order) {
            set_vtab_err(a, cur.base.pVtab, &e.to_string());
            return SQLITE_ERROR;
        }
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_next(cursor: *mut sqlite3_vtab_cursor) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let cur = &mut *cursor.cast::<TalonCursor>();
        cur.read_column = false;
        cur.values = None;
        cur.pos += 1;
        if cur.pos >= cur.hits.len() {
            let vt = &*cur.base.pVtab.cast::<TalonVtab>();
            (cur.hits, cur.pos) = (Vec::new(), 0);
            if let Err(e) = cur.read_on(vt) {
                if let Some(a) = api() {
                    set_vtab_err(a, cur.base.pVtab, &e.to_string());
                }
                return SQLITE_ERROR;
            }
        }
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_eof(cursor: *mut sqlite3_vtab_cursor) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let cur = &*cursor.cast::<TalonCursor>();
        c_int::from(cur.pos >= cur.hits.len())
    }))
    .unwrap_or(1)
}

unsafe extern "C" fn x_column(
    cursor: *mut sqlite3_vtab_cursor,
    ctx: *mut sqlite3_context,
    col: c_int,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(a) = api() else {
            return SQLITE_ERROR;
        };
        let unchanged = VtabMore::of(SQLITE_API.load(Ordering::Acquire));
        if unchanged.is_some_and(|api| (api.is_asked)(ctx) != 0) {
            // `xUpdate` keeps what is stored, which a column cannot always show.
            return SQLITE_OK;
        }
        let cur = &mut *cursor.cast::<TalonCursor>();
        let vt = &*cur.base.pVtab.cast::<TalonVtab>();
        let Some(hit) = cur.hits.get(cur.pos) else {
            (a.result_null)(ctx);
            return SQLITE_OK;
        };
        let set_str = |s: &str| {
            (a.result_text)(ctx, s.as_ptr().cast::<c_char>(), s.len() as c_int, sqlite_transient());
        };
        if let Some((_, column)) = vt.column(col) {
            // SQLite said it would not read this column. Reading the document now could give another
            // version than the one that matched.
            let Some(doc) = &hit.doc else { return SQLITE_ERROR };
            let value = if (cur.many_columns || cur.read_column) && !doc.extra.is_empty() {
                let mapper = vt.engine.mapper();
                let values = cur.values.get_or_insert_with(|| {
                    serde_json::to_value(talonsearch_core::Mapped {
                        mapper: mapper.clone(),
                        inner: doc,
                    })
                    .unwrap_or_default()
                });
                let value = &values[&column.name];
                if let Kind::Own(_) = column.kind {
                    TalonVtab::as_column(
                        doc,
                        column,
                        TalonVtab::one_or_list(mapper.plain_values(&column.name, value)),
                    )
                } else {
                    TalonVtab::as_column(doc, column, value.clone())
                }
            } else {
                // Bit 63 alone can mean several columns. Wait for a second one in that case.
                cur.read_column = true;
                vt.shown(doc, column)
            };
            match value {
                Value::String(text) => set_str(&text),
                Value::Number(number) => match number.as_i64() {
                    Some(whole) => (a.result_int64)(ctx, whole),
                    None => (a.result_double)(ctx, number.as_f64().unwrap_or(0.0)),
                },
                _ => (a.result_null)(ctx),
            }
            return SQLITE_OK;
        }
        match vt.hidden(col) {
            Some(COL_SCORE) => (a.result_double)(ctx, f64::from(hit.score)),
            Some(at @ (COL_SNIPPET | COL_HIGHLIGHTED_TITLE)) => {
                let marked = if at == COL_SNIPPET { &hit.snippet } else { &hit.highlighted_title };
                match marked.as_deref() {
                    Some(s) => set_str(s),
                    None => (a.result_null)(ctx),
                }
            }
            _ => (a.result_null)(ctx),
        }
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_rowid(
    cursor: *mut sqlite3_vtab_cursor,
    p_rowid: *mut sqlite3_int64,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let cur = &*cursor.cast::<TalonCursor>();
        if let Some(hit) = cur.hits.get(cur.pos) {
            *p_rowid = hit.id as sqlite3_int64;
        }
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

impl TalonVtab {
    /// Writes what the transaction has so far, all in one write.
    fn write_pending(&mut self) -> std::io::Result<()> {
        let Pending { writes, last } = std::mem::take(&mut self.pending);
        // They count writes that are no longer in `pending`.
        self.savepoints.clear();
        if writes.is_empty() {
            return Ok(());
        }
        let state = self.engine.state()?;
        let (mut docs, mut gone) = (Vec::new(), Vec::new());
        // Only the last write of each document counts.
        let is_once = last.len() == writes.len();
        for (at, write) in writes.into_iter().enumerate() {
            if !is_once && last[&write.id()] != at {
                continue;
            }
            match write {
                PendingWrite::Upsert(doc) => docs.push(doc),
                PendingWrite::Delete(id) => gone.push(id),
            }
        }
        let is_whole = docs.len() < HUGE_BATCH_DOCS || gone.is_empty();
        let result = self.engine.write_batch_live(docs, &gone);
        // To put back what was never written could need room that a full disk does not have.
        if result.is_ok() || !is_whole {
            let (_, written) = self.written.get_or_insert_with(|| (state, Vec::new()));
            written.extend(last.keys());
        }
        result.map(drop)
    }

    /// Puts back what `write_pending` changed.
    fn take_back(&mut self) -> std::io::Result<()> {
        let Some((state, ids)) = self.written.take() else { return Ok(()) };
        let (mut docs, mut gone) = (Vec::new(), Vec::new());
        for id in ids.into_iter().collect::<std::collections::BTreeSet<_>>() {
            match state.get_doc(id)? {
                Some(doc) => docs.push(doc),
                None => gone.push(id),
            }
        }
        self.engine.write_batch_live(docs, &gone).map(drop)
    }
}

unsafe extern "C" fn x_update(
    vtab: *mut sqlite3_vtab,
    argc: c_int,
    argv: *mut *mut sqlite3_value,
    p_rowid: *mut sqlite3_int64,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(a) = api() else {
            return SQLITE_ERROR;
        };
        let vt = &mut *vtab.cast::<TalonVtab>();
        if vt.read_only {
            set_vtab_err(a, vtab, "talonsearch table is opened read-only (mode='ro_live')");
            return SQLITE_READONLY;
        }

        // Without a column for a field, a write would lose its values.
        if let Some(name) = &vt.missing_column {
            let why = format!(
                "the name of the field `{name}` is taken here, so the table has no column for it; write to this index over HTTP or with a client library"
            );
            set_vtab_err(a, vtab, &why);
            return SQLITE_CONSTRAINT;
        }
        // DELETE: argc == 1, argv[0] is rowid to delete
        if argc == 1 {
            let old_id = (a.value_int64)(*argv);
            if old_id < 0 {
                return SQLITE_CONSTRAINT;
            }
            if vt.in_tx {
                vt.pending.push(PendingWrite::Delete(old_id as u64));
            } else if let Err(e) = vt.engine.delete_live(old_id as u64) {
                set_vtab_err(a, vtab, &e.to_string());
                return SQLITE_ERROR;
            }
            return SQLITE_OK;
        }

        // INSERT or UPDATE: argv[0] = old rowid (NULL on INSERT), argv[1] = new rowid, argv[2..] = columns
        let old_is_null = (a.value_type)(*argv) == SQLITE_NULL;
        let new_id_val = *argv.add(1);
        if (a.value_type)(new_id_val) == SQLITE_NULL {
            set_vtab_err(a, vtab, "talonsearch requires an explicit non-negative integer rowid");
            return SQLITE_CONSTRAINT;
        }
        let new_id = match number_to_write(a, new_id_val, "rowid", i64::MAX) {
            Ok(id) => id,
            Err(msg) => {
                set_vtab_err(a, vtab, &msg);
                return SQLITE_CONSTRAINT;
            }
        };
        let old_id = (!old_is_null).then(|| (a.value_int64)(*argv) as u64);
        let unchanged = old_id.and_then(|_| VtabMore::of(SQLITE_API.load(Ordering::Acquire)));
        let col_val = |at: usize| match c_int::try_from(at + 2) {
            Ok(place) if place < argc => *argv.add(at + 2),
            _ => ptr::null_mut(),
        };
        let is_kept = |at: usize| {
            let val = col_val(at);
            !val.is_null() && unchanged.is_some_and(|api| (api.is_kept)(val) != 0)
        };
        let mut before = None;
        if let Some(old_id) = old_id {
            match vt.doc_so_far(old_id) {
                // It was deleted since the statement found it.
                Ok(None) => return SQLITE_OK,
                Ok(found) => before = found,
                Err(e) => {
                    set_vtab_err(a, vtab, &e.to_string());
                    return SQLITE_ERROR;
                }
            }
        }
        let mapper = vt.engine.mapper();
        let is_all_shown = |doc: &DocInput| {
            vt.columns.iter().all(|column| {
                let is_plain = || {
                    let value = mapper.value_of(doc, &column.name);
                    !matches!(value, Value::Bool(_) | Value::Array(_) | Value::Object(_))
                };
                !matches!(column.kind, Kind::Own(_)) && is_plain()
            })
        };
        // No statement sets the column `query`, so without a mark on it there is none on the others either.
        if before.as_ref().is_some_and(|doc| {
            !is_kept(vt.columns.len() + COL_QUERY) && !is_all_shown(doc)
        }) {
            set_vtab_err(
                a,
                vtab,
                "this version of SQLite does not say which columns the UPDATE changes, and the others would lose what they do not show; write to this index over HTTP or with a client library",
            );
            return SQLITE_CONSTRAINT;
        }
        let mut row = Map::new();
        for (at, column) in vt.columns.iter().enumerate() {
            let val = col_val(at);
            if is_kept(at) {
                continue;
            }
            let value = if column.kind == Kind::Customer && !is_null_val(a, val) && (a.value_type)(val) != SQLITE_TEXT {
                match number_to_write(a, val, &column.name, u32::MAX.into()) {
                    Ok(customer) => customer.into(),
                    Err(e) => {
                        set_vtab_err(a, vtab, &e);
                        return SQLITE_CONSTRAINT;
                    }
                }
            } else {
                with_lists(val_to_json(a, val))
            };
            if before.is_some() || !value.is_null() {
                row.insert(column.name.clone(), value);
            }
        }
        // The same checks as everywhere, and errors that name the field.
        let read = if let Some(mut doc) = before {
            if doc.id != new_id as u64 {
                row.insert(mapper.id_name().to_owned(), new_id.into());
            }
            let changed = if row.is_empty() { Ok(()) } else { mapper.apply_row(&mut doc, &row) };
            changed.map(|()| doc)
        } else {
            row.insert(mapper.id_name().to_owned(), new_id.into());
            mapper.read_doc(&row)
        };
        let doc = match read {
            Ok(doc) => doc,
            Err(e) => {
                set_vtab_err(a, vtab, &e);
                return SQLITE_CONSTRAINT;
            }
        };

        if let Some(old_id) = old_id.filter(|&old_id| old_id != doc.id) {
            if vt.in_tx {
                vt.pending.push(PendingWrite::Delete(old_id));
            } else if let Err(e) = vt.engine.delete_live(old_id) {
                set_vtab_err(a, vtab, &e.to_string());
                return SQLITE_ERROR;
            }
        }
        if vt.in_tx {
            vt.pending.push(PendingWrite::Upsert(doc));
        } else if let Err(e) = vt.engine.upsert_live(doc) {
            set_vtab_err(a, vtab, &e.to_string());
            return SQLITE_ERROR;
        }
        if !p_rowid.is_null() {
            *p_rowid = new_id;
        }
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_begin(vtab: *mut sqlite3_vtab) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let vt = &mut *vtab.cast::<TalonVtab>();
        vt.in_tx = true;
        vt.pending = Pending::default();
        vt.savepoints.clear();
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

/// The writes are done here, because SQLite does not look at the result of `xCommit`. When another table or the
/// file of the database fails afterwards, `xRollback` takes them back.
unsafe extern "C" fn x_sync(vtab: *mut sqlite3_vtab) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(a) = api() else {
            return SQLITE_ERROR;
        };
        if let Err(e) = (*vtab.cast::<TalonVtab>()).write_pending() {
            set_vtab_err(a, vtab, &e.to_string());
            return SQLITE_ERROR;
        }
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_commit(vtab: *mut sqlite3_vtab) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let vt = &mut *vtab.cast::<TalonVtab>();
        vt.in_tx = false;
        vt.written = None;
        vt.savepoints.clear();
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_rollback(vtab: *mut sqlite3_vtab) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let vt = &mut *vtab.cast::<TalonVtab>();
        vt.in_tx = false;
        vt.pending = Pending::default();
        vt.savepoints.clear();
        if vt.take_back().is_err() {
            return SQLITE_ERROR;
        }
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_savepoint(vtab: *mut sqlite3_vtab, id: c_int) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let vt = &mut *vtab.cast::<TalonVtab>();
        vt.savepoints.retain(|&(sp, _)| sp < id);
        vt.savepoints.push((id, vt.pending.writes.len()));
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_release(vtab: *mut sqlite3_vtab, id: c_int) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let vt = &mut *vtab.cast::<TalonVtab>();
        vt.savepoints.retain(|&(sp, _)| sp < id);
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_rollback_to(vtab: *mut sqlite3_vtab, id: c_int) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let vt = &mut *vtab.cast::<TalonVtab>();
        // SQLite does not tell a table of savepoints from before its first write in the transaction.
        let known = vt.savepoints.iter().find(|&&(sp, _)| sp == id);
        vt.pending.truncate(known.map_or(0, |&(_, len)| len));
        vt.savepoints.retain(|&(sp, _)| sp <= id);
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn scalar_talonsearch_version(
    ctx: *mut sqlite3_context,
    _argc: c_int,
    _argv: *mut *mut sqlite3_value,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(a) = api() {
            let v = talonsearch_core::BUILD_VERSION;
            (a.result_text)(ctx, v.as_ptr().cast::<c_char>(), v.len() as c_int, sqlite_transient());
        }
    }));
}

static TALONSEARCH_MODULE: sqlite3_module = sqlite3_module {
    iVersion: 2,
    xCreate: Some(x_create),
    xConnect: Some(x_connect),
    xBestIndex: Some(x_best_index),
    xDisconnect: Some(x_disconnect),
    xDestroy: Some(x_disconnect),
    xOpen: Some(x_open),
    xClose: Some(x_close),
    xFilter: Some(x_filter),
    xNext: Some(x_next),
    xEof: Some(x_eof),
    xColumn: Some(x_column),
    xRowid: Some(x_rowid),
    xUpdate: Some(x_update),
    xBegin: Some(x_begin),
    xSync: Some(x_sync),
    xCommit: Some(x_commit),
    xRollback: Some(x_rollback),
    xFindFunction: None,
    xRename: None,
    xSavepoint: Some(x_savepoint),
    xRelease: Some(x_release),
    xRollbackTo: Some(x_rollback_to),
    xShadowName: None,
};

unsafe fn init_extension(
    db: *mut sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *const sqlite3_api_routines,
) -> c_int {
    if p_api.is_null() {
        return SQLITE_ERROR;
    }
    SQLITE_API.store(p_api.cast_mut(), Ordering::Release);
    let a = &*p_api;

    let rc = (a.create_module)(
        db,
        c"talonsearch".as_ptr(),
        &raw const TALONSEARCH_MODULE,
        ptr::null_mut(),
    );
    if rc != SQLITE_OK {
        set_err(a, pz_err_msg, "failed to register talonsearch SQLite module");
        return rc;
    }
    let rc2 = (a.create_function)(
        db,
        c"talonsearch_version".as_ptr(),
        0,
        SQLITE_UTF8,
        ptr::null_mut(),
        Some(scalar_talonsearch_version),
        None,
        None,
    );
    if rc2 != SQLITE_OK {
        set_err(a, pz_err_msg, "failed to register talonsearch_version() SQLite function");
        return rc2;
    }
    // Threads of the engine go on after the connection is closed, so its code has to stay. Older versions
    // take this answer for an error.
    if (a.libversion_number)() >= 3_014_000 {
        SQLITE_OK_LOAD_PERMANENTLY
    } else {
        SQLITE_OK
    }
}

/// Primary SQLite loadable extension entry point (`sqlite3_load_extension(..., "sqlite3_talonsearch_init")`).
///
/// # Safety
/// Called by SQLite's extension loader with valid `db`, `pz_err_msg`, and `p_api` pointers.
#[no_mangle]
pub unsafe extern "C" fn sqlite3_talonsearch_init(
    db: *mut sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *const sqlite3_api_routines,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| init_extension(db, pz_err_msg, p_api))).unwrap_or(SQLITE_ERROR)
}

/// Default SQLite filename-derived entry point for `libtalonsearch_sqlite.{so,dylib,dll}`
/// (allows `.load libtalonsearch_sqlite` with no explicit entry point argument).
///
/// # Safety
/// Called by SQLite's extension loader with valid `db`, `pz_err_msg`, and `p_api` pointers.
#[no_mangle]
pub unsafe extern "C" fn sqlite3_talonsearchsqlite_init(
    db: *mut sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *const sqlite3_api_routines,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| init_extension(db, pz_err_msg, p_api))).unwrap_or(SQLITE_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use talonsearch_core::DocMapper;

    fn mapper(schema: &str) -> DocMapper {
        DocMapper::new(&serde_json::from_str(schema).unwrap())
    }

    #[test]
    fn the_filter_column_takes_the_names_of_the_caller() {
        let mapper = mapper(r#"{"fields": {"brand": "filter", "shop": "customer"}}"#);
        assert_eq!(read_filter_json(&mapper, r#"{"brand": "Acme"}"#).unwrap().own.len(), 1);
        for wrong in
            [r#"{"brnad": "Acme"}"#, r#"{"own": []}"#, "[]", "{", "null", r#"{"shop": null}"#]
        {
            assert!(read_filter_json(&mapper, wrong)
                .unwrap_err()
                .starts_with("invalid filter JSON"));
        }
    }

    #[test]
    fn conditions_on_the_customer_never_widen_each_other() {
        let mut filter = FilterSpec::default();
        assert!(narrow_customers(&mut filter, vec![1, 2, 3]));
        assert!(narrow_customers(&mut filter, vec![2, 3, 4]));
        assert_eq!(filter.tenant_ids, Some(vec![2, 3]));
        assert!(!narrow_customers(&mut filter, vec![1]));
        assert_eq!(filter.tenant_ids, Some(vec![]));
    }

    #[test]
    fn primary_id_filters_intersect_and_union_exclusions() {
        let mapper = mapper(r#"{"fields": {"id": "id", "title": "title"}}"#);
        let a = read_filter_json(&mapper, r#"{"id": [1, 2, 3, 5]}"#).unwrap();
        let b = read_filter_json(&mapper, r#"{"id": [2, 5, 9]}"#).unwrap();
        let ex = read_filter_json(&mapper, r#"{"id": {"not": [2]}}"#).unwrap();
        let mut dst = FilterSpec::default();
        assert!(merge_filter_spec(&mut dst, a));
        assert_eq!(dst.id_filter().and_then(|f| f.ids.as_deref()), Some(&[1, 2, 3, 5][..]));
        assert!(merge_filter_spec(&mut dst, b));
        assert_eq!(dst.id_filter().and_then(|f| f.ids.as_deref()), Some(&[2, 5][..]));
        assert!(merge_filter_spec(&mut dst, ex));
        assert_eq!(dst.id_filter().and_then(|f| f.exclude_ids.as_deref()), Some(&[2][..]));
        let disjoint = read_filter_json(&mapper, r#"{"id": [99]}"#).unwrap();
        assert!(!merge_filter_spec(&mut dst, disjoint));
    }

    #[test]
    fn merge_filter_spec_keeps_customer_scope_on_empty_or_disjoint_id_filters() {
        let schema: IndexSchema = serde_json::from_str(
            r#"{"fields": {"id": "id", "title": "title", "shop": "customer"}, "require_customer_filter": true}"#,
        )
        .unwrap();
        let mapper = DocMapper::new(&schema);

        // Empty `id: []` with a customer still merges `tenant_ids` so `check_customer_filter` passes.
        let mut dst = FilterSpec::default();
        let empty_with_shop = read_filter_json(&mapper, r#"{"id": [], "shop": 7}"#).unwrap();
        assert!(!merge_filter_spec(&mut dst, empty_with_shop));
        assert_eq!(dst.tenant_ids, Some(vec![7]));
        assert!(schema.check_customer_filter(&dst).is_ok());

        // Empty `id: []` without a customer leaves customer unset so `check_customer_filter` rejects it.
        let mut dst_unscoped = FilterSpec::default();
        let empty_no_shop = read_filter_json(&mapper, r#"{"id": []}"#).unwrap();
        assert!(!merge_filter_spec(&mut dst_unscoped, empty_no_shop));
        assert!(schema.check_customer_filter(&dst_unscoped).is_err());

        // Disjoint primary IDs without a customer still fail `check_customer_filter`.
        let mut dst_disjoint_unscoped = FilterSpec::default();
        assert!(merge_filter_spec(
            &mut dst_disjoint_unscoped,
            read_filter_json(&mapper, r#"{"id": [1]}"#).unwrap(),
        ));
        assert!(!merge_filter_spec(
            &mut dst_disjoint_unscoped,
            read_filter_json(&mapper, r#"{"id": [2]}"#).unwrap(),
        ));
        assert!(schema.check_customer_filter(&dst_disjoint_unscoped).is_err());

        // Disjoint primary IDs with a customer on the second JSON filter still merge that customer.
        let mut dst_disjoint = FilterSpec::default();
        assert!(merge_filter_spec(
            &mut dst_disjoint,
            read_filter_json(&mapper, r#"{"id": [1]}"#).unwrap(),
        ));
        assert!(!merge_filter_spec(
            &mut dst_disjoint,
            read_filter_json(&mapper, r#"{"id": [2], "shop": 7}"#).unwrap(),
        ));
        assert_eq!(dst_disjoint.tenant_ids, Some(vec![7]));
        assert!(schema.check_customer_filter(&dst_disjoint).is_ok());
    }

    #[test]
    fn columns_keep_away_from_the_names_that_are_taken() {
        let schema = r#"{"fields": {"nr": "id", "name": "title", "price": "number", "Score": "number", "RowId": "number", "oid": "text", "docs": "text", "Price": "filter", "a \"b": "date", "shop": "customer"}}"#;
        let schema: IndexSchema = serde_json::from_str(schema).unwrap();
        let (columns, missing) = columns_of(&schema, "docs");
        assert_eq!(missing.as_deref(), Some("Score"));
        let sql = build_vtab_schema("docs", &columns).into_string().unwrap();
        let wanted = r#"CREATE TABLE x("name" TEXT, "price" NUMERIC, "a ""b" TEXT, "shop" INTEGER, query HIDDEN TEXT, "#;
        assert!(sql.starts_with(wanted) && sql.ends_with(r#", "docs" HIDDEN TEXT)"#), "{sql}");
    }

    #[test]
    fn a_plan_is_read_as_it_was_written() {
        let plan = [(TAG_QUERY, 0), (TAG_OWN_FROM, 127), (TAG_LIMIT, 0)];
        assert_eq!(read_plan(plan_text(&plan).as_bytes()), plan);
    }
}
