use crate::own_file;
use memmap2::{Mmap, MmapMut, MmapOptions};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;
use std::sync::atomic::{fence, AtomicBool, AtomicU64, Ordering};

const SHM_MAGIC: u64 = 0x544C_5348_4D31_0001;
const SHM_SIZE: usize = 64;

/// Returns `true` when `path` is a regular file starting with TalonSearch's 8-byte `SHM_MAGIC`.
pub(crate) fn has_magic(path: &Path) -> bool {
    use std::io::Read;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < 8 {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 8];
    file.read_exact(&mut buf).is_ok() && u64::from_le_bytes(buf) == SHM_MAGIC
}

const OFF_GENERATION: usize = 8;
const OFF_WAL_OFFSET: usize = 16;
const OFF_WRITER_STATE: usize = 24;
const OFF_HEARTBEAT_MS: usize = 32;
const OFF_LAST_SYNC_MS: usize = 40;
const OFF_SOURCE_LSN: usize = 48;
const OFF_HEALTH_SEQ: usize = 56;

/// Maximum seqlock read attempts before yielding `None` (prevents hanging if a writer crashed mid-write).
const SEQLOCK_MAX_RETRIES: usize = 64;

mod decimal_u64 {
    use serde::{de, Deserializer, Serializer};

    #[expect(clippy::trivially_copy_pass_by_ref, reason = "serde with requires &T signature")]
    pub(super) fn serialize<S: Serializer>(val: &u64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&val.to_string())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        struct Visitor;

        impl de::Visitor<'_> for Visitor {
            type Value = u64;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a decimal string or unsigned 64-bit integer")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<u64, E> {
                v.parse::<u64>().map_err(E::custom)
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<u64, E> {
                Ok(v)
            }
        }

        d.deserialize_any(Visitor)
    }
}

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

/// Writer health/staleness snapshot read from `state.shm` (`[24..64]`) via a seqlock without IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WriterHealth {
    pub state: WriterHealthState,
    pub heartbeat_ms: u64,
    pub last_sync_ms: u64,
    /// Monotonic source LSN or replication cursor; serialized as a lossless decimal string in JSON.
    #[serde(with = "decimal_u64")]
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

#[derive(Debug, Default)]
struct WriterHealthFlags {
    stream_stale: bool,
    comparison_stale: bool,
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
/// - `[56..64]`: `health_seq: AtomicU64` (seqlock counter: even = stable, odd = writer updating `[24..56]`)
#[derive(Debug)]
pub struct ShmWriter {
    mmap: MmapMut,
    health_flags: Mutex<WriterHealthFlags>,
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
        let writer = Self { mmap, health_flags: Mutex::new(WriterHealthFlags::default()) };
        writer.publish(generation, wal_offset);
        // Clear any prior writer's health metadata atomically via the seqlock so an ordinary writer
        // never inherits stale CDC health (and any odd sequence left by a crashed writer recovers).
        writer.clear_health();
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

    fn read_health_locked(&self) -> WriterHealth {
        WriterHealth {
            state: WriterHealthState::from_u64(
                self.atomic_at(OFF_WRITER_STATE).load(Ordering::Relaxed),
            ),
            heartbeat_ms: self.atomic_at(OFF_HEARTBEAT_MS).load(Ordering::Relaxed),
            last_sync_ms: self.atomic_at(OFF_LAST_SYNC_MS).load(Ordering::Relaxed),
            source_lsn: self.atomic_at(OFF_SOURCE_LSN).load(Ordering::Relaxed),
        }
    }

    fn write_health_locked(&self, health: WriterHealth) {
        let seq = self.atomic_at(OFF_HEALTH_SEQ).load(Ordering::Relaxed);
        let writing = seq.wrapping_add(1) | 1;
        self.atomic_at(OFF_HEALTH_SEQ).store(writing, Ordering::Relaxed);
        fence(Ordering::Release);
        self.atomic_at(OFF_WRITER_STATE).store(health.state.as_u64(), Ordering::Relaxed);
        self.atomic_at(OFF_HEARTBEAT_MS).store(health.heartbeat_ms, Ordering::Relaxed);
        self.atomic_at(OFF_LAST_SYNC_MS).store(health.last_sync_ms, Ordering::Relaxed);
        self.atomic_at(OFF_SOURCE_LSN).store(health.source_lsn, Ordering::Relaxed);
        self.atomic_at(OFF_HEALTH_SEQ).store(writing.wrapping_add(1), Ordering::Release);
    }

    /// Clears health slots back to unset (`Unknown` / all zero) via the seqlock.
    pub fn clear_health(&self) {
        let mut flags = self.health_flags.lock();
        *flags = WriterHealthFlags::default();
        self.write_health_locked(WriterHealth::default());
    }

    /// Publishes writer health metadata into bytes `[24..56]` of `state.shm` under the seqlock.
    pub fn publish_health(
        &self,
        state: WriterHealthState,
        heartbeat_ms: u64,
        last_sync_ms: u64,
        source_lsn: u64,
    ) {
        let _flags = self.health_flags.lock();
        self.write_health_locked(WriterHealth { state, heartbeat_ms, last_sync_ms, source_lsn });
    }

    /// Atomically reads, transforms, and publishes writer health under the writer's health mutex.
    pub fn update_health(&self, f: impl FnOnce(WriterHealth) -> WriterHealth) -> WriterHealth {
        let _flags = self.health_flags.lock();
        let current = self.read_health_locked();
        let next = f(current);
        self.write_health_locked(next);
        next
    }

    /// Atomically records CDC stream health/progress under the writer's health mutex.
    /// Keeps `Stale` when an independent followed-query comparison failure is still active.
    pub fn record_stream_health(
        &self,
        stream_ok: bool,
        fallback_state: WriterHealthState,
        heartbeat_ms: u64,
        sync_completed: bool,
        source_lsn: Option<u64>,
    ) -> WriterHealth {
        let mut flags = self.health_flags.lock();
        flags.stream_stale = !stream_ok;
        let prev = self.read_health_locked();
        let state = if stream_ok {
            if flags.comparison_stale {
                WriterHealthState::Stale
            } else {
                WriterHealthState::Ready
            }
        } else {
            fallback_state
        };
        let last_sync_ms = if sync_completed { heartbeat_ms } else { prev.last_sync_ms };
        let lsn = source_lsn.filter(|&v| v > 0).unwrap_or(prev.source_lsn);
        let next = WriterHealth { state, heartbeat_ms, last_sync_ms, source_lsn: lsn };
        self.write_health_locked(next);
        next
    }

    /// Atomically records a followed-query comparison outcome under the writer's health mutex.
    /// Comparison failures stay sticky across stream reconnects until a comparison or full fill succeeds.
    pub fn record_comparison_health(&self, ok: bool, heartbeat_ms: u64) -> WriterHealth {
        let mut flags = self.health_flags.lock();
        flags.comparison_stale = !ok;
        let prev = self.read_health_locked();
        let state = if !ok || flags.stream_stale {
            WriterHealthState::Stale
        } else if prev.state == WriterHealthState::Filling {
            WriterHealthState::Filling
        } else {
            WriterHealthState::Ready
        };
        let last_sync_ms = if ok { heartbeat_ms } else { prev.last_sync_ms };
        let next = WriterHealth { state, heartbeat_ms, last_sync_ms, source_lsn: prev.source_lsn };
        self.write_health_locked(next);
        next
    }

    /// Clears a sticky comparison failure flag (e.g. after a full table/query refill completes).
    pub fn clear_comparison_stale(&self) {
        let mut flags = self.health_flags.lock();
        flags.comparison_stale = false;
    }

    pub fn writer_health(&self) -> Option<WriterHealth> {
        let _flags = self.health_flags.lock();
        let health = self.read_health_locked();
        (!health.is_unset()).then_some(health)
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

    /// Reads a consistent writer health snapshot from bytes `[24..64]` of `state.shm` via the
    /// seqlock (`health_seq`). Returns `None` when unset or if the sequence stays odd (e.g. writer
    /// crashed mid-update).
    #[inline]
    pub fn writer_health(&self) -> Option<WriterHealth> {
        for attempt in 0..SEQLOCK_MAX_RETRIES {
            let seq1 = self.atomic_at(OFF_HEALTH_SEQ).load(Ordering::Acquire);
            if seq1 & 1 != 0 {
                if attempt < 8 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
                continue;
            }
            let state = WriterHealthState::from_u64(
                self.atomic_at(OFF_WRITER_STATE).load(Ordering::Relaxed),
            );
            let heartbeat_ms = self.atomic_at(OFF_HEARTBEAT_MS).load(Ordering::Relaxed);
            let last_sync_ms = self.atomic_at(OFF_LAST_SYNC_MS).load(Ordering::Relaxed);
            let source_lsn = self.atomic_at(OFF_SOURCE_LSN).load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            let seq2 = self.atomic_at(OFF_HEALTH_SEQ).load(Ordering::Relaxed);
            if seq1 == seq2 {
                let health = WriterHealth { state, heartbeat_ms, last_sync_ms, source_lsn };
                return (!health.is_unset()).then_some(health);
            }
            std::hint::spin_loop();
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TempDir;
    use std::sync::Arc;

    #[test]
    fn writer_health_defaults_to_unset_and_keeps_64_byte_file() {
        let dir = TempDir::of("shm", "health_default", true);
        let path = dir.0.join("state.shm");
        let writer = ShmWriter::open_or_create(&path, 3, 128).unwrap();
        let reader = ShmReader::open(&path).unwrap();

        assert_eq!(std::fs::metadata(&path).unwrap().len(), SHM_SIZE as u64);
        assert_eq!(reader.snapshot_versions(), (3, 128));
        assert_eq!(reader.writer_health(), None);
        assert_eq!(writer.writer_health(), None);
    }

    #[test]
    fn writer_health_transitions_and_reopen_clear_are_immediately_visible() {
        let dir = TempDir::of("shm", "health_live", true);
        let path = dir.0.join("state.shm");
        let writer = ShmWriter::open_or_create(&path, 1, 0).unwrap();
        let reader = ShmReader::open(&path).unwrap();

        writer.publish_health(WriterHealthState::Filling, 1_700_000_000_100, 0, 0);
        assert_eq!(
            reader.writer_health(),
            Some(WriterHealth {
                state: WriterHealthState::Filling,
                heartbeat_ms: 1_700_000_000_100,
                last_sync_ms: 0,
                source_lsn: 0,
            })
        );

        let large_lsn: u64 = 9_007_199_254_741_523; // > 2^53 - 1
        writer.publish_health(
            WriterHealthState::Ready,
            1_700_000_001_000,
            1_700_000_001_000,
            large_lsn,
        );
        let ready = reader.writer_health().unwrap();
        assert_eq!(ready.state, WriterHealthState::Ready);
        assert_eq!(ready.source_lsn, large_lsn);

        // JSON serializes source_lsn as a lossless decimal string and accepts string or integer on deserialize.
        let json = serde_json::to_value(ready).unwrap();
        assert_eq!(json["source_lsn"], "9007199254741523");
        let roundtrip: WriterHealth = serde_json::from_value(json).unwrap();
        assert_eq!(roundtrip, ready);
        let from_int: WriterHealth = serde_json::from_str(
            r#"{"state":"ready","heartbeat_ms":1,"last_sync_ms":2,"source_lsn":42}"#,
        )
        .unwrap();
        assert_eq!(from_int.source_lsn, 42);

        // Generation/WAL publishes do not clobber health slots, and health publishes do not clobber versions.
        writer.publish(2, 4096);
        assert_eq!(reader.snapshot_versions(), (2, 4096));
        assert_eq!(reader.writer_health(), Some(ready));

        // Reopening with a fresh writer clears prior health so ordinary writers do not inherit stale CDC health.
        drop(writer);
        let reopened = ShmWriter::open_or_create(&path, 2, 4096).unwrap();
        assert_eq!(reopened.writer_health(), None);
        assert_eq!(reader.writer_health(), None);
        assert_eq!(reader.snapshot_versions(), (2, 4096));
    }

    #[test]
    fn seqlock_prevents_torn_reads_under_concurrent_updates_and_handles_crashed_writer() {
        let dir = TempDir::of("shm", "health_seqlock", true);
        let path = dir.0.join("state.shm");
        let writer = Arc::new(ShmWriter::open_or_create(&path, 1, 0).unwrap());
        let a = WriterHealth {
            state: WriterHealthState::Ready,
            heartbeat_ms: 1_111_111_111_111,
            last_sync_ms: 1_111_111_111_000,
            source_lsn: 0x1111_2222_3333_4444,
        };
        let b = WriterHealth {
            state: WriterHealthState::Stale,
            heartbeat_ms: 2_222_222_222_222,
            last_sync_ms: 2_222_222_222_000,
            source_lsn: 0xAAAA_BBBB_CCCC_DDDD,
        };
        writer.publish_health(a.state, a.heartbeat_ms, a.last_sync_ms, a.source_lsn);

        let done = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..4 {
            let p = path.clone();
            let d = Arc::clone(&done);
            readers.push(std::thread::spawn(move || {
                let reader = ShmReader::open(&p).unwrap();
                let mut seen = 0usize;
                while !d.load(Ordering::Relaxed) || seen < 2_000 {
                    if let Some(h) = reader.writer_health() {
                        assert!(h == a || h == b, "observed torn WriterHealth snapshot: {h:?}");
                        seen += 1;
                    }
                }
            }));
        }
        for i in 0..20_000usize {
            let next = if i % 2 == 0 { b } else { a };
            writer.publish_health(
                next.state,
                next.heartbeat_ms,
                next.last_sync_ms,
                next.source_lsn,
            );
        }
        done.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().unwrap();
        }

        // Simulated crashed writer leaving health_seq odd: reader returns None promptly without hanging.
        let reader = ShmReader::open(&path).unwrap();
        writer.atomic_at(OFF_HEALTH_SEQ).store(7, Ordering::Release);
        assert_eq!(reader.writer_health(), None);

        // Reopening recovers from the odd sequence cleanly.
        drop(writer);
        let recovered = ShmWriter::open_or_create(&path, 1, 0).unwrap();
        recovered.publish_health(a.state, a.heartbeat_ms, a.last_sync_ms, a.source_lsn);
        assert_eq!(reader.writer_health(), Some(a));
    }

    #[test]
    fn comparison_failure_and_concurrent_commit_compose_in_both_orders_and_survive_reconnect() {
        let dir = TempDir::of("shm", "health_compose", true);
        let path = dir.0.join("state.shm");

        // Order 1: comparison fails, then commit arrives, then stream reconnects.
        {
            let writer = ShmWriter::open_or_create(&path, 1, 0).unwrap();
            writer.record_stream_health(true, WriterHealthState::Ready, 100, true, Some(10));
            writer.record_comparison_health(false, 200);
            writer.record_stream_health(true, WriterHealthState::Ready, 300, true, Some(50));
            let h = writer.writer_health().unwrap();
            assert_eq!(h.state, WriterHealthState::Stale);
            assert_eq!(h.source_lsn, 50);

            // Stream drop + reconnect does not clear comparison_stale.
            writer.record_stream_health(false, WriterHealthState::Stale, 350, false, None);
            writer.record_stream_health(true, WriterHealthState::Ready, 400, false, Some(50));
            let h = writer.writer_health().unwrap();
            assert_eq!(h.state, WriterHealthState::Stale);
            assert_eq!(h.last_sync_ms, 300);

            // Successful comparison clears comparison_stale and restores Ready.
            writer.record_comparison_health(true, 500);
            let h = writer.writer_health().unwrap();
            assert_eq!(h.state, WriterHealthState::Ready);
            assert_eq!(h.last_sync_ms, 500);
            assert_eq!(h.source_lsn, 50);
        }

        // Order 2: commit arrives, then comparison fails.
        {
            let writer = ShmWriter::open_or_create(&path, 1, 0).unwrap();
            writer.record_stream_health(true, WriterHealthState::Ready, 100, true, Some(50));
            writer.record_comparison_health(false, 200);
            let h = writer.writer_health().unwrap();
            assert_eq!(h.state, WriterHealthState::Stale);
            assert_eq!(h.source_lsn, 50);
            assert_eq!(h.last_sync_ms, 100);
        }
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
