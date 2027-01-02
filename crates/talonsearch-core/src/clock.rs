//! When a search has to be done. Every step of it gets the same [`Clock`], and stops there once the time
//! is up, with an error and never with a part of the answer.

use crate::checked::{noting, stop, Damaged};
use roaring::RoaringBitmap;
use std::cell::Cell;
use std::cmp::Ordering;
use std::fmt;
use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

/// How long a search can take when nobody says otherwise, in ms.
pub const DEFAULT_SEARCH_TIMEOUT_MS: u64 = 2_000;
/// Steps between two looks at the clock. One is about as long as reading a list of a few documents, so
/// this is a millisecond or two, and most searches are done before the first look.
const STEPS: u32 = 1_024;
/// So many places of a word in one document make it a long one, which is read and compared with looks at the
/// clock in between.
pub(crate) const LONG: usize = if cfg!(test) { 4 } else { 1 << 16 };
/// The turns of a short loop between two looks.
pub(crate) const TURNS: usize = if cfg!(test) { 4 } else { 4_096 };

/// Documents that are read between two looks where to count each would be too much, and what they are for the
/// clock.
pub(crate) const PIECE: u32 = if cfg!(test) { 16 } else { 1 << 16 };
pub(crate) const PIECE_STEPS: u32 = 256;

/// Documents of a segment that one list is read for between two looks.
pub(crate) const STRETCH: u32 = if cfg!(test) { 64 } else { 1 << 18 };

/// `docs` in parts of `PIECE`.
pub(crate) fn in_pieces(docs: &RoaringBitmap) -> impl Iterator<Item = roaring::bitmap::Iter<'_>> {
    let whole = docs.len() <= u64::from(PIECE);
    let parts = if whole { 0 } else { docs.max().unwrap_or(0) / PIECE + 1 };
    let of = |n| docs.range(n * PIECE..=n * PIECE + (PIECE - 1));
    whole.then(|| docs.iter()).into_iter().chain((0..parts).map(of))
}

/// When a whole request has to be answered, which can be several searches, and how large the answer can be.
#[derive(Debug, Clone, Default)]
pub struct Deadline {
    /// The moment, and the limit in ms that it comes from. `None` when there is no limit.
    until: Option<(Instant, u64)>,
    room: Option<Arc<Room>>,
    #[cfg(test)]
    looks: Option<Arc<tests::Looks>>,
}

/// The bytes that the texts of an answer can have, and those they have so far.
#[derive(Debug)]
struct Room {
    most: usize,
    used: AtomicUsize,
}

impl Deadline {
    /// So many ms from now. There is no limit with 0, and none in WebAssembly, which has no clock.
    pub fn after(ms: u64) -> Self {
        let has_limit = ms > 0 && !cfg!(target_family = "wasm");
        // A limit that no clock can show is none.
        let until =
            has_limit.then(|| Instant::now().checked_add(Duration::from_millis(ms))).flatten();
        Self {
            until: until.map(|until| (until, ms)),
            room: None,
            #[cfg(test)]
            looks: None,
        }
    }

    /// The same for an answer whose documents, snippets, explanations and counts have at most so many bytes
    /// together. The first of them can have more, so that there is an answer with any one document. An answer
    /// that gets larger is an error (see [`is_answer_too_large`]) before the next document is read.
    #[must_use]
    pub fn with_most_bytes(self, most: usize) -> Self {
        Self { room: Some(Arc::new(Room { most, used: AtomicUsize::new(0) })), ..self }
    }
}

/// The clock of one search, which all its steps and threads share.
pub(crate) struct Clock {
    /// The limit of this search in ms, 0 for none.
    ms: u64,
    whole: Deadline,
    until: OnceLock<Option<(Instant, u64)>>,
    /// The damage that a thread of the search has found.
    damaged: OnceLock<Damaged>,
}

impl Clock {
    /// Of a search with its own `timeout`, as a part of a request with a `whole` deadline or alone.
    pub(crate) fn new(timeout: Option<u64>, whole: Option<&Deadline>) -> Self {
        let ms = timeout.unwrap_or(if whole.is_some() { 0 } else { DEFAULT_SEARCH_TIMEOUT_MS });
        let whole = whole.cloned().unwrap_or_default();
        Self { ms, whole, until: OnceLock::new(), damaged: OnceLock::new() }
    }

    /// Runs what one of several threads does for the search. When it finds a damaged file, that is the error
    /// of the search, also if the time of another thread is up after that.
    pub(crate) fn thread<T>(&self, run: impl FnOnce() -> T) -> T {
        noting(|why| drop(self.damaged.set(why)), run)
    }

    /// `order` with looks at the clock, for a sort on several threads.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn counted<T, F: Fn(&T, &T) -> Ordering + Sync>(
        &self,
        order: F,
    ) -> impl Fn(&T, &T) -> Ordering + Sync + use<'_, T, F> {
        move |a, b| {
            let n = COMPARED.get();
            COMPARED.set(n.wrapping_add(1));
            if n % TURNS == TURNS - 1 {
                Ticks::new(self).look();
            }
            order(a, b)
        }
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn counted<T, F: Fn(&T, &T) -> Ordering + Sync>(
        &self,
        order: F,
    ) -> impl Fn(&T, &T) -> Ordering + Sync + use<'_, T, F> {
        let _ = self;
        order
    }

    fn is_running(&self) -> bool {
        #[cfg(target_family = "wasm")]
        {
            let _ = self;
            false
        }
        #[cfg(not(target_family = "wasm"))]
        {
            #[cfg(test)]
            if self.whole.looks.is_some() {
                return true;
            }
            self.whole.until.is_some() || matches!(self.until.get(), Some(Some(_)))
        }
    }

    fn end(&self, stopped: Stopped) -> ! {
        if let Some(why) = self.damaged.get() {
            why.clone().stop();
        }
        stop(stopped.into())
    }

    /// Counts so many bytes for a hit of the answer, allowing the first hit to exceed the limit.
    pub(crate) fn takes(&self, bytes: impl FnOnce() -> usize) {
        self.charge(bytes, true);
    }

    /// Counts so many bytes strictly, ending even when nothing was counted before.
    pub(crate) fn takes_strict(&self, bytes: impl FnOnce() -> usize) {
        self.charge(bytes, false);
    }

    /// Bytes already charged to this request's room (0 when no byte limit is set).
    pub(crate) fn used_bytes(&self) -> usize {
        self.whole.room.as_deref().map_or(0, |r| r.used.load(Relaxed))
    }

    /// Charges additional bytes belonging to a hit already accounted for (such as hydrated stored
    /// document text), allowing the very first hit of an answer (`allow_exceed`) to exceed `most`
    /// just as single-pass `read_hits` does.
    pub(crate) fn takes_doc(&self, bytes: impl FnOnce() -> usize, allow_exceed: bool) {
        if let Some(Room { most, used }) = self.whole.room.as_deref() {
            let bytes = bytes();
            let before = used.fetch_add(bytes, Relaxed);
            if !allow_exceed && bytes > 0 && before.saturating_add(bytes) > *most {
                self.end(Stopped::Large(*most));
            }
        }
    }

    /// Ends before reading the next document when the request has already reached its byte limit.
    pub(crate) fn check_room(&self) {
        if let Some(Room { most, used }) = self.whole.room.as_deref() {
            let used = used.load(Relaxed);
            if used > 0 && used >= *most {
                self.end(Stopped::Large(*most));
            }
        }
    }

    fn charge(&self, bytes: impl FnOnce() -> usize, allow_first: bool) {
        if let Some(Room { most, used }) = self.whole.room.as_deref() {
            let bytes = bytes();
            let before = used.fetch_add(bytes, Relaxed);
            if (!allow_first || before > 0) && bytes > 0 && before.saturating_add(bytes) > *most {
                self.end(Stopped::Large(*most));
            }
        }
    }

    /// Ends the search when its time is up. The time starts with the first look, which comes so soon that it
    /// makes no difference, and a search too small for a look needs no clock.
    #[cfg(not(target_family = "wasm"))]
    #[cold]
    #[inline(never)]
    fn look(&self) {
        let start = || {
            let own = Deadline::after(self.ms).until;
            [own, self.whole.until].into_iter().flatten().min()
        };
        if let Some((until, ms)) = *self.until.get_or_init(start) {
            if Instant::now() >= until {
                self.end(Stopped::Time(ms));
            }
        }
    }

    #[cfg(target_family = "wasm")]
    #[inline(always)]
    fn look(&self) {
        let _ = self;
    }

    /// Captures the remaining active-work budget after a synchronous phase so lazy streaming
    /// batches share the same budget without charging consumer idle time between reads.
    pub(crate) fn into_active_budget(
        self,
        #[cfg(not(target_family = "wasm"))] started: Instant,
    ) -> ActiveBudget {
        #[cfg(not(target_family = "wasm"))]
        let remaining = {
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(started);
            let own = (self.ms > 0).then(|| Duration::from_millis(self.ms).saturating_sub(elapsed));
            let whole = self.whole.until.map(|(until, _)| until.saturating_duration_since(now));
            [own, whole].into_iter().flatten().min()
        };
        #[cfg(target_family = "wasm")]
        let remaining = None;
        let ms = match (self.ms > 0, self.whole.until) {
            (true, Some((_, w))) => self.ms.min(w),
            (true, None) => self.ms,
            (false, Some((_, w))) => w,
            (false, None) => 0,
        };
        ActiveBudget {
            remaining,
            ms,
            #[cfg(test)]
            looks: self.whole.looks,
        }
    }
}

/// Remaining active-work budget shared across ranking and lazy streaming batches without charging
/// time spent waiting on the consumer between reads.
#[derive(Clone)]
pub(crate) struct ActiveBudget {
    remaining: Option<Duration>,
    ms: u64,
    #[cfg(test)]
    looks: Option<Arc<tests::Looks>>,
}

impl ActiveBudget {
    #[cfg(test)]
    pub(crate) const fn remaining(&self) -> Option<Duration> {
        self.remaining
    }

    /// Runs `f` under a fresh `Clock` bounded by `self.remaining` and deducts only the active
    /// duration of `f`, leaving consumer wait time between calls outside the search timeout.
    pub(crate) fn run<T>(&mut self, f: impl FnOnce(&Clock) -> io::Result<T>) -> io::Result<T> {
        #[cfg(not(target_family = "wasm"))]
        let started = Instant::now();
        if let Some(rem) = self.remaining {
            if rem.is_zero() {
                return Err(Stopped::Time(self.ms).into());
            }
        }
        #[cfg(not(target_family = "wasm"))]
        let until = self.remaining.and_then(|rem| started.checked_add(rem)).map(|u| (u, self.ms));
        #[cfg(target_family = "wasm")]
        let until = None;
        let whole = Deadline {
            until,
            room: None,
            #[cfg(test)]
            looks: self.looks.clone(),
        };
        let clock = Clock { ms: 0, whole, until: OnceLock::new(), damaged: OnceLock::new() };
        let res = crate::checked::whole(|| f(&clock));
        #[cfg(not(target_family = "wasm"))]
        if let Some(rem) = &mut self.remaining {
            *rem = rem.saturating_sub(started.elapsed());
        }
        res
    }
}

thread_local! {
    /// How often a sort of several threads compared something in this one.
    static COMPARED: Cell<usize> = const { Cell::new(0) };
}

/// Counts the steps of one thread of a search.
pub(crate) struct Ticks<'a> {
    clock: &'a Clock,
    left: Cell<u32>,
}

impl<'a> Ticks<'a> {
    /// Looks at the clock when the time is running. A request can have so many small searches, or a search so
    /// many small segments, that none of them has a look of its own.
    pub(crate) fn new(clock: &'a Clock) -> Self {
        let ticks = Self { clock, left: Cell::new(STEPS - 1) };
        if clock.is_running() {
            ticks.look();
        }
        ticks
    }

    /// Goes on by `steps`, and ends the search when its time is up.
    #[cfg(not(target_family = "wasm"))]
    #[inline]
    pub(crate) fn tick(&self, steps: u32) {
        #[cfg(test)]
        if let Some(looks) = &self.clock.whole.looks {
            if looks.is_last() {
                self.clock.end(Stopped::Time(0));
            }
        }
        let (left, is_over) = self.left.get().overflowing_sub(steps);
        self.left.set(left);
        if is_over {
            self.start_again();
        }
    }

    /// WebAssembly has no search clock, so tick checks compile away completely.
    #[cfg(target_family = "wasm")]
    #[inline(always)]
    pub(crate) fn tick(&self, _steps: u32) {
        let _ = self;
    }

    /// Apart from `tick`, which is in the hottest loops.
    #[cfg(not(target_family = "wasm"))]
    #[cold]
    #[inline(never)]
    fn start_again(&self) {
        self.left.set(STEPS - 1);
        self.clock.look();
    }

    /// The same in turn `n` of a loop that does very little in each.
    #[inline]
    pub(crate) fn turn(&self, n: usize) {
        #[cfg(not(target_family = "wasm"))]
        if n % TURNS == TURNS - 1 {
            self.look();
        }
        #[cfg(target_family = "wasm")]
        let _ = (self, n);
    }

    /// The same with a look at the clock in any case, for work that is long in itself.
    #[inline]
    pub(crate) fn look(&self) {
        #[cfg(not(target_family = "wasm"))]
        self.tick(STEPS);
        #[cfg(target_family = "wasm")]
        let _ = self;
    }

    /// Sorts a list with looks at the clock when it is a long one.
    #[inline]
    pub(crate) fn sort<T>(&self, list: &mut [T], order: impl Fn(&T, &T) -> Ordering) {
        #[cfg(target_family = "wasm")]
        {
            let _ = self;
            crate::sort::unstable_by(list, order);
        }
        #[cfg(not(target_family = "wasm"))]
        {
            if list.len() > LONG {
                self.sort_long(list, order);
            } else {
                crate::sort::unstable_by(list, order);
            }
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[cold]
    #[inline(never)]
    fn sort_long<T>(&self, list: &mut [T], order: impl Fn(&T, &T) -> Ordering) {
        crate::sort::unstable_by(list, |a, b| {
            self.tick(1);
            order(a, b)
        });
    }

    /// Stable-sorts a list with looks at the clock when it is a long one.
    #[inline]
    pub(crate) fn stable_sort<T>(&self, list: &mut [T], order: impl Fn(&T, &T) -> Ordering) {
        #[cfg(target_family = "wasm")]
        {
            let _ = self;
            crate::sort::stable_by(list, order);
        }
        #[cfg(not(target_family = "wasm"))]
        {
            if list.len() > LONG {
                self.stable_sort_long(list, order);
            } else {
                crate::sort::stable_by(list, order);
            }
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[cold]
    #[inline(never)]
    fn stable_sort_long<T>(&self, list: &mut [T], order: impl Fn(&T, &T) -> Ordering) {
        crate::sort::stable_by(list, |a, b| {
            self.tick(1);
            order(a, b)
        });
    }

    /// Puts those before the others that are the first `count` in order, with looks at the clock when the list
    /// is a long one.
    #[inline]
    pub(crate) fn select<T>(
        &self,
        list: &mut [T],
        count: usize,
        order: impl Fn(&T, &T) -> Ordering,
    ) {
        #[cfg(target_family = "wasm")]
        {
            let _ = self;
            crate::sort::select_nth_unstable_by(list, count, order);
        }
        #[cfg(not(target_family = "wasm"))]
        {
            if list.len() > LONG {
                self.select_long(list, count, order);
            } else {
                crate::sort::select_nth_unstable_by(list, count, order);
            }
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[cold]
    #[inline(never)]
    fn select_long<T>(&self, list: &mut [T], count: usize, order: impl Fn(&T, &T) -> Ordering) {
        crate::sort::select_nth_unstable_by(list, count, |a, b| {
            self.tick(1);
            order(a, b)
        });
    }

    /// The first `limit` of a list in order, with looks at the clock when it is a long one.
    pub(crate) fn first<T>(
        &self,
        mut list: Vec<T>,
        limit: usize,
        order: impl Fn(&T, &T) -> Ordering,
    ) -> Vec<T> {
        if list.len() > limit {
            self.select(&mut list, limit, &order);
            list.truncate(limit);
        }
        self.sort(&mut list, order);
        list
    }

    /// The items of a loop that does very little for each, with looks in between.
    #[inline]
    pub(crate) fn each<'t, I: Iterator>(
        &'t self,
        items: I,
    ) -> impl Iterator<Item = I::Item> + use<'t, 'a, I> {
        items.enumerate().map(|(n, item)| {
            self.turn(n);
            item
        })
    }

    /// `docs` in parts, with a look before each now and then.
    pub(crate) fn pieces<'t, 'd>(
        &'t self,
        docs: &'d RoaringBitmap,
    ) -> impl Iterator<Item = roaring::bitmap::Iter<'d>> + use<'t, 'a, 'd> {
        in_pieces(docs).inspect(|_| self.tick(PIECE_STEPS))
    }

    /// The same before reading a list with so many documents.
    #[inline]
    pub(crate) fn tick_list(&self, documents: u32) {
        self.tick(1 + documents / 1_024);
    }

    /// Where to stop for a look when a list with so many documents is read from `doc` to `last`. A short list
    /// is read at once.
    #[inline]
    pub(crate) fn stretch(documents: u32, doc: u32, last: u32) -> u32 {
        if documents > STRETCH {
            last.min(doc.saturating_add(STRETCH))
        } else {
            last
        }
    }
}

/// Why a search was ended before it had its answer.
#[derive(Debug, Clone)]
pub(crate) enum Stopped {
    /// It took longer than so many ms.
    Time(u64),
    /// This pattern, with those before it, stands for too many words.
    Words(String),
    /// A `group_by` search matched more candidate documents than the working-memory limit allows.
    Groups(usize),
    /// A `group_by` search retained more distinct text key bytes than the working-memory limit allows.
    GroupKeys(usize),
    /// A search for IDs with scores found more than so many, and asked for more.
    Scores(usize),
    /// The answer has more than so many bytes.
    Large(usize),
}

/// The words that all patterns of a search can stand for together, counted in each segment that has them.
/// They are kept in memory, which a limit of time does not bound.
pub(crate) const MOST_WORDS: usize = if cfg!(test) { 20_000 } else { 2_000_000 };
/// The matched candidate documents a `group_by` search may materialize and collapse in memory.
pub(crate) const MOST_GROUP_CANDIDATES: usize = if cfg!(test) { 20_000 } else { 250_000 };
/// The IDs that one search can have with scores. Ranking them takes 32 bytes each, and 12 to 20 are kept until
/// the last one is read. Without scores, each takes a bit.
pub(crate) const MOST_SCORES: usize = if cfg!(test) { 20_000 } else { 1_000_000 };
/// Maximum total bytes of distinct text keys retained by a `group_by` collapser.
pub(crate) const MAX_GROUP_KEY_BYTES: usize =
    if cfg!(test) { 256 * 1024 } else { 16 * 1024 * 1024 };
/// Letters of the pattern that an answer names.
const SHOWN: usize = 60;

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Time(ms) => write!(
                f,
                "the search was stopped, as it took longer than {ms} ms (`search_timeout_ms`); use rarer words, shorter phrases, fewer parts, or more letters before or after `*`"
            ),
            Self::Large(most) => write!(
                f,
                "the answer has more than {} MiB; ask for fewer hits with `limit`, leave out `include_docs`, `explain` or `facets`, or put fewer searches into one request",
                most >> 20
            ),
            Self::Words(pattern) => {
                let cut: String = pattern.chars().take(SHOWN).collect();
                let dots = if cut.len() < pattern.len() { "..." } else { "" };
                write!(
                    f,
                    "invalid search: its patterns stand for more than {MOST_WORDS} words, up to `{cut}{dots}`; write more letters, or fewer patterns"
                )
            }
            Self::Groups(most) => write!(
                f,
                "invalid search: `group_by` matched more than {most} documents; add a `filter` or narrower query terms"
            ),
            Self::Scores(most) => write!(
                f,
                "invalid search: more than {most} IDs with scores; ask for at most so many with `limit`, add a `filter`, or leave out `include_scores`"
            ),
            Self::GroupKeys(most_bytes) => {
                if *most_bytes >= (1 << 20) {
                    write!(
                        f,
                        "invalid search: `group_by` distinct text keys exceeded {} MiB; add a `filter`, narrower query terms, or group by a shorter field",
                        most_bytes >> 20
                    )
                } else {
                    write!(
                        f,
                        "invalid search: `group_by` distinct text keys exceeded {} KiB; add a `filter`, narrower query terms, or group by a shorter field",
                        most_bytes >> 10
                    )
                }
            }
        }
    }
}

impl std::error::Error for Stopped {}

impl From<Stopped> for io::Error {
    fn from(why: Stopped) -> Self {
        let kind = match why {
            Stopped::Time(_) => ErrorKind::TimedOut,
            Stopped::Words(_) | Stopped::Groups(_) | Stopped::GroupKeys(_) | Stopped::Scores(_) => {
                ErrorKind::InvalidInput
            }
            Stopped::Large(_) => ErrorKind::FileTooLarge,
        };
        Self::new(kind, why)
    }
}

fn stopped(e: &io::Error) -> Option<&Stopped> {
    e.get_ref()?.downcast_ref()
}

/// Whether a search was ended because its time was up.
pub fn is_search_timeout(e: &io::Error) -> bool {
    matches!(stopped(e), Some(Stopped::Time(_)))
}

/// Whether a search was ended because the answer of its request has more bytes than it may.
pub fn is_answer_too_large(e: &io::Error) -> bool {
    matches!(stopped(e), Some(Stopped::Large(_)))
}

/// Error returned when a `group_by` search exceeds the working-memory candidate limit.
/// Returned as a normal `io::Error` (never unwinding) so native and WebAssembly callers handle it
/// without trapping or losing in-memory index state.
#[cold]
#[inline(never)]
pub(crate) fn group_cap_error(most: usize) -> io::Error {
    Stopped::Groups(most).into()
}

/// Error returned when distinct `group_by` text keys exceed the collapser's byte budget.
#[cold]
#[inline(never)]
pub(crate) fn group_key_bytes_error(most_bytes: usize) -> io::Error {
    Stopped::GroupKeys(most_bytes).into()
}

/// Shared candidate budget across segments and multi-index workers for `group_by`.
pub(crate) struct GroupBudget {
    most: u64,
    seen: std::sync::atomic::AtomicU64,
}

impl GroupBudget {
    pub(crate) const fn new(most: usize) -> Self {
        Self { most: most as u64, seen: std::sync::atomic::AtomicU64::new(0) }
    }

    #[inline]
    pub(crate) const fn most(&self) -> usize {
        self.most as usize
    }

    #[inline]
    pub(crate) fn exceeded(&self) -> bool {
        self.seen.load(Relaxed) > self.most
    }

    /// Remaining candidate matches still allowed before overflowing (`0` when at or over the cap).
    #[inline]
    pub(crate) fn remaining(&self) -> u64 {
        self.most.saturating_sub(self.seen.load(Relaxed))
    }

    /// Remaining candidate slots before overflowing (plus 1 sentinel so callers detect overflow).
    #[inline]
    pub(crate) fn remaining_cap(&self) -> usize {
        self.remaining().saturating_add(1).min(usize::MAX as u64) as usize
    }

    /// Records `count` matched candidates and returns `true` once the shared cap is exceeded.
    #[inline]
    pub(crate) fn add(&self, count: u64) -> bool {
        let prev = self.seen.fetch_add(count, Relaxed);
        prev.saturating_add(count) > self.most
    }
}

/// Whether a search was ended because its patterns stand for too many words, `group_by` matched more
/// candidate documents or distinct key bytes than the working-memory limit allows, or too many IDs should
/// have scores.
pub fn is_search_too_large(e: &io::Error) -> bool {
    matches!(
        stopped(e),
        Some(Stopped::Words(_) | Stopped::Groups(_) | Stopped::GroupKeys(_) | Stopped::Scores(_))
    )
}
