//! The other side of native/bun-zstd/src/lib.rs.
#![expect(unsafe_code, reason = "calls a library with a C interface")]

use super::{LEVEL, TABLE_LOG};
use memmap2::MmapMut;
use std::alloc::{alloc, alloc_zeroed, dealloc, realloc, Layout};
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ops::Deref;
use std::ptr::{null, NonNull};

type Handle = NonNull<c_void>;

extern "C" {
    fn talon_bunzstd_dict_new(from: *const u8, len: usize) -> Option<Handle>;
    fn talon_bunzstd_dict_free(dict: Handle);
    fn talon_bunzstd_tables_new() -> Handle;
    fn talon_bunzstd_tables_free(tables: Handle);
    fn talon_bunzstd_unpack(
        tables: Handle,
        dict: *const c_void,
        from: *const u8,
        len: usize,
        out: *mut u8,
        room: usize,
    ) -> usize;
    fn talon_bunzstd_packer_new(
        level: i32,
        window_log: i32,
        dict: *const u8,
        dict_len: usize,
    ) -> Option<Handle>;
    fn talon_bunzstd_packer_free(packer: Handle);
    fn talon_bunzstd_pack(
        packer: Handle,
        from: *const u8,
        len: usize,
        out: *mut u8,
        room: usize,
    ) -> usize;
}

// The library allocates through these, so its memory is that of the program's allocator.
// SAFETY of all: the sizes and alignments are those of a `Layout` on the other side.

#[no_mangle]
unsafe extern "C" fn talon_host_alloc(size: usize, align: usize) -> *mut u8 {
    alloc(Layout::from_size_align_unchecked(size, align))
}

#[no_mangle]
unsafe extern "C" fn talon_host_alloc_zeroed(size: usize, align: usize) -> *mut u8 {
    alloc_zeroed(Layout::from_size_align_unchecked(size, align))
}

#[no_mangle]
unsafe extern "C" fn talon_host_realloc(
    old: *mut u8,
    size: usize,
    align: usize,
    new_size: usize,
) -> *mut u8 {
    realloc(old, Layout::from_size_align_unchecked(size, align), new_size)
}

#[no_mangle]
unsafe extern "C" fn talon_host_free(old: *mut u8, size: usize, align: usize) {
    dealloc(old, Layout::from_size_align_unchecked(size, align));
}

/// Lets `write` fill the capacity of `out`. It returns the length, or `usize::MAX` if it failed.
fn fill(out: &mut Vec<u8>, write: impl FnOnce(*mut u8, usize) -> usize) -> bool {
    out.clear();
    let len = write(out.as_mut_ptr(), out.capacity());
    if len == usize::MAX {
        return false;
    }
    assert!(len <= out.capacity());
    // SAFETY: the library wrote that many bytes.
    unsafe { out.set_len(len) };
    true
}

/// Each packer reads it into tables of its own.
pub(crate) struct PackDict(Vec<u8>);

impl PackDict {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        Self(bytes.to_vec())
    }
}

/// `None` if the library cannot use the dictionary.
pub(crate) struct Packer<'a>(Option<Handle>, PhantomData<&'a PackDict>);

impl<'a> Packer<'a> {
    pub(crate) fn new(dict: Option<&'a PackDict>) -> Self {
        // With a dictionary, the level fits the tables to it.
        let (dict, window_log) = dict.map_or((&[][..], TABLE_LOG as i32), |dict| (&dict.0, 0));
        // SAFETY: the pointer and the length are those of a slice, which is copied.
        let packer =
            unsafe { talon_bunzstd_packer_new(LEVEL, window_log, dict.as_ptr(), dict.len()) };
        Self(packer, PhantomData)
    }

    /// Replaces what is in `out`, which has room for `compress_bound(raw.len())`.
    pub(crate) fn pack(&mut self, raw: &[u8], out: &mut Vec<u8>) -> bool {
        self.0.is_some_and(|packer| {
            // SAFETY: the handle is ours alone, and `out` has that much room.
            fill(out, |out, room| unsafe {
                talon_bunzstd_pack(packer, raw.as_ptr(), raw.len(), out, room)
            })
        })
    }
}

impl Drop for Packer<'_> {
    fn drop(&mut self) {
        if let Some(packer) = self.0 {
            // SAFETY: nothing uses it after this.
            unsafe { talon_bunzstd_packer_free(packer) };
        }
    }
}

/// `None` if the bytes are damaged. Then no block can be read.
pub(crate) struct UnpackDict(Option<Handle>);

// SAFETY: a dictionary does not change after it was made.
unsafe impl Send for UnpackDict {}
// SAFETY: as above.
unsafe impl Sync for UnpackDict {}

impl UnpackDict {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        // SAFETY: the pointer and the length are those of a slice, which is copied.
        Self(unsafe { talon_bunzstd_dict_new(bytes.as_ptr(), bytes.len()) })
    }
}

impl Drop for UnpackDict {
    fn drop(&mut self) {
        if let Some(dict) = self.0 {
            // SAFETY: nothing uses it after this.
            unsafe { talon_bunzstd_dict_free(dict) };
        }
    }
}

/// What a thread keeps between blocks, up to 61 KB.
struct Tables(Handle);

impl Drop for Tables {
    fn drop(&mut self) {
        // SAFETY: nothing uses them after this.
        unsafe { talon_bunzstd_tables_free(self.0) };
    }
}

/// What blocks are unpacked into: like a `Vec<u8>`, but in a mapping of its own.
///
/// Bun's decoder uses its AVX2 code only if the output starts at 2 GiB or above:
/// `buffers.out.addr() >= 1 << 31` in src/highway/unzstd/sequences/x86_64.rs, line 693 at commit
/// f4d77acea. Linux puts mappings above. The heap of a program with a fixed address, such as `bun`,
/// is below. Once Bun has no such condition, a `Vec<u8>` will do, as in c.rs.
#[derive(Default)]
pub(crate) struct Buffer {
    map: Option<MmapMut>,
    len: usize,
}

impl Buffer {
    pub(crate) fn with_capacity(room: usize) -> Self {
        let map = (room > 0).then(|| MmapMut::map_anon(room).expect("out of memory"));
        Self { map, len: 0 }
    }

    pub(crate) fn capacity(&self) -> usize {
        self.map.as_ref().map_or(0, |map| map.len())
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    /// For an empty buffer. Pages that are never written take no memory.
    pub(crate) fn reserve(&mut self, room: usize) {
        if self.capacity() < room {
            *self = Self::with_capacity(room.next_power_of_two());
        }
    }
}

impl Deref for Buffer {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.map.as_ref().map_or(&[], |map| &map[..self.len])
    }
}

/// Replaces what is in `out` and writes no more than its capacity.
pub(crate) fn unpack(packed: &[u8], dict: Option<&UnpackDict>, out: &mut Buffer) -> bool {
    thread_local! {
        // SAFETY: it takes nothing and always returns a handle.
        static TABLES: Tables = Tables(unsafe { talon_bunzstd_tables_new() });
    }
    let dict = match dict {
        None => null(),
        Some(UnpackDict(Some(dict))) => dict.as_ptr().cast_const(),
        Some(UnpackDict(None)) => return false,
    };
    let room = out.map.as_deref_mut().unwrap_or_default();
    let len = TABLES.with(|tables| {
        let (from, to) = (packed.as_ptr(), room.as_mut_ptr());
        // SAFETY: only this thread uses the tables, and the pointers and lengths are those of slices.
        unsafe { talon_bunzstd_unpack(tables.0, dict, from, packed.len(), to, room.len()) }
    });
    let is_done = len <= room.len();
    out.len = if is_done { len } else { 0 };
    is_done
}
