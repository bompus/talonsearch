//! Where a search spent its time, for `profile: true`.
//!
//! Each segment is searched on one thread, so the blocks it reads are counted per thread. Counting
//! is off unless a profiled search is running, so other searches only pay for looking.

use crate::doc::{SearchProfile, SegmentProfile};
use parking_lot::Mutex;
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(not(target_family = "wasm"))]
pub(super) use std::time::Instant;
#[cfg(target_family = "wasm")]
pub(super) use stopped::Instant;

/// WebAssembly by itself has no clock, and that of `std` ends the program there. All times are 0.
#[cfg(target_family = "wasm")]
mod stopped {
    use std::time::Duration;

    #[derive(Clone, Copy)]
    pub(in crate::query) struct Instant;

    impl Instant {
        pub(in crate::query) const fn now() -> Self {
            Self
        }

        pub(in crate::query) const fn duration_since(self, _: Self) -> Duration {
            Duration::ZERO
        }

        pub(in crate::query) const fn elapsed(self) -> Duration {
            Duration::ZERO
        }
    }
}

static PROFILED_SEARCHES: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static DOC_BLOCKS: Cell<u64> = const { Cell::new(0) };
    static POSITION_BLOCKS: Cell<u64> = const { Cell::new(0) };
}

#[inline]
pub(crate) fn count_doc_block() {
    if PROFILED_SEARCHES.load(Ordering::Relaxed) != 0 {
        add_one(&DOC_BLOCKS);
    }
}

/// Apart from the searches, which otherwise look up where the thread has its counts before they are asked.
#[cold]
#[inline(never)]
fn add_one(count: &'static std::thread::LocalKey<Cell<u64>>) {
    count.set(count.get() + 1);
}

#[inline]
pub(crate) fn count_position_block() {
    if PROFILED_SEARCHES.load(Ordering::Relaxed) != 0 {
        add_one(&POSITION_BLOCKS);
    }
}

fn ms(from: Instant, to: Instant) -> f64 {
    to.duration_since(from).as_secs_f64() * 1e3
}

/// Collects one search's profile.
pub(super) struct Recorder {
    started: Instant,
    segments_started: Cell<Option<Instant>>,
    segments_done: Cell<Option<Instant>>,
    matched: Cell<Option<Instant>>,
    parallel: Cell<bool>,
    segments: Mutex<Vec<(usize, SegmentProfile)>>,
}

impl Recorder {
    pub(super) fn new() -> Self {
        PROFILED_SEARCHES.fetch_add(1, Ordering::Relaxed);
        Self {
            started: Instant::now(),
            segments_started: Cell::new(None),
            segments_done: Cell::new(None),
            matched: Cell::new(None),
            parallel: Cell::new(false),
            segments: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn segments_start(&self, parallel: bool) {
        self.segments_started.set(Some(Instant::now()));
        self.parallel.set(parallel);
    }

    pub(super) fn segments_end(&self) {
        self.segments_done.set(Some(Instant::now()));
    }

    /// Every match is known. What is left is to order them and fetch what the page shows.
    pub(super) fn matching_end(&self) {
        self.matched.set(Some(Instant::now()));
    }

    pub(super) const fn segments(&self) -> SegmentRecorder<'_> {
        SegmentRecorder(&self.segments)
    }

    pub(super) fn finish(self, memory_docs: usize) -> SearchProfile {
        let end = Instant::now();
        let matched = self.matched.get().unwrap_or(end);
        let segments_started = self.segments_started.get().unwrap_or(matched);
        let segments_done = self.segments_done.get().unwrap_or(segments_started);
        let mut segments = std::mem::take(&mut *self.segments.lock());
        crate::sort::unstable_by(&mut segments, |a, b| a.0.cmp(&b.0));
        SearchProfile {
            total_ms: ms(self.started, end),
            prepare_ms: ms(self.started, segments_started),
            segments_ms: ms(segments_started, segments_done),
            memory_ms: ms(segments_done, matched),
            finish_ms: ms(matched, end),
            parallel: self.parallel.get(),
            memory_docs,
            segments: segments.into_iter().map(|(_, s)| s).collect(),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        PROFILED_SEARCHES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The part of a [`Recorder`] that the threads searching the segments share.
#[derive(Clone, Copy)]
pub(super) struct SegmentRecorder<'a>(&'a Mutex<Vec<(usize, SegmentProfile)>>);

impl SegmentRecorder<'_> {
    /// Runs the search of one segment on this thread. `search` returns its result and match count.
    pub(super) fn time<R>(self, index: usize, docs: u32, search: impl FnOnce() -> (R, u64)) -> R {
        let (doc_blocks, position_blocks) = (DOC_BLOCKS.get(), POSITION_BLOCKS.get());
        let started = Instant::now();
        let (result, matched) = search();
        let profile = SegmentProfile {
            docs,
            ms: ms(started, Instant::now()),
            matched,
            doc_blocks: DOC_BLOCKS.get() - doc_blocks,
            position_blocks: POSITION_BLOCKS.get() - position_blocks,
        };
        self.0.lock().push((index, profile));
        result
    }
}
