//! Single-instance lock for a sync pass. The daemon and a manual
//! `kindled sync` (KUAL "Sync now") can otherwise run a pass at the same
//! time and race on state.json, `.part` files and sidecars.
//!
//! A non-blocking `flock` on a file kept open for the whole pass. The lock
//! file lives on tmpfs (`/var/run`, else `/tmp`), never on the userstore:
//! the userstore is FAT and gets exported over USB. `flock` belongs to the
//! open file description, so the kernel drops it when the process exits or
//! is killed — a stale lock file left behind is harmless and is never
//! deleted.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;

const LOCK_PATHS: [&str; 2] = ["/var/run/kindled.lock", "/tmp/kindled.lock"];

pub enum PassLock {
    /// We hold the lock for as long as this file stays open.
    Held(File),
    /// Another kindled process is mid-pass.
    Busy,
    /// No candidate could be opened or locked; the caller proceeds
    /// unlocked rather than never syncing.
    Unavailable,
}

pub fn default_paths() -> Vec<PathBuf> {
    LOCK_PATHS.iter().map(PathBuf::from).collect()
}

/// Tries each candidate in order and takes the first one that can be opened.
pub fn acquire(candidates: &[PathBuf]) -> PassLock {
    for path in candidates {
        // O_NOFOLLOW: /tmp is world-writable; never follow a planted link.
        // No truncate — the file's content is irrelevant.
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path);
        let Ok(file) = file else {
            continue;
        };
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return PassLock::Held(file);
        }
        if io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK) {
            return PassLock::Busy;
        }
        // flock unsupported on this filesystem: try the next candidate.
    }
    PassLock::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kindled-lock-{tag}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn second_acquire_is_busy_until_the_first_is_dropped() {
        let dir = temp_dir("busy");
        let paths = vec![dir.join("kindled.lock")];

        let first = acquire(&paths);
        assert!(matches!(first, PassLock::Held(_)));
        assert!(matches!(acquire(&paths), PassLock::Busy));

        drop(first);
        // A child forked by a concurrently running test can hold a copy of
        // the dropped fd until it execs, so allow a moment for the release.
        let reacquired = (0..200).any(|_| {
            matches!(acquire(&paths), PassLock::Held(_)) || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                false
            }
        });
        assert!(reacquired);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn falls_back_to_the_next_candidate_when_the_first_cannot_be_opened() {
        let dir = temp_dir("fallback");
        let paths = vec![dir.join("missing-dir").join("kindled.lock"), dir.join("kindled.lock")];

        assert!(matches!(acquire(&paths), PassLock::Held(_)));
        assert!(dir.join("kindled.lock").exists());
        assert!(!dir.join("missing-dir").exists()); // never creates directories

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unavailable_when_no_candidate_can_be_opened() {
        let dir = temp_dir("unavailable");
        let paths = vec![dir.join("a").join("kindled.lock"), dir.join("b").join("kindled.lock")];
        assert!(matches!(acquire(&paths), PassLock::Unavailable));
        assert!(matches!(acquire(&[]), PassLock::Unavailable));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stale_lock_file_does_not_block() {
        let dir = temp_dir("stale");
        let path = dir.join("kindled.lock");
        fs::write(&path, b"left over from a killed process").unwrap();
        assert!(matches!(acquire(std::slice::from_ref(&path)), PassLock::Held(_)));
        // Content is left alone (no truncate).
        assert!(!fs::read(&path).unwrap().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn default_paths_are_tmpfs_run_then_tmp() {
        assert_eq!(
            default_paths(),
            vec![PathBuf::from("/var/run/kindled.lock"), PathBuf::from("/tmp/kindled.lock")]
        );
    }
}
