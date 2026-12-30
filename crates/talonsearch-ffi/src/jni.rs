//! What `packages/android` calls: the functions of its `Native.kt`.
//!
//! Texts come and go as bytes of UTF-8, because the strings of JNI have a UTF-8 of their own. No function
//! throws: after a null or a 0, `lastError` has the reason. No panic gets out, which would end the app.

use crate::{
    catch_ptr, clear_last_error, exec_json, exec_several, parse_schema_str, search_ids_packed,
    set_last_error, take_last_error_string,
};
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::ptr::null_mut;
use talonsearch_core::{default_threads, TalonEngine};

/// The caller's `JNIEnv *`, which points at a table of functions.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
struct Env(*const *const *const c_void);

type Object = *mut c_void;

/// Places in the table, which the specification of JNI fixes.
const GET_ARRAY_LENGTH: usize = 171;
const NEW_BYTE_ARRAY: usize = 176;
const GET_BYTE_ARRAY_REGION: usize = 200;
const GET_LONG_ARRAY_REGION: usize = 204;
const SET_BYTE_ARRAY_REGION: usize = 208;

type Region<T> = unsafe extern "system" fn(Env, Object, i32, i32, T);

#[expect(unsafe_code, reason = "JNI calls through the VM function table for primitive arrays")]
impl Env {
    /// # Safety
    /// `F` must be the type of the function at this place.
    unsafe fn function<F: Copy>(self, place: usize) -> F {
        const { assert!(size_of::<F>() == size_of::<*const c_void>()) }
        (*self.0).add(place).cast::<F>().read()
    }

    /// # Safety
    /// `array` must be null or an array of the kind of `region`, the place of its `Get<Type>ArrayRegion`.
    unsafe fn read<T: Copy + Default>(self, array: Object, region: usize) -> Option<Vec<T>> {
        if array.is_null() {
            return None;
        }
        let length: unsafe extern "system" fn(Env, Object) -> i32 = self.function(GET_ARRAY_LENGTH);
        let length = length(self, array);
        if length <= 0 {
            return Some(Vec::new());
        }
        let mut out = vec![T::default(); length as usize];
        self.function::<Region<*mut T>>(region)(self, array, 0, length, out.as_mut_ptr());
        Some(out)
    }

    /// # Safety
    /// `array` must be null or a `byte[]`.
    unsafe fn text(self, array: Object) -> Result<String, String> {
        let bytes = self.read(array, GET_BYTE_ARRAY_REGION).ok_or("a text is missing")?;
        String::from_utf8(bytes).map_err(|_| "a text is not UTF-8".to_owned())
    }

    /// Null when Java has no memory for it, which it throws itself.
    unsafe fn bytes(self, bytes: &[u8]) -> Object {
        let Ok(length) = i32::try_from(bytes.len()) else {
            set_last_error("the answer is larger than 2 GB");
            return null_mut();
        };
        let new: unsafe extern "system" fn(Env, i32) -> Object = self.function(NEW_BYTE_ARRAY);
        let array = new(self, length);
        if !array.is_null() {
            let set: Region<*const u8> = self.function(SET_BYTE_ARRAY_REGION);
            set(self, array, 0, length, bytes.as_ptr());
        }
        array
    }

    /// Gives back what `work` answers.
    unsafe fn answer(self, work: impl FnOnce() -> Result<Vec<u8>, String>) -> Object {
        catch_unwind(AssertUnwindSafe(|| match work() {
            Ok(bytes) => self.bytes(&bytes),
            Err(e) => {
                set_last_error(e);
                null_mut()
            }
        }))
        .unwrap_or_else(|_| {
            set_last_error("internal panic inside talonsearch-ffi");
            null_mut()
        })
    }
}

/// Opens an index in the way that `how` names, or returns 0.
///
/// # Safety
/// JNI calls it with a live `env`, and `byte[]` or null for the others.
#[expect(unsafe_code, reason = "JNI entry point for Native.kt")]
#[no_mangle]
unsafe extern "system" fn Java_io_github_bompus_talonsearch_Native_open(
    env: Env,
    _class: Object,
    how: i32,
    dir: Object,
    schema: Object,
    jsonl: Object,
) -> *mut TalonEngine {
    let open = || -> Result<TalonEngine, String> {
        let dir = env.text(dir)?;
        if dir.is_empty() {
            return Err("index_dir must be a non-empty UTF-8 string".to_owned());
        }
        let dir = Path::new(&dir);
        let schema = || {
            let given = if schema.is_null() { None } else { Some(env.text(schema)?) };
            parse_schema_str(given.as_deref())
        };
        match how {
            0 => TalonEngine::create_empty(dir, schema()?),
            1 => TalonEngine::open_or_create(dir, schema()?),
            2 => TalonEngine::open(dir),
            3 => TalonEngine::open_upgraded(dir, |_| ()).map(|(engine, _)| engine),
            4 => TalonEngine::open_read_only_live(dir),
            _ => {
                let (jsonl, threads) = (env.text(jsonl)?, default_threads());
                TalonEngine::build_and_open_with_schema(jsonl.as_ref(), dir, schema()?, threads)
                    .map(|(engine, _)| engine)
            }
        }
        .map_err(|e| e.to_string())
    };
    catch_ptr(|| match open() {
        Ok(engine) => {
            clear_last_error();
            Box::into_raw(Box::new(engine))
        }
        Err(e) => {
            set_last_error(e);
            null_mut()
        }
    })
}

/// Runs a command of JSON.
///
/// # Safety
/// `engine` must be from `open` and not closed, and `command` a `byte[]` or null.
#[expect(unsafe_code, reason = "JNI entry point for Native.kt")]
#[no_mangle]
unsafe extern "system" fn Java_io_github_bompus_talonsearch_Native_exec(
    env: Env,
    _class: Object,
    engine: *const TalonEngine,
    command: Object,
) -> Object {
    env.answer(|| {
        let engine = engine.as_ref().ok_or_else(|| "index handle is null".to_owned())?;
        Ok(exec_json(engine, &env.text(command)?))
    })
}

/// Runs a command of JSON on several indexes.
///
/// # Safety
/// `engines` must be a `long[]` or null, of indexes from `open` that are not closed, and `command` a `byte[]`
/// or null.
#[expect(unsafe_code, reason = "JNI entry point for Native.kt")]
#[no_mangle]
unsafe extern "system" fn Java_io_github_bompus_talonsearch_Native_execSeveral(
    env: Env,
    _class: Object,
    engines: Object,
    command: Object,
) -> Object {
    env.answer(|| {
        let engines = env.read::<i64>(engines, GET_LONG_ARRAY_REGION).unwrap_or_default();
        let open = || {
            let engines = engines.iter().map(|&e| (e as *const TalonEngine).as_ref());
            engines.collect::<Option<Vec<_>>>().ok_or_else(|| "an index is closed".to_owned())
        };
        Ok(exec_several(engines.len(), open, &env.text(command)?))
    })
}

/// Finds the IDs of all documents that a search matches, packed as `talon_search_ids` says.
///
/// # Safety
/// `engine` must be from `open` and not closed, and `request` a `byte[]` or null.
#[expect(unsafe_code, reason = "JNI entry point for Native.kt")]
#[no_mangle]
unsafe extern "system" fn Java_io_github_bompus_talonsearch_Native_searchIds(
    env: Env,
    _class: Object,
    engine: *const TalonEngine,
    request: Object,
) -> Object {
    env.answer(|| {
        let engine = engine.as_ref().ok_or_else(|| "index handle is null".to_owned())?;
        let packed = search_ids_packed(engine, &env.text(request)?);
        Ok(packed.iter().flat_map(|word| word.to_le_bytes()).collect())
    })
}

/// Closes an index.
///
/// # Safety
/// `engine` must be null or from `open` and not closed, and no call may use it.
#[expect(unsafe_code, reason = "JNI entry point for Native.kt")]
#[no_mangle]
unsafe extern "system" fn Java_io_github_bompus_talonsearch_Native_close(
    _env: Env,
    _class: Object,
    engine: *mut TalonEngine,
) {
    if !engine.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(Box::from_raw(engine))));
    }
}

/// Why the last call on this thread failed.
///
/// # Safety
/// JNI calls it with a live `env`.
#[expect(unsafe_code, reason = "JNI entry point for Native.kt")]
#[no_mangle]
unsafe extern "system" fn Java_io_github_bompus_talonsearch_Native_lastError(
    env: Env,
    _class: Object,
) -> Object {
    env.answer(|| Ok(take_last_error_string().unwrap_or_default().into_bytes()))
}

/// The version of this library.
///
/// # Safety
/// JNI calls it with a live `env`.
#[expect(unsafe_code, reason = "JNI entry point for Native.kt")]
#[no_mangle]
unsafe extern "system" fn Java_io_github_bompus_talonsearch_Native_version(
    env: Env,
    _class: Object,
) -> Object {
    env.answer(|| Ok(talonsearch_core::BUILD_VERSION_Z.trim_end_matches('\0').into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_is_an_error() {
        // Nothing reads the table, as there is no answer to give back.
        let env = Env(std::ptr::null());
        #[expect(unsafe_code, reason = "the panic returns before any JNI table access")]
        let answer = unsafe { env.answer(|| panic!("a fault")) };
        assert!(answer.is_null());
        assert!(take_last_error_string().unwrap().contains("panic"));
    }

    #[test]
    fn null_engine_handles_are_rejected_without_dereferencing() {
        let env = Env(std::ptr::null());
        #[expect(unsafe_code, reason = "null engine guards return before touching JNI table")]
        unsafe {
            Java_io_github_bompus_talonsearch_Native_close(env, null_mut(), null_mut());
            assert!(Java_io_github_bompus_talonsearch_Native_exec(
                env,
                null_mut(),
                null_mut(),
                null_mut()
            )
            .is_null());
            assert!(take_last_error_string().unwrap().contains("null"));
            assert!(Java_io_github_bompus_talonsearch_Native_searchIds(
                env,
                null_mut(),
                null_mut(),
                null_mut(),
            )
            .is_null());
            assert!(take_last_error_string().unwrap().contains("null"));
        }
    }
}
