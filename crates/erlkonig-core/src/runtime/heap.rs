//! Return glibc's free pages without changing the allocator or live ownership.
//! Called by the process controller outside pile locks and after session join.
use std::time::Duration;

pub(super) const RECLAIM_EVERY: Duration = Duration::from_secs(30);

pub(super) fn reclaim() -> bool {
    // malloc_trim is MT-safe and visits all arenas. It can release whole free
    // pages, not live allocations or every fragment between them. Zero means
    // no releasable pages, not an error. See malloc_trim(3).
    unsafe { libc::malloc_trim(0) != 0 }
}
