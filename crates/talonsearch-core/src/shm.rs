use memmap2::{Mmap, MmapMut};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const SHM_MAGIC: u64 = 0x544C_5348_4D31_0001;
const SHM_SIZE: usize = 64;

/// 64-byte memory-mapped coordination header (`state.shm`) for hybrid single-writer / multi-reader live sync.
///
/// Layout:
/// - `[0..8]`: `magic: u64`
/// - `[8..16]`: `generation: AtomicU64` (incremented on every compacted segment swap)
/// - `[16..24]`: `wal_offset: AtomicU64` (byte offset of last committed CRC32 frame in `l0.wal`)
#[derive(Debug)]
pub struct ShmWriter {
    mmap: MmapMut,
}

impl ShmWriter {
    pub fn open_or_create(path: &Path, generation: u64, wal_offset: u64) -> io::Result<Self> {
        let file =
            OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        if file.metadata()?.len() < SHM_SIZE as u64 {
            // Not `set_len`: a full disk would then end the process at the first write to the map.
            (&file).write_all(&[0; SHM_SIZE])?;
        }
        #[expect(unsafe_code, reason = "mmap state.shm fixed 64-byte atomic coordination header")]
        let mut mmap = unsafe { MmapMut::map_mut(&file)? };
        mmap[0..8].copy_from_slice(&SHM_MAGIC.to_le_bytes());
        let writer = Self { mmap };
        writer.publish(generation, wal_offset);
        Ok(writer)
    }

    #[inline]
    fn gen_atomic(&self) -> &AtomicU64 {
        #[expect(unsafe_code, reason = "aligned 8-byte slot in 64-byte mmap header")]
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "mmap base is page-aligned so +8 is 8-byte aligned"
        )]
        unsafe {
            &*(self.mmap.as_ptr().add(8).cast::<AtomicU64>())
        }
    }

    #[inline]
    fn wal_atomic(&self) -> &AtomicU64 {
        #[expect(unsafe_code, reason = "aligned 8-byte slot in 64-byte mmap header")]
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "mmap base is page-aligned so +16 is 8-byte aligned"
        )]
        unsafe {
            &*(self.mmap.as_ptr().add(16).cast::<AtomicU64>())
        }
    }

    #[inline]
    pub fn publish(&self, generation: u64, wal_offset: u64) {
        self.wal_atomic().store(wal_offset, Ordering::Release);
        self.gen_atomic().store(generation, Ordering::Release);
    }

    #[inline]
    pub fn publish_wal_offset(&self, wal_offset: u64) {
        self.wal_atomic().store(wal_offset, Ordering::Release);
    }
}

/// Read-only view of `state.shm` allowing co-located embedded readers to check writer updates in ~1 ns.
#[derive(Debug)]
pub struct ShmReader {
    mmap: Mmap,
    /// The device and number of the mapped file. The mapping keeps both from being used again.
    file_id: (u64, u64),
    replaced: AtomicBool,
}

/// The same for every file on Windows, which does not move a directory with an open file.
fn file_id(m: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (m.dev(), m.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        (0, 0)
    }
}

impl ShmReader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        if metadata.len() < SHM_SIZE as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "state.shm too small"));
        }
        #[expect(unsafe_code, reason = "read-only mmap of fixed 64-byte state.shm header")]
        let mmap = unsafe { Mmap::map(&file)? };
        let magic = u64::from_le_bytes(mmap[0..8].try_into().unwrap());
        if magic != SHM_MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad state.shm magic"));
        }
        Ok(Self { mmap, file_id: file_id(&metadata), replaced: AtomicBool::new(false) })
    }

    /// Whether `path` is still the mapped file. When it is, files read before this call from the
    /// same directory are not those of an index that was put in its place.
    pub fn is_still(&self, path: &Path) -> bool {
        // Missing for a moment while one directory takes the place of the other.
        let Ok(now) = std::fs::metadata(path) else {
            return false;
        };
        let same = file_id(&now) == self.file_id;
        if !same {
            self.replaced.store(true, Ordering::Relaxed);
        }
        same
    }

    /// Whether `is_still` has found another file.
    pub fn is_replaced(&self) -> bool {
        self.replaced.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn snapshot_versions(&self) -> (u64, u64) {
        #[expect(unsafe_code, reason = "aligned 8-byte atomic loads from 64-byte mmap header")]
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "mmap base is page-aligned so +8/+16 are 8-byte aligned"
        )]
        unsafe {
            let gen_ref = &*(self.mmap.as_ptr().add(8).cast::<AtomicU64>());
            let wal_ref = &*(self.mmap.as_ptr().add(16).cast::<AtomicU64>());
            let generation = gen_ref.load(Ordering::Acquire);
            let wal_offset = wal_ref.load(Ordering::Acquire);
            (generation, wal_offset)
        }
    }
}
