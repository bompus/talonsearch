//! A message can say that it has billions of something. No memory may be reserved for more than it has bytes for.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use talonsearch_pg_cdc::pgoutput::{decode_pgoutput, PgOutputMsg};

static LARGEST: AtomicUsize = AtomicUsize::new(0);

/// Notes the most that was reserved at once.
struct Noted;

#[expect(unsafe_code, reason = "every call goes to the system's allocator as it is")]
unsafe impl GlobalAlloc for Noted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static NOTED: Noted = Noted;

#[test]
fn a_wrong_number_of_emptied_tables_reserves_nothing() {
    let message = |count: u32| [b"T", &count.to_be_bytes()[..], &[0], &[0, 0, 0, 7]].concat();
    let right = decode_pgoutput(&message(1)).unwrap();
    assert!(matches!(right, PgOutputMsg::Truncate { rel_ids } if rel_ids == [7]));
    LARGEST.store(0, Relaxed);
    assert!(decode_pgoutput(&message(100_000_000)).is_err());
    assert!(LARGEST.load(Relaxed) < 1 << 20);
}
