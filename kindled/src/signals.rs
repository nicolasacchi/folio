//! Graceful stop. SIGTERM and SIGINT only set an atomic flag (the one
//! thing a signal handler may safely do); the sync loops, the download loop
//! and the daemon's waits check it at their next safe point. Nothing is
//! ever interrupted between a delete and the rename that replaces it, or
//! between the two renames of a sidecar unpack: those sequences contain no
//! check, so a stop request simply waits for them to finish.
//!
//! Plain libc `sigaction`, no extra crate. The handler is installed by
//! `kindled daemon` and `kindled sync` only.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_signal: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Routes SIGTERM and SIGINT to the stop flag.
pub fn install() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut action.sa_mask);
            // No SA_RESTART: a sleeping daemon must wake up.
            action.sa_flags = 0;
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// Has a stop been requested?
pub fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Sleeps for `duration`, returning early (with `false`) as soon as a stop
/// is requested. Sleeps in slices of at most 5 s so a signal that lands
/// just before the syscall starts is noticed within one slice.
pub fn sleep(duration: Duration) -> bool {
    const SLICE: Duration = Duration::from_secs(5);
    let mut remaining = duration;
    while !remaining.is_zero() {
        if stopping() {
            return false;
        }
        let slice = remaining.min(SLICE);
        let request = libc::timespec {
            tv_sec: slice.as_secs() as libc::time_t,
            tv_nsec: slice.subsec_nanos() as libc::c_long,
        };
        let mut left = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        let interrupted = unsafe { libc::nanosleep(&request, &mut left) } != 0;
        let unslept = if interrupted {
            Duration::new(left.tv_sec.max(0) as u64, left.tv_nsec.clamp(0, 999_999_999) as u32)
        } else {
            Duration::ZERO
        };
        remaining = remaining.saturating_sub(slice.saturating_sub(unslept));
    }
    !stopping()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_sleep_completes_when_nothing_asks_to_stop() {
        // The global flag is only ever set by a real signal, which no test
        // in this process sends.
        assert!(!stopping());
        assert!(sleep(Duration::from_millis(15)));
        assert!(sleep(Duration::ZERO));
    }
}
