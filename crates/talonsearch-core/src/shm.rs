use crate::own_file;
use memmap2::{Mmap, MmapMut, MmapOptions};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const SHM_MAGIC: u64 = 0x544C_5348_4D31_0001;
const SHM_SIZE: usize = 64;

const OFF_GENERATION: usize = 8;
const OFF_WAL_OFFSET: usize = 16;
const OFF_WRITER_STATE: usize = 24;
const OFF_HEARTBEAT_MS: usize = 32;
const OFF_LAST_SYNC_MS: usize = 40;
const OFF_SOURCE_LSN: usize = 48;

/// Lifecycle state published by a single writer into `state.shm` (`[24..32]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriterHealthState {
    #[default]
    Unknown,
    Ready,
    Filling,
    Stale,
}

impl WriterHealthState {
    #[inline]
    pub const fn as_u64(self) -> u64 {
        match self {
            Self::Unknown => 0,
            Self::Ready => 1,
            Self::Filling => 2,
            Self::Stale => 3,
        }
    }

    #[inline]
    pub const fn from_u64(raw: u64) -> Self {
        match raw {
            1 => Self::Ready,
            2 => Self::Filling,
            3 => Self::Stale,
            _ => Self::Unknown,
        }
    }
}

/// Writer health/staleness snapshot read from `state.shm` (`[24..56]`) in ~1 ns without IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WriterHealth {
    pub state: WriterHealthState,
    pub heartbeat_ms: u64,
    pub last_sync_ms: u64,
    pub source_lsn: u64,
}

impl WriterHealth {
    /// Returns `true` when no writer has published health metadata yet (all slots zero).
    #[inline]
    pub const fn is_unset(&self) -> bool {
        matches!(self.state, WriterHealthState::Unknown)
            && self.heartbeat_ms == 0
            && self.last_sync_ms == 0
            && self.source_lsn == 0
    }
}

/// Current Unix epoch time in milliseconds, or `0` on targets without a wall clock (such as wasm).
#[inline]
pub fn now_unix_ms() -> u64 {
    #[cfg(not(target_family = "wasm"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
    #[cfg(target_family = "wasm")]
    {
        0
    }
}

/// 64-byte memory-mapped coordination header (`state.shm`) for hybrid single-writer / multi-reader live sync.
///
/// Layout:
/// - `[0..8]`: `magic: u64`
/// - `[8..16]`: `generation: AtomicU64` (incremented on every compacted segment swap)
/// - `[16..24]`: `wal_offset: AtomicU64` (byte offset of last committed CRC32 frame in `l0.wal`)
/// - `[24..32]`: `writer_state: AtomicU64` (`0 = unknown`, `1 = ready`, `2 = filling`, `3 = stale`)
/// - `[32..40]`: `heartbeat_ms: AtomicU64` (Unix epoch ms when writer last updated state/heartbeat)
/// - `[40..48]`: `last_sync_ms: AtomicU64` (Unix epoch ms when last CDC/timer sync or write completed)
/// - `[48..56]`: `source_lsn: AtomicU64` (optional monotonic source LSN / sync cursor; `0` when unset)
/// - `[56..64]`: reserved (`0`)
#[derive(Debug)]
pub struct ShmWriter {
    mmap: MmapMut,
}

impl ShmWriter {
    pub fn open_or_create(path: &Path, generation: u64, wal_offset: u64) -> io::Result<Self> {
        let file = own_file::open_or_create(path)?;
        if file.metadata()?.len() < SHM_SIZE as u64 {
            file.set_len(SHM_SIZE as u64)?;
        }
        #[expect(unsafe_code, reason = "mmap state.shm fixed 64-byte atomic coordination header")]
        let mut mmap = unsafe { MmapOptions::new().len(SHM_SIZE).map_mut(&file)? };
        mmap[0..8].copy_from_slice(&SHM_MAGIC.to_le_bytes());
        let writer = Self { mmap };
        writer.publish(generation, wal_offset);
        Ok(writer)
    }

    #[inline]
    fn atomic_at(&self, offset: usize) -> &AtomicU64 {
        debug_assert!(offset % 8 == 0 && offset + 8 <= SHM_SIZE);
        #[expect(unsafe_code, reason = "aligned 8-byte slot in 64-byte mmap header")]
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "mmap base is page-aligned so 8-byte header offsets are 8-byte aligned"
        )]
        unsafe {
            &*(self.mmap.as_ptr().add(offset).cast::<AtomicU64>())
        }
    }

    #[inline]
    pub fn publish(&self, generation: u64, wal_offset: u64) {
        self.atomic_at(OFF_WAL_OFFSET).store(wal_offset, Ordering::Release);
        self.atomic_at(OFF_GENERATION).store(generation, Ordering::Release);
    }

    #[inline]
    pub fn publish_wal_offset(&self, wal_offset: u64) {
        self.atomic_at(OFF_WAL_OFFSET).store(wal_offset, Ordering::Release);
    }

    /// Publishes writer health metadata into bytes `[24..56]` of `state.shm`.
    /// Stores fields before `writer_state` with Release ordering so readers observing a state
    /// transition (e.g. `Filling -> Ready`) see the accompanying timestamps and LSN.
    #[inline]
    pub fn publish_health(
        &self,
        state: WriterHealthState,
        heartbeat_ms: u64,
        last_sync_ms: u64,
        source_lsn: u64,
    ) {
        self.atomic_at(OFF_SOURCE_LSN).store(source_lsn, Ordering::Release);
        self.atomic_at(OFF_LAST_SYNC_MS).store(last_sync_ms, Ordering::Release);
        self.atomic_at(OFF_HEARTBEAT_MS).store(heartbeat_ms, Ordering::Release);
        self.atomic_at(OFF_WRITER_STATE).store(state.as_u64(), Ordering::Release);
    }

    #[inline]
    pub fn writer_health(&self) -> WriterHealth {
        let state =
            WriterHealthState::from_u64(self.atomic_at(OFF_WRITER_STATE).load(Ordering::Acquire));
        let heartbeat_ms = self.atomic_at(OFF_HEARTBEAT_MS).load(Ordering::Acquire);
        let last_sync_ms = self.atomic_at(OFF_LAST_SYNC_MS).load(Ordering::Acquire);
        let source_lsn = self.atomic_at(OFF_SOURCE_LSN).load(Ordering::Acquire);
        WriterHealth { state, heartbeat_ms, last_sync_ms, source_lsn }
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
        let file = crate::own_file::open_read_regular(path)?;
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

    #[inline]
    fn atomic_at(&self, offset: usize) -> &AtomicU64 {
        debug_assert!(offset % 8 == 0 && offset + 8 <= SHM_SIZE);
        #[expect(unsafe_code, reason = "aligned 8-byte atomic load from 64-byte mmap header")]
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "mmap base is page-aligned so 8-byte header offsets are 8-byte aligned"
        )]
        unsafe {
            &*(self.mmap.as_ptr().add(offset).cast::<AtomicU64>())
        }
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
        let generation = self.atomic_at(OFF_GENERATION).load(Ordering::Acquire);
        let wal_offset = self.atomic_at(OFF_WAL_OFFSET).load(Ordering::Acquire);
        (generation, wal_offset)
    }

    /// Reads the writer's live health/staleness metadata from bytes `[24..56]` of `state.shm`.
    #[inline]
    pub fn writer_health(&self) -> WriterHealth {
        let state =
            WriterHealthState::from_u64(self.atomic_at(OFF_WRITER_STATE).load(Ordering::Acquire));
        let heartbeat_ms = self.atomic_at(OFF_HEARTBEAT_MS).load(Ordering::Acquire);
        let last_sync_ms = self.atomic_at(OFF_LAST_SYNC_MS).load(Ordering::Acquire);
        let source_lsn = self.atomic_at(OFF_SOURCE_LSN).load(Ordering::Acquire);
        WriterHealth { state, heartbeat_ms, last_sync_ms, source_lsn }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TempDir;

    #[test]
    fn writer_health_defaults_to_unset_and_keeps_64_byte_file() {
        let dir = TempDir::of("shm", "health_default", true);
        let path = dir.0.join("state.shm");
        let writer = ShmWriter::open_or_create(&path, 3, 128).unwrap();
        let reader = ShmReader::open(&path).unwrap();

        assert_eq!(std::fs::metadata(&path).unwrap().len(), SHM_SIZE as u64);
        assert_eq!(reader.snapshot_versions(), (3, 128));
        assert!(reader.writer_health().is_unset());
        assert!(writer.writer_health().is_unset());
        assert_eq!(
            reader.writer_health(),
            WriterHealth {
                state: WriterHealthState::Unknown,
                heartbeat_ms: 0,
                last_sync_ms: 0,
                source_lsn: 0,
            }
        );
    }

    #[test]
    fn writer_health_transitions_are_immediately_visible_to_reader() {
        let dir = TempDir::of("shm", "health_live", true);
        let path = dir.0.join("state.shm");
        let writer = ShmWriter::open_or_create(&path, 1, 0).unwrap();
        let reader = ShmReader::open(&path).unwrap();

        writer.publish_health(WriterHealthState::Filling, 1_700_000_000_100, 0, 0);
        let h = reader.writer_health();
        assert!(!h.is_unset());
        assert_eq!(
            h,
            WriterHealth {
                state: WriterHealthState::Filling,
                heartbeat_ms: 1_700_000_000_100,
                last_sync_ms: 0,
                source_lsn: 0,
            }
        );

        writer.publish_health(
            WriterHealthState::Ready,
            1_700_000_001_000,
            1_700_000_001_000,
            0x0000_0001_016B_3748,
        );
        assert_eq!(
            reader.writer_health(),
            WriterHealth {
                state: WriterHealthState::Ready,
                heartbeat_ms: 1_700_000_001_000,
                last_sync_ms: 1_700_000_001_000,
                source_lsn: 0x0000_0001_016B_3748,
            }
        );

        // Generation/WAL publishes do not clobber health slots, and health publishes do not clobber versions.
        writer.publish(2, 4096);
        assert_eq!(reader.snapshot_versions(), (2, 4096));
        assert_eq!(reader.writer_health().state, WriterHealthState::Ready);
        assert_eq!(reader.writer_health().source_lsn, 0x0000_0001_016B_3748);

        writer.publish_health(
            WriterHealthState::Stale,
            1_700_000_009_000,
            1_700_000_001_000,
            0x0000_0001_016B_3748,
        );
        assert_eq!(reader.writer_health().state, WriterHealthState::Stale);
        assert_eq!(reader.writer_health().heartbeat_ms, 1_700_000_009_000);
        assert_eq!(reader.writer_health().last_sync_ms, 1_700_000_001_000);
        assert_eq!(reader.snapshot_versions(), (2, 4096));

        // Reserved bytes [56..64] remain zeroed.
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), SHM_SIZE);
        assert_eq!(&bytes[56..64], &[0u8; 8]);
    }

    #[test]
    fn unknown_writer_state_code_decodes_safely_as_unknown() {
        assert_eq!(WriterHealthState::from_u64(0), WriterHealthState::Unknown);
        assert_eq!(WriterHealthState::from_u64(1), WriterHealthState::Ready);
        assert_eq!(WriterHealthState::from_u64(2), WriterHealthState::Filling);
        assert_eq!(WriterHealthState::from_u64(3), WriterHealthState::Stale);
        assert_eq!(WriterHealthState::from_u64(99), WriterHealthState::Unknown);
        assert_eq!(serde_json::to_string(&WriterHealthState::Ready).unwrap(), "\"ready\"");
        assert_eq!(serde_json::to_string(&WriterHealthState::Filling).unwrap(), "\"filling\"");
        assert_eq!(serde_json::to_string(&WriterHealthState::Stale).unwrap(), "\"stale\"");
        assert_eq!(serde_json::to_string(&WriterHealthState::Unknown).unwrap(), "\"unknown\"");
    }
}
