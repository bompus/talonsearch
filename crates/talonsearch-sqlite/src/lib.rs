//! Zero-dependency loadable SQLite virtual-table extension backed by TalonSearch.
//!
//! Load from `sqlite3` CLI, Python `sqlite3`, Bun `bun:sqlite`, or Node `better-sqlite3`:
//! ```sql
//! .load ./libtalonsearch_sqlite
//! CREATE VIRTUAL TABLE docs USING talonsearch(path='/tmp/my-idx', stemmer='english');
//! INSERT INTO docs(rowid, title, code, body, tenant_id, category, status, year)
//!   VALUES (1, 'Paid Family Leave', 'LAW-1', 'Registered nurses qualify...', 7, 'law', 'active', 2026);
//! SELECT rowid, title, score, snippet FROM docs WHERE docs MATCH 'family leave' LIMIT 10;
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
    SQLITE_READONLY, SQLITE_TEXT, SQLITE_UTF8,
};
use serde_json::{json, Map, Number, Value};
use std::collections::HashMap;
use std::error::Error;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};
use talonsearch_core::doc::{
    DocInput, FilterSpec, ParsedSearchRequest, SearchHit, SearchRequest, SortBy,
};
use talonsearch_core::mapping::iso_year;
use talonsearch_core::own::OwnSort;
use talonsearch_core::schema::{IndexSchema, StemmerMode};
use talonsearch_core::{
    read_json_object, with_all_digits, DocMapper, FieldKind, HitPages, IndexState, TalonEngine,
    HUGE_BATCH_DOCS,
};

static SQLITE_API: AtomicPtr<sqlite3_api_routines> = AtomicPtr::new(ptr::null_mut());

const COL_TITLE: c_int = 0;
const COL_CODE: c_int = 1;
const COL_BODY: c_int = 2;
const COL_TENANT_ID: c_int = 3;
const COL_CATEGORY: c_int = 4;
const COL_STATUS: c_int = 5;
const COL_YEAR: c_int = 6;
const COL_QUERY: c_int = 7;
const COL_SCORE: c_int = 8;
const COL_SNIPPET: c_int = 9;
const COL_FILTER: c_int = 10;
const COL_SORT_BY: c_int = 11;
const COL_HIGHLIGHTED_TITLE: c_int = 12;
const COL_TABLE_MATCH: c_int = 13;

const RESERVED_COL_NAMES: &[&str] = &[
    "title",
    "code",
    "body",
    "tenant_id",
    "category",
    "status",
    "year",
    "query",
    "score",
    "snippet",
    "filter",
    "sort_by",
    "highlighted_title",
    // SQLite's names of the ID, which a column would hide.
    "rowid",
    "_rowid_",
    "oid",
];

/// A column for a field in `filters` of the index.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnColumn {
    name: String,
    kind: FieldKind,
}

/// Those that a table can have: SQLite does not tell capitals apart in names, and some are taken.
fn own_columns(schema: &IndexSchema, table_name: &str) -> Vec<OwnColumn> {
    let mut columns: Vec<OwnColumn> = Vec::new();
    for (name, kind) in schema.filters.iter() {
        let taken =
            RESERVED_COL_NAMES.iter().copied().chain(columns.iter().map(|c| c.name.as_str()));
        let is_free = !taken.chain([table_name]).any(|taken| taken.eq_ignore_ascii_case(name));
        if is_free && !name.contains('\0') {
            columns.push(OwnColumn { name: name.to_owned(), kind });
        }
    }
    columns
}

/// `own` come last, so that the others keep their places.
fn build_vtab_schema(table_name: &str, own: &[OwnColumn]) -> std::ffi::CString {
    let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    let base = "CREATE TABLE x(\
title TEXT, \
code TEXT, \
body TEXT, \
tenant_id INTEGER, \
category TEXT, \
status TEXT, \
year INTEGER, \
query HIDDEN TEXT, \
score HIDDEN REAL, \
snippet HIDDEN TEXT, \
filter HIDDEN TEXT, \
sort_by HIDDEN TEXT, \
highlighted_title HIDDEN TEXT";
    let mut sql = base.to_owned();
    if has_table_column(table_name) {
        sql.extend([", ", &quoted(table_name), " HIDDEN TEXT"]);
    }
    for column in own {
        let affinity = match column.kind {
            FieldKind::Text | FieldKind::Date => " TEXT",
            FieldKind::Number => " NUMERIC",
            FieldKind::Boolean => " INTEGER",
        };
        sql.extend([", ", &quoted(&column.name), affinity]);
    }
    std::ffi::CString::new(sql + ")")
        .unwrap_or_else(|_| std::ffi::CString::new(format!("{base})")).unwrap())
}

/// `WHERE docs MATCH ..` needs a column with the name of the table.
fn has_table_column(table_name: &str) -> bool {
    !table_name.is_empty() && !RESERVED_COL_NAMES.iter().any(|r| r.eq_ignore_ascii_case(table_name))
}

const IDX_NEED_DOCS: c_int = 1 << 0;
const IDX_NEED_MARKS: c_int = 1 << 1;
const IDX_BY_ROWID: c_int = 1 << 2;
const IDX_HAS_LIMIT: c_int = 1 << 6;
const IDX_NEED_SCORES: c_int = 1 << 7;
const IDX_SORT_SHIFT: c_int = 3;
const IDX_SORT_MASK: c_int = 0b111 << IDX_SORT_SHIFT;
const IDX_SORT_RELEVANCE: c_int = 0;
const IDX_SORT_YEAR_DESC: c_int = 1;
const IDX_SORT_YEAR_ASC: c_int = 2;
const IDX_SORT_ID_ASC: c_int = 3;
const IDX_SORT_ID_DESC: c_int = 4;

const TAG_QUERY: u8 = b'q';
const TAG_QUERY_TITLE: u8 = b'T';
const TAG_QUERY_CODE: u8 = b'C';
const TAG_QUERY_BODY: u8 = b'B';
const TAG_ROWID: u8 = b'r';
const TAG_TENANT: u8 = b't';
const TAG_CATEGORY: u8 = b'c';
const TAG_STATUS: u8 = b's';
const TAG_YEAR_EQ: u8 = b'y';
const TAG_YEAR_GE: u8 = b'G';
const TAG_YEAR_GT: u8 = b'g';
const TAG_YEAR_LE: u8 = b'L';
const TAG_YEAR_LT: u8 = b'l';
const TAG_FILTER_JSON: u8 = b'f';
const TAG_SORT_BY: u8 = b'o';
/// Rows that these leave out cannot match. SQLite compares the others with what their column shows.
const TAG_OWN_EQ: u8 = b'E';
const TAG_OWN_FROM: u8 = b'A';
const TAG_OWN_TO: u8 = b'Z';
const TAG_OWN_NULL: u8 = b'U';
const TAG_OWN_NOT_NULL: u8 = b'V';
/// After those with a value: the own column that the rows come in the order of.
const TAG_OWN_ORDER: u8 = b'S';
const TAG_OWN_ORDER_DESC: u8 = b'D';
const TAG_LIMIT: u8 = b'k';
/// The rows to leave out here, and those that SQLite leaves out itself.
const TAG_OFFSET: u8 = b'p';
const TAG_OFFSET_OF_SQLITE: u8 = b'P';

/// What the arguments of `xFilter` are, from `xBestIndex`: a tag for each, and the place of its own column.
fn plan_text(args: &[(u8, usize)]) -> String {
    let one = |(tag, at): &(u8, usize)| format!("{}{at:02x}", char::from(*tag));
    args.iter().map(one).collect::<Vec<_>>().concat()
}

fn read_plan(text: &[u8]) -> Vec<(u8, usize)> {
    let place = |at: &[u8]| usize::from_str_radix(std::str::from_utf8(at).ok()?, 16).ok();
    let one = |[tag, at @ ..]: &[u8; 3]| (*tag, place(at).unwrap_or(usize::MAX));
    text.as_chunks().0.iter().map(one).collect()
}

/// The parts of a `UNION ALL` share one OFFSET. Before this version, SQLite also gives it to a table that
/// is only one of them.
const SQLITE_KEEPS_SHARED_OFFSETS: c_int = 3_046_000;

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

/// The whole numbers, from one up to and including another, that pass a comparison with `val`. As in SQLite,
/// nothing is rounded, a text of a number is that number, and other texts come after all numbers.
unsafe fn whole_numbers(
    a: &sqlite3_api_routines,
    tag: u8,
    val: *mut sqlite3_value,
) -> (i128, i128) {
    // Beyond every number of SQLite.
    const END: i128 = i128::MAX / 2;
    let (below, above) = match (a.value_numeric_type)(val) {
        SQLITE_INTEGER => ((a.value_int64)(val).into(), (a.value_int64)(val).into()),
        SQLITE_FLOAT => {
            let number = (a.value_double)(val);
            ((number.floor() as i128).clamp(-END, END), (number.ceil() as i128).clamp(-END, END))
        }
        _ => (END, END),
    };
    match tag {
        TAG_YEAR_GE => (above, END),
        TAG_YEAR_GT => (below + 1, END),
        TAG_YEAR_LE => (-END, below),
        TAG_YEAR_LT => (-END, above - 1),
        _ => (above, below),
    }
}

/// The number that a column or a row ID is to be. Null is 0.
unsafe fn number_to_write(
    a: &sqlite3_api_routines,
    val: *mut sqlite3_value,
    name: &str,
    most: i64,
) -> Result<i64, String> {
    if is_null_val(a, val) {
        return Ok(0);
    }
    let (from, to) = whole_numbers(a, TAG_ROWID, val);
    let number = match i64::try_from(from) {
        Ok(number) if from == to => number,
        // Of a date in `year`, the year.
        Err(_) if name == "year" && (a.value_type)(val) == SQLITE_TEXT => {
            iso_year(&val_to_json(a, val)).map_or(-1, i64::from)
        }
        _ => -1,
    };
    if (0..=most).contains(&number) {
        return Ok(number);
    }
    Err(format!("`{name}` must be a whole number in 0..={most}, got {}", val_to_string(a, val)))
}

fn intersect_tenant(filter: &mut FilterSpec, t: u32) -> bool {
    if filter.tenant_id.is_some_and(|cur| cur != t) {
        return false;
    }
    if filter.tenant_ids.as_ref().is_some_and(|ts| !ts.contains(&t)) {
        return false;
    }
    filter.tenant_id = Some(t);
    filter.tenant_ids = None;
    true
}

fn intersect_status(filter: &mut FilterSpec, s: String) -> bool {
    if filter.status.as_ref().is_some_and(|cur| cur != &s) {
        return false;
    }
    if filter.statuses.as_ref().is_some_and(|ss| !ss.iter().any(|x| x == &s)) {
        return false;
    }
    if filter.exclude_statuses.as_ref().is_some_and(|ex| ex.iter().any(|x| x == &s)) {
        return false;
    }
    filter.status = Some(s);
    filter.statuses = None;
    true
}

fn intersect_category(filter: &mut FilterSpec, c: String) -> bool {
    if filter.category.as_ref().is_some_and(|cur| cur != &c) {
        return false;
    }
    if filter.categories.as_ref().is_some_and(|cs| !cs.iter().any(|x| x == &c)) {
        return false;
    }
    if filter.exclude_categories.as_ref().is_some_and(|ex| ex.iter().any(|x| x == &c)) {
        return false;
    }
    filter.category = Some(c);
    filter.categories = None;
    true
}

/// Reads the column `filter` of a query.
fn read_filter_json(mapper: &DocMapper, raw: &str) -> Result<FilterSpec, String> {
    // As over HTTP, where an index without settings of its own takes null for what is not given.
    if mapper.is_plain() {
        if let Ok(filter) = serde_json::from_str(raw) {
            return Ok(filter);
        }
    }
    // A field that is repeated could narrow the search less than its first value.
    let given = read_json_object(raw.as_bytes()).map_err(|e| e.to_string());
    let filter = given.and_then(|given| mapper.read_filter(Value::Object(given)));
    filter.map_err(|e| format!("invalid filter JSON: {e}"))
}

fn merge_filter_spec(dst: &mut FilterSpec, src: FilterSpec) -> bool {
    dst.own.extend(src.own);
    if let Some(t) = src.tenant_id {
        if !intersect_tenant(dst, t) {
            return false;
        }
    }
    if let Some(ts) = src.tenant_ids {
        if let Some(t) = dst.tenant_id {
            if !ts.contains(&t) {
                return false;
            }
        } else if let Some(ref mut cur) = dst.tenant_ids {
            cur.retain(|x| ts.contains(x));
            if cur.is_empty() {
                return false;
            }
        } else {
            if ts.is_empty() {
                return false;
            }
            dst.tenant_ids = Some(ts);
        }
    }
    if let Some(s) = src.status {
        if !intersect_status(dst, s) {
            return false;
        }
    }
    if let Some(ss) = src.statuses {
        if let Some(ref cur) = dst.status {
            if !ss.iter().any(|x| x == cur) {
                return false;
            }
        } else if let Some(ref mut cur) = dst.statuses {
            cur.retain(|x| ss.iter().any(|y| y == x));
            if cur.is_empty() {
                return false;
            }
        } else {
            if ss.is_empty() {
                return false;
            }
            dst.statuses = Some(ss);
        }
    }
    if let Some(ex) = src.exclude_statuses {
        if let Some(ref cur) = dst.status {
            if ex.iter().any(|x| x == cur) {
                return false;
            }
        }
        let target = dst.exclude_statuses.get_or_insert_with(Vec::new);
        for item in ex {
            if !target.contains(&item) {
                target.push(item);
            }
        }
    }
    if let Some(c) = src.category {
        if !intersect_category(dst, c) {
            return false;
        }
    }
    if let Some(cs) = src.categories {
        if let Some(ref cur) = dst.category {
            if !cs.iter().any(|x| x == cur) {
                return false;
            }
        } else if let Some(ref mut cur) = dst.categories {
            cur.retain(|x| cs.iter().any(|y| y == x));
            if cur.is_empty() {
                return false;
            }
        } else {
            if cs.is_empty() {
                return false;
            }
            dst.categories = Some(cs);
        }
    }
    if let Some(ex) = src.exclude_categories {
        if let Some(ref cur) = dst.category {
            if ex.iter().any(|x| x == cur) {
                return false;
            }
        }
        let target = dst.exclude_categories.get_or_insert_with(Vec::new);
        for item in ex {
            if !target.contains(&item) {
                target.push(item);
            }
        }
    }
    if let Some(ym) = src.year_min {
        dst.year_min = Some(dst.year_min.map_or(ym, |cur| cur.max(ym)));
    }
    if let Some(yx) = src.year_max {
        dst.year_max = Some(dst.year_max.map_or(yx, |cur| cur.min(yx)));
    }
    if let (Some(lo), Some(hi)) = (dst.year_min, dst.year_max) {
        if lo > hi {
            return false;
        }
    }
    true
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
    own: Vec<OwnColumn>,
    /// The number of the first of them.
    own_start: c_int,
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
    /// The hits after `hits`, if there are more. Holds the state of the index that the statement reads,
    /// so it goes as soon as the last row is read or the statement ends.
    more: Option<HitPages>,
    /// The search for the hits after those, if it is another one.
    then: Option<(IndexState, SearchRequest)>,
}

impl TalonCursor {
    /// Finds the first rows. `own` has what own columns are compared with, `order` the one that SQLite wants
    /// the rows in the order of, and whether from the last on.
    fn search(
        &mut self,
        vt: &TalonVtab,
        mut request: SearchRequest,
        limit: Option<usize>,
        mut own: Vec<(u8, usize, Value)>,
        order: Option<(&OwnColumn, bool)>,
    ) -> Result<(), Box<dyn Error>> {
        let state = vt.engine.state()?;
        let has_lists = |own: &OwnColumn| state.has_several(&own.name, own.kind);
        let ask = |own: &OwnColumn, asked: Value| {
            vt.engine.mapper().read_filter(json!({ &own.name: asked })).map(|filter| filter.own)
        };
        // A row with several values shows a text that comes after every number and date.
        let mut has_end = Vec::new();
        own.sort_by_key(|&(tag, ..)| tag == TAG_OWN_FROM);
        for (tag, at, value) in own {
            let own = vt.own.get(at).ok_or("no such column")?;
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
            return Ok(self.read_on(&vt.engine)?);
        };
        // A list that came after SQLite made its plan. The index has another place for it: SQL has nothing
        // first, then numbers and dates, which are in order, and then the texts of lists.
        let place = |hit: &SearchHit| match hit.doc.as_ref().map(|doc| vt.own_value(doc, own)) {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) if text.starts_with('[') => text,
            Some(_) => "0".to_owned(),
        };
        (self.hits, self.more) = vt.engine.first_hits_by(state, request, &place, descending)?;
        Ok(())
    }

    /// Reads on until there are hits, or nothing is left.
    fn read_on(&mut self, engine: &TalonEngine) -> std::io::Result<()> {
        while self.hits.is_empty() {
            (self.hits, self.more) = if let Some(more) = self.more.take() {
                engine.next_hits(more)?
            } else if let Some((state, request)) = self.then.take() {
                engine.first_hits_in(state, request, None)?
            } else {
                break;
            };
        }
        Ok(())
    }
}

impl TalonVtab {
    fn own(&self, column: c_int) -> Option<(usize, &OwnColumn)> {
        let at = usize::try_from(column.checked_sub(self.own_start)?).ok()?;
        self.own.get(at).map(|own| (at, own))
    }

    /// What the column of an own field shows: one value, or a list as text, which an `INSERT` takes too.
    fn own_value(&self, doc: &DocInput, own: &OwnColumn) -> Value {
        let mut values = self.engine.mapper().filter_values(doc, &own.name);
        match values.pop() {
            None => Value::Null,
            Some(Value::Bool(value)) if values.is_empty() => i64::from(value).into(),
            Some(value) if values.is_empty() => value,
            Some(last) => {
                values.push(last);
                Value::from(values).to_string().into()
            }
        }
    }

    /// The value in a comparison with an own column, if the index can leave out rows by it. It does so for one
    /// that rows can show: a text of several values begins with `[`, and a date has one form, of which this
    /// can be the beginning. SQLite turns texts into numbers, and the other way round, by rules of its own.
    fn comparable(&self, own: &OwnColumn, value: Value) -> Option<Value> {
        let fits = match own.kind {
            FieldKind::Text => value.as_str().is_some_and(|text| !text.starts_with('[')),
            FieldKind::Date => value.as_str().is_some_and(|text| {
                let shown = self.engine.mapper().plain_values(&own.name, &value);
                shown.iter().any(|date| date.as_str().is_some_and(|date| date.starts_with(text)))
            }),
            FieldKind::Number | FieldKind::Boolean => value.is_number(),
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

fn parse_stemmer(s: &str) -> Result<StemmerMode, String> {
    serde_json::from_str(&format!("\"{s}\""))
        .map_err(|_| format!("unsupported stemmer mode: {s:?}"))
}

/// Reads the column `sort_by`: an order of the engine, or own fields as in `sort`: `-price,id`.
fn read_sort_by(mapper: &DocMapper, given: &str) -> Result<(SortBy, Vec<OwnSort>), String> {
    let sort_by = match given.trim().to_ascii_lowercase().as_str() {
        "" | "relevance" => SortBy::Relevance,
        "year_desc" => SortBy::YearDesc,
        "year_asc" => SortBy::YearAsc,
        "id_asc" => SortBy::IdAsc,
        "id_desc" => SortBy::IdDesc,
        _ => {
            let sort = mapper.read_sort(&given.split(',').map(str::trim).collect())?;
            return Ok((SortBy::Relevance, sort));
        }
    };
    Ok((sort_by, Vec::new()))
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
            "stemmer" => match parse_stemmer(&val) {
                Ok(m) => schema.stemmer = m,
                Err(e) => {
                    set_err(a, pz_err, &e);
                    return SQLITE_ERROR;
                }
            },
            "filters" => match serde_json::from_str(&val) {
                Ok(filters) => schema.filters = filters,
                Err(e) => {
                    set_err(a, pz_err, &format!("invalid filters: {e}"));
                    return SQLITE_ERROR;
                }
            },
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
                set_err(a, pz_err, &format!("unknown talonsearch option: {other}"));
                return SQLITE_ERROR;
            }
        }
    }

    let Some(dir) = index_path else {
        set_err(a, pz_err, "talonsearch virtual table requires path='<index_dir>'");
        return SQLITE_ERROR;
    };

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
        set_err(a, pz_err, "SQLite rowids are integers; this index uses `id_type: \"string\"`");
        return SQLITE_ERROR;
    }

    let table_name = if argc >= 3 && !(*argv.add(2)).is_null() {
        CStr::from_ptr(*argv.add(2)).to_string_lossy().into_owned()
    } else {
        String::new()
    };
    let own = own_columns(engine.schema(), &table_name);
    let own_start = COL_TABLE_MATCH + c_int::from(has_table_column(&table_name));
    let schema_sql = build_vtab_schema(&table_name, &own);
    let rc = (a.declare_vtab)(db, schema_sql.as_ptr());
    if rc != SQLITE_OK {
        return rc;
    }

    let boxed = Box::new(TalonVtab {
        base: sqlite3_vtab { pModule: ptr::null(), nRef: 0, zErrMsg: ptr::null_mut() },
        engine,
        own,
        own_start,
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
        let more = VtabMore::of(SQLITE_API.load(Ordering::Acquire));
        // Whether texts are compared as they are, as the index does. Another collation is left to SQLite.
        let is_exact: Vec<bool> = (0..(*info).nConstraint)
            .map(|at| {
                let name = more.map(|api| (api.collation)(info, at)).filter(|name| !name.is_null());
                name.is_some_and(|name| {
                    CStr::from_ptr(name).to_bytes().eq_ignore_ascii_case(b"BINARY")
                })
            })
            .collect();
        let info = &mut *info;
        let mut idx_num: c_int = 0;
        // Columns 0..=6 are DocInput fields, as own ones are; columns 9 and 12 have marks. The last bit
        // stands for all columns from the 64th on.
        let own_used = if vt.own.is_empty() { 0 } else { u64::MAX << vt.own_start };
        if (info.colUsed & (0x7F | own_used)) != 0 {
            idx_num |= IDX_NEED_DOCS;
        }
        if (info.colUsed & (1u64 << COL_SNIPPET | 1u64 << COL_HIGHLIGHTED_TITLE)) != 0 {
            idx_num |= IDX_NEED_MARKS;
        }
        if (info.colUsed & (1u64 << COL_SCORE)) != 0 {
            idx_num |= IDX_NEED_SCORES;
        }

        let mut plan: Vec<(u8, usize)> = Vec::new();
        let mut argc = 0i32;
        let mut has_query = false;
        let mut has_rowid = false;
        let mut has_sort_by = false;
        let mut all_where_omitted = true;
        let mut limit_idx: Option<c_int> = None;
        let mut offset_idx: Option<c_int> = None;

        // Without one, SQLite can check texts again. It compares them with a column of numbers as numbers.
        let has_limit = (0..info.nConstraint)
            .any(|i| (*info.aConstraint.offset(i as isize)).op == SQLITE_INDEX_CONSTRAINT_LIMIT);
        if has_limit {
            idx_num |= IDX_HAS_LIMIT;
        }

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
                all_where_omitted = false;
                continue;
            }
            let is_text =
                vt.own(c.iColumn).is_some() || matches!(c.iColumn, COL_CATEGORY | COL_STATUS);
            let has_value =
                !matches!(c.op, SQLITE_INDEX_CONSTRAINT_ISNULL | SQLITE_INDEX_CONSTRAINT_ISNOTNULL);
            if is_text && has_value && !is_exact[i as usize] {
                all_where_omitted = false;
                continue;
            }
            let usage = &mut *info.aConstraintUsage.offset(i as isize);
            if let Some((at, own)) = vt.own(c.iColumn) {
                all_where_omitted = false;
                let has_ranges = matches!(own.kind, FieldKind::Number | FieldKind::Date);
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
            let tag_and_omit = match (c.iColumn, c.op) {
                (-1, SQLITE_INDEX_CONSTRAINT_EQ) => {
                    has_rowid = true;
                    Some((TAG_ROWID, 1u8))
                }
                (
                    COL_QUERY | COL_TABLE_MATCH,
                    SQLITE_INDEX_CONSTRAINT_EQ | SQLITE_INDEX_CONSTRAINT_MATCH,
                )
                | (-1, SQLITE_INDEX_CONSTRAINT_MATCH)
                    if !has_query =>
                {
                    has_query = true;
                    Some((TAG_QUERY, 1u8))
                }
                (COL_TITLE, SQLITE_INDEX_CONSTRAINT_MATCH) if !has_query => {
                    has_query = true;
                    Some((TAG_QUERY_TITLE, 1u8))
                }
                (COL_CODE, SQLITE_INDEX_CONSTRAINT_MATCH) if !has_query => {
                    has_query = true;
                    Some((TAG_QUERY_CODE, 1u8))
                }
                (COL_BODY, SQLITE_INDEX_CONSTRAINT_MATCH) if !has_query => {
                    has_query = true;
                    Some((TAG_QUERY_BODY, 1u8))
                }
                (COL_TENANT_ID, SQLITE_INDEX_CONSTRAINT_EQ) => Some((TAG_TENANT, 1u8)),
                (COL_CATEGORY, SQLITE_INDEX_CONSTRAINT_EQ) => {
                    Some((TAG_CATEGORY, u8::from(has_limit)))
                }
                (COL_STATUS, SQLITE_INDEX_CONSTRAINT_EQ) => Some((TAG_STATUS, u8::from(has_limit))),
                (COL_YEAR, SQLITE_INDEX_CONSTRAINT_EQ) => Some((TAG_YEAR_EQ, 1u8)),
                (COL_YEAR, SQLITE_INDEX_CONSTRAINT_GE) => Some((TAG_YEAR_GE, 1u8)),
                (COL_YEAR, SQLITE_INDEX_CONSTRAINT_GT) => Some((TAG_YEAR_GT, 1u8)),
                (COL_YEAR, SQLITE_INDEX_CONSTRAINT_LE) => Some((TAG_YEAR_LE, 1u8)),
                (COL_YEAR, SQLITE_INDEX_CONSTRAINT_LT) => Some((TAG_YEAR_LT, 1u8)),
                (COL_FILTER, SQLITE_INDEX_CONSTRAINT_EQ) => Some((TAG_FILTER_JSON, 1u8)),
                (COL_SORT_BY, SQLITE_INDEX_CONSTRAINT_EQ) => {
                    has_sort_by = true;
                    Some((TAG_SORT_BY, 1u8))
                }
                _ => None,
            };
            if let Some((tag, omit)) = tag_and_omit {
                argc += 1;
                usage.argvIndex = argc;
                usage.omit = omit;
                plan.push((tag, 0));
                if omit == 0 {
                    all_where_omitted = false;
                }
            } else {
                all_where_omitted = false;
            }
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
            let consumed_sort = match (ob.iColumn, ob.desc != 0) {
                (COL_SCORE, true) => Some(IDX_SORT_RELEVANCE),
                (COL_YEAR, true) => Some(IDX_SORT_YEAR_DESC),
                (COL_YEAR, false) => Some(IDX_SORT_YEAR_ASC),
                (-1, false) => Some(IDX_SORT_ID_ASC),
                (-1, true) => Some(IDX_SORT_ID_DESC),
                _ => None,
            };
            // The order of the index is that of SQL where every row shows a number, a date or nothing. When
            // SQLite reads many rows, for want of a limit or for conditions of its own, it is faster to sort them.
            let limits = c_int::from(limit_idx.is_some()) + c_int::from(offset_idx.is_some());
            let own_sort = vt.own(ob.iColumn).filter(|(_, own)| {
                limit_idx.is_some()
                    && argc + limits == info.nConstraint
                    && own.kind != FieldKind::Text
                    && vt.engine.state().is_ok_and(|s| !s.has_several(&own.name, own.kind))
            });
            if let Some(code) = consumed_sort {
                info.orderByConsumed = 1;
                idx_num |= (code << IDX_SORT_SHIFT) & IDX_SORT_MASK;
            } else if let Some((at, _)) = own_sort {
                info.orderByConsumed = 1;
                plan.push((if ob.desc == 0 { TAG_OWN_ORDER } else { TAG_OWN_ORDER_DESC }, at));
            }
        }

        // Only push LIMIT/OFFSET down when every WHERE constraint is enforced by us,
        // ORDER BY is absent or natively satisfied, and we are not scanning for a single rowid
        // inside a MATCH query. The order of an own column can take two searches.
        let can_push_limit = all_where_omitted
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
                let ours = (a.libversion_number)() >= SQLITE_KEEPS_SHARED_OFFSETS;
                usage.omit = u8::from(ours);
                plan.push((if ours { TAG_OFFSET } else { TAG_OFFSET_OF_SQLITE }, 0));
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
        cur.pos = 0;
        cur.more = None;
        cur.then = None;

        let plan = if idx_str.is_null() {
            Vec::new()
        } else {
            read_plan(CStr::from_ptr(idx_str).to_bytes())
        };
        // What an own column is compared with.
        let mut own: Vec<(u8, usize, Value)> = Vec::new();
        let mut sort: Vec<OwnSort> = Vec::new();

        let mut query = String::new();
        let mut rowid_lookup: Option<u64> = None;
        let mut filter = FilterSpec::default();
        let mut sort_by = match (idx_num & IDX_SORT_MASK) >> IDX_SORT_SHIFT {
            IDX_SORT_YEAR_DESC => SortBy::YearDesc,
            IDX_SORT_YEAR_ASC => SortBy::YearAsc,
            IDX_SORT_ID_ASC => SortBy::IdAsc,
            IDX_SORT_ID_DESC => SortBy::IdDesc,
            _ => SortBy::Relevance,
        };
        let mut pushed_limit: Option<usize> = None;
        let mut pushed_offset: usize = 0;
        let mut rows_sqlite_skips: usize = 0;

        // First pass: parse & intersect JSON `filter` predicates so explicit column predicates
        // always AND-intersect cleanly regardless of SQLite's constraint ordering.
        for (i, &(tag, _)) in plan.iter().enumerate() {
            if (i as c_int) >= argc {
                break;
            }
            if tag == TAG_FILTER_JSON {
                let val = *argv.add(i);
                if is_null_val(a, val) {
                    return SQLITE_OK;
                }
                let raw = val_to_string(a, val);
                if !raw.is_empty() {
                    match read_filter_json(vt.engine.mapper(), &raw) {
                        Ok(parsed) => {
                            if !merge_filter_spec(&mut filter, parsed) {
                                return SQLITE_OK;
                            }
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
                // while NULL LIMIT / OFFSET / sort_by means empty or default.
                if tag == TAG_SORT_BY {
                    continue;
                }
                return SQLITE_OK;
            }
            match tag {
                TAG_ROWID => {
                    let (from, to) = whole_numbers(a, tag, val);
                    let Some(id) = i64::try_from(from).ok().filter(|_| from == to) else {
                        return SQLITE_OK;
                    };
                    let id = id as u64;
                    if rowid_lookup.is_some_and(|prev| prev != id) {
                        return SQLITE_OK;
                    }
                    rowid_lookup = Some(id);
                }
                TAG_QUERY => query = val_to_string(a, val),
                TAG_QUERY_TITLE => {
                    let raw = val_to_string(a, val);
                    query = if raw.trim().is_empty() {
                        "*".to_owned()
                    } else {
                        format!("@title {raw}")
                    };
                }
                TAG_QUERY_CODE => {
                    let raw = val_to_string(a, val);
                    query =
                        if raw.trim().is_empty() { "*".to_owned() } else { format!("@code {raw}") };
                }
                TAG_QUERY_BODY => {
                    let raw = val_to_string(a, val);
                    query =
                        if raw.trim().is_empty() { "*".to_owned() } else { format!("@body {raw}") };
                }
                TAG_TENANT => {
                    let (from, to) = whole_numbers(a, tag, val);
                    let Some(tenant) = u32::try_from(from).ok().filter(|_| from == to) else {
                        return SQLITE_OK;
                    };
                    if !intersect_tenant(&mut filter, tenant) {
                        return SQLITE_OK;
                    }
                }
                // SQLite checks these again.
                TAG_CATEGORY | TAG_STATUS
                    if (idx_num & IDX_HAS_LIMIT) == 0 && (a.value_type)(val) != SQLITE_TEXT => {}
                // No text is equal to bytes.
                TAG_CATEGORY | TAG_STATUS if (a.value_type)(val) == SQLITE_BLOB => {
                    return SQLITE_OK
                }
                TAG_CATEGORY => {
                    if !intersect_category(&mut filter, val_to_string(a, val)) {
                        return SQLITE_OK;
                    }
                }
                TAG_STATUS => {
                    if !intersect_status(&mut filter, val_to_string(a, val)) {
                        return SQLITE_OK;
                    }
                }
                TAG_YEAR_EQ | TAG_YEAR_GE | TAG_YEAR_GT | TAG_YEAR_LE | TAG_YEAR_LT => {
                    let (from, to) = whole_numbers(a, tag, val);
                    let from = from.max(filter.year_min.unwrap_or(0).into());
                    let to = to.min(filter.year_max.unwrap_or(u32::MAX).into());
                    if from > to {
                        return SQLITE_OK;
                    }
                    // Both are in between now.
                    filter.year_min = (from > 0).then_some(from as u32);
                    filter.year_max = (to < u32::MAX.into()).then_some(to as u32);
                }
                // For SQLite, bytes are equal to no text and come after all of them.
                TAG_OWN_EQ | TAG_OWN_FROM | TAG_OWN_TO if (a.value_type)(val) == SQLITE_BLOB => {}
                TAG_OWN_EQ | TAG_OWN_FROM | TAG_OWN_TO => own.push((tag, at, val_to_json(a, val))),
                TAG_SORT_BY => match read_sort_by(vt.engine.mapper(), &val_to_string(a, val)) {
                    Ok(read) => (sort_by, sort) = read,
                    Err(e) => {
                        set_vtab_err(a, &raw mut vt.base, &e);
                        return SQLITE_ERROR;
                    }
                },
                TAG_LIMIT => {
                    // A negative limit means none.
                    match (a.value_int64)(val) {
                        0 => return SQLITE_OK,
                        v => pushed_limit = usize::try_from(v).ok(),
                    }
                }
                TAG_OFFSET | TAG_OFFSET_OF_SQLITE => {
                    // A negative offset means none.
                    let v = usize::try_from((a.value_int64)(val).max(0)).unwrap_or(usize::MAX);
                    if tag == TAG_OFFSET {
                        pushed_offset = v;
                    } else {
                        rows_sqlite_skips = v;
                    }
                }
                _ => {}
            }
        }

        if let (Some(lo), Some(hi)) = (filter.year_min, filter.year_max) {
            if lo > hi {
                return SQLITE_OK;
            }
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
        let order = order.and_then(|&(tag, at)| Some((vt.own.get(at)?, tag == TAG_OWN_ORDER_DESC)));
        let need_marks = (idx_num & IDX_NEED_MARKS) != 0;
        // Read with the search, so that a row's columns, score and snippet are of one version.
        let need_docs = (idx_num & IDX_NEED_DOCS) != 0;
        // One row has no order.
        if rowid_lookup.is_some() {
            sort.clear();
            sort_by = SortBy::Relevance;
        }
        let parsed = ParsedSearchRequest {
            query: if query.trim().is_empty() { "*".to_owned() } else { query },
            filter,
            sort_by,
            sort: sort.into(),
            limit: 20,
            offset: 0,
            include_docs: need_docs,
            highlight: need_marks,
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
        let limit = pushed_limit.map(|l| l.saturating_add(rows_sqlite_skips));
        if let Err(e) = cur.search(vt, request, limit, own, order) {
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
        cur.pos += 1;
        if cur.pos >= cur.hits.len() {
            let vt = &*cur.base.pVtab.cast::<TalonVtab>();
            (cur.hits, cur.pos) = (Vec::new(), 0);
            if let Err(e) = cur.read_on(&vt.engine) {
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
        match col {
            COL_SCORE => {
                (a.result_double)(ctx, f64::from(hit.score));
                return SQLITE_OK;
            }
            COL_SNIPPET | COL_HIGHLIGHTED_TITLE => {
                let marked = if col == COL_SNIPPET { &hit.snippet } else { &hit.highlighted_title };
                match marked.as_deref() {
                    Some(s) => set_str(s),
                    None => (a.result_null)(ctx),
                }
                return SQLITE_OK;
            }
            COL_TITLE..=COL_YEAR => {}
            _ if vt.own(col).is_some() => {
                let (Some((_, own)), Some(doc)) = (vt.own(col), &hit.doc) else {
                    return SQLITE_ERROR;
                };
                match vt.own_value(doc, own) {
                    Value::Null => (a.result_null)(ctx),
                    Value::String(value) => set_str(&value),
                    value => match value.as_i64() {
                        Some(whole) => (a.result_int64)(ctx, whole),
                        None => (a.result_double)(ctx, value.as_f64().unwrap_or(0.0)),
                    },
                }
                return SQLITE_OK;
            }
            _ => {
                (a.result_null)(ctx);
                return SQLITE_OK;
            }
        }

        match (col, &hit.doc) {
            (COL_TITLE, Some(d)) => set_str(&d.title),
            (COL_CODE, Some(d)) => set_str(&d.code),
            (COL_BODY, Some(d)) => set_str(&d.body),
            (COL_TENANT_ID, Some(d)) => (a.result_int64)(ctx, i64::from(d.tenant_id)),
            (COL_CATEGORY, Some(d)) => set_str(&d.category),
            (COL_STATUS, Some(d)) => set_str(&d.status),
            (COL_YEAR, Some(d)) => (a.result_int64)(ctx, i64::from(d.year)),
            // SQLite said it would not read this column. Reading the document now could give another
            // version than the one that matched.
            _ => return SQLITE_ERROR,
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

        // Own fields have columns. An index with other settings needs more than the columns can say.
        let filters = vt.engine.schema().filters.clone();
        let plain = IndexSchema { filters, ..vt.engine.schema().clone() };
        let without = IndexSchema { filters: IndexSchema::default().filters, ..plain };
        if !without.is_plain() {
            set_vtab_err(
                a,
                vtab,
                "this index maps its own field names or holds HTML; write to it over HTTP or with a client library",
            );
            return SQLITE_CONSTRAINT;
        }
        // Without a column for a field, a write would lose its values.
        let mut fields = vt.engine.schema().filters.iter();
        if let Some((name, _)) = fields.find(|(name, _)| !vt.own.iter().any(|o| o.name == *name)) {
            let why = format!(
                "the name of `{name}` in `filters` is taken here, so the table has no column for it; write to this index over HTTP or with a client library"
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
        let mut doc = DocInput::default();
        if let Some(old_id) = old_id {
            match vt.doc_so_far(old_id) {
                Ok(Some(old)) => doc = old,
                // It was deleted since the statement found it.
                Ok(None) => return SQLITE_OK,
                Err(e) => {
                    set_vtab_err(a, vtab, &e.to_string());
                    return SQLITE_ERROR;
                }
            }
        }
        doc.id = new_id as u64;

        let col_val = |col_idx: c_int| -> *mut sqlite3_value {
            let arg_idx = 2 + col_idx;
            if arg_idx < argc {
                *argv.offset(arg_idx as isize)
            } else {
                ptr::null_mut()
            }
        };
        let unchanged =
            old_id.and_then(|_| VtabMore::of(SQLITE_API.load(Ordering::Acquire)));
        let is_kept = |col: c_int| {
            let val = col_val(col);
            !val.is_null() && unchanged.is_some_and(|api| (api.is_kept)(val) != 0)
        };
        // No statement sets the column `query`, so without a mark on it there is none on the others either.
        if old_id.is_some() && !vt.own.is_empty() && !is_kept(COL_QUERY) {
            set_vtab_err(
                a,
                vtab,
                "this version of SQLite does not say which columns the UPDATE changes, and the others would lose what they do not show; write to this index over HTTP or with a client library",
            );
            return SQLITE_CONSTRAINT;
        }
        let mut changed = Map::new();
        for (col, name, number) in [
            (COL_TENANT_ID, "tenant_id", &mut doc.tenant_id),
            (COL_YEAR, "year", &mut doc.year),
        ] {
            if !is_kept(col) {
                match number_to_write(a, col_val(col), name, u32::MAX.into()) {
                    Ok(value) => *number = value as u32,
                    Err(msg) => {
                        set_vtab_err(a, vtab, &msg);
                        return SQLITE_CONSTRAINT;
                    }
                }
            }
        }
        for (col, text) in [
            (COL_TITLE, &mut doc.title),
            (COL_CODE, &mut doc.code),
            (COL_BODY, &mut doc.body),
            (COL_CATEGORY, &mut doc.category),
            (COL_STATUS, &mut doc.status),
        ] {
            if !is_kept(col) {
                *text = val_to_string(a, col_val(col));
            }
        }

        if old_id.is_some() && !vt.own.is_empty() && !is_kept(COL_YEAR) {
            // So that a date that was sent as the year goes too.
            changed.insert("year".to_owned(), doc.year.into());
        }
        for (at, own) in (0..).zip(&vt.own) {
            let col = vt.own_start + at;
            if is_kept(col) {
                continue;
            }
            let value = with_lists(val_to_json(a, col_val(col)));
            if old_id.is_some() || !value.is_null() {
                changed.insert(own.name.clone(), value);
            }
        }
        if !changed.is_empty() {
            // The same checks as everywhere, and errors that name the field.
            if let Err(e) = vt.engine.mapper().apply_patch(&mut doc, &changed) {
                set_vtab_err(a, vtab, &e);
                return SQLITE_CONSTRAINT;
            }
        }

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
    SQLITE_OK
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
        let mapper = mapper(r#"{"filters": {"brand": "text"}}"#);
        let mut filter = FilterSpec { tenant_id: Some(7), ..FilterSpec::default() };
        let brand = read_filter_json(&mapper, r#"{"brand": "Acme"}"#).unwrap();
        assert!(merge_filter_spec(&mut filter, brand.clone()) && filter.own == brand.own);
        assert_eq!(filter.own.len(), 1);
        for wrong in [r#"{"brnad": "Acme"}"#, r#"{"own": []}"#, "[]", "{", "null"] {
            assert!(read_filter_json(&mapper, wrong)
                .unwrap_err()
                .starts_with("invalid filter JSON"));
        }
    }

    #[test]
    fn own_columns_keep_away_from_the_names_that_are_taken() {
        let schema = r#"{"filters": {"price": "number", "Score": "number", "RowId": "number", "oid": "text", "docs": "text", "Price": "text", "a \\"b": "date"}}"#;
        let schema: IndexSchema = serde_json::from_str(&schema.replace("\\\\", "\\")).unwrap();
        let own = own_columns(&schema, "docs");
        assert_eq!(own.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["price", "a \"b"]);
        let sql = build_vtab_schema("docs", &own).into_string().unwrap();
        assert!(sql.ends_with(r#""docs" HIDDEN TEXT, "price" NUMERIC, "a ""b" TEXT)"#), "{sql}");
    }

    #[test]
    fn a_plan_is_read_as_it_was_written() {
        let plan = [(TAG_QUERY, 0), (TAG_OWN_FROM, 127), (TAG_LIMIT, 0)];
        assert_eq!(read_plan(plan_text(&plan).as_bytes()), plan);
    }
}
