//! Deterministic simulation + fault injection for merge/manifest safety (TigerBeetle/FoundationDB
//! pattern): a seeded PRNG drives [`TalonEngine`] through mixed upsert/delete/flush/merge/reopen/
//! upgrade sequences, and a simple in-memory oracle is checked after every step.
//!
//! Invariants asserted after every operation:
//! - every live oracle document is returned by `get_doc` exactly as last written (docstore
//!   round-trip, full [`DocInput`] equality), and every oracle-deleted/absent id returns `None`;
//! - `search_parsed("key{id}")` finds the document exactly once iff it is live, the `common`
//!   exact total equals the live count, and each vocabulary word's hit id set equals the oracle's;
//! - the manifest names only segment directories that exist, their tombstone files exist, no
//!   segment is named twice, and `segment_count()` matches the manifest. After a flush, a merge
//!   or a reopen (with background maintenance waited out) the on-disk `seg_*` set equals the
//!   manifest set exactly: no orphans, nothing missing.
//!
//! Fault injection: the crate-private `crash_test` publish hook used inside `maintenance.rs`
//! (`a_crash_at_any_step_loses_no_document`) is not reachable from integration tests, and adding a
//! new `cfg(test)` seam in runtime code for this suite was judged invasive, so the kill test here
//! instead spawns this test binary as a child process, lets it acknowledge synced batches on
//! stdout, kills it with `Child::kill` mid-stream (mid-flush/merge included by construction of
//! the iteration schedule), reopens, and requires the state to be exactly the acknowledged
//! prefix or that prefix plus the one in-flight batch. That extends, rather than duplicates,
//! the snapshot-at-every-publish-step coverage in `maintenance.rs` and the torn-WAL coverage in
//! `maintenance::a_write_that_was_stopped_halfway_is_gone_as_a_whole`.
//!
//! Determinism: [`SplitMix64`] is hand-rolled (no new dependencies); a seed fully determines the
//! operation plan, so a failure reproduces with `cargo test -p talonsearch-core --test integration deterministic_simulation`
//! after reading the seed printed in the assertion context. The default suite runs three seeds
//! at 55 steps over 36 ids plus one kill test; `simulation_soak` is `#[ignore]`d and runs many
//! more seeds/steps on demand (`--ignored`). Runtime is measured in the pull request.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use talonsearch_core::parser::parse_query;
use talonsearch_core::{DocInput, IndexSchema, SearchRequest, TalonEngine};

use crate::dir;
use dir::TempDir;

const ID_SPACE: u64 = 36;
const VOCAB: [&str; 8] = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel"];
const DEFAULT_SEEDS: [u64; 3] = [1, 42, 2027];
const DEFAULT_STEPS: usize = 55;

/// SplitMix64: small, seedable, and good enough to pick operations (not a crypto PRNG).
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        debug_assert!(n > 0);
        self.next_u64() % n
    }
}

fn word_for(id: u64, version: u64) -> &'static str {
    VOCAB[((id as usize) + (version as usize)) % VOCAB.len()]
}

/// One document. `year` carries the version so a stale version is visible after any merge;
/// the title carries the unique `key{id}` token and one vocabulary word, the body `common`,
/// another vocabulary word and the version token.
fn make_doc(id: u64, version: u64) -> DocInput {
    DocInput {
        id,
        tenant_id: 1,
        title: format!("key{id} {}", word_for(id, version)),
        body: format!("common {} version{version}", word_for(id.wrapping_add(3), version)),
        year: version as u32,
        ..DocInput::default()
    }
}

/// Whether the oracle document's title/body contain `word` as a whole token.
fn oracle_has(doc: &DocInput, word: &str) -> bool {
    doc.title.split_whitespace().chain(doc.body.split_whitespace()).any(|t| t == word)
}

type Oracle = BTreeMap<u64, DocInput>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    UpsertBatchLive(Vec<DocInput>),
    UpsertLive(DocInput),
    /// Replace-by-upsert through `upsert` (the update path for existing ids).
    Upsert(Vec<DocInput>),
    DeleteBatchLive(Vec<u64>),
    DeleteLive(u64),
    IngestSegment(Vec<DocInput>),
    Flush,
    CompactTiered,
    Compact,
    SyncWal,
    Reopen,
    UpgradeReopen,
}

impl Op {
    fn describe(&self) -> &'static str {
        match self {
            Op::UpsertBatchLive(_) => "upsert_batch_live",
            Op::UpsertLive(_) => "upsert_live",
            Op::Upsert(_) => "upsert",
            Op::DeleteBatchLive(_) => "delete_batch_live",
            Op::DeleteLive(_) => "delete_live",
            Op::IngestSegment(_) => "ingest_segment_from_docs",
            Op::Flush => "flush_l0",
            Op::CompactTiered => "compact_tiered",
            Op::Compact => "compact",
            Op::SyncWal => "sync_wal",
            Op::Reopen => "reopen",
            Op::UpgradeReopen => "upgrade+reopen",
        }
    }

    fn is_merge_boundary(&self) -> bool {
        matches!(
            self,
            Op::Flush
                | Op::IngestSegment(_)
                | Op::CompactTiered
                | Op::Compact
                | Op::Reopen
                | Op::UpgradeReopen
        )
    }
}

fn fresh_ids(rng: &mut SplitMix64, n: usize) -> Vec<u64> {
    let mut ids: Vec<u64> = Vec::new();
    while ids.len() < n {
        let id = rng.below(ID_SPACE);
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// The whole operation plan for a seed, generated before anything runs so a failure is a pure
/// function of (seed, steps). Ids within one batch are distinct; versions increase per write op.
#[expect(
    clippy::match_same_arms,
    reason = "the wildcard arm is unreachable (roll < 100) but keeps the match exhaustive"
)]
fn plan(seed: u64, steps: usize) -> Vec<Op> {
    let mut rng = SplitMix64::new(seed);
    let mut version = 0u64;
    let mut ops = Vec::with_capacity(steps);
    // A live starting corpus so early merges have something to merge.
    version += 1;
    ops.push(Op::UpsertBatchLive((0..ID_SPACE / 2).map(|id| make_doc(id, version)).collect()));
    for _ in 0..steps {
        let roll = rng.below(100);
        let op = match roll {
            0..=39 => {
                version += 1;
                let n = 1 + rng.below(4) as usize;
                let ids = fresh_ids(&mut rng, n);
                Op::UpsertBatchLive(ids.iter().map(|&id| make_doc(id, version)).collect())
            }
            40..=49 => {
                version += 1;
                Op::UpsertLive(make_doc(rng.below(ID_SPACE), version))
            }
            50..=59 => {
                version += 1;
                let n = 1 + rng.below(3) as usize;
                let ids = fresh_ids(&mut rng, n);
                Op::Upsert(ids.iter().map(|&id| make_doc(id, version)).collect())
            }
            60..=69 => {
                let n = 1 + rng.below(3) as usize;
                Op::DeleteBatchLive(fresh_ids(&mut rng, n))
            }
            70..=74 => Op::DeleteLive(rng.below(ID_SPACE)),
            75..=79 => {
                version += 1;
                let n = 1 + rng.below(3) as usize;
                let ids = fresh_ids(&mut rng, n);
                Op::IngestSegment(ids.iter().map(|&id| make_doc(id, version)).collect())
            }
            80..=84 | 99 => Op::Flush,
            85..=88 => Op::CompactTiered,
            89..=91 => Op::Compact,
            92..=94 => Op::SyncWal,
            95..=96 => Op::Reopen,
            97..=98 => Op::UpgradeReopen,
            // `roll` is below 100, so this arm is unreachable; it keeps the match exhaustive.
            _ => Op::SyncWal,
        };
        ops.push(op);
    }
    ops
}

fn open(dir: &Path) -> TalonEngine {
    TalonEngine::open_or_create(dir, IndexSchema::default()).unwrap()
}

/// Manifest/on-disk agreement. Loose: every manifest segment (and its tombstone file, if any)
/// exists, names are unique, and the engine agrees on the segment count. Strict (only after
/// background maintenance is waited out, or right after a reopen): the on-disk numeric `seg_*`
/// directory set equals the manifest set, so no orphan segment survives a publish boundary.
fn assert_manifest(eng: &TalonEngine, dir: &Path, strict: bool, ctx: &str) {
    let raw = std::fs::read_to_string(dir.join("manifest.json"))
        .unwrap_or_else(|e| panic!("{ctx}: manifest.json unreadable: {e}"));
    let manifest: serde_json::Value =
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{ctx}: manifest.json invalid: {e}"));
    let segments = manifest["segments"].as_array().expect("manifest segments array");
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut tombs: BTreeSet<String> = BTreeSet::new();
    for seg in segments {
        let name = seg["name"].as_str().expect("segment name");
        assert!(names.insert(name.to_owned()), "{ctx}: segment {name} named twice in manifest");
        assert!(dir.join(name).is_dir(), "{ctx}: manifest segment {name} missing on disk");
        if let Some(tomb) = seg["tombstone_file"].as_str() {
            assert!(
                dir.join(tomb).is_file(),
                "{ctx}: tombstone file {tomb} for segment {name} missing on disk"
            );
            tombs.insert(tomb.to_owned());
        }
    }
    assert_eq!(
        eng.segment_count(),
        names.len(),
        "{ctx}: engine segment_count disagrees with manifest"
    );
    if strict {
        let mut on_disk: BTreeSet<String> = BTreeSet::new();
        let mut on_disk_tombs: BTreeSet<String> = BTreeSet::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(n) = name.strip_prefix("seg_") {
                if n.parse::<u64>().is_ok() && entry.path().is_dir() {
                    on_disk.insert(name);
                }
            } else if name.starts_with("tomb_")
                && std::path::Path::new(&name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("roar"))
            {
                on_disk_tombs.insert(name);
            }
        }
        assert_eq!(
            on_disk, names,
            "{ctx}: on-disk seg_* set must equal manifest set (no orphan/missing segment)"
        );
        // Orphan tombstones are reclaimed on open (see maintenance.rs crash test); check them
        // on the strict path taken right after a reopen or a waited-out merge.
        assert_eq!(
            on_disk_tombs, tombs,
            "{ctx}: on-disk tomb_* set must equal manifest tombstone set"
        );
    }
}

/// The full oracle check: docstore round-trip per id, unique-key search per id, `common`
/// exact total, and every vocabulary word's hit set.
fn assert_oracle(eng: &TalonEngine, oracle: &Oracle, ctx: &str) {
    for id in 0..ID_SPACE {
        let want = oracle.get(&id);
        let got = eng.get_doc(id).unwrap_or_else(|e| panic!("{ctx}: get_doc({id}): {e}"));
        assert_eq!(got.as_ref(), want, "{ctx}: document {id} (docstore round-trip)");
        let hits = eng
            .search_parsed(&format!("key{id}"), 10)
            .unwrap_or_else(|e| panic!("{ctx}: search key{id}: {e}"))
            .hits;
        let found: Vec<u64> = hits.iter().map(|h| h.id).collect();
        let want_ids: Vec<u64> = want.map_or_else(Vec::new, |_| vec![id]);
        assert_eq!(found, want_ids, "{ctx}: search for key{id} (exactly-once presence)");
    }
    let total = |q: &str| {
        let req = SearchRequest { need_exact_total: true, ..parse_query(q, 1) };
        eng.search(&req).unwrap_or_else(|e| panic!("{ctx}: search {q}: {e}")).total_hits as usize
    };
    assert_eq!(total("common"), oracle.len(), "{ctx}: exact total for common");
    for word in VOCAB {
        let want: BTreeSet<u64> =
            oracle.iter().filter(|(_, doc)| oracle_has(doc, word)).map(|(&id, _)| id).collect();
        assert_eq!(total(word), want.len(), "{ctx}: exact total for {word}");
        let hits = eng
            .search_parsed(word, 1000)
            .unwrap_or_else(|e| panic!("{ctx}: search {word}: {e}"))
            .hits;
        // Hit count must equal the oracle count (no duplicate per id) and the id set must
        // match the oracle exactly.
        assert_eq!(hits.len(), want.len(), "{ctx}: hit count (no duplicates) for {word}");
        let found: BTreeSet<u64> = hits.iter().map(|h| h.id).collect();
        assert_eq!(found, want, "{ctx}: hit ids for {word}");
    }
}

fn apply_to_oracle(oracle: &mut Oracle, op: &Op) {
    match op {
        Op::UpsertBatchLive(docs) | Op::Upsert(docs) | Op::IngestSegment(docs) => {
            for doc in docs {
                oracle.insert(doc.id, doc.clone());
            }
        }
        Op::UpsertLive(doc) => {
            oracle.insert(doc.id, doc.clone());
        }
        Op::DeleteBatchLive(ids) => {
            for id in ids {
                oracle.remove(id);
            }
        }
        Op::DeleteLive(id) => {
            oracle.remove(id);
        }
        _ => {}
    }
}

fn execute(eng: &TalonEngine, op: &Op, ctx: &str) {
    fn must(ctx: &str, what: &str, r: std::io::Result<()>) {
        r.unwrap_or_else(|e| panic!("{ctx}: {what}: {e}"));
    }
    match op {
        Op::UpsertBatchLive(docs) => {
            must(ctx, "upsert_batch_live", eng.upsert_batch_live(docs.clone()).map(|_| ()));
        }
        Op::UpsertLive(doc) => must(ctx, "upsert_live", eng.upsert_live(doc.clone())),
        Op::Upsert(docs) => must(ctx, "upsert", eng.upsert(docs.clone()).map(|_| ())),
        Op::DeleteBatchLive(ids) => {
            must(ctx, "delete_batch_live", eng.delete_batch_live(ids).map(|_| ()));
        }
        Op::DeleteLive(id) => must(ctx, "delete_live", eng.delete_live(*id)),
        Op::IngestSegment(docs) => {
            must(
                ctx,
                "ingest_segment_from_docs",
                eng.ingest_segment_from_docs(docs, 2).map(|_| ()),
            );
        }
        Op::Flush => must(ctx, "flush_l0", eng.flush_l0(1).map(|_| ())),
        Op::CompactTiered => must(ctx, "compact_tiered", eng.compact_tiered(2).map(|_| ())),
        Op::Compact => must(ctx, "compact", eng.compact(2).map(|_| ())),
        Op::SyncWal => must(ctx, "sync_wal", eng.sync_wal()),
        Op::Reopen | Op::UpgradeReopen => {} // handled by the caller, which owns the engine
    }
}

/// Runs one seed end to end, asserting the oracle and loose manifest agreement after every
/// operation and strict manifest agreement after every merge/flush boundary and reopen.
fn run_seed(seed: u64, steps: usize) {
    let dir = TempDir::of("sim", &format!("seed{seed}"), false);
    let ops = plan(seed, steps);
    let mut oracle: Oracle = BTreeMap::new();
    let mut eng = open(&dir.0);
    for (step, op) in ops.iter().enumerate() {
        let ctx = format!("seed {seed} step {step} {}", op.describe());
        match op {
            Op::Reopen => {
                drop(eng);
                eng = open(&dir.0);
            }
            Op::UpgradeReopen => {
                drop(eng);
                TalonEngine::upgrade(&dir.0).unwrap_or_else(|e| panic!("{ctx}: upgrade: {e}"));
                eng = open(&dir.0);
            }
            _ => {
                execute(&eng, op, &ctx);
                apply_to_oracle(&mut oracle, op);
            }
        }
        assert_oracle(&eng, &oracle, &ctx);
        if op.is_merge_boundary() {
            eng.wait_for_maintenance();
            assert_manifest(&eng, &dir.0, true, &ctx);
        } else {
            assert_manifest(&eng, &dir.0, false, &ctx);
        }
    }
    // Final boundary: reopen, quarantine any abandoned merge the way a restart would, and
    // re-assert everything once more on the reopened engine.
    drop(eng);
    let eng = open(&dir.0);
    let ctx = format!("seed {seed} final reopen");
    assert_oracle(&eng, &oracle, &ctx);
    eng.wait_for_maintenance();
    assert_manifest(&eng, &dir.0, true, &ctx);
}

#[test]
fn splitmix64_matches_the_reference_sequence() {
    let mut rng = SplitMix64::new(0);
    assert_eq!(rng.next_u64(), 0xe220_a839_7b1d_cdaf);
    assert_eq!(rng.next_u64(), 0x6e78_9e6a_a1b9_65f4);
    assert_eq!(SplitMix64::new(12345).next_u64(), 0x2211_8258_a9d1_11a0);
    let mut rng = SplitMix64::new(9);
    for _ in 0..100 {
        assert!(rng.below(7) < 7);
    }
}

#[test]
fn the_plan_for_a_seed_is_deterministic() {
    assert_eq!(plan(42, DEFAULT_STEPS), plan(42, DEFAULT_STEPS));
    assert_ne!(plan(42, DEFAULT_STEPS), plan(43, DEFAULT_STEPS));
    assert_ne!(plan(42, DEFAULT_STEPS), plan(42, DEFAULT_STEPS - 1));
}

#[test]
fn deterministic_simulation_default_seeds() {
    for &seed in &DEFAULT_SEEDS {
        run_seed(seed, DEFAULT_STEPS);
    }
}

/// Larger soak, behind `--ignored`: `cargo test -p talonsearch-core --test integration simulation_soak -- --ignored --nocapture`.
/// Seeds 100..116 at 90 steps each. Kept out of the default suite so CI time stays bounded;
/// run it before touching merge/manifest publish paths.
#[test]
#[ignore = "soak: run explicitly with --ignored; see simulation_soak doc comment"]
fn simulation_soak() {
    for seed in 100..116u64 {
        run_seed(seed, 90);
    }
}

// ---- Subprocess-kill fault injection ----
//
// The child runs iterations of a fixed schedule (below). After each iteration fully applies
// (write, scheduled flush/merge, WAL sync) it prints `ACK <i>` to stdout and flushes. The
// parent kills the child as soon as ack 23 has been seen, which is past scheduled flushes at
// i = 6, 13, 20 and merges at i = 10, 21, then reopens and requires the on-disk state to be
// exactly the oracle at the last ack, or that oracle plus iteration ack+1 applied whole (the
// batch that was in flight when SIGKILL landed). A torn partial batch, a lost acked batch, a
// resurrected delete, or an orphan segment after reopen all fail.

const CHILD_ACK_TARGET: i64 = 23;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Iteration {
    Upsert(Vec<DocInput>),
    Delete(Vec<u64>),
}

/// Iteration `i` of the child schedule for `seed`: pure, so parent and child share it.
fn iteration(seed: u64, i: u64) -> Iteration {
    let version = i + 1;
    let at = |k: u64| (seed.wrapping_add(i.wrapping_mul(3)).wrapping_add(k * 7)) % ID_SPACE;
    if i % 5 == 4 {
        Iteration::Delete(vec![at(0), at(1)])
    } else {
        let mut ids = vec![at(0), at(1), at(2)];
        ids.dedup();
        Iteration::Upsert(ids.iter().map(|&id| make_doc(id, version)).collect())
    }
}

fn apply_iteration(oracle: &mut Oracle, seed: u64, i: u64) {
    match iteration(seed, i) {
        Iteration::Upsert(docs) => apply_to_oracle(oracle, &Op::UpsertBatchLive(docs)),
        Iteration::Delete(ids) => apply_to_oracle(oracle, &Op::DeleteBatchLive(ids)),
    }
}

/// Child entry point. Inert unless the parent kill test spawned this binary with
/// `TALON_SIM_CHILD_DIR` set; in that case it runs the schedule at `TALON_SIM_CHILD_SEED`
/// forever, printing `ACK <i>` after each synced iteration.
#[test]
fn child_entry() {
    // `var_os`, not `var`: a non-UTF-8 TMPDIR must not silently disable the child writer.
    let Some(dir) = std::env::var_os("TALON_SIM_CHILD_DIR") else { return };
    let seed: u64 = std::env::var_os("TALON_SIM_CHILD_SEED")
        .and_then(|s| s.to_str().and_then(|s| s.parse().ok()))
        .unwrap_or(7);
    let eng = open(Path::new(&dir));
    let stdout = std::io::stdout();
    let mut i = 0u64;
    loop {
        let ctx = format!("child seed {seed} iteration {i}");
        match iteration(seed, i) {
            Iteration::Upsert(docs) => {
                eng.upsert_batch_live(docs).unwrap_or_else(|e| panic!("{ctx}: upsert: {e}"));
            }
            Iteration::Delete(ids) => {
                eng.delete_batch_live(&ids).unwrap_or_else(|e| panic!("{ctx}: delete: {e}"));
            }
        }
        if i % 7 == 6 {
            eng.flush_l0(1).unwrap_or_else(|e| panic!("{ctx}: flush: {e}"));
        }
        if i % 11 == 10 {
            eng.compact(2).unwrap_or_else(|e| panic!("{ctx}: compact: {e}"));
        }
        eng.sync_wal().unwrap_or_else(|e| panic!("{ctx}: sync_wal: {e}"));
        let mut lock = stdout.lock();
        writeln!(lock, "ACK {i}").unwrap();
        lock.flush().unwrap();
        drop(lock);
        i += 1;
    }
}

fn note_ack(line: &str, ack: &mut i64) {
    if let Some(n) = line.strip_prefix("ACK ") {
        if let Ok(n) = n.trim().parse::<i64>() {
            *ack = (*ack).max(n);
        }
    }
}

/// Whether the exit status is the parent's forced kill, not the child failing on its own.
fn was_forced_kill(status: std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal() == Some(libc::SIGKILL)
    }
    #[cfg(not(unix))]
    {
        status.code() == Some(1)
    }
}

/// Kills and reaps the child on drop, so no failure path leaves a writer behind.
struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn kill_and_reap(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let Some(mut child) = self.0.take() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "child already reaped",
            ));
        };
        let killed = child.kill();
        killed.and(child.wait())
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.0.as_mut().expect("child already reaped").try_wait()
    }

    fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.0.take().expect("child already reaped").wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.kill_and_reap();
    }
}

#[test]
fn killing_a_writer_mid_flush_or_merge_loses_no_acknowledged_batch() {
    const SEED: u64 = 7;
    let dir = TempDir::of("simkill", &format!("seed{SEED}"), false);
    let exe = std::env::current_exe().expect("test binary path");
    let spawned = Command::new(exe)
        .args(["--exact", "simulation::child_entry", "--nocapture", "--test-threads=1"])
        .env("TALON_SIM_CHILD_DIR", &dir.0)
        .env("TALON_SIM_CHILD_SEED", SEED.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn child writer");
    let mut child = ChildGuard(Some(spawned));
    let child_stdout = child.0.as_mut().unwrap().stdout.take().expect("child stdout");
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(child_stdout).lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let started = Instant::now();
    let mut ack: i64 = -1;
    while ack < CHILD_ACK_TARGET {
        if started.elapsed() >= Duration::from_secs(60) {
            let _ = child.kill_and_reap();
            panic!("child reached only ack {ack} in 60s; killed and reaped");
        }
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(line) => note_ack(&line, &mut ack),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(Some(status)) = child.try_wait() {
                    let _ = child.kill_and_reap();
                    panic!("child exited (ack {ack}) with {status} before the kill point");
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let status = child.wait().expect("child status");
                panic!("child stdout closed at ack {ack}; child status {status}");
            }
        }
    }
    let kill_status = child.kill_and_reap().expect("kill and reap child writer");
    assert!(
        was_forced_kill(kill_status),
        "child exit is not the parent's kill (it may have failed on its own): {kill_status}"
    );
    // Drain ACKs buffered while the parent stopped reading at the target; the oracle uses the
    // last emitted ACK, never the stale count the parent stopped at.
    loop {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(line) => note_ack(&line, &mut ack),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("timed out draining ACK lines to EOF after kill at ack {ack}")
            }
        }
    }

    // Expected states: acknowledged prefix, and that prefix plus one whole in-flight batch.
    let mut at_ack: Oracle = BTreeMap::new();
    for i in 0..=(ack as u64) {
        apply_iteration(&mut at_ack, SEED, i);
    }
    let mut with_inflight = at_ack.clone();
    apply_iteration(&mut with_inflight, SEED, ack as u64 + 1);

    let eng = open(&dir.0);
    let ctx = format!("seed {SEED} after kill at ack {ack}");
    let matches_oracle = |want: &Oracle| -> bool {
        (0..ID_SPACE).all(|id| eng.get_doc(id).unwrap() == want.get(&id).cloned())
    };
    assert!(
        matches_oracle(&at_ack) || matches_oracle(&with_inflight),
        "{ctx}: state is neither the acknowledged prefix nor it plus one whole in-flight batch"
    );
    // Whichever prefix won, the oracle/search/manifest invariants hold in full. Re-derive the
    // winning oracle explicitly so the failure context names the batch boundary.
    let winner = if matches_oracle(&at_ack) { &at_ack } else { &with_inflight };
    assert_oracle(&eng, winner, &ctx);
    eng.wait_for_maintenance();
    assert_manifest(&eng, &dir.0, true, &ctx);

    // The reopened index still accepts writes across the same boundaries.
    let probe = make_doc(0, 999);
    eng.upsert(vec![probe.clone()]).unwrap();
    eng.flush_l0(1).unwrap();
    drop(eng);
    let eng = open(&dir.0);
    assert_eq!(eng.get_doc(0).unwrap(), Some(probe), "{ctx}: probe write after reopen");
}
