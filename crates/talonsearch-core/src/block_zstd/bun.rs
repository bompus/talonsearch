//! The other side of native/bun-zstd/src/lib.rs.
#![expect(unsafe_code, reason = "calls a library with a C interface")]

use super::{LEVEL, TABLE_LOG};
use memmap2::{Advice, MmapMut, MmapOptions};
use parking_lot::Mutex;
use std::alloc::{alloc, alloc_zeroed, dealloc, realloc, Layout};
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ops::Deref;
use std::ptr::{null, NonNull};
use std::sync::LazyLock;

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

// Not for other programs that load ours as a library.
std::arch::global_asm!(
    ".hidden talon_host_alloc",
    ".hidden talon_host_alloc_zeroed",
    ".hidden talon_host_realloc",
    ".hidden talon_host_free"
);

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
        dict.map_or_else(|| Self::with(&[], TABLE_LOG as i32), |dict| Self::with(&dict.0, 0))
    }

    /// For parts of a file, which are much larger than blocks.
    pub(crate) fn for_frames() -> Self {
        Self::with(&[], 0)
    }

    fn with(dict: &[u8], window_log: i32) -> Self {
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

// SAFETY: it belongs to no thread, and packing needs it alone.
unsafe impl Send for Packer<'_> {}

impl Drop for Packer<'_> {
    fn drop(&mut self) {
        if let Some(packer) = self.0 {
            // SAFETY: nothing uses it after this.
            unsafe { talon_bunzstd_packer_free(packer) };
        }
    }
}

pub(crate) struct UnpackDict {
    /// `None` if the bytes are damaged. Then no block can be read.
    parsed: Option<Handle>,
    /// `parsed` points into it.
    _bytes: Buffer,
}

// SAFETY: a dictionary does not change after it was made.
unsafe impl Send for UnpackDict {}
// SAFETY: as above.
unsafe impl Sync for UnpackDict {}

impl UnpackDict {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        let bytes = Buffer::copy(bytes);
        // SAFETY: the library reads the bytes until `drop` frees the handle. They stay in place when
        // `Self` moves, nothing writes to them, and they are freed after `drop`, as every field is.
        let parsed = unsafe { talon_bunzstd_dict_new(bytes.as_ptr(), bytes.len()) };
        Self { parsed, _bytes: bytes }
    }
}

impl Drop for UnpackDict {
    fn drop(&mut self) {
        if let Some(dict) = self.parsed {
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

/// Bun's decoder is fast only under two conditions, in src/highway/unzstd/sequences at commit
/// f4d77acea:
/// - The output starts at 2 GiB or above: `buffers.out.addr() >= 1 << 31`, x86_64.rs, line 693. Linux
///   puts mappings above. The heap of a program with a fixed address, such as `bun`, is below.
/// - The end of the dictionary is less than 512 MiB from the output: `gap.unsigned_abs()` below
///   `REACH_MAX / 2`, mod.rs, line 120. Neither heaps nor mappings of their own are always that close.
///
/// So both are slots of one region, which is a mapping. Where a condition does not hold, blocks are
/// only read more slowly. Once Bun has neither, a `Vec<u8>` will do for both, as in c.rs. Reported as
/// <https://github.com/oven-sh/bun/issues/51762>.
static SLOTS: LazyLock<Mutex<Vec<&'static mut [u8; SLOT]>>> = LazyLock::new(|| {
    let Ok(region) = MmapOptions::new().len(REGION).no_reserve_swap().map_anon() else {
        return Mutex::default();
    };
    // A huge page would take 2 MiB at the first write. A kernel without them refuses.
    let _ = region.advise(Advice::NoHugePage);
    Mutex::new(Box::leak(Box::new(region)).as_chunks_mut().0.iter_mut().collect())
});
/// Of the address space. Only pages that are written take memory.
const REGION: usize = 256 << 20;
const SLOT: usize = 256 << 10;

enum Place {
    Slot(&'static mut [u8; SLOT]),
    /// For more than a slot holds, or when all are taken.
    Own(MmapMut),
}

/// What blocks are unpacked into, and what holds a dictionary: like a `Vec<u8>`, but in `SLOTS`.
#[derive(Default)]
pub(crate) struct Buffer {
    place: Option<Place>,
    room: usize,
    len: usize,
}

/// Puts bytes that are unpacked already into a buffer.
pub(crate) fn fill_with(out: &mut Buffer, raw: &[u8]) -> bool {
    out.clear();
    if !make_room(out, raw.len()) {
        return false;
    }
    out.room_mut()[..raw.len()].copy_from_slice(raw);
    out.len = raw.len();
    true
}

/// For an empty buffer. Fails when there is no memory for it.
pub(crate) fn make_room(out: &mut Buffer, room: usize) -> bool {
    if out.capacity() >= room {
        return true;
    }
    let Some(more) = room.checked_next_power_of_two().and_then(Buffer::new) else {
        return false;
    };
    *out = more;
    true
}

impl Buffer {
    fn new(room: usize) -> Option<Self> {
        let slot = if (1..=SLOT).contains(&room) { SLOTS.lock().pop() } else { None };
        let place = match slot {
            Some(slot) => Some(Place::Slot(slot)),
            None if room > 0 => Some(Place::Own(MmapMut::map_anon(room).ok()?)),
            None => None,
        };
        Some(Self { place, room, len: 0 })
    }

    pub(crate) fn with_capacity(room: usize) -> Self {
        Self::new(room).expect("out of memory")
    }

    fn room_mut(&mut self) -> &mut [u8] {
        match &mut self.place {
            Some(Place::Slot(slot)) => &mut slot[..self.room],
            Some(Place::Own(map)) => map,
            None => &mut [],
        }
    }

    fn copy(bytes: &[u8]) -> Self {
        let mut copy = Self::with_capacity(bytes.len());
        copy.room_mut().copy_from_slice(bytes);
        copy.len = bytes.len();
        copy
    }

    pub(crate) fn capacity(&self) -> usize {
        self.room
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }
}

impl Deref for Buffer {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.place {
            Some(Place::Slot(slot)) => &slot[..self.len],
            Some(Place::Own(map)) => &map[..self.len],
            None => &[],
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        extern "C" {
            fn madvise(start: *mut c_void, len: usize, advice: i32) -> i32;
        }
        const MADV_DONTNEED: i32 = 4;
        if let Some(Place::Slot(slot)) = self.place.take() {
            // SAFETY: the slot is ours alone and whole pages. They read as zeros after this.
            unsafe { madvise(slot.as_mut_ptr().cast(), slot.len(), MADV_DONTNEED) };
            SLOTS.lock().push(slot);
        }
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
        Some(UnpackDict { parsed: Some(dict), .. }) => dict.as_ptr().cast_const(),
        Some(UnpackDict { parsed: None, .. }) => return false,
    };
    let room = out.room_mut();
    let len = TABLES.with(|tables| {
        let (from, to) = (packed.as_ptr(), room.as_mut_ptr());
        // SAFETY: only this thread uses the tables, and the pointers and lengths are those of slices.
        unsafe { talon_bunzstd_unpack(tables.0, dict, from, packed.len(), to, room.len()) }
    });
    let is_done = len <= room.len();
    out.len = if is_done { len } else { 0 };
    is_done
}

#[cfg(test)]
mod tests {
    use super::{Buffer, SLOT};

    #[test]
    fn buffers_are_where_the_decoder_is_fast() {
        let mut all: Vec<_> = (0..100).map(|_| Buffer::copy(&[7; 9000])).collect();
        all.extend((0..100).map(|_| Buffer::with_capacity(SLOT)));
        let starts: Vec<_> = all.iter().map(|buffer| buffer.as_ptr() as usize).collect();
        let (first, last) = (starts.iter().min().unwrap(), starts.iter().max().unwrap());
        assert!(*first >= 1 << 31 && last + SLOT - first < 512 << 20, "{first:x} {last:x}");
        // What was given back comes again, empty.
        drop(all);
        let mut again = Buffer::with_capacity(SLOT);
        assert!(again.room_mut().iter().all(|&byte| byte == 0));
        assert!(Buffer::with_capacity(SLOT + 1).room_mut().len() > SLOT);
    }
}
