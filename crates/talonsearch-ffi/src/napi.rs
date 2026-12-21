//! Zero-dependency Node-API v8 entrypoint embedded inside `libtalonsearch_ffi`.
//!
//! Symbols are resolved dynamically from the host Node.js process (`dlsym` on Unix,
//! `GetProcAddress` on Windows) only when Node.js calls `napi_register_module_v1`, so the
//! shared library links against zero Node.js libraries and continues to load identically via
//! `bun:ffi` (`dlopen`) across Linux, macOS, and Windows.

#![expect(unsafe_code, reason = "Node-API C-ABI bindings dynamically resolved from host process")]
#![expect(clippy::borrow_as_ptr, reason = "Node-API C-ABI out-parameters take raw pointers")]

use crate::{
    talon_build_and_open, talon_close, talon_create_empty, talon_exec_json, talon_free_str,
    talon_last_error, talon_open, talon_open_read_only_live, talon_search_fast,
};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::ptr;
use std::sync::OnceLock;
use talonsearch_core::TalonEngine;

type NapiEnv = *mut c_void;
type NapiValue = *mut c_void;
type NapiCallbackInfo = *mut c_void;
type NapiStatus = c_int;
type NapiCallback = unsafe extern "C" fn(NapiEnv, NapiCallbackInfo) -> NapiValue;

const NAPI_OK: NapiStatus = 0;
const NAPI_AUTO_LENGTH: usize = usize::MAX;
const NAPI_UNDEFINED: c_int = 0;
const NAPI_NULL: c_int = 1;
const NAPI_STRING: c_int = 4;

#[derive(Clone, Copy)]
struct NapiFns {
    create_function: unsafe extern "C" fn(
        NapiEnv,
        *const c_char,
        usize,
        NapiCallback,
        *mut c_void,
        *mut NapiValue,
    ) -> NapiStatus,
    set_named_property:
        unsafe extern "C" fn(NapiEnv, NapiValue, *const c_char, NapiValue) -> NapiStatus,
    get_cb_info: unsafe extern "C" fn(
        NapiEnv,
        NapiCallbackInfo,
        *mut usize,
        *mut NapiValue,
        *mut NapiValue,
        *mut *mut c_void,
    ) -> NapiStatus,
    get_value_string_utf8:
        unsafe extern "C" fn(NapiEnv, NapiValue, *mut c_char, usize, *mut usize) -> NapiStatus,
    get_value_uint32: unsafe extern "C" fn(NapiEnv, NapiValue, *mut u32) -> NapiStatus,
    get_value_bigint_uint64:
        unsafe extern "C" fn(NapiEnv, NapiValue, *mut u64, *mut bool) -> NapiStatus,
    create_bigint_uint64: unsafe extern "C" fn(NapiEnv, u64, *mut NapiValue) -> NapiStatus,
    create_uint32: unsafe extern "C" fn(NapiEnv, u32, *mut NapiValue) -> NapiStatus,
    create_string_utf8:
        unsafe extern "C" fn(NapiEnv, *const c_char, usize, *mut NapiValue) -> NapiStatus,
    get_undefined: unsafe extern "C" fn(NapiEnv, *mut NapiValue) -> NapiStatus,
    get_null: unsafe extern "C" fn(NapiEnv, *mut NapiValue) -> NapiStatus,
    typeof_value: unsafe extern "C" fn(NapiEnv, NapiValue, *mut c_int) -> NapiStatus,
    get_typedarray_info: unsafe extern "C" fn(
        NapiEnv,
        NapiValue,
        *mut c_int,
        *mut usize,
        *mut *mut c_void,
        *mut NapiValue,
        *mut usize,
    ) -> NapiStatus,
    throw_error: unsafe extern "C" fn(NapiEnv, *const c_char, *const c_char) -> NapiStatus,
}

static NAPI: OnceLock<NapiFns> = OnceLock::new();

#[cfg(unix)]
unsafe fn lookup_symbol(name: &CStr) -> *mut c_void {
    extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    #[cfg(target_os = "macos")]
    const RTLD_DEFAULT: *mut c_void = (-2isize) as *mut c_void;
    #[cfg(not(target_os = "macos"))]
    const RTLD_DEFAULT: *mut c_void = ptr::null_mut();
    dlsym(RTLD_DEFAULT, name.as_ptr())
}

#[cfg(windows)]
unsafe fn lookup_symbol(name: &CStr) -> *mut c_void {
    extern "system" {
        fn GetModuleHandleA(module_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, proc_name: *const c_char) -> *mut c_void;
    }
    let host = GetModuleHandleA(ptr::null());
    if host.is_null() {
        return ptr::null_mut();
    }
    GetProcAddress(host, name.as_ptr())
}

macro_rules! load_sym {
    ($name:literal, $ty:ty) => {{
        let sym = lookup_symbol($name);
        if sym.is_null() {
            return None;
        }
        std::mem::transmute::<*mut c_void, $ty>(sym)
    }};
}

unsafe fn init_napi_fns() -> Option<&'static NapiFns> {
    if let Some(fns) = NAPI.get() {
        return Some(fns);
    }
    let fns = NapiFns {
        create_function: load_sym!(
            c"napi_create_function",
            unsafe extern "C" fn(
                NapiEnv,
                *const c_char,
                usize,
                NapiCallback,
                *mut c_void,
                *mut NapiValue,
            ) -> NapiStatus
        ),
        set_named_property: load_sym!(
            c"napi_set_named_property",
            unsafe extern "C" fn(NapiEnv, NapiValue, *const c_char, NapiValue) -> NapiStatus
        ),
        get_cb_info: load_sym!(
            c"napi_get_cb_info",
            unsafe extern "C" fn(
                NapiEnv,
                NapiCallbackInfo,
                *mut usize,
                *mut NapiValue,
                *mut NapiValue,
                *mut *mut c_void,
            ) -> NapiStatus
        ),
        get_value_string_utf8: load_sym!(
            c"napi_get_value_string_utf8",
            unsafe extern "C" fn(NapiEnv, NapiValue, *mut c_char, usize, *mut usize) -> NapiStatus
        ),
        get_value_uint32: load_sym!(
            c"napi_get_value_uint32",
            unsafe extern "C" fn(NapiEnv, NapiValue, *mut u32) -> NapiStatus
        ),
        get_value_bigint_uint64: load_sym!(
            c"napi_get_value_bigint_uint64",
            unsafe extern "C" fn(NapiEnv, NapiValue, *mut u64, *mut bool) -> NapiStatus
        ),
        create_bigint_uint64: load_sym!(
            c"napi_create_bigint_uint64",
            unsafe extern "C" fn(NapiEnv, u64, *mut NapiValue) -> NapiStatus
        ),
        create_uint32: load_sym!(
            c"napi_create_uint32",
            unsafe extern "C" fn(NapiEnv, u32, *mut NapiValue) -> NapiStatus
        ),
        create_string_utf8: load_sym!(
            c"napi_create_string_utf8",
            unsafe extern "C" fn(NapiEnv, *const c_char, usize, *mut NapiValue) -> NapiStatus
        ),
        get_undefined: load_sym!(
            c"napi_get_undefined",
            unsafe extern "C" fn(NapiEnv, *mut NapiValue) -> NapiStatus
        ),
        get_null: load_sym!(
            c"napi_get_null",
            unsafe extern "C" fn(NapiEnv, *mut NapiValue) -> NapiStatus
        ),
        typeof_value: load_sym!(
            c"napi_typeof",
            unsafe extern "C" fn(NapiEnv, NapiValue, *mut c_int) -> NapiStatus
        ),
        get_typedarray_info: load_sym!(
            c"napi_get_typedarray_info",
            unsafe extern "C" fn(
                NapiEnv,
                NapiValue,
                *mut c_int,
                *mut usize,
                *mut *mut c_void,
                *mut NapiValue,
                *mut usize,
            ) -> NapiStatus
        ),
        throw_error: load_sym!(
            c"napi_throw_error",
            unsafe extern "C" fn(NapiEnv, *const c_char, *const c_char) -> NapiStatus
        ),
    };
    let _ = NAPI.set(fns);
    NAPI.get()
}

unsafe fn fns() -> &'static NapiFns {
    NAPI.get().expect("napi initialized")
}

unsafe fn throw_msg(env: NapiEnv, msg: &str) -> NapiValue {
    let clean =
        CString::new(msg.replace('\0', " ")).unwrap_or_else(|_| c"talonsearch error".to_owned());
    (fns().throw_error)(env, ptr::null(), clean.as_ptr());
    ptr::null_mut()
}

unsafe fn get_args<const N: usize>(
    env: NapiEnv,
    info: NapiCallbackInfo,
) -> Option<([NapiValue; N], usize)> {
    let mut argv = [ptr::null_mut(); N];
    let mut argc = N;
    if (fns().get_cb_info)(
        env,
        info,
        &mut argc,
        argv.as_mut_ptr(),
        ptr::null_mut(),
        ptr::null_mut(),
    ) != NAPI_OK
    {
        return None;
    }
    Some((argv, argc))
}

unsafe fn read_cstring(env: NapiEnv, val: NapiValue) -> Option<CString> {
    let mut ty = 0;
    if (fns().typeof_value)(env, val, &mut ty) != NAPI_OK || ty != NAPI_STRING {
        return None;
    }
    let mut len = 0usize;
    if (fns().get_value_string_utf8)(env, val, ptr::null_mut(), 0, &mut len) != NAPI_OK {
        return None;
    }
    let mut buf = vec![0u8; len + 1];
    let mut written = 0usize;
    if (fns().get_value_string_utf8)(
        env,
        val,
        buf.as_mut_ptr().cast::<c_char>(),
        buf.len(),
        &mut written,
    ) != NAPI_OK
    {
        return None;
    }
    buf.truncate(written);
    CString::new(buf).ok()
}

unsafe fn read_optional_cstring(env: NapiEnv, val: NapiValue) -> Option<CString> {
    if val.is_null() {
        return None;
    }
    let mut ty = 0;
    if (fns().typeof_value)(env, val, &mut ty) != NAPI_OK || ty == NAPI_NULL || ty == NAPI_UNDEFINED
    {
        return None;
    }
    read_cstring(env, val)
}

unsafe fn read_u32(env: NapiEnv, val: NapiValue) -> Option<u32> {
    let mut out = 0u32;
    ((fns().get_value_uint32)(env, val, &mut out) == NAPI_OK).then_some(out)
}

unsafe fn read_handle(env: NapiEnv, val: NapiValue) -> *mut TalonEngine {
    let mut raw = 0u64;
    let mut lossless = false;
    if (fns().get_value_bigint_uint64)(env, val, &mut raw, &mut lossless) != NAPI_OK {
        return ptr::null_mut();
    }
    raw as usize as *mut TalonEngine
}

unsafe fn return_handle(env: NapiEnv, h: *mut TalonEngine) -> NapiValue {
    let mut out = ptr::null_mut();
    let _ = (fns().create_bigint_uint64)(env, h as usize as u64, &mut out);
    out
}

unsafe extern "C" fn cb_create_empty(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Some((argv, argc)) = get_args::<2>(env, info) else {
        return throw_msg(env, "createEmpty: invalid arguments");
    };
    let Some(dir) = (argc >= 1).then(|| read_cstring(env, argv[0])).flatten() else {
        return throw_msg(env, "createEmpty: indexDir must be a string");
    };
    let schema = (argc >= 2).then(|| read_optional_cstring(env, argv[1])).flatten();
    let s_ptr = schema.as_ref().map_or(ptr::null(), |s| s.as_ptr());
    return_handle(env, talon_create_empty(dir.as_ptr(), s_ptr))
}

unsafe extern "C" fn cb_build_and_open(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Some((argv, argc)) = get_args::<4>(env, info) else {
        return throw_msg(env, "buildAndOpen: invalid arguments");
    };
    let Some(jsonl) = (argc >= 1).then(|| read_cstring(env, argv[0])).flatten() else {
        return throw_msg(env, "buildAndOpen: jsonlPath must be a string");
    };
    let Some(dir) = (argc >= 2).then(|| read_cstring(env, argv[1])).flatten() else {
        return throw_msg(env, "buildAndOpen: indexDir must be a string");
    };
    let schema = (argc >= 3).then(|| read_optional_cstring(env, argv[2])).flatten();
    let threads = (argc >= 4).then(|| read_u32(env, argv[3])).flatten().unwrap_or(4);
    let s_ptr = schema.as_ref().map_or(ptr::null(), |s| s.as_ptr());
    return_handle(env, talon_build_and_open(jsonl.as_ptr(), dir.as_ptr(), s_ptr, threads))
}

unsafe extern "C" fn cb_open(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Some((argv, argc)) = get_args::<1>(env, info) else {
        return throw_msg(env, "open: invalid arguments");
    };
    let Some(dir) = (argc >= 1).then(|| read_cstring(env, argv[0])).flatten() else {
        return throw_msg(env, "open: indexDir must be a string");
    };
    return_handle(env, talon_open(dir.as_ptr()))
}

unsafe extern "C" fn cb_open_read_only_live(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Some((argv, argc)) = get_args::<1>(env, info) else {
        return throw_msg(env, "openReadOnlyLive: invalid arguments");
    };
    let Some(dir) = (argc >= 1).then(|| read_cstring(env, argv[0])).flatten() else {
        return throw_msg(env, "openReadOnlyLive: indexDir must be a string");
    };
    return_handle(env, talon_open_read_only_live(dir.as_ptr()))
}

unsafe extern "C" fn cb_search_fast(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Some((argv, argc)) = get_args::<12>(env, info) else {
        return throw_msg(env, "searchFast: invalid arguments");
    };
    if argc < 12 {
        return throw_msg(env, "searchFast: expected 12 arguments");
    }
    let handle = read_handle(env, argv[0]);
    let Some(query) = read_cstring(env, argv[1]) else {
        return throw_msg(env, "searchFast: query must be a string");
    };
    let limit = read_u32(env, argv[2]).unwrap_or(20);
    let flags = read_u32(env, argv[3]).unwrap_or(0);
    let tenant_id = read_u32(env, argv[4]).unwrap_or(0);
    let year_min = read_u32(env, argv[5]).unwrap_or(0);
    let year_max = read_u32(env, argv[6]).unwrap_or(0);
    let status = read_optional_cstring(env, argv[7]);
    let category = read_optional_cstring(env, argv[8]);

    let (mut ids_len, mut scores_len, mut total_len) = (0usize, 0usize, 0usize);
    let (mut ids_ptr, mut scores_ptr, mut total_ptr) =
        (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
    if (fns().get_typedarray_info)(
        env,
        argv[9],
        ptr::null_mut(),
        &mut ids_len,
        &mut ids_ptr,
        ptr::null_mut(),
        ptr::null_mut(),
    ) != NAPI_OK
        || (fns().get_typedarray_info)(
            env,
            argv[10],
            ptr::null_mut(),
            &mut scores_len,
            &mut scores_ptr,
            ptr::null_mut(),
            ptr::null_mut(),
        ) != NAPI_OK
        || (fns().get_typedarray_info)(
            env,
            argv[11],
            ptr::null_mut(),
            &mut total_len,
            &mut total_ptr,
            ptr::null_mut(),
            ptr::null_mut(),
        ) != NAPI_OK
    {
        return throw_msg(env, "searchFast: output buffers must be typed arrays");
    }
    let lim = (limit as usize).clamp(1, 256);
    if ids_len < lim || scores_len < lim || total_len < 1 {
        return throw_msg(env, "searchFast: output typed arrays are too small");
    }

    let count = talon_search_fast(
        handle,
        query.as_ptr(),
        limit,
        flags,
        tenant_id,
        year_min,
        year_max,
        status.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
        category.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
        ids_ptr.cast::<u64>(),
        scores_ptr.cast::<f32>(),
        total_ptr.cast::<u64>(),
    );
    let mut out = ptr::null_mut();
    let _ = (fns().create_uint32)(env, count, &mut out);
    out
}

unsafe extern "C" fn cb_exec_json(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let Some((argv, argc)) = get_args::<2>(env, info) else {
        return throw_msg(env, "execJson: invalid arguments");
    };
    if argc < 2 {
        return throw_msg(env, "execJson: expected handle and JSON string");
    }
    let handle = read_handle(env, argv[0]);
    let Some(cmd) = read_cstring(env, argv[1]) else {
        return throw_msg(env, "execJson: command must be a string");
    };
    let raw_ptr = talon_exec_json(handle, cmd.as_ptr());
    if raw_ptr.is_null() {
        let mut null_val = ptr::null_mut();
        let _ = (fns().get_null)(env, &mut null_val);
        return null_val;
    }
    let slice = CStr::from_ptr(raw_ptr).to_bytes();
    let mut out = ptr::null_mut();
    let _ = (fns().create_string_utf8)(env, slice.as_ptr().cast::<c_char>(), slice.len(), &mut out);
    talon_free_str(raw_ptr);
    out
}

unsafe extern "C" fn cb_close(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    if let Some((argv, argc)) = get_args::<1>(env, info) {
        if argc >= 1 {
            talon_close(read_handle(env, argv[0]));
        }
    }
    let mut undef = ptr::null_mut();
    let _ = (fns().get_undefined)(env, &mut undef);
    undef
}

unsafe extern "C" fn cb_last_error(env: NapiEnv, _info: NapiCallbackInfo) -> NapiValue {
    let err_ptr = talon_last_error();
    if err_ptr.is_null() {
        let mut null_val = ptr::null_mut();
        let _ = (fns().get_null)(env, &mut null_val);
        return null_val;
    }
    let bytes = CStr::from_ptr(err_ptr).to_bytes();
    let mut out = ptr::null_mut();
    let _ = (fns().create_string_utf8)(env, bytes.as_ptr().cast::<c_char>(), bytes.len(), &mut out);
    out
}

/// Node-API v8 module registration symbol discovered by `process.dlopen` in Node.js.
///
/// # Safety
/// Must only be called by a Node-API v8+ host (`process.dlopen`) with valid `env` and `exports` handles.
#[no_mangle]
pub unsafe extern "C" fn napi_register_module_v1(env: NapiEnv, exports: NapiValue) -> NapiValue {
    let Some(api) = init_napi_fns() else {
        return exports;
    };
    let bindings: [(&CStr, NapiCallback); 8] = [
        (c"createEmpty", cb_create_empty),
        (c"buildAndOpen", cb_build_and_open),
        (c"open", cb_open),
        (c"openReadOnlyLive", cb_open_read_only_live),
        (c"searchFast", cb_search_fast),
        (c"execJson", cb_exec_json),
        (c"close", cb_close),
        (c"lastError", cb_last_error),
    ];
    for (name, cb) in bindings {
        let mut func = ptr::null_mut();
        if (api.create_function)(
            env,
            name.as_ptr(),
            NAPI_AUTO_LENGTH,
            cb,
            ptr::null_mut(),
            &mut func,
        ) == NAPI_OK
        {
            let _ = (api.set_named_property)(env, exports, name.as_ptr(), func);
        }
    }
    exports
}
