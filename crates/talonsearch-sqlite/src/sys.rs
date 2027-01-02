//! Minimal, ABI-frozen `sqlite3ext.h` / `sqlite3.h` C-ABI definitions for a zero-dependency
//! loadable SQLite virtual-table extension (works across SQLite 3.10+ on Linux, macOS, Windows).
#![allow(
    non_camel_case_types,
    non_snake_case,
    dead_code,
    missing_debug_implementations,
    unreachable_pub
)]

use std::ffi::{c_char, c_double, c_int, c_uchar, c_void};

pub type sqlite3 = c_void;
pub type sqlite3_context = c_void;
pub type sqlite3_value = c_void;
pub type sqlite3_int64 = i64;
pub type sqlite3_uint64 = u64;

pub const SQLITE_OK: c_int = 0;
/// As `SQLITE_OK`, and the library stays loaded. Since SQLite 3.14.
pub const SQLITE_OK_LOAD_PERMANENTLY: c_int = 256;
pub const SQLITE_ERROR: c_int = 1;
pub const SQLITE_NOMEM: c_int = 7;
pub const SQLITE_READONLY: c_int = 8;
pub const SQLITE_CONSTRAINT: c_int = 19;

pub const SQLITE_INTEGER: c_int = 1;
pub const SQLITE_FLOAT: c_int = 2;
pub const SQLITE_TEXT: c_int = 3;
pub const SQLITE_BLOB: c_int = 4;
pub const SQLITE_NULL: c_int = 5;
pub const SQLITE_UTF8: c_int = 1;

pub const SQLITE_INDEX_SCAN_UNIQUE: c_int = 1;

pub const SQLITE_INDEX_CONSTRAINT_EQ: c_uchar = 2;
pub const SQLITE_INDEX_CONSTRAINT_GT: c_uchar = 4;
pub const SQLITE_INDEX_CONSTRAINT_LE: c_uchar = 8;
pub const SQLITE_INDEX_CONSTRAINT_LT: c_uchar = 16;
pub const SQLITE_INDEX_CONSTRAINT_GE: c_uchar = 32;
pub const SQLITE_INDEX_CONSTRAINT_MATCH: c_uchar = 64;
pub const SQLITE_INDEX_CONSTRAINT_ISNOTNULL: c_uchar = 70;
pub const SQLITE_INDEX_CONSTRAINT_ISNULL: c_uchar = 71;
pub const SQLITE_INDEX_CONSTRAINT_LIMIT: c_uchar = 73;
pub const SQLITE_INDEX_CONSTRAINT_OFFSET: c_uchar = 74;

pub type DestructorFn = Option<unsafe extern "C" fn(*mut c_void)>;

/// SQLite's `SQLITE_TRANSIENT` sentinel (`(sqlite3_destructor_type)-1`), instructing SQLite to
/// copy returned string/blob buffers immediately.
#[inline]
#[expect(unsafe_code, reason = "SQLite C-ABI sentinel pointer value -1")]
pub fn sqlite_transient() -> DestructorFn {
    unsafe { std::mem::transmute::<isize, DestructorFn>(-1isize) }
}

/// Prefix of `struct sqlite3_api_routines` from `sqlite3ext.h` (ABI-frozen since SQLite 3.0).
/// Unused function slots are typed as `*const c_void` while preserving exact pointer-slot offsets.
#[repr(C)]
pub struct sqlite3_api_routines {
    pub aggregate_context: *const c_void,      // 0
    pub aggregate_count: *const c_void,        // 1
    pub bind_blob: *const c_void,              // 2
    pub bind_double: *const c_void,            // 3
    pub bind_int: *const c_void,               // 4
    pub bind_int64: *const c_void,             // 5
    pub bind_null: *const c_void,              // 6
    pub bind_parameter_count: *const c_void,   // 7
    pub bind_parameter_index: *const c_void,   // 8
    pub bind_parameter_name: *const c_void,    // 9
    pub bind_text: *const c_void,              // 10
    pub bind_text16: *const c_void,            // 11
    pub bind_value: *const c_void,             // 12
    pub busy_handler: *const c_void,           // 13
    pub busy_timeout: *const c_void,           // 14
    pub changes: *const c_void,                // 15
    pub close: *const c_void,                  // 16
    pub collation_needed: *const c_void,       // 17
    pub collation_needed16: *const c_void,     // 18
    pub column_blob: *const c_void,            // 19
    pub column_bytes: *const c_void,           // 20
    pub column_bytes16: *const c_void,         // 21
    pub column_count: *const c_void,           // 22
    pub column_database_name: *const c_void,   // 23
    pub column_database_name16: *const c_void, // 24
    pub column_decltype: *const c_void,        // 25
    pub column_decltype16: *const c_void,      // 26
    pub column_double: *const c_void,          // 27
    pub column_int: *const c_void,             // 28
    pub column_int64: *const c_void,           // 29
    pub column_name: *const c_void,            // 30
    pub column_name16: *const c_void,          // 31
    pub column_origin_name: *const c_void,     // 32
    pub column_origin_name16: *const c_void,   // 33
    pub column_table_name: *const c_void,      // 34
    pub column_table_name16: *const c_void,    // 35
    pub column_text: *const c_void,            // 36
    pub column_text16: *const c_void,          // 37
    pub column_type: *const c_void,            // 38
    pub column_value: *const c_void,           // 39
    pub commit_hook: *const c_void,            // 40
    pub complete: *const c_void,               // 41
    pub complete16: *const c_void,             // 42
    pub create_collation: *const c_void,       // 43
    pub create_collation16: *const c_void,     // 44
    pub create_function: unsafe extern "C" fn(
        *mut sqlite3,
        *const c_char,
        c_int,
        c_int,
        *mut c_void,
        Option<unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value)>,
        Option<unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value)>,
        Option<unsafe extern "C" fn(*mut sqlite3_context)>,
    ) -> c_int, // 45
    pub create_function16: *const c_void,      // 46
    pub create_module: unsafe extern "C" fn(
        *mut sqlite3,
        *const c_char,
        *const sqlite3_module,
        *mut c_void,
    ) -> c_int, // 47
    pub data_count: *const c_void,             // 48
    pub db_handle: *const c_void,              // 49
    pub declare_vtab: unsafe extern "C" fn(*mut sqlite3, *const c_char) -> c_int, // 50
    pub enable_shared_cache: *const c_void,    // 51
    pub errcode: *const c_void,                // 52
    pub errmsg: *const c_void,                 // 53
    pub errmsg16: *const c_void,               // 54
    pub exec: *const c_void,                   // 55
    pub expired: *const c_void,                // 56
    pub finalize: *const c_void,               // 57
    pub free: unsafe extern "C" fn(*mut c_void), // 58
    pub free_table: *const c_void,             // 59
    pub get_autocommit: *const c_void,         // 60
    pub get_auxdata: *const c_void,            // 61
    pub get_table: *const c_void,              // 62
    pub global_recover: *const c_void,         // 63
    pub interruptx: *const c_void,             // 64
    pub last_insert_rowid: *const c_void,      // 65
    pub libversion: *const c_void,             // 66
    pub libversion_number: unsafe extern "C" fn() -> c_int, // 67
    pub malloc: unsafe extern "C" fn(c_int) -> *mut c_void, // 68
    pub mprintf: *const c_void,                // 69
    pub open: *const c_void,                   // 70
    pub open16: *const c_void,                 // 71
    pub prepare: *const c_void,                // 72
    pub prepare16: *const c_void,              // 73
    pub profile: *const c_void,                // 74
    pub progress_handler: *const c_void,       // 75
    pub realloc: *const c_void,                // 76
    pub reset: *const c_void,                  // 77
    pub result_blob: *const c_void,            // 78
    pub result_double: unsafe extern "C" fn(*mut sqlite3_context, c_double), // 79
    pub result_error: unsafe extern "C" fn(*mut sqlite3_context, *const c_char, c_int), // 80
    pub result_error16: *const c_void,         // 81
    pub result_int: unsafe extern "C" fn(*mut sqlite3_context, c_int), // 82
    pub result_int64: unsafe extern "C" fn(*mut sqlite3_context, sqlite3_int64), // 83
    pub result_null: unsafe extern "C" fn(*mut sqlite3_context), // 84
    pub result_text: unsafe extern "C" fn(*mut sqlite3_context, *const c_char, c_int, DestructorFn), // 85
    pub result_text16: *const c_void,         // 86
    pub result_text16be: *const c_void,       // 87
    pub result_text16le: *const c_void,       // 88
    pub result_value: *const c_void,          // 89
    pub rollback_hook: *const c_void,         // 90
    pub set_authorizer: *const c_void,        // 91
    pub set_auxdata: *const c_void,           // 92
    pub xsnprintf: *const c_void,             // 93
    pub step: *const c_void,                  // 94
    pub table_column_metadata: *const c_void, // 95
    pub thread_cleanup: *const c_void,        // 96
    pub total_changes: *const c_void,         // 97
    pub trace: *const c_void,                 // 98
    pub transfer_bindings: *const c_void,     // 99
    pub update_hook: *const c_void,           // 100
    pub user_data: *const c_void,             // 101
    pub value_blob: *const c_void,            // 102
    pub value_bytes: unsafe extern "C" fn(*mut sqlite3_value) -> c_int, // 103
    pub value_bytes16: *const c_void,         // 104
    pub value_double: unsafe extern "C" fn(*mut sqlite3_value) -> c_double, // 105
    pub value_int: unsafe extern "C" fn(*mut sqlite3_value) -> c_int, // 106
    pub value_int64: unsafe extern "C" fn(*mut sqlite3_value) -> sqlite3_int64, // 107
    pub value_numeric_type: unsafe extern "C" fn(*mut sqlite3_value) -> c_int, // 108
    pub value_text: unsafe extern "C" fn(*mut sqlite3_value) -> *const c_uchar, // 109
    pub value_text16: *const c_void,          // 110
    pub value_text16be: *const c_void,        // 111
    pub value_text16le: *const c_void,        // 112
    pub value_type: unsafe extern "C" fn(*mut sqlite3_value) -> c_int, // 113
}

/// The right side of a comparison, when SQLite knows it while planning a search.
pub type VtabRhsValue =
    unsafe extern "C" fn(*mut sqlite3_index_info, c_int, *mut *mut sqlite3_value) -> c_int;
/// Its place in `sqlite3_api_routines` from SQLite 3.38 on.
pub const VTAB_RHS_VALUE: usize = 257;

/// The functions for virtual tables since SQLite 3.22.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VtabMore {
    /// Whether `xColumn` is asked for a column that the statement does not change.
    pub is_asked: unsafe extern "C" fn(*mut sqlite3_context) -> c_int,
    /// Whether a value in `xUpdate` is one that `xColumn` then did not give.
    pub is_kept: unsafe extern "C" fn(*mut sqlite3_value) -> c_int,
    /// The name of the collation that a constraint compares with.
    pub collation: unsafe extern "C" fn(*mut sqlite3_index_info, c_int) -> *const c_char,
}

impl VtabMore {
    const SINCE: c_int = 3_022_000;
    /// The place of the first in `sqlite3_api_routines`. The others follow it.
    const SLOT: usize = 222;

    /// `None` before SQLite 3.22, whose table of functions ends earlier.
    #[expect(unsafe_code, reason = "reads slots that the version of SQLite is known to have")]
    pub unsafe fn of(api: *const sqlite3_api_routines) -> Option<Self> {
        if ((*api).libversion_number)() < Self::SINCE {
            return None;
        }
        Some(api.cast::<usize>().add(Self::SLOT).cast::<Self>().read())
    }
}

#[repr(C)]
pub struct sqlite3_vtab {
    pub pModule: *const sqlite3_module,
    pub nRef: c_int,
    pub zErrMsg: *mut c_char,
}

#[repr(C)]
pub struct sqlite3_vtab_cursor {
    pub pVtab: *mut sqlite3_vtab,
}

#[repr(C)]
pub struct sqlite3_index_constraint {
    pub iColumn: c_int,
    pub op: c_uchar,
    pub usable: c_uchar,
    pub iTermOffset: c_int,
}

#[repr(C)]
pub struct sqlite3_index_orderby {
    pub iColumn: c_int,
    pub desc: c_uchar,
}

#[repr(C)]
pub struct sqlite3_index_constraint_usage {
    pub argvIndex: c_int,
    pub omit: c_uchar,
}

#[repr(C)]
pub struct sqlite3_index_info {
    pub nConstraint: c_int,
    pub aConstraint: *mut sqlite3_index_constraint,
    pub nOrderBy: c_int,
    pub aOrderBy: *mut sqlite3_index_orderby,
    pub aConstraintUsage: *mut sqlite3_index_constraint_usage,
    pub idxNum: c_int,
    pub idxStr: *mut c_char,
    pub needToFreeIdxStr: c_int,
    pub orderByConsumed: c_int,
    pub estimatedCost: c_double,
    pub estimatedRows: sqlite3_int64,
    pub idxFlags: c_int,
    pub colUsed: sqlite3_uint64,
}

#[repr(C)]
pub struct sqlite3_module {
    pub iVersion: c_int,
    pub xCreate: Option<
        unsafe extern "C" fn(
            *mut sqlite3,
            *mut c_void,
            c_int,
            *const *const c_char,
            *mut *mut sqlite3_vtab,
            *mut *mut c_char,
        ) -> c_int,
    >,
    pub xConnect: Option<
        unsafe extern "C" fn(
            *mut sqlite3,
            *mut c_void,
            c_int,
            *const *const c_char,
            *mut *mut sqlite3_vtab,
            *mut *mut c_char,
        ) -> c_int,
    >,
    pub xBestIndex:
        Option<unsafe extern "C" fn(*mut sqlite3_vtab, *mut sqlite3_index_info) -> c_int>,
    pub xDisconnect: Option<unsafe extern "C" fn(*mut sqlite3_vtab) -> c_int>,
    pub xDestroy: Option<unsafe extern "C" fn(*mut sqlite3_vtab) -> c_int>,
    pub xOpen:
        Option<unsafe extern "C" fn(*mut sqlite3_vtab, *mut *mut sqlite3_vtab_cursor) -> c_int>,
    pub xClose: Option<unsafe extern "C" fn(*mut sqlite3_vtab_cursor) -> c_int>,
    pub xFilter: Option<
        unsafe extern "C" fn(
            *mut sqlite3_vtab_cursor,
            c_int,
            *const c_char,
            c_int,
            *mut *mut sqlite3_value,
        ) -> c_int,
    >,
    pub xNext: Option<unsafe extern "C" fn(*mut sqlite3_vtab_cursor) -> c_int>,
    pub xEof: Option<unsafe extern "C" fn(*mut sqlite3_vtab_cursor) -> c_int>,
    pub xColumn: Option<
        unsafe extern "C" fn(*mut sqlite3_vtab_cursor, *mut sqlite3_context, c_int) -> c_int,
    >,
    pub xRowid: Option<unsafe extern "C" fn(*mut sqlite3_vtab_cursor, *mut sqlite3_int64) -> c_int>,
    pub xUpdate: Option<
        unsafe extern "C" fn(
            *mut sqlite3_vtab,
            c_int,
            *mut *mut sqlite3_value,
            *mut sqlite3_int64,
        ) -> c_int,
    >,
    pub xBegin: Option<unsafe extern "C" fn(*mut sqlite3_vtab) -> c_int>,
    pub xSync: Option<unsafe extern "C" fn(*mut sqlite3_vtab) -> c_int>,
    pub xCommit: Option<unsafe extern "C" fn(*mut sqlite3_vtab) -> c_int>,
    pub xRollback: Option<unsafe extern "C" fn(*mut sqlite3_vtab) -> c_int>,
    pub xFindFunction: Option<
        unsafe extern "C" fn(
            *mut sqlite3_vtab,
            c_int,
            *const c_char,
            *mut Option<unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value)>,
            *mut *mut c_void,
        ) -> c_int,
    >,
    pub xRename: Option<unsafe extern "C" fn(*mut sqlite3_vtab, *const c_char) -> c_int>,
    pub xSavepoint: Option<unsafe extern "C" fn(*mut sqlite3_vtab, c_int) -> c_int>,
    pub xRelease: Option<unsafe extern "C" fn(*mut sqlite3_vtab, c_int) -> c_int>,
    pub xRollbackTo: Option<unsafe extern "C" fn(*mut sqlite3_vtab, c_int) -> c_int>,
    pub xShadowName: Option<unsafe extern "C" fn(*const c_char) -> c_int>,
}

// `sqlite3_module` contains only immutable function pointers and is safe to share globally.
#[expect(unsafe_code, reason = "static read-only SQLite module vtable")]
unsafe impl Sync for sqlite3_module {}
