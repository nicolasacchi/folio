//! kindled — private-cloud sync for a jailbroken Kindle.
//!
//! One static binary, no runtime. Subcommands map onto KUAL menu entries
//! and cron-ish usage:
//!
//!   kindled init <server-url> <api-token>   write the config file
//!   kindled sync                            one reconciliation pass
//!   kindled daemon                          sync in a loop (POLL_INTERVAL)
//!   kindled list                            print the server manifest
//!   kindled status                          config + local state overview
//!   kindled version                         print version (+ git sha)

mod api;
mod config;
mod device;
mod hardening;
mod lipc;
mod lock;
mod sdr;
mod state;
mod sync;

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use api::Client;
use config::Config;
use state::State;

/// Short git SHA of the tree this binary was built from, baked in by
/// build-kindle.sh (`KINDLED_GIT_SHA=abc1234[-dirty]`). Absent for a plain
/// `cargo build`.
const GIT_SHA: Option<&str> = option_env!("KINDLED_GIT_SHA");

/// `0.2.5`, or `0.2.5+abc1234` when the build recorded a git SHA — what
/// `kindled version` prints and the status report sends, so the binary on
/// the device can be traced back to a commit.
pub fn version() -> String {
    version_string(env!("CARGO_PKG_VERSION"), GIT_SHA)
}

fn version_string(package: &str, git_sha: Option<&str>) -> String {
    match git_sha.map(str::trim).filter(|sha| !sha.is_empty()) {
        Some(sha) => format!("{package}+{sha}"),
        None => package.to_string(),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str).unwrap_or("help");

    let result = match command {
        "init" => cmd_init(&args[1..]),
        "sync" => cmd_sync(),
        "daemon" => cmd_daemon(),
        "list" => cmd_list(),
        "status" => cmd_status(),
        "help" | "--help" | "-h" => {
            print_usage();
            Ok(())
        }
        "version" | "--version" | "-V" => {
            println!("kindled {}", version());
            Ok(())
        }
        other => Err(format!("unknown command: {other}")),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("kindled: {message}");
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    println!(
        "kindled {}\n\
         usage:\n  \
         kindled init <server-url> <api-token>\n  \
         kindled sync\n  \
         kindled daemon\n  \
         kindled list\n  \
         kindled status\n  \
         kindled version",
        version()
    );
}

fn load_config() -> Result<Config, String> {
    Config::load()
        .map_err(|e| format!("cannot read {} ({e}); run kindled init", Config::path().display()))
}

fn cmd_init(args: &[String]) -> Result<(), String> {
    let [server_url, api_token] = args else {
        return Err("usage: kindled init <server-url> <api-token>".into());
    };
    let path = Config::write_initial(server_url, api_token).map_err(|e| e.to_string())?;
    println!("wrote {}", path.display());

    let config = Config::load().map_err(|e| e.to_string())?;
    Client::new(&config)
        .healthz()
        .map_err(|e| format!("server unreachable: {e}"))?;
    println!("server ok: {}", config.server_url);
    Ok(())
}

fn cmd_sync() -> Result<(), String> {
    let config = load_config()?;
    let report = sync::run(&config).map_err(|e| e.to_string())?;
    if report.skipped_locked {
        println!("another sync is running; nothing done");
        return Ok(());
    }
    println!(
        "sync done: {} downloaded, {} removed, {} states pushed, {} states applied, {} errors{}",
        report.downloaded,
        report.removed,
        report.pushed_states,
        report.applied_states,
        report.errors.len(),
        if report.clippings_pushed { ", clippings uploaded" } else { "" }
    );
    for error in &report.errors {
        eprintln!("  error: {error}");
    }
    if report.errors.is_empty() {
        Ok(())
    } else {
        Err("sync finished with errors".into())
    }
}

/// Rotate the daemon log once it passes this size.
const LOG_MAX_BYTES: u64 = 1024 * 1024;

/// Keeps `kindled.log` from growing without bound on the userstore: once it
/// exceeds `max_bytes`, its last `max_bytes` are copied to `<log>.1`
/// (replacing the previous one) and the log is truncated IN PLACE with
/// `set_len(0)`. Renaming would not work — the shell that launched the
/// daemon (`>> kindled.log`) keeps its O_APPEND descriptor on the old inode
/// and would go on writing to the renamed file; after an in-place truncate
/// its next append simply lands at offset 0.
///
/// Returns whether it rotated. Callers treat any error as "skip it".
fn rotate_log(log: &Path, max_bytes: u64) -> io::Result<bool> {
    let len = match fs::metadata(log) {
        Ok(meta) if meta.is_file() => meta.len(),
        _ => return Ok(false),
    };
    if len <= max_bytes {
        return Ok(false);
    }

    let mut rotated = log.as_os_str().to_owned();
    rotated.push(".1");
    let keep = (|| -> io::Result<()> {
        let mut source = fs::File::open(log)?;
        source.seek(SeekFrom::Start(len - max_bytes))?;
        let mut target = fs::File::create(&rotated)?;
        io::copy(&mut source.take(max_bytes), &mut target)?;
        target.flush()
    })();

    // Truncate even when the copy failed (a full userstore is the likely
    // reason, and the oversized log is part of the problem).
    fs::OpenOptions::new().write(true).open(log)?.set_len(0)?;
    keep.map(|()| true)
}

fn cmd_daemon() -> Result<(), String> {
    let config = load_config()?;
    match rotate_log(&Config::base_dir().join("kindled.log"), LOG_MAX_BYTES) {
        Ok(true) => eprintln!("log rotated (previous tail kept in kindled.log.1)"),
        Ok(false) => {}
        Err(error) => eprintln!("log rotation incomplete: {error}"),
    }
    eprintln!(
        "kindled {} daemon: polling {} every {}s (fast probe {}s while awake)",
        version(),
        config.server_url,
        config.poll_interval_secs,
        config.fast_poll_secs
    );
    eprintln!("{}", hardening_notice(&config));

    let mut last_version: Option<u64> = None;
    let mut memory = WakeMemory::default();
    let mut consecutive_failures: u32 = 0;
    loop {
        match sync::run(&config) {
            // Another kindled (a manual "Sync now") holds the pass lock: it
            // is doing the work, so this is neither a success to snapshot
            // nor a failure to back off from.
            Ok(report) if report.skipped_locked => {}
            Ok(report) => {
                if report.downloaded + report.removed + report.pushed_states + report.applied_states > 0 {
                    eprintln!(
                        "sync: {} downloaded, {} removed, {} pushed, {} applied",
                        report.downloaded, report.removed, report.pushed_states, report.applied_states
                    );
                }
                for error in &report.errors {
                    eprintln!("sync error: {error}");
                }
                consecutive_failures = 0;
                // Snapshot after a successful pass: "unchanged" now means
                // "a sync would do nothing".
                last_version = Client::new(&config).queue_version().ok();
            }
            // Wifi drops are normal Kindle life; keep polling.
            Err(error) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                eprintln!("sync failed ({consecutive_failures} in a row): {error}");
            }
        }
        wait_for_work(&config, last_version, &mut memory, consecutive_failures);
    }
}

/// The one line the daemon logs at start about the hardening opt-in.
fn hardening_notice(config: &Config) -> String {
    if config.hardening {
        "hardening: ENABLED (HARDENING=1) — the server's reader/experiment policy will be \
         applied to /var/local and iptables"
            .to_string()
    } else {
        "hardening: disabled (default) — nothing outside the userstore is touched; \
         set HARDENING=1 in the config to opt in"
            .to_string()
    }
}

/// Why `wait_for_work` cut the sleep short — purely for the log line, the
/// caller does the same thing either way (sync now).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeReason {
    ServerVersion,
    LocalSidecar,
}

/// What has ALREADY caused an early sync. Without it, anything a pass
/// cannot clear keeps firing on every FAST_POLL tick: a sidecar whose push
/// keeps being rejected stays "newer than the watermark", a queue version
/// stays "different" while passes fail. Each distinct value gets exactly
/// one early sync; after that it waits for the regular POLL_INTERVAL pass
/// like everything else.
#[derive(Debug, Default)]
struct WakeMemory {
    /// Book id -> the sidecar mtime that already triggered.
    sidecars: HashMap<String, u64>,
    /// The queue version that already triggered.
    version: Option<u64>,
}

/// How long to wait after `failures` consecutive failed passes: the plain
/// interval for the first, then doubling, capped at 4x (20 minutes with the
/// default POLL_INTERVAL). Zero failures is the plain interval.
fn backoff_interval(interval: u64, failures: u32) -> u64 {
    let factor = 1u64 << failures.saturating_sub(1).min(2);
    interval.saturating_mul(factor)
}

/// Sleep until the next full sync is due — but while the device is awake,
/// every FAST_POLL seconds both probe the tiny queue-version endpoint AND
/// stat the tracked books' `.sdr` sidecars, cutting the wait short as soon
/// as either the server has something new or the firmware has written a
/// fresh reading position locally (outbound near-realtime: the device's own
/// position updates no longer wait for the full POLL_INTERVAL). ~1 KB per
/// server probe, a handful of `stat`s for the local check, and zero extra
/// wakeups: a suspended Kindle freezes this process, so probes only ever
/// run when the radio/CPU is already up.
///
/// After a failed pass there is no fast path at all: plain sleeps, backed
/// off (see `backoff_interval`), until a pass succeeds again.
fn wait_for_work(
    config: &Config,
    last_version: Option<u64>,
    memory: &mut WakeMemory,
    consecutive_failures: u32,
) {
    let interval = config.poll_interval_secs.max(30);
    if consecutive_failures > 0 {
        thread::sleep(Duration::from_secs(backoff_interval(interval, consecutive_failures)));
        return;
    }
    let tick = config.fast_poll_secs;
    if tick == 0 || tick >= interval {
        thread::sleep(Duration::from_secs(interval));
        return;
    }

    // A snapshot, loaded once per wait. It can go stale: a manual
    // `kindled sync` (KUAL "Sync now") may run a pass and rewrite
    // state.json while the daemon sleeps — the pass lock only keeps two
    // passes from overlapping. Worst case the stale watermarks cause one
    // early sync that finds nothing to do; `memory` stops it repeating.
    let state = State::load(&config.state_file);

    let mut waited = 0;
    while waited < interval {
        thread::sleep(Duration::from_secs(tick));
        waited += tick;
        if !device::awake() {
            continue;
        }

        // Local check first: it's free (no network) and if it already says
        // "sync now" there's no point spending a probe on the server too.
        let reason = if local_wake(&pending_sidecars(&state), memory) {
            Some(WakeReason::LocalSidecar)
        } else {
            Client::new(config)
                .queue_version()
                .ok()
                .filter(|version| version_wake(*version, last_version, memory))
                .map(|_| WakeReason::ServerVersion)
        };

        if let Some(reason) = reason {
            match reason {
                WakeReason::ServerVersion => {
                    eprintln!("fast-poll: server version changed — syncing early")
                }
                WakeReason::LocalSidecar => {
                    eprintln!("fast-poll: local reading state changed — syncing early")
                }
            }
            return;
        }
    }
}

/// Every tracked book whose `.sdr` sidecar has content newer than both
/// watermarks we hold for it (`pushed_sdr_mtime`, `applied_sdr_mtime`) —
/// i.e. the firmware wrote a reading position the last sync pass did not
/// (or could not) push — with that mtime.
fn pending_sidecars(state: &State) -> HashMap<String, u64> {
    state
        .books
        .iter()
        .filter_map(|(id, book)| {
            let sdr_dir = sdr::sdr_dir_for(&book.path);
            sdr::latest_mtime(&sdr_dir)
                .filter(|mtime| *mtime > book.pushed_sdr_mtime.max(book.applied_sdr_mtime))
                .map(|mtime| (id.clone(), mtime))
        })
        .collect()
}

/// Should the pending sidecars cut the wait short? Only when at least one
/// of them is at an mtime that has not triggered an early sync before. On
/// "yes" the whole pending set is remembered, so if the pass that follows
/// cannot push it (server rejects it, book-level error) the same content
/// does not fire again on the next tick. A book left open with the
/// firmware touching the sidecar still gets one early sync per new mtime.
fn local_wake(pending: &HashMap<String, u64>, memory: &mut WakeMemory) -> bool {
    let fresh = pending
        .iter()
        .any(|(id, mtime)| memory.sidecars.get(id) != Some(mtime));
    if fresh {
        memory.sidecars = pending.clone();
    }
    fresh
}

/// Should a probed queue version cut the wait short? Only when it differs
/// from the post-sync snapshot AND has not already triggered once.
fn version_wake(version: u64, last_version: Option<u64>, memory: &mut WakeMemory) -> bool {
    if last_version == Some(version) || memory.version == Some(version) {
        return false;
    }
    memory.version = Some(version);
    true
}

fn cmd_list() -> Result<(), String> {
    let config = load_config()?;
    let manifest = Client::new(&config).manifest().map_err(|e| e.to_string())?;
    for item in &manifest.items {
        let author = item.author.as_deref().unwrap_or("-");
        println!(
            "{}  {} — {} [{}] {} bytes",
            item.id, item.title, author, item.format, item.size
        );
    }
    println!("{} items", manifest.items.len());
    Ok(())
}

fn cmd_status() -> Result<(), String> {
    let config = load_config()?;
    println!("server:        {}", config.server_url);
    println!("documents:     {}", config.document_dir.display());
    println!("poll:          {}s", config.poll_interval_secs);
    println!("auto-download: {}", config.auto_download);
    println!("hardening:     {}", if config.hardening { "ENABLED" } else { "disabled" });
    println!("version:       {}", version());

    let info = device::collect(&config.document_dir);
    if let (Some(free), Some(total)) = (info.free_bytes, info.total_bytes) {
        println!(
            "storage:       {:.1} GB free of {:.1} GB",
            free as f64 / 1e9,
            total as f64 / 1e9
        );
    }
    if let Some(battery) = info.battery_percent {
        println!("battery:       {battery}%");
    }
    if let Some(firmware) = &info.firmware_version {
        println!("firmware:      {firmware}");
    }

    let state = State::load(&config.state_file);
    println!("tracked books: {}", state.books.len());
    for (id, book) in &state.books {
        let exists = if book.path.exists() { "ok" } else { "MISSING" };
        println!("  {id}  {}  [{exists}]", book.path.display());
    }

    match Client::new(&config).healthz() {
        Ok(()) => println!("server health: ok"),
        Err(error) => println!("server health: unreachable ({error})"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use state::BookState;
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kindled-main-{tag}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tracked(root: &Path, pushed: u64, applied: u64) -> (State, u64) {
        let book_path = root.join("Book.azw3");
        let sdr_dir = sdr::sdr_dir_for(&book_path);
        fs::create_dir_all(&sdr_dir).unwrap();
        fs::write(sdr_dir.join("Book.mbp1"), b"progress").unwrap();
        let mtime = sdr::latest_mtime(&sdr_dir).unwrap();

        let mut state = State::default();
        state.books.insert(
            "id".into(),
            BookState {
                path: book_path,
                pushed_sdr_mtime: pushed,
                applied_sdr_mtime: applied,
                ..Default::default()
            },
        );
        (state, mtime)
    }

    #[test]
    fn nothing_pending_with_no_tracked_books() {
        assert!(pending_sidecars(&State::default()).is_empty());
        assert!(!local_wake(&HashMap::new(), &mut WakeMemory::default()));
    }

    #[test]
    fn sidecar_pending_when_it_outpaces_watermarks() {
        let root = temp_dir("outpaces");
        let (state, mtime) = tracked(&root, 0, 0);
        assert_eq!(pending_sidecars(&state).get("id"), Some(&mtime));
        fs::remove_dir_all(&root).unwrap();
    }

    /// Mirrors the invariant `sync_reading_state` relies on: once a push
    /// advances `pushed_sdr_mtime` to the sidecar's current mtime, the same
    /// content no longer looks "changed" — no self-retrigger.
    #[test]
    fn sidecar_not_pending_once_watermark_catches_up() {
        let root = temp_dir("caught-up");
        let (mut state, mtime) = tracked(&root, 0, 0);
        state.books.get_mut("id").unwrap().pushed_sdr_mtime = mtime;
        assert!(pending_sidecars(&state).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sidecar_not_pending_when_only_applied_watermark_covers_it() {
        // A bundle we just restored from the server: applied_sdr_mtime is
        // set, pushed_sdr_mtime is not. Must not look like a local change.
        let root = temp_dir("applied-only");
        let (mut state, mtime) = tracked(&root, 0, 0);
        state.books.get_mut("id").unwrap().applied_sdr_mtime = mtime;
        assert!(pending_sidecars(&state).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    /// The fast-poll storm: a sidecar the pass cannot push stays newer than
    /// its watermark forever. It must wake the daemon once, not every tick.
    #[test]
    fn same_sidecar_mtime_triggers_only_one_early_sync() {
        let root = temp_dir("storm");
        let (state, mtime) = tracked(&root, 0, 0);
        let mut memory = WakeMemory::default();

        assert!(local_wake(&pending_sidecars(&state), &mut memory));
        // The pass failed to push: watermarks unchanged, same mtime.
        for _ in 0..5 {
            assert!(!local_wake(&pending_sidecars(&state), &mut memory));
        }

        // The firmware writes a newer position: one more early sync.
        let mut newer = pending_sidecars(&state);
        newer.insert("id".into(), mtime + 10);
        assert!(local_wake(&newer, &mut memory));
        assert!(!local_wake(&newer, &mut memory));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_second_book_changing_wakes_even_while_the_first_is_stuck() {
        let mut memory = WakeMemory::default();
        let mut pending = HashMap::from([("stuck".to_string(), 5u64)]);
        assert!(local_wake(&pending, &mut memory));
        assert!(!local_wake(&pending, &mut memory));

        pending.insert("other".to_string(), 7);
        assert!(local_wake(&pending, &mut memory));
        // Both remembered now; neither re-triggers.
        assert!(!local_wake(&pending, &mut memory));
    }

    #[test]
    fn version_wakes_once_per_distinct_value() {
        let mut memory = WakeMemory::default();
        // Unchanged since the last successful pass: never wakes.
        assert!(!version_wake(4, Some(4), &mut memory));

        // Moved: wakes once, then not again for the same value — even if
        // the pass it triggered could not take a new snapshot.
        assert!(version_wake(5, Some(4), &mut memory));
        assert!(!version_wake(5, Some(4), &mut memory));
        assert!(version_wake(6, Some(4), &mut memory));

        // No snapshot at all (first pass has not succeeded yet).
        let mut memory = WakeMemory::default();
        assert!(version_wake(9, None, &mut memory));
        assert!(!version_wake(9, None, &mut memory));
    }

    #[test]
    fn backoff_grows_with_failures_and_is_capped() {
        assert_eq!(backoff_interval(300, 0), 300);
        assert_eq!(backoff_interval(300, 1), 300);
        assert_eq!(backoff_interval(300, 2), 600);
        assert_eq!(backoff_interval(300, 3), 1200);
        assert_eq!(backoff_interval(300, 4), 1200);
        assert_eq!(backoff_interval(300, u32::MAX), 1200);
        assert_eq!(backoff_interval(u64::MAX, 3), u64::MAX); // no overflow
    }

    #[test]
    fn version_string_appends_the_git_sha_when_present() {
        assert_eq!(version_string("0.2.5", None), "0.2.5");
        assert_eq!(version_string("0.2.5", Some("")), "0.2.5");
        assert_eq!(version_string("0.2.5", Some("abc1234")), "0.2.5+abc1234");
        assert_eq!(version_string("0.2.5", Some("abc1234-dirty\n")), "0.2.5+abc1234-dirty");
        assert!(version().starts_with(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn hardening_notice_states_the_mode() {
        let dir = temp_dir("notice");
        let path = dir.join("config");
        fs::write(&path, "SERVER_URL=http://h:1\n").unwrap();
        let off = Config::load_from(&path).unwrap();
        assert!(hardening_notice(&off).contains("disabled"));

        fs::write(&path, "SERVER_URL=http://h:1\nHARDENING=1\n").unwrap();
        let on = Config::load_from(&path).unwrap();
        assert!(hardening_notice(&on).contains("ENABLED"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rotate_log_leaves_a_small_log_alone() {
        let dir = temp_dir("rotate-small");
        let log = dir.join("kindled.log");
        fs::write(&log, b"0123456789").unwrap();

        assert!(!rotate_log(&log, 10).unwrap()); // exactly at the limit
        assert_eq!(fs::read(&log).unwrap(), b"0123456789");
        assert!(!dir.join("kindled.log.1").exists());
        // Missing log: nothing to do, not an error.
        assert!(!rotate_log(&dir.join("absent.log"), 10).unwrap());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rotate_log_keeps_the_tail_and_truncates_in_place() {
        use std::os::unix::fs::MetadataExt;
        let dir = temp_dir("rotate-big");
        let log = dir.join("kindled.log");
        fs::write(&log, b"old-old-old-NEWEST-TAIL").unwrap();
        fs::write(dir.join("kindled.log.1"), b"previous generation, much longer than the tail").unwrap();
        let inode = fs::metadata(&log).unwrap().ino();

        // The launching shell's descriptor: O_APPEND, opened before rotation.
        let mut appender = fs::OpenOptions::new().append(true).open(&log).unwrap();

        assert!(rotate_log(&log, 11).unwrap());
        assert_eq!(fs::read(dir.join("kindled.log.1")).unwrap(), b"NEWEST-TAIL");
        assert_eq!(fs::metadata(&log).unwrap().len(), 0);
        // Same inode: truncated in place, not renamed away.
        assert_eq!(fs::metadata(&log).unwrap().ino(), inode);

        // The pre-existing descriptor keeps working and writes from offset 0.
        appender.write_all(b"after").unwrap();
        assert_eq!(fs::read(&log).unwrap(), b"after");

        fs::remove_dir_all(&dir).unwrap();
    }
}
