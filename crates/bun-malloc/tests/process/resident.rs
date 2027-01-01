//! What memory a process has of its own.

use std::os::fd::AsRawFd;

/// `struct pm_scan_arg` of Linux.
#[repr(C)]
#[derive(Default)]
struct Scan {
    size: u64,
    flags: u64,
    start: u64,
    end: u64,
    walk_end: u64,
    regions: u64,
    regions_len: u64,
    max_pages: u64,
    inverted: u64,
    all_of: u64,
    any_of: u64,
    returned: u64,
}

/// Whether the page of `address` has memory of its own, or `None` where the system cannot tell. `mincore` also counts
/// the system's page of zeros, which is there once anybody has read the page, such as an agent of a hosted runner that
/// reads the memory of every process.
#[expect(unsafe_code)]
pub(crate) fn has_own_memory(address: usize) -> Option<bool> {
    /// `PAGEMAP_SCAN`, since Linux 6.7.
    const SCAN: u64 = 0xc060_6610;
    const PRESENT: u64 = 1 << 3;
    const ZEROS: u64 = 1 << 5;
    std::thread_local! {
        static PAGES: Option<std::fs::File> = std::fs::File::open("/proc/self/pagemap").ok();
    }
    let size = page_size();
    let start = address & !(size - 1);
    let mut region = [0u64; 3];
    let mut scan = Scan {
        size: size_of::<Scan>() as u64,
        start: start as u64,
        end: (start + size) as u64,
        regions: region.as_mut_ptr().expose_provenance() as u64,
        regions_len: 1,
        inverted: ZEROS,
        all_of: PRESENT | ZEROS,
        returned: PRESENT,
        ..Scan::default()
    };
    let scan: *mut Scan = &raw mut scan;
    PAGES.with(|pages| {
        // SAFETY: the system writes to `scan`, and one region at most.
        let found = unsafe { libc::ioctl(pages.as_ref()?.as_raw_fd(), SCAN as _, scan) };
        (found >= 0).then_some(found > 0)
    })
}

/// As `has_own_memory`, and what `mincore` says where that cannot tell.
#[expect(unsafe_code)]
pub(crate) fn is_resident(address: usize) -> bool {
    has_own_memory(address).unwrap_or_else(|| {
        let (size, mut state) = (page_size(), 0);
        let page = core::ptr::with_exposed_provenance_mut(address & !(size - 1));
        // SAFETY: the range is one page.
        unsafe { libc::mincore(page, size, &raw mut state) == 0 && state & 1 != 0 }
    })
}

#[expect(unsafe_code)]
fn page_size() -> usize {
    // SAFETY: no preconditions.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}
