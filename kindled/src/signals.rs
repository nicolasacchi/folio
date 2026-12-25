//! Graceful stop. SIGTERM and SIGINT only set an atomic flag (the one
//! thing a signal handler may safely do); the sync loops, the download loop
//! and the daemon's waits check it at their next safe point. Nothing is
//! ever interrupted between a delete and the rename that replaces it, or
//! between the two renames of a sidecar unpack: those sequences contain no
//! check, so a stop request simply waits for them to finish.
//!
//! Plain libc `sigaction`, no extra crate. The handler is installed by
//! `kindled daemon` and `kindled sync` only.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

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

// ---- the wake pipe (Folio Home's "Sync now") ---------------------------------
//
// A self-pipe: any thread can end the daemon's wait early without the wait
// ever polling. `sleep_wakeable` is `sleep` that also watches the read end.
// Only a daemon started with HOME=1 creates the pipe; without it
// `sleep_wakeable` is exactly `sleep`.

static WAKE: AtomicBool = AtomicBool::new(false);
/// Wi-Fi has changed: the wait ends, but nobody has asked for a sync.
static NUDGE: AtomicBool = AtomicBool::new(false);
static WAKE_READ: AtomicI32 = AtomicI32::new(-1);
static WAKE_WRITE: AtomicI32 = AtomicI32::new(-1);

/// Creates the wake pipe (`O_CLOEXEC | O_NONBLOCK` on both ends). Called once
/// by the daemon when HOME=1; a second call changes nothing.
pub fn enable_wake() -> std::io::Result<()> {
    if WAKE_READ.load(Ordering::SeqCst) >= 0 {
        return Ok(());
    }
    let mut fds = [-1 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    WAKE_WRITE.store(fds[1], Ordering::SeqCst);
    WAKE_READ.store(fds[0], Ordering::SeqCst);
    Ok(())
}

/// Any thread: ask the daemon loop to end its current wait. Sets the flag,
/// then writes one byte (EAGAIN: a wake is already queued, nothing to do).
pub fn request_wake() {
    WAKE.store(true, Ordering::SeqCst);
    end_wait(ASKED);
}

/// Any thread: end the daemon loop's current wait without asking for a sync.
/// The loop looks for itself what has changed.
pub fn nudge() {
    NUDGE.store(true, Ordering::SeqCst);
    end_wait(NUDGED);
}

/// Clears the nudge; says whether there was one. The pipe is emptied with it,
/// which loses nothing: a sync that was asked for has its own flag.
pub fn take_nudge() -> bool {
    let was = NUDGE.swap(false, Ordering::SeqCst);
    if was {
        drain();
    }
    was
}

/// What a byte in the pipe stands for.
const ASKED: u8 = 1;
const NUDGED: u8 = 2;

fn end_wait(byte: u8) {
    let fd = WAKE_WRITE.load(Ordering::SeqCst);
    if fd >= 0 {
        // The result is deliberately ignored: a full pipe already wakes.
        let _ = unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
    }
}

/// Is a wake pending?
pub fn wake_pending() -> bool {
    WAKE.load(Ordering::SeqCst)
}

/// Clears the flag and drains the pipe; says whether a wake was pending.
pub fn take_wake() -> bool {
    let was = WAKE.swap(false, Ordering::SeqCst);
    drain();
    was
}

/// Empties the pipe; says whether a sync was asked for in it.
fn drain() -> bool {
    let fd = WAKE_READ.load(Ordering::SeqCst);
    let mut asked = false;
    if fd >= 0 {
        let mut sink = [0u8; 64];
        // Non-blocking: stops at EAGAIN.
        loop {
            let read = unsafe { libc::read(fd, sink.as_mut_ptr().cast(), sink.len()) };
            if read <= 0 {
                break;
            }
            asked |= sink.iter().take(read as usize).any(|byte| *byte != NUDGED);
        }
    }
    asked
}

/// Like `sleep`, but also returns early when a wake is requested or the wait is
/// nudged (either stays pending for the caller to see). Slices of at most 5 s, each a
/// `poll(2)` on the pipe, so a stop signal is noticed within a slice and the
/// wait costs no periodic wakeup of its own.
pub fn sleep_wakeable(duration: Duration) -> bool {
    let fd = WAKE_READ.load(Ordering::SeqCst);
    if fd < 0 {
        return sleep(duration);
    }
    const SLICE: Duration = Duration::from_secs(5);
    let deadline = Instant::now() + duration;
    loop {
        if stopping() {
            return false;
        }
        if wake_pending() || NUDGE.load(Ordering::SeqCst) {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        let millis = left.min(SLICE).as_millis().min(i32::MAX as u128) as libc::c_int;
        let mut watched = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // EINTR (SIGTERM) just ends the slice; the loop looks at `stopping`.
        let ready = unsafe { libc::poll(&mut watched, 1, millis.max(1)) };
        if ready > 0 {
            if watched.revents & libc::POLLIN != 0 {
                if wake_pending() || NUDGE.load(Ordering::SeqCst) {
                    return true;
                }
                // A byte with the flag clear (one that raced `take_wake` or
                // `take_nudge`). A sync that was asked for is still one; the
                // other was seen already. Never loop on a readable pipe.
                if drain() {
                    WAKE.store(true, Ordering::SeqCst);
                    return true;
                }
                continue;
            }
            if watched.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                // The pipe is unusable: wait the plain way.
                return sleep(left);
            }
        }
    }
}

/// The wake state is process-global: the tests that touch it (here and in
/// home.rs) take this lock so they cannot see each other's wakes.
#[cfg(test)]
pub(crate) static WAKE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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

    #[test]
    fn a_wake_ends_the_wait_early_and_take_wake_clears_it() {
        let _guard = WAKE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        enable_wake().unwrap();
        enable_wake().unwrap(); // idempotent
        take_wake();
        assert!(!wake_pending());

        let started = Instant::now();
        let waker = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            request_wake();
        });
        assert!(sleep_wakeable(Duration::from_secs(30)));
        waker.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert!(wake_pending());

        // A second request while one is queued is harmless; one take clears both.
        request_wake();
        assert!(take_wake());
        assert!(!wake_pending());
        assert!(!take_wake());

        // With nothing pending the wait lasts its time.
        let started = Instant::now();
        assert!(sleep_wakeable(Duration::from_millis(120)));
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    #[test]
    fn a_byte_in_the_pipe_with_the_flag_clear_does_not_spin() {
        let _guard = WAKE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        enable_wake().unwrap();
        take_wake();
        // The interleaving of the review: request_wake's flag was cleared by
        // take_wake, whose drain ran before the byte arrived.
        let fd = WAKE_WRITE.load(Ordering::SeqCst);
        assert!(fd >= 0);
        let byte = 1u8;
        assert_eq!(
            unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) },
            1
        );
        assert!(!wake_pending());

        let started = Instant::now();
        assert!(sleep_wakeable(Duration::from_secs(30)));
        assert!(started.elapsed() < Duration::from_secs(1));
        // It was reported as the wake it is, and one take clears it for good.
        assert!(wake_pending());
        assert!(take_wake());
        let started = Instant::now();
        assert!(sleep_wakeable(Duration::from_millis(120)));
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    #[test]
    fn a_nudge_ends_the_wait_but_is_no_request_for_a_sync() {
        let _guard = WAKE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        enable_wake().unwrap();
        take_wake();
        take_nudge();
        let started = Instant::now();
        nudge();
        assert!(sleep_wakeable(Duration::from_secs(30)));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!wake_pending());
        assert!(take_nudge());
        assert!(!take_nudge());
        // A sync asked for at the same moment is not lost with it.
        nudge();
        request_wake();
        assert!(take_nudge());
        assert!(wake_pending() && take_wake());
        // The byte of a nudge that was seen already does not end a wait.
        end_wait(NUDGED);
        let started = Instant::now();
        assert!(sleep_wakeable(Duration::from_millis(120)));
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(!wake_pending());
    }
}
