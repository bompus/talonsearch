//! Bun's zstd behind a C interface. crates/talonsearch-core/src/block_zstd.rs is the other side.
//!
//! Lengths and bytes of a block may be damaged. Pointers, room and handles come from our own code.
//! A null handle from a `_new` function means that the dictionary cannot be used.

use bun_zstd_decoder::{Dictionary, Output, SpareTables, Status, decompress_with};
use bun_zstd_encoder::{Encoder, EndDirective};
use std::alloc::{GlobalAlloc, Layout};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::{mem::ManuallyDrop, ptr, slice};

/// What a call returns instead of a length when it fails.
const FAILED: usize = usize::MAX;

/// A panic must not leave this library: the program is of another Rust version, or not in Rust.
fn caught<T>(failed: T, call: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(call)).unwrap_or(failed)
}

unsafe extern "C" {
    fn talon_host_alloc(size: usize, align: usize) -> *mut u8;
    fn talon_host_alloc_zeroed(size: usize, align: usize) -> *mut u8;
    fn talon_host_realloc(old: *mut u8, size: usize, align: usize, new_size: usize) -> *mut u8;
    fn talon_host_free(old: *mut u8, size: usize, align: usize);
}

/// The allocator of the program. A second one beside it would keep freed memory for itself.
struct Host;

#[global_allocator]
static HOST: Host = Host;

// SAFETY: the program passes these on to its own `GlobalAlloc`.
unsafe impl GlobalAlloc for Host {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { talon_host_alloc(layout.size(), layout.align()) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe { talon_host_alloc_zeroed(layout.size(), layout.align()) }
    }
    unsafe fn realloc(&self, old: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe { talon_host_realloc(old, layout.size(), layout.align(), new_size) }
    }
    unsafe fn dealloc(&self, old: *mut u8, layout: Layout) {
        unsafe { talon_host_free(old, layout.size(), layout.align()) }
    }
}

struct Bytes(*mut [u8]);
impl Drop for Bytes {
    fn drop(&mut self) {
        // SAFETY: it came from `Box::into_raw`, and the dictionary that borrowed it is gone.
        drop(unsafe { Box::from_raw(self.0) });
    }
}

/// Fields drop in this order, so `parsed` goes before the bytes it borrows.
pub struct UnpackDict {
    parsed: Dictionary<'static>,
    _bytes: Bytes,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn talon_bunzstd_dict_new(from: *const u8, len: usize) -> *mut UnpackDict {
    caught(ptr::null_mut(), || {
        let bytes = Bytes(Box::into_raw(unsafe { slice::from_raw_parts(from, len) }.into()));
        match Dictionary::new(unsafe { &*bytes.0 }) {
            Ok(parsed) => Box::into_raw(Box::new(UnpackDict { parsed, _bytes: bytes })),
            Err(_) => ptr::null_mut(),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn talon_bunzstd_dict_free(dict: *mut UnpackDict) {
    caught((), || drop(unsafe { Box::from_raw(dict) }));
}

#[unsafe(no_mangle)]
pub extern "C" fn talon_bunzstd_tables_new() -> *mut SpareTables {
    Box::into_raw(Box::default())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn talon_bunzstd_tables_free(tables: *mut SpareTables) {
    caught((), || drop(unsafe { Box::from_raw(tables) }));
}

/// Writes at most `room` bytes to `out`. Without a dictionary, `dict` is null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn talon_bunzstd_unpack(
    tables: *mut SpareTables,
    dict: *const UnpackDict,
    from: *const u8,
    len: usize,
    out: *mut u8,
    room: usize,
) -> usize {
    let (tables, dict, from) =
        unsafe { (&mut *tables, dict.as_ref(), slice::from_raw_parts(from, len)) };
    // Bun takes the memory out of `tables` while it works, so a panic leaves them empty.
    caught(FAILED, || unsafe {
        with_output(out, room, |out| {
            decompress_with(tables, from, out, dict.map(|d| &d.parsed)).is_ok()
        })
    })
}

pub struct Packer {
    encoder: Encoder,
    /// After a panic, what it holds cannot be trusted.
    is_broken: bool,
}

/// `window_log` 0 leaves the size of the tables to the level.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn talon_bunzstd_packer_new(
    level: i32,
    window_log: i32,
    dict: *const u8,
    dict_len: usize,
) -> *mut Packer {
    // ZSTD_c_windowLog, ZSTD_c_hashLog and ZSTD_c_chainLog.
    const TABLE_SIZES: [u32; 3] = [101, 102, 103];
    let dict = unsafe { slice::from_raw_parts(dict, dict_len) };
    caught(ptr::null_mut(), || {
        let mut encoder = Encoder::new(level);
        let is_ready =
            TABLE_SIZES.into_iter().try_for_each(|key| encoder.set_parameter(key, window_log));
        match is_ready.and_then(|()| encoder.load_dictionary(dict)) {
            Ok(()) => Box::into_raw(Box::new(Packer { encoder, is_broken: false })),
            Err(_) => ptr::null_mut(),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn talon_bunzstd_packer_free(packer: *mut Packer) {
    caught((), || drop(unsafe { Box::from_raw(packer) }));
}

/// Writes one frame, if `room` is at least `ZSTD_compressBound(len)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn talon_bunzstd_pack(
    packer: *mut Packer,
    from: *const u8,
    len: usize,
    out: *mut u8,
    room: usize,
) -> usize {
    let (packer, from) = unsafe { (&mut *packer, slice::from_raw_parts(from, len)) };
    if packer.is_broken {
        return FAILED;
    }
    packer.is_broken = true;
    caught(FAILED, || {
        let len =
            unsafe { with_output(out, room, |out| write_frame(&mut packer.encoder, from, out)) };
        packer.is_broken = false;
        len
    })
}

fn write_frame(encoder: &mut Encoder, from: &[u8], out: &mut Output<'_>) -> bool {
    let (_, status) = encoder.step(from, out, EndDirective::End);
    let is_whole = status.is_ok_and(|status| status == Status::Complete);
    if !is_whole {
        encoder.reset_session();
    }
    is_whole
}

/// # Safety
/// `room` bytes can be written at `out`.
unsafe fn with_output(
    out: *mut u8,
    room: usize,
    write: impl FnOnce(&mut Output<'_>) -> bool,
) -> usize {
    // SAFETY: `Output::spare_capacity` never grows it, and it is never dropped.
    let mut bytes = ManuallyDrop::new(unsafe { Vec::from_raw_parts(out, 0, room) });
    let is_done = write(&mut Output::spare_capacity(&mut bytes, room));
    if is_done { bytes.len() } else { FAILED }
}

// Two functions of Bun that its shared crates name. The codec calls neither.
#[unsafe(no_mangle)]
extern "C" fn bun_restore_stdio() {}
#[unsafe(no_mangle)]
unsafe extern "C" fn highway_last_index_of_slash(path: *const u8, len: usize) -> usize {
    let path = unsafe { slice::from_raw_parts(path, len) };
    path.iter().rposition(|&byte| byte == b'/').unwrap_or(len)
}
