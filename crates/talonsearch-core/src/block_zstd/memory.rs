//! The memory of the C zstd, from the allocator of the program. That of the C library has a heap for each
//! thread, most of which it never gives back. `.cargo/config.toml` puts these names in the place of `malloc`,
//! `calloc` and `free` where zstd is compiled, and only zstd uses them: it frees what it got here, and gives
//! none of it away.

use std::alloc::{alloc, alloc_zeroed, dealloc, Layout};
use std::arch::global_asm;
use std::ffi::c_void;

// The library for other programs would export them, and a second one in the same program could then get ours.
global_asm!(
    ".hidden talonsearch_c_malloc",
    ".hidden talonsearch_c_calloc",
    ".hidden talonsearch_c_free"
);

/// Room before each block for its size, which `free` is not told. It keeps the alignment of `malloc`.
const HEAD: usize = 16;

fn layout(size: usize) -> Option<Layout> {
    Layout::from_size_align(size.checked_add(HEAD)?, HEAD).ok()
}

fn get(size: usize, take: unsafe fn(Layout) -> *mut u8) -> *mut c_void {
    #[cfg(test)]
    tests::ASKED.set(tests::ASKED.get() + 1);
    let Some(layout) = layout(size) else { return std::ptr::null_mut() };
    // SAFETY: the layout is never empty, and the block begins with the room for its size.
    unsafe {
        let start = take(layout);
        if start.is_null() {
            return start.cast();
        }
        start.cast::<[u8; 8]>().write(size.to_ne_bytes());
        start.add(HEAD).cast()
    }
}

#[no_mangle]
extern "C" fn talonsearch_c_malloc(size: usize) -> *mut c_void {
    get(size, alloc)
}

#[no_mangle]
extern "C" fn talonsearch_c_calloc(count: usize, size: usize) -> *mut c_void {
    count.checked_mul(size).map_or(std::ptr::null_mut(), |size| get(size, alloc_zeroed))
}

#[no_mangle]
unsafe extern "C" fn talonsearch_c_free(block: *mut c_void) {
    if block.is_null() {
        return;
    }
    // SAFETY: it is a block of `get`, which had this layout.
    unsafe {
        let start = block.cast::<u8>().sub(HEAD);
        let size = usize::from_ne_bytes(start.cast::<[u8; 8]>().read());
        dealloc(start, Layout::from_size_align_unchecked(size + HEAD, HEAD));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// How often this thread has asked for memory here.
        pub(super) static ASKED: Cell<usize> = const { Cell::new(0) };
    }

    /// So that a build without `.cargo/config.toml` is noticed.
    #[test]
    fn zstd_takes_its_memory_here() {
        extern "C" {
            fn ZSTD_createCCtx() -> *mut c_void;
            fn ZSTD_freeCCtx(context: *mut c_void) -> usize;
        }
        let before = ASKED.get();
        // SAFETY: zstd frees what it made, and takes a null pointer too.
        let (is_made, freed) = unsafe {
            let context = ZSTD_createCCtx();
            (!context.is_null(), ZSTD_freeCCtx(context))
        };
        assert_eq!((is_made, freed), (true, 0));
        assert!(ASKED.get() > before, "zstd was built without `.cargo/config.toml`");
    }

    #[test]
    fn sizes_that_no_block_can_have_are_refused() {
        // SAFETY: as in C, it does nothing.
        unsafe { talonsearch_c_free(std::ptr::null_mut()) }
        assert!(talonsearch_c_malloc(usize::MAX).is_null());
        assert!(talonsearch_c_calloc(usize::MAX, 2).is_null());
    }
}
