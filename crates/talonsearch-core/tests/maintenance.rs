//! Writes, flushes, merges and readers at the same time, and what is left after a crash.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use talonsearch_core::freeze::freeze;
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

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().map(Result::unwrap) {
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

fn count(eng: &TalonEngine) -> usize {
    let req = SearchRequest { need_exact_total: true, ..parse_query("common", 1) };
    eng.search(&req).unwrap().total_hits as usize
}

/// Every document found, read back one by one and counted by a search.
fn check(eng: &TalonEngine, want: &BTreeMap<u64, u64>, ids: u64) {
    for id in 0..ids {
        let got = eng.get_doc(id).unwrap().map(|d| u64::from(d.year));
        assert_eq!(got, want.get(&id).copied(), "document {id}");
        let hits = eng.search_parsed(&format!("key{id}"), 10).unwrap().hits;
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
                        let d = reader
                            .get_doc(id)
                            .unwrap()
                            .unwrap_or_else(|| panic!("{id} is missing"));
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
        assert_eq!(
            eng.get_doc(id).unwrap().map(|d| u64::from(d.year)),
            want.get(&id).copied(),
            "{id}"
        );
    }
}

/// A process or a computer can stop at any byte of a write. Then none of that write may be left.
#[test]
fn a_write_that_was_stopped_halfway_is_gone_as_a_whole() {
    let dir = TempDir::new("halves");
    let from = dir.0.join("from");
    let eng = open(&from);
    let state = |eng: &TalonEngine| -> Vec<Option<u64>> {
        let years = (0..6).map(|id| eng.get_doc(id).unwrap().map(|d| u64::from(d.year)));
        let state: Vec<_> = years.collect();
        assert_eq!(count(eng), state.iter().flatten().count());
        state
    };
    // Some of what the writes replace and delete is in a segment.
    eng.ingest_segment_from_docs(&[doc(0, 1), doc(1, 1), doc(2, 1)], 1).unwrap();
    let log = from.join("l0.wal");
    let mut ends = vec![(0, state(&eng))];
    let with_key = DocInput { key: "k".into(), extra: r#"{"a":1}"#.into(), ..doc(4, 2) };
    for write in 0..4 {
        match write {
            0 => drop(eng.upsert_batch_live(vec![doc(0, 2), doc(3, 2), with_key.clone()]).unwrap()),
            1 => drop(eng.delete_batch_live(&[1, 3, 0]).unwrap()),
            2 => eng.upsert_live(doc(1, 3)).unwrap(),
            _ => drop(eng.upsert_batch_live(vec![doc(5, 4), doc(2, 4)]).unwrap()),
        }
        ends.push((fs::metadata(&log).unwrap().len() as usize, state(&eng)));
    }
    drop(eng);
    let generation = freeze(&from, &dir.0.join("frozen")).unwrap().generation;
    let whole = fs::read(&log).unwrap();
    let check_cut = |cut: usize, to: &Path| {
        // After a power loss, there can be zeros where the rest was.
        for zeros in [0, whole.len() - cut] {
            let left = [&whole[..cut], &vec![0; zeros]].concat();
            // Zeros can be what was there.
            let same = left.iter().zip(&whole).take_while(|(a, b)| a == b).count();
            let (_, wanted) = ends.iter().rfind(|(end, _)| *end <= same).unwrap();
            let _ = fs::remove_dir_all(to);
            copy_dir(&from, &to.join("ix"));
            let ix = to.join("ix");
            fs::write(ix.join("l0.wal"), &left).unwrap();
            // The writer had published all of it before the power was lost, or none of it.
            for published in [whole.len() as u64, 0] {
                drop(ShmWriter::open_or_create(&ix.join("state.shm"), generation, published));
                let live = TalonEngine::open_read_only_live(&ix).unwrap();
                assert_eq!(state(&live), *wanted, "a reader, {cut}, {zeros}, {published}");
            }
            if cut % 7 == 0 {
                freeze(&ix, &to.join("backup")).unwrap();
                assert_eq!(state(&open(&to.join("backup"))), *wanted, "a backup, {cut}, {zeros}");
            }
            let eng = open(&ix);
            assert_eq!(state(&eng), *wanted, "the writer, {cut}, {zeros}");
            if cut % 7 == 0 {
                eng.upsert_live(doc(3, 9)).unwrap();
                let after = state(&eng);
                drop(eng);
                assert_eq!(state(&open(&ix)), after, "what was written next, {cut}, {zeros}");
            }
        }
    };
    std::thread::scope(|threads| {
        for first in 0..8 {
            let (check_cut, to, all) = (&check_cut, dir.0.join(first.to_string()), whole.len());
            threads.spawn(move || (first..=all).step_by(8).for_each(|cut| check_cut(cut, &to)));
        }
    });
}

/// A power loss can take the end of the log, and `state.shm` still has the longer length. A reader that is
/// opened before the writer has seen that length, and the log can reach it again with other writes.
#[test]
fn a_reader_from_before_the_writer_sees_what_replaces_lost_writes() {
    let dir = TempDir::new("shorter");
    let log = dir.0.join("l0.wal");
    for (kept, later) in [(1, 1), (1, 2), (0, 2), (0, 3)] {
        let _ = fs::remove_dir_all(&dir.0);
        let eng = open(&dir.0);
        let mut ends = vec![0];
        for id in 1..=2 {
            eng.upsert_live(doc(id, 1)).unwrap();
            ends.push(fs::metadata(&log).unwrap().len());
        }
        drop(eng);
        fs::File::options().write(true).open(&log).unwrap().set_len(ends[kept]).unwrap();
        let live = TalonEngine::open_read_only_live(&dir.0).unwrap();
        let eng = open(&dir.0);
        // They take as much of the log as the lost ones.
        for id in 5..5 + later {
            eng.upsert_live(doc(id, 1)).unwrap();
        }
        for id in 1..9 {
            let found = |eng: &TalonEngine| eng.get_doc(id).unwrap().is_some();
            assert_eq!(found(&live), found(&eng), "{kept} kept, {later} later, document {id}");
        }
        assert_eq!(count(&live), kept + later as usize);
        // The next start changes nothing.
        let manifest = || fs::read(dir.0.join("manifest.json")).unwrap();
        let before = manifest();
        drop(eng);
        drop(open(&dir.0));
        assert_eq!(manifest(), before);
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
    assert_eq!(live.get_doc(1).unwrap().unwrap().year, 1);
    fs::rename(dir.0.join("next"), &wal).unwrap();
    shm.publish(2, 0);
    eng.upsert_live(doc(1, 2)).unwrap();
    assert_eq!(fs::metadata(&wal).unwrap().len(), old.len() as u64);
    assert_eq!(live.get_doc(1).unwrap().unwrap().year, 2);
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
    assert_eq!(live.get_doc(1).unwrap().unwrap().year, 2);
    assert_eq!(live.get_doc(2).unwrap().unwrap().year, 1);
}

#[test]
fn a_failed_background_flush_is_tried_again() {
    let dir = TempDir::new("failed");
    let eng = open(&dir.0);
    // The flush cannot create its WAL while a directory has the name.
    let blocker = dir.0.join("l0.wal.tmp");
    fs::create_dir(&blocker).unwrap();
    eng.upsert_batch_live((0..32_768).map(|i| doc(i, 1)).collect()).unwrap();
    eng.wait_for_maintenance();
    assert_eq!(eng.l0_len(), 32_768);
    fs::remove_dir(&blocker).unwrap();
    // Without another write.
    for _ in 0..50 {
        if eng.l0_len() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(eng.l0_len(), 0);
    assert_eq!(eng.get_doc(1).unwrap().unwrap().year, 1);
}
