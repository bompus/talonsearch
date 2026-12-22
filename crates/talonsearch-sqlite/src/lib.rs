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
    sqlite3_module, sqlite3_value, sqlite3_vtab, sqlite3_vtab_cursor, sqlite_transient,
    SQLITE_CONSTRAINT, SQLITE_ERROR, SQLITE_INDEX_CONSTRAINT_EQ, SQLITE_INDEX_CONSTRAINT_GE,
    SQLITE_INDEX_CONSTRAINT_GT, SQLITE_INDEX_CONSTRAINT_LE, SQLITE_INDEX_CONSTRAINT_LIMIT,
    SQLITE_INDEX_CONSTRAINT_LT, SQLITE_INDEX_CONSTRAINT_MATCH, SQLITE_INDEX_CONSTRAINT_OFFSET,
    SQLITE_INDEX_SCAN_UNIQUE, SQLITE_NOMEM, SQLITE_NULL, SQLITE_OK, SQLITE_READONLY, SQLITE_UTF8,
};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};
use talonsearch_core::doc::{
    DocInput, FilterSpec, ParsedSearchRequest, SearchHit, SearchRequest, SortBy,
};
use talonsearch_core::schema::{IndexSchema, StemmerMode};
use talonsearch_core::TalonEngine;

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
const COL_TABLE_MATCH: c_int = 12;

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
];

fn build_vtab_schema(table_name: &str) -> std::ffi::CString {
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
sort_by HIDDEN TEXT";
    let sql = if !table_name.is_empty()
        && !RESERVED_COL_NAMES.iter().any(|&r| r.eq_ignore_ascii_case(table_name))
    {
        let escaped = table_name.replace('"', "\"\"");
        format!("{base}, \"{escaped}\" HIDDEN TEXT)")
    } else {
        format!("{base})")
    };
    std::ffi::CString::new(sql)
        .unwrap_or_else(|_| std::ffi::CString::new(format!("{base})")).unwrap())
}

const IDX_NEED_DOCS: c_int = 1 << 0;
const IDX_NEED_SNIPPET: c_int = 1 << 1;
const IDX_BY_ROWID: c_int = 1 << 2;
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
const TAG_LIMIT: u8 = b'k';
const TAG_OFFSET: u8 = b'p';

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

unsafe fn val_to_opt_u32_write(
    a: &sqlite3_api_routines,
    val: *mut sqlite3_value,
) -> Result<u32, &'static str> {
    if is_null_val(a, val) {
        return Ok(0);
    }
    let v = (a.value_int64)(val);
    if v < 0 || v > i64::from(u32::MAX) {
        return Err("integer column value must be in 0..=4294967295");
    }
    Ok(v as u32)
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

fn merge_filter_spec(dst: &mut FilterSpec, src: FilterSpec) -> bool {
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

#[repr(C)]
struct TalonVtab {
    base: sqlite3_vtab,
    engine: TalonEngine,
    read_only: bool,
    in_tx: bool,
    pending: Vec<PendingWrite>,
    savepoints: Vec<(c_int, usize)>,
}

#[repr(C)]
struct TalonCursor {
    base: sqlite3_vtab_cursor,
    hits: Vec<SearchHit>,
    pos: usize,
    req_template: Option<SearchRequest>,
    next_offset: usize,
    next_page_size: usize,
    max_rows: Option<usize>,
    rowid_filter: Option<u64>,
    exhausted: bool,
    cached_doc_pos: usize,
    cached_doc: Option<DocInput>,
}

impl TalonCursor {
    fn reset(&mut self) {
        self.hits.clear();
        self.pos = 0;
        self.req_template = None;
        self.next_offset = 0;
        self.next_page_size = 256;
        self.max_rows = None;
        self.rowid_filter = None;
        self.exhausted = true;
        self.cached_doc_pos = usize::MAX;
        self.cached_doc = None;
    }

    fn load_next_page(&mut self, engine: &TalonEngine) {
        self.hits.clear();
        self.pos = 0;
        self.cached_doc_pos = usize::MAX;
        self.cached_doc = None;

        while !self.exhausted {
            let Some(ref mut req) = self.req_template else {
                self.exhausted = true;
                return;
            };
            let page_limit = match self.max_rows {
                Some(m) => {
                    let rem = m.saturating_sub(self.next_offset);
                    if rem == 0 {
                        self.exhausted = true;
                        return;
                    }
                    rem.min(self.next_page_size)
                }
                None => self.next_page_size,
            };
            req.offset = self.next_offset;
            req.limit = page_limit;
            let resp = engine.search_unclamped(req);
            let got = resp.hits.len();
            self.next_offset = self.next_offset.saturating_add(got);
            let largest = if req.include_docs { 1_024 } else { 65_536 };
            self.next_page_size = self.next_page_size.saturating_mul(2).min(largest);

            if got == 0 || got < page_limit || self.max_rows.is_some_and(|m| self.next_offset >= m)
            {
                self.exhausted = true;
            }

            if let Some(target_id) = self.rowid_filter {
                if let Some(found) = resp.hits.into_iter().find(|h| h.id == target_id) {
                    self.hits.push(found);
                    self.exhausted = true;
                    return;
                }
                continue;
            }

            self.hits = resp.hits;
            return;
        }
    }
}

fn unquote_arg(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('\'') && t.ends_with('\'')) || (t.starts_with('"') && t.ends_with('"')))
    {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

fn parse_stemmer(s: &str) -> Result<StemmerMode, String> {
    serde_json::from_str(&format!("\"{s}\""))
        .map_err(|_| format!("unsupported stemmer mode: {s:?}"))
}

fn parse_sort_by(s: &str) -> SortBy {
    match s.trim().to_ascii_lowercase().as_str() {
        "year_desc" => SortBy::YearDesc,
        "year_asc" => SortBy::YearAsc,
        "id_asc" => SortBy::IdAsc,
        "id_desc" => SortBy::IdDesc,
        _ => SortBy::Relevance,
    }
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
            "stemmer" => match parse_stemmer(val) {
                Ok(m) => schema.stemmer = m,
                Err(e) => {
                    set_err(a, pz_err, &e);
                    return SQLITE_ERROR;
                }
            },
            "min_infix_len" => {
                if val.eq_ignore_ascii_case("none") || val.eq_ignore_ascii_case("null") {
                    schema.min_infix_len = None;
                } else if let Ok(n) = val.parse::<u8>() {
                    schema.min_infix_len = Some(n);
                } else {
                    set_err(a, pz_err, &format!("invalid min_infix_len: {val}"));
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
    let schema_sql = build_vtab_schema(&table_name);
    let rc = (a.declare_vtab)(db, schema_sql.as_ptr());
    if rc != SQLITE_OK {
        return rc;
    }

    let boxed = Box::new(TalonVtab {
        base: sqlite3_vtab { pModule: ptr::null(), nRef: 0, zErrMsg: ptr::null_mut() },
        engine,
        read_only: read_only_live,
        in_tx: false,
        pending: Vec::new(),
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

unsafe extern "C" fn x_best_index(
    _vtab: *mut sqlite3_vtab,
    info: *mut sqlite3_index_info,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(a) = api() else {
            return SQLITE_ERROR;
        };
        let info = &mut *info;
        let mut idx_num: c_int = 0;
        // Columns 0..=6 are DocInput fields; column 9 is `snippet`.
        if (info.colUsed & 0x7F) != 0 {
            idx_num |= IDX_NEED_DOCS;
        }
        if (info.colUsed & (1u64 << COL_SNIPPET)) != 0 {
            idx_num |= IDX_NEED_SNIPPET;
        }

        let mut tags: Vec<u8> = Vec::new();
        let mut argc = 0i32;
        let mut has_query = false;
        let mut has_rowid = false;
        let mut has_sort_by = false;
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
                all_where_omitted = false;
                continue;
            }
            let usage = &mut *info.aConstraintUsage.offset(i as isize);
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
                (COL_CATEGORY, SQLITE_INDEX_CONSTRAINT_EQ) => Some((TAG_CATEGORY, 1u8)),
                (COL_STATUS, SQLITE_INDEX_CONSTRAINT_EQ) => Some((TAG_STATUS, 1u8)),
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
                tags.push(tag);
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
            if let Some(code) = consumed_sort {
                info.orderByConsumed = 1;
                idx_num |= (code << IDX_SORT_SHIFT) & IDX_SORT_MASK;
            }
        }

        // Only push LIMIT/OFFSET down when every WHERE constraint is enforced by us,
        // ORDER BY is absent or natively satisfied, and we are not scanning for a single rowid
        // inside a MATCH query.
        let can_push_limit = all_where_omitted
            && !(has_rowid && has_query)
            && (info.nOrderBy == 0 || info.orderByConsumed != 0);
        if can_push_limit {
            if let Some(li) = limit_idx {
                let usage = &mut *info.aConstraintUsage.offset(li as isize);
                argc += 1;
                usage.argvIndex = argc;
                usage.omit = 0;
                tags.push(TAG_LIMIT);
            }
            if let Some(oi) = offset_idx {
                let usage = &mut *info.aConstraintUsage.offset(oi as isize);
                argc += 1;
                usage.argvIndex = argc;
                usage.omit = 0;
                tags.push(TAG_OFFSET);
            }
        }

        info.idxNum = idx_num;
        if !tags.is_empty() {
            let s = std::str::from_utf8(&tags).unwrap_or("");
            let p = sqlite_strdup(a, s);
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
            req_template: None,
            next_offset: 0,
            next_page_size: 256,
            max_rows: None,
            rowid_filter: None,
            exhausted: true,
            cached_doc_pos: usize::MAX,
            cached_doc: None,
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
        cur.reset();

        let tags = if idx_str.is_null() { &[][..] } else { CStr::from_ptr(idx_str).to_bytes() };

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

        // First pass: parse & intersect JSON `filter` predicates so explicit column predicates
        // always AND-intersect cleanly regardless of SQLite's constraint ordering.
        for (i, &tag) in tags.iter().enumerate() {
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
                    match serde_json::from_str::<FilterSpec>(&raw) {
                        Ok(parsed) => {
                            if !merge_filter_spec(&mut filter, parsed) {
                                return SQLITE_OK;
                            }
                        }
                        Err(e) => {
                            set_vtab_err(a, &raw mut vt.base, &format!("invalid filter JSON: {e}"));
                            return SQLITE_ERROR;
                        }
                    }
                }
            }
        }

        for (i, &tag) in tags.iter().enumerate() {
            if (i as c_int) >= argc {
                break;
            }
            let val = *argv.add(i);
            if tag == TAG_FILTER_JSON {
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
                    let v = (a.value_int64)(val);
                    if v < 0 {
                        return SQLITE_OK;
                    }
                    let id = v as u64;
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
                    let v = (a.value_int64)(val);
                    if v < 0 || v > i64::from(u32::MAX) {
                        return SQLITE_OK;
                    }
                    if !intersect_tenant(&mut filter, v as u32) {
                        return SQLITE_OK;
                    }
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
                TAG_YEAR_EQ => {
                    let v = (a.value_int64)(val);
                    if v < 0 || v > i64::from(u32::MAX) {
                        return SQLITE_OK;
                    }
                    let y = v as u32;
                    filter.year_min = Some(filter.year_min.map_or(y, |cur_y| cur_y.max(y)));
                    filter.year_max = Some(filter.year_max.map_or(y, |cur_y| cur_y.min(y)));
                }
                TAG_YEAR_GE => {
                    let v = (a.value_int64)(val);
                    if v > i64::from(u32::MAX) {
                        return SQLITE_OK;
                    }
                    if v > 0 {
                        let y = v as u32;
                        filter.year_min = Some(filter.year_min.map_or(y, |cur_y| cur_y.max(y)));
                    }
                }
                TAG_YEAR_GT => {
                    let v = (a.value_int64)(val);
                    if v >= i64::from(u32::MAX) {
                        return SQLITE_OK;
                    }
                    let y = if v < 0 { 0 } else { (v + 1) as u32 };
                    filter.year_min = Some(filter.year_min.map_or(y, |cur_y| cur_y.max(y)));
                }
                TAG_YEAR_LE => {
                    let v = (a.value_int64)(val);
                    if v < 0 {
                        return SQLITE_OK;
                    }
                    if v < i64::from(u32::MAX) {
                        let y = v as u32;
                        filter.year_max = Some(filter.year_max.map_or(y, |cur_y| cur_y.min(y)));
                    }
                }
                TAG_YEAR_LT => {
                    let v = (a.value_int64)(val);
                    if v <= 0 {
                        return SQLITE_OK;
                    }
                    if v <= i64::from(u32::MAX) {
                        let bound = (v - 1) as u32;
                        filter.year_max =
                            Some(filter.year_max.map_or(bound, |cur_y| cur_y.min(bound)));
                    }
                }
                TAG_SORT_BY => sort_by = parse_sort_by(&val_to_string(a, val)),
                TAG_LIMIT => {
                    let v = (a.value_int64)(val);
                    if v <= 0 {
                        return SQLITE_OK;
                    }
                    pushed_limit = Some(v as usize);
                }
                TAG_OFFSET => {
                    let v = (a.value_int64)(val);
                    if v > 0 {
                        pushed_offset = v as usize;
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
                if let Some(doc) = vt.engine.get_doc(id) {
                    if filter.matches_doc(&doc) {
                        cur.hits.push(SearchHit {
                            id,
                            key: None,
                            score: 1.0,
                            snippet: None,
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
                Some(doc) if filter.matches_doc(&doc) => {}
                _ => return SQLITE_OK,
            }
        }

        let need_snippet = (idx_num & IDX_NEED_SNIPPET) != 0;
        // Read with the search, so that a row's columns, score and snippet are of one version. A
        // lookup by row ID would read every document it passes.
        let need_docs = (idx_num & IDX_NEED_DOCS) != 0 && rowid_lookup.is_none();
        let max_rows = pushed_limit.map(|l| l.saturating_add(pushed_offset));
        let parsed = ParsedSearchRequest {
            query: if query.trim().is_empty() {
                "*".to_owned()
            } else {
                vt.engine.mapper().rewrite_query(&query).into_owned()
            },
            filter,
            sort_by,
            limit: 20,
            offset: 0,
            include_docs: need_docs,
            highlight_body: need_snippet,
            ..ParsedSearchRequest::default()
        };
        let request = parsed.into_search_request();
        if let Err(msg) = request.check_size() {
            set_vtab_err(a, cur.base.pVtab, &msg);
            return SQLITE_ERROR;
        }
        cur.req_template = Some(request);
        cur.max_rows = max_rows;
        cur.rowid_filter = rowid_lookup;
        cur.next_offset = 0;
        cur.next_page_size = match max_rows {
            Some(m) => m.clamp(1, if need_docs { 1_024 } else { 4_096 }),
            None => 256,
        };
        cur.exhausted = false;
        cur.load_next_page(&vt.engine);
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_next(cursor: *mut sqlite3_vtab_cursor) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let cur = &mut *cursor.cast::<TalonCursor>();
        cur.pos += 1;
        if cur.pos >= cur.hits.len() && !cur.exhausted {
            let vt = &*cur.base.pVtab.cast::<TalonVtab>();
            cur.load_next_page(&vt.engine);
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
        let cur = &mut *cursor.cast::<TalonCursor>();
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
            COL_SNIPPET => {
                match hit.snippet.as_deref() {
                    Some(s) => set_str(s),
                    None => (a.result_null)(ctx),
                }
                return SQLITE_OK;
            }
            COL_TITLE..=COL_YEAR => {}
            _ => {
                (a.result_null)(ctx);
                return SQLITE_OK;
            }
        }

        let hit_id = hit.id;
        let doc_ref = if hit.doc.is_some() {
            hit.doc.as_ref()
        } else {
            if cur.cached_doc_pos != cur.pos {
                let vt = &*cur.base.pVtab.cast::<TalonVtab>();
                // The document may have changed since the search. A version outside the search's
                // filter reads as empty.
                let filter = cur.req_template.as_ref().map(|r| &r.filter);
                cur.cached_doc =
                    vt.engine.get_doc(hit_id).filter(|d| filter.is_none_or(|f| f.matches_doc(d)));
                cur.cached_doc_pos = cur.pos;
            }
            cur.cached_doc.as_ref()
        };

        match (col, doc_ref) {
            (COL_TITLE, Some(d)) => set_str(&d.title),
            (COL_CODE, Some(d)) => set_str(&d.code),
            (COL_BODY, Some(d)) => set_str(&d.body),
            (COL_TENANT_ID, Some(d)) => (a.result_int64)(ctx, i64::from(d.tenant_id)),
            (COL_CATEGORY, Some(d)) => set_str(&d.category),
            (COL_STATUS, Some(d)) => set_str(&d.status),
            (COL_YEAR, Some(d)) => (a.result_int64)(ctx, i64::from(d.year)),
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

fn flush_vtab_writes(vt: &mut TalonVtab) -> std::io::Result<()> {
    if vt.pending.is_empty() {
        return Ok(());
    }
    let mut upserts = Vec::new();
    let mut deletes = Vec::new();
    for op in vt.pending.drain(..) {
        match op {
            PendingWrite::Upsert(doc) => {
                if !deletes.is_empty() {
                    vt.engine.delete_batch_live(&deletes)?;
                    deletes.clear();
                }
                upserts.push(doc);
            }
            PendingWrite::Delete(id) => {
                if !upserts.is_empty() {
                    vt.engine.upsert_batch_live(std::mem::take(&mut upserts))?;
                }
                deletes.push(id);
            }
        }
    }
    if !deletes.is_empty() {
        vt.engine.delete_batch_live(&deletes)?;
    }
    if !upserts.is_empty() {
        vt.engine.upsert_batch_live(upserts)?;
    }
    Ok(())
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

        if !vt.engine.mapper().is_plain() {
            set_vtab_err(
                a,
                vtab,
                "this index maps its own field names; write to it over HTTP or with a client library",
            );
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
        let new_id = (a.value_int64)(new_id_val);
        if new_id < 0 {
            set_vtab_err(a, vtab, "talonsearch rowid must be non-negative");
            return SQLITE_CONSTRAINT;
        }
        if !old_is_null {
            let old_id = (a.value_int64)(*argv);
            if old_id >= 0 && old_id != new_id {
                if vt.in_tx {
                    vt.pending.push(PendingWrite::Delete(old_id as u64));
                } else if let Err(e) = vt.engine.delete_live(old_id as u64) {
                    set_vtab_err(a, vtab, &e.to_string());
                    return SQLITE_ERROR;
                }
            }
        }

        let col_val = |col_idx: c_int| -> *mut sqlite3_value {
            let arg_idx = 2 + col_idx;
            if arg_idx < argc {
                *argv.offset(arg_idx as isize)
            } else {
                ptr::null_mut()
            }
        };

        let tenant_id = match val_to_opt_u32_write(a, col_val(COL_TENANT_ID)) {
            Ok(v) => v,
            Err(msg) => {
                set_vtab_err(a, vtab, msg);
                return SQLITE_CONSTRAINT;
            }
        };
        let year = match val_to_opt_u32_write(a, col_val(COL_YEAR)) {
            Ok(v) => v,
            Err(msg) => {
                set_vtab_err(a, vtab, msg);
                return SQLITE_CONSTRAINT;
            }
        };
        let doc = DocInput {
            id: new_id as u64,
            title: val_to_string(a, col_val(COL_TITLE)),
            code: val_to_string(a, col_val(COL_CODE)),
            body: val_to_string(a, col_val(COL_BODY)),
            tenant_id,
            category: val_to_string(a, col_val(COL_CATEGORY)),
            status: val_to_string(a, col_val(COL_STATUS)),
            year,
            ..DocInput::default()
        };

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
        vt.pending.clear();
        vt.savepoints.clear();
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_sync(_vtab: *mut sqlite3_vtab) -> c_int {
    // Defer flushing until `x_commit` so an abort during another attached database's `x_sync`
    // can cleanly roll back via `x_rollback` without leaking uncommitted writes.
    SQLITE_OK
}

unsafe extern "C" fn x_commit(vtab: *mut sqlite3_vtab) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(a) = api() else {
            return SQLITE_ERROR;
        };
        let vt = &mut *vtab.cast::<TalonVtab>();
        vt.in_tx = false;
        vt.savepoints.clear();
        if let Err(e) = flush_vtab_writes(vt) {
            set_vtab_err(a, vtab, &e.to_string());
            return SQLITE_ERROR;
        }
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_rollback(vtab: *mut sqlite3_vtab) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let vt = &mut *vtab.cast::<TalonVtab>();
        vt.in_tx = false;
        vt.pending.clear();
        vt.savepoints.clear();
        SQLITE_OK
    }))
    .unwrap_or(SQLITE_ERROR)
}

unsafe extern "C" fn x_savepoint(vtab: *mut sqlite3_vtab, id: c_int) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let vt = &mut *vtab.cast::<TalonVtab>();
        vt.savepoints.retain(|&(sp, _)| sp < id);
        vt.savepoints.push((id, vt.pending.len()));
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
        if let Some(&(_, len)) = vt.savepoints.iter().find(|&&(sp, _)| sp == id) {
            vt.pending.truncate(len);
            vt.savepoints.retain(|&(sp, _)| sp <= id);
        }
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
