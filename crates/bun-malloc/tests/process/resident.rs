//! What memory a process has of its own.

/// Whether the page of `address` has memory of its own. `mincore` also counts the system's page of zeros, which is
/// there once anybody has read the page, such as an agent of a hosted runner that reads the memory of every process.
#[expect(unsafe_code)]
pub(crate) fn is_resident(address: usize) -> bool {
    /// `struct pm_scan_arg` and `PAGEMAP_SCAN`, since Linux 6.7.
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
    const SCAN: u64 = 0xc060_6610;
    const PRESENT: u64 = 1 << 3;
    const ZEROS: u64 = 1 << 5;
    // SAFETY: no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize };
    let start = address & !(size - 1);
    let mut region = [0u64; 3];
    let scan = Scan {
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
    std::thread_local! {
        static PAGES: std::fs::File = std::fs::File::open("/proc/self/pagemap").unwrap();
    }
    let found = PAGES.with(|pages| {
        // SAFETY: the system writes one region at most.
        unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(pages), SCAN as _, &raw const scan) }
    });
    if found >= 0 {
        return found > 0;
    }
    let mut state = 0;
    // SAFETY: the range is one page.
    let known = unsafe {
        libc::mincore(core::ptr::with_exposed_provenance_mut(start), size, &raw mut state) == 0
    };
    known && state & 1 != 0
}
