//! A count of looks in place of the time. `query/stop_tests.rs` ends searches with it.

use super::*;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;

/// Counts the looks of a search and ends it at one of them.
#[derive(Debug)]
pub(crate) struct Looks {
    pub(crate) count: AtomicU64,
    stop_at: u64,
}

impl Looks {
    /// Counts a look, and says whether the search ends there.
    pub(super) fn is_last(&self) -> bool {
        self.count.fetch_add(1, Relaxed) >= self.stop_at
    }
}

impl Deadline {
    /// Ends a search at this look, the first is 0, and never at one that it does not have.
    pub(crate) fn at_look(stop_at: u64) -> (Self, Arc<Looks>) {
        let looks = Arc::new(Looks { count: AtomicU64::new(0), stop_at });
        (Self { until: None, looks: Some(Arc::clone(&looks)) }, looks)
    }
}

/// The error of the thread that comes first in the list of threads would win otherwise.
#[test]
fn damage_that_one_thread_found_is_the_error_when_the_time_of_another_is_up() {
    use crate::checked::whole;
    for first in [true, false] {
        let clock = &Clock::new(None, Some(&Deadline::at_look(0).0));
        let damage = || clock.thread(|| Damaged::new("seg_1/dict.zst is damaged".into()).stop());
        let slow = || {
            clock.thread(|| {
                while clock.damaged.get().is_none() {
                    std::thread::yield_now();
                }
                Ticks::new(clock).tick(1);
            });
        };
        let (a, b): (&(dyn Fn() + Sync), &(dyn Fn() + Sync)) =
            if first { (&slow, &damage) } else { (&damage, &slow) };
        // Two threads even where the machine has one.
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let error = whole(|| Ok(pool.install(|| rayon::join(a, b)))).unwrap_err();
        assert!(crate::is_damaged(&error), "{error}");
    }
    // Alone, the time is the error.
    let clock = &Clock::new(None, Some(&Deadline::at_look(0).0));
    let error = whole(|| {
        clock.thread(|| Ticks::new(clock).tick(1));
        Ok(())
    })
    .unwrap_err();
    assert!(is_search_timeout(&error) && clock.damaged.get().is_none());
}
