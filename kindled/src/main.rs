//! kindled — private-cloud sync for a jailbroken Kindle.
//!
//! One static binary, no runtime. Subcommands map onto KUAL menu entries
//! and cron-ish usage:
//!
//!   kindled init <server-url> <api-token>   write the config file
//!   kindled sync [--dry-run]                one reconciliation pass (or its plan)
//!   kindled daemon                          sync in a loop (POLL_INTERVAL)
//!   kindled stop                            stop the running daemon (SIGTERM, waits)
//!   kindled list                            print the server manifest
//!   kindled status                          config + local state overview
//!   kindled doctor [--online]               read-only pre-flight report
//!   kindled accept-firmware                 re-record the firmware fingerprint
//!   kindled home [status|open|install-launcher|remove-launcher] [n]
//!                                           Folio Home, or link n of FULLSCREEN_LINKS
//!   kindled version                         print version (+ git sha)

#[macro_use]
mod log;
mod api;
mod catalog;
mod catalog_api;
mod catalog_page;
mod config;
mod device;
mod doctor;
mod guard;
#[cfg(feature = "hardening")]
mod hardening;
mod home;
// Without the feature the module still exists, as an inert stub, so the
// call sites need no cfg; it contains no code that touches the device.
#[cfg(not(feature = "hardening"))]
#[path = "hardening_off.rs"]
mod hardening;
mod home_bars;
mod home_cache;
mod home_http;
mod home_page;
mod home_watch;
mod kept;
mod kept_page;
mod krds;
mod lastsync;
mod launcher;
mod lipc;
mod lock;
mod network;
mod outbox;
mod plan;
mod positions;
mod resume;
mod screen;
mod sdr;
mod signals;
mod state;
mod swap;
mod sync;
mod vocabulary;

use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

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
    if command == "stop" {
        return cmd_stop();
    }

    let result = match command {
        "init" => cmd_init(&args[1..]),
        "sync" => cmd_sync(&args[1..]),
        "daemon" => cmd_daemon(),
        "list" => cmd_list(),
        "status" => cmd_status(),
        "doctor" => cmd_doctor(&args[1..]),
        "accept-firmware" => cmd_accept_firmware(),
        "home" => cmd_home(&args[1..]),
        // Started by the daemon only, so the usage text does not list it.
        "screen-guard" => cmd_screen_guard(),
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
            logln!("kindled: {message}");
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    println!(
        "kindled {}\n\
         usage:\n  \
         kindled init <server-url> <api-token>\n  \
         kindled sync [--dry-run]\n  \
         kindled daemon\n  \
         kindled stop\n  \
         kindled list\n  \
         kindled status\n  \
         kindled doctor [--online]\n  \
         kindled accept-firmware\n  \
         kindled home [status|open|install-launcher|remove-launcher] [n]\n  \
         kindled version",
        version()
    );
}

/// Loads the config without touching the file (read-only commands).
fn load_config() -> Result<Config, String> {
    Config::load()
        .map_err(|e| format!("cannot use {} ({e}); run kindled init", Config::path().display()))
}

/// The two things a command that acts on the device does before its pass:
/// the config permission fix-up (it holds the API token) and the log
/// rotation. Both write to the userstore, so both come AFTER the config was
/// loaded and validated, the userstore guard passed and no PAUSE file
/// exists — a paused or unmounted device is left exactly as it is.
/// `status`, `doctor`, `list` and the dry-run never call this.
fn housekeeping(config: &Config) {
    if guard::userstore_check(config).is_err() || guard::locally_paused(config) {
        return;
    }
    // Once per process: a filesystem that cannot hold 0600 would otherwise
    // get a chmod attempt and a log line on every pass.
    static TIGHTENED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    config::tighten_permissions_once(&TIGHTENED, &config.config_path);
    rotate_daemon_log(config);
}

fn cmd_init(args: &[String]) -> Result<(), String> {
    let [server_url, api_token] = args else {
        return Err("usage: kindled init <server-url> <api-token>".into());
    };
    // `/mnt/us` exists as an empty mount point even when the userstore is
    // not mounted; writing the config (with the API token) there would put
    // it on the root filesystem. The nearest existing ancestor of the base
    // directory must sit on another device than `/`.
    let base = Config::base_dir();
    let anchor = guard::nearest_existing(&base)
        .ok_or_else(|| format!("{} has no existing ancestor", base.display()))?;
    let root_dev = guard::device_of(Path::new("/")).map_err(|e| format!("cannot stat /: {e}"))?;
    let anchor_dev = guard::device_of(&anchor).map_err(|e| format!("cannot stat {}: {e}", anchor.display()))?;
    if anchor_dev == root_dev {
        return Err(format!(
            "{} is on the root filesystem: the userstore does not look mounted; nothing written",
            anchor.display()
        ));
    }
    let path = Config::write_initial(server_url, api_token).map_err(|e| e.to_string())?;
    println!("wrote {}", path.display());

    config::tighten_permissions(&path);
    let config = Config::load().map_err(|e| e.to_string())?;
    Client::new(&config)
        .healthz()
        .map_err(|e| format!("server unreachable: {e}"))?;
    println!("server ok: {}", config.server_url);
    Ok(())
}

fn cmd_sync(args: &[String]) -> Result<(), String> {
    match args {
        [] => {}
        [flag] if flag == "--dry-run" => return plan::run(&load_config()?),
        _ => return Err("usage: kindled sync [--dry-run]".into()),
    }
    let config = load_config()?;
    signals::install();
    housekeeping(&config);
    let report = sync::run(&config).map_err(|e| e.to_string())?;
    if report.interrupted {
        println!("stopped on request; state saved");
        return Ok(());
    }
    if report.skipped_locked {
        println!("another sync is running; nothing done");
        return Ok(());
    }
    if report.halted {
        println!("stopped: the PAUSE file appeared or the userstore went away; state saved");
        return Ok(());
    }
    if report.skipped_guard {
        println!("userstore guard failed (see log); nothing done");
        return Err("userstore guard failed".into());
    }
    if report.paused_locally {
        println!("paused ({} exists); nothing done", guard::pause_file(&config).display());
        return Ok(());
    }
    if report.paused {
        println!("paused by the server; only the status report was sent");
    }
    println!(
        "sync done: {} downloaded, {} removed, {} states pushed, {} states applied, {} errors, {} skipped{}",
        report.downloaded,
        report.removed,
        report.pushed_states,
        report.applied_states,
        report.errors.len(),
        report.skipped.len(),
        if report.clippings_pushed { ", clippings uploaded" } else { "" }
    );
    for (id, reason) in &report.skipped {
        println!("  skipped {id}: {}", reason.as_str());
    }
    for error in &report.errors {
        logln!("  error: {error}");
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
        let mut target = state::create_nofollow(Path::new(&rotated))?;
        io::copy(&mut source.take(max_bytes), &mut target)?;
        target.flush()
    })();

    // Truncate even when the copy failed (a full userstore is the likely
    // reason, and the oversized log is part of the problem).
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(log)?
            .set_len(0)?;
    }
    keep.map(|()| true)
}

/// Rotates `kindled.log` when it is over the cap. Cheap (one stat), so the
/// daemon calls it on every loop iteration and `kindled sync` before it
/// writes anything.
fn rotate_daemon_log(config: &Config) {
    match rotate_log(&config.base_dir.join("kindled.log"), LOG_MAX_BYTES) {
        Ok(true) => logln!("log rotated (previous tail kept in kindled.log.1)"),
        Ok(false) => {}
        Err(error) => logln!("log rotation incomplete: {error}"),
    }
}

/// `kindled stop`. Exit status: 0 stopped, 3 no daemon holds the lock (the
/// KUAL script then falls back to its pidfile), 2 could not stop it.
fn cmd_stop() -> ExitCode {
    let outcome = lock::stop_daemon(
        &lock::daemon_paths(),
        &lock::proc_is_kindled_daemon,
        Duration::from_secs(30),
        Duration::from_millis(100),
    );
    match outcome {
        Ok(lock::Stopped::Gone(pid)) => {
            println!("daemon (pid {pid}) stopped");
            ExitCode::SUCCESS
        }
        Ok(lock::Stopped::NotRunning(why)) => {
            println!("no daemon is running ({why})");
            ExitCode::from(3)
        }
        Err(message) => {
            println!("could not stop the daemon: {message}");
            ExitCode::from(2)
        }
    }
}

fn cmd_daemon() -> Result<(), String> {
    // One daemon per device, for its whole life; the lock goes when the
    // process does, however it ends.
    let _daemon_lock: std::fs::File = match lock::acquire_daemon(&lock::daemon_paths()) {
        lock::DaemonLock::Held(file) => file,
        lock::DaemonLock::Busy(pid) => {
            return Err(match pid {
                Some(pid) => format!("another kindled daemon is already running (pid {pid}); exiting"),
                None => "another kindled daemon is already running; exiting".to_string(),
            })
        }
        // Fail closed: two daemons would interleave deletes and state writes.
        lock::DaemonLock::Unavailable => {
            return Err("no daemon lock file could be opened or locked (/var/run, /tmp); \
                        not starting without the singleton lock"
                .into());
        }
    };
    signals::install();
    let config = load_config()?;
    logln!(
        "kindled {} daemon: polling {} every {}s; fast poll: {}",
        version(),
        config.server_url,
        config.poll_interval_secs,
        fast_poll_text(&config)
    );
    for line in startup_notice(&config) {
        logln!("{line}");
    }
    for line in &config.home_rejected {
        logln!("config: {line}");
    }
    // Reader positions: a swap that a crash cut short is finished or undone
    // before Folio Home can open a book and before the first pass packs a
    // sidecar. Whatever the switch says now: the swap was started. Not on a
    // paused device or without the userstore, and not for a book that may
    // be open in the reader (appmgrd says which app is in front; right
    // after boot it may not answer yet): the first pass step on such a book
    // then does it.
    let standing_still =
        || guard::locally_paused(&config) || guard::userstore_check(&config).is_err();
    if !standing_still() {
        let foreground = |bound| lipc::active_app_within(&config, bound);
        positions::recover_all(&config, &lock::sdr_paths(), &standing_still, &foreground);
    }
    home::prepare_screen(&config);
    let home = home::start(&config);
    network::listen(&config);

    let mut last_version: Option<u64> = None;
    let mut memory = WakeMemory::default();
    let mut consecutive_failures: u32 = 0;
    while !signals::stopping() {
        log::flush_repeats();
        housekeeping(&config);
        if let Some(home) = &home {
            home.keep_runtime();
        }
        if guard::locally_paused(&config) {
            home::disarm_watch("paused");
        }
        // The pass about to run satisfies any "Sync now" made during the wait.
        signals::take_wake();
        // Without a network nothing is tried, so nothing fails either. The
        // pass runs as soon as the network is back.
        if no_network(&config) {
            // No pass, but a replacement that was cut short is put right all
            // the same: it needs nobody.
            if !standing_still() {
                let foreground = |bound| lipc::active_app_within(&config, bound);
                let (pass, sdr) = (lock::default_paths(), lock::sdr_paths());
                sync::places::recover_now(&config, &pass, &sdr, &standing_still, &foreground);
            }
            if !memory.owed {
                logln!("network: there is none; the next sync runs when it is back");
            }
            memory.left_out();
            wait_for_work(&config, home.as_ref(), last_version, &mut memory, consecutive_failures, false);
            continue;
        }
        // True when the pass ended without contacting the server (lock
        // busy, userstore guard, local PAUSE): no probes either.
        let mut quiet = false;
        home::pass_started();
        let outcome = sync::run(&config);
        if outcome.is_err() {
            network::forget();
            if no_network(&config) {
                logln!("network: it went away during the sync; the next one runs when it is back");
                home::pass_broken_off();
                memory.left_out();
                wait_for_work(&config, home.as_ref(), last_version, &mut memory, consecutive_failures, false);
                continue;
            }
        }
        home::pass_finished(&outcome);
        match outcome {
            // Another kindled (a manual "Sync now") holds the pass lock: it
            // is doing the work, so this is neither a success to snapshot
            // nor a failure to back off from. The same goes for the
            // userstore guard and the local PAUSE file: not failures.
            Ok(report)
                if report.skipped_locked
                    || report.skipped_guard
                    || report.paused_locally
                    || report.halted =>
            {
                quiet = true;
            }
            Ok(report) if report.interrupted => break,
            Ok(report) => {
                if report.downloaded + report.removed + report.pushed_states + report.applied_states > 0 {
                    logln!(
                        "sync: {} downloaded, {} removed, {} pushed, {} applied",
                        report.downloaded, report.removed, report.pushed_states, report.applied_states
                    );
                }
                for error in &report.errors {
                    logln!("sync error: {error}");
                }
                consecutive_failures = 0;
                memory.pass_done(
                    report.downloaded + report.removed + report.pushed_states + report.applied_states
                        + report.adopted
                        > 0,
                    pass_left_work(&report),
                );
                // A server-paused or frozen device is standing still: no
                // fast poll, so no lipc-get-prop every FAST_POLL seconds.
                quiet = report.paused || report.frozen;
                // Snapshot after a successful pass: "unchanged" now means
                // "a sync would do nothing".
                last_version = Client::new(&config).queue_version().ok();
                if !quiet && network::enabled(&config) {
                    send_kept(&config, home.as_ref(), true);
                }
            }
            // Wifi drops are normal Kindle life; keep polling.
            Err(error) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                memory.pass_done(true, true);
                logln!("sync failed ({consecutive_failures} in a row): {error}");
            }
        }
        if signals::stopping() {
            break;
        }
        wait_for_work(&config, home.as_ref(), last_version, &mut memory, consecutive_failures, quiet);
    }
    if let Some(home) = home {
        home.shutdown();
    }
    logln!("daemon: stop requested; state is saved, exiting");
    Ok(())
}

/// No pass now, because the Kindle has no network. On a device that stands
/// still (paused, or a firmware that is not accepted) the Kindle is not asked:
/// the pass finds that out by itself.
fn no_network(config: &Config) -> bool {
    network::enabled(config)
        && home::lipc_gate(config).is_ok()
        && network::look(config) != network::Network::Online
}

/// What was done without a network and has not been sent yet: the books sent
/// from the catalog (only when `folio` answers), then kb's pages. Not from a
/// device that stands still, whoever may have stopped it: it sends its status
/// report and nothing else.
fn send_kept(config: &Config, home: Option<&home::Home>, folio: bool) {
    if home::lipc_gate(config).is_err() {
        return;
    }
    if let Some(home) = home.filter(|_| folio) {
        home.send_kept_books();
    }
    kept::pass(config);
}

/// Did the pass leave work that a later regular pass could finish without
/// any server change: an item error (a cut download keeps its partial for
/// the next pass), or a deferral that clears by itself (the book is closed,
/// space is freed, the clock is fixed)? Such a pass is followed by a
/// POLL_INTERVAL pass, never by the long FULL_PASS_INTERVAL safety net.
fn pass_left_work(report: &sync::SyncReport) -> bool {
    !report.errors.is_empty()
        || report
            .skipped
            .iter()
            .any(|(_, reason)| matches!(reason, sync::Skip::BookInUse | sync::Skip::LowSpace | sync::Skip::ClockSkew))
}

/// One line describing the awake-time polling, for `status` and the log.
fn fast_poll_text(config: &Config) -> String {
    if config.fast_poll_secs == 0 {
        "off (FAST_POLL=0)".to_string()
    } else if !config.lipc {
        format!("inactive: FAST_POLL={}s needs LIPC=1 (plain POLL_INTERVAL passes)", config.fast_poll_secs)
    } else {
        format!(
            "local check every {}s; server probe every {}s doubling to {}s while quiet; \
             safety-net full pass every {}s",
            config.fast_poll_secs,
            config.fast_poll_secs,
            if config.probe_max_secs == 0 { config.fast_poll_secs } else { config.probe_max_secs },
            Schedule::new(config).full_pass
        )
    }
}

/// What the daemon logs at start about everything that reaches beyond its
/// own directory. Honest by construction: it lists lipc and the hardening
/// state instead of claiming "nothing outside the userstore is touched".
fn startup_notice(config: &Config) -> Vec<String> {
    let hardening = match (config.hardening, hardening::COMPILED) {
        (true, true) => "hardening: ENABLED (HARDENING=1) — the server's reader/experiment policy \
             will be applied to /var/local and iptables on a verified firmware"
            .to_string(),
        (true, false) => "hardening: HARDENING=1 is IGNORED — this build has no hardening code".to_string(),
        (false, true) => {
            "hardening: disabled (default); compiled in — set HARDENING=1 to opt in".to_string()
        }
        (false, false) => "hardening: not compiled into this binary".to_string(),
    };
    let lipc = if config.lipc {
        "lipc: ENABLED (LIPC=1) — lipc-set-prop (library rescan) and lipc-get-prop (awake, \
         battery) will be run"
    } else {
        "lipc: disabled (LIPC=0) — no lipc process is ever spawned; no fast poll, battery from /sys"
    };
    let first = format!(
        "outside the userstore the daemon only reads (/etc, /proc, /sys) and keeps its lock \
         files on tmpfs (/var/run or /tmp){}",
        if config.home {
            "; with HOME=1 it also listens on 127.0.0.1 and keeps one runtime file on tmpfs"
        } else {
            ""
        }
    );
    let home_line = match (config.home, config.lipc) {
        (false, _) => "home: disabled (HOME=0) — no socket is opened, nothing is cached".to_string(),
        (true, true) => format!(
            "home: ENABLED (HOME=1) — http://kindle:{}/ on loopback only; opens books and the browser \
             through lipc-set-prop; auto-return {}",
            config.home_port,
            if config.home_return {
                "on: lipc-wait-event runs while a book opened from Folio Home is being read"
            } else {
                "off (HOME_RETURN=0)"
            }
        ),
        (true, false) => "home: ENABLED (HOME=1) read-only — LIPC=0: books cannot be opened and the \
             launcher cannot open the browser"
            .to_string(),
    };
    let positions_line = match (config.positions, config.home && config.lipc) {
        (false, _) => "positions: disabled (POSITIONS=0) — one sidecar per book, nothing is moved"
            .to_string(),
        (true, true) => format!(
            "positions: ENABLED (POSITIONS=1) — with two or more readers, a book opened from \
             Folio Home gets its reader's own sidecar; the others are put aside under {}",
            positions::root(config).display()
        ),
        (true, false) => {
            "positions: POSITIONS=1 is inactive — it needs HOME=1 and LIPC=1".to_string()
        }
    };
    let mut lines = vec![first, lipc.to_string(), hardening, home_line, positions_line];
    // Said only when switched on.
    if config.resume {
        lines.push(if config.positions && config.home && config.lipc {
            "resume: ENABLED (RESUME=1) — with two or more readers, a book opens where its reader \
             left it on the website: the page in the reader's own position file is changed right \
             before; a book delivered again gets its page and highlights back"
                .to_string()
        } else {
            "resume: RESUME=1 — a book delivered again gets its page and highlights back; the \
             website's page needs POSITIONS=1, HOME=1 and LIPC=1"
                .to_string()
        });
    }
    if config.fullscreen {
        lines.push(match home::full_screen_needs(config) {
            None => format!(
                "fullscreen: ENABLED (FULLSCREEN=1) — Folio's pages fill the screen: the title of \
                 the browser's window is rewritten through {}, and written back whenever Folio is \
                 left and when the daemon ends; one lipc-wait-event runs as long as the daemon, \
                 to see which app is in front",
                config.x_socket.display()
            ),
            Some(missing) => format!("fullscreen: FULLSCREEN=1 is inactive — it needs {missing}"),
        });
    }
    if config.offline {
        lines.push(match home::full_screen_needs(config) {
            None => "offline: ENABLED (OFFLINE=1) — without a network nothing is tried, and what is done \
                     meanwhile is kept and sent later; one lipc-wait-event runs as long as the daemon, \
                     to see when Wi-Fi changes; in airplane mode the Kindle's question over the browser \
                     is answered"
                .to_string(),
            Some(missing) => format!("offline: OFFLINE=1 is inactive — it needs {missing}"),
        });
    }
    lines.push(
        format!(
            "features: AUTO_DOWNLOAD={} SDR_PUSH={} SDR_APPLY={} REMOVALS={} THUMBNAILS={} \
             CLIPPINGS={} MIN_FREE_MB={} HOME={} HOME_RETURN={} POSITIONS={}{}{}{}{}{}",
            u8::from(config.auto_download),
            u8::from(config.sdr_push),
            u8::from(config.sdr_apply),
            u8::from(config.removals),
            u8::from(config.thumbnails),
            u8::from(config.clippings),
            config.min_free_mb,
            u8::from(config.home),
            u8::from(config.home_return),
            u8::from(config.positions),
            if config.resume { " RESUME=1" } else { "" },
            if config.fullscreen { " FULLSCREEN=1" } else { "" },
            if config.offline { " OFFLINE=1" } else { "" },
            if config.keep_places { " KEEP_PLACES=1" } else { "" },
            if config.vocabulary { " VOCABULARY=1" } else { "" }
        ),
    );
    lines
}

/// Why `wait_for_work` cut the sleep short — purely for the log line, the
/// caller does the same thing either way (sync now).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeReason {
    ServerVersion,
    LocalSidecar,
    /// After a failed pass: the server answers a probe again.
    ServerReachable,
    /// "Sync now" on Folio Home.
    HomeRequest,
    /// The Kindle has a network again.
    NetworkBack,
}

/// What has ALREADY caused an early sync. Without it, anything a pass
/// cannot clear keeps firing on every FAST_POLL tick: a sidecar whose push
/// keeps being rejected stays "newer than the watermark", a queue version
/// stays "different" while passes fail. Each distinct value gets exactly
/// one early sync; after that it waits for the next full pass like everything
/// else (POLL_INTERVAL while anything is pending or unfinished).
#[derive(Debug, Default)]
struct WakeMemory {
    /// Book id -> the sidecar mtime that already triggered.
    sidecars: HashMap<String, u64>,
    /// The queue version that already triggered.
    version: Option<u64>,
    /// Current gap between server probes; 0 = not started (use FAST_POLL).
    /// Doubles on every quiet probe up to PROBE_MAX, back to FAST_POLL after
    /// any activity.
    probe_gap: u64,
    /// Seconds since the last server probe (a pass's own end-of-pass version
    /// snapshot counts as one).
    since_probe: u64,
    /// The last pass was not clean and idle (it did work, had errors or
    /// left a self-clearing deferral): the next full pass is due after
    /// POLL_INTERVAL, not FULL_PASS_INTERVAL. This also covers a server
    /// change that landed while the pass ran, which its post-pass
    /// queue-version snapshot cannot show.
    unfinished: bool,
    /// The previous tick saw the device awake. A not-awake -> awake flip
    /// counts as activity: whatever was queued while it slept is probed for
    /// on the first awake tick, not after the gap the evening left behind.
    was_awake: bool,
    /// The Kindle had no network at the last look.
    offline: bool,
    /// A pass was due and left out, because there was no network.
    owed: bool,
}

impl WakeMemory {
    /// A pass just ended and took its own queue-version snapshot. `worked`:
    /// it downloaded, removed, pushed or applied something, so more may be
    /// coming — probe eagerly again. `left_work`: see `pass_left_work`.
    fn pass_done(&mut self, worked: bool, left_work: bool) {
        self.since_probe = 0;
        self.unfinished = worked || left_work;
        self.offline = false;
        self.owed = false;
        if worked {
            self.probe_gap = 0;
        }
    }

    /// The pass that was due did not run, or did not get through, because the
    /// Kindle has no network. That is no failure of anybody's.
    fn left_out(&mut self) {
        self.offline = true;
        self.owed = true;
    }
}

/// The daemon's wait schedule, all in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Schedule {
    /// POLL_INTERVAL (at least 30): the full-pass period whenever the server
    /// probe cannot vouch for "nothing changed".
    interval: u64,
    /// FAST_POLL: the tick of the loop, the local sidecar check and the
    /// first probe gap.
    tick: u64,
    /// FULL_PASS_INTERVAL: the safety-net full pass while probes work. Never
    /// below `interval`; a configured 0 means `interval` (0.3.0 behaviour).
    full_pass: u64,
    /// PROBE_MAX: the probe gap ceiling, at least `tick` (0 = every tick).
    probe_max: u64,
}

impl Schedule {
    fn new(config: &Config) -> Schedule {
        let interval = config.poll_interval_secs.max(30);
        let tick = config.fast_poll_secs;
        Schedule {
            interval,
            tick,
            full_pass: if config.full_pass_secs == 0 { interval } else { config.full_pass_secs.max(interval) },
            probe_max: config.probe_max_secs.max(tick),
        }
    }
}

/// How long to wait after `failures` consecutive failed passes: the plain
/// interval for the first, then doubling, capped at 4x (20 minutes with the
/// default POLL_INTERVAL). Zero failures is the plain interval.
fn backoff_interval(interval: u64, failures: u32) -> u64 {
    let factor = 1u64 << failures.saturating_sub(1).min(2);
    interval.saturating_mul(factor)
}

/// After a failed pass the tick loop may start an early retry once this
/// many seconds have passed: FAST_POLL for the first failure, doubling per
/// further failure, never past the backoff interval itself. A server that
/// answers the cheap probe but fails the real pass is therefore retried ever
/// less eagerly instead of every 30 s.
fn retry_floor(tick: u64, failures: u32, backoff: u64) -> u64 {
    let factor = 1u64 << failures.saturating_sub(1).min(8);
    tick.saturating_mul(factor).min(backoff)
}

/// A pass that has just run is not repeated because Wi-Fi went and came back
/// within this many seconds: the server is only asked for news.
const FLAP_SECS: u64 = 60;

/// What the tick loop looks at; real in the daemon, scripted in tests.
trait Ticker {
    /// Sleeps `secs` (returns early when a stop is requested or the network
    /// has come or gone) and says how long it was.
    fn sleep(&mut self, secs: u64) -> u64;
    fn stopping(&self) -> bool;
    fn awake(&self) -> bool;
    /// The light queue-version probe; `None` when it fails.
    fn probe(&self) -> Option<u64>;
    /// Sidecars newer than the watermarks (a handful of `stat`s).
    fn pending(&self) -> HashMap<String, u64>;
    /// Folio Home asked for a pass ("Sync now").
    fn wake_requested(&self) -> bool {
        false
    }
    /// Does the Kindle have a network? Always, with `OFFLINE=0`.
    fn online(&self) -> bool {
        true
    }
    /// An awake tick with a network: what was kept can go. `folio`: the last
    /// pass reached the server.
    fn send_kept(&self, _folio: bool) {}
    /// A book sent from the Folio catalog is on its way: keep probing at
    /// FAST_POLL instead of backing off.
    fn expecting(&self) -> bool {
        false
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WaitEnd {
    /// The whole wait passed: run the regular pass.
    Elapsed,
    /// Run a pass now.
    Wake(WakeReason),
    Stopped,
}

/// The wait between two passes, in FAST_POLL ticks.
///
/// Normal (no failed pass pending): each tick stats the local sidecars
/// (free) whether or not the device is awake — the minutes between
/// screen-off and suspend are when the last reading position gets written.
/// When awake the server is probed too, but not every tick: the probe gap
/// starts at FAST_POLL, doubles on every quiet probe up to PROBE_MAX and
/// starts over after any activity (a changed sidecar, a changed queue
/// version, a pass that did work — see `WakeMemory::pass_done`).
///
/// A local change is acted on after a successful probe — with the network
/// down a pass would just fail — and the probe for it is sent on that very
/// tick, whatever the gap, so a reading-position push is never delayed by
/// the back-off. A failed probe changes nothing: it is not a failed pass and
/// the same sidecar triggers again on a later tick. A sidecar change seen
/// while the device is NOT awake runs a pass directly (no probe, the radio
/// may still be up for a moment).
///
/// The full pass: every POLL_INTERVAL unless the probes vouch for the
/// interval, i.e. the device is awake and a probe (or the previous pass's own
/// snapshot) succeeded within the last gap — then it is only a safety net
/// every FULL_PASS_INTERVAL. A tick that detects a change runs it at once.
/// Asleep, or the probe failing: POLL_INTERVAL, exactly as in 0.3.0.
///
/// After a failed pass the loop keeps ticking instead of sleeping the
/// whole backoff: when awake it only probes, and the first probe that
/// succeeds ends the wait (subject to `retry_floor`); while not awake a
/// local sidecar change does the same. The backoff interval remains the
/// upper bound.
///
/// Without a network (`OFFLINE=1`) nothing is due and nothing is asked, however
/// long it lasts: only a stop, a request and the network's return end the
/// wait. The return does it at once, awake or not and whatever the backoff,
/// when a pass was left out or has failed meanwhile. After a pass that went well
/// it does so once `FLAP_SECS` are over, so a Wi-Fi that comes and goes costs one
/// small request each time and no pass; and while the Kindle is not awake once
/// POLL_INTERVAL is over, so the short wakes of a night cost no more passes than
/// they do without all this.
fn tick_loop(
    schedule: Schedule,
    failures: u32,
    last_version: Option<u64>,
    memory: &mut WakeMemory,
    env: &mut dyn Ticker,
) -> WaitEnd {
    let Schedule { interval, tick, full_pass, probe_max } = schedule;
    let failing = failures > 0;
    let total = if failing {
        backoff_interval(interval, failures)
    } else if memory.unfinished {
        interval
    } else {
        full_pass
    };
    let floor = if failing { retry_floor(tick, failures, total) } else { 0 };
    // When (in `waited` seconds) a probe last answered. The snapshot the
    // daemon took at the end of the last pass counts as one, at time 0.
    let mut last_ok_probe = last_version.map(|_| 0u64);
    // `waited` stands still without a network; `passed` does not.
    let mut waited = 0;
    let mut passed = 0;
    while waited < total {
        let slept = env.sleep(tick);
        passed += slept;
        if env.stopping() {
            return WaitEnd::Stopped;
        }
        // An explicit request ignores the retry floor and the backoff.
        if env.wake_requested() {
            return WaitEnd::Wake(WakeReason::HomeRequest);
        }
        if !env.online() {
            memory.offline = true;
            continue;
        }
        waited += slept;
        let back = std::mem::take(&mut memory.offline);
        let awake = env.awake();
        if back && (failing || memory.owed || passed >= if awake { FLAP_SECS } else { interval }) {
            return WaitEnd::Wake(WakeReason::NetworkBack);
        }
        let woke = awake && (back || !memory.was_awake);
        memory.was_awake = awake;
        if awake {
            env.send_kept(!failing);
        }
        if failing {
            if waited < floor {
                continue;
            }
            if awake {
                if env.probe().is_some() {
                    return WaitEnd::Wake(WakeReason::ServerReachable);
                }
            } else if local_wake(&env.pending(), memory) {
                return WaitEnd::Wake(WakeReason::LocalSidecar);
            }
            continue;
        }

        // Free (no network) local check first.
        let pending = env.pending();
        let fresh = fresh_sidecars(&pending, memory);
        let mut covered = false;
        if !awake {
            if fresh {
                remember_sidecars(&pending, memory);
                return WaitEnd::Wake(WakeReason::LocalSidecar);
            }
        } else {
            if woke {
                memory.probe_gap = 0;
                memory.since_probe = tick;
            }
            memory.since_probe += slept;
            let gap = memory.probe_gap.clamp(tick, probe_max);
            // A local change probes now whatever the gap: its push must not
            // wait behind the back-off.
            let due = fresh || memory.since_probe >= gap;
            let probed = if due { env.probe() } else { None };
            if due {
                memory.since_probe = 0;
            }
            if probed.is_some() {
                last_ok_probe = Some(waited);
            }
            if fresh {
                if probed.is_some() {
                    remember_sidecars(&pending, memory);
                    memory.probe_gap = 0;
                    return WaitEnd::Wake(WakeReason::LocalSidecar);
                }
                // No network yet: stay in the loop, the sidecar is not spent.
            } else if let Some(version) = probed {
                if version_wake(version, last_version, memory) {
                    memory.probe_gap = 0;
                    return WaitEnd::Wake(WakeReason::ServerVersion);
                }
                // Quiet: probe less often next time, except while a book
                // sent from the catalog is expected.
                memory.probe_gap = if env.expecting() {
                    0
                } else {
                    gap.saturating_mul(2).min(probe_max)
                };
            }
            // Vouched for while the last answer is no older than one gap
            // (plus the tick it takes to notice).
            // Never while a reading position is still waiting to be pushed
            // (a failed push is not fresh any more): that keeps the
            // POLL_INTERVAL pace.
            covered = pending.is_empty()
                && last_ok_probe.is_some_and(|at| waited - at <= gap.saturating_add(tick));
        }
        if waited >= interval && !covered {
            return WaitEnd::Elapsed;
        }
    }
    WaitEnd::Elapsed
}

struct RealTicker<'a> {
    config: &'a Config,
    home: Option<&'a home::Home>,
    state: State,
    /// The network as the loop last saw it.
    online: Cell<bool>,
}

impl Ticker for RealTicker<'_> {
    fn sleep(&mut self, secs: u64) -> u64 {
        let slept = sleep_unless(secs, &mut || {
            let before = self.online.get();
            self.online() != before
        });
        if let Some(home) = self.home {
            home.keep_runtime();
        }
        slept
    }
    fn online(&self) -> bool {
        let online = network::look(self.config) == network::Network::Online;
        self.online.set(online);
        online
    }
    fn send_kept(&self, folio: bool) {
        if network::enabled(self.config) {
            send_kept(self.config, self.home, folio);
        }
    }
    fn wake_requested(&self) -> bool {
        signals::wake_pending()
    }
    fn expecting(&self) -> bool {
        catalog::expecting()
    }
    fn stopping(&self) -> bool {
        signals::stopping()
    }
    fn awake(&self) -> bool {
        device::awake(self.config)
    }
    fn probe(&self) -> Option<u64> {
        Client::new(self.config).queue_version().ok()
    }
    fn pending(&self) -> HashMap<String, u64> {
        pending_sidecars(&self.state)
    }
}

/// Sleeps `secs`, less when a stop or a sync is requested, or when Wi-Fi tells
/// of a change and `changed` finds one. Says how long it was; a line of Wi-Fi's
/// that changes nothing does not shorten the wait.
fn sleep_unless(secs: u64, changed: &mut dyn FnMut() -> bool) -> u64 {
    let wait = Duration::from_secs(secs);
    let began = Instant::now();
    loop {
        signals::sleep_wakeable(wait.saturating_sub(began.elapsed()));
        if !signals::take_nudge() || signals::stopping() || signals::wake_pending() {
            return secs;
        }
        if changed() {
            return began.elapsed().as_secs().min(secs);
        }
        if began.elapsed() >= wait {
            return secs;
        }
    }
}

/// Sleep until the next full sync is due — but while the device is awake,
/// every FAST_POLL seconds stat the tracked books' `.sdr` sidecars and, on an
/// adaptive gap (FAST_POLL after activity, doubling while quiet up to
/// PROBE_MAX), probe the tiny queue-version endpoint, cutting the wait short
/// as soon as either the server has something new or the firmware has
/// written a fresh reading position locally (see `tick_loop` for the exact
/// rules, including the failed-pass case). ~1 KB per server probe, a handful
/// of `stat`s for the local check, and zero extra wakeups: a suspended Kindle
/// freezes this process, so probes only ever run when the radio/CPU is
/// already up.
///
/// Without LIPC (no way to know the device is awake), with FAST_POLL=0, or
/// when the guard/PAUSE/lock made the pass `quiet`, there is no tick loop:
/// one plain sleep, backed off after failed passes.
const HOME_WAKE_LINE: &str = "home: sync requested from Folio Home — syncing now";
const NETWORK_BACK_LINE: &str = "network: the Kindle is online again — syncing now";

fn wait_for_work(
    config: &Config,
    home: Option<&home::Home>,
    last_version: Option<u64>,
    memory: &mut WakeMemory,
    consecutive_failures: u32,
    quiet: bool,
) {
    let schedule = Schedule::new(config);
    let (interval, tick) = (schedule.interval, schedule.tick);
    let plain = if quiet { interval } else { backoff_interval(interval, consecutive_failures) };
    if quiet || !config.lipc || guard::locally_paused(config) || tick == 0 || tick >= interval {
        // The network's return ends this wait too, by the rules of the tick
        // loop, unless the device stands still.
        let began = Instant::now();
        let due = memory.owed || consecutive_failures > 0;
        let mut was_offline = memory.offline;
        let mut back = false;
        let mut returned = || {
            let online = network::look(config) == network::Network::Online;
            back = online && was_offline && !quiet && (due || began.elapsed().as_secs() >= FLAP_SECS);
            was_offline = !online;
            back
        };
        // It may be back already since the pass was left out.
        if !(memory.owed && returned()) {
            sleep_unless(plain, &mut returned);
        }
        memory.offline = was_offline;
        if signals::wake_pending() {
            logln!("{HOME_WAKE_LINE}");
        } else if back {
            logln!("{NETWORK_BACK_LINE}");
        }
        return;
    }

    // A snapshot, loaded once per wait. It can go stale: a manual
    // `kindled sync` (KUAL "Sync now") may run a pass and rewrite
    // state.json while the daemon sleeps — the pass lock only keeps two
    // passes from overlapping. Worst case the stale watermarks cause one
    // early sync that finds nothing to do; `memory` stops it repeating.
    let mut env = RealTicker {
        config,
        home,
        state: State::load(&config.state_file),
        online: Cell::new(!memory.offline),
    };
    match tick_loop(schedule, consecutive_failures, last_version, memory, &mut env) {
        WaitEnd::Wake(WakeReason::ServerVersion) => {
            logln!("fast-poll: server version changed — syncing early")
        }
        WaitEnd::Wake(WakeReason::LocalSidecar) => {
            logln!("fast-poll: local reading state changed — syncing early")
        }
        WaitEnd::Wake(WakeReason::ServerReachable) => {
            logln!("fast-poll: server reachable again after a failed pass — retrying early")
        }
        WaitEnd::Wake(WakeReason::HomeRequest) => logln!("{HOME_WAKE_LINE}"),
        WaitEnd::Wake(WakeReason::NetworkBack) => logln!("{NETWORK_BACK_LINE}"),
        WaitEnd::Elapsed | WaitEnd::Stopped => {}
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
        .filter(|(_, book)| !book.orphan)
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
    let fresh = fresh_sidecars(pending, memory);
    if fresh {
        remember_sidecars(pending, memory);
    }
    fresh
}

/// Is any pending sidecar at an mtime that has not triggered before?
fn fresh_sidecars(pending: &HashMap<String, u64>, memory: &WakeMemory) -> bool {
    pending.iter().any(|(id, mtime)| memory.sidecars.get(id) != Some(mtime))
}

fn remember_sidecars(pending: &HashMap<String, u64>, memory: &mut WakeMemory) {
    memory.sidecars = pending.clone();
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
    println!("fast poll:     {}", fast_poll_text(&config));
    println!("auto-download: {}", config.auto_download);
    println!(
        "hardening:     {}",
        match (config.hardening, hardening::COMPILED) {
            (true, true) => "ENABLED",
            (true, false) => "requested but not compiled in (ignored)",
            (false, _) => "disabled",
        }
    );
    println!("features:      {}", sync::features(&config));
    println!("home:          {}", home::describe(&config).1);
    println!("min free:      {} MB", config.min_free_mb);
    println!(
        "pause file:    {}",
        if guard::locally_paused(&config) { "PRESENT (passes do nothing)" } else { "absent" }
    );
    println!("version:       {}", version());

    // No lipc process on a paused device or one whose firmware changed
    // since it was recorded: those are exactly the states in which the
    // daemon promises to spawn nothing.
    let state = State::load(&config.state_file);
    let observed = device::firmware_version();
    let fingerprint = guard::fingerprint(&config, &state, observed.as_deref());
    let firmware_ok = matches!(
        guard::fingerprint_gate(&fingerprint, observed.as_deref()),
        guard::FirmwareGate::Match
    );
    let info = device::collect(&config, config.lipc && !guard::locally_paused(&config) && firmware_ok);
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

    println!(
        "firmware seal: {}",
        match &fingerprint {
            guard::Fingerprint::Known { value, legacy: false } => value.clone(),
            guard::Fingerprint::Known { value, legacy: true } => {
                format!("{value} (still in state.json; moves to firmware.accepted on the next pass)")
            }
            guard::Fingerprint::Unset => "not recorded yet".to_string(),
            guard::Fingerprint::Lost(message) => format!("LOST: {message}"),
        }
    );
    let orphans = state.books.values().filter(|book| book.orphan).count();
    println!("tracked books: {} ({orphans} orphaned: the server no longer lists them)", state.books.len());
    for (id, book) in &state.books {
        let exists = if book.path.exists() { "ok" } else { "MISSING" };
        let orphan = if book.orphan { " ORPHAN" } else { "" };
        println!("  {id}  {}  [{exists}]{orphan}", book.path.display());
    }
    match fs::read_to_string(lastsync::path(&config)) {
        Ok(text) => print!("last sync:\n{text}"),
        Err(_) => println!("last sync:     no pass has been recorded yet"),
    }

    match Client::new(&config).healthz() {
        Ok(()) => println!("server health: ok"),
        Err(error) => println!("server health: unreachable ({error})"),
    }
    Ok(())
}

const HOME_USAGE: &str = "usage: kindled home [status|open|install-launcher|remove-launcher] [n] \
     (n: the number of a link in FULLSCREEN_LINKS; not with status)";

/// The n of `kindled home <command> n`: a number a `HOME_LINK_n` can have.
/// Whether the config has such a link, and in full screen, is for home.rs to
/// say; `remove-launcher` does not ask, because an icon can outlive its link.
fn link_number(text: &str) -> Result<usize, String> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HOME_USAGE.to_string());
    }
    text.parse::<usize>()
        .ok()
        .filter(|number| (1..=config::MAX_HOME_LINKS).contains(number))
        .ok_or_else(|| {
            format!(
                "there is no link {text}: the config takes HOME_LINK_1 to HOME_LINK_{}",
                config::MAX_HOME_LINKS
            )
        })
}

/// `kindled home [status|open|install-launcher|remove-launcher] [n]`.
fn cmd_home(args: &[String]) -> Result<(), String> {
    let (sub, number) = match args {
        [] => ("status", None),
        [sub] => (sub.as_str(), None),
        [sub, number] if sub != "status" => (sub.as_str(), Some(number)),
        _ => return Err(HOME_USAGE.to_string()),
    };
    if !["status", "open", "install-launcher", "remove-launcher"].contains(&sub) {
        return Err(HOME_USAGE.to_string());
    }
    let link = number.map(|number| link_number(number)).transpose()?;
    let config = load_config()?;
    match sub {
        "status" => {
            for line in home::status_lines(&config) {
                println!("{line}");
            }
        }
        "open" => println!("{}", home::open_home(&config, link)?),
        "install-launcher" => {
            for line in home::install_launcher(&config, link)? {
                println!("{line}");
            }
        }
        "remove-launcher" => println!("{}", home::remove_launcher(link)?),
        _ => return Err(HOME_USAGE.to_string()),
    }
    Ok(())
}

fn cmd_doctor(args: &[String]) -> Result<(), String> {
    let online = match args {
        [] => false,
        [flag] if flag == "--online" => true,
        _ => return Err("usage: kindled doctor [--online]".into()),
    };
    let config = match load_config() {
        Ok(config) => config,
        Err(message) => {
            println!("{:<16} {message}  BLOCK", "config");
            return Err("doctor found blocking problems".into());
        }
    };
    let fetched = online.then(|| Client::new(&config).manifest().map_err(|e| e.to_string()));
    let mut found = doctor::checks(&config, &doctor::Env::real(&config), fetched.as_ref());
    if online && config.catalog && config.home {
        found.extend(doctor::catalog_online(&config, catalog::probe(&config)));
    }
    if online {
        found.extend(doctor::sites_online(&config, &doctor::ask_site));
    }
    if doctor::report(&found) {
        Ok(())
    } else {
        Err("doctor found blocking problems".into())
    }
}

/// `kindled screen-guard`, the child of a daemon with FULLSCREEN=1: it waits
/// for the daemon to end, however it ends, and gives the browser its bars
/// back. It takes no lock and is not a daemon: `kindled stop` and the KUAL
/// menu look for the `daemon` argument.
fn cmd_screen_guard() -> Result<(), String> {
    screen::run_guard(&load_config()?);
    Ok(())
}

/// Re-records the firmware string as the trusted one in
/// `<base>/firmware.accepted`, ending the write-refusal that follows a
/// firmware change (or a lost fingerprint). A deliberate manual step.
fn cmd_accept_firmware() -> Result<(), String> {
    let config = load_config()?;
    guard::userstore_check(&config).map_err(|reason| format!("userstore guard: {reason}"))?;
    config::tighten_permissions(&config.config_path);
    let firmware = device::firmware_version()
        .ok_or("cannot read the firmware string (/etc/prettyversion.txt); nothing recorded")?;
    println!("{}", accept_firmware(&config, &firmware, &lock::default_paths())?);
    Ok(())
}

/// The testable core of `accept-firmware`: records `firmware` as the trusted
/// string while holding the pass lock, drops the legacy copy from state.json
/// and returns the line to print.
fn accept_firmware(config: &Config, firmware: &str, lock_paths: &[std::path::PathBuf]) -> Result<String, String> {
    // Not while a pass is mid-flight: it would overwrite state.json.
    let _lock = match lock::acquire(lock_paths) {
        lock::PassLock::Held(file) => file,
        lock::PassLock::Busy => return Err("a sync is running; try again in a moment".into()),
        lock::PassLock::Unavailable => {
            return Err("no usable lock file (/var/run, /tmp); not touching state.json unlocked".into())
        }
    };
    // What was trusted before: the file, else a legacy value in state.json.
    let legacy = State::read_quiet(&config.state_file);
    let previous = match state::read_firmware_file(&guard::firmware_file(config)) {
        Ok(found) => found.or_else(|| legacy.as_ref().and_then(|state| state.firmware.clone())),
        Err(_) => None,
    };
    state::write_firmware_file(&guard::firmware_file(config), firmware)
        .map_err(|e| format!("cannot write {}: {e}", guard::firmware_file(config).display()))?;
    // The old home of the value goes away so there is one source of truth.
    if let Some(mut state) = legacy.filter(|state| state.firmware.is_some()) {
        state.firmware = None;
        state.save(&config.state_file).map_err(|e| format!("cannot save state: {e}"))?;
    }
    Ok(match previous {
        Some(was) if was == firmware => format!("firmware already recorded: {firmware}"),
        Some(was) => format!("firmware fingerprint {was:?} -> {firmware:?}"),
        None => format!("firmware fingerprint recorded: {firmware}"),
    })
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
    fn startup_notice_is_honest_about_lipc_and_hardening() {
        let dir = temp_dir("notice");
        let path = dir.join("config");
        fs::write(&path, "SERVER_URL=http://h:1\n").unwrap();
        let off = Config::load_from(&path).unwrap();
        let text = startup_notice(&off).join("\n");
        // The old line claimed nothing outside the userstore was touched.
        assert!(!text.contains("nothing outside the userstore is touched"));
        assert!(text.contains("lipc: disabled (LIPC=0)"));
        assert!(text.contains("SDR_APPLY=0"));
        assert!(text.contains("MIN_FREE_MB=200"));
        assert!(text.contains("not compiled") || text.contains("disabled (default)"));

        fs::write(&path, "SERVER_URL=http://h:1\nHARDENING=1\nLIPC=1\n").unwrap();
        let on = Config::load_from(&path).unwrap();
        let text = startup_notice(&on).join("\n");
        assert!(text.contains("lipc: ENABLED (LIPC=1)"));
        if hardening::COMPILED {
            assert!(text.contains("ENABLED (HARDENING=1)"));
        } else {
            assert!(text.contains("IGNORED"));
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn startup_notice_is_honest_about_home() {
        let dir = temp_dir("notice-home");
        let path = dir.join("config");
        let load = |extra: &str| {
            fs::write(&path, format!("SERVER_URL=http://h:1\n{extra}\n")).unwrap();
            Config::load_from(&path).unwrap()
        };
        let off = startup_notice(&load("")).join("\n");
        assert!(
            off.contains("home: disabled (HOME=0) \u{2014} no socket is opened, nothing is cached"),
            "{off}"
        );
        assert!(!off.contains("listens on 127.0.0.1"));
        assert!(off.contains("HOME=0 HOME_RETURN=1"));

        // Reader positions: named at start, with what they need.
        assert!(off.contains("positions: disabled (POSITIONS=0)"), "{off}");
        assert!(off.contains("HOME_RETURN=1 POSITIONS=0"), "{off}");
        let alone = startup_notice(&load("POSITIONS=1\nHOME=1")).join("\n");
        assert!(alone.contains("POSITIONS=1 is inactive \u{2014} it needs HOME=1 and LIPC=1"), "{alone}");
        let on = startup_notice(&load("POSITIONS=1\nHOME=1\nLIPC=1")).join("\n");
        assert!(on.contains("positions: ENABLED (POSITIONS=1)"), "{on}");
        assert!(on.contains("/positions"), "{on}");
        assert!(on.contains("HOME=1 HOME_RETURN=1 POSITIONS=1"), "{on}");

        // The website's page: the same.
        assert!(!off.contains("RESUME") && !off.contains("resume"), "{off}");
        let alone = startup_notice(&load("RESUME=1")).join("\n");
        assert!(alone.contains("the website's page needs POSITIONS=1, HOME=1 and LIPC=1"), "{alone}");
        let on = startup_notice(&load("RESUME=1\nPOSITIONS=1\nHOME=1\nLIPC=1")).join("\n");
        assert!(on.contains("resume: ENABLED (RESUME=1)"), "{on}");
        assert!(on.contains("POSITIONS=1 RESUME=1"), "{on}");
        assert!(!on.contains("KEEP_PLACES"), "{on}");
        assert!(startup_notice(&load("KEEP_PLACES=1")).join("\n").contains(" KEEP_PLACES=1"));
        assert!(!on.contains("VOCABULARY"), "{on}");
        assert!(startup_notice(&load("VOCABULARY=1")).join("\n").contains(" VOCABULARY=1"));

        // Full screen: not a word while it is off, and what it needs or does
        // when it is on.
        assert!(!off.to_lowercase().contains("fullscreen"), "{off}");
        let alone = startup_notice(&load("FULLSCREEN=1\nHOME=1")).join("\n");
        assert!(alone.contains("FULLSCREEN=1 is inactive \u{2014} it needs LIPC=1"), "{alone}");
        let on = startup_notice(&load("FULLSCREEN=1\nHOME=1\nLIPC=1")).join("\n");
        assert!(on.contains("fullscreen: ENABLED (FULLSCREEN=1)"), "{on}");
        assert!(on.contains(screen::SOCKET), "{on}");
        assert!(on.contains("POSITIONS=0 FULLSCREEN=1"), "{on}");

        // Without a network: the same.
        assert!(!off.to_lowercase().contains("offline"), "{off}");
        let alone = startup_notice(&load("OFFLINE=1\nLIPC=1")).join("\n");
        assert!(alone.contains("OFFLINE=1 is inactive \u{2014} it needs HOME=1"), "{alone}");
        let on = startup_notice(&load("OFFLINE=1\nHOME=1\nLIPC=1")).join("\n");
        assert!(on.contains("offline: ENABLED (OFFLINE=1)"), "{on}");
        assert!(on.contains("POSITIONS=0 OFFLINE=1"), "{on}");

        let read_only = startup_notice(&load("HOME=1")).join("\n");
        assert!(
            read_only.contains("home: ENABLED (HOME=1) read-only"),
            "{read_only}"
        );
        assert!(read_only.contains(
            "with HOME=1 it also listens on 127.0.0.1 and keeps one runtime file on tmpfs"
        ));

        let full = startup_notice(&load("HOME=1\nLIPC=1\nHOME_PORT=9001")).join("\n");
        assert!(
            full.contains("http://kindle:9001/ on loopback only"),
            "{full}"
        );
        assert!(full.contains("auto-return on: lipc-wait-event runs while a book opened from Folio Home is being read"));
        assert!(full.contains("HOME=1 HOME_RETURN=1"));
        let no_return = startup_notice(&load("HOME=1\nLIPC=1\nHOME_RETURN=0")).join("\n");
        assert!(
            no_return.contains("auto-return off (HOME_RETURN=0)"),
            "{no_return}"
        );
        assert!(!full.contains("/home"), "no URL path in the notice");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn home_usage_errors_come_before_anything_is_read_or_done() {
        for args in [
            vec!["bogus"],
            vec!["bogus", "1"],
            vec!["status", "extra"],
            vec!["status", "1"],
            vec!["open", "now"],
            vec!["open", ""],
            vec!["open", "+1"],
            vec!["open", "-1"],
            vec!["install-launcher", "1", "2"],
            vec!["remove-launcher", "Folio.sh"],
            vec![""],
        ] {
            let args: Vec<String> = args.into_iter().map(String::from).collect();
            let error = cmd_home(&args).unwrap_err();
            assert!(
                error.starts_with(
                    "usage: kindled home [status|open|install-launcher|remove-launcher] [n]"
                ),
                "{args:?}: {error}"
            );
        }
        // A number no link can have, before the config is even looked for.
        for sub in ["open", "install-launcher", "remove-launcher"] {
            for number in ["0", "7", "99999999999999999999999"] {
                let error = cmd_home(&[sub.to_string(), number.to_string()]).unwrap_err();
                assert_eq!(
                    error,
                    format!(
                        "there is no link {number}: the config takes HOME_LINK_1 to HOME_LINK_6"
                    )
                );
            }
        }
    }

    #[test]
    fn the_screen_guard_is_never_taken_for_the_daemon() {
        assert!(lock::cmdline_is_daemon(b"/mnt/us/privatecloud/kindled\0daemon\0"));
        assert!(!lock::cmdline_is_daemon(b"/mnt/us/privatecloud/kindled\0screen-guard\0"));
        assert!(!lock::cmdline_is_daemon(b"kindled\0screen-guard\0"));
    }

    #[test]
    fn home_files_are_flat_so_the_inventory_sees_them() {
        // The allowlist scanners read src/*.rs only: a subdirectory would hide code from them.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let nested: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .collect();
        assert!(nested.is_empty(), "{nested:?}");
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

    // ---- the tick loop: virtual time, scripted probes ----

    use std::cell::RefCell;
    use std::collections::VecDeque;

    /// A scripted environment. Time is the sum of the `sleep` arguments, so
    /// nothing here really waits.
    #[derive(Default)]
    struct Script {
        slept: u64,
        ticks: u32,
        /// `awake()` per tick (the last value repeats).
        awake: Vec<bool>,
        /// `probe()` answers in order (empty = always fails).
        probes: RefCell<VecDeque<Option<u64>>>,
        probes_made: RefCell<u32>,
        pending: HashMap<String, u64>,
        stop_after_ticks: Option<u32>,
        /// `wake_requested()` turns true once this many ticks have passed.
        wake_after_ticks: Option<u32>,
        /// `expecting()`: a book sent from the catalog is on its way.
        expecting: bool,
        /// The seconds, from the start of the wait, in which there is no
        /// network, as (from, until).
        offline: Vec<(u64, u64)>,
        /// `send_kept()`: when, and whether Folio's part was in it.
        kept: RefCell<Vec<(u64, bool)>>,
    }

    impl Ticker for Script {
        fn sleep(&mut self, secs: u64) -> u64 {
            // Like the real one, it ends early when the network comes or goes.
            let slept = self
                .offline
                .iter()
                .flat_map(|(from, until)| [*from, *until])
                .filter(|at| *at > self.slept)
                .map(|at| at - self.slept)
                .fold(secs, u64::min);
            self.slept += slept;
            self.ticks += 1;
            slept
        }
        fn online(&self) -> bool {
            !self.offline.iter().any(|(from, until)| (*from..*until).contains(&self.slept))
        }
        fn send_kept(&self, folio: bool) {
            self.kept.borrow_mut().push((self.slept, folio));
        }
        fn stopping(&self) -> bool {
            self.stop_after_ticks.is_some_and(|n| self.ticks >= n)
        }
        fn awake(&self) -> bool {
            let at = (self.ticks as usize).saturating_sub(1).min(self.awake.len().saturating_sub(1));
            self.awake.get(at).copied().unwrap_or(true)
        }
        fn probe(&self) -> Option<u64> {
            *self.probes_made.borrow_mut() += 1;
            self.probes.borrow_mut().pop_front().flatten()
        }
        fn pending(&self) -> HashMap<String, u64> {
            self.pending.clone()
        }
        fn wake_requested(&self) -> bool {
            self.wake_after_ticks.is_some_and(|n| self.ticks >= n)
        }
        fn expecting(&self) -> bool {
            self.expecting
        }
    }

    /// 0.3.0's schedule: a probe on every tick, a full pass every POLL_INTERVAL
    /// (what FULL_PASS_INTERVAL=0 and PROBE_MAX=0 give).
    const LEGACY: Schedule = Schedule { interval: 300, tick: 30, full_pass: 300, probe_max: 30 };
    /// The 0.3.1 defaults.
    const DEFAULT: Schedule = Schedule { interval: 300, tick: 30, full_pass: 1800, probe_max: 300 };

    fn script(probes: &[Option<u64>]) -> Script {
        Script { probes: RefCell::new(probes.iter().copied().collect()), ..Script::default() }
    }

    fn dirty() -> HashMap<String, u64> {
        HashMap::from([("book".to_string(), 100)])
    }

    #[test]
    fn a_quiet_wait_runs_the_whole_interval_in_ticks() {
        let mut env = script(&[Some(1)]);
        env.probes = RefCell::new(std::iter::repeat_n(Some(7), 100).collect());
        let end = tick_loop(LEGACY, 0, Some(7), &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!((env.slept, env.ticks), (300, 10));
        assert_eq!(*env.probes_made.borrow(), 10);
    }

    #[test]
    fn a_home_request_ends_the_wait_on_that_tick_and_ignores_the_retry_floor() {
        // Normal wait: wakes on the tick after the request.
        let mut env = script(&[]);
        env.wake_after_ticks = Some(3);
        let end = tick_loop(LEGACY, 0, None, &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::HomeRequest));
        assert_eq!((env.ticks, env.slept), (3, 90));
        assert_eq!(
            *env.probes_made.borrow(),
            2,
            "no probe on the tick that wakes"
        );

        // After a failed pass: the retry floor and the backoff do not hold it back.
        let mut env = script(&[None, None, None]);
        env.wake_after_ticks = Some(1);
        let end = tick_loop(LEGACY, 2, None, &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::HomeRequest));
        assert_eq!(env.ticks, 1);

        // A stop still wins over a request.
        let mut env = script(&[]);
        env.wake_after_ticks = Some(1);
        env.stop_after_ticks = Some(1);
        assert_eq!(
            tick_loop(LEGACY, 0, None, &mut WakeMemory::default(), &mut env),
            WaitEnd::Stopped
        );
    }

    // ---- without a network ----

    /// Hours, in seconds.
    const HOURS: u64 = 3_600;

    #[test]
    fn hours_without_a_network_cost_no_pass_and_no_question_and_the_return_starts_one_at_once() {
        // The last pass went well; Wi-Fi goes a minute later, for seven hours.
        let mut env = script(&[]);
        env.probes = RefCell::new(std::iter::repeat_n(Some(7), 100).collect());
        env.offline = vec![(45, 7 * HOURS)];
        let mut memory = WakeMemory::default();
        let end = tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::NetworkBack));
        assert_eq!(env.slept, 7 * HOURS, "the very second, not the next tick");
        assert_eq!(*env.probes_made.borrow(), 1, "only the one before");
        assert!(env.kept.borrow().iter().all(|(at, _)| *at < 45));
    }

    #[test]
    fn a_pass_that_was_left_out_or_failed_runs_on_the_return_whatever_the_backoff() {
        // Seven passes have failed in a row before the network went.
        let mut env = script(&[]);
        env.offline = vec![(0, 40)];
        let end = tick_loop(DEFAULT, 7, None, &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::NetworkBack));
        assert_eq!((env.slept, *env.probes_made.borrow()), (40, 0));

        // The daemon started without one, and the first pass was left out.
        let mut memory = WakeMemory::default();
        memory.left_out();
        let mut env = script(&[]);
        env.offline = vec![(0, 10)];
        let end = tick_loop(DEFAULT, 0, None, &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::NetworkBack));
        assert_eq!(env.slept, 10);
        // It came back between the look at it and the wait.
        memory.left_out();
        let mut env = script(&[]);
        let end = tick_loop(DEFAULT, 0, None, &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::NetworkBack));
        assert_eq!(env.ticks, 1);
        // The pass that ran then owes nothing any more.
        memory.pass_done(false, false);
        assert!(!memory.owed && !memory.offline);
    }

    #[test]
    fn a_wi_fi_that_comes_and_goes_right_after_a_pass_costs_a_question_not_a_pass() {
        let mut env = timed(Some(7));
        env.inner.offline = vec![(5, 10), (20, 25), (40, 45)];
        let mut memory = WakeMemory::default();
        let end = tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env);
        // The safety net, not one of the returns.
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!(env.inner.kept.borrow().first(), Some(&(10, true)));
        assert_eq!(env.at.borrow()[..3], [10, 25, 45]);
        // The next one, after a minute, starts a pass.
        let mut env = timed(Some(7));
        env.inner.offline = vec![(5, 10), (50, 61)];
        let end = tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::NetworkBack));
        assert_eq!(env.inner.slept, 61);
    }

    #[test]
    fn a_return_while_the_kindle_is_not_awake_starts_what_is_owed_and_nothing_more() {
        let asleep = |offline: Vec<(u64, u64)>| {
            let mut env = script(&[]);
            env.awake = vec![false];
            env.offline = offline;
            env
        };
        // A pass was left out.
        let mut memory = WakeMemory::default();
        memory.left_out();
        let mut env = asleep(vec![(0, 500)]);
        let end = tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::NetworkBack));
        assert_eq!(env.slept, 500);
        // The last one ran two minutes ago: the ordinary pass is early enough.
        let mut env = asleep(vec![(60, 120)]);
        let end = tick_loop(DEFAULT, 0, Some(7), &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!(env.slept, 360, "POLL_INTERVAL, without the minute that was offline");
        assert_eq!(*env.probes_made.borrow(), 0);
        assert!(env.kept.borrow().is_empty());
        // A place that was read meanwhile is not forgotten.
        let mut env = asleep(vec![(0, 120)]);
        env.pending = dirty();
        let end = tick_loop(DEFAULT, 0, Some(7), &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::LocalSidecar));
        assert_eq!(env.slept, 120);
    }

    #[test]
    fn a_request_and_a_stop_still_end_a_wait_without_a_network() {
        let mut env = script(&[]);
        env.offline = vec![(0, HOURS)];
        env.wake_after_ticks = Some(3);
        let end = tick_loop(DEFAULT, 0, None, &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::HomeRequest));
        let mut env = script(&[]);
        env.offline = vec![(0, HOURS)];
        env.stop_after_ticks = Some(2);
        let end = tick_loop(DEFAULT, 0, None, &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Stopped);
    }

    #[test]
    fn what_was_kept_is_sent_on_awake_ticks_and_folios_part_only_while_folio_answers() {
        let mut env = script(&[]);
        env.probes = RefCell::new(std::iter::repeat_n(Some(7), 100).collect());
        tick_loop(LEGACY, 0, Some(7), &mut WakeMemory::default(), &mut env);
        assert_eq!(env.kept.borrow().len(), 10);
        assert!(env.kept.borrow().iter().all(|(_, folio)| *folio));
        let mut env = script(&[]);
        tick_loop(LEGACY, 1, None, &mut WakeMemory::default(), &mut env);
        assert!(!env.kept.borrow().is_empty());
        assert!(env.kept.borrow().iter().all(|(_, folio)| !*folio));
    }

    #[test]
    fn with_offline_0_the_daemon_never_says_that_there_is_no_network() {
        let dir = temp_dir("no-network");
        let mut config = Config::defaults("http://h:1", &dir, &dir.join("docs"));
        (config.home, config.lipc) = (true, true);
        network::pretend(Some(network::Network::Airplane));
        let before = lipc::SPAWNS.with(|n| n.get());
        assert!(!no_network(&config));
        let env = RealTicker { config: &config, home: None, state: State::default(), online: Cell::new(true) };
        assert!(env.online());
        env.send_kept(true);
        assert_eq!(lipc::SPAWNS.with(|n| n.get()), before);
        // With the key, on a device that is paused: the pass says so itself.
        config.offline = true;
        fs::write(guard::pause_file(&config), b"").unwrap();
        assert!(!no_network(&config));
        network::pretend(None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_line_of_wi_fis_that_changes_nothing_does_not_end_a_wait() {
        let _guard = signals::WAKE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        signals::enable_wake().unwrap();
        signals::take_wake();
        signals::nudge();
        let looks = Cell::new(0);
        let began = Instant::now();
        let mut nothing = || {
            looks.set(looks.get() + 1);
            false
        };
        assert_eq!(sleep_unless(1, &mut nothing), 1);
        assert!(began.elapsed() >= Duration::from_millis(900));
        assert_eq!(looks.get(), 1);
        // One that does ends it at once.
        signals::nudge();
        let began = Instant::now();
        assert_eq!(sleep_unless(30, &mut || true), 0);
        assert!(began.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_new_server_version_wakes_once() {
        let mut env = script(&[Some(7), Some(8)]);
        let mut memory = WakeMemory::default();
        let end = tick_loop(LEGACY, 0, Some(7), &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::ServerVersion));
        assert_eq!(env.ticks, 2);
    }

    #[test]
    fn after_a_failed_pass_the_loop_keeps_ticking_and_retries_when_a_probe_succeeds() {
        // Failed pass #1: backoff would be 300 s. The wifi comes back on the
        // fourth tick (probes fail, fail, fail, succeed).
        let mut env = script(&[None, None, None, Some(1)]);
        let end = tick_loop(LEGACY, 1, Some(0), &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::ServerReachable));
        assert_eq!(env.slept, 120); // 4 ticks, not a blind 300 s sleep
        assert_eq!(*env.probes_made.borrow(), 4);
    }

    #[test]
    fn a_failed_probe_never_counts_as_a_failed_pass() {
        // Nothing but failing probes for the whole backoff: the loop ends
        // with Elapsed (the regular, backed-off retry) and has no way to
        // report a failure — only a pass can.
        let mut env = script(&[]);
        let end = tick_loop(LEGACY, 2, Some(0), &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!(env.slept, 600); // backoff_interval(300, 2)
        assert_eq!(*env.probes_made.borrow(), 19); // 20 ticks, none before the 60 s floor
    }

    #[test]
    fn the_early_retry_floor_grows_with_failures_and_is_capped() {
        assert_eq!(retry_floor(30, 1, 300), 30);
        assert_eq!(retry_floor(30, 2, 600), 60);
        assert_eq!(retry_floor(30, 3, 1200), 120);
        assert_eq!(retry_floor(30, 20, 1200), 1200);
        // Probes before the floor are not even sent.
        let mut env = script(&[Some(1)]);
        let end = tick_loop(LEGACY, 3, None, &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::ServerReachable));
        assert_eq!(env.slept, 120);
        assert_eq!(*env.probes_made.borrow(), 1);
    }

    #[test]
    fn a_sidecar_changing_while_the_device_is_not_awake_runs_a_pass_without_a_probe() {
        let mut env = script(&[]);
        env.awake = vec![false];
        env.pending = dirty();
        let mut memory = WakeMemory::default();
        let end = tick_loop(LEGACY, 0, Some(1), &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::LocalSidecar));
        assert_eq!(env.ticks, 1);
        assert_eq!(*env.probes_made.borrow(), 0);
        // The same mtime does not fire again.
        let mut again = script(&[]);
        again.awake = vec![false];
        again.pending = dirty();
        assert_eq!(tick_loop(LEGACY, 0, Some(1), &mut memory, &mut again), WaitEnd::Elapsed);
    }

    #[test]
    fn a_local_change_while_awake_waits_for_a_probe_that_works() {
        // Probe fails twice (no network yet), then succeeds: the sidecar is
        // acted on at the third tick, and it was not "spent" by the failures.
        let mut env = script(&[None, None, Some(1)]);
        env.pending = dirty();
        let mut memory = WakeMemory::default();
        let end = tick_loop(LEGACY, 0, Some(1), &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::LocalSidecar));
        assert_eq!(env.ticks, 3);
        assert_eq!(memory.sidecars, dirty());
    }

    #[test]
    fn after_a_failed_pass_a_local_change_while_not_awake_also_runs_a_pass() {
        let mut env = script(&[]);
        env.awake = vec![false];
        env.pending = dirty();
        let end = tick_loop(LEGACY, 1, Some(1), &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::LocalSidecar));
        assert_eq!(*env.probes_made.borrow(), 0);
    }

    #[test]
    fn a_book_on_its_way_holds_the_probe_gap_at_fast_poll() {
        let run = |expecting: bool| {
            let mut inner = script(&[]);
            inner.probes = RefCell::new(std::iter::repeat_n(Some(7), 1000).collect());
            inner.expecting = expecting;
            let mut env = Timed { inner, at: RefCell::new(Vec::new()) };
            let mut memory = WakeMemory::default();
            tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env);
            let probes = env.at.borrow().len();
            (probes, memory.probe_gap)
        };
        let (quiet, gap) = run(false);
        assert_eq!(gap, 300);
        let (expecting, gap) = run(true);
        assert_eq!(gap, 0);
        // Every tick of the 1800 s is a probe while a book is expected.
        assert_eq!(expecting, 60);
        assert!(quiet < 10);
    }

    #[test]
    fn a_stop_request_ends_the_wait_at_once() {
        let mut env = script(&[]);
        env.stop_after_ticks = Some(2);
        let end = tick_loop(LEGACY, 0, None, &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Stopped);
        assert_eq!(env.slept, 60);
    }


    // ---- 0.3.1: the adaptive probe ----

    /// Virtual times (seconds into the wait) at which the server was probed.
    struct Timed {
        inner: Script,
        at: RefCell<Vec<u64>>,
    }

    impl Ticker for Timed {
        fn sleep(&mut self, secs: u64) -> u64 {
            self.inner.sleep(secs)
        }
        fn online(&self) -> bool {
            self.inner.online()
        }
        fn send_kept(&self, folio: bool) {
            self.inner.send_kept(folio)
        }
        fn stopping(&self) -> bool {
            self.inner.stopping()
        }
        fn awake(&self) -> bool {
            self.inner.awake()
        }
        fn probe(&self) -> Option<u64> {
            self.at.borrow_mut().push(self.inner.slept);
            self.inner.probe()
        }
        fn pending(&self) -> HashMap<String, u64> {
            self.inner.pending()
        }
        fn expecting(&self) -> bool {
            self.inner.expecting()
        }
    }

    fn timed(version: Option<u64>) -> Timed {
        let mut inner = script(&[]);
        inner.probes = RefCell::new(std::iter::repeat_n(version, 1000).collect());
        Timed { inner, at: RefCell::new(Vec::new()) }
    }

    #[test]
    fn a_quiet_server_is_probed_on_a_doubling_gap_and_the_full_pass_is_a_safety_net() {
        let mut env = timed(Some(7));
        let mut memory = WakeMemory::default();
        let end = tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Elapsed);
        // Safety net at FULL_PASS_INTERVAL, not at POLL_INTERVAL.
        assert_eq!(env.inner.slept, 1800);
        // 30, then gaps of 60, 120, 240, then the 300 ceiling.
        assert_eq!(*env.at.borrow(), vec![30, 90, 210, 450, 750, 1050, 1350, 1650]);
        // 0.3.0 probed on all 60 ticks of the same 1800 s.
        assert_eq!(memory.probe_gap, 300);
    }

    #[test]
    fn the_local_sidecar_is_still_stat_ed_on_every_tick() {
        // `pending` is the free local check: it must run each tick even when
        // no probe is due.
        struct Counting(Timed, RefCell<u32>);
        impl Ticker for Counting {
            fn sleep(&mut self, secs: u64) -> u64 {
                self.0.sleep(secs)
            }
            fn stopping(&self) -> bool {
                self.0.stopping()
            }
            fn awake(&self) -> bool {
                self.0.awake()
            }
            fn probe(&self) -> Option<u64> {
                self.0.probe()
            }
            fn pending(&self) -> HashMap<String, u64> {
                *self.1.borrow_mut() += 1;
                self.0.pending()
            }
        }
        let mut env = Counting(timed(Some(7)), RefCell::new(0));
        tick_loop(DEFAULT, 0, Some(7), &mut WakeMemory::default(), &mut env);
        assert_eq!(*env.1.borrow(), 60);
        assert!(env.0.at.borrow().len() < 10);
    }

    #[test]
    fn a_local_change_is_pushed_on_the_next_tick_however_far_the_probe_gap_has_grown() {
        // Deep into the back-off (gap 300): the sidecar changes at tick 25.
        let mut memory = WakeMemory { probe_gap: 300, since_probe: 0, ..WakeMemory::default() };
        let mut env = timed(Some(7));
        env.inner.stop_after_ticks = None;
        // The sidecar turns dirty from the 25th tick on.
        struct LateDirty(Timed);
        impl Ticker for LateDirty {
            fn sleep(&mut self, secs: u64) -> u64 {
                self.0.sleep(secs)
            }
            fn stopping(&self) -> bool {
                self.0.stopping()
            }
            fn awake(&self) -> bool {
                self.0.awake()
            }
            fn probe(&self) -> Option<u64> {
                self.0.probe()
            }
            fn pending(&self) -> HashMap<String, u64> {
                if self.0.inner.ticks >= 25 { dirty() } else { HashMap::new() }
            }
        }
        let mut env = LateDirty(env);
        let end = tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::LocalSidecar));
        assert_eq!(env.0.inner.ticks, 25); // that very tick, not the next scheduled probe
        assert_eq!(env.0.at.borrow().last(), Some(&750));
        // Activity: the gap starts over.
        assert_eq!(memory.probe_gap, 0);
    }

    #[test]
    fn a_changed_queue_version_wakes_at_the_next_probe_and_resets_the_gap() {
        let mut env = timed(Some(7));
        // Probes answer 7, 7, then 8.
        env.inner.probes = RefCell::new(VecDeque::from([Some(7), Some(7), Some(8)]));
        let mut memory = WakeMemory::default();
        let end = tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::ServerVersion));
        assert_eq!(*env.at.borrow(), vec![30, 90, 210]);
        assert_eq!(memory.probe_gap, 0);
    }

    #[test]
    fn a_stuck_sidecar_is_retried_at_poll_interval_not_at_the_safety_net() {
        // The sidecar already woke a pass (it is in memory) but is still
        // pending, and the probe keeps answering the snapshot version.
        let mut env = timed(Some(7));
        env.inner.pending = dirty();
        let mut memory = WakeMemory { sidecars: dirty(), ..WakeMemory::default() };
        let end = tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!(env.inner.slept, 300);
    }

    #[test]
    fn a_pass_that_left_work_is_followed_by_a_poll_interval_pass() {
        let mut env = timed(Some(7));
        let mut memory = WakeMemory::default();
        memory.pass_done(false, true);
        assert_eq!(tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env), WaitEnd::Elapsed);
        assert_eq!(env.inner.slept, 300);
        // A pass that did work, too (the race with a change that landed
        // during it).
        let mut env = timed(Some(7));
        let mut memory = WakeMemory::default();
        memory.pass_done(true, false);
        assert_eq!(tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env), WaitEnd::Elapsed);
        assert_eq!(env.inner.slept, 300);
        // Clean and idle: the safety net.
        let mut env = timed(Some(7));
        let mut memory = WakeMemory::default();
        memory.pass_done(false, false);
        tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env);
        assert_eq!(env.inner.slept, 1800);
    }

    #[test]
    fn what_counts_as_work_left_by_a_pass() {
        let mut report = sync::SyncReport::default();
        assert!(!pass_left_work(&report));
        report.skipped.push(("a".into(), sync::Skip::RemovalsOff));
        report.skipped.push(("b".into(), sync::Skip::FilenameCollision));
        assert!(!pass_left_work(&report));
        for reason in [sync::Skip::BookInUse, sync::Skip::LowSpace, sync::Skip::ClockSkew] {
            let mut r = sync::SyncReport::default();
            r.skipped.push(("a".into(), reason));
            assert!(pass_left_work(&r));
        }
        report.errors.push("x".into());
        assert!(pass_left_work(&report));
    }

    #[test]
    fn a_device_waking_up_probes_on_its_first_awake_tick() {
        // The gap grew to 300 s in the evening; the device slept two ticks.
        let mut env = timed(Some(8));
        env.inner.awake = vec![false, false, true];
        let mut memory = WakeMemory { probe_gap: 300, was_awake: true, ..WakeMemory::default() };
        let end = tick_loop(DEFAULT, 0, Some(7), &mut memory, &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::ServerVersion));
        assert_eq!(*env.at.borrow(), vec![90]);
    }

    #[test]
    fn a_pass_that_did_work_restarts_the_probe_gap_and_a_quiet_one_keeps_it() {
        let mut memory = WakeMemory { probe_gap: 240, since_probe: 77, ..WakeMemory::default() };
        memory.pass_done(false, false);
        assert_eq!((memory.probe_gap, memory.since_probe), (240, 0));
        memory.since_probe = 50;
        memory.pass_done(true, false);
        assert_eq!((memory.probe_gap, memory.since_probe), (0, 0));
    }

    #[test]
    fn without_a_working_probe_the_full_pass_stays_at_poll_interval() {
        // A failing probe never vouches for "nothing changed": 0.3.0 timing.
        let mut env = timed(None);
        let end = tick_loop(DEFAULT, 0, None, &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!(env.inner.slept, 300);

        // Asleep (not awake): no probe at all, POLL_INTERVAL as well.
        let mut env = timed(Some(7));
        env.inner.awake = vec![false];
        let end = tick_loop(DEFAULT, 0, Some(7), &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!(env.inner.slept, 300);
        assert!(env.at.borrow().is_empty());
    }

    #[test]
    fn the_probe_dropping_out_mid_wait_falls_back_to_poll_interval() {
        // Answers for a while, then the wifi goes: the safety net does not
        // keep waiting for 1800 s on a probe that no longer answers.
        let mut env = timed(None);
        env.inner.probes = RefCell::new(VecDeque::from([Some(7), Some(7), Some(7)]));
        let end = tick_loop(DEFAULT, 0, Some(7), &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Elapsed);
        assert!(env.inner.slept > 300 && env.inner.slept < 1800, "{}", env.inner.slept);
    }

    #[test]
    fn zero_keys_give_back_the_0_3_0_schedule() {
        let mut config = Config::defaults("http://h:1", Path::new("/b"), Path::new("/d"));
        assert_eq!(
            Schedule::new(&config),
            Schedule { interval: 300, tick: 30, full_pass: 1800, probe_max: 300 }
        );
        config.probe_max_secs = 0;
        config.full_pass_secs = 0;
        assert_eq!(Schedule::new(&config), LEGACY);
        // A full pass interval below POLL_INTERVAL cannot make passes more eager.
        config.full_pass_secs = 100;
        config.probe_max_secs = 5;
        let schedule = Schedule::new(&config);
        assert_eq!((schedule.full_pass, schedule.probe_max), (300, 30));

        let mut env = timed(Some(7));
        let end = tick_loop(LEGACY, 0, Some(7), &mut WakeMemory::default(), &mut env);
        assert_eq!((end, env.inner.slept, env.at.borrow().len()), (WaitEnd::Elapsed, 300, 10));
    }

    #[test]
    fn the_failed_pass_retry_path_ignores_the_new_intervals() {
        let mut env = script(&[None, None, None, Some(1)]);
        let end = tick_loop(DEFAULT, 1, Some(0), &mut WakeMemory::default(), &mut env);
        assert_eq!(end, WaitEnd::Wake(WakeReason::ServerReachable));
        assert_eq!(env.slept, 120);
        // And the backoff stays bounded by POLL_INTERVAL, not FULL_PASS_INTERVAL.
        let mut env = script(&[]);
        assert_eq!(tick_loop(DEFAULT, 2, Some(0), &mut WakeMemory::default(), &mut env), WaitEnd::Elapsed);
        assert_eq!(env.slept, 600);
    }

    #[test]
    fn fast_poll_text_says_when_it_is_inactive() {
        let mut config = Config::defaults("http://h:1", Path::new("/b"), Path::new("/d"));
        assert!(fast_poll_text(&config).contains("needs LIPC=1"));
        config.lipc = true;
        let text = fast_poll_text(&config);
        assert!(text.contains("doubling to 300s") && text.contains("1800s"), "{text}");
        config.fast_poll_secs = 0;
        assert!(fast_poll_text(&config).contains("off"));
    }

    #[test]
    fn orphaned_books_never_wake_the_fast_poll() {
        let root = temp_dir("orphan-pending");
        let (mut state, _) = tracked(&root, 0, 0);
        assert!(!pending_sidecars(&state).is_empty());
        for book in state.books.values_mut() {
            book.orphan = true;
        }
        assert!(pending_sidecars(&state).is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    // ---- inventory of everything the daemon can reach outside /mnt/us ----

    /// Absolute paths a string literal in non-test code may start with.
    /// Anything else outside the userstore fails the build until a human
    /// adds it HERE, on purpose, after thinking about the device.
    const ALLOWED_PATHS: &[&str] = &[
        "/", // st_dev of the root, for the userstore guard
        "/mnt/us", // the userstore itself
        "/api/", // server URL paths, not filesystem paths
        "/healthz",
        "/var/run/kindled.lock", // pass lock, tmpfs
        "/tmp/kindled.lock",
        "/var/run/kindled-daemon.lock", // daemon singleton + pid, tmpfs
        "/tmp/kindled-daemon.lock",
        "/var/run/kindled-sdr.lock", // sidecar lock (reader positions), tmpfs
        "/tmp/kindled-sdr.lock",
        "/proc", // `kindled stop` reads /proc/<pid>/cmdline, read-only
        "/var/run/kindled.pid", // doctor text only: the KUAL script writes it
        "/tmp/kindled.pid",
        "/etc/prettyversion.txt", // firmware string, read-only
        "/etc/version.txt",
        "/proc/usid", // serial, read-only
        "/proc/mounts", // doctor, read-only
        "/sys/class/power_supply", // battery, read-only
        "/var/local", // hardening.rs only (feature `hardening`)
        "/var/log/messages", // hardening.rs only, read via grep
        "/dev/urandom", // Folio Home path token, read-only, HOME=1 only
        "/var/run/kindled-home.url", // Home runtime file (URL with token), tmpfs 0600
        "/tmp/kindled-home.url",
        "/etc/hosts", // doctor: is `kindle` a loopback name? read-only
        "/tmp/.X11-unix/X0", // the X server's socket: the browser's window title with FULLSCREEN=1, a look for the airplane mode question with OFFLINE=1
    ];

    /// Programs that may be spawned. `lipc-*` only from lipc.rs behind the
    /// LIPC switch; `lipc-wait-event` additionally only with HOME=1 and
    /// HOME_RETURN=1, FULLSCREEN=1 or OFFLINE=1; the rest only from hardening.rs
    /// (feature `hardening`).
    const ALLOWED_PROGRAMS: &[&str] =
        &["lipc-set-prop", "lipc-get-prop", "lipc-wait-event", "grep", "chattr", "lsattr", "iptables"];

    /// The part of a source file that ships: everything before its test
    /// module(s), which are always at the end.
    fn shipped_source(text: &str) -> &str {
        let cut = ["#[cfg(test)]\nmod ", "#[cfg(test)]\npub(crate) mod "]
            .iter()
            .filter_map(|marker| text.find(marker))
            .min()
            .unwrap_or(text.len());
        &text[..cut]
    }

    fn rust_files() -> Vec<(String, String)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "rs"))
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    fs::read_to_string(e.path()).unwrap(),
                )
            })
            .collect();
        files.sort();
        files
    }

    /// The string literals of a source text, skipping comment lines.
    fn string_literals(source: &str) -> Vec<String> {
        let mut found = Vec::new();
        for line in source.lines() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            // Drop a trailing `// comment` (no URL-in-literal here uses it).
            let code = line.split(" // ").next().unwrap_or(line);
            let mut parts = code.split('"');
            parts.next();
            for (i, part) in parts.enumerate() {
                if i % 2 == 0 {
                    found.push(part.to_string());
                }
            }
        }
        found
    }

    #[test]
    fn no_absolute_path_outside_the_userstore_appears_unlisted() {
        let mut offenders = Vec::new();
        let mut seen_userstore = false;
        for (file, text) in rust_files() {
            for literal in string_literals(shipped_source(&text)) {
                let looks_like_path = literal.starts_with('/')
                    && literal.len() > 1
                    && literal[1..].chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                    && !literal.contains(' ');
                if literal == "/" || looks_like_path {
                    seen_userstore |= literal.starts_with("/mnt/us");
                    let allowed = ALLOWED_PATHS.iter().any(|ok| {
                        literal == *ok
                            || (*ok != "/" && literal.starts_with(&format!("{}/", ok.trim_end_matches('/'))))
                    });
                    if !allowed {
                        offenders.push(format!("{file}: {literal:?}"));
                    }
                }
            }
        }
        assert!(seen_userstore, "the scanner found no /mnt/us literal: it is broken");
        assert!(
            offenders.is_empty(),
            "absolute paths outside /mnt/us that are not in ALLOWED_PATHS: {offenders:#?}"
        );
    }

    #[test]
    fn only_listed_programs_are_ever_spawned() {
        let mut programs = std::collections::BTreeSet::new();
        let mut offenders = Vec::new();
        for (file, text) in rust_files() {
            let source = shipped_source(&text);
            for marker in ["Command::new(", "run_ok(", "run_capture("] {
                for chunk in source.split(marker).skip(1) {
                    let arg: String = chunk.chars().take_while(|c| *c != ')' && *c != ',').collect();
                    let arg = arg.trim();
                    // Definitions (`fn run_ok(program: &str`) and variables
                    // are not call sites with a literal; a variable handed
                    // to Command::new is only fine inside a helper that is
                    // itself called with literals (checked by the marker
                    // search above).
                    if let Some(name) = arg.strip_prefix('"').and_then(|a| a.strip_suffix('"')) {
                        programs.insert(name.to_string());
                        if !ALLOWED_PROGRAMS.contains(&name) {
                            offenders.push(format!("{file}: {name}"));
                        }
                    } else if marker == "Command::new(" && arg != "program" {
                        offenders.push(format!("{file}: Command::new({arg})"));
                    }
                }
            }
        }
        assert!(programs.contains("lipc-set-prop"), "scanner is broken: {programs:?}");
        assert!(
            offenders.is_empty(),
            "programs spawned that are not in ALLOWED_PROGRAMS: {offenders:#?}"
        );
    }

    #[test]
    fn lipc_programs_are_only_spawned_from_lipc_rs() {
        for (file, text) in rust_files() {
            // doctor.rs only LOOKS the names up in PATH (never executes);
            // `only_listed_programs_are_ever_spawned` covers what spawns.
            if file == "lipc.rs" || file == "doctor.rs" {
                continue;
            }
            for literal in string_literals(shipped_source(&text)) {
                assert!(
                    !literal.starts_with("lipc-"),
                    "{file} mentions {literal:?}: lipc must go through lipc.rs (LIPC switch)"
                );
            }
        }
    }

    // ---- 0.3.1: accept-firmware ----

    fn accept_fixture(tag: &str) -> (Config, Vec<PathBuf>) {
        let dir = temp_dir(tag);
        let base = dir.join("base");
        fs::create_dir_all(&base).unwrap();
        let config = Config::defaults("http://h:1", &base, &dir.join("docs"));
        (config, vec![dir.join("pass.lock")])
    }

    #[test]
    fn accept_firmware_writes_the_file_and_replaces_a_symlink() {
        let (config, locks) = accept_fixture("accept-write");
        let file = guard::firmware_file(&config);
        let message = accept_firmware(&config, "Kindle 5.19.2", &locks).unwrap();
        assert!(message.contains("recorded"), "{message}");
        assert_eq!(state::read_firmware_file(&file).unwrap().as_deref(), Some("Kindle 5.19.2"));

        let message = accept_firmware(&config, "Kindle 5.20.0", &locks).unwrap();
        assert!(message.contains("5.19.2") && message.contains("5.20.0"), "{message}");

        // A symlink in its place is replaced, never followed.
        let target = config.base_dir.join("elsewhere");
        fs::write(&target, b"untouched\n").unwrap();
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&target, &file).unwrap();
        accept_firmware(&config, "Kindle 5.21.0", &locks).unwrap();
        assert!(!fs::symlink_metadata(&file).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched\n");
        assert_eq!(state::read_firmware_file(&file).unwrap().as_deref(), Some("Kindle 5.21.0"));
    }

    #[test]
    fn accept_firmware_drops_the_legacy_value_from_state_json() {
        let (config, locks) = accept_fixture("accept-legacy");
        State { firmware: Some("Kindle 5.19.2".into()), ..Default::default() }
            .save(&config.state_file)
            .unwrap();
        accept_firmware(&config, "Kindle 5.20.0", &locks).unwrap();
        assert_eq!(State::load(&config.state_file).firmware, None);
        assert_eq!(
            state::read_firmware_file(&guard::firmware_file(&config)).unwrap().as_deref(),
            Some("Kindle 5.20.0")
        );
    }

    #[test]
    fn accept_firmware_refuses_while_a_pass_holds_the_lock_and_never_creates_the_base_dir() {
        let (config, locks) = accept_fixture("accept-busy");
        let held = lock::acquire(&locks);
        assert!(matches!(held, lock::PassLock::Held(_)));
        let error = accept_firmware(&config, "Kindle 5.19.2", &locks).unwrap_err();
        assert!(error.contains("running"), "{error}");
        assert_eq!(state::read_firmware_file(&guard::firmware_file(&config)).unwrap(), None);
        drop(held);

        let mut gone = config.clone();
        gone.base_dir = config.base_dir.join("missing");
        assert!(accept_firmware(&gone, "Kindle 5.19.2", &locks).is_err());
        assert!(!gone.base_dir.exists());
    }
}
