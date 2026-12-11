//! SIGINT and SIGTERM taken in by a thread that waits for them, so a stop
//! unwinds through the code that cleans up instead of ending the process.

use std::time::Duration;

/// Block SIGINT and SIGTERM in this thread and every thread started after,
/// so [`signalled`] receives them. Call before starting any thread.
pub fn block_signals() {
    // SAFETY: plain signal mask calls on a set built here
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, libc::SIGINT);
        libc::sigaddset(&raw mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut());
    }
}

/// Whether SIGINT or SIGTERM came within `wait`.
pub fn signalled(wait: Duration) -> bool {
    // SAFETY: as in block_signals; sigtimedwait only reads the set and timeout
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, libc::SIGINT);
        libc::sigaddset(&raw mut set, libc::SIGTERM);
        let timeout = libc::timespec {
            tv_sec: i64::try_from(wait.as_secs()).unwrap_or(1),
            tv_nsec: i64::from(wait.subsec_nanos()),
        };
        libc::sigtimedwait(&raw const set, std::ptr::null_mut(), &raw const timeout) > 0
    }
}
