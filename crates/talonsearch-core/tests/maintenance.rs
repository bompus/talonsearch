//! Writes, flushes, merges and readers at the same time, and what is left after a crash.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use talonsearch_core::parser::parse_query;
use talonsearch_core::shm::ShmWriter;
use talonsearch_core::{DocInput, IndexSchema, SearchRequest, TalonEngine};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("talon_maint_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn doc(id: u64, version: u64) -> DocInput {
    DocInput {
        id,
        tenant_id: 1,
        title: format!("key{id}"),
        body: format!("version{version} common"),
        year: version as u32,
        ..DocInput::default()
    }
}

fn open(dir: &Path) -> TalonEngine {
    TalonEngine::open_or_create(dir, IndexSchema::default()).unwrap()
}

fn count(eng: &TalonEngine) -> usize {
    let req = SearchRequest { need_exact_total: true, ..parse_query("common", 1) };
    eng.search(&req).total_hits as usize
}

/// Every document found, read back one by one and counted by a search.
fn check(eng: &TalonEngine, want: &BTreeMap<u64, u64>, ids: u64) {
    for id in 0..ids {
        let got = eng.get_doc(id).map(|d| u64::from(d.year));
        assert_eq!(got, want.get(&id).copied(), "document {id}");
        let hits = eng.search_parsed(&format!("key{id}"), 10).hits;
        assert_eq!(hits.len(), usize::from(want.contains_key(&id)), "search for document {id}");
    }
    assert_eq!(count(eng), want.len(), "all documents");
}

#[test]
fn a_crash_between_the_new_segment_and_the_new_log_loses_nothing() {
    let dir = TempDir::new("crash");
    let eng = open(&dir.0);
    eng.upsert((0..50).map(|i| doc(i, 1)).collect()).unwrap();
    eng.flush_l0(1).unwrap();
    eng.upsert((20..80).map(|i| doc(i, 2)).collect()).unwrap();
    eng.delete_batch_live(&[5, 25]).unwrap();
    let wal = fs::read(dir.0.join("l0.wal")).unwrap();
    eng.flush_l0(1).unwrap();
    drop(eng);
    // The state on disk after the manifest was replaced and before the WAL was.
    fs::write(dir.0.join("l0.wal"), wal).unwrap();
    // What a crash during a flush and a merge leaves behind.
    fs::create_dir(dir.0.join("seg_900")).unwrap();
    fs::write(dir.0.join("seg_900/postings.bin"), b"x").unwrap();
    fs::create_dir(dir.0.join("seg_901")).unwrap();
    fs::write(dir.0.join("seg_901/notes.txt"), b"mine").unwrap();
    fs::write(dir.0.join("tomb_9_seg_900.roar"), b"x").unwrap();
    fs::write(dir.0.join("l0.wal.tmp"), b"x").unwrap();
    fs::write(dir.0.join("notes.txt"), b"mine").unwrap();
    let mut want: BTreeMap<u64, u64> = (0..50).map(|i| (i, 1)).collect();
    want.extend((20..80).map(|i| (i, 2)));
    want.remove(&5);
    want.remove(&25);
    let eng = open(&dir.0);
    check(&eng, &want, 80);
    for gone in ["seg_900", "tomb_9_seg_900.roar", "l0.wal.tmp"] {
        assert!(!dir.0.join(gone).exists(), "{gone}");
    }
    assert!(dir.0.join("notes.txt").exists());
    assert!(dir.0.join("seg_901/notes.txt").exists());
    eng.compact(2).unwrap();
    check(&eng, &want, 80);
}

/// Writers, flushes, merges, bulk writes and two kinds of reader run together. No reader may miss
/// a document that is always present, or see an older version after a newer one.
#[test]
fn writes_flushes_merges_and_readers_run_together() {
    const KEPT: u64 = 40;
    const IDS: u64 = 400;
    let dir = TempDir::new("together");
    let eng = open(&dir.0);
    eng.upsert((0..KEPT).map(|i| doc(i, 1)).collect()).unwrap();
    let live = TalonEngine::open_read_only_live(&dir.0).unwrap();
    let stop = AtomicBool::new(false);
    let flushes = AtomicU64::new(0);
    let want = std::thread::scope(|sc| {
        let (e, st) = (&eng, &stop);
        sc.spawn(|| {
            while !st.load(Ordering::Relaxed) {
                e.flush_l0(2).unwrap();
                flushes.fetch_add(1, Ordering::Relaxed);
            }
        });
        sc.spawn(|| {
            while !st.load(Ordering::Relaxed) {
                e.compact_tiered(2).unwrap();
                e.compact(2).unwrap();
            }
        });
        sc.spawn(|| {
            while !st.load(Ordering::Relaxed) {
                e.sync_wal().unwrap();
            }
        });
        for reader in [&eng, &live] {
            sc.spawn(move || {
                let mut seen = vec![0u32; KEPT as usize];
                while !st.load(Ordering::Relaxed) {
                    for id in 0..KEPT {
                        let d = reader.get_doc(id).unwrap_or_else(|| panic!("{id} is missing"));
                        assert!(d.year >= seen[id as usize], "document {id} went back");
                        seen[id as usize] = d.year;
                    }
                }
            });
        }
        let writer = sc.spawn(move || {
            let mut want: BTreeMap<u64, u64> = (0..KEPT).map(|i| (i, 1)).collect();
            let mut s = 42u64;
            for v in 2..1_500u64 {
                s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let id = (s >> 33) % IDS;
                match v % 50 {
                    0 => {
                        // A segment of its own, which empties the memory first.
                        let docs: Vec<_> = (id..IDS.min(id + 60)).map(|i| doc(i, v)).collect();
                        want.extend(docs.iter().map(|d| (d.id, v)));
                        e.ingest_segment_from_docs(&docs, 2).unwrap();
                    }
                    k if k % 5 == 0 && id >= KEPT => {
                        want.remove(&id);
                        e.delete_live(id).unwrap();
                    }
                    _ => {
                        let docs: Vec<_> = (id..IDS.min(id + 3)).map(|i| doc(i, v)).collect();
                        want.extend(docs.iter().map(|d| (d.id, v)));
                        e.upsert(docs).unwrap();
                    }
                }
            }
            st.store(true, Ordering::Relaxed);
            want
        });
        let res = writer.join();
        stop.store(true, Ordering::Relaxed);
        res.unwrap()
    });
    assert!(flushes.load(Ordering::Relaxed) > 5);
    check(&eng, &want, IDS);
    check(&live, &want, IDS);
    drop(eng);
    let eng = open(&dir.0);
    check(&eng, &want, IDS);
    eng.compact(2).unwrap();
    check(&eng, &want, IDS);
    assert_eq!(eng.segment_count(), 1);
}

/// Enough small writes to start the background jobs, then a close while they may be running.
#[test]
fn background_jobs_move_documents_out_of_memory() {
    let dir = TempDir::new("background");
    let eng = open(&dir.0);
    let mut want = BTreeMap::new();
    for v in 0..70u64 {
        let docs: Vec<_> = (0..1_000).map(|i| doc((v * 700 + i) % 60_000, v)).collect();
        want.extend(docs.iter().map(|d| (d.id, v)));
        eng.upsert(docs).unwrap();
    }
    eng.wait_for_maintenance();
    assert!(eng.l0_len() < 40_000, "{} documents still in memory", eng.l0_len());
    assert_eq!(count(&eng), want.len());
    for v in 70..140u64 {
        let docs: Vec<_> = (0..1_000).map(|i| doc((v * 700 + i) % 60_000, v)).collect();
        want.extend(docs.iter().map(|d| (d.id, v)));
        eng.upsert(docs).unwrap();
    }
    drop(eng);
    // An abandoned merge deletes what it wrote.
    let manifest = fs::read_to_string(dir.0.join("manifest.json")).unwrap();
    for f in fs::read_dir(&dir.0).unwrap() {
        let name = f.unwrap().file_name().into_string().unwrap();
        assert!(!name.starts_with("seg_") || manifest.contains(&format!("\"{name}\"")), "{name}");
    }
    let eng = open(&dir.0);
    assert_eq!(count(&eng), want.len());
    for id in (0..60_000).step_by(97) {
        assert_eq!(eng.get_doc(id).map(|d| u64::from(d.year)), want.get(&id).copied(), "{id}");
    }
}

/// A reader opened between the new WAL and its publication must not take the old WAL's length for
/// a position in the new one.
#[test]
fn a_reader_opened_during_a_stalled_flush_sees_later_writes() {
    let dir = TempDir::new("stalled");
    let eng = open(&dir.0);
    eng.upsert_live(doc(1, 1)).unwrap();
    let wal = dir.0.join("l0.wal");
    let old = fs::read(&wal).unwrap();
    eng.flush_l0(1).unwrap();
    // Back to the moment after the manifest was replaced.
    fs::rename(&wal, dir.0.join("next")).unwrap();
    fs::write(&wal, &old).unwrap();
    let shm = ShmWriter::open_or_create(&dir.0.join("state.shm"), 1, old.len() as u64).unwrap();
    let live = TalonEngine::open_read_only_live(&dir.0).unwrap();
    assert_eq!(live.get_doc(1).unwrap().year, 1);
    fs::rename(dir.0.join("next"), &wal).unwrap();
    shm.publish(2, 0);
    eng.upsert_live(doc(1, 2)).unwrap();
    assert_eq!(fs::metadata(&wal).unwrap().len(), old.len() as u64);
    assert_eq!(live.get_doc(1).unwrap().year, 2);
}

#[test]
fn a_reader_catches_up_with_a_writer_that_stopped_before_publishing() {
    let dir = TempDir::new("missed");
    let eng = open(&dir.0);
    eng.upsert_live(doc(1, 1)).unwrap();
    let live = TalonEngine::open_read_only_live(&dir.0).unwrap();
    eng.ingest_segment_from_docs(&[doc(1, 2)], 1).unwrap();
    eng.upsert_live(doc(2, 1)).unwrap();
    let offset = fs::metadata(dir.0.join("l0.wal")).unwrap().len();
    eng.flush_l0(1).unwrap();
    drop(eng);
    let _shm = ShmWriter::open_or_create(&dir.0.join("state.shm"), 3, offset).unwrap();
    assert_eq!(live.get_doc(1).unwrap().year, 2);
    assert_eq!(live.get_doc(2).unwrap().year, 1);
}

#[test]
fn a_failed_background_flush_is_tried_again() {
    let dir = TempDir::new("failed");
    let eng = open(&dir.0);
    // The flush cannot create its WAL while a directory has the name.
    let blocker = dir.0.join("l0.wal.tmp");
    fs::create_dir(&blocker).unwrap();
    eng.upsert_batch_live((0..20_480).map(|i| doc(i, 1)).collect()).unwrap();
    eng.wait_for_maintenance();
    assert_eq!(eng.l0_len(), 20_480);
    fs::remove_dir(&blocker).unwrap();
    // Without another write.
    for _ in 0..50 {
        if eng.l0_len() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(eng.l0_len(), 0);
    assert_eq!(eng.get_doc(1).unwrap().year, 1);
}
