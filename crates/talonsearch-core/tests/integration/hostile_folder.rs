//! An index folder that someone else made, which can name files outside it or have links to them.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use talonsearch_core::freeze::freeze;
use talonsearch_core::{DocInput, IndexSchema, StoredDocs, TalonEngine};

use crate::dir;
use dir::TempDir;

fn temp_dir(name: &str) -> TempDir {
    TempDir::of("hostile", name, true)
}

fn doc(id: u64, title: &str) -> DocInput {
    DocInput { id, title: title.into(), ..DocInput::default() }
}

/// An index with two segments, one of which has a deleted document.
fn make(root: &Path, word: &str) {
    let index = TalonEngine::create_empty(root, IndexSchema::default()).unwrap();
    let docs = |from| (from..from + 3).map(|id| doc(id, word)).collect::<Vec<_>>();
    index.ingest_segment_from_docs(&docs(1), 1).unwrap();
    index.ingest_segment_from_docs(&docs(11), 1).unwrap();
    index.delete_live(2).unwrap();
    index.ingest_segment_from_docs(&docs(21), 1).unwrap();
}

/// Every file in a folder and the ones below it, with its bytes.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut all = BTreeMap::new();
    for file in fs::read_dir(dir).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_dir() {
            all.extend(files(&file.path()));
        } else {
            all.insert(file.path(), fs::read(file.path()).unwrap());
        }
    }
    all
}

/// Opens the index in every way there is, and expects each to refuse it.
fn is_refused(root: &Path, why: &str, diagnostic: &str) {
    let copy = root.with_extension("frozen");
    let tries = [
        TalonEngine::open(root).map(drop),
        TalonEngine::open_read_only_live(root).map(drop),
        TalonEngine::upgrade(root).map(drop),
        StoredDocs::open(root).map(drop),
        freeze(root, &copy).map(drop),
    ];
    for (n, tried) in tries.into_iter().enumerate() {
        let e = tried.expect_err(&format!("way {n} took {why}"));
        assert_eq!(e.kind(), ErrorKind::InvalidData, "way {n}, {why}: {e}");
        assert!(e.to_string().contains(diagnostic), "way {n}, {why}: {e}");
    }
    assert!(!copy.exists());
}

#[test]
fn a_manifest_names_only_parts_of_its_own_index() {
    let dir = temp_dir("names");
    let (mine, theirs) = (dir.0.join("mine"), dir.0.join("theirs"));
    make(&mine, "ledger");
    make(&theirs, "mug");
    let before = files(&mine);
    let path = theirs.join("manifest.json");
    let mut right: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    // Exercise both filename checks without a stale seal rejecting the edits first.
    right.as_object_mut().unwrap().remove("hash");
    let absolute = mine.join("seg_2").display().to_string();
    let long = "x".repeat(100_000);
    for name in ["../mine/seg_2", "seg_2/../../mine/seg_2", "..", ".", "", "seg_", &absolute]
        .into_iter()
        .chain(["seg_2/", "seg_2\\..", "seg_2\0", "seg_-1", "seg_2 ", "SEG_2", &long])
    {
        for key in ["name", "tombstone_file"] {
            let mut wrong = right.clone();
            wrong["segments"][0][key] = name.into();
            fs::write(&path, wrong.to_string()).unwrap();
            is_refused(
                &theirs,
                &format!("{key} {:?}", name.get(..30).unwrap_or(name)),
                "no part of an index",
            );
        }
    }
    for name in ["../mine/tomb_4_seg_2.roar", "tomb_4_../seg_2.roar", "seg_2", "tomb__seg_2.roar"] {
        let mut wrong = right.clone();
        wrong["segments"][0]["tombstone_file"] = name.into();
        fs::write(&path, wrong.to_string()).unwrap();
        is_refused(&theirs, name, "no part of an index");
    }
    assert_eq!(files(&mine), before);
    fs::write(&path, right.to_string()).unwrap();
    assert_eq!(TalonEngine::open(&theirs).unwrap().sizes().documents, 8);
}

#[cfg(unix)]
mod links {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_segment_that_is_a_link_is_refused() {
        let dir = temp_dir("segment");
        let (mine, theirs) = (dir.0.join("mine"), dir.0.join("theirs"));
        make(&mine, "ledger");
        make(&theirs, "mug");
        let before = files(&mine);
        fs::remove_dir_all(theirs.join("seg_3")).unwrap();
        for target in [Path::new("../mine/seg_3"), &mine.join("seg_3")] {
            symlink(target, theirs.join("seg_3")).unwrap();
            is_refused(&theirs, "a link", "is a link");
            fs::remove_file(theirs.join("seg_3")).unwrap();
        }
        assert_eq!(files(&mine), before);
    }

    /// Does all that writes to an index. Some of it can fail.
    fn use_index(root: &Path) -> std::io::Result<()> {
        let index = TalonEngine::open(root)?;
        index.upsert_live(doc(100, "new mug"))?;
        index.delete_live(12)?;
        index.sync_wal()?;
        index.ingest_segment_from_docs(&[doc(1, "newer mug")], 1)?;
        index.flush_l0(1)?;
        index.compact(1)?;
        index.upsert_live(doc(101, "newest mug"))?;
        index.delete_live(22)?;
        index.compact(1)?;
        assert_eq!(index.search_parsed("mug", 20).unwrap().total_hits, 8);
        Ok(())
    }

    #[test]
    fn nothing_is_written_through_a_link() {
        const NAMES: [&str; 10] = [
            "manifest.json.tmp",
            "schema.json.tmp",
            "writer.lock",
            "state.shm",
            "l0.wal",
            "l0.wal.tmp",
            "l0.wal.locked.tmp",
            "l0.wal.again.tmp",
            "tomb_5_seg_2.roar.tmp",
            "tomb_6_seg_3.roar.tmp",
        ];
        let formats = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/formats/3/index");
        for name in NAMES {
            // The target is a file, or is not there and would be created.
            for is_there in [true, false] {
                let dir = temp_dir(&format!("link_{name}_{is_there}"));
                let (outside, index, old) =
                    (dir.0.join("outside"), dir.0.join("index"), dir.0.join("old"));
                fs::create_dir(&outside).unwrap();
                if is_there {
                    fs::write(outside.join("target"), [b'x'; 5000]).unwrap();
                }
                let before = files(&outside);
                make(&index, "mug");
                copy_dir(&formats, &old);
                let old_manifest = fs::read(old.join("manifest.json")).unwrap();
                for root in [&index, &old] {
                    let _ = fs::remove_file(root.join(name));
                    symlink("../outside/target", root.join(name)).unwrap();
                }
                let used = use_index(&index);
                let upgraded = TalonEngine::upgrade(&old);
                assert_eq!(files(&outside), before, "{name}, {used:?}, {upgraded:?}");
                // One that is always made anew takes the place of the link. Another one is not deleted, as it
                // could have documents.
                let stays = matches!(name, "writer.lock" | "state.shm" | "l0.wal");
                assert_eq!(used.is_err(), stays, "{name}: {used:?}");
                assert_eq!(upgraded.is_err(), stays, "{name}: {upgraded:?}");
                if let Err(e) = used {
                    assert!(e.to_string().contains(name), "{e}");
                }
                if stays {
                    assert_eq!(
                        fs::read(old.join("manifest.json")).unwrap(),
                        old_manifest,
                        "{name}: old index mutated on error"
                    );
                }
            }
        }
        // Symlinked valid non-empty l0.wal with lagging state.shm must also be refused untouched.
        let dir = temp_dir("link_wal_lagging");
        let (outside, old) = (dir.0.join("outside"), dir.0.join("old"));
        fs::create_dir(&outside).unwrap();
        copy_dir(&formats, &old);
        let old_manifest = fs::read(old.join("manifest.json")).unwrap();
        fs::rename(old.join("l0.wal"), outside.join("real.wal")).unwrap();
        symlink("../outside/real.wal", old.join("l0.wal")).unwrap();
        let mut state = fs::read(old.join("state.shm")).unwrap();
        state[16..24].copy_from_slice(&0u64.to_le_bytes());
        fs::write(old.join("state.shm"), state).unwrap();
        let before = files(&outside);
        let upgraded = TalonEngine::upgrade(&old);
        assert!(upgraded.is_err(), "symlinked valid WAL should be refused: {upgraded:?}");
        assert_eq!(files(&outside), before);
        assert_eq!(fs::read(old.join("manifest.json")).unwrap(), old_manifest);
    }

    #[test]
    fn open_and_current_upgrade_reject_symlinked_state_and_wal_without_mutating() {
        for via_upgrade in [false, true] {
            let label = if via_upgrade { "upgrade" } else { "open" };
            let call = |root: &Path| {
                if via_upgrade {
                    TalonEngine::upgrade(root).map(|_| ())
                } else {
                    TalonEngine::open(root).map(|_| ())
                }
            };

            // (1) state.shm symlinked to a valid state.shm with same generation and higher wal_offset,
            // with l0.wal removed: must fail before creating l0.wal or bumping manifest.json.
            let dir = temp_dir(&format!("open_shm_{label}"));
            let (outside, root) = (dir.0.join("outside"), dir.0.join("index"));
            fs::create_dir(&outside).unwrap();
            make(&root, "mug");
            let mut fake_shm = fs::read(root.join("state.shm")).unwrap();
            let offset = u64::from_le_bytes(fake_shm[16..24].try_into().unwrap());
            fake_shm[16..24].copy_from_slice(&(offset + 4096).to_le_bytes());
            fs::write(outside.join("state.shm"), &fake_shm).unwrap();
            fs::remove_file(root.join("state.shm")).unwrap();
            fs::remove_file(root.join("l0.wal")).unwrap();
            symlink("../outside/state.shm", root.join("state.shm")).unwrap();
            let manifest_before = fs::read(root.join("manifest.json")).unwrap();
            let outside_before = files(&outside);
            let err = call(&root).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{label}: {err}");
            assert_eq!(fs::read(root.join("manifest.json")).unwrap(), manifest_before, "{label}");
            assert!(!root.join("l0.wal").exists(), "{label}: l0.wal should not be created");
            assert_eq!(files(&outside), outside_before, "{label}");

            // (2) l0.wal symlinked to a FIFO: must fail immediately without opening/reading it.
            // Bounded on a worker thread so a regression fails promptly instead of blocking forever.
            let dir = temp_dir(&format!("open_wal_fifo_{label}"));
            let (outside, root) = (dir.0.join("outside"), dir.0.join("index"));
            fs::create_dir(&outside).unwrap();
            make(&root, "mug");
            let fifo = outside.join("pipe.wal");
            let mk = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
            assert!(mk.success(), "mkfifo failed");
            fs::remove_file(root.join("l0.wal")).unwrap();
            symlink("../outside/pipe.wal", root.join("l0.wal")).unwrap();
            let manifest_before = fs::read(root.join("manifest.json")).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let root_for_thread = root.clone();
            std::thread::spawn(move || {
                let res = if via_upgrade {
                    TalonEngine::upgrade(&root_for_thread).map(|_| ())
                } else {
                    TalonEngine::open(&root_for_thread).map(|_| ())
                };
                let _ = tx.send(res);
            });
            let res = rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("{label}: opening symlinked FIFO l0.wal blocked"));
            let err = res.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{label}: {err}");
            assert_eq!(fs::read(root.join("manifest.json")).unwrap(), manifest_before, "{label}");
        }
    }

    fn copy_dir(from: &Path, to: &Path) {
        fs::create_dir(to).unwrap();
        for file in fs::read_dir(from).unwrap() {
            let file = file.unwrap();
            let to = to.join(file.file_name());
            if file.file_type().unwrap().is_dir() {
                copy_dir(&file.path(), &to);
            } else {
                fs::copy(file.path(), to).unwrap();
            }
        }
    }

    #[test]
    fn a_new_index_does_not_write_through_links_that_are_there() {
        let dir = temp_dir("new");
        let (outside, root) = (dir.0.join("outside"), dir.0.join("index"));
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("target"), [b'x'; 5000]).unwrap();
        let before = files(&outside);
        fs::create_dir(&root).unwrap();
        for name in ["manifest.json", "manifest.json.tmp", "schema.json", "schema.json.tmp"] {
            symlink("../outside/gone", root.join(name)).unwrap();
        }
        for name in ["state.shm", "l0.wal"] {
            symlink("../outside/target", root.join(name)).unwrap();
        }
        make(&root, "mug");
        assert_eq!(files(&outside), before);
    }

    #[test]
    fn read_only_export_and_segment_files_reject_symlinks() {
        let dir = temp_dir("readonly_links");
        let (clean, other) = (dir.0.join("clean"), dir.0.join("other"));
        make(&clean, "clean");
        make(&other, "secret");

        // Top-level symlinks rejected by open_read_only_live, StoredDocs::open, and open.
        for name in ["manifest.json", "schema.json", "state.shm", "l0.wal"] {
            let root = dir.0.join(format!("top_{name}"));
            copy_dir(&clean, &root);
            let target = root.join(name);
            let _ = fs::remove_file(&target);
            symlink(other.join(name), &target).unwrap();
            assert!(
                TalonEngine::open_read_only_live(&root).is_err(),
                "open_read_only_live accepted symlink {name}"
            );
            assert!(
                talonsearch_core::StoredDocs::open(&root).is_err(),
                "StoredDocs::open accepted symlink {name}"
            );
            assert!(TalonEngine::open(&root).is_err(), "open accepted symlink {name}");
        }

        // Symlinked files inside a real seg_N/ directory rejected.
        let seg_name = fs::read_dir(&clean)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .find(|n| n.starts_with("seg_"))
            .unwrap();
        let other_seg = fs::read_dir(&other)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .find(|n| n.starts_with("seg_"))
            .unwrap();
        for name in ["sums.bin", "docstore.bin", "meta.json"] {
            let root = dir.0.join(format!("seg_{name}"));
            copy_dir(&clean, &root);
            let target = root.join(&seg_name).join(name);
            fs::remove_file(&target).unwrap();
            symlink(other.join(&other_seg).join(name), &target).unwrap();
            assert!(
                TalonEngine::open_read_only_live(&root).is_err(),
                "open_read_only_live accepted symlinked segment file {name}"
            );
            assert!(
                TalonEngine::open(&root).is_err(),
                "open accepted symlinked segment file {name}"
            );
        }

        // Export salvages documents when postings.bin or sums.bin is a dangling symlink and reports it.
        let root_post = dir.0.join("export_postings_link");
        copy_dir(&clean, &root_post);
        let post = root_post.join(&seg_name).join("postings.bin");
        fs::remove_file(&post).unwrap();
        symlink(dir.0.join("missing_postings"), &post).unwrap();
        let exported = talonsearch_core::StoredDocs::open(&root_post).unwrap();
        assert_eq!(exported.len(), 8);
        assert!(
            exported.damaged_lists().iter().any(|m| m.contains("postings.bin")),
            "damaged_lists={:?}",
            exported.damaged_lists()
        );

        let root_sums = dir.0.join("export_sums_link");
        copy_dir(&clean, &root_sums);
        let sums = root_sums.join(&seg_name).join("sums.bin");
        fs::remove_file(&sums).unwrap();
        symlink(dir.0.join("missing_sums"), &sums).unwrap();
        assert!(TalonEngine::open(&root_sums).is_err());
        let exported_sums = talonsearch_core::StoredDocs::open(&root_sums).unwrap();
        assert_eq!(exported_sums.len(), 8);
        assert_ne!(exported_sums.problems(), &[] as &[String]);
    }
}
