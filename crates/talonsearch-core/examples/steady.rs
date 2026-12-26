//! Writes, single-document writes, disk syncs and searches at once; prints how long each waited.
//!
//! `cargo run --release -p talonsearch-core --example steady -- <directory> 8 100000 20 500`: eight
//! segments of 100,000 documents, 20 seconds, 500 microseconds between batches. It creates and
//! deletes its own directory inside the one given.
#![expect(clippy::many_single_char_names, reason = "short-lived names in a small measuring tool")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use talonsearch_core::{DocInput, IndexSchema, TalonEngine};

const WORDS: usize = 40_000;

fn next(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

fn word(s: &mut u64) -> String {
    let r = (next(s) % 1_000_000) as f64 / 1e6;
    format!("w{}", (r * r * r * WORDS as f64) as usize)
}

fn doc(id: u64, s: &mut u64) -> DocInput {
    let text = |n: usize, s: &mut u64| (0..n).map(|_| word(s)).collect::<Vec<_>>().join(" ");
    DocInput {
        id,
        tenant_id: 1 + (id % 50) as u32,
        category: "memo".into(),
        status: "active".into(),
        year: 2020 + (id % 7) as u32,
        code: format!("DOC-{id}"),
        title: text(6, s),
        body: text(60, s),
        ..DocInput::default()
    }
}

fn show(name: &str, mut v: Vec<Duration>, secs: f64) {
    v.sort_unstable();
    let at = |q: f64| v[((v.len() - 1) as f64 * q) as usize].as_secs_f64() * 1e3;
    let over = v.iter().filter(|d| d.as_millis() >= 50).count();
    println!(
        "{name:<14} n={:<8} {:>7.0}/s  p50 {:>8.3} ms  p99 {:>8.3}  p99.9 {:>9.3}  max {:>9.1}  over 50 ms: {over}",
        v.len(),
        v.len() as f64 / secs,
        at(0.5),
        at(0.99),
        at(0.999),
        at(1.0)
    );
}

fn timed(stop: &AtomicBool, pause: Duration, mut f: impl FnMut()) -> Vec<Duration> {
    let mut out = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let t = Instant::now();
        f();
        out.push(t.elapsed());
        std::thread::sleep(pause);
    }
    out
}

fn main() -> std::io::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let dir = std::path::PathBuf::from(&a[1]).join(format!("steady-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let segs: u64 = a[2].parse().unwrap();
    let per: u64 = a[3].parse().unwrap();
    let secs: u64 = a[4].parse().unwrap();
    let pause = Duration::from_micros(a[5].parse().unwrap());
    let eng = TalonEngine::create_empty(&dir, IndexSchema::default())?;
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    for g in 0..segs {
        let docs: Vec<DocInput> = (0..per).map(|i| doc(g * per + i, &mut s)).collect();
        eng.ingest_segment_from_docs(&docs, 16)?;
    }
    let base = segs * per;
    println!("base {base} docs in {} segments", eng.segment_count());
    let stop = AtomicBool::new(false);
    let t0 = Instant::now();
    let (batch, single, sync, search) = std::thread::scope(|sc| {
        let (e, st) = (&eng, &stop);
        let w = sc.spawn(move || {
            let mut s = 7u64;
            let mut fresh = base;
            let mut out = Vec::new();
            // Half replace existing documents, half are new.
            while !st.load(Ordering::Relaxed) {
                let docs = (0..100)
                    .map(|i| {
                        let id = if i % 2 == 0 {
                            next(&mut s) % base
                        } else {
                            fresh += 1;
                            fresh
                        };
                        doc(id, &mut s)
                    })
                    .collect();
                let t = Instant::now();
                e.upsert(docs).unwrap();
                out.push(t.elapsed());
                std::thread::sleep(pause);
            }
            out
        });
        let o = sc.spawn(move || {
            let mut s = 99u64;
            timed(st, Duration::from_millis(1), || {
                let d = doc(next(&mut s) % base, &mut s);
                e.upsert(vec![d]).unwrap();
            })
        });
        let y = sc.spawn(move || timed(st, Duration::from_millis(20), || e.sync_wal().unwrap()));
        let q: Vec<_> = (0..2u64)
            .map(|k| {
                sc.spawn(move || {
                    let mut s = 1234 + k;
                    timed(st, Duration::from_micros(200), || {
                        let q = format!("{} {}", word(&mut s), word(&mut s));
                        std::hint::black_box(e.search_parsed(&q, 10).unwrap());
                    })
                })
            })
            .collect();
        std::thread::sleep(Duration::from_secs(secs));
        stop.store(true, Ordering::Relaxed);
        (
            w.join().unwrap(),
            o.join().unwrap(),
            y.join().unwrap(),
            q.into_iter().flat_map(|h| h.join().unwrap()).collect::<Vec<_>>(),
        )
    });
    let el = t0.elapsed().as_secs_f64();
    show("batch of 100", batch, el);
    show("one document", single, el);
    show("sync to disk", sync, el);
    show("search", search, el);
    println!(
        "end: {} segments, {} docs in segments, {} in memory",
        eng.segment_count(),
        eng.meta().doc_count,
        eng.l0_len()
    );
    let t = Instant::now();
    drop(eng);
    println!("close {:.0} ms", t.elapsed().as_secs_f64() * 1e3);
    // Only Linux has this file.
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    println!("{}", status.lines().find(|l| l.starts_with("VmHWM")).unwrap_or(""));
    std::fs::remove_dir_all(&dir)
}
