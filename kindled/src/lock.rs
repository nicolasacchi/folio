//! Single-instance lock for a sync pass. The daemon and a manual
//! `kindled sync` (KUAL "Sync now") can otherwise run a pass at the same
//! time and race on state.json, partial downloads and sidecars.
//!
//! A non-blocking `flock` on a file kept open for the whole pass. The lock
//! file lives on tmpfs (`/var/run`, else `/tmp`), never on the userstore:
//! the userstore is FAT and gets exported over USB. `flock` belongs to the
//! open file description, so the kernel drops it when the process exits or
//! is killed — a stale lock file left behind is harmless and is never
//! deleted.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LOCK_PATHS: [&str; 2] = ["/var/run/kindled.lock", "/tmp/kindled.lock"];
/// The daemon's own lock, held for the whole life of `kindled daemon` and
/// holding its pid. Separate from the per-pass lock, which the daemon
/// itself takes and drops on every pass.
const DAEMON_LOCK_PATHS: [&str; 2] = ["/var/run/kindled-daemon.lock", "/tmp/kindled-daemon.lock"];

pub enum PassLock {
    /// We hold the lock for as long as this file stays open.
    Held(File),
    /// Another kindled process is mid-pass.
    Busy,
    /// No candidate could be opened or locked; the caller refuses to run
    /// unlocked (a failed pass).
    Unavailable,
}

pub fn default_paths() -> Vec<PathBuf> {
    LOCK_PATHS.iter().map(PathBuf::from).collect()
}

/// O_NOFOLLOW: /tmp is world-writable; never follow a planted link. No
/// truncate — the content is irrelevant (pass lock) or rewritten by the
/// holder (daemon lock). Mode 0600.
fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// `flock(file, operation | LOCK_NB)`: `Ok(true)` taken, `Ok(false)` held
/// by someone else, `Err` when this filesystem cannot flock at all.
fn try_flock(file: &File, operation: libc::c_int) -> io::Result<bool> {
    let rc = unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(error)
    }
}

/// Tries each candidate in order and takes the first one that can be opened.
pub fn acquire(candidates: &[PathBuf]) -> PassLock {
    for path in candidates {
        let Ok(file) = open_lock_file(path) else {
            continue;
        };
        match try_flock(&file, libc::LOCK_EX) {
            Ok(true) => return PassLock::Held(file),
            Ok(false) => return PassLock::Busy,
            // flock unsupported on this filesystem: try the next candidate.
            Err(_) => {}
        }
    }
    PassLock::Unavailable
}

pub enum DaemonLock {
    /// We are the daemon; the lock lives as long as this file stays open.
    Held(File),
    /// Another daemon runs (its pid, when the file says).
    Busy(Option<u32>),
    /// No candidate could be opened or locked; the singleton cannot be
    /// enforced (the caller refuses to start).
    Unavailable,
}

pub fn daemon_paths() -> Vec<PathBuf> {
    DAEMON_LOCK_PATHS.iter().map(PathBuf::from).collect()
}

fn read_pid(file: &File) -> Option<u32> {
    let mut buffer = [0u8; 32];
    let read = file.read_at(&mut buffer, 0).ok()?;
    let text = std::str::from_utf8(&buffer[..read]).ok()?;
    text.lines().next()?.trim().parse::<u32>().ok().filter(|pid| *pid > 1)
}

/// Takes the daemon singleton on the first usable candidate and records our
/// pid in it (for `kindled stop`).
pub fn acquire_daemon(candidates: &[PathBuf]) -> DaemonLock {
    for path in candidates {
        let Ok(file) = open_lock_file(path) else {
            continue;
        };
        match try_flock(&file, libc::LOCK_EX) {
            Ok(true) => {
                let pid = format!("{}\n", std::process::id());
                let written = file.set_len(0).and_then(|()| file.write_all_at(pid.as_bytes(), 0));
                if let Err(error) = written {
                    logln!("could not record the daemon pid in {}: {error}", path.display());
                }
                return DaemonLock::Held(file);
            }
            Ok(false) => return DaemonLock::Busy(read_pid(&file)),
            Err(_) => {}
        }
    }
    DaemonLock::Unavailable
}

#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    /// The daemon with this pid was signalled and has exited.
    Gone(u32),
    /// Nothing holds a daemon lock.
    NotRunning(String),
}

/// Is this `/proc/<pid>/cmdline` content `…/kindled daemon`?
pub fn cmdline_is_daemon(cmdline: &[u8]) -> bool {
    let mut args = cmdline.split(|byte| *byte == 0);
    let program = args.next().unwrap_or_default();
    let name = program.rsplit(|byte| *byte == b'/').next().unwrap_or_default();
    name.starts_with(b"kindled") && args.next() == Some(b"daemon".as_slice())
}

/// The real check used by `kindled stop`.
pub fn proc_is_kindled_daemon(pid: u32) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmdline| cmdline_is_daemon(&cmdline))
}

/// `kindled stop`: finds the daemon through its lock file, checks that the
/// lock really is held and that the pid is a kindled daemon, sends SIGTERM
/// and waits (up to `timeout`) for the lock to be released. Never escalates
/// to SIGKILL: a daemon stuck mid-operation is reported, not killed.
pub fn stop_daemon(
    candidates: &[PathBuf],
    is_daemon: &dyn Fn(u32) -> bool,
    timeout: Duration,
    step: Duration,
) -> Result<Stopped, String> {
    for path in candidates {
        let file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path) {
            Ok(file) => file,
            Err(_) => continue,
        };
        // A shared lock conflicts with the daemon's exclusive one.
        match try_flock(&file, libc::LOCK_SH) {
            Ok(true) => continue, // nobody holds it: a stale file
            Ok(false) => {}
            Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
        }
        let pid = read_pid(&file)
            .ok_or_else(|| format!("{} is locked but holds no usable pid", path.display()))?;
        if pid == std::process::id() {
            return Err("refusing to signal myself".into());
        }
        if !is_daemon(pid) {
            return Err(format!("pid {pid} holds {} but is not a kindled daemon; not signalling it", path.display()));
        }
        if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
            return Err(format!("could not signal pid {pid}: {}", io::Error::last_os_error()));
        }
        let deadline = Instant::now() + timeout;
        loop {
            // The kernel drops the lock the moment the process exits.
            if matches!(try_flock(&file, libc::LOCK_SH), Ok(true)) {
                return Ok(Stopped::Gone(pid));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "daemon (pid {pid}) did not exit within {}s; it was sent SIGTERM and may be \
                     finishing a download",
                    timeout.as_secs()
                ));
            }
            std::thread::sleep(step);
        }
    }
    Ok(Stopped::NotRunning("no daemon lock is held".into()))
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

    // ---- the daemon singleton and `kindled stop` ----

    #[test]
    fn a_second_daemon_is_refused_and_told_who_runs() {
        let dir = temp_dir("singleton");
        let paths = vec![dir.join("kindled-daemon.lock")];

        let first = acquire_daemon(&paths);
        assert!(matches!(first, DaemonLock::Held(_)));
        match acquire_daemon(&paths) {
            DaemonLock::Busy(pid) => assert_eq!(pid, Some(std::process::id())),
            _ => panic!("a second daemon must be refused"),
        }
        // The per-pass lock is a different file and stays available.
        assert!(matches!(acquire(&[dir.join("kindled.lock")]), PassLock::Held(_)));

        drop(first);
        let again = (0..200).any(|_| {
            matches!(acquire_daemon(&paths), DaemonLock::Held(_)) || {
                std::thread::sleep(Duration::from_millis(10));
                false
            }
        });
        assert!(again, "the lock goes with the daemon");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_daemon_lock_file_is_private_and_never_follows_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("daemon-mode");
        let path = dir.join("kindled-daemon.lock");
        let _held = acquire_daemon(std::slice::from_ref(&path));
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        let target = dir.join("elsewhere");
        fs::write(&target, b"keep").unwrap();
        let link = dir.join("link.lock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(acquire_daemon(&[link]), DaemonLock::Unavailable));
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cmdline_must_be_a_kindled_binary_running_the_daemon_command() {
        assert!(cmdline_is_daemon(b"/mnt/us/privatecloud/kindled\0daemon\0"));
        assert!(cmdline_is_daemon(b"kindled\0daemon"));
        assert!(!cmdline_is_daemon(b"/mnt/us/privatecloud/kindled\0sync\0"));
        assert!(!cmdline_is_daemon(b"/bin/sh\0kindled\0daemon\0"));
        assert!(!cmdline_is_daemon(b"/usr/bin/vim\0daemon\0"));
        assert!(!cmdline_is_daemon(b""));
        // The real reader: this test process is not a kindled daemon.
        assert!(!proc_is_kindled_daemon(std::process::id()));
        assert!(!proc_is_kindled_daemon(u32::MAX));
    }

    #[test]
    fn stop_with_no_daemon_reports_not_running() {
        let dir = temp_dir("stop-none");
        let missing = dir.join("none.lock");
        let step = Duration::from_millis(5);
        assert!(matches!(
            stop_daemon(&[missing], &|_| true, Duration::from_secs(1), step),
            Ok(Stopped::NotRunning(_))
        ));
        // A stale file nobody holds: also "not running", nothing signalled.
        let stale = dir.join("stale.lock");
        fs::write(&stale, format!("{}\n", std::process::id())).unwrap();
        assert!(matches!(
            stop_daemon(&[stale], &|_| true, Duration::from_secs(1), step),
            Ok(Stopped::NotRunning(_))
        ));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stop_refuses_to_signal_itself() {
        let dir = temp_dir("stop-self");
        let paths = vec![dir.join("kindled-daemon.lock")];
        let _held = acquire_daemon(&paths);
        let error = stop_daemon(&paths, &|_| true, Duration::from_secs(1), Duration::from_millis(5)).unwrap_err();
        assert!(error.contains("myself"), "{error}");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Runs only as the child of `stop_terminates_a_child_holding_the_daemon_lock`
    /// (the parent sets the variable); a no-op in a normal test run. It plays
    /// the daemon: takes the singleton, installs the signal handler and
    /// leaves when told to stop.
    #[test]
    fn child_daemon_helper() {
        let Some(path) = std::env::var_os("KINDLED_TEST_DAEMON_LOCK") else {
            return;
        };
        let held = acquire_daemon(&[PathBuf::from(path)]);
        assert!(matches!(held, DaemonLock::Held(_)));
        crate::signals::install();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !crate::signals::stopping() && Instant::now() < deadline {
            crate::signals::sleep(Duration::from_millis(50));
        }
        assert!(crate::signals::stopping(), "never told to stop");
    }

    #[test]
    fn stop_terminates_a_child_holding_the_daemon_lock() {
        let dir = temp_dir("stop-child");
        let path = dir.join("kindled-daemon.lock");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lock::tests::child_daemon_helper", "--test-threads=1"])
            .env("KINDLED_TEST_DAEMON_LOCK", &path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let child_pid = child.id();

        // Wait until the child has taken the lock and written its pid.
        let ready = (0..1000).any(|_| {
            let up = fs::read_to_string(&path).is_ok_and(|text| text.trim() == child_pid.to_string());
            if !up {
                std::thread::sleep(Duration::from_millis(10));
            }
            up
        });
        assert!(ready, "the child never took the daemon lock");

        // Not recognised as a kindled daemon: nothing is signalled.
        let step = Duration::from_millis(10);
        let refused = stop_daemon(std::slice::from_ref(&path), &|_| false, Duration::from_secs(1), step);
        assert!(refused.unwrap_err().contains("not a kindled daemon"));
        assert!(child.try_wait().unwrap().is_none(), "the child must still be running");

        // Recognised: SIGTERM, and the stop returns once the lock is gone.
        let stopped = stop_daemon(
            std::slice::from_ref(&path),
            &|pid| pid == child_pid,
            Duration::from_secs(20),
            step,
        );
        assert_eq!(stopped, Ok(Stopped::Gone(child_pid)));
        assert!(child.wait().unwrap().success(), "the child must exit cleanly on SIGTERM");

        // And now nothing is running.
        assert!(matches!(
            stop_daemon(&[path], &|_| true, Duration::from_secs(1), step),
            Ok(Stopped::NotRunning(_))
        ));
        fs::remove_dir_all(&dir).unwrap();
    }
}
