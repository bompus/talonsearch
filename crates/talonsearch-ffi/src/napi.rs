//! Zero-dependency Node-API v8 entrypoint embedded inside `libtalonsearch_ffi`.
//!
//! Symbols are resolved dynamically from the host Node.js process (`dlsym` on Unix,
//! `GetProcAddress` on Windows) only when Node.js calls `napi_register_module_v1`, so the
//! shared library links against zero Node.js libraries and continues to load identically via
//! `bun:ffi` (`dlopen`) across Linux, macOS, and Windows.
//!
//! Safety guarantees across the JS/Node boundary:
//! - Engine handles are opaque `napi_external` values wrapping `RwLock<Option<TalonEngine>>` with
//!   a GC finalizer (impossible to forge from JS, idempotent double-close, no leak on GC).
//! - `searchFiltered` verifies exact TypedArray element types (`BigUint64Array` / `Float32Array`) and
//!   lengths before writing a single byte.
//! - Every callback catches Rust panics (`catch_unwind`) and turns them into JS exceptions.

#![expect(unsafe_code, reason = "Node-API C-ABI bindings dynamically resolved from host process")]
#![expect(clippy::borrow_as_ptr, reason = "Node-API C-ABI out-parameters take raw pointers")]

use crate::{
    clear_last_error, exec_json, exec_several, parse_schema_str, run_search_fast,
    search_ids_packed, set_last_error, set_memory_sweep, take_last_error_string,
    talon_from_javascript, FAST_MAX_LIMIT,
};
use parking_lot::RwLock;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::ptr;
use std::sync::OnceLock;
use talonsearch_core::{default_threads, IndexSchema, SeveralIndexes, TalonEngine, MAX_INDEXES};

type NapiEnv = *mut c_void;
type NapiValue = *mut c_void;
type NapiCallbackInfo = *mut c_void;
type NapiStatus = c_int;
type NapiCallback = unsafe extern "C" fn(NapiEnv, NapiCallbackInfo) -> NapiValue;
type NapiFinalize = unsafe extern "C" fn(NapiEnv, *mut c_void, *mut c_void);

const NAPI_OK: NapiStatus = 0;
const NAPI_AUTO_LENGTH: usize = usize::MAX;
const NAPI_UNDEFINED: c_int = 0;
const NAPI_NULL: c_int = 1;
const NAPI_STRING: c_int = 4;
const NAPI_EXTERNAL: c_int = 8;

// Node-API `napi_typedarray_type` enum constants (stable ABI since Node-API v1 / v6).
const NAPI_UINT8_ARRAY: c_int = 1;
const NAPI_FLOAT32_ARRAY: c_int = 7;
const NAPI_BIGUINT64_ARRAY: c_int = 10;

/// Sentinel tag placed at offset 0 of every `ExternalEngine` so `get_value_external` rejects
/// foreign externals created by other addons.
const EXTERNAL_MAGIC: u64 = 0x544C_4E58_454E_4731; // "TLNXENG1"

struct ExternalEngine {
    magic: u64,
    slot: RwLock<Option<TalonEngine>>,
}

unsafe extern "C" fn finalize_engine(
    _env: NapiEnv,
    finalize_data: *mut c_void,
    _finalize_hint: *mut c_void,
) {
    if !finalize_data.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(Box::from_raw(finalize_data.cast::<ExternalEngine>()));
        }));
    }
}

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

macro_rules! define_napi_fns {
    ($( $field:ident => $sym:literal : $ty:ty ),* $(,)?) => {
        #[derive(Clone, Copy)]
        struct NapiFns {
            $( $field: $ty, )*
        }

        unsafe fn init_napi_fns() -> Option<&'static NapiFns> {
            if let Some(fns) = NAPI.get() {
                return Some(fns);
            }
            let fns = NapiFns {
                $(
                    $field: {
                        let sym = lookup_symbol($sym);
                        if sym.is_null() {
                            return None;
                        }
                        std::mem::transmute::<*mut c_void, $ty>(sym)
                    },
                )*
            };
            let _ = NAPI.set(fns);
            NAPI.get()
        }
    };
}

define_napi_fns! {
    create_function => c"napi_create_function":
        unsafe extern "C" fn(NapiEnv, *const c_char, usize, NapiCallback, *mut c_void, *mut NapiValue) -> NapiStatus,
    set_named_property => c"napi_set_named_property":
        unsafe extern "C" fn(NapiEnv, NapiValue, *const c_char, NapiValue) -> NapiStatus,
    get_cb_info => c"napi_get_cb_info":
        unsafe extern "C" fn(NapiEnv, NapiCallbackInfo, *mut usize, *mut NapiValue, *mut NapiValue, *mut *mut c_void) -> NapiStatus,
    get_value_string_utf8 => c"napi_get_value_string_utf8":
        unsafe extern "C" fn(NapiEnv, NapiValue, *mut c_char, usize, *mut usize) -> NapiStatus,
    get_value_uint32 => c"napi_get_value_uint32":
        unsafe extern "C" fn(NapiEnv, NapiValue, *mut u32) -> NapiStatus,
    create_external => c"napi_create_external":
        unsafe extern "C" fn(NapiEnv, *mut c_void, Option<NapiFinalize>, *mut c_void, *mut NapiValue) -> NapiStatus,
    get_value_external => c"napi_get_value_external":
        unsafe extern "C" fn(NapiEnv, NapiValue, *mut *mut c_void) -> NapiStatus,
    create_uint32 => c"napi_create_uint32":
        unsafe extern "C" fn(NapiEnv, u32, *mut NapiValue) -> NapiStatus,
    create_string_utf8 => c"napi_create_string_utf8":
        unsafe extern "C" fn(NapiEnv, *const c_char, usize, *mut NapiValue) -> NapiStatus,
    get_undefined => c"napi_get_undefined":
        unsafe extern "C" fn(NapiEnv, *mut NapiValue) -> NapiStatus,
    get_null => c"napi_get_null":
        unsafe extern "C" fn(NapiEnv, *mut NapiValue) -> NapiStatus,
    typeof_value => c"napi_typeof":
        unsafe extern "C" fn(NapiEnv, NapiValue, *mut c_int) -> NapiStatus,
    get_typedarray_info => c"napi_get_typedarray_info":
        unsafe extern "C" fn(NapiEnv, NapiValue, *mut c_int, *mut usize, *mut *mut c_void, *mut NapiValue, *mut usize) -> NapiStatus,
    create_arraybuffer => c"napi_create_arraybuffer":
        unsafe extern "C" fn(NapiEnv, usize, *mut *mut c_void, *mut NapiValue) -> NapiStatus,
    throw_error => c"napi_throw_error":
        unsafe extern "C" fn(NapiEnv, *const c_char, *const c_char) -> NapiStatus,
    throw_type_error => c"napi_throw_type_error":
        unsafe extern "C" fn(NapiEnv, *const c_char, *const c_char) -> NapiStatus,
}

static NAPI: OnceLock<NapiFns> = OnceLock::new();

unsafe fn fns() -> &'static NapiFns {
    NAPI.get().expect("napi initialized")
}

unsafe fn throw_msg(env: NapiEnv, msg: &str) -> NapiValue {
    let clean =
        CString::new(msg.replace('\0', " ")).unwrap_or_else(|_| c"talonsearch error".to_owned());
    (fns().throw_error)(env, ptr::null(), clean.as_ptr());
    ptr::null_mut()
}

unsafe fn throw_type_msg(env: NapiEnv, msg: &str) -> NapiValue {
    let clean = CString::new(msg.replace('\0', " "))
        .unwrap_or_else(|_| c"talonsearch type error".to_owned());
    (fns().throw_type_error)(env, ptr::null(), clean.as_ptr());
    ptr::null_mut()
}

unsafe fn napi_null(env: NapiEnv) -> NapiValue {
    let mut out = ptr::null_mut();
    let _ = (fns().get_null)(env, &mut out);
    out
}

unsafe fn napi_undefined(env: NapiEnv) -> NapiValue {
    let mut out = ptr::null_mut();
    let _ = (fns().get_undefined)(env, &mut out);
    out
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

/// Fast zero-heap-allocation reader for short UTF-8 strings (`<= 511` bytes), falling back to heap
/// only for longer strings.
unsafe fn with_utf8_str<R>(env: NapiEnv, val: NapiValue, f: impl FnOnce(&str) -> R) -> Option<R> {
    let mut ty = 0;
    if (fns().typeof_value)(env, val, &mut ty) != NAPI_OK || ty != NAPI_STRING {
        return None;
    }
    let mut stack = [0u8; 512];
    let mut written = 0usize;
    if (fns().get_value_string_utf8)(
        env,
        val,
        stack.as_mut_ptr().cast::<c_char>(),
        stack.len(),
        &mut written,
    ) != NAPI_OK
    {
        return None;
    }
    // V8 never writes a partial multi-byte UTF-8 sequence, so a truncated 2-4 byte character can
    // leave up to 3 unused bytes before the NUL terminator. Require >=4 bytes of slack before
    // trusting the stack fast path.
    if written + 4 < stack.len() {
        let s = std::str::from_utf8(&stack[..written]).ok()?;
        return Some(f(s));
    }
    let mut total_len = 0usize;
    if (fns().get_value_string_utf8)(env, val, ptr::null_mut(), 0, &mut total_len) != NAPI_OK {
        return None;
    }
    let mut heap = vec![0u8; total_len + 1];
    let mut n = 0usize;
    if (fns().get_value_string_utf8)(
        env,
        val,
        heap.as_mut_ptr().cast::<c_char>(),
        heap.len(),
        &mut n,
    ) != NAPI_OK
    {
        return None;
    }
    let s = std::str::from_utf8(&heap[..n]).ok()?;
    Some(f(s))
}

unsafe fn read_string(env: NapiEnv, val: NapiValue) -> Option<String> {
    with_utf8_str(env, val, ToOwned::to_owned)
}

/// `None` for null and undefined, and an error that is thrown for any other value that is no text.
unsafe fn read_optional_string(
    env: NapiEnv,
    val: NapiValue,
    name: &str,
) -> Result<Option<String>, NapiValue> {
    let mut ty = NAPI_UNDEFINED;
    if val.is_null()
        || (fns().typeof_value)(env, val, &mut ty) == NAPI_OK
            && (ty == NAPI_NULL || ty == NAPI_UNDEFINED)
    {
        return Ok(None);
    }
    let text = read_string(env, val);
    text.map(Some).ok_or_else(|| throw_type_msg(env, &format!("{name} must be a string or null")))
}

/// The settings of a new index, or what the call returns when they are wrong.
unsafe fn read_schema(env: NapiEnv, val: Option<&NapiValue>) -> Result<IndexSchema, NapiValue> {
    let raw = match val {
        Some(&val) => read_optional_string(env, val, "schemaJson")?,
        None => None,
    };
    parse_schema_str(raw.as_deref()).map_err(|e| {
        set_last_error(e);
        napi_null(env)
    })
}

unsafe fn read_u32(env: NapiEnv, val: NapiValue) -> Option<u32> {
    let mut out = 0u32;
    ((fns().get_value_uint32)(env, val, &mut out) == NAPI_OK).then_some(out)
}

unsafe fn wrap_engine_result(env: NapiEnv, res: std::io::Result<TalonEngine>) -> NapiValue {
    match res {
        Ok(eng) => {
            set_memory_sweep();
            clear_last_error();
            let boxed = Box::into_raw(Box::new(ExternalEngine {
                magic: EXTERNAL_MAGIC,
                slot: RwLock::new(Some(eng)),
            }));
            let mut out = ptr::null_mut();
            if (fns().create_external)(
                env,
                boxed.cast::<c_void>(),
                Some(finalize_engine),
                ptr::null_mut(),
                &mut out,
            ) != NAPI_OK
            {
                drop(Box::from_raw(boxed));
                return throw_msg(env, "failed to create Node-API external handle");
            }
            out
        }
        Err(e) => {
            set_last_error(e);
            napi_null(env)
        }
    }
}

unsafe fn read_external<'a>(env: NapiEnv, val: NapiValue) -> Option<&'a ExternalEngine> {
    let mut ty = 0;
    if (fns().typeof_value)(env, val, &mut ty) != NAPI_OK || ty != NAPI_EXTERNAL {
        return None;
    }
    let mut data = ptr::null_mut();
    if (fns().get_value_external)(env, val, &mut data) != NAPI_OK || data.is_null() {
        return None;
    }
    let ext = &*data.cast::<ExternalEngine>();
    (ext.magic == EXTERNAL_MAGIC).then_some(ext)
}

unsafe fn guard_napi(env: NapiEnv, f: impl FnOnce() -> NapiValue) -> NapiValue {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(_) => throw_msg(env, "internal panic inside talonsearch Node-API addon"),
    }
}

unsafe extern "C" fn cb_create_empty(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        let Some((argv, argc)) = get_args::<2>(env, info) else {
            return throw_msg(env, "createEmpty: invalid arguments");
        };
        let Some(dir) = (argc >= 1).then(|| read_string(env, argv[0])).flatten() else {
            return throw_msg(env, "createEmpty: indexDir must be a string");
        };
        let schema = match read_schema(env, argv[..argc.min(argv.len())].get(1)) {
            Ok(schema) => schema,
            Err(answer) => return answer,
        };
        wrap_engine_result(env, TalonEngine::create_empty(Path::new(&dir), schema))
    })
}

unsafe extern "C" fn cb_open_or_create(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        let Some((argv, argc)) = get_args::<2>(env, info) else {
            return throw_msg(env, "openOrCreate: invalid arguments");
        };
        let Some(dir) = (argc >= 1).then(|| read_string(env, argv[0])).flatten() else {
            return throw_msg(env, "openOrCreate: indexDir must be a string");
        };
        let schema = match read_schema(env, argv[..argc.min(argv.len())].get(1)) {
            Ok(schema) => schema,
            Err(answer) => return answer,
        };
        wrap_engine_result(env, TalonEngine::open_or_create(Path::new(&dir), schema))
    })
}

unsafe extern "C" fn cb_build_and_open(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        let Some((argv, argc)) = get_args::<4>(env, info) else {
            return throw_msg(env, "buildAndOpen: invalid arguments");
        };
        let Some(jsonl) = (argc >= 1).then(|| read_string(env, argv[0])).flatten() else {
            return throw_msg(env, "buildAndOpen: jsonlPath must be a string");
        };
        let Some(dir) = (argc >= 2).then(|| read_string(env, argv[1])).flatten() else {
            return throw_msg(env, "buildAndOpen: indexDir must be a string");
        };
        let schema = match read_schema(env, argv[..argc.min(argv.len())].get(2)) {
            Ok(schema) => schema,
            Err(answer) => return answer,
        };
        let threads = (argc >= 4)
            .then(|| read_u32(env, argv[3]))
            .flatten()
            .map_or_else(default_threads, |t| if t == 0 { default_threads() } else { t as usize });
        wrap_engine_result(
            env,
            TalonEngine::build_and_open_with_schema(
                Path::new(&jsonl),
                Path::new(&dir),
                schema,
                threads,
            )
            .map(|(eng, _)| eng),
        )
    })
}

unsafe extern "C" fn cb_open(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        let Some((argv, argc)) = get_args::<1>(env, info) else {
            return throw_msg(env, "open: invalid arguments");
        };
        let Some(dir) = (argc >= 1).then(|| read_string(env, argv[0])).flatten() else {
            return throw_msg(env, "open: indexDir must be a string");
        };
        wrap_engine_result(env, TalonEngine::open(Path::new(&dir)))
    })
}

unsafe extern "C" fn cb_upgrade(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        let Some((argv, argc)) = get_args::<1>(env, info) else {
            return throw_msg(env, "upgrade: invalid arguments");
        };
        let Some(dir) = (argc >= 1).then(|| read_string(env, argv[0])).flatten() else {
            return throw_msg(env, "upgrade: indexDir must be a string");
        };
        let opened = TalonEngine::open_upgraded(Path::new(&dir), |_| ());
        wrap_engine_result(env, opened.map(|(engine, _)| engine))
    })
}

unsafe extern "C" fn cb_open_read_only_live(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        let Some((argv, argc)) = get_args::<1>(env, info) else {
            return throw_msg(env, "openReadOnlyLive: invalid arguments");
        };
        let Some(dir) = (argc >= 1).then(|| read_string(env, argv[0])).flatten() else {
            return throw_msg(env, "openReadOnlyLive: indexDir must be a string");
        };
        wrap_engine_result(env, TalonEngine::open_read_only_live(Path::new(&dir)))
    })
}

unsafe extern "C" fn cb_search_fast(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        let Some((argv, argc)) = get_args::<9>(env, info) else {
            return throw_msg(env, "searchFiltered: invalid arguments");
        };
        if argc < 9 {
            return throw_msg(env, "searchFiltered: expected 9 arguments");
        }
        let Some(ext) = read_external(env, argv[0]) else {
            return throw_type_msg(env, "searchFiltered: invalid or forged index handle");
        };
        let limit = read_u32(env, argv[2]).unwrap_or(20);
        let flags = read_u32(env, argv[3]).unwrap_or(0);
        let customer = read_u32(env, argv[4]).unwrap_or(0);

        let (mut ids_ty, mut scores_ty, mut total_ty) = (-1, -1, -1);
        let (mut ids_len, mut scores_len, mut total_len) = (0usize, 0usize, 0usize);
        let (mut ids_ptr, mut scores_ptr, mut total_ptr) =
            (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        if (fns().get_typedarray_info)(
            env,
            argv[6],
            &mut ids_ty,
            &mut ids_len,
            &mut ids_ptr,
            ptr::null_mut(),
            ptr::null_mut(),
        ) != NAPI_OK
            || (fns().get_typedarray_info)(
                env,
                argv[7],
                &mut scores_ty,
                &mut scores_len,
                &mut scores_ptr,
                ptr::null_mut(),
                ptr::null_mut(),
            ) != NAPI_OK
            || (fns().get_typedarray_info)(
                env,
                argv[8],
                &mut total_ty,
                &mut total_len,
                &mut total_ptr,
                ptr::null_mut(),
                ptr::null_mut(),
            ) != NAPI_OK
        {
            return throw_type_msg(env, "searchFiltered: output buffers must be typed arrays");
        }
        if ids_ty != NAPI_BIGUINT64_ARRAY
            || scores_ty != NAPI_FLOAT32_ARRAY
            || total_ty != NAPI_BIGUINT64_ARRAY
        {
            return throw_type_msg(
                env,
                "searchFiltered: expected BigUint64Array (outIds), Float32Array (outScores), BigUint64Array (outTotal)",
            );
        }
        let lim = (limit as usize).clamp(1, FAST_MAX_LIMIT);
        if ids_len < lim
            || scores_len < lim
            || total_len < 1
            || ids_ptr.is_null()
            || scores_ptr.is_null()
            || total_ptr.is_null()
        {
            return throw_msg(env, "searchFiltered: output typed arrays are too small");
        }

        let guard = ext.slot.read();
        let Some(engine) = guard.as_ref() else {
            return throw_msg(env, "searchFiltered: TalonNativeIndex has been closed");
        };
        let ids_slice = std::slice::from_raw_parts_mut(ids_ptr.cast::<u64>(), lim);
        let scores_slice = std::slice::from_raw_parts_mut(scores_ptr.cast::<f32>(), lim);
        let total_ref = &mut *total_ptr.cast::<u64>();

        let filter = match read_optional_string(env, argv[5], "searchFiltered: filter") {
            Ok(filter) => filter,
            Err(answer) => return answer,
        };
        let Some(count) = with_utf8_str(env, argv[1], |q_str| {
            run_search_fast(
                engine,
                crate::caller_mapper,
                q_str,
                limit,
                flags,
                customer,
                filter.as_deref(),
                ids_slice,
                scores_slice,
                total_ref,
            )
        }) else {
            return throw_msg(env, "searchFiltered: query must be a string");
        };
        let count = match count {
            Ok(n) => n,
            // The client reads it as it reads every answer.
            Err(e) => return text_value(env, e.as_bytes()),
        };
        let mut out = ptr::null_mut();
        let _ = (fns().create_uint32)(env, count, &mut out);
        out
    })
}

/// Runs `answer` with the engine and the text of a command: `(handle, command)`, where `command` is a
/// `Uint8Array` with a zero at the end.
unsafe fn with_command(
    env: NapiEnv,
    info: NapiCallbackInfo,
    name: &str,
    answer: impl FnOnce(&TalonEngine, &str) -> NapiValue,
) -> NapiValue {
    let Some((argv, argc)) = get_args::<2>(env, info) else {
        return throw_msg(env, &format!("{name}: invalid arguments"));
    };
    if argc < 2 {
        return throw_msg(env, &format!("{name}: expected handle and command"));
    }
    let Some(ext) = read_external(env, argv[0]) else {
        return throw_type_msg(env, &format!("{name}: invalid or forged index handle"));
    };
    let guard = ext.slot.read();
    let Some(engine) = guard.as_ref() else {
        return throw_msg(env, &format!("{name}: TalonNativeIndex has been closed"));
    };
    match read_command(env, argv[1], name) {
        Ok(raw) => answer(engine, raw),
        Err(thrown) => thrown,
    }
}

/// The text of a `Uint8Array` with a zero at the end, or what is left after an exception was thrown.
unsafe fn read_command<'a>(env: NapiEnv, val: NapiValue, name: &str) -> Result<&'a str, NapiValue> {
    let mut ty = 0;
    let mut len = 0usize;
    let mut data = ptr::null_mut();
    if (fns().get_typedarray_info)(
        env,
        val,
        &mut ty,
        &mut len,
        &mut data,
        ptr::null_mut(),
        ptr::null_mut(),
    ) != NAPI_OK
        || ty != NAPI_UINT8_ARRAY
        || len == 0
        || data.is_null()
    {
        let what = format!("{name}: command must be a Uint8Array with a zero at the end");
        return Err(throw_type_msg(env, &what));
    }
    // JavaScript waits for this call, so the bytes stay as they are.
    let command = std::slice::from_raw_parts(data.cast::<u8>(), len);
    let text = CStr::from_bytes_with_nul(command).map(CStr::to_str);
    let Ok(Ok(raw)) = text else {
        let what = format!("{name}: command must be UTF-8 with one zero, at the end");
        return Err(throw_msg(env, &what));
    };
    Ok(raw)
}

unsafe extern "C" fn cb_exec_json(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        with_command(env, info, "execJson", |engine, raw| text_value(env, &exec_json(engine, raw)))
    })
}

unsafe fn text_value(env: NapiEnv, text: &[u8]) -> NapiValue {
    let mut out = ptr::null_mut();
    let _ = (fns().create_string_utf8)(env, text.as_ptr().cast::<c_char>(), text.len(), &mut out);
    out
}

/// `(command, handle, handle, ...)`: what `talon_exec_json_several` does.
unsafe extern "C" fn cb_exec_json_several(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    let name = "execJsonSeveral";
    guard_napi(env, || {
        // `argc` counts also those that find no room here.
        let Some((argv, argc)) = get_args::<{ MAX_INDEXES + 1 }>(env, info) else {
            return throw_msg(env, &format!("{name}: invalid arguments"));
        };
        if argc == 0 {
            return throw_msg(env, &format!("{name}: expected command and handles"));
        }
        let raw = match read_command(env, argv[0], name) {
            Ok(raw) => raw,
            Err(thrown) => return thrown,
        };
        let count = argc.saturating_sub(1);
        if let Err(e) = SeveralIndexes::check_count(count) {
            return throw_msg(env, &e);
        }
        let handles = argv.iter().take(argc).skip(1);
        let Some(opened) = handles.map(|&h| read_external(env, h)).collect::<Option<Vec<_>>>()
        else {
            return throw_type_msg(env, &format!("{name}: invalid or forged index handle"));
        };
        let guards: Vec<_> = opened.iter().map(|ext| ext.slot.read()).collect();
        let Some(engines) = guards.iter().map(|g| g.as_ref()).collect::<Option<Vec<_>>>() else {
            return throw_msg(env, &format!("{name}: TalonNativeIndex has been closed"));
        };
        text_value(env, &exec_several(count, || Ok(engines), raw))
    })
}

/// Returns an `ArrayBuffer` with what `talon_search_ids` gives.
unsafe extern "C" fn cb_search_ids(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        with_command(env, info, "searchIds", |engine, raw| {
            let found = search_ids_packed(engine, raw);
            let bytes = size_of_val(&*found);
            let (mut data, mut out) = (ptr::null_mut(), ptr::null_mut());
            if (fns().create_arraybuffer)(env, bytes, &mut data, &mut out) != NAPI_OK
                || data.is_null()
            {
                return throw_msg(env, "searchIds: no memory for the IDs");
            }
            ptr::copy_nonoverlapping(found.as_ptr().cast::<u8>(), data.cast::<u8>(), bytes);
            out
        })
    })
}

unsafe extern "C" fn cb_close(env: NapiEnv, info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        if let Some((argv, argc)) = get_args::<1>(env, info) {
            if argc >= 1 {
                if let Some(ext) = read_external(env, argv[0]) {
                    let _ = ext.slot.write().take();
                }
            }
        }
        napi_undefined(env)
    })
}

unsafe extern "C" fn cb_last_error(env: NapiEnv, _info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        let Some(msg) = take_last_error_string() else {
            return napi_null(env);
        };
        let mut out = ptr::null_mut();
        let _ = (fns().create_string_utf8)(env, msg.as_ptr().cast::<c_char>(), msg.len(), &mut out);
        out
    })
}

unsafe extern "C" fn cb_version(env: NapiEnv, _info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        let v = talonsearch_core::BUILD_VERSION;
        let mut out = ptr::null_mut();
        let _ = (fns().create_string_utf8)(env, v.as_ptr().cast::<c_char>(), v.len(), &mut out);
        out
    })
}

unsafe extern "C" fn cb_build_info(env: NapiEnv, _info: NapiCallbackInfo) -> NapiValue {
    guard_napi(env, || {
        let v = talonsearch_core::BUILD_INFO_JSON;
        let mut out = ptr::null_mut();
        let _ = (fns().create_string_utf8)(env, v.as_ptr().cast::<c_char>(), v.len(), &mut out);
        out
    })
}

/// Node-API v8 module registration symbol invoked automatically by Node.js `process.dlopen`.
///
/// # Safety
/// Called by the Node.js runtime with a valid `napi_env` and `exports` object during addon load.
#[no_mangle]
pub unsafe extern "C" fn napi_register_module_v1(env: NapiEnv, exports: NapiValue) -> NapiValue {
    let Some(f) = init_napi_fns() else {
        return ptr::null_mut();
    };
    talon_from_javascript();
    let methods: [(&CStr, NapiCallback); 14] = [
        (c"version", cb_version),
        (c"buildInfo", cb_build_info),
        (c"createEmpty", cb_create_empty),
        (c"openOrCreate", cb_open_or_create),
        (c"buildAndOpen", cb_build_and_open),
        (c"open", cb_open),
        (c"upgrade", cb_upgrade),
        (c"openReadOnlyLive", cb_open_read_only_live),
        // Like the C function, it gets a new name when its arguments change. The client asks for the name that it
        // knows, so another version is refused when it is loaded.
        (c"searchFiltered", cb_search_fast),
        (c"execJson", cb_exec_json),
        (c"execJsonSeveral", cb_exec_json_several),
        (c"searchIds", cb_search_ids),
        (c"close", cb_close),
        (c"lastError", cb_last_error),
    ];
    for (name, cb) in methods {
        let mut func = ptr::null_mut();
        if (f.create_function)(env, name.as_ptr(), NAPI_AUTO_LENGTH, cb, ptr::null_mut(), &mut func)
            == NAPI_OK
        {
            let _ = (f.set_named_property)(env, exports, name.as_ptr(), func);
        }
    }
    exports
}
