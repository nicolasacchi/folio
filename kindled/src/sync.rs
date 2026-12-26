//! One reconciliation pass: mirror the server manifest into the local
//! documents folder and exchange `.sdr` reading state.
//!
//! Reading-state policy (from the capture research): latest content mtime
//! wins across devices, local sidecars are backed up before overwrite,
//! and our own uploads are never re-applied (they can't be newer than the
//! local sidecar that produced them).
//!
//! Structure (what the safety gates hang off):
//!   * `run_pass` is the one entry point. Before anything it runs the
//!     userstore guard and the local PAUSE check; after the manifest it
//!     decides a [`Mode`] (normal / paused / frozen) — only `Normal` may
//!     write anything.
//!   * The per-item and per-removal DECISIONS are pure(ish) `plan` functions
//!     (`download_plan`, `reading_state_plan`, `thumbnail_plan`,
//!     `removal_target`). The executing code and the read-only
//!     `kindled sync --dry-run` (plan.rs) both call them, so the dry-run
//!     prints what a real pass decides, not a parallel guess.
//!   * Per-feature switches (config.rs) only ever turn actions off; a
//!     switched-off action is recorded in `report.skipped` with a contract
//!     reason, never as an error.
//!
//! Reader positions (positions.rs): a book opened from Folio Home by several
//! readers has one sidecar per reader, one of them live and the others put
//! aside. Every one of them is pushed under its reader's name; only the live
//! one is ever applied to, from its holder's own state on the server. Folio
//! Home may swap the live sidecar while a pass runs, so each piece of local
//! work on a sidecar (reading whose it is and packing it, unpacking an
//! apply, the deletes of a removal) happens under the sidecar lock, which is
//! never held across a request. A book nobody opened from Folio Home under
//! reader positions has no holder and is synced exactly as before.
//!
//! Two more things keep a pass and Folio Home apart. A book Folio Home
//! opened within BOOK_IN_USE_SECS counts as in use (`in_use`): nothing is
//! applied onto it and it is neither replaced nor removed, although its
//! sidecar, just swapped in, looks old. And a book whose file is being
//! replaced under a new name is marked for that time (`being_replaced`):
//! Folio Home opens it for nobody until its old sidecar is dealt with.
//!
//! With `RESUME=1` a book that comes to the device without a sidecar gets the
//! server's back between the verified download and the placing of its file
//! (`restore_plan`): every reader's own while reader positions are in force.
//! That only fills empty places, so it does not need `SDR_APPLY`, which
//! replaces what is there.
//!
//! With `KEEP_PLACES=1` a book that is replaced by another version takes its
//! page, underlines and notes to the same words in the new file, in the same
//! gap between the download and the placing (places.rs).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::api::{self, ApiError, Client, DeviceSettings, Manifest, ManifestItem, Reader, Removal};
use crate::config::Config;
use crate::device::{self, DeviceInfo};
use crate::guard::{self, FirmwareGate};
use crate::hardening::{self, ReaderStatus};
use crate::lock::{self, PassLock, SdrLock};
use crate::state::{BookState, Marks, State};
use sha2::Digest;

use crate::{lastsync, lipc, positions, sdr, signals, vocabulary};

#[path = "places.rs"]
pub(crate) mod places;

/// `sdr::unpack` scratch directories older than this were left behind by a
/// killed process and get swept at the start of a pass.
const SCRATCH_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// A partial download (`api::partial_path`) that no manifest item claims
/// any more and that has not been written for this long is deleted.
const PARTIAL_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a pass step waits for the sidecar lock. Its other user is Folio
/// Home, for the few renames of a swap; a step that still cannot have it
/// leaves its sidecar alone and comes back next pass.
const SDR_LOCK_WAIT: Duration = Duration::from_secs(10);

/// A device clock further than this from the server's makes `.sdr` mtime
/// comparisons meaningless, so a remote sidecar is not applied (`clock_skew`).
/// Pushing local state, downloads and removals do not depend on the clock
/// and carry on. The device clock itself is never touched.
pub const CLOCK_SKEW_LIMIT_SECS: i64 = 120;

/// Status payload caps (API contract).
const MAX_ERROR_MESSAGES: usize = 10;
const MAX_ERROR_CHARS: usize = 300;
const MAX_SKIPPED: usize = 50;
const MAX_ORPHANS: usize = 50;

/// Why something was left undone — the contract's `sync.skipped[].reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    LowSpace,
    AutoDownloadOff,
    RemovalsOff,
    SdrApplyOff,
    FilenameCollision,
    BookInUse,
    ClockSkew,
    UnsafePath,
    TooLarge,
}

impl Skip {
    pub fn as_str(self) -> &'static str {
        match self {
            Skip::LowSpace => "low_space",
            Skip::AutoDownloadOff => "auto_download_off",
            Skip::RemovalsOff => "removals_off",
            Skip::SdrApplyOff => "sdr_apply_off",
            Skip::FilenameCollision => "filename_collision",
            Skip::BookInUse => "book_in_use",
            Skip::ClockSkew => "clock_skew",
            Skip::UnsafePath => "unsafe_path",
            Skip::TooLarge => "too_large",
        }
    }
}

/// What a pass is allowed to do, decided once per pass after the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Everything the config switches allow.
    Normal,
    /// The server (`paused: true`) asked the device to stand still: no
    /// downloads, removals, applies, thumbnails or lipc — only the status
    /// report.
    Paused,
    /// Something is not trusted (unknown manifest version, firmware
    /// changed): behaves like a dry-run plus a status report carrying the
    /// message.
    Frozen(String),
}

impl Mode {
    pub fn writes_allowed(&self) -> bool {
        matches!(self, Mode::Normal)
    }
}

/// Mode for this pass, plus the firmware to record once a real pass
/// succeeds (first run only). Shared with the dry-run.
pub fn decide_mode(
    config: &Config,
    manifest: &Manifest,
    state: &State,
    firmware: Option<&str>,
) -> (Mode, Option<String>) {
    if let Err(message) = manifest.check_version() {
        return (Mode::Frozen(message), None);
    }
    let fingerprint = guard::fingerprint(config, state, firmware);
    match guard::fingerprint_gate(&fingerprint, firmware) {
        FirmwareGate::Mismatch(message) => return (Mode::Frozen(message), None),
        FirmwareGate::Record(now) => {
            return (
                if manifest.paused { Mode::Paused } else { Mode::Normal },
                Some(now),
            )
        }
        FirmwareGate::Match | FirmwareGate::Unchecked => {}
    }
    (if manifest.paused { Mode::Paused } else { Mode::Normal }, None)
}

/// Is the device clock close enough to the server's to trust mtimes?
/// A server that did not say what time it is (`None`) leaves the clocks
/// uncompared, and an uncompared clock is not trusted: nothing is applied.
pub fn clock_ok(skew: Option<i64>) -> bool {
    skew.is_some_and(|secs| secs.abs() <= CLOCK_SKEW_LIMIT_SECS)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Was the sidecar (newest content mtime `local_mtime`) touched within
/// BOOK_IN_USE_SECS? That is how a book open in the reader is recognised
/// without asking the firmware: the reader keeps writing the `.sdr`. An
/// mtime a little in the future (clock jitter) counts as in use; one further
/// ahead than the clock skew limit is a sidecar stamped by a clock that was
/// wrong (or by another device's state), not a reader at work, and must not
/// hold the book back until the wall clock catches up. 0 disables it.
///
/// This is a heuristic, not knowledge: it only sees a sidecar written within
/// the window. A book left open across a sleep, or read for longer than the
/// window on one page, looks closed. Whether the Paperwhite 12 writes the
/// sidecar on page turns is unverified (runbook stage 3).
fn recently_modified(config: &Config, local_mtime: Option<u64>) -> bool {
    config.book_in_use_secs > 0
        && local_mtime.is_some_and(|mtime| {
            let age = unix_now() - (mtime as i64);
            age < config.book_in_use_secs as i64 && age >= -CLOCK_SKEW_LIMIT_SECS
        })
}

fn book_in_use(config: &Config, sdr_dir: &Path) -> bool {
    recently_modified(config, sdr::latest_mtime(sdr_dir))
}

/// Is book `book_id`, whose live sidecar is `sdr_dir`, in use as far as can
/// be told? Its sidecar was written within BOOK_IN_USE_SECS, or Folio Home
/// opened it for a reader within that time (`positions::opened_at`). The
/// second half is what the first cannot see: a sidecar just swapped in is as
/// old as when it was put aside, or not there yet, and the reader that has
/// just loaded it writes it only when the book is closed. A pass woken by
/// the swap would otherwise apply onto, replace or remove the very book
/// that is being opened.
pub fn in_use(config: &Config, book_id: &str, sdr_dir: &Path) -> bool {
    book_in_use(config, sdr_dir)
        || recently_modified(config, positions::opened_at(config, book_id))
}

/// Joins `name` onto `base`, but only when `name` is a single ordinary path
/// component: not absolute, not empty, no `/` separators, and not `.`/`..`.
/// The server hands us filenames it expects us to trust; this is the
/// defense-in-depth check that stops a malicious or buggy manifest from
/// writing (or deleting) outside `base` via an absolute path or a `../`
/// traversal. Returns `None` — never a path outside `base` — on rejection.
pub fn contained_join(base: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let candidate = Path::new(name);
    if candidate.is_absolute() {
        return None;
    }
    let mut components = candidate.components();
    let first = components.next()?;
    if components.next().is_some() {
        return None; // more than one component => the name contained a separator
    }
    match first {
        std::path::Component::Normal(_) => Some(base.join(name)),
        _ => None, // "." or ".."
    }
}

/// True only when `path` is exactly `base/<one plain filename>` — what
/// `contained_join` would have produced. Paths read back from state.json
/// are checked with this before anything is deleted through them, so a
/// damaged or hand-edited state file can't point a delete outside `base`.
pub(crate) fn is_contained(base: &Path, path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| contained_join(base, name))
        .is_some_and(|joined| joined == path)
}

/// Do two paths name the very same file? Compared by device and inode, never
/// by spelling: on a case-insensitive userstore (vfat) `Book.azw3` and
/// `book.azw3` are one file, and on any filesystem a hard link is too. A path
/// that cannot be stat'ed is nobody's twin.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    #[cfg(test)]
    if tests::FILESYSTEM_HIDES_ALIASES.with(|hide| hide.get()) {
        return false;
    }
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Is `old` still named exactly like that in a listing of its directory?
/// The second line of defence behind `same_file`, for a userstore whose
/// inode numbers do not agree between two spellings of one file: after a
/// case-only rename the directory lists the new spelling only, while a
/// genuinely different old file still lists under its own name. A directory
/// that cannot be listed counts as "not listed" (nothing gets deleted).
fn old_name_still_listed(old: &Path) -> bool {
    #[cfg(test)]
    if tests::FILESYSTEM_HIDES_ALIASES.with(|hide| hide.get()) {
        return false;
    }
    let (Some(dir), Some(name)) = (old.parent(), old.file_name()) else {
        return false;
    };
    fs::read_dir(dir)
        .map(|mut entries| entries.any(|entry| entry.is_ok_and(|entry| entry.file_name() == name)))
        .unwrap_or(false)
}

/// A book left on the device that the server no longer lists (neither as
/// an item nor as a removal): reported, never touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orphan {
    pub id: String,
    pub filename: String,
}

#[derive(Debug, Default)]
pub struct SyncReport {
    /// Another kindled process held the pass lock; nothing was done.
    pub skipped_locked: bool,
    /// The userstore guard failed; nothing was read, written or reported.
    pub skipped_guard: bool,
    /// Local PAUSE file or remote `paused: true`.
    pub paused: bool,
    /// The local PAUSE file ended the pass before any network traffic.
    pub paused_locally: bool,
    pub downloaded: u32,
    /// Files already on the device with the right bytes, taken over into
    /// the state without any download.
    pub adopted: u32,
    pub pushed_states: u32,
    pub applied_states: u32,
    pub removed: u32,
    pub clippings_pushed: bool,
    pub errors: Vec<String>,
    /// Things deliberately not done, with a contract reason.
    pub skipped: Vec<(String, Skip)>,
    pub orphans: Vec<Orphan>,
    /// A stop request (SIGTERM/SIGINT) ended the pass early; state was
    /// saved, no status report was sent.
    pub interrupted: bool,
    /// The local PAUSE file appeared, or the userstore guard started
    /// failing, while the pass was running: it stopped at the next safe
    /// point, state was saved, nothing was acked or reported.
    pub halted: bool,
    /// The pass ran in `Mode::Frozen` (firmware changed, unknown manifest
    /// version): the daemon treats it like a pause and spawns nothing.
    pub frozen: bool,
    /// A Normal pass that started from a cleanly loaded state.json and ran
    /// to the end: the only kind whose `books` list the server may read as
    /// "this is everything on the device".
    pub books_complete: bool,
}

impl SyncReport {
    fn skip(&mut self, id: &str, reason: Skip) {
        if !self.skipped.iter().any(|(i, r)| i == id && *r == reason) {
            self.skipped.push((id.to_string(), reason));
        }
    }
}

/// Everything a pass needs from the environment, injectable for tests.
pub struct PassOptions {
    pub lock_paths: Vec<PathBuf>,
    /// The candidates of the sidecar lock (see `lock::acquire_sdr`).
    pub sdr_lock_paths: Vec<PathBuf>,
    /// The firmware string observed on this device.
    pub firmware: Option<String>,
    /// Run the userstore guard (it needs a real second device, which unit
    /// tests in a temp dir do not have).
    pub check_userstore: bool,
    /// Tests only: an extra stop predicate, looked at wherever the stop
    /// flag is (a stand-in for a signal landing at an exact point).
    pub stop_hook: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Tests only: the device number the guard treats as `/`'s (`None` =
    /// stat `/`), asked at every check so it can change mid-pass.
    pub root_dev: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// Tests only: stands in for appmgrd's `activeApp`, which is asked
    /// before an unfinished swap of reader positions is settled.
    pub foreground: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
}

impl PassOptions {
    pub fn real() -> PassOptions {
        PassOptions {
            lock_paths: lock::default_paths(),
            sdr_lock_paths: lock::sdr_paths(),
            firmware: device::firmware_version(),
            check_userstore: true,
            stop_hook: None,
            root_dev: None,
            foreground: None,
        }
    }
}

/// Why a running pass must stop at its next safe point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HaltReason {
    /// SIGTERM/SIGINT.
    Stop,
    /// The local PAUSE file appeared mid-pass.
    Pause,
    /// The userstore stopped looking mounted mid-pass.
    Guard,
}

/// Everything that can end a pass early, asked at every safe point: between
/// items and removals and right before each delete, rename and unpack. A
/// pass can run for an hour; the checks made once at its start are not
/// enough (a PAUSE file created meanwhile, a USB cable plugged in).
struct Halt<'a> {
    config: &'a Config,
    /// Where the sidecar lock lives. It travels with the halt checks because
    /// the same steps need both: every delete, rename and unpack of a
    /// sidecar is under that lock and right after a look at these.
    sdr_lock: &'a [PathBuf],
    check_userstore: bool,
    hook: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
    root_dev: Option<&'a (dyn Fn() -> u64 + Send + Sync)>,
    foreground: Option<&'a (dyn Fn() -> Option<String> + Send + Sync)>,
}

impl Halt<'_> {
    fn userstore(&self) -> Result<(), String> {
        match self.root_dev {
            Some(root_dev) => guard::userstore_check_against(self.config, root_dev()),
            None => guard::userstore_check(self.config),
        }
    }

    /// Which application is in front, by appmgrd (`None`: it did not say,
    /// or LIPC is off). It travels with the halt checks like the sidecar
    /// lock: an unfinished swap is settled only while the reader is not.
    fn foreground(&self, bound: Duration) -> Option<String> {
        match self.foreground {
            Some(stand_in) => stand_in(),
            None => lipc::active_app_within(self.config, bound),
        }
    }
}

impl<'a> Halt<'a> {
    fn new(config: &'a Config, options: &'a PassOptions) -> Halt<'a> {
        Halt {
            config,
            sdr_lock: &options.sdr_lock_paths,
            check_userstore: options.check_userstore,
            hook: options.stop_hook.as_deref(),
            root_dev: options.root_dev.as_deref(),
            foreground: options.foreground.as_deref(),
        }
    }

    fn reason(&self) -> Option<HaltReason> {
        if signals::stopping() || self.hook.is_some_and(|hook| hook()) {
            return Some(HaltReason::Stop);
        }
        if guard::locally_paused(self.config) {
            return Some(HaltReason::Pause);
        }
        if self.check_userstore {
            if let Err(reason) = self.userstore() {
                logln!("userstore guard: {reason}");
                return Some(HaltReason::Guard);
            }
        }
        None
    }

    fn now(&self) -> bool {
        self.reason().is_some()
    }
}

/// Takes the sidecar lock for one piece of local work on a book's sidecars.
/// The caller drops it before its next request.
fn sidecar_lock(halt: &Halt) -> Result<File, ApiError> {
    match lock::acquire_sdr(halt.sdr_lock, SDR_LOCK_WAIT) {
        SdrLock::Held(file) => Ok(file),
        SdrLock::Busy => Err(ApiError::Io(std::io::Error::other(
            "the sidecar lock stayed busy; the sidecar is left alone until the next pass",
        ))),
        SdrLock::Unavailable => Err(ApiError::Io(std::io::Error::other(
            "no usable sidecar lock file (/var/run, /tmp): sidecars are not touched unlocked",
        ))),
    }
}

/// What a step on a book's reading state starts from: an unfinished swap of
/// reader positions is finished or undone first, then the marks in the
/// state are made to follow the holder (`BookState::follow_holder`), so the
/// four live marks describe the sidecar that is live now. A swap that has
/// to wait for the book to be closed (or for the pause to end) comes back
/// as `Interrupted`: the step is skipped without an error and the next
/// pass tries again.
fn sidecars_of(
    config: &Config,
    halt: &Halt,
    state: &mut State,
    book_id: &str,
    book_path: &Path,
) -> Result<positions::Seen, ApiError> {
    let seen = positions::settled(
        config,
        halt.sdr_lock,
        SDR_LOCK_WAIT,
        &|| halt.now(),
        &|bound| halt.foreground(bound),
        book_id,
        book_path,
    )
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::Interrupted => ApiError::Interrupted,
        _ => ApiError::Io(error),
    })?;
    if let Some(book) = state.books.get_mut(book_id) {
        book.follow_holder(seen.holder.as_deref(), seen.first.as_deref());
    }
    Ok(seen)
}

pub fn run(config: &Config) -> Result<SyncReport, ApiError> {
    let outcome = run_pass(config, &PassOptions::real());
    lastsync::record(config, &outcome);
    outcome
}

/// `run_pass` with the lock file candidates injected, no userstore guard
/// and no firmware (tests).
#[cfg(test)]
fn run_with_lock(config: &Config, lock_paths: &[PathBuf]) -> Result<SyncReport, ApiError> {
    run_pass(
        config,
        &PassOptions {
            lock_paths: lock_paths.to_vec(),
            sdr_lock_paths: tests::sdr_locks(lock_paths),
            foreground: tests::browser_in_front(),
            firmware: None,
            check_userstore: false,
            stop_hook: None,
            root_dev: None,
        },
    )
}

fn run_pass(config: &Config, options: &PassOptions) -> Result<SyncReport, ApiError> {
    // Userstore guard, before anything: no state load, no writes, no
    // report, one log line, and NOT an error (so the daemon does not back
    // off as for a network failure).
    if options.check_userstore {
        let check = match options.root_dev.as_deref() {
            Some(root_dev) => guard::userstore_check_against(config, root_dev()),
            None => guard::userstore_check(config),
        };
        if let Err(reason) = check {
            logln!("userstore guard: {reason}; pass skipped");
            return Ok(SyncReport { skipped_guard: true, ..SyncReport::default() });
        }
    }
    // Local pause: before the lock, before any network.
    if guard::locally_paused(config) {
        logln!("paused: {} exists; pass skipped", guard::pause_file(config).display());
        return Ok(SyncReport { paused: true, paused_locally: true, ..SyncReport::default() });
    }

    // Held until this function returns. Taken before anything else: a pass
    // that can't have the lock must not read, write or delete anything.
    let _pass_lock: File = match lock::acquire(&options.lock_paths) {
        PassLock::Held(file) => file,
        PassLock::Busy => {
            logln!("another sync is running; skipping this pass");
            return Ok(SyncReport { skipped_locked: true, ..SyncReport::default() });
        }
        // Fail closed: without a lock a second process could interleave
        // deletes, renames and state.json writes with this one.
        PassLock::Unavailable => {
            // Not "busy": nothing will ever change, so it is a failed pass
            // (last-sync.txt, a non-zero exit, the daemon's backoff), not a
            // quiet skip that looks like another sync is running.
            logln!("no usable lock file (/var/run, /tmp); skipping this pass rather than run unlocked");
            return Err(ApiError::Io(std::io::Error::other(
                "no usable lock file (/var/run, /tmp): refusing to run unlocked",
            )));
        }
    };

    let started = Instant::now();
    let halt = Halt::new(config, options);
    places::take_back_all(config, &halt);
    let client = Client::new(config);
    let manifest = client.manifest()?;
    let (mut state, loaded_clean) = State::load_checked(&config.state_file);
    // What state.json holds right now. `None` = unknown (the primary file
    // was missing or corrupt), which forces the first save.
    let mut saved = loaded_clean.then(|| state.clone());
    let mut report = SyncReport::default();

    migrate_legacy_fingerprint(config, &mut state, options.firmware.as_deref());
    let (mode, mut record_firmware) = decide_mode(config, &manifest, &state, options.firmware.as_deref());
    let skew = manifest.clock_skew_secs(unix_now());
    let mut reader = ReaderStatus::default();

    match &mode {
        Mode::Normal => {
            if let Err(error) = run_actions(
                config, &client, &halt, &manifest, &mut state, &mut saved, &mut report, skew,
                &mut record_firmware,
            ) {
                // The userstore vanishing mid-pass takes the state file's
                // directory with it, so the save that follows a push fails.
                // That is the guard doing its job, not a failed pass: no
                // backoff, and what was lost (a watermark) is simply redone.
                if matches!(halt.reason(), Some(HaltReason::Guard)) {
                    logln!("pass ended by the userstore guard ({error}); unsaved progress is redone");
                    report.halted = true;
                    report.orphans = orphans(&state);
                    return Ok(report);
                }
                // Typically a state-save failure ("disk full"): still try
                // to tell the server why, then fail the pass.
                report.errors.push(format!("pass aborted: {error}"));
                maybe_record_firmware(config, &record_firmware, &state, &mut report);
                post_status_if_wanted(
                    config, &client, &state, &report, started, &manifest, options, reader, skew, false,
                );
                return Err(error);
            }
            // A stop request (or a PAUSE file, or a vanished userstore)
            // ends the pass here: state is saved, nothing further is
            // started, no report.
            if let Some(reason) = halt.reason() {
                match reason {
                    HaltReason::Stop => report.interrupted = true,
                    HaltReason::Pause | HaltReason::Guard => report.halted = true,
                }
                // A halted pass that delivered nothing is not "the first
                // successful pass"; and never write into a userstore the
                // guard just declared gone.
                if reason != HaltReason::Guard && !state.books.is_empty() {
                    maybe_record_firmware(config, &record_firmware, &state, &mut report);
                }
                report.orphans = orphans(&state);
                return Ok(report);
            }
            // Only a Normal pass that ran to the end, from a state.json that
            // loaded cleanly, may say "these are the books on the device".
            report.books_complete = loaded_clean;

            // Folio Home: refresh the offline cache from this very manifest
            // (HOME=1 only). A Normal pass only: paused and frozen passes
            // never reach here, so they create nothing.
            if config.home {
                crate::home_cache::refresh(config, &client, &|| halt.now(), &manifest, &state);
            }

            // Reader/experiment policy: the one step that reaches outside
            // the userstore, and only in a binary built with the
            // `hardening` feature. It runs only when the device opted in
            // AND the server sent a policy (see `reader_policy`); otherwise
            // nothing is touched — neither applied nor reverted — and the
            // status says "unknown". It goes before the report so the
            // status reflects reality.
            if let Some(policy) = reader_policy(config, manifest.device_settings) {
                reader = hardening::reconcile(policy, options.firmware.as_deref());
            }

            // First successful real pass: remember the firmware.
            maybe_record_firmware(config, &record_firmware, &state, &mut report);
        }
        Mode::Paused => {
            logln!("paused by the server: only the status report is sent");
            report.paused = true;
        }
        Mode::Frozen(message) => {
            logln!("{message}");
            report.frozen = true;
            report.errors.push(message.clone());
        }
    }
    report.orphans = orphans(&state);

    // Telemetry last, so the report covers this whole pass.
    let lipc_ok = mode.writes_allowed();
    if post_status_if_wanted(
        config, &client, &state, &report, started, &manifest, options, reader, skew, lipc_ok,
    ) {
        report.skipped_guard = true;
    }

    Ok(report)
}

/// A fingerprint that only exists in state.json (kindled <= 0.3.0) moves into
/// `firmware.accepted` once. The value is carried over unchanged (nothing is
/// re-read from the device, so a firmware change is still caught), and
/// state.json forgets it with its next save. A failed write changes nothing:
/// the legacy value keeps being honoured and the move is retried next pass.
fn migrate_legacy_fingerprint(config: &Config, state: &mut State, observed: Option<&str>) {
    if let guard::Fingerprint::Known { value, legacy: true } = guard::fingerprint(config, state, observed) {
        match crate::state::write_firmware_file(&guard::firmware_file(config), &value) {
            Ok(()) => {
                logln!(
                    "firmware fingerprint {value:?} moved from state.json to {}",
                    guard::firmware_file(config).display()
                );
                state.firmware = None;
            }
            Err(error) => logln!("could not move the firmware fingerprint to its own file: {error}"),
        }
    }
}

/// Writes `firmware.accepted` when no fingerprint exists anywhere. Normally
/// only after a pass without errors; a pass that has errors but already
/// delivered books records it too, because a state with books and no
/// fingerprint file reads as "fingerprint lost" and would freeze the daemon.
fn maybe_record_firmware(
    config: &Config,
    record: &Option<String>,
    state: &State,
    report: &mut SyncReport,
) {
    let Some(firmware) = record else { return };
    if !report.errors.is_empty() && state.books.is_empty() {
        return;
    }
    match crate::state::write_firmware_file(&guard::firmware_file(config), firmware) {
        Ok(()) => logln!("recorded firmware fingerprint {firmware:?}"),
        Err(error) => {
            logln!("could not record the firmware fingerprint: {error}");
            if !state.books.is_empty() {
                report.errors.push(format!(
                    "could not record the firmware fingerprint ({error}); the next pass will \
                     ask for `kindled accept-firmware`"
                ));
            }
        }
    }
}

/// The status report. Best-effort: an old server without the endpoint must
/// not fail the sync. Guarded again: if the userstore vanished mid-pass,
/// report nothing. Returns true when the userstore guard stopped the report.
#[allow(clippy::too_many_arguments)]
fn post_status_if_wanted(
    config: &Config,
    client: &Client,
    state: &State,
    report: &SyncReport,
    started: Instant,
    manifest: &Manifest,
    options: &PassOptions,
    reader: ReaderStatus,
    skew: Option<i64>,
    lipc_ok: bool,
) -> bool {
    let Some(url) = &manifest.status_url else {
        return false;
    };
    if options.check_userstore {
        let check = match options.root_dev.as_deref() {
            Some(root_dev) => guard::userstore_check_against(config, root_dev()),
            None => guard::userstore_check(config),
        };
        if let Err(reason) = check {
            logln!("userstore guard: {reason}; status report skipped");
            return true;
        }
    }
    if let Err(error) = post_status(config, client, state, report, started, url, reader, skew, lipc_ok) {
        logln!("status report failed: {error}");
    }
    false
}

/// Which manifest entries (by index) must be left completely alone because
/// they would write or delete the same file — or the same `.sdr` / `.part`
/// stem — as an entry that comes first.
#[derive(Debug, Default)]
pub struct Collisions {
    pub items: HashSet<usize>,
    pub removals: HashSet<usize>,
}

/// The two names a file claims: its own path and its sidecar's. Compared
/// case-insensitively (the userstore is a FAT-style filesystem). A
/// download's partial file is named after the full file name, so claiming
/// the file claims it too.
fn claim_keys(path: &Path) -> [String; 2] {
    [
        path.to_string_lossy().to_lowercase(),
        sdr::sdr_dir_for(path).to_string_lossy().to_lowercase(),
    ]
}

/// Detects, before anything is done, entries that map to the same
/// destination path or sidecar stem. Priority: every book we track whose
/// file exists, whether the manifest still lists it or not (the file on the
/// device is a fact; an item that wants its path must wait until the holder
/// has moved away), then the items in manifest order, then the removals.
/// Only the first claimant is synced.
pub fn collisions(config: &Config, manifest: &Manifest, state: &State) -> Collisions {
    // key -> (owner id, claimed by an item)
    let mut claims: HashMap<String, (String, bool)> = HashMap::new();
    let delivered: HashSet<&str> = manifest.items.iter().map(|item| item.id.as_str()).collect();

    let mut held: Vec<(&String, &BookState)> =
        state.books.iter().filter(|(_, book)| book.path.exists()).collect();
    held.sort_by(|a, b| a.0.cmp(b.0));
    for (id, book) in held {
        let by_item = delivered.contains(id.as_str());
        for key in claim_keys(&book.path) {
            claims.entry(key).or_insert((id.clone(), by_item));
        }
    }

    let mut found = Collisions::default();
    for (index, item) in manifest.items.iter().enumerate() {
        let Some(destination) = contained_join(&config.document_dir, &item.filename) else {
            continue; // unsafe name: refused later, claims nothing
        };
        let keys = claim_keys(&destination);
        let taken = keys
            .iter()
            .any(|key| claims.get(key).is_some_and(|(owner, _)| *owner != item.id));
        if taken {
            found.items.insert(index);
        } else {
            for key in keys {
                claims.entry(key).or_insert((item.id.clone(), true));
            }
        }
    }
    for (index, removal) in manifest.removals.iter().enumerate() {
        let Some(path) = removal_target(config, state, removal) else {
            continue;
        };
        let keys = claim_keys(&path);
        let taken = keys.iter().any(|key| {
            claims.get(key).is_some_and(|(owner, by_item)| *by_item || *owner != removal.id)
        });
        if taken {
            found.removals.insert(index);
        } else {
            for key in keys {
                claims.entry(key).or_insert((removal.id.clone(), false));
            }
        }
    }
    found
}

/// Is this tracked book about to be replaced under a different file stem?
/// Its old sidecar then goes away, and the replacement pushes it first
/// (`push_before_discard`): phase 1 leaves the live sidecar to it and
/// pushes only the sidecars put aside, which stay.
pub(crate) fn leaves_its_sidecar(config: &Config, state: &State, item: &ManifestItem) -> bool {
    let Some(book) = state.books.get(&item.id) else {
        return false;
    };
    let Some(destination) = contained_join(&config.document_dir, &item.filename) else {
        return false;
    };
    !same_file(&book.path, &destination)
        && sdr::sdr_dir_for(&book.path) != sdr::sdr_dir_for(&destination)
        && matches!(
            download_plan(config, Some(book), item, &destination),
            DownloadPlan::Download { .. }
        )
}

/// The write actions of a normal pass, in two phases:
///
///  1. LIGHT — reading state (and covers) of every book we already track
///     whose file is on the device, then clippings. Small requests that must
///     never wait behind a big download or be skipped because a download was
///     deferred (low space, AUTO_DOWNLOAD=0).
///  2. HEAVY — downloads, replacements and adoptions, then removals.
///
/// The one status report follows in `run_pass`.
#[allow(clippy::too_many_arguments)]
fn run_actions(
    config: &Config,
    client: &Client,
    halt: &Halt,
    manifest: &Manifest,
    state: &mut State,
    saved: &mut Option<State>,
    report: &mut SyncReport,
    skew: Option<i64>,
    record: &mut Option<String>,
) -> Result<(), ApiError> {
    // The manifest fetch came first; a PAUSE since then means no sweep.
    if halt.now() {
        return Ok(());
    }
    // A replacement an earlier pass did not finish: what of it is on the disk
    // has to be known before any sidecar is sent or any book touched.
    let unfinished = places::settle(config, halt, state);
    save_tracked(config, record, state, saved)?;
    unfinished.saved(config);
    let swept = sdr::sweep_stale_scratch(&config.document_dir, SCRATCH_MAX_AGE);
    if swept > 0 {
        logln!("removed {swept} stale sidecar scratch dir(s)");
    }
    let claimed: HashSet<PathBuf> = manifest
        .items
        .iter()
        .filter_map(|item| contained_join(&config.document_dir, &item.filename))
        .map(|destination| api::partial_path(&destination))
        .collect();
    let swept = sweep_partials(&config.document_dir, &claimed, PARTIAL_MAX_AGE);
    if swept > 0 {
        logln!("removed {swept} stale partial download(s) no manifest item claims");
    }

    let apply_ok = clock_ok(skew);
    if let Some(secs) = skew {
        if !apply_ok {
            logln!(
                "device clock is {secs}s off the server's (limit {CLOCK_SKEW_LIMIT_SECS}s): \
                 server reading state is not applied this pass"
            );
        } else if secs.abs() >= 30 {
            // Small drift is normal and would put a line in the log on every
            // pass of an idle daemon.
            logln!("clock skew vs server: {secs}s");
        }
    }

    // A tracked orphan that is byte-for-byte a new item's book, under the
    // very name that item wants, is that item's book: re-adopted before the
    // collision check, so it does not block the name forever.
    for (orphan_id, item_id) in readoptions(config, manifest, state) {
        // What the book keeps under reader positions goes with it, first:
        // a book that got its new id without it would have its live sidecar
        // pushed under nobody's name.
        if let Err(error) = carry_positions(config, halt, &orphan_id, &item_id) {
            logln!(
                "not re-adopting the orphaned book {orphan_id} as {item_id}: its reader \
                 positions could not follow ({error})"
            );
            continue;
        }
        logln!(
            "re-adopting the orphaned book {orphan_id} as {item_id}: same name, size and sha256, \
             nothing downloaded or deleted"
        );
        report.adopted += u32::from(apply_readoption(state, &orphan_id, &item_id));
    }

    let mut clashes = collisions(config, manifest, state);
    for &index in &clashes.items {
        let item = &manifest.items[index];
        logln!(
            "skipping {:?} ({}): another entry already uses its file name or sidecar name",
            item.title, item.filename
        );
        report.skip(&item.id, Skip::FilenameCollision);
    }
    for &index in &clashes.removals {
        let removal = &manifest.removals[index];
        logln!(
            "not removing {:?}: another entry in this manifest uses that file name or sidecar name",
            removal.filename
        );
        report.skip(&removal.id, Skip::FilenameCollision);
    }

    // A book whose unfinished replacement has to wait is left alone too.
    for (index, item) in manifest.items.iter().enumerate() {
        if unfinished.waits.contains(&item.id) {
            clashes.items.insert(index);
            report.skip(&item.id, Skip::BookInUse);
        }
    }
    for (index, removal) in manifest.removals.iter().enumerate() {
        if unfinished.waits.contains(&removal.id) {
            clashes.removals.insert(index);
            report.skip(&removal.id, Skip::BookInUse);
        }
    }

    // Reader positions in force: every owned book gets its slot now, so
    // that the sidecar beside it stays its owner's from here on.
    name_owners(config, halt, manifest, state, &clashes);

    // ---- phase 1: light ----
    // Listed again means not an orphan, whatever else went wrong this pass.
    clear_listed_orphans(state, manifest);
    let mut synced: HashSet<&str> = HashSet::new();
    for (index, item) in manifest.items.iter().enumerate() {
        if halt.now() {
            break;
        }
        if clashes.items.contains(&index) {
            continue;
        }
        let present = state.books.get(&item.id).is_some_and(|book| {
            book.path.exists() && is_contained(&config.document_dir, &book.path)
        });
        if !present {
            continue;
        }
        let light = if leaves_its_sidecar(config, state, item) {
            // The live sidecar goes with the old file after its own final
            // push. The ones put aside stay, and their pushes do not wait
            // for a download that may fail pass after pass.
            push_put_aside(config, client, halt, state, item, report)
        } else {
            synced.insert(item.id.as_str());
            finish_item(config, client, halt, state, item, report, apply_ok)
        };
        match light {
            Ok(()) | Err(ApiError::Interrupted) => {}
            Err(error) => report.errors.push(format!("{} ({}): {error}", item.title, item.id)),
        }
        save_tracked(config, record, state, saved)?;
    }

    if halt.now() {
        return save_tracked(config, record, state, saved).map_err(ApiError::from);
    }
    if let (Some(url), true) = (&manifest.clippings_url, config.clippings) {
        match push_clippings(config, client, state, url) {
            Ok(pushed) => report.clippings_pushed = pushed,
            Err(error) => report.errors.push(format!("clippings: {error}")),
        }
    }
    if let (Some(url), true) = (&manifest.vocabulary_url, config.vocabulary && !halt.now()) {
        if let Err(error) = vocabulary::push(config, client, state, url) {
            report.errors.push(format!("vocabulary: {error}"));
        }
    }
    save_tracked(config, record, state, saved)?;

    // ---- phase 2: heavy ----
    // The stop flag is looked at between items (and inside the download),
    // never inside `download_item`'s delete + rename or a sidecar unpack.
    for (index, item) in manifest.items.iter().enumerate() {
        if halt.now() {
            break;
        }
        if clashes.items.contains(&index) {
            continue;
        }
        let sdr_before = state.books.get(&item.id).map(|book| sdr::sdr_dir_for(&book.path));
        let readers = manifest.readers.as_slice();
        let downloaded = report.downloaded;
        let result = place_item(config, client, halt, state, item, readers, report).and_then(|placed| {
            if !placed {
                return Ok(());
            }
            // A new or adopted book still owes its cover and reading state; a
            // replaced one only when its sidecar moved to a new stem.
            let sdr_after = state.books.get(&item.id).map(|book| sdr::sdr_dir_for(&book.path));
            if synced.contains(item.id.as_str()) && sdr_before == sdr_after {
                return Ok(());
            }
            finish_item(config, client, halt, state, item, report, apply_ok)
        });
        match result {
            Ok(()) => {}
            // A stop request mid-download: the partial stays for the next
            // pass; not an error.
            Err(ApiError::Interrupted) => {}
            Err(error) => report.errors.push(format!("{} ({}): {error}", item.title, item.id)),
        }
        // Persist after every item that changed something; the Kindle may
        // sleep or lose wifi.
        save_tracked(config, record, state, saved)?;
        if report.downloaded != downloaded {
            #[cfg(test)]
            places::cut::here();
            places::finished(config, state, &item.id);
        }
    }

    for (index, removal) in manifest.removals.iter().enumerate() {
        if halt.now() {
            break;
        }
        if clashes.removals.contains(&index) {
            continue;
        }
        match process_removal(config, client, halt, state, removal, report) {
            Ok(true) => report.removed += 1,
            Ok(false) | Err(ApiError::Interrupted) => {}
            Err(error) => report
                .errors
                .push(format!("removal {} ({}): {error}", removal.filename, removal.id)),
        }
        save_tracked(config, record, state, saved)?;
    }

    // A complete, successful pass is the only time a book can be called an
    // orphan: anything less (errors, a stop request) may simply not have
    // got to it.
    if report.errors.is_empty() && !halt.now() {
        mark_orphans(state, manifest);
    }

    // Covers the clippings watermark, and a state that was recovered from
    // the backup (or started blank) but saw no change this pass.
    save_tracked(config, record, state, saved)?;
    Ok(())
}

/// Reader positions: a tracked book that has an owner and no slot gets the
/// slot `{holder: owner, first: owner}` (`positions::name_owner`: under the
/// sidecar lock, nothing is moved). "Whose bookmark was the one that was
/// there" is thereby fixed when reader positions come into force, and not
/// when the book is first opened: a book given to another reader later
/// (the catalog's "Make it mine") does not hand the old owner's bookmark to
/// the new one. A shared book gets no slot here: the first reader to open
/// it takes what is there. A failure is logged and tried again next pass.
fn name_owners(
    config: &Config,
    halt: &Halt,
    manifest: &Manifest,
    state: &State,
    clashes: &Collisions,
) {
    for (index, item) in manifest.items.iter().enumerate() {
        if clashes.items.contains(&index) || !state.books.contains_key(&item.id) {
            continue;
        }
        let Some(owner) = owner_to_name(config, manifest, item) else {
            continue;
        };
        let named = positions::name_owner(
            config,
            halt.sdr_lock,
            SDR_LOCK_WAIT,
            &|| halt.now(),
            &item.id,
            owner,
        );
        if let Err(error) = named {
            logln!("positions: {:?} got no slot this pass: {error}", item.title);
        }
    }
}

/// The reader a pass names holder of `item`'s live sidecar, when it does:
/// reader positions are in force (by the readers this manifest lists, the
/// ones the cache will hold and the pages count), the item has an owner
/// who is one of them, and the book has no slot yet. Shared with the
/// dry-run.
pub fn owner_to_name<'a>(
    config: &Config,
    manifest: &'a Manifest,
    item: &'a ManifestItem,
) -> Option<&'a str> {
    if !positions::in_force(config, manifest.readers.len()) {
        return None;
    }
    let owner = item
        .home
        .as_ref()
        .and_then(|home| home.reader.as_deref())
        .filter(|owner| manifest.readers.iter().any(|reader| reader.id == *owner))?;
    (positions::slot_state(config, &item.id) == positions::SlotState::Absent).then_some(owner)
}

/// Tracked orphans to hand over to a new item, as `(orphan id, item id)`:
/// the orphan's file is exactly the destination the item wants and is
/// byte-for-byte the item's book (recorded sha256 AND the file's real size
/// and hash). The item must have no state entry of its own, and each orphan
/// and item is used once. Any other orphan collision stays a
/// `filename_collision` skip. Read-only apart from hashing; shared with the
/// dry-run.
pub fn readoptions(config: &Config, manifest: &Manifest, state: &State) -> Vec<(String, String)> {
    let listed = listed_ids(manifest);
    let mut orphan_ids: Vec<&String> = state
        .books
        .iter()
        .filter(|(id, book)| book.orphan && !listed.contains(id.as_str()))
        .map(|(id, _)| id)
        .collect();
    orphan_ids.sort();
    let mut taken: HashSet<&str> = HashSet::new();
    let mut found = Vec::new();
    for item in &manifest.items {
        if state.books.contains_key(&item.id) {
            continue;
        }
        let Some(destination) = contained_join(&config.document_dir, &item.filename) else {
            continue;
        };
        let orphan = orphan_ids.iter().find(|id| {
            let book = &state.books[id.as_str()];
            !taken.contains(id.as_str())
                && book.path == destination
                && book.sha256.eq_ignore_ascii_case(&item.sha256)
                && adoptable(None, item, &destination)
        });
        if let Some(id) = orphan {
            taken.insert(id.as_str());
            found.push(((*id).clone(), item.id.clone()));
        }
    }
    found
}

/// Moves the orphan's state entry to the item's id. The file, its sidecar
/// and cover stay where they are. The reading-state watermarks start over: the
/// server holds no reading state for the new id yet, so the sidecar is pushed
/// to it on this pass, and so is every sidecar put aside. Returns false when
/// the orphan is gone.
fn apply_readoption(state: &mut State, orphan_id: &str, item_id: &str) -> bool {
    let Some(mut book) = state.books.remove(orphan_id) else {
        return false;
    };
    book.orphan = false;
    book.set_marks(Marks::default());
    book.slots.clear();
    state.books.insert(item_id.to_string(), book);
    true
}

/// The directory a re-adopted book has under `<base>/positions` moves to
/// its new id (the slot and the sidecars put aside). A book without one
/// costs one `stat` and no lock.
fn carry_positions(
    config: &Config,
    halt: &Halt,
    orphan_id: &str,
    item_id: &str,
) -> Result<(), ApiError> {
    let has_some = positions::book_dir(config, orphan_id).is_some_and(|dir| still_there(&dir));
    if !has_some {
        return Ok(());
    }
    let _lock = sidecar_lock(halt)?;
    if halt.now() {
        return Err(ApiError::Interrupted);
    }
    positions::move_book(config, orphan_id, item_id).map_err(ApiError::from)
}

/// `apply_readoption` for every pair (the dry-run applies it to a copy).
pub fn apply_readoptions(state: &mut State, pairs: &[(String, String)]) {
    for (orphan_id, item_id) in pairs {
        apply_readoption(state, orphan_id, item_id);
    }
}

/// The ids the manifest lists, as an item or as a removal.
fn listed_ids(manifest: &Manifest) -> HashSet<&str> {
    manifest
        .items
        .iter()
        .map(|item| item.id.as_str())
        .chain(manifest.removals.iter().map(|removal| removal.id.as_str()))
        .collect()
}

/// Flags every tracked book the manifest lists neither as an item nor as a
/// removal as an orphan. Only called after a complete, successful,
/// non-paused pass (setting the flag needs certainty that nothing was
/// skipped by accident). Nothing is ever deleted for it.
fn mark_orphans(state: &mut State, manifest: &Manifest) {
    let known = listed_ids(manifest);
    for (id, book) in state.books.iter_mut() {
        book.orphan = !known.contains(id.as_str());
    }
}

/// Clears the orphan flag of every book the manifest lists again. Unlike
/// setting it, this is safe on every pass whatever the errors: being listed
/// is the fact, and a stale flag would keep the book out of the status
/// report's `books`.
fn clear_listed_orphans(state: &mut State, manifest: &Manifest) {
    let known = listed_ids(manifest);
    for (id, book) in state.books.iter_mut() {
        if known.contains(id.as_str()) {
            book.orphan = false;
        }
    }
}

/// The orphans still on disk (capped, sorted by id), for the report.
fn orphans(state: &State) -> Vec<Orphan> {
    let mut found: Vec<Orphan> = state
        .books
        .iter()
        .filter(|(_, book)| book.orphan && book.path.exists())
        .map(|(id, book)| Orphan {
            id: id.clone(),
            filename: book
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        })
        .collect();
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found.truncate(MAX_ORPHANS);
    found
}

/// Deletes partial downloads (`api::is_partial_name`: a hidden
/// `.<name>.kindled-part` file only this daemon creates) in `dir` that are
/// not in `claimed` and have not been written for `max_age`. Returns how
/// many went. Only plain files directly inside `dir`, matched by name.
fn sweep_partials(dir: &Path, claimed: &HashSet<PathBuf>, max_age: Duration) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let named = entry.file_name().to_str().is_some_and(api::is_partial_name);
        if !named || claimed.contains(&path) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let age = meta
            .modified()
            .ok()
            .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok());
        // An unreadable or future mtime counts as fresh: when in doubt, keep.
        if meta.is_file() && age.is_some_and(|age| age >= max_age) && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The policy to hand to `hardening::reconcile`, or `None` for "leave the
/// device alone". Both gates must be open: `HARDENING=1` in the device's
/// own config, and a `device_settings` object in the manifest. The server
/// alone can never switch this on. (In a build without the `hardening`
/// feature `reconcile` is an inert stub that only logs.)
fn reader_policy(config: &Config, settings: Option<DeviceSettings>) -> Option<hardening::Policy> {
    if !config.hardening {
        return None;
    }
    settings.map(|settings| hardening::Policy {
        modern_reader: settings.modern_reader,
        freeze_experiments: settings.freeze_experiments,
    })
}

/// Writes state.json only when `state` differs from what is already on
/// disk (`saved`), instead of rewriting it (and its backup) for every
/// manifest entry on every pass. `saved == None` means "unknown" and
/// always saves.
fn save_if_changed(state: &State, saved: &mut Option<State>, path: &Path) -> std::io::Result<()> {
    if saved.as_ref() == Some(state) {
        return Ok(());
    }
    state.save(path)?;
    *saved = Some(state.clone());
    Ok(())
}

/// `save_if_changed`, but the firmware fingerprint goes to disk first when
/// this save is the one that starts tracking a book and no fingerprint
/// exists yet. "Books in state.json" then always implies "firmware.accepted
/// exists", even when the pass dies (kill, reboot, power) before its end;
/// otherwise a healthy first install would read as "fingerprint lost". File
/// first, state second: a failed write aborts the pass before the book is
/// tracked (the next pass adopts the file by its hash).
fn save_tracked(
    config: &Config,
    record: &mut Option<String>,
    state: &State,
    saved: &mut Option<State>,
) -> std::io::Result<()> {
    if saved.as_ref() != Some(state) && !state.books.is_empty() {
        if let Some(firmware) = record.as_deref() {
            crate::state::write_firmware_file(&guard::firmware_file(config), firmware)?;
            logln!("recorded firmware fingerprint {firmware:?}");
            *record = None;
        }
    }
    save_if_changed(state, saved, &config.state_file)?;
    // A book sent from the catalog that is now tracked has arrived: the
    // fast-probe hold ends here, not at the next page draw.
    crate::catalog::arrived(&|id| state.books.contains_key(id));
    Ok(())
}

/// Room for `need` more bytes on the filesystem holding `dir` while still
/// leaving MIN_FREE_MB free. `reclaim` is what replacing an existing file
/// gives back. Fail-closed: a failing statvfs means no room.
pub(crate) fn has_room(config: &Config, dir: &Path, need: u64, reclaim: u64) -> bool {
    let Some(free) = guard::nearest_existing(dir).and_then(|d| device::free_bytes(&d)) else {
        return false;
    };
    free.saturating_add(reclaim) >= need.saturating_add(config.min_free_bytes())
}

/// Which sidecar of a book a bundle is packed from, and so under whose name
/// it is pushed.
#[derive(Debug, Clone, Copy)]
enum Whose<'a> {
    /// The live one. Its holder, as far as the book had one when the push
    /// was planned: `None` is a book without reader positions, pushed
    /// without a name.
    Live(Option<&'a str>),
    /// The one put aside for this reader.
    Aside(&'a str),
}

impl<'a> Whose<'a> {
    /// The reader the bundle goes to the server for.
    fn reader(self) -> Option<&'a str> {
        match self {
            Whose::Live(holder) => holder,
            Whose::Aside(reader) => Some(reader),
        }
    }
}

/// How packing a sidecar for an upload ended.
enum Packed {
    Bundle(Vec<u8>),
    /// Over the bundle cap.
    TooLarge,
    /// A write landed while it was being packed: the snapshot is suspect.
    Changed,
    /// Folio Home swapped the book's sidecars since the push was planned:
    /// the directory is no longer (or not certainly) the sidecar of the
    /// reader it was planned for.
    Moved,
}

/// Packs `sdr_dir`, whose newest content mtime was `local` when the push was
/// planned. Under ONE hold of the sidecar lock it is first checked that the
/// directory still is `whose` sidecar (the live one with the same holder; a
/// reader's still put aside) and then packed, so a swap can neither slip
/// between the two nor put another reader's bytes under this name. The lock
/// is released before the caller uploads.
fn pack_sidecar(
    config: &Config,
    halt: &Halt,
    book_id: &str,
    sdr_dir: &Path,
    local: u64,
    whose: Whose,
) -> Result<Packed, ApiError> {
    let _lock = sidecar_lock(halt)?;
    let now = positions::current(config, book_id);
    let still = now.is_some_and(|seen| match whose {
        Whose::Live(holder) => seen.holder.as_deref() == holder,
        Whose::Aside(reader) => seen.aside.iter().any(|(id, _)| id == reader),
    });
    if !still {
        return Ok(Packed::Moved);
    }
    let Some(bundle) = sdr::pack(sdr_dir, sdr::MAX_BUNDLE_BYTES)? else {
        return Ok(Packed::TooLarge);
    };
    // A write that landed while we were packing makes the snapshot suspect,
    // and `local` stale: advance no watermark on it.
    if sdr::latest_mtime(sdr_dir) != Some(local) {
        return Ok(Packed::Changed);
    }
    Ok(Packed::Bundle(bundle))
}

/// Uploads `sdr_dir`, a sidecar of `book`, when it holds reading state newer
/// than both of its watermarks (`marks`) — the last chance before the sidecar
/// is deleted. Returns the pushed mtime, or `None` when there was nothing to
/// push (or SDR_PUSH is off).
///
/// A 404 means the server no longer knows this book/delivery, and its own
/// 422 "unknown reader" that it no longer knows the reader the sidecar
/// belongs to (the live one's holder, or the reader one was put aside for):
/// nothing can be saved there now or later, so either is logged and treated
/// as "nothing to push", and the removal or replacement goes on. This is
/// the one place where that 422 lets a sidecar go; on an ordinary pass it is
/// a definitive rejection that waits for the sidecar to change. Any other
/// failure is returned and the caller must NOT delete the sidecar —
/// including a sidecar over the bundle cap, one that changed while it was
/// being packed and one that changed hands meanwhile: the retry comes next
/// pass.
#[allow(clippy::too_many_arguments)]
fn push_before_discard(
    config: &Config,
    client: &Client,
    halt: &Halt,
    book_id: &str,
    sdr_dir: &Path,
    book: &BookState,
    marks: &Marks,
    whose: Whose,
) -> Result<Option<u64>, ApiError> {
    if !config.sdr_push {
        return Ok(None);
    }
    let Some(local) = sdr::latest_mtime(sdr_dir) else {
        return Ok(None);
    };
    if local <= marks.pushed_sdr_mtime || local <= marks.applied_sdr_mtime {
        return Ok(None);
    }
    let bundle = match pack_sidecar(config, halt, book_id, sdr_dir, local, whose)? {
        Packed::Bundle(bundle) => bundle,
        Packed::TooLarge => {
            return Err(ApiError::TooLarge(format!(
                "{} is over the {} byte bundle cap, so its reading state cannot be saved first",
                sdr_dir.display(),
                sdr::MAX_BUNDLE_BYTES
            )))
        }
        Packed::Changed => {
            return Err(ApiError::Io(std::io::Error::other(format!(
                "{} changed while it was being packed",
                sdr_dir.display()
            ))))
        }
        Packed::Moved => {
            return Err(ApiError::Io(std::io::Error::other(format!(
                "{} changed hands (the book was opened by another reader) before it was packed",
                sdr_dir.display()
            ))))
        }
    };
    let text = places::upload_text(config, book_id, book, sdr_dir, local, whose.reader());
    match client.push_reading_state(book_id, &bundle, local, whose.reader(), &text) {
        Ok(()) => Ok(Some(local)),
        Err(error) if error.is_not_found() => {
            logln!(
                "server no longer accepts reading state for {book_id} (404); \
                 discarding {} without a final push",
                sdr_dir.display()
            );
            Ok(None)
        }
        Err(ApiError::UnknownReader(_)) => {
            logln!(
                "the server no longer knows reader {} (422): {} of {book_id} cannot be saved \
                 there and is discarded without a final push",
                whose.reader().unwrap_or("-"),
                sdr_dir.display()
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// The final push of every sidecar a book has: the live one under its
/// holder's name, then each one put aside under its reader's. What reached
/// the server is recorded in `book`'s marks as it goes. Returns how many
/// were pushed and the first failure, at which it stops: nothing of the
/// book may be deleted then. A sidecar the server will never take (its 404
/// for the book, its 422 for a reader it no longer knows) is no failure:
/// see `push_before_discard`.
fn push_all_before_discard(
    config: &Config,
    client: &Client,
    halt: &Halt,
    book_id: &str,
    sdr_dir: &Path,
    seen: &positions::Seen,
    book: &mut BookState,
) -> (u32, Result<(), ApiError>) {
    let mut pushed = 0;
    let live = Whose::Live(seen.holder.as_deref());
    match push_before_discard(config, client, halt, book_id, sdr_dir, book, &book.marks(), live) {
        Ok(Some(mtime)) => {
            book.pushed_sdr_mtime = mtime;
            pushed += 1;
        }
        Ok(None) => {}
        Err(error) => return (pushed, Err(error)),
    }
    for (reader, _) in &seen.aside {
        let Some(dir) = positions::stash_dir(config, book_id, reader) else {
            continue;
        };
        let marks = book.slots.get(reader).copied().unwrap_or_default();
        let aside = Whose::Aside(reader);
        match push_before_discard(config, client, halt, book_id, &dir, book, &marks, aside) {
            Ok(Some(mtime)) => {
                book.slots.entry(reader.clone()).or_default().pushed_sdr_mtime = mtime;
                pushed += 1;
            }
            Ok(None) => {}
            Err(error) => return (pushed, Err(error)),
        }
    }
    (pushed, Ok(()))
}

/// The file a removal would delete: the path recorded at download time
/// (the server may have renamed the deliverable since), as long as it is a
/// plain file inside DOCUMENT_DIR. Unknown id, or a recorded path that
/// fails the containment check: fall back to the manifest's filename — the
/// delete is never skipped just because state.json has no entry. `None`
/// means the name is unsafe.
pub fn removal_target(config: &Config, state: &State, removal: &Removal) -> Option<PathBuf> {
    let recorded = state
        .books
        .get(&removal.id)
        .map(|book| book.path.clone())
        .filter(|path| is_contained(&config.document_dir, path));
    recorded.or_else(|| contained_join(&config.document_dir, &removal.filename))
}

/// Remove a file; "already gone" is success, any other failure is not.
fn remove_file_strict(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn remove_dir_strict(path: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn still_there(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// No sidecar at `path`: nothing at all, or the empty folder the Kindle's
/// indexer makes beside a book.
fn no_sidecar(path: &Path) -> bool {
    !still_there(path) || sdr::is_empty_dir(path)
}

/// Delete a book (plus sidecar and any installed thumbnail) at the
/// server's request, then ack so the delivery row is closed out. Newer
/// local reading state is pushed first — finishing position survives the
/// eviction on the server. Under reader positions that is every reader's:
/// each sidecar put aside gets the same final push as the live one, and
/// only when all of them went through is anything deleted; the book's
/// directory under `<base>/positions` then goes with it.
///
/// The ack and the state pruning happen only when the book file AND its
/// sidecars are really gone ("already absent" counts; a failed delete does
/// not): otherwise the error is returned, nothing is acked and the removal
/// retries next pass.
///
/// `Ok(true)` removed, `Ok(false)` deliberately skipped (recorded in the
/// report).
fn process_removal(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    removal: &Removal,
    report: &mut SyncReport,
) -> Result<bool, ApiError> {
    let Some(path) = removal_target(config, state, removal) else {
        logln!(
            "refusing removal for unsafe filename {:?} (must be a plain name under {})",
            removal.filename,
            config.document_dir.display()
        );
        report.skip(&removal.id, Skip::UnsafePath);
        return Err(ApiError::UnsafePath(removal.filename.clone()));
    };
    if !config.removals {
        report.skip(&removal.id, Skip::RemovalsOff);
        return Ok(false);
    }
    let sdr_dir = sdr::sdr_dir_for(&path);
    let seen = sidecars_of(config, halt, state, &removal.id, &path)?;

    // An id the state does not know (state.json lost, or the book was never
    // ours): still try the final push, against default watermarks, so
    // reading state that never reached the server is not deleted with the
    // sidecar.
    let mut book_state = state.books.get(&removal.id).cloned().unwrap_or_default();
    // What the final pushes recorded goes back into the state of a tracked
    // book, so a removal that is retried does not upload the same bytes again.
    let keep_marks = |state: &mut State, pushed: &BookState| {
        if let Some(book) = state.books.get_mut(&removal.id) {
            book.set_marks(pushed.marks());
            book.slots.clone_from(&pushed.slots);
        }
    };

    if in_use(config, &removal.id, &sdr_dir) {
        // Open in the reader, as far as we can tell: leave it, but get its
        // reading state to the server.
        logln!(
            "not removing {}: its reading state changed, or Folio Home opened it, within the \
             last {}s (book in use); will retry",
            path.display(),
            config.book_in_use_secs
        );
        let (pushed, outcome) = push_all_before_discard(
            config, client, halt, &removal.id, &sdr_dir, &seen, &mut book_state,
        );
        report.pushed_states += pushed;
        keep_marks(state, &book_state);
        if let Err(error) = outcome {
            logln!("push of the in-use book's state failed: {error}");
        }
        report.skip(&removal.id, Skip::BookInUse);
        return Ok(false);
    }

    // Any failure but a 404 aborts here, before anything is deleted; the
    // removal stays in the manifest and is retried next pass. That holds for
    // every sidecar put aside as much as for the live one.
    let (_, outcome) = push_all_before_discard(
        config, client, halt, &removal.id, &sdr_dir, &seen, &mut book_state,
    );
    keep_marks(state, &book_state);
    outcome?;

    {
        let _lock = sidecar_lock(halt)?;
        // Last safe point before anything is deleted. The push above can take
        // a while; a vanished userstore would turn every delete below into
        // "already gone", and the ack would then close a delivery whose file
        // is still on the device.
        if halt.now() {
            return Err(ApiError::Interrupted);
        }
        // A swap since the final pushes means the book is being opened right
        // now, and what was pushed is no longer what is where.
        if positions::current(config, &removal.id).as_ref() != Some(&seen) {
            return Err(ApiError::Io(std::io::Error::other(format!(
                "the sidecars of {} changed hands while it was being removed; will retry",
                path.display()
            ))));
        }
        remove_file_strict(&path)?;
        remove_dir_strict(&sdr_dir)?;
        sdr::remove_backups(&sdr_dir);
        positions::remove_book(config, &removal.id)?;
    }
    if config.thumbnails {
        // Only the cover this daemon itself installed for this book (as
        // recorded in state), and only while it still is that file. The
        // manifest's name is never trusted to pick a file in the firmware's
        // cover cache.
        if let Some(book) = state.books.get(&removal.id) {
            if let (Some(name), size) = (&book.thumbnail_filename, book.thumbnail_size) {
                if let Some(thumbnail_path) = contained_join(&config.thumbnail_dir, name) {
                    let ours = fs::symlink_metadata(&thumbnail_path)
                        .is_ok_and(|meta| meta.is_file() && meta.len() == size);
                    if ours {
                        if let Err(error) = remove_file_strict(&thumbnail_path) {
                            logln!(
                                "could not remove thumbnail {}: {error}",
                                thumbnail_path.display()
                            );
                        }
                    }
                }
            }
        }
    }
    let positions_left =
        positions::book_dir(config, &removal.id).is_some_and(|dir| still_there(&dir));
    if still_there(&path) || still_there(&sdr_dir) || positions_left {
        return Err(ApiError::Io(std::io::Error::other(format!(
            "{} (or its sidecar) is still on disk after the delete",
            path.display()
        ))));
    }
    lipc::refresh_file(config, &path); // drop the catalog row

    // And again before the ack: "gone" must mean gone from a mounted userstore.
    if halt.now() {
        return Err(ApiError::Interrupted);
    }
    client.post_json(&removal.ack_url, &serde_json::json!({}))?; // needs "ok": true
    state.books.remove(&removal.id);
    if let Some(reason) = &removal.reason {
        logln!("removed {} ({reason})", removal.filename);
    } else {
        logln!("removed {}", removal.filename);
    }
    Ok(true)
}

/// When a file was last written, in whole seconds since 1970.
pub fn mtime_secs(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// The mtime of My Clippings.txt when it should be uploaded now (exists,
/// non-empty, not oversized, newer than the last upload). Shared with the
/// dry-run.
pub fn clippings_pending(config: &Config, state: &State) -> Option<u64> {
    const MAX_CLIPPINGS_BYTES: u64 = 10 * 1024 * 1024;

    let meta = fs::metadata(&config.clippings_path).ok()?; // no highlights yet
    if meta.len() == 0 || meta.len() > MAX_CLIPPINGS_BYTES {
        return None;
    }
    let mtime = mtime_secs(&meta);
    (mtime > state.clippings_pushed_mtime).then_some(mtime)
}

/// Upload My Clippings.txt when it changed since the last push.
fn push_clippings(
    config: &Config,
    client: &Client,
    state: &mut State,
    url: &str,
) -> Result<bool, ApiError> {
    let Some(mtime) = clippings_pending(config, state) else {
        return Ok(false);
    };
    let body = fs::read(&config.clippings_path)?;
    client.put_clippings(url, body)?;
    state.clippings_pushed_mtime = mtime;
    Ok(true)
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The status report body (API contract: `sync.error_messages`,
/// `sync.skipped`, `clock_skew_secs`, `paused`, `features`, `orphans`).
fn status_payload(
    config: &Config,
    info: &DeviceInfo,
    state: &State,
    report: &SyncReport,
    reader: ReaderStatus,
    duration_ms: u64,
    clock_skew: Option<i64>,
) -> serde_json::Value {
    // Orphans stay in the list: they are on the device, and the server
    // reads absence from `books` as "gone" (it closes the delivery). The
    // `orphans` list below is the extra signal, not a replacement.
    let books: Vec<serde_json::Value> = state
        .books
        .iter()
        .filter(|(_, book)| book.path.exists())
        .map(|(id, book)| {
            let size = fs::metadata(&book.path).map(|m| m.len()).unwrap_or(0);
            serde_json::json!({ "id": id, "size": size })
        })
        .collect();
    let error_messages: Vec<String> = report
        .errors
        .iter()
        .take(MAX_ERROR_MESSAGES)
        .map(|message| truncate_chars(message, MAX_ERROR_CHARS))
        .collect();
    let skipped: Vec<serde_json::Value> = report
        .skipped
        .iter()
        .take(MAX_SKIPPED)
        .map(|(id, reason)| serde_json::json!({ "id": id, "reason": reason.as_str() }))
        .collect();
    let orphans: Vec<serde_json::Value> = report
        .orphans
        .iter()
        .take(MAX_ORPHANS)
        .map(|orphan| serde_json::json!({ "id": orphan.id, "filename": orphan.filename }))
        .collect();

    let mut payload = serde_json::json!({
        "free_bytes": info.free_bytes,
        "total_bytes": info.total_bytes,
        "battery_percent": info.battery_percent,
        "firmware_version": info.firmware_version,
        "serial": info.serial,
        "lan_address": info.lan_address,
        "kindled_version": crate::version(),
        "reader_mode": reader.reader_mode,
        "experiments_frozen": reader.experiments_frozen,
        "clock_skew_secs": clock_skew,
        "paused": report.paused,
        "features": features(config),
        "sync": {
            "downloaded": report.downloaded,
            "sdr_pushed": report.pushed_states,
            "sdr_applied": report.applied_states,
            "removed": report.removed,
            "errors": report.errors.len(),
            "error_messages": error_messages,
            "skipped": skipped,
            "duration_ms": duration_ms,
        },
        "orphans": orphans,
    });
    // `books` is a claim of completeness ("everything not listed is gone"),
    // so it is only sent when the pass can stand behind it: a Normal pass
    // that ran to the end from a cleanly loaded state.json. A paused, frozen
    // or aborted pass, or one that started from a blank or recovered state
    // (books on disk it does not know yet), sends no list at all.
    if report.books_complete {
        payload["books"] = serde_json::Value::Array(books);
    }
    payload
}

/// The effective feature switches, for the status report (hardening is
/// only "on" when it is also compiled in).
pub fn features(config: &Config) -> serde_json::Value {
    serde_json::json!({
        "sdr_push": config.sdr_push,
        "sdr_apply": config.sdr_apply,
        "removals": config.removals,
        "thumbnails": config.thumbnails,
        "lipc": config.lipc,
        "clippings": config.clippings,
        "vocabulary": config.vocabulary,
        "auto_download": config.auto_download,
        "hardening": config.hardening && hardening::COMPILED,
        "home": config.home,
        // Folio Home narrows a child's pages; there is no switch of its own.
        "children": config.home,
        "catalog": config.catalog,
        "positions": config.positions,
        "resume": config.resume,
        "keep_places": config.keep_places,
        "fullscreen": config.fullscreen,
    })
}

/// FNV-1a 64 of the id of the book being downloaded right now, 0 for none.
/// Folio Home's catalog reads it to say "Downloading" without a lock.
pub static DL_ID_HASH: AtomicU64 = AtomicU64::new(0);

/// FNV-1a 64 of the id of the book whose file this pass is replacing under
/// another file name right now, 0 for none. It is set before the pass reads
/// who holds the sidecar beside the old file, and stays until that sidecar
/// is dealt with: deleted with the old file after its final push, taken
/// along to the new name, or kept. Folio Home
/// reads it under the sidecar lock and opens no such book
/// (`positions::hold`): a sidecar swapped in meanwhile would be left behind
/// under the old name. With `KEEP_PLACES=1` it is set as well while a book is
/// replaced under its own name, from before its places move until the state has
/// the new file. `DL_ID_HASH` cannot say this: it is set only around
/// the download itself, and for every download.
///
/// The mark is this process's: a pass run by hand (`kindled sync`) beside
/// the daemon is not seen by the daemon's Folio Home. For that pass the
/// last step of `download_item` is the defence: the sidecar follows the
/// book to its new name instead of being left behind.
static REPLACING_ID_HASH: AtomicU64 = AtomicU64::new(0);

/// Is a pass of this process replacing book `id` under another file name, or
/// with its places moved (`KEEP_PLACES=1`)?
pub fn being_replaced(id: &str) -> bool {
    REPLACING_ID_HASH.load(AtomicOrdering::SeqCst) == id_hash(id)
}

/// Keeps [`REPLACING_ID_HASH`] at one book for as long as it lives.
pub(crate) struct Replacing;

impl Replacing {
    fn of(id: &str) -> Replacing {
        REPLACING_ID_HASH.store(id_hash(id), AtomicOrdering::SeqCst);
        Replacing
    }
}

impl Drop for Replacing {
    fn drop(&mut self) {
        REPLACING_ID_HASH.store(0, AtomicOrdering::SeqCst);
    }
}

#[cfg(test)]
static DL_MARK_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The mark, for a test of Folio Home: no pass of another test changes it as
/// long as both live.
#[cfg(test)]
pub(crate) fn mark_in_test(id: &str) -> (Replacing, std::sync::MutexGuard<'static, ()>) {
    let alone = DL_MARK_TEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    (Replacing::of(id), alone)
}

/// The book Folio Home of this process is opening, or opened a moment ago: the
/// other half of [`REPLACING_ID_HASH`]. A tap says so before it looks for that
/// mark, and a replacement looks here after it has set it, so that never both
/// go ahead. Until the reader application is in front nothing else tells that a
/// book is about to be read: its sidecar is old, and a reader who holds it
/// already leaves no trace under `positions`.
struct Tap {
    /// [`id_hash`] of the book, 0 for none.
    id: AtomicU64,
    /// When the Kindle took the launch ([`uptime`]); [`OPENING`] before that.
    since: AtomicU64,
}

const OPENING: u64 = u64::MAX;
/// By then the reader application is in front, or the launch came to nothing.
const LAUNCH_SECS: u64 = 60;

impl Tap {
    const fn none() -> Tap {
        Tap { id: AtomicU64::new(0), since: AtomicU64::new(0) }
    }
}

#[cfg(not(test))]
static TAP: Tap = Tap::none();
// The tests of Folio Home and of the passes run side by side in one process.
#[cfg(test)]
thread_local! {
    static TAP: Tap = const { Tap::none() };
}

#[cfg(not(test))]
fn tap<T>(look: impl FnOnce(&Tap) -> T) -> T {
    look(&TAP)
}

#[cfg(test)]
fn tap<T>(look: impl FnOnce(&Tap) -> T) -> T {
    TAP.with(look)
}

/// Seconds that no change of the clock touches.
fn uptime() -> u64 {
    static BEGAN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    BEGAN.get_or_init(Instant::now).elapsed().as_secs()
}

/// Keeps the mark of a tap; without [`Announced::accepted`] it goes with this.
pub struct Announced {
    accepted: bool,
}

/// Folio Home is about to open book `id`. To be said before
/// [`being_replaced`] is asked.
pub fn announce_opening(id: &str) -> Announced {
    tap(|tap| {
        tap.since.store(OPENING, AtomicOrdering::SeqCst);
        tap.id.store(id_hash(id), AtomicOrdering::SeqCst);
    });
    Announced { accepted: false }
}

impl Announced {
    /// The Kindle took the launch.
    pub fn accepted(mut self) {
        self.accepted = true;
    }
}

impl Drop for Announced {
    fn drop(&mut self) {
        tap(|tap| {
            if self.accepted {
                tap.since.store(uptime(), AtomicOrdering::SeqCst);
            } else {
                tap.id.store(0, AtomicOrdering::SeqCst);
            }
        });
    }
}

fn being_opened(id: &str) -> bool {
    tap(|tap| {
        let since = tap.since.load(AtomicOrdering::SeqCst);
        tap.id.load(AtomicOrdering::SeqCst) == id_hash(id)
            && (since == OPENING || uptime().saturating_sub(since) < LAUNCH_SECS)
    })
}

/// FNV-1a 64 of a book id (never 0).
pub fn id_hash(id: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash.max(1)
}

/// POST storage/battery/firmware telemetry, the pass report, and the list
/// of books actually present on disk (the server reconciles deliveries
/// against it).
#[allow(clippy::too_many_arguments)]
fn post_status(
    config: &Config,
    client: &Client,
    state: &State,
    report: &SyncReport,
    started: Instant,
    url: &str,
    reader: ReaderStatus,
    clock_skew: Option<i64>,
    lipc_ok: bool,
) -> Result<(), ApiError> {
    let info = device::collect(config, lipc_ok);
    let payload = status_payload(
        config,
        &info,
        state,
        report,
        reader,
        started.elapsed().as_millis() as u64,
        clock_skew,
    );
    let answer = client.post_json(url, &payload)?;
    log_status_answer(&answer);
    Ok(())
}

/// What the server says back about this device (`low_space`,
/// `evictions_pending`) goes to the log; nothing is acted upon.
fn log_status_answer(answer: &serde_json::Value) {
    let truthy = |key: &str| match answer.get(key) {
        Some(serde_json::Value::Bool(flag)) => *flag,
        Some(serde_json::Value::Number(number)) => number.as_u64().is_some_and(|n| n > 0),
        _ => false,
    };
    if truthy("low_space") {
        logln!("server reports this device is low on space");
    }
    match answer.get("evictions_pending") {
        Some(serde_json::Value::Number(number)) if number.as_u64().is_some_and(|n| n > 0) => {
            logln!("server has {number} eviction(s) pending for this device");
        }
        Some(serde_json::Value::Bool(true)) => logln!("server has evictions pending for this device"),
        _ => {}
    }
}

/// What to do about one manifest item's file. Shared with the dry-run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadPlan {
    /// Already here and current.
    Keep,
    /// The destination already holds exactly the right bytes (same size and
    /// SHA-256) but the state does not say so — typically after state.json
    /// was lost. Recorded without a download, a delete or a lipc call.
    Adopt,
    /// Fetch it; `replaces` = a file by that name exists and is swapped.
    Download { replaces: bool },
    Skip(Skip),
}

/// An existing file at `destination` that is byte-for-byte the manifest's.
/// Only when the state has no other idea where the book lives.
fn adoptable(book_state: Option<&BookState>, item: &ManifestItem, destination: &Path) -> bool {
    if book_state.is_some_and(|book| book.path != destination) {
        return false;
    }
    let Ok(meta) = fs::metadata(destination) else {
        return false;
    };
    meta.is_file()
        && meta.len() == item.size
        && crate::api::hash_file(destination)
            .is_ok_and(|hash| hash.eq_ignore_ascii_case(&item.sha256))
}

pub fn download_plan(
    config: &Config,
    book_state: Option<&BookState>,
    item: &ManifestItem,
    destination: &Path,
) -> DownloadPlan {
    let needs_download = match book_state {
        Some(existing) => existing.sha256 != item.sha256 || !existing.path.exists(),
        None => true,
    };
    if !needs_download {
        return DownloadPlan::Keep;
    }
    if adoptable(book_state, item, destination) {
        return DownloadPlan::Adopt;
    }
    if !config.auto_download {
        return DownloadPlan::Skip(Skip::AutoDownloadOff);
    }
    // Swapping a file out from under the reader: wait while it looks open
    // (its sidecar was written a moment ago, or Folio Home just opened it).
    let old_path = book_state.map(|book| book.path.as_path());
    let touches_existing = destination.exists() || old_path.is_some_and(Path::exists);
    if touches_existing
        && (in_use(config, &item.id, &sdr::sdr_dir_for(destination))
            || old_path.is_some_and(|old| book_in_use(config, &sdr::sdr_dir_for(old))))
    {
        return DownloadPlan::Skip(Skip::BookInUse);
    }
    // A different file name means the old file (and its sidecar) must go
    // after the new one is in place — that is a delete, and deleting is
    // REMOVALS' job. With REMOVALS=0 nothing is renamed away; the book
    // waits (reported as `removals_off`) instead of ending up twice.
    // A rename that only changes letter case on a case-insensitive userstore
    // keeps the file where it is: no second file, nothing to delete.
    let moves_away =
        old_path.is_some_and(|old| old != destination && old.exists() && !same_file(old, destination));
    if moves_away && !config.removals {
        return DownloadPlan::Skip(Skip::RemovalsOff);
    }
    // Room: the new file is written whole next to the old one, which is
    // deleted only afterwards, so nothing the old file occupies counts as
    // free. What an earlier pass already wrote into the partial does count
    // (a resume needs only the rest); a partial longer than the item is
    // dropped by the download and counts as nothing.
    let partial = fs::metadata(api::partial_path(destination)).map(|m| m.len()).unwrap_or(0);
    let partial = if partial > item.size { 0 } else { partial };
    if !has_room(config, &config.document_dir, item.size - partial, 0) {
        return DownloadPlan::Skip(Skip::LowSpace);
    }
    DownloadPlan::Download { replaces: destination.exists() }
}

/// What to do about one item's reading state. Shared with the dry-run.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReadingStatePlan {
    /// Upload the local sidecar (its content mtime).
    pub push: Option<u64>,
    /// Restore the server's bundle (its mtime).
    pub apply: Option<u64>,
    /// A local change the server definitively refused earlier: not retried
    /// until the sidecar changes again.
    pub rejected: bool,
    pub skipped: Vec<Skip>,
}

/// What to do about uploading one sidecar, the live one or one put aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushPlan {
    /// Nothing new, nothing there, or SDR_PUSH is off.
    Nothing,
    /// Upload it (its newest content mtime).
    Push(u64),
    /// The server definitively refused this very version earlier; not
    /// retried until the sidecar changes. `too_large`: the refusal was the
    /// bundle cap.
    Refused { too_large: bool },
}

/// The push half of [`reading_state_plan`], from a sidecar's own marks and
/// its newest content mtime. Shared with the sidecars put aside, which
/// follow the same rules, and with the dry-run.
pub fn push_plan(config: &Config, marks: &Marks, local_mtime: Option<u64>) -> PushPlan {
    let (Some(local), true) = (local_mtime, config.sdr_push) else {
        return PushPlan::Nothing;
    };
    let already_pushed = local <= marks.pushed_sdr_mtime;
    let is_applied_copy = local <= marks.applied_sdr_mtime;
    if already_pushed || is_applied_copy {
        PushPlan::Nothing
    } else if marks.rejected_sdr_mtime != 0 && local <= marks.rejected_sdr_mtime {
        PushPlan::Refused { too_large: marks.rejected_too_large }
    } else {
        PushPlan::Push(local)
    }
}

/// `clock_trusted = false` only holds back the APPLY of a remote bundle:
/// pushing the local sidecar does not depend on the clocks agreeing.
/// `opened` is when Folio Home last opened the book for a reader
/// (`positions::opened_at`): for BOOK_IN_USE_SECS after it the book counts
/// as in use, like one whose sidecar was just written, and nothing is
/// applied onto it.
pub fn reading_state_plan(
    config: &Config,
    book: &BookState,
    sdr_dir: &Path,
    server_mtime: Option<u64>,
    clock_trusted: bool,
    opened: Option<u64>,
) -> ReadingStatePlan {
    let local_mtime = sdr::latest_mtime(sdr_dir);
    let mut plan = ReadingStatePlan::default();

    // Push: local sidecar changed since our last upload. A sidecar we just
    // restored from the server carries the applied mtime and must not bounce
    // back. A newer server copy does not hold the push back: ours lands in
    // this device's own slot on the server and changes nothing about which
    // state wins — it only makes sure it is not lost when the apply below
    // replaces the local files.
    match push_plan(config, &book.marks(), local_mtime) {
        PushPlan::Nothing => {}
        PushPlan::Push(local) => plan.push = Some(local),
        PushPlan::Refused { too_large } => {
            plan.rejected = true;
            if too_large {
                plan.skipped.push(Skip::TooLarge);
            }
        }
    }

    // Apply: server has strictly newer state than anything local, and we
    // have not applied that exact version yet.
    if let Some(server) = server_mtime {
        let newer_than_local = local_mtime.is_none_or(|local| server > local);
        let not_applied_yet = server > book.applied_sdr_mtime;
        let not_our_own = server > book.pushed_sdr_mtime;
        if newer_than_local && not_applied_yet && not_our_own {
            if !config.sdr_apply {
                plan.skipped.push(Skip::SdrApplyOff);
            } else if !clock_trusted {
                plan.skipped.push(Skip::ClockSkew);
            } else if recently_modified(config, local_mtime) || recently_modified(config, opened) {
                plan.skipped.push(Skip::BookInUse);
            } else {
                plan.apply = Some(server);
            }
        }
    }
    plan
}

/// The file side of one item: download, replace or adopt the book.
/// `Ok(true)` when the book is now on the device because of this call.
/// `readers`: the reader profiles of the manifest.
fn place_item(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
    readers: &[Reader],
    report: &mut SyncReport,
) -> Result<bool, ApiError> {
    let book_state = state.books.get(&item.id).cloned();

    // Download the book when it's new, changed on the server, or the local
    // file vanished. Formats never overwrite each other: filename comes
    // from the manifest.
    let Some(destination) = contained_join(&config.document_dir, &item.filename) else {
        logln!(
            "refusing to sync unsafe filename {:?} for {:?} (must be a plain name under {})",
            item.filename,
            item.title,
            config.document_dir.display()
        );
        report.skip(&item.id, Skip::UnsafePath);
        return Err(ApiError::UnsafePath(item.filename.clone()));
    };

    match download_plan(config, book_state.as_ref(), item, &destination) {
        DownloadPlan::Keep => Ok(false),
        DownloadPlan::Adopt => {
            logln!(
                "adopting {} for {:?}: size and sha256 already match, nothing downloaded",
                destination.display(),
                item.title
            );
            let known = book_state.unwrap_or_else(|| BookState {
                // Nothing says that its sidecar is about anything else.
                sha256: item.sha256.clone(),
                ..BookState::default()
            });
            let kept = places::leave(config, &item.id, &known, &destination, &item.sha256);
            let mut book = BookState { sha256: item.sha256.clone(), ..known };
            let came = places::arrived(&destination).unwrap_or(0);
            kept.versions.enter(&mut book, &item.sha256, came);
            book.path = destination;
            state.books.insert(item.id.clone(), book);
            report.adopted += 1;
            Ok(true)
        }
        DownloadPlan::Skip(reason) => {
            match reason {
                Skip::LowSpace => logln!(
                    "skipping {} ({} bytes + {} MB reserve needed, not enough free on {})",
                    item.title,
                    item.size,
                    config.min_free_mb,
                    config.document_dir.display()
                ),
                Skip::BookInUse => logln!(
                    "not replacing {}: its reading state changed within the last {}s (book in \
                     use); will retry",
                    item.title, config.book_in_use_secs
                ),
                Skip::RemovalsOff => logln!(
                    "not replacing {} under its new file name: the old file would have to be \
                     deleted and REMOVALS=0",
                    item.title
                ),
                _ => {}
            }
            // Not enough room even counting what is already downloaded: a
            // partial that cannot be completed only occupies space (and the
            // manifest claims it, so the stale-partial sweep would keep it).
            // Only when free space was actually measured: a failing statvfs
            // also reads as "no room" (fail closed), and that must not turn
            // into a delete.
            let measured = guard::nearest_existing(&config.document_dir)
                .and_then(|dir| device::free_bytes(&dir))
                .is_some();
            if reason == Skip::LowSpace && measured {
                let part = api::partial_path(&destination);
                if fs::symlink_metadata(&part).is_ok_and(|meta| meta.is_file()) {
                    logln!("dropping the partial download {} to free space", part.display());
                    fs::remove_file(&part).ok();
                }
            }
            report.skip(&item.id, reason);
            Ok(false)
        }
        DownloadPlan::Download { .. } => {
            // Deliberate, not a bug: a tracked book whose file is gone (the
            // user deleted it on the device, or the userstore lost it) is
            // fetched again, because the server still lists it as delivered.
            if let Some(known) = book_state.as_ref().filter(|b| b.sha256 == item.sha256) {
                logln!(
                    "{:?}: {} is gone from the device although it was delivered; \
                     downloading it again (the server still lists it)",
                    item.title,
                    known.path.display()
                );
            }
            // Another tracked book still holds this very file (a name that
            // flipped between deliveries): it is that book's, not ours to
            // delete or overwrite, whatever the manifest order was.
            let held_by_other = state.books.iter().any(|(id, other)| {
                *id != item.id
                    && other.path.to_string_lossy().eq_ignore_ascii_case(&destination.to_string_lossy())
                    && other.path.exists()
            });
            if held_by_other {
                logln!(
                    "not placing {:?} at {}: another tracked book holds that file",
                    item.title,
                    destination.display()
                );
                report.skip(&item.id, Skip::FilenameCollision);
                return Ok(false);
            }
            download_item(config, client, halt, state, item, readers, &destination, book_state, report)?;
            Ok(true)
        }
    }
}

/// The light side of one item that has a book on the device: its cover and
/// its reading state.
fn finish_item(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
    report: &mut SyncReport,
    apply_ok: bool,
) -> Result<(), ApiError> {
    match install_thumbnail(config, client, halt, state, item, report) {
        Err(ApiError::Interrupted) => return Err(ApiError::Interrupted),
        Err(error) => {
            // Cosmetic; never fail the book sync over it.
            logln!("thumbnail for {} failed: {error}", item.title);
        }
        Ok(()) => {}
    }
    sync_reading_state(config, client, halt, state, item, report, apply_ok)
}

/// One sidecar that comes from the server with its book (`RESUME=1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restore {
    /// Whose it is; `None`: the book's one state, without reader positions.
    pub reader: Option<String>,
    /// It goes beside the book; otherwise it is put aside for its reader.
    pub live: bool,
    /// When it was last written, and the hash the server announced.
    pub mtime: u64,
    pub sha256: Option<String>,
}

/// The sidecars a book that is about to be placed at `destination` gets back
/// from the server: a book that was removed and is delivered again would
/// otherwise open at its beginning, and the first sidecar the reader
/// application writes there would replace what the server has. Only what is
/// not here: the live one when there is none beside `destination`, and with
/// reader positions in force one for every other reader who has none.
///
/// The live one is the holder's, and without a slot the owner's. In a shared
/// book nobody holds it is the latest reader's, who is then its holder: only
/// a book with a holder finds the sidecars that were put aside. Without
/// reader positions, and in a shared book the server names nobody's own of, it
/// is the book's one state. A book gets nothing while its slot is unsettled,
/// or while there is a live sidecar and nothing says whose it is. A live
/// sidecar beside the file that is being replaced (`book`: the book as the
/// state has it) counts as there: it goes along ([`goes_along`]). Read-only;
/// shared with the dry-run.
pub fn restore_plan(
    config: &Config,
    readers: &[Reader],
    item: &ManifestItem,
    book: Option<&BookState>,
    destination: &Path,
) -> Vec<Restore> {
    if !config.resume {
        return Vec::new();
    }
    let Some(seen) = positions::current(config, &item.id) else {
        return Vec::new();
    };
    let missing = no_sidecar(&sdr::sdr_dir_for(destination))
        && goes_along(config, book, destination).is_none();
    let known = |id: &str| readers.iter().any(|reader| reader.id == id);
    let whole = |summary: &api::ReadingStateSummary, reader: Option<&str>, live: bool| Restore {
        reader: reader.map(str::to_string),
        live,
        mtime: summary.mtime,
        sha256: summary.sha256.clone(),
    };
    let one = |live: bool| item.reading_state.as_ref().filter(|_| live).map(|state| whole(state, None, true));
    if !positions::in_force(config, readers.len()) {
        // What a book has under positions while they are not in force belongs
        // to readers this pass does not know.
        return one(missing && seen.holder.is_none()).into_iter().collect();
    }
    let theirs: Vec<(&str, &api::ReadingStateSummary)> = item
        .reading_states
        .iter()
        .filter(|(id, _)| known(id))
        .map(|(id, state)| (id.as_str(), state))
        .collect();
    let owner = item.home.as_ref().and_then(|home| home.reader.as_deref()).filter(|id| known(id));
    let latest = || {
        let latest = theirs.iter().max_by_key(|(_, state)| state.mtime)?;
        missing.then_some(latest.0)
    };
    let Some(holder) = seen.holder.as_deref().or(owner).or_else(latest) else {
        return one(missing).into_iter().collect();
    };
    let gone = |id: &str| {
        if id == holder {
            missing
        } else {
            positions::stash_dir(config, &item.id, id).is_some_and(|dir| no_sidecar(&dir))
        }
    };
    theirs
        .iter()
        .filter(|&&(id, _)| gone(id))
        .map(|&(id, state)| whole(state, Some(id), id == holder))
        .collect()
}

/// The live sidecar that goes along with its book to a new file name
/// (`RESUME=1`): the one beside the file that `destination` replaces, when
/// there is anything in it. A book replaced under its old name keeps its
/// sidecar, and to its reader this is the same book. Shared with the dry-run.
pub fn goes_along(config: &Config, book: Option<&BookState>, destination: &Path) -> Option<PathBuf> {
    let old = &book.filter(|_| config.resume)?.path;
    if old == destination
        || !old.exists()
        || same_file(old, destination)
        || !is_contained(&config.document_dir, old)
    {
        return None;
    }
    let sidecar = sdr::sdr_dir_for(old);
    let another = sidecar != sdr::sdr_dir_for(destination);
    (another && sdr::latest_mtime(&sidecar).is_some()).then_some(sidecar)
}

/// Copies the live sidecar `old` beside `destination`, its files named after
/// the new book, before the book is placed there. The original stays until
/// the old file goes. The copy is made from what is on this Kindle and not
/// from the server: what was uploaded a moment ago is in no manifest yet, and
/// what the server refused is nowhere else. An error leaves everything as it
/// is for the next pass, the old book included.
///
/// A sidecar under the new name is what an earlier pass was cut short after:
/// it is replaced (and kept as a backup), unless it was read in since.
fn copy_along(
    config: &Config,
    halt: &Halt,
    item: &ManifestItem,
    old: &Path,
    destination: &Path,
) -> Result<(), ApiError> {
    let failed = |why: &str| {
        ApiError::Io(std::io::Error::other(format!(
            "{} cannot go along to the new file name yet: {why}",
            old.display()
        )))
    };
    let new = sdr::sdr_dir_for(destination);
    let Some(local) = sdr::latest_mtime(old) else {
        return Ok(());
    };
    if sdr::latest_mtime(&new).is_some_and(|there| there > local) {
        return Ok(());
    }
    let (Some(from), Some(to)) = (
        old.file_stem().and_then(|stem| stem.to_str()),
        destination.file_stem().and_then(|stem| stem.to_str()),
    ) else {
        return Err(failed("its name is not readable"));
    };
    let Some(seen) = positions::current(config, &item.id) else {
        return Err(failed("whose it is cannot be told"));
    };
    let whose = Whose::Live(seen.holder.as_deref());
    let bundle = match pack_sidecar(config, halt, &item.id, old, local, whose)? {
        Packed::Bundle(bundle) => bundle,
        Packed::TooLarge => return Err(failed("it is over the bundle cap")),
        Packed::Changed | Packed::Moved => return Err(failed("it changed just now")),
    };
    let _lock = sidecar_lock(halt)?;
    if halt.now() {
        return Err(ApiError::Interrupted);
    }
    let still = positions::current(config, &item.id).is_some_and(|now| now.holder == seen.holder);
    if !still {
        return Err(failed("the book was opened by another reader just now"));
    }
    let budget = unpack_budget(config).unwrap_or(0);
    let backup = sdr::unpack_prepared(&bundle, &new, &new, budget, &|files| {
        positions::rename_stem(files, from, to);
        set_dir_mtimes(files, local);
        Ok(())
    })?;
    if let Some(backup) = backup {
        sdr::prune_backups(&new, &backup);
    }
    logln!("the reading state of {:?} goes along to {}", item.title, new.display());
    Ok(())
}

/// Carries out [`restore_plan`], while the verified download still waits
/// under its partial name, so that nobody can open the book without its page.
/// Everything is fetched before anything is written: an error (the server did
/// not answer or has a newer bundle than the manifest announced, the sidecar
/// lock is busy, the disk is full or fails) leaves the download where it is
/// for the next pass: the first open would begin a new sidecar, and its upload
/// would replace the server's. Only a bundle that can never be unpacked here,
/// because it is damaged, too large or no sidecar of this firmware, is logged,
/// and the book does without it.
///
/// The marks of what came back go into `book`: a restored sidecar is a copy of
/// the server's and is not sent back.
#[allow(clippy::too_many_arguments)]
fn restore_sidecars(
    config: &Config,
    client: &Client,
    halt: &Halt,
    item: &ManifestItem,
    readers: &[Reader],
    previous: Option<&BookState>,
    destination: &Path,
    book: &mut BookState,
    report: &mut SyncReport,
) -> Result<(), ApiError> {
    let mut fetched: Vec<(Restore, api::Bundle)> = Vec::new();
    for wanted in restore_plan(config, readers, item, previous, destination) {
        if halt.now() {
            return Err(ApiError::Interrupted);
        }
        if let Some(bundle) = fetch_restore(client, item, &wanted)? {
            fetched.push((wanted, bundle));
        }
    }
    if fetched.is_empty() {
        return Ok(());
    }
    // Whose the live sidecar is has to be written down before anything is put
    // aside: the way back to it leads through the slot.
    if positions::in_force(config, readers.len()) {
        let live = fetched.iter().find(|(wanted, _)| wanted.live);
        let owner = item.home.as_ref().and_then(|home| home.reader.as_deref());
        let holder = live
            .and_then(|(wanted, _)| wanted.reader.as_deref())
            .or_else(|| owner.filter(|owner| readers.iter().any(|reader| reader.id == *owner)));
        if let Some(holder) = holder {
            positions::name_owner(config, halt.sdr_lock, SDR_LOCK_WAIT, &|| halt.now(), &item.id, holder)?;
        }
    }
    // The marks in the state may still be those of the reader who held the
    // book at the last pass: they go with that reader's sidecar before the
    // live one gets its own.
    if let Some(seen) = positions::current(config, &item.id) {
        book.follow_holder(seen.holder.as_deref(), seen.first.as_deref());
    }
    for (wanted, bundle) in &fetched {
        if !place_restore(config, halt, item, destination, wanted, &bundle.bytes)? {
            continue;
        }
        // It may be of an earlier version of the book than the one that comes.
        let whose = wanted.reader.as_deref();
        let text = bundle.text.clone().unwrap_or_default();
        if config.keep_places && !text.is_empty() {
            places::came_back(config, &item.id, whose, wanted.mtime, &text)?;
        }
        places::notes_from(book, whose, &text);
        book.texts.insert(wanted.mtime, text);
        logln!(
            "{:?} gets its reading state{} back before the book is placed",
            item.title,
            whose.map(|reader| format!(" of reader {reader}")).unwrap_or_default()
        );
        let marks = Marks { applied_sdr_mtime: wanted.mtime, ..Marks::default() };
        match whose.filter(|_| !wanted.live) {
            Some(reader) => {
                book.slots.insert(reader.to_string(), marks);
            }
            None => book.set_marks(marks),
        }
        report.applied_states += 1;
    }
    Ok(())
}

/// The bundle of one sidecar of [`restore_sidecars`]. `None`: the server has
/// none after all or will not hand it out.
fn fetch_restore(
    client: &Client,
    item: &ManifestItem,
    wanted: &Restore,
) -> Result<Option<api::Bundle>, ApiError> {
    let bundle = match client.fetch_reading_state(&item.id, wanted.reader.as_deref()) {
        Ok(Some(bundle)) => bundle,
        Ok(None) => return Ok(None),
        Err(error) if error.is_definitive_rejection() || matches!(error, ApiError::TooLarge(_)) => {
            logln!("{:?} does without a reading state of the server: {error}", item.title);
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let actual = api::hex(&sha2::Sha256::digest(&bundle.bytes));
    if wanted.sha256.as_deref().is_some_and(|promised| !promised.eq_ignore_ascii_case(&actual)) {
        return Err(ApiError::ChecksumMismatch {
            expected: wanted.sha256.clone().unwrap_or_default(),
            actual,
        });
    }
    Ok(Some(bundle))
}

/// Unpacks it where it belongs, under the sidecar lock and only while nothing
/// is there. `Ok(false)`: it was not taken; the log says why when that is the
/// bundle's fault.
fn place_restore(
    config: &Config,
    halt: &Halt,
    item: &ManifestItem,
    destination: &Path,
    wanted: &Restore,
    bundle: &[u8],
) -> Result<bool, ApiError> {
    let whose = wanted.reader.as_deref();
    let Some(stem) = destination.file_stem().and_then(|stem| stem.to_str()) else {
        return Ok(false);
    };
    let _lock = sidecar_lock(halt)?;
    // The requests can take a while.
    if halt.now() {
        return Err(ApiError::Interrupted);
    }
    let useless = |error: std::io::Error| {
        logln!("not restoring a reading state of {:?}: {error}", item.title);
        Ok(false)
    };
    let size = match sdr::unpacked_size(bundle) {
        Ok(size) => size,
        Err(error) => return useless(error),
    };
    let budget = unpack_budget(config)
        .ok_or_else(|| std::io::Error::other("the free space of the userstore is not known"))?;
    if size > budget {
        return Err(ApiError::Io(std::io::Error::other(format!(
            "no room for the reading state of {:?} yet",
            item.title
        ))));
    }
    let live = sdr::sdr_dir_for(destination);
    let unpack = |dir: &Path| -> std::io::Result<()> {
        sdr::unpack_prepared(bundle, dir, &live, budget, &|files| {
            name_after(files, stem)?;
            set_dir_mtimes(files, wanted.mtime);
            Ok(())
        })
        .map(|_| ())
    };
    let restored = if wanted.live {
        let still = positions::current(config, &item.id)
            .is_some_and(|now| now.holder.as_deref() == whose);
        if !still || !no_sidecar(&live) {
            return Ok(false);
        }
        unpack(&live).map(|()| true)
    } else {
        positions::restore_aside(config, &item.id, whose.unwrap_or(""), stem, &unpack)
    };
    restored.or_else(|error| match error.kind() {
        std::io::ErrorKind::InvalidData => useless(error),
        _ => Err(ApiError::Io(error)),
    })
}

/// Names the files of an unpacked sidecar after the book as it is called now.
/// The one position file says what they were named after; a bundle without one
/// is not a sidecar this firmware opens a book with.
fn name_after(files: &Path, stem: &str) -> std::io::Result<()> {
    let mut old: Vec<String> = Vec::new();
    for entry in fs::read_dir(files)? {
        let name = entry?.file_name().into_string().unwrap_or_default();
        old.extend(name.strip_suffix(".azw3f").map(str::to_string));
    }
    let [old] = old.as_slice() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the bundle has no position file (.azw3f), or several",
        ));
    };
    if old != stem {
        positions::rename_stem(files, old, stem);
    }
    let named = fs::symlink_metadata(files.join(format!("{stem}.azw3f")));
    if named.is_ok_and(|meta| meta.is_file()) {
        Ok(())
    } else {
        Err(std::io::Error::other("the bundle's files could not be named after the book"))
    }
}

#[allow(clippy::too_many_arguments)]
fn download_item(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
    readers: &[Reader],
    destination: &Path,
    book_state: Option<BookState>,
    report: &mut SyncReport,
) -> Result<(), ApiError> {
    logln!("downloading {} -> {}", item.title, destination.display());

    // The server may rename a deliverable (e.g. container change,
    // azw3 → joint mobi); the old file is cleared out below so the
    // Library doesn't show the book twice. A different stem means a
    // different `.sdr` sidecar, and the old one goes too — so push any
    // reading state it holds that the server hasn't seen FIRST, before the
    // download: a download that keeps failing must not starve the push. If
    // the push fails (other than 404) stop here: the old file and sidecar
    // stay, and the next pass retries.
    let mut carried = book_state.clone().unwrap_or_default();
    let stale_path = book_state
        .as_ref()
        .map(|previous| previous.path.clone())
        .filter(|old| old != destination && old.exists())
        // A case-only rename on a case-insensitive userstore: the old and the
        // new name are ONE file (same device and inode). It is replaced by the
        // rename into place below and must never be deleted afterwards — that
        // would delete the book just placed.
        .filter(|old| !same_file(old, destination))
        // Only ever delete through a recorded path that is a plain
        // file inside DOCUMENT_DIR.
        .filter(|old| is_contained(&config.document_dir, old));
    let stale_sdr = stale_path
        .as_ref()
        .map(|old| sdr::sdr_dir_for(old))
        .filter(|old_sdr| *old_sdr != sdr::sdr_dir_for(destination));
    // With SDR_PUSH=0 nothing could save a sidecar that holds reading state,
    // so it is not deleted with the old file.
    let discard_sdr = stale_sdr
        .clone()
        .filter(|old_sdr| config.sdr_push || sdr::latest_mtime(old_sdr).is_none());
    if let Some(old_sdr) = &stale_sdr {
        if discard_sdr.is_none() {
            logln!(
                "keeping {}: SDR_PUSH=0, so its reading state could not be saved before it goes",
                old_sdr.display()
            );
        }
    }
    // Tests run passes side by side in one process: the two marks are
    // globals, so everything from here on holds this lock, and a test can
    // read a mark without another pass's download changing it.
    #[cfg(test)]
    let _mark_guard = DL_MARK_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // A new stem: from here until the old sidecar is dealt with, Folio Home
    // opens this book for nobody.
    let _replacing = stale_sdr.as_ref().map(|_| Replacing::of(&item.id));

    // The holder of the sidecar that is about to go, as of its final push.
    // The sidecars put aside are not touched by a new stem: their files are
    // renamed when they come back (positions.rs).
    let mut discard_holder: Option<String> = None;
    // The marks of that sidecar once its final push is recorded: they stay
    // its own should it be taken along instead of discarded.
    let mut discarded_marks: Option<Marks> = None;
    if let (Some(old_sdr), Some(old_path)) = (&discard_sdr, &stale_path) {
        let seen = sidecars_of(config, halt, state, &item.id, old_path)?;
        if let Some(book) = state.books.get(&item.id) {
            carried = book.clone();
        }
        {
            // The holder is looked at once more under the sidecar lock, now
            // that the mark is set. Folio Home reads the mark under this
            // lock: a swap it began before the mark has finished by now,
            // and it begins none until the mark is cleared. So the holder
            // seen here is the one whose sidecar is pushed and discarded.
            let _lock = sidecar_lock(halt)?;
            // The replacement was planned before the mark was set: a book
            // Folio Home opened in between is in use now, whoever holds it,
            // and waits like any book in use.
            if in_use(config, &item.id, old_sdr) || being_opened(&item.id) {
                logln!(
                    "not replacing {}: Folio Home opened it just now (book in use); will retry",
                    item.title
                );
                report.skip(&item.id, Skip::BookInUse);
                return Err(ApiError::Interrupted);
            }
            let still = positions::current(config, &item.id)
                .is_some_and(|now| now.holder == seen.holder);
            if !still {
                return Err(ApiError::Io(std::io::Error::other(format!(
                    "{} was opened by another reader just now; it will be replaced on a later \
                     pass",
                    item.title
                ))));
            }
        }
        discard_holder = seen.holder;
        let live = Whose::Live(discard_holder.as_deref());
        let marks = carried.marks();
        match push_before_discard(config, client, halt, &item.id, old_sdr, &carried, &marks, live) {
            Ok(Some(pushed)) => {
                carried.pushed_sdr_mtime = pushed;
                report.pushed_states += 1;
                if let Some(book) = state.books.get_mut(&item.id) {
                    book.pushed_sdr_mtime = pushed;
                }
            }
            Ok(None) => {}
            Err(error) => {
                logln!(
                    "keeping {} (its reading state could not be pushed); \
                     {} will be replaced on a later pass",
                    old_sdr.display(),
                    item.title
                );
                return Err(error);
            }
        }
        // The sidecar a server state was restored into is about to go, and
        // the new stem starts without one. Both watermarks restart too: the
        // newest server state may be this device's own push (just made), and
        // SDR_APPLY has to be able to bring it back next to the new file.
        // With RESUME=1 the sidecar goes along below, and these marks with it.
        discarded_marks = Some(carried.marks());
        carried.applied_sdr_mtime = 0;
        carried.pushed_sdr_mtime = 0;
    }

    DL_ID_HASH.store(id_hash(&item.id), AtomicOrdering::SeqCst);
    let downloaded = client.download_book_part_halting(item, destination, &|| halt.now());
    DL_ID_HASH.store(0, AtomicOrdering::SeqCst);
    let part = downloaded?;

    // Safe point: nothing has been deleted yet. A stop request, a PAUSE file
    // or a vanished userstore leaves the verified partial for the next pass.
    if halt.now() {
        return Err(ApiError::Interrupted);
    }

    if config.resume {
        let previous = book_state.as_ref();
        let along = goes_along(config, previous, destination);
        restore_sidecars(
            config, client, halt, item, readers, previous, destination, &mut carried, report,
        )?;
        if let Some(old_sdr) = along {
            copy_along(config, halt, item, &old_sdr, destination)?;
            if let Some(marks) = discarded_marks {
                carried.set_marks(marks);
            }
        }
    }
    // The sidecars beside this name count in the old file. The mark that
    // comes back keeps Folio Home off the book until the state has the new
    // one.
    let kept = if config.keep_places && stale_sdr.is_none() {
        places::keep(config, client, halt, state, item, destination, &mut carried, report)?
    } else {
        places::leave(config, &item.id, &carried, destination, &item.sha256)
    };
    if let Err(error) = place_part(config, &part, destination) {
        places::not_placed(config, halt, &item.id);
        return Err(error.into());
    }
    #[cfg(test)]
    places::cut::here();
    let came = places::arrived(destination).unwrap_or(0);
    kept.versions.enter(&mut carried, &item.sha256, came);
    report.downloaded += 1;
    state.books.insert(
        item.id.clone(),
        BookState {
            path: destination.to_path_buf(),
            sha256: item.sha256.clone(),
            ..carried
        },
    );

    // Same-stem renames share the same `.sdr` sidecar, so the reading
    // position carries over untouched and only the old file goes.
    if let Some(old_path) = stale_path.as_ref().filter(|old| {
        let listed = old_name_still_listed(old);
        if !listed {
            logln!(
                "keeping {}: the directory no longer lists that name, so it is the book just placed",
                old.display()
            );
        }
        listed
    }) {
        fs::remove_file(old_path).ok();
        if let Some(old_sdr) = &discard_sdr {
            discard_or_take_along(
                config,
                halt,
                state,
                item,
                (old_path, old_sdr),
                destination,
                discard_holder.as_deref(),
                discarded_marks,
            );
        }
        lipc::refresh_file(config, old_path);
    }
    Ok(())
}

/// The last step of a replacement under a new file name: what becomes of
/// the sidecar beside the old file (`old`: that file and its sidecar), under
/// the sidecar lock.
///
/// While the book is still held by `pushed_holder`, the reader whose sidecar
/// got its final push, the sidecar is deleted: the new stem starts without
/// one, or (`RESUME=1`) has its copy by now. Folio Home opens no book that is being replaced, so that is the
/// rule. The exception is a book that changed hands all the same (a Folio
/// Home of another kindled process does not see this pass's mark): what
/// sits beside the old file is then the new holder's sidecar and was never
/// pushed. It follows the book to the new name, files renamed, and
/// `pushed_marks` stay with the reader they describe, so the next step on
/// the book moves them aside with that reader's sidecar. Nothing is deleted
/// in that case, and nothing either when the lock cannot be had.
#[allow(clippy::too_many_arguments)]
fn discard_or_take_along(
    config: &Config,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
    old: (&Path, &Path),
    destination: &Path,
    pushed_holder: Option<&str>,
    pushed_marks: Option<Marks>,
) {
    let (old_path, old_sdr) = old;
    let _lock = match sidecar_lock(halt) {
        Ok(lock) => lock,
        Err(error) => {
            logln!("keeping {}: {error}", old_sdr.display());
            return;
        }
    };
    let pushed_one = positions::current(config, &item.id)
        .is_some_and(|now| now.holder.as_deref() == pushed_holder);
    if pushed_one {
        fs::remove_dir_all(old_sdr).ok();
        sdr::remove_backups(old_sdr);
        return;
    }
    if no_sidecar(old_sdr) {
        // The new holder has no sidecar yet: there is nothing to take along.
        sdr::clear_empty(old_sdr);
        return;
    }
    match positions::follow_rename(config, old_path, destination) {
        Ok(true) => {
            logln!(
                "{} changed hands while it was being replaced: {} was not discarded, it is \
                 the sidecar of the new file now",
                item.title,
                old_sdr.display()
            );
            if let (Some(book), Some(marks)) = (state.books.get_mut(&item.id), pushed_marks) {
                book.set_marks(marks);
            }
        }
        Ok(false) => logln!(
            "keeping {}: {} changed hands while it was being replaced, and the new file has \
             a sidecar already",
            old_sdr.display(),
            item.title
        ),
        Err(error) => logln!(
            "keeping {}: {} changed hands while it was being replaced, and its sidecar could \
             not follow ({error})",
            old_sdr.display(),
            item.title
        ),
    }
}

/// Puts a verified partial at `destination`. Without lipc nothing refreshes
/// the catalog anyway, so an existing book is replaced by the rename itself
/// in one step: there is no moment with the book missing.
fn place_part(config: &Config, part: &Path, destination: &Path) -> std::io::Result<()> {
    if destination.exists() && config.lipc {
        // Replacing in place keeps stale catalog metadata (the scanner
        // does not re-read an existing row's file) — drop the row
        // first, then place the new bytes. The `.sdr` sidecar stays,
        // so the reading position survives the swap. Without lipc nothing
        // refreshes the catalog anyway, so the rename below simply replaces
        // the file in one step: no moment with the book deleted.
        fs::remove_file(destination)?;
        #[cfg(test)]
        places::cut::here();
        lipc::refresh_file(config, destination);
        thread::sleep(Duration::from_millis(1500));
    }
    fs::rename(part, destination)?;
    lipc::refresh_file(config, destination);
    Ok(())
}

/// Whether (and why not) a cover should be written into the firmware
/// cache. Shared with the dry-run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailPlan {
    /// Nothing to do (no cover, switch off, no cache dir, already ours).
    None,
    Install,
    Skip(Skip),
}

pub fn thumbnail_plan(
    config: &Config,
    book: Option<&BookState>,
    item: &ManifestItem,
) -> ThumbnailPlan {
    let Some(thumbnail) = &item.thumbnail else {
        return ThumbnailPlan::None;
    };
    if !config.thumbnails || !config.thumbnail_dir.is_dir() {
        return ThumbnailPlan::None; // switched off, or not on a Kindle
    }
    let Some(destination) = contained_join(&config.thumbnail_dir, &thumbnail.filename) else {
        return ThumbnailPlan::Skip(Skip::UnsafePath);
    };
    if let Some(book) = book {
        let current_size = fs::metadata(&destination).map(|m| m.len()).ok();
        let ours = book.thumbnail_filename.as_deref() == Some(thumbnail.filename.as_str())
            && current_size == Some(book.thumbnail_size);
        if ours {
            return ThumbnailPlan::None;
        }
    }
    ThumbnailPlan::Install
}

/// Fallback cover path for files that still carry a store identity: put
/// the server-rendered cover into the firmware's thumbnail cache under the
/// EXTH-derived name. A rescan regenerates the firmware's placeholder (the
/// size change betrays it), so re-install whenever the size differs from
/// what we wrote.
fn install_thumbnail(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
    report: &mut SyncReport,
) -> Result<(), ApiError> {
    let Some(thumbnail) = &item.thumbnail else {
        return Ok(());
    };
    let Some(book_state) = state.books.get(&item.id).cloned() else {
        return Ok(()); // book not downloaded yet
    };
    match thumbnail_plan(config, Some(&book_state), item) {
        ThumbnailPlan::None => return Ok(()),
        ThumbnailPlan::Skip(reason) => {
            logln!(
                "refusing unsafe thumbnail filename {:?} for {:?} (must be a plain name under {})",
                thumbnail.filename,
                item.title,
                config.thumbnail_dir.display()
            );
            report.skip(&item.id, reason);
            return Err(ApiError::UnsafePath(thumbnail.filename.clone()));
        }
        ThumbnailPlan::Install => {}
    }
    let destination = contained_join(&config.thumbnail_dir, &thumbnail.filename)
        .ok_or_else(|| ApiError::UnsafePath(thumbnail.filename.clone()))?;
    let reclaim = fs::metadata(&destination).map(|m| m.len()).unwrap_or(0);

    let bytes = client.download_bytes(&thumbnail.url)?;
    // The GET can take up to two minutes; a PAUSE since then means no write.
    if halt.now() {
        return Err(ApiError::Interrupted);
    }
    let size = bytes.len() as u64;
    if !has_room(config, &config.thumbnail_dir, size, reclaim) {
        report.skip(&item.id, Skip::LowSpace);
        return Ok(());
    }
    let part = destination.with_extension("part");
    crate::state::create_nofollow(&part)?.write_all(&bytes)?;
    fs::rename(&part, &destination)?;
    state.books.entry(item.id.clone()).and_modify(|book| {
        book.thumbnail_filename = Some(thumbnail.filename.clone());
        book.thumbnail_size = size;
    });
    Ok(())
}

/// How a sidecar upload ended.
enum PushOutcome {
    /// Stored by the server and confirmed; the watermark may advance.
    Pushed,
    /// The sidecar changed while it was being packed: nothing sent, the
    /// next pass takes a consistent snapshot.
    Changed,
    /// Over the bundle cap: nothing sent, and not retried until it changes.
    TooLarge,
    /// The book's sidecars were swapped between the plan and the packing:
    /// nothing sent (it would have gone under the wrong reader's name); the
    /// next pass plans from who holds what then.
    Moved,
}

/// Packs and uploads the sidecar whose newest content mtime is `local`,
/// under the name of the reader it belongs to. Its offsets count in the file
/// `text` (a sha256; empty: not known).
#[allow(clippy::too_many_arguments)]
fn push_sidecar(
    config: &Config,
    client: &Client,
    halt: &Halt,
    book_id: &str,
    sdr_dir: &Path,
    local: u64,
    whose: Whose,
    text: &str,
) -> Result<PushOutcome, ApiError> {
    let bundle = match pack_sidecar(config, halt, book_id, sdr_dir, local, whose)? {
        Packed::Bundle(bundle) => bundle,
        Packed::TooLarge => return Ok(PushOutcome::TooLarge),
        Packed::Changed => return Ok(PushOutcome::Changed),
        Packed::Moved => return Ok(PushOutcome::Moved),
    };
    match client.push_reading_state(book_id, &bundle, local, whose.reader(), text) {
        Ok(()) => Ok(PushOutcome::Pushed),
        Err(ApiError::TooLarge(_)) => Ok(PushOutcome::TooLarge),
        Err(error) => Err(error),
    }
}

/// Uploads one sidecar and records in its `marks` how that ended. `what`
/// names it in the log. `Ok(true)`: the server has it now. An error is
/// returned after the marks took note of it (a definitive refusal, a 422
/// for a reader the server does not know included, is not retried until the
/// sidecar changes).
#[allow(clippy::too_many_arguments)]
fn push_and_mark(
    config: &Config,
    client: &Client,
    halt: &Halt,
    item: &ManifestItem,
    sdr_dir: &Path,
    local: u64,
    whose: Whose,
    text: &str,
    marks: &mut Marks,
    report: &mut SyncReport,
) -> Result<bool, ApiError> {
    let what = match whose {
        Whose::Live(_) => format!("reading state of {:?}", item.title),
        Whose::Aside(reader) => {
            format!("reading state of {:?} put aside for reader {reader}", item.title)
        }
    };
    match push_sidecar(config, client, halt, &item.id, sdr_dir, local, whose, text) {
        Ok(PushOutcome::Pushed) => {
            report.pushed_states += 1;
            marks.pushed_sdr_mtime = local;
            marks.rejected_sdr_mtime = 0;
            marks.rejected_too_large = false;
            Ok(true)
        }
        Ok(PushOutcome::Changed) => {
            logln!("{what} changed while it was being packed; will push next pass");
            Ok(false)
        }
        Ok(PushOutcome::Moved) => {
            logln!(
                "{what}: the book was opened by another reader before it was packed; will \
                 push next pass"
            );
            Ok(false)
        }
        Ok(PushOutcome::TooLarge) => {
            logln!(
                "{what} is over {} bytes; not uploading it until it changes",
                sdr::MAX_BUNDLE_BYTES
            );
            marks.rejected_sdr_mtime = local;
            marks.rejected_too_large = true;
            report.skip(&item.id, Skip::TooLarge);
            Ok(false)
        }
        Err(error) => {
            if error.is_definitive_rejection() {
                logln!(
                    "server refused the {what} ({error}); not retrying until the sidecar changes"
                );
                marks.rejected_sdr_mtime = local;
                marks.rejected_too_large = false;
            }
            Err(error)
        }
    }
}

/// Room for restoring a bundle next to the book: the free space minus
/// MIN_FREE_MB, capped. `None` = cannot tell (fail closed).
fn unpack_budget(config: &Config) -> Option<u64> {
    let free = guard::nearest_existing(&config.document_dir).and_then(|d| device::free_bytes(&d))?;
    Some(free.saturating_sub(config.min_free_bytes()).min(sdr::MAX_UNPACKED_BYTES))
}

/// Exchanges one tracked book's reading state: first pushes what the device
/// has that the server has not seen (even when the server holds something
/// newer — it lands in this device's own slot), then applies the server's
/// newer state. A push that was due and did not go through DOES hold the
/// apply back: the apply moves the local sidecar to a backup and the next one
/// prunes it, so state the server never received would be lost. The first
/// error is returned once both were tried.
///
/// Under reader positions the live sidecar is its holder's: it is pushed
/// under the holder's name and applied to from the holder's own state
/// (`reading_states[holder]`; no entry, no apply — never the unnamed
/// `reading_state`, which is the owner's). Every sidecar put aside is pushed
/// under its reader's name by the same rules, from its own marks, and never
/// applied to.
fn sync_reading_state(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
    report: &mut SyncReport,
    apply_ok: bool,
) -> Result<(), ApiError> {
    let Some(book_path) = state.books.get(&item.id).map(|book| book.path.clone()) else {
        return Ok(());
    };
    let sdr_dir = sdr::sdr_dir_for(&book_path);
    let seen = sidecars_of(config, halt, state, &item.id, &book_path)?;
    let Some(book_state) = state.books.get(&item.id).cloned() else {
        return Ok(());
    };
    let holder = seen.holder.as_deref();
    let server = match holder {
        Some(holder) => item.reading_states.get(holder),
        None => item.reading_state.as_ref(),
    };
    let server_mtime = server.map(|s| s.mtime);
    let opened = positions::opened_at(config, &item.id);
    let plan = reading_state_plan(config, &book_state, &sdr_dir, server_mtime, apply_ok, opened);
    for reason in &plan.skipped {
        report.skip(&item.id, *reason);
    }
    if plan.rejected {
        logln!(
            "not uploading the reading state of {:?} again: the server refused this version \
             (waiting for the sidecar to change)",
            item.title
        );
    }

    let mut first_error: Option<ApiError> = None;
    let mut note = |error: ApiError| {
        first_error.get_or_insert(error);
    };
    // Local state the server has not seen (a push is due, or was refused):
    // it must reach the server before anything replaces it.
    let mut unsaved_local = plan.push.is_some() || plan.rejected;

    if let Some(local) = plan.push {
        let mut marks = book_state.marks();
        let live = Whose::Live(holder);
        let text = places::upload_text(config, &item.id, &book_state, &sdr_dir, local, holder);
        let pushed = push_and_mark(
            config, client, halt, item, &sdr_dir, local, live, &text, &mut marks, report,
        );
        if let Some(book) = state.books.get_mut(&item.id) {
            book.set_marks(marks);
        }
        match pushed {
            Ok(true) => unsaved_local = false,
            Ok(false) => {}
            Err(error) => note(error),
        }
    }

    if let Some(error) = push_aside(config, client, halt, state, item, &seen, report) {
        note(error);
    }

    if let (Some(_), true) = (plan.apply, unsaved_local) {
        logln!(
            "not applying the server's reading state of {:?} yet: the local state could not be \
             uploaded first",
            item.title
        );
    } else if let (Some(_), Some(server)) = (plan.apply, server) {
        match apply_server_state(config, client, halt, item, &sdr_dir, server, holder, report) {
            Ok(Some(text)) => {
                if let Some(book) = state.books.get_mut(&item.id) {
                    book.texts.remove(&book.applied_sdr_mtime);
                    book.applied_sdr_mtime = server.mtime;
                    places::notes_from(book, holder, &text);
                    if !text.is_empty() && text != book.sha256 {
                        book.texts.insert(server.mtime, text);
                    }
                }
            }
            Ok(None) => {}
            Err(error) => note(error),
        }
    }

    first_error.map_or(Ok(()), Err)
}

/// Pushes the sidecars put aside for the other readers of `item`'s book
/// (`seen.aside`): each from its own directory, under its own reader's name,
/// by its own marks in `BookState::slots`. All are tried; the first error
/// is returned.
fn push_aside(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
    seen: &positions::Seen,
    report: &mut SyncReport,
) -> Option<ApiError> {
    let mut first_error = None;
    for (reader, mtime) in &seen.aside {
        let before = state
            .books
            .get(&item.id)
            .and_then(|book| book.slots.get(reader).copied())
            .unwrap_or_default();
        let local = match push_plan(config, &before, *mtime) {
            PushPlan::Push(local) => local,
            PushPlan::Refused { too_large } => {
                if too_large {
                    report.skip(&item.id, Skip::TooLarge);
                }
                continue;
            }
            PushPlan::Nothing => continue,
        };
        let Some(aside_dir) = positions::stash_dir(config, &item.id, reader) else {
            continue;
        };
        let mut marks = before;
        let aside = Whose::Aside(reader);
        let text = state
            .books
            .get(&item.id)
            .map(|book| {
                places::upload_text(config, &item.id, book, &aside_dir, local, Some(reader.as_str()))
            })
            .unwrap_or_default();
        let pushed = push_and_mark(
            config, client, halt, item, &aside_dir, local, aside, &text, &mut marks, report,
        );
        if marks != before {
            if let Some(book) = state.books.get_mut(&item.id) {
                book.slots.insert(reader.clone(), marks);
            }
        }
        if let Err(error) = pushed {
            first_error.get_or_insert(error);
        }
    }
    first_error
}

/// The light side of a tracked book whose file is about to be replaced
/// under a new name: only its sidecars put aside are pushed (`push_aside`).
/// The live one is left to the replacement, which pushes it right before it
/// discards it.
fn push_put_aside(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
    report: &mut SyncReport,
) -> Result<(), ApiError> {
    let Some(book_path) = state.books.get(&item.id).map(|book| book.path.clone()) else {
        return Ok(());
    };
    let seen = sidecars_of(config, halt, state, &item.id, &book_path)?;
    push_aside(config, client, halt, state, item, &seen, report).map_or(Ok(()), Err)
}

/// Fetches the server's bundle for `item` and restores it over `sdr_dir`,
/// the live sidecar (the old one is kept as a backup). `server` is the state
/// the manifest announced for it and `holder` whose it is: with a holder the
/// bundle is that reader's own, and it is unpacked only while they still
/// hold the live sidecar. `Ok(Some(_))` when it was applied: the file its
/// offsets count in, empty when Folio did not say.
#[allow(clippy::too_many_arguments)]
fn apply_server_state(
    config: &Config,
    client: &Client,
    halt: &Halt,
    item: &ManifestItem,
    sdr_dir: &Path,
    server: &api::ReadingStateSummary,
    holder: Option<&str>,
    report: &mut SyncReport,
) -> Result<Option<String>, ApiError> {
    // The unpack writes next to the book; keep MIN_FREE_MB free.
    let budget = match unpack_budget(config) {
        Some(budget) if budget > 0 => budget,
        _ => {
            report.skip(&item.id, Skip::LowSpace);
            return Ok(None);
        }
    };
    let bundle = match client.fetch_reading_state(&item.id, holder) {
        Ok(Some(bundle)) => bundle,
        Ok(None) => return Ok(None), // the server has nothing after all
        Err(ApiError::TooLarge(what)) => {
            logln!("not applying the reading state of {:?}: {what}", item.title);
            report.skip(&item.id, Skip::TooLarge);
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    // What the manifest promised is what gets written into the reader's
    // sidecar: a bundle that changed in between (another device pushed) is
    // not unpacked; the next pass sees the new manifest.
    if let Some(promised) = server.sha256.as_deref() {
        let actual = api::hex(&sha2::Sha256::digest(&bundle.bytes));
        if !promised.eq_ignore_ascii_case(&actual) {
            logln!(
                "not applying the reading state of {:?}: the bundle's sha256 is not the one \
                 the manifest announced; will retry next pass",
                item.title
            );
            return Ok(None);
        }
    }
    {
        // The unpack moves the live sidecar away and another into its place:
        // under the sidecar lock, so Folio Home cannot swap in between.
        let _lock = sidecar_lock(halt)?;
        // Last safe point before the sidecar is swapped.
        if halt.now() {
            return Err(ApiError::Interrupted);
        }
        let same_holder = positions::current(config, &item.id)
            .is_some_and(|now| now.holder.as_deref() == holder);
        if !same_holder {
            logln!(
                "not applying the reading state of {:?}: the book was opened by another reader \
                 meanwhile; will retry next pass",
                item.title
            );
            return Ok(None);
        }
        let backup = sdr::unpack_limited(&bundle.bytes, sdr_dir, budget)?;
        if let Some(backup) = backup {
            logln!("local sidecar backed up to {}", backup.display());
            // One backup per book is the safety net; older ones
            // only eat userstore space.
            sdr::prune_backups(sdr_dir, &backup);
        }
        set_dir_mtimes(sdr_dir, server.mtime);
    }
    lipc::trigger_catalog_update(config);
    report.applied_states += 1;
    Ok(Some(bundle.text.unwrap_or_default()))
}

/// After restoring a bundle the extracted files carry "now" as mtime,
/// which would immediately look like fresh local changes and bounce back
/// to the server. Pin them to the server-side content mtime instead.
fn set_dir_mtimes(dir: &std::path::Path, unix_secs: u64) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            set_dir_mtimes(&path, unix_secs);
        }
        log_filetime(&path, unix_secs);
    }
    log_filetime(dir, unix_secs);
}

fn log_filetime(path: &Path, unix_secs: u64) {
    if let Err(error) = filetime_set(path, unix_secs) {
        // The restored file keeps "now" as mtime and will look like a fresh
        // local change next pass (one redundant upload, not a loss).
        logln!("could not pin the mtime of {}: {error}", path.display());
    }
}

/// Dates the file at `path` (see `state::set_file_time` for why the access
/// time goes with the modification time).
///
/// `unix_secs` comes from the server. `UNIX_EPOCH + Duration` panics on
/// overflow, and the release profile aborts on panic — so an absurd value
/// is an error here, not a dead daemon.
fn filetime_set(path: &std::path::Path, unix_secs: u64) -> std::io::Result<()> {
    let time = std::time::UNIX_EPOCH
        .checked_add(Duration::from_secs(unix_secs))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("mtime {unix_secs} is out of range"),
            )
        })?;
    let file = fs::File::options().write(true).open(path);
    match file {
        Ok(file) => crate::state::set_file_time(&file, time),
        // Directories can't be opened for write on all platforms; ignore.
        Err(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, sha: &str, state_mtime: Option<u64>) -> ManifestItem {
        ManifestItem {
            id: id.into(),
            title: "T".into(),
            author: None,
            format: "azw3".into(),
            filename: "T.azw3".into(),
            size: 1,
            sha256: sha.into(),
            url: format!("/api/v1/books/{id}/file"),
            thumbnail: None,
            reading_state: state_mtime.map(|mtime| crate::api::ReadingStateSummary { mtime, sha256: None }),
            reading_states: std::collections::BTreeMap::new(),
            home: None,
            resume: std::collections::BTreeMap::new(),
        }
    }

    /// The sidecar lock of a test pass: a file beside its pass lock.
    pub(super) fn sdr_locks(lock_paths: &[PathBuf]) -> Vec<PathBuf> {
        lock_paths.iter().map(|path| path.with_file_name("kindled-sdr.lock")).collect()
    }

    /// What appmgrd says in a test unless the test says otherwise: the
    /// browser is in front, as when Folio Home is on the screen.
    pub(super) fn browser_in_front() -> Option<Arc<dyn Fn() -> Option<String> + Send + Sync>> {
        Some(Arc::new(|| Some(lipc::APP_BROWSER.to_string())))
    }

    #[test]
    fn download_decision_covers_new_changed_and_missing() {
        // The real decision function, over a real directory.
        let dir = std::env::temp_dir().join(format!("kindled-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut config = Config::defaults("http://h:1", &dir, &dir);
        config.min_free_mb = 0;
        config.book_in_use_secs = 0;
        let path = dir.join("T.azw3");
        let wanted = item("a", "bb", None);
        let state_with = |sha: &str| BookState {
            path: path.clone(),
            sha256: sha.into(),
            ..Default::default()
        };

        // Unknown book: download.
        assert_eq!(
            download_plan(&config, None, &wanted, &path),
            DownloadPlan::Download { replaces: false }
        );
        // Known, same sha, file present: keep.
        fs::write(&path, b"x").unwrap();
        assert_eq!(
            download_plan(&config, Some(&state_with("bb")), &wanted, &path),
            DownloadPlan::Keep
        );
        // Changed sha: download again, replacing the file.
        assert_eq!(
            download_plan(&config, Some(&state_with("aa")), &wanted, &path),
            DownloadPlan::Download { replaces: true }
        );
        // Same sha but the file is gone: download again.
        fs::remove_file(&path).unwrap();
        assert_eq!(
            download_plan(&config, Some(&state_with("bb")), &wanted, &path),
            DownloadPlan::Download { replaces: false }
        );
        // AUTO_DOWNLOAD off: the same decisions become a recorded skip.
        config.auto_download = false;
        assert_eq!(
            download_plan(&config, None, &wanted, &path),
            DownloadPlan::Skip(Skip::AutoDownloadOff)
        );
        assert_eq!(
            download_plan(&config, Some(&state_with("bb")), &wanted, &path),
            DownloadPlan::Skip(Skip::AutoDownloadOff)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn contained_join_allows_plain_filenames() {
        let base = Path::new("/mnt/us/documents/PrivateCloud");
        assert_eq!(
            contained_join(base, "Some Book.azw3"),
            Some(base.join("Some Book.azw3"))
        );
        assert_eq!(
            contained_join(base, "thumbnail_uuid_EBOK_portrait.jpg"),
            Some(base.join("thumbnail_uuid_EBOK_portrait.jpg"))
        );
    }

    #[test]
    fn contained_join_rejects_parent_traversal() {
        let base = Path::new("/mnt/us/documents/PrivateCloud");
        assert_eq!(contained_join(base, "../etc/passwd"), None);
    }

    #[test]
    fn contained_join_rejects_absolute_paths() {
        let base = Path::new("/mnt/us/documents/PrivateCloud");
        assert_eq!(contained_join(base, "/abs/path"), None);
    }

    #[test]
    fn contained_join_rejects_embedded_separators() {
        let base = Path::new("/mnt/us/documents/PrivateCloud");
        assert_eq!(contained_join(base, "a/b"), None);
    }

    #[test]
    fn contained_join_rejects_dot_dot() {
        let base = Path::new("/mnt/us/documents/PrivateCloud");
        assert_eq!(contained_join(base, ".."), None);
    }

    #[test]
    fn contained_join_rejects_empty_and_current_dir() {
        let base = Path::new("/mnt/us/documents/PrivateCloud");
        assert_eq!(contained_join(base, ""), None);
        assert_eq!(contained_join(base, "."), None);
    }

    #[test]
    fn is_contained_accepts_only_plain_files_directly_inside_base() {
        let base = Path::new("/mnt/us/documents/PrivateCloud");
        assert!(is_contained(base, &base.join("Some Book.azw3")));

        assert!(!is_contained(base, base));
        assert!(!is_contained(base, Path::new("/mnt/us/documents/Other.azw3")));
        assert!(!is_contained(base, &base.join("sub").join("Book.azw3")));
        assert!(!is_contained(base, &base.join("..").join("Book.azw3")));
        assert!(!is_contained(base, &base.join("..")));
        assert!(!is_contained(base, Path::new("Book.azw3")));
        assert!(!is_contained(base, Path::new("/")));
        assert!(!is_contained(base, Path::new("")));
    }

    #[test]
    fn filetime_set_rejects_an_overflowing_mtime_instead_of_panicking() {
        let dir = std::env::temp_dir().join(format!("kindled-sync-mtime-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f");
        fs::write(&file, b"x").unwrap();

        assert!(filetime_set(&file, u64::MAX).is_err());
        set_dir_mtimes(&dir, u64::MAX); // must not panic either
        assert!(filetime_set(&file, 1_700_000_000).is_ok());
        assert_eq!(sdr::latest_mtime(&dir), Some(1_700_000_000));
        // The access time goes with it: the Kindle's userstore dates a file
        // "now" when only the modification time is named.
        let pinned = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(fs::metadata(&file).unwrap().accessed().unwrap(), pinned);

        fs::remove_dir_all(&dir).unwrap();
    }

    // ---- end-to-end passes against a throwaway local HTTP server ----

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU16, Ordering};
    use std::sync::{Arc, Mutex};

    thread_local! {
        /// Makes `same_file` say "different" and `old_name_still_listed` say
        /// "gone": a userstore that fails to show two spellings as one file.
        pub(super) static FILESYSTEM_HIDES_ALIASES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[cfg(feature = "hardening")]
    use crate::hardening::testenv::Scratch;

    #[derive(Debug, Clone)]
    struct Request {
        method: String,
        path: String,
        body: Vec<u8>,
        /// The `X-Reader-Id` header: whose sidecar a reading-state request is.
        reader: Option<String>,
        /// The `X-Book-Sha256` header: the file its offsets count in.
        text: Option<String>,
    }

    struct TestServer {
        url: String,
        requests: Arc<Mutex<Vec<Request>>>,
    }

    impl TestServer {
        /// Serves `handler(request) -> (status, body)` on a loopback port
        /// until the test process exits.
        fn start(handler: impl Fn(&Request) -> (u16, Vec<u8>) + Send + 'static) -> TestServer {
            TestServer::start_with(move |request| {
                let (status, body) = handler(request);
                (status, String::new(), body)
            })
        }

        /// The same with header lines of the answer's own, each ended by CRLF.
        fn start_with(
            handler: impl Fn(&Request) -> (u16, String, Vec<u8>) + Send + 'static,
        ) -> TestServer {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&requests);
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let Some(request) = read_request(&mut stream) else { continue };
                    let (status, headers, body) = handler(&request);
                    log.lock().unwrap().push(request);
                    let head = format!(
                        "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                }
            });
            TestServer { url, requests }
        }

        fn count(&self, method: &str, path_prefix: &str) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.method == method && r.path.starts_with(path_prefix))
                .count()
        }

        fn last_body(&self, method: &str, path_prefix: &str) -> serde_json::Value {
            let requests = self.requests.lock().unwrap();
            let request = requests
                .iter()
                .rev()
                .find(|r| r.method == method && r.path.starts_with(path_prefix))
                .expect("request was made");
            serde_json::from_slice(&request.body).unwrap()
        }
    }

    fn read_request(stream: &mut std::net::TcpStream) -> Option<Request> {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                return None;
            }
            raw.extend_from_slice(&chunk[..read]);
        };
        let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
        let mut lines = head.lines();
        let mut request_line = lines.next()?.split_whitespace();
        let method = request_line.next()?.to_string();
        let path = request_line.next()?.to_string();
        let headers: Vec<(&str, &str)> = lines.filter_map(|line| line.split_once(':')).collect();
        let header = |wanted: &str| {
            headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
                .map(|(_, value)| value.trim().to_string())
        };
        let length = header("content-length").and_then(|value| value.parse::<usize>().ok()).unwrap_or(0);
        let (reader, text) = (header("x-reader-id"), header("x-book-sha256"));
        let mut body = raw[header_end..].to_vec();
        while body.len() < length {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        Some(Request { method, path, body, reader, text })
    }

    const STATUS_URL: &str = "/api/v1/device/status";

    fn json(value: serde_json::Value) -> (u16, Vec<u8>) {
        (200, value.to_string().into_bytes())
    }

    struct Fixture {
        root: PathBuf,
        config: Config,
        lock_paths: Vec<PathBuf>,
    }

    impl Fixture {
        fn new(tag: &str, server_url: &str, hardening: bool) -> Fixture {
            let root = std::env::temp_dir().join(format!("kindled-e2e-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let docs = root.join("docs");
            fs::create_dir_all(&docs).unwrap();
            let mut config = Config::defaults(server_url, &root, &docs);
            config.api_token = "tok".into();
            config.thumbnail_dir = root.join("no-thumbnails");
            config.clippings_path = root.join("no-clippings.txt");
            config.hardening = hardening;
            // Everything on except lipc (nothing is spawned in tests
            // anyway); tests turn individual switches off.
            config.sdr_apply = true;
            config.removals = true;
            config.thumbnails = true;
            // No book is "open" just because a test wrote its sidecar a
            // moment ago; the in-use tests turn this on.
            config.book_in_use_secs = 0;
            let lock_paths = vec![root.join("kindled.lock")];
            Fixture { root, config, lock_paths }
        }

        fn docs(&self) -> &Path {
            &self.config.document_dir
        }

        /// One pass. Retries briefly while the lock reads as busy: flock
        /// belongs to the open file description, and a child forked by a
        /// concurrently running test (lipc, chattr…) can hold a copy of a
        /// just-dropped lock fd until it execs.
        fn run(&self) -> SyncReport {
            for _ in 0..200 {
                let report = run_with_lock(&self.config, &self.lock_paths).unwrap();
                if !report.skipped_locked {
                    return report;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("pass lock stayed busy for 2 s");
        }

        /// What `run` passes: this fixture's own lock files, no firmware, no
        /// userstore guard.
        fn options(&self) -> PassOptions {
            PassOptions {
                lock_paths: self.lock_paths.clone(),
                sdr_lock_paths: sdr_locks(&self.lock_paths),
                firmware: None,
                check_userstore: false,
                stop_hook: None,
                root_dev: None,
                foreground: browser_in_front(),
            }
        }

        /// One pass with explicit options (firmware, guard).
        fn run_opts(&self, firmware: Option<&str>, check_userstore: bool) -> SyncReport {
            let options = PassOptions {
                lock_paths: self.lock_paths.clone(),
                sdr_lock_paths: sdr_locks(&self.lock_paths),
                firmware: firmware.map(str::to_string),
                check_userstore,
                stop_hook: None,
                root_dev: None,
                foreground: browser_in_front(),
            };
            run_pass(&self.config, &options).unwrap()
        }

        /// A book file plus a sidecar holding one position file.
        fn book(&self, name: &str) -> PathBuf {
            let path = self.docs().join(name);
            fs::write(&path, b"book").unwrap();
            let sdr_dir = sdr::sdr_dir_for(&path);
            fs::create_dir_all(&sdr_dir).unwrap();
            fs::write(sdr_dir.join("position.mbp1"), b"progress").unwrap();
            path
        }

        fn track(&self, id: &str, path: &Path) {
            let mut state = State::load(&self.config.state_file);
            state.books.insert(
                id.into(),
                BookState { path: path.to_path_buf(), sha256: "old".into(), ..Default::default() },
            );
            state.save(&self.config.state_file).unwrap();
        }

        fn state(&self) -> State {
            State::load(&self.config.state_file)
        }

        /// The trusted firmware string in `firmware.accepted`.
        fn fingerprint(&self) -> Option<String> {
            crate::state::read_firmware_file(&guard::firmware_file(&self.config)).unwrap()
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.docs())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).ok();
        }
    }

    fn removal_manifest(id: &str, filename: &str) -> serde_json::Value {
        serde_json::json!({
            "items": [],
            "version": 4,
            "removals": [{"id": id, "filename": filename, "ack_url": "/api/v1/removals/1/ack"}],
            "status_url": STATUS_URL,
        })
    }

    /// Manifest + ack + status always succeed; reading-state PUTs answer
    /// with whatever `put_status` currently holds.
    /// A reading-state PUT answer. A 404 carries the JSON error body the
    /// Folio API renders — the only kind of 404 the daemon reads as "the
    /// server no longer knows this book".
    fn put_reply(status: u16, request: &Request) -> (u16, Vec<u8>) {
        match status {
            404 => (404, br#"{"error":"book not found"}"#.to_vec()),
            200..=299 => json(serde_json::json!({
                "ok": true, "mtime": 0, "sha256": sha256_hex(&request.body)
            })),
            _ => (status, Vec::new()),
        }
    }

    fn removal_server(manifest: serde_json::Value, put_status: Arc<AtomicU16>) -> TestServer {
        TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("PUT", _) => put_reply(put_status.load(Ordering::SeqCst), request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        })
    }

    #[test]
    fn reader_policy_needs_both_the_device_opt_in_and_a_server_policy() {
        let asks = Some(DeviceSettings { modern_reader: true, freeze_experiments: true });
        let off = Fixture::new("policy-off", "http://127.0.0.1:1", false);
        let on = Fixture::new("policy-on", "http://127.0.0.1:1", true);

        assert!(reader_policy(&off.config, asks).is_none());
        assert!(reader_policy(&off.config, None).is_none());
        // Opted in, but an older server sent no policy: still nothing —
        // NOT a defaulted all-false policy, which would actively revert.
        assert!(reader_policy(&on.config, None).is_none());

        let policy = reader_policy(&on.config, asks).unwrap();
        assert!(policy.modern_reader && policy.freeze_experiments);
        let revert = reader_policy(&on.config, Some(DeviceSettings::default())).unwrap();
        assert!(!revert.modern_reader && !revert.freeze_experiments);
    }

    fn settings_manifest(settings: Option<serde_json::Value>) -> serde_json::Value {
        let mut manifest = serde_json::json!({"version": 4, "items": [], "status_url": STATUS_URL});
        if let Some(settings) = settings {
            manifest["device_settings"] = settings;
        }
        manifest
    }

    #[cfg(feature = "hardening")]
    fn var_local_names(scratch: &Scratch) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&scratch.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(feature = "hardening")]
    #[test]
    fn hardening_off_touches_nothing_in_var_local_whatever_the_server_sends() {
        let var_local = Scratch::new("e2e-off");

        // The server asks for everything: nothing is created.
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(Some(
                serde_json::json!({"modern_reader": true, "freeze_experiments": true}),
            ))),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("hard-off-apply", &server.url, false);
        let report = fixture.run();
        assert!(report.errors.is_empty());
        assert!(var_local_names(&var_local).is_empty());
        // Reported as "unknown", never as an applied or legacy mode.
        let status = server.last_body("POST", STATUS_URL);
        assert_eq!(status["reader_mode"], "unknown");
        assert_eq!(status["experiments_frozen"], false);

        // The server asks to revert: an existing marker and weblab cache
        // are left exactly as they are.
        fs::write(var_local.dir.join("ENABLE_KPPREADER"), b"").unwrap();
        fs::write(var_local.dir.join("kindleforeink_weblabs.json"), b"{}").unwrap();
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(Some(
                serde_json::json!({"modern_reader": false, "freeze_experiments": false}),
            ))),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("hard-off-revert", &server.url, false);
        fixture.run();
        assert_eq!(
            var_local_names(&var_local),
            vec!["ENABLE_KPPREADER", "kindleforeink_weblabs.json"]
        );
        assert_eq!(server.last_body("POST", STATUS_URL)["reader_mode"], "unknown");
    }

    #[cfg(feature = "hardening")]
    #[test]
    fn hardening_on_without_device_settings_touches_nothing() {
        let var_local = Scratch::new("e2e-on-absent");
        fs::write(var_local.dir.join("ENABLE_KPPREADER"), b"").unwrap();

        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(None)),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("hard-on-absent", &server.url, true);
        fixture.run();

        // Not removed (an all-false default policy would have removed it).
        assert_eq!(var_local_names(&var_local), vec!["ENABLE_KPPREADER"]);
        assert_eq!(server.last_body("POST", STATUS_URL)["reader_mode"], "unknown");
    }

    #[cfg(feature = "hardening")]
    #[test]
    fn hardening_on_with_device_settings_follows_the_server_policy() {
        let var_local = Scratch::new("e2e-on");
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(Some(
                serde_json::json!({"modern_reader": true, "freeze_experiments": false}),
            ))),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("hard-on", &server.url, true);
        fixture.run_opts(Some("Kindle 5.19.2"), false);

        assert!(var_local.dir.join("ENABLE_KPPREADER").exists());
        assert_eq!(server.last_body("POST", STATUS_URL)["reader_mode"], "kpp_pending");
    }

    #[cfg(feature = "hardening")]
    #[test]
    fn hardening_on_with_an_unlisted_firmware_touches_nothing() {
        let var_local = Scratch::new("e2e-fw-refuse");
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(Some(
                serde_json::json!({"modern_reader": true, "freeze_experiments": true}),
            ))),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("hard-fw-refuse", &server.url, true);
        fixture.run_opts(Some("Kindle 6.0.0"), false);
        assert!(var_local_names(&var_local).is_empty());
        assert_eq!(server.last_body("POST", STATUS_URL)["reader_mode"], "unknown");
    }

    #[test]
    fn a_busy_lock_skips_the_pass_without_touching_anything() {
        // Nothing listens on this port: any request would fail the pass.
        let fixture = Fixture::new("lock-busy", "http://127.0.0.1:1", false);
        let book = fixture.book("Book.azw3");
        fs::create_dir_all(fixture.docs().join(".Book.sdr.unpack-1-2")).unwrap();
        let before = fixture.names();

        let held = lock::acquire(&fixture.lock_paths);
        assert!(matches!(held, PassLock::Held(_)));

        let report = run_with_lock(&fixture.config, &fixture.lock_paths).unwrap();
        assert!(report.skipped_locked);
        assert!(report.errors.is_empty());
        assert_eq!(fixture.names(), before);
        assert!(book.exists());
        assert!(!fixture.config.state_file.exists());
        drop(held);
    }

    #[test]
    fn a_pass_does_nothing_when_no_lock_file_can_be_opened() {
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(None)),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("lock-none", &server.url, false);
        let unopenable = vec![fixture.root.join("missing").join("kindled.lock")];
        // Fail closed: no lock, no pass (not a single request) — and a failed
        // pass, not a quiet "busy" skip (last-sync.txt, exit code, backoff).
        let error = run_with_lock(&fixture.config, &unopenable).expect_err("must fail");
        assert!(error.to_string().contains("no usable lock file"), "{error}");
        assert_eq!(server.count("GET", "/api/v1/manifest"), 0);
    }

    #[test]
    fn an_unchanged_pass_does_not_rewrite_state() {
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(None)),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("no-rewrite", &server.url, false);
        let book = fixture.book("Book.azw3");
        fixture.track("a", &book);
        // Not in the (empty) manifest: already flagged by an earlier pass.
        let mut state = fixture.state();
        state.books.get_mut("a").unwrap().orphan = true;
        state.save(&fixture.config.state_file).unwrap();
        let backup = fixture.config.state_file.with_extension("json.bak");
        fs::remove_file(&backup).ok();
        let before = fs::read(&fixture.config.state_file).unwrap();

        fixture.run();

        // A save would have refreshed the backup from the existing primary.
        assert!(!backup.exists());
        assert_eq!(fs::read(&fixture.config.state_file).unwrap(), before);
    }

    #[test]
    fn save_if_changed_saves_exactly_when_disk_is_behind() {
        let fixture = Fixture::new("save-if-changed", "http://127.0.0.1:1", false);
        let path = &fixture.config.state_file;
        let mut state = State::default();

        // Unknown on-disk content: always save, even an empty state.
        let mut saved = None;
        save_if_changed(&state, &mut saved, path).unwrap();
        assert!(path.exists());
        assert_eq!(saved.as_ref(), Some(&state));

        // Nothing changed: the file is not touched.
        fs::remove_file(path).unwrap();
        save_if_changed(&state, &mut saved, path).unwrap();
        assert!(!path.exists());

        // Changed: saved, and the snapshot follows.
        state.clippings_pushed_mtime = 9;
        save_if_changed(&state, &mut saved, path).unwrap();
        assert_eq!(State::load(path).clippings_pushed_mtime, 9);
        assert_eq!(saved.as_ref(), Some(&state));
    }

    #[test]
    fn a_state_recovered_from_backup_is_written_back_even_if_nothing_changes() {
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(None)),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("recover-save", &server.url, false);
        let book = fixture.book("Book.azw3");
        fixture.track("a", &book);
        let backup = fixture.config.state_file.with_extension("json.bak");
        fs::copy(&fixture.config.state_file, &backup).unwrap();
        fs::write(&fixture.config.state_file, b"{ truncated").unwrap();

        fixture.run();

        // The primary is valid again and still knows the book.
        let bytes = fs::read(&fixture.config.state_file).unwrap();
        let state: State = serde_json::from_slice(&bytes).unwrap();
        assert!(state.books.contains_key("a"));
    }

    #[test]
    fn removal_deletes_the_recorded_file_and_nothing_else() {
        let put_status = Arc::new(AtomicU16::new(200));
        // The server now calls the deliverable something else.
        let server = removal_server(removal_manifest("a", "Renamed.mobi"), put_status);
        let fixture = Fixture::new("removal-recorded", &server.url, false);
        let actual = fixture.book("Actual.azw3");
        fixture.track("a", &actual);
        fs::create_dir_all(fixture.docs().join("Actual.sdr.bak-5")).unwrap();
        // A bystander that happens to carry the manifest's name, another
        // book with its sidecar and backup, and an unrelated user file.
        fs::write(fixture.docs().join("Renamed.mobi"), b"not ours").unwrap();
        let other = fixture.book("Actual 2.azw3");
        fixture.track("b", &other);
        fs::create_dir_all(fixture.docs().join("Actual 2.sdr.bak-5")).unwrap();
        fs::write(fixture.docs().join("notes.txt"), b"user file").unwrap();

        let report = fixture.run();

        assert_eq!(report.removed, 1);
        assert!(report.errors.is_empty());
        assert_eq!(
            fixture.names(),
            vec!["Actual 2.azw3", "Actual 2.sdr", "Actual 2.sdr.bak-5", "Renamed.mobi", "notes.txt"]
        );
        assert!(fixture.docs().join("Actual 2.sdr").join("position.mbp1").exists());
        // Final reading state pushed, removal acked, state entry dropped.
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 1);
        let state = fixture.state();
        assert!(!state.books.contains_key("a"));
        assert!(state.books.contains_key("b"));
    }

    #[test]
    fn removal_with_an_unknown_id_still_deletes_by_manifest_filename() {
        let put_status = Arc::new(AtomicU16::new(200));
        let server = removal_server(removal_manifest("unknown", "Gone.azw3"), put_status);
        let fixture = Fixture::new("removal-unknown", &server.url, false);
        fixture.book("Gone.azw3");
        fixture.book("Stays.azw3");

        let report = fixture.run();

        assert_eq!(report.removed, 1);
        assert_eq!(fixture.names(), vec!["Stays.azw3", "Stays.sdr"]);
        // No watermarks to compare against: the final push is still tried,
        // against default watermarks, before the sidecar goes.
        assert_eq!(server.count("PUT", "/api/v1/books/unknown/reading_state"), 1);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 1);
    }

    #[test]
    fn removal_never_deletes_through_a_recorded_path_outside_document_dir() {
        let put_status = Arc::new(AtomicU16::new(200));
        let server = removal_server(removal_manifest("a", "Gone.azw3"), put_status);
        let fixture = Fixture::new("removal-outside", &server.url, false);
        let elsewhere = fixture.root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let precious = elsewhere.join("Precious.azw3");
        fs::write(&precious, b"user file").unwrap();
        fs::create_dir_all(elsewhere.join("Precious.sdr")).unwrap();
        fixture.track("a", &precious);
        fixture.book("Gone.azw3");

        let report = fixture.run();

        assert_eq!(report.removed, 1);
        assert!(precious.exists());
        assert!(elsewhere.join("Precious.sdr").exists());
        // Fell back to the manifest filename inside DOCUMENT_DIR.
        assert!(fixture.names().is_empty());
    }

    #[test]
    fn removal_rejects_an_unsafe_manifest_filename_when_nothing_is_recorded() {
        let put_status = Arc::new(AtomicU16::new(200));
        let server = removal_server(removal_manifest("unknown", "../docs/Book.azw3"), put_status);
        let fixture = Fixture::new("removal-unsafe", &server.url, false);
        fixture.book("Book.azw3");

        let report = fixture.run();

        assert_eq!(report.removed, 0);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(fixture.names(), vec!["Book.azw3", "Book.sdr"]);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
    }

    #[test]
    fn removal_continues_when_the_final_push_gets_a_404() {
        let put_status = Arc::new(AtomicU16::new(404));
        let server = removal_server(removal_manifest("a", "Book.azw3"), put_status);
        let fixture = Fixture::new("removal-404", &server.url, false);
        let book = fixture.book("Book.azw3");
        fixture.track("a", &book);

        let report = fixture.run();

        assert_eq!(report.removed, 1);
        assert!(report.errors.is_empty());
        assert!(fixture.names().is_empty());
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 1);
        assert!(!fixture.state().books.contains_key("a"));
    }

    #[test]
    fn removal_keeps_everything_when_the_404_is_not_the_apis_own() {
        // A reverse proxy answering for a server that is being redeployed:
        // 404 with a plain-text body. Must NOT be read as "book unknown".
        let manifest = removal_manifest("a", "Book.azw3");
        let server = TestServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/v1/manifest") => json(manifest.clone()),
                ("PUT", _) => (404, b"404 page not found\n".to_vec()),
                _ => (200, br#"{"ok":true}"#.to_vec()),
            }
        });
        let fixture = Fixture::new("removal-proxy-404", &server.url, false);
        let book = fixture.book("Book.azw3");
        fixture.track("a", &book);

        let report = fixture.run();

        assert_eq!(report.removed, 0);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(fixture.names(), vec!["Book.azw3", "Book.sdr"]);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
        assert!(fixture.state().books.contains_key("a"));
    }

    #[test]
    fn removal_aborts_and_keeps_everything_when_the_final_push_fails_otherwise() {
        let put_status = Arc::new(AtomicU16::new(403));
        let server = removal_server(removal_manifest("a", "Book.azw3"), Arc::clone(&put_status));
        let fixture = Fixture::new("removal-403", &server.url, false);
        let book = fixture.book("Book.azw3");
        fixture.track("a", &book);

        let report = fixture.run();

        assert_eq!(report.removed, 0);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(fixture.names(), vec!["Book.azw3", "Book.sdr"]);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
        assert!(fixture.state().books.contains_key("a"));

        // Next pass, the server accepts the push: the removal completes.
        put_status.store(200, Ordering::SeqCst);
        assert_eq!(fixture.run().removed, 1);
        assert!(fixture.names().is_empty());
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        crate::api::hex(&Sha256::digest(bytes))
    }

    /// One item whose deliverable is now `filename`; reading-state PUTs
    /// answer with `put_status`.
    fn rename_server(filename: &str, put_status: Arc<AtomicU16>) -> TestServer {
        const NEW_BYTES: &[u8] = b"new-book-bytes";
        let manifest = serde_json::json!({
            "version": 4,
            "items": [{
                "id": "a", "title": "T", "format": "mobi", "filename": filename,
                "size": NEW_BYTES.len(), "sha256": sha256_hex(NEW_BYTES),
                "url": "/api/v1/books/a/file",
            }],
            "status_url": STATUS_URL,
        });
        TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => (200, NEW_BYTES.to_vec()),
            ("PUT", _) => put_reply(put_status.load(Ordering::SeqCst), request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        })
    }

    #[test]
    fn redownload_to_a_new_stem_keeps_the_old_sidecar_until_its_push_succeeds() {
        let put_status = Arc::new(AtomicU16::new(403));
        let server = rename_server("New.mobi", Arc::clone(&put_status));
        let fixture = Fixture::new("rename-push-fails", &server.url, false);
        let old = fixture.book("Old.azw3");
        fixture.track("a", &old);
        let old_sdr = sdr::sdr_dir_for(&old);
        fs::create_dir_all(fixture.docs().join("Old.sdr.bak-5")).unwrap();
        let unpushed = sdr::latest_mtime(&old_sdr).unwrap();

        // Push rejected: the old book and its sidecar stay, and nothing is
        // downloaded (the push comes first, so a failing push costs no
        // bytes); state still points at the old file.
        let report = fixture.run();
        assert_eq!(report.downloaded, 0);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(fixture.names(), vec!["Old.azw3", "Old.sdr", "Old.sdr.bak-5"]);
        assert!(old_sdr.join("position.mbp1").exists());
        assert_eq!(fixture.state().books["a"].path, old);
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0);

        // Next pass the push goes through: only now is the old sidecar
        // (and its backup) removed.
        put_status.store(200, Ordering::SeqCst);
        let report = fixture.run();
        assert_eq!(report.downloaded, 1);
        assert_eq!(report.pushed_states, 1);
        assert!(report.errors.is_empty());
        assert_eq!(fixture.names(), vec!["New.mobi"]);
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 1);
        let state = fixture.state();
        assert_eq!(state.books["a"].path, fixture.docs().join("New.mobi"));
        // The watermark restarts with the new stem (nothing sits next to the
        // new file yet); the push itself is on the server.
        assert_eq!(state.books["a"].pushed_sdr_mtime, 0);
        let _ = unpushed;
    }

    #[test]
    fn redownload_to_a_new_stem_proceeds_when_the_push_gets_a_404() {
        let put_status = Arc::new(AtomicU16::new(404));
        let server = rename_server("New.mobi", put_status);
        let fixture = Fixture::new("rename-push-404", &server.url, false);
        let old = fixture.book("Old.azw3");
        fixture.track("a", &old);

        let report = fixture.run();

        assert_eq!(report.downloaded, 1);
        assert!(report.errors.is_empty());
        assert_eq!(fixture.names(), vec!["New.mobi"]);
    }

    #[test]
    fn redownload_to_the_same_stem_keeps_the_shared_sidecar_and_pushes_nothing_early() {
        let put_status = Arc::new(AtomicU16::new(403));
        let server = rename_server("Old.mobi", put_status);
        let fixture = Fixture::new("rename-same-stem", &server.url, false);
        let old = fixture.book("Old.azw3");
        fixture.track("a", &old);
        // Other books and user files in the folder are never touched.
        fixture.book("Old 2.azw3");
        fs::write(fixture.docs().join("notes.txt"), b"user file").unwrap();

        let report = fixture.run();

        // The book is replaced; the sidecar is shared, so it survives. The
        // regular reading-state push afterwards fails (403) on its own.
        assert_eq!(report.downloaded, 1);
        assert_eq!(
            fixture.names(),
            vec!["Old 2.azw3", "Old 2.sdr", "Old.mobi", "Old.sdr", "notes.txt"]
        );
        assert!(fixture.docs().join("Old.sdr").join("position.mbp1").exists());
    }

    #[test]
    fn same_file_compares_device_and_inode_not_spelling() {
        let dir = std::env::temp_dir().join(format!("kindled-samefile-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (a, link, other) = (dir.join("Book.azw3"), dir.join("book.azw3"), dir.join("Other.azw3"));
        fs::write(&a, b"x").unwrap();
        fs::write(&other, b"x").unwrap();
        fs::hard_link(&a, &link).unwrap();
        assert!(same_file(&a, &link));
        assert!(same_file(&a, &a));
        // Same bytes and same letters-except-case are not enough.
        assert!(!same_file(&a, &other));
        assert!(!same_file(&a, &dir.join("missing")));
        assert!(!same_file(&dir.join("missing"), &dir.join("missing")));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A case-insensitive userstore makes `Old.azw3` and `old.azw3` one file;
    /// a hard link stands in for it (same device and inode).
    fn case_twin_fixture(tag: &str, removals: bool) -> (TestServer, Fixture, PathBuf) {
        let put_status = Arc::new(AtomicU16::new(200));
        let server = rename_server("old.azw3", put_status);
        let mut fixture = Fixture::new(tag, &server.url, false);
        fixture.config.removals = removals;
        let old = fixture.book("Old.azw3");
        fixture.track("a", &old);
        fs::hard_link(&old, fixture.docs().join("old.azw3")).unwrap();
        (server, fixture, old)
    }

    #[test]
    fn a_case_only_rename_never_deletes_the_file_it_just_placed() {
        let (_server, fixture, old) = case_twin_fixture("case-rename", true);
        let report = fixture.run();

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.downloaded, 1);
        // The new bytes sit under the manifest's spelling; the other spelling
        // (the same file on vfat) was not deleted behind it, nor its sidecar.
        assert_eq!(fs::read(fixture.docs().join("old.azw3")).unwrap(), b"new-book-bytes");
        assert!(old.exists(), "the old spelling was deleted: on vfat that is the new book");
        assert!(sdr::sdr_dir_for(&old).join("position.mbp1").exists());
        assert_eq!(fixture.state().books["a"].path, fixture.docs().join("old.azw3"));
        assert_eq!(report.removed, 0);
    }

    #[test]
    fn a_case_only_rename_with_a_failing_download_still_pushes_the_reading_state() {
        const NEW_BYTES: &[u8] = b"new-book-bytes";
        let manifest = serde_json::json!({
            "version": 4,
            "items": [{
                "id": "a", "title": "T", "format": "azw3", "filename": "old.azw3",
                "size": NEW_BYTES.len(), "sha256": sha256_hex(NEW_BYTES),
                "url": "/api/v1/books/a/file",
            }],
            "status_url": STATUS_URL,
        });
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => (500, b"nope".to_vec()),
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        for removals in [true, false] {
            let mut fixture = Fixture::new("case-failing-download", &server.url, false);
            fixture.config.removals = removals;
            let old = fixture.book("Old.azw3");
            fixture.track("a", &old);
            fs::hard_link(&old, fixture.docs().join("old.azw3")).unwrap();
            let report = fixture.run();
            assert_eq!(report.pushed_states, 1, "removals={removals}: {report:?}");
            assert_eq!(report.downloaded, 0);
            assert_eq!(report.errors.len(), 1);
        }
    }

    #[test]
    fn a_name_the_directory_no_longer_lists_is_never_deleted_even_when_the_inodes_disagree() {
        // A userstore that gives the two spellings of one file different
        // inode numbers: same_file says "different". The old spelling is gone
        // from the directory listing, so nothing is deleted behind the book.
        let (_server, fixture, old) = case_twin_fixture("case-rename-alias", true);
        tests::FILESYSTEM_HIDES_ALIASES.with(|hide| hide.set(true));
        let report = fixture.run();
        tests::FILESYSTEM_HIDES_ALIASES.with(|hide| hide.set(false));

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.downloaded, 1);
        assert_eq!(fs::read(fixture.docs().join("old.azw3")).unwrap(), b"new-book-bytes");
        assert!(old.exists(), "deleted the old spelling although the directory no longer lists it");
        assert!(sdr::sdr_dir_for(&old).join("position.mbp1").exists());
    }

    #[test]
    fn a_listed_old_name_is_recognised_and_a_missing_directory_counts_as_gone() {
        let dir = std::env::temp_dir().join(format!("kindled-listed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Old.azw3"), b"x").unwrap();
        assert!(old_name_still_listed(&dir.join("Old.azw3")));
        assert!(!old_name_still_listed(&dir.join("old.azw3")));
        assert!(!old_name_still_listed(&dir.join("nope").join("Old.azw3")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_case_only_rename_is_a_plain_rename_even_with_removals_off() {
        // Nothing is deleted, so REMOVALS=0 has nothing to hold back.
        let (_server, fixture, _old) = case_twin_fixture("case-rename-off", false);
        let report = fixture.run();
        assert_eq!((report.downloaded, report.errors.len()), (1, 0));
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(fs::read(fixture.docs().join("old.azw3")).unwrap(), b"new-book-bytes");
    }

    #[test]
    fn a_rename_to_a_different_file_still_deletes_the_old_one() {
        // The twin check must not turn real renames into leftovers.
        let put_status = Arc::new(AtomicU16::new(200));
        let server = rename_server("New.azw3", put_status);
        let fixture = Fixture::new("case-not-twin", &server.url, false);
        let old = fixture.book("Old.azw3");
        fixture.track("a", &old);
        let report = fixture.run();
        assert_eq!(report.downloaded, 1);
        assert!(!old.exists());
    }

    #[test]
    fn a_pass_sweeps_stale_scratch_dirs_but_leaves_fresh_ones() {
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(None)),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("sweep", &server.url, false);
        fixture.book("Book.azw3");
        let stale = fixture.docs().join(".Book.sdr.unpack-1-2");
        let fresh = fixture.docs().join(".Book.sdr.unpack-3-4");
        fs::create_dir_all(&stale).unwrap();
        fs::create_dir_all(&fresh).unwrap();
        fs::File::open(&stale)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - SCRATCH_MAX_AGE * 2)
            .unwrap();

        fixture.run();

        assert_eq!(fixture.names(), vec![".Book.sdr.unpack-3-4", "Book.azw3", "Book.sdr"]);
    }

    // ---- safety gates ----

    const BOOK_BYTES: &[u8] = b"book-bytes";

    fn one_book_manifest() -> serde_json::Value {
        serde_json::json!({
            "version": 4,
            "generated_at": unix_now(),
            "items": [{
                "id": "a", "title": "T", "format": "azw3", "filename": "Book.azw3",
                "size": BOOK_BYTES.len(), "sha256": sha256_hex(BOOK_BYTES),
                "url": "/api/v1/books/a/file",
            }],
            "status_url": STATUS_URL,
        })
    }

    /// Serves `manifest`, the one book file, and `{"ok": true}` for the rest.
    fn serve(manifest: serde_json::Value) -> TestServer {
        TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => (200, BOOK_BYTES.to_vec()),
            ("GET", "/api/v1/thumb") => (200, b"jpg".to_vec()),
            ("GET", "/api/v1/books/a/reading_state") => (404, br#"{"error":"none"}"#.to_vec()),
            ("PUT", p) if p.contains("reading_state") => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        })
    }

    fn requests_made(server: &TestServer) -> usize {
        server.requests.lock().unwrap().len()
    }

    #[test]
    fn a_failed_userstore_guard_does_nothing_and_is_not_an_error() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("guard-fails", &server.url, false);
        // The fixture has no config file at config_path: the guard refuses.
        let report = fixture.run_opts(None, true);
        assert!(report.skipped_guard);
        assert!(report.errors.is_empty());
        assert_eq!(requests_made(&server), 0); // no manifest, no report
        assert!(!fixture.config.state_file.exists());
        assert!(fixture.names().is_empty());
    }

    #[test]
    fn the_local_pause_file_ends_the_pass_before_any_network() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("local-pause", &server.url, false);
        fs::write(fixture.config.base_dir.join("PAUSE"), b"").unwrap();
        let report = fixture.run();
        assert!(report.paused && report.paused_locally);
        assert_eq!(requests_made(&server), 0);
        assert!(fixture.names().is_empty());
        assert!(!fixture.config.state_file.exists());
    }

    #[test]
    fn a_server_pause_only_sends_the_status_report() {
        let mut manifest = one_book_manifest();
        manifest["paused"] = serde_json::json!(true);
        manifest["removals"] = serde_json::json!([
            {"id": "x", "filename": "Old.azw3", "ack_url": "/api/v1/removals/1/ack"}
        ]);
        manifest["clippings_url"] = serde_json::json!("/api/v1/clippings");
        let server = serve(manifest);
        let mut fixture = Fixture::new("remote-pause", &server.url, false);
        fixture.config.lipc = true;
        fs::write(fixture.docs().join("Old.azw3"), b"keep me").unwrap();
        fs::write(&fixture.config.clippings_path, b"highlight").unwrap();
        let spawns = lipc::SPAWNS.with(|n| n.get());

        let report = fixture.run();

        assert!(report.paused && !report.paused_locally);
        assert_eq!(report.downloaded + report.removed, 0);
        assert!(report.errors.is_empty());
        assert_eq!(fixture.names(), vec!["Old.azw3"]);
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0);
        assert_eq!(server.count("POST", "/api/v1/removals"), 0);
        assert_eq!(server.count("PUT", "/api/v1/clippings"), 0);
        assert_eq!(lipc::SPAWNS.with(|n| n.get()), spawns);
        assert!(!fixture.config.state_file.exists());
        let status = server.last_body("POST", STATUS_URL);
        assert_eq!(status["paused"], true);
        assert_eq!(status["sync"]["errors"], 0);
    }

    #[test]
    fn a_newer_manifest_version_freezes_everything_but_the_report() {
        let mut manifest = one_book_manifest();
        manifest["version"] = serde_json::json!(5);
        let server = serve(manifest);
        let fixture = Fixture::new("future-manifest", &server.url, false);
        let report = fixture.run();
        assert_eq!(report.downloaded, 0);
        assert!(fixture.names().is_empty());
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0);
        let status = server.last_body("POST", STATUS_URL);
        assert_eq!(status["sync"]["errors"], 1);
        assert!(status["sync"]["error_messages"][0].as_str().unwrap().contains("version 5"));

        // Versions 3 and 4 are fine; anything else (older, or none at all)
        // freezes the pass as well.
        for version in [serde_json::json!(3), serde_json::json!(4)] {
            let mut manifest = one_book_manifest();
            manifest["version"] = version;
            let server = serve(manifest);
            let fixture = Fixture::new("ok-manifest", &server.url, false);
            assert_eq!(fixture.run().downloaded, 1);
        }
        for version in [serde_json::json!(2), serde_json::Value::Null] {
            let mut manifest = one_book_manifest();
            manifest["version"] = version;
            let server = serve(manifest);
            let fixture = Fixture::new("old-manifest", &server.url, false);
            let report = fixture.run();
            assert_eq!(report.downloaded, 0);
            assert!(report.frozen);
            assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0);
        }
    }

    #[test]
    fn the_first_successful_pass_records_the_firmware() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("fw-record", &server.url, false);
        let report = fixture.run_opts(Some("Kindle 5.19.2"), false);
        assert_eq!(report.downloaded, 1);
        assert_eq!(fixture.fingerprint().as_deref(), Some("Kindle 5.19.2"));
        // Not in state.json any more.
        assert_eq!(fixture.state().firmware, None);
        assert!(!fs::read_to_string(&fixture.config.state_file).unwrap().contains("Kindle 5.19.2"));
    }

    #[test]
    fn a_failed_first_pass_does_not_record_the_firmware() {
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(one_book_manifest()),
            "/api/v1/books/a/file" => (500, b"nope".to_vec()),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("fw-no-record", &server.url, false);
        let report = fixture.run_opts(Some("Kindle 5.19.2"), false);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(fixture.fingerprint(), None);
        assert!(!fixture.state().books.contains_key("a"));
    }


    fn run_halting_fw(
        fixture: &Fixture,
        firmware: &str,
        root_dev: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    ) -> SyncReport {
        let options = PassOptions {
            lock_paths: fixture.lock_paths.clone(),
            sdr_lock_paths: sdr_locks(&fixture.lock_paths),
            firmware: Some(firmware.to_string()),
            check_userstore: root_dev.is_some(),
            stop_hook: None,
            root_dev,
            foreground: browser_in_front(),
        };
        run_pass(&fixture.config, &options).unwrap()
    }

    #[test]
    fn the_fingerprint_is_on_disk_before_the_first_book_is_tracked() {
        // The pass is cut off (here: observed from the server while the
        // second book is requested) long after book 1 was saved and long
        // before the end-of-pass record. State must never hold a book while
        // the fingerprint file does not exist.
        let mut manifest = one_book_manifest();
        manifest["items"].as_array_mut().unwrap().push(second_item("b", "Other.azw3", OTHER_BYTES));
        let seen = Arc::new(Mutex::new(None::<(bool, bool)>));
        let probe = Arc::clone(&seen);
        let fingerprint = Arc::new(Mutex::new(PathBuf::new()));
        let fp_path = Arc::clone(&fingerprint);
        let state_path = Arc::new(Mutex::new(PathBuf::new()));
        let st_path = Arc::clone(&state_path);
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => (200, BOOK_BYTES.to_vec()),
            ("GET", "/api/v1/books/b/file") => {
                let file = fp_path.lock().unwrap().exists();
                let tracked = State::load(&st_path.lock().unwrap()).books.contains_key("a");
                *probe.lock().unwrap() = Some((file, tracked));
                (200, OTHER_BYTES.to_vec())
            }
            ("GET", p) if p.contains("reading_state") => (404, br#"{"error":"none"}"#.to_vec()),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("fw-before-first-book", &server.url, false);
        *fingerprint.lock().unwrap() = guard::firmware_file(&fixture.config);
        *state_path.lock().unwrap() = fixture.config.state_file.clone();

        fixture.run_opts(Some("Kindle 5.19.2"), false);

        assert_eq!(*seen.lock().unwrap(), Some((true, true)), "(file existed, book already tracked)");
    }

    #[test]
    fn a_fingerprint_that_cannot_be_written_keeps_the_book_untracked() {
        let fixture = Fixture::new("fw-unwritable", "http://127.0.0.1:1", false);
        let mut config = fixture.config.clone();
        // The base directory does not exist and is never created: the
        // fingerprint write fails while the state file (elsewhere) is fine.
        config.base_dir = fixture.root.join("no-such-base");
        let mut state = State::default();
        state.books.insert("a".into(), BookState::default());
        let mut saved = Some(State::default());
        let mut record = Some("Kindle 5.19.2".to_string());
        assert!(save_tracked(&config, &mut record, &state, &mut saved).is_err());
        assert_eq!(record.as_deref(), Some("Kindle 5.19.2"));
        assert!(!config.state_file.exists());
        // Writable: file first, then state, once.
        config.base_dir = fixture.config.base_dir.clone();
        save_tracked(&config, &mut record, &state, &mut saved).unwrap();
        assert_eq!(record, None);
        assert!(config.state_file.exists());
        assert_eq!(fixture.fingerprint().as_deref(), Some("Kindle 5.19.2"));
    }

    #[test]
    fn a_pause_that_halts_a_first_pass_before_any_book_records_no_fingerprint() {
        let pause = pause_path("fw-halt-pause");
        let manifest = one_book_manifest();
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => {
                fs::write(&pause, b"").unwrap();
                json(manifest.clone())
            }
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("fw-halt-pause", &server.url, false);
        let report = fixture.run_opts(Some("Kindle 5.19.2"), false);
        assert!(report.halted);
        assert_eq!(fixture.fingerprint(), None);
    }

    #[test]
    fn a_userstore_guard_halt_before_any_book_records_no_fingerprint() {
        let gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&gone);
        let manifest = one_book_manifest();
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => {
                flag.store(true, Ordering::SeqCst);
                json(manifest.clone())
            }
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("fw-halt-guard", &server.url, false);
        fs::write(&fixture.config.config_path, "SERVER_URL=http://h:1\n").unwrap();
        let tmp_dev = guard::device_of(&fixture.root).unwrap();
        let seen = Arc::clone(&gone);
        let root_dev: Arc<dyn Fn() -> u64 + Send + Sync> =
            Arc::new(move || if seen.load(Ordering::SeqCst) { tmp_dev } else { u64::MAX });
        let report = run_halting_fw(&fixture, "Kindle 5.19.2", Some(root_dev));
        assert!(report.halted, "{report:?}");
        assert_eq!(fixture.fingerprint(), None);
    }

    #[test]
    fn a_stop_after_the_first_book_still_records_the_fingerprint() {
        let pause = pause_path("fw-halt-books");
        let mut manifest = one_book_manifest();
        manifest["items"].as_array_mut().unwrap().push(second_item("b", "Other.azw3", OTHER_BYTES));
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => (200, BOOK_BYTES.to_vec()),
            ("GET", "/api/v1/books/b/file") => {
                fs::write(&pause, b"").unwrap();
                (200, OTHER_BYTES.to_vec())
            }
            ("GET", p) if p.contains("reading_state") => (404, br#"{"error":"none"}"#.to_vec()),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("fw-halt-books", &server.url, false);
        let report = fixture.run_opts(Some("Kindle 5.19.2"), false);
        assert!(report.halted);
        assert!(fixture.state().books.contains_key("a"));
        assert_eq!(fixture.fingerprint().as_deref(), Some("Kindle 5.19.2"));
    }

    #[test]
    fn a_legacy_fingerprint_in_state_json_moves_to_its_own_file_once() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("fw-migrate", &server.url, false);
        State { firmware: Some("Kindle 5.19.2".into()), ..Default::default() }
            .save(&fixture.config.state_file)
            .unwrap();

        let report = fixture.run_opts(Some("Kindle 5.19.2"), false);
        assert_eq!(report.downloaded, 1);
        assert_eq!(fixture.fingerprint().as_deref(), Some("Kindle 5.19.2"));
        assert_eq!(fixture.state().firmware, None);
        assert!(!fs::read_to_string(&fixture.config.state_file).unwrap().contains("Kindle 5.19.2"));

        // The migrated value is still enforced: a changed firmware freezes.
        let frozen = fixture.run_opts(Some("Kindle 5.20.0"), false);
        assert!(frozen.frozen);
        // And the file is never overwritten by a later pass.
        fixture.run_opts(Some("Kindle 5.19.2"), false);
        assert_eq!(fixture.fingerprint().as_deref(), Some("Kindle 5.19.2"));
    }

    #[test]
    fn an_upgrade_with_a_changed_firmware_migrates_the_old_value_and_stays_frozen() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("fw-migrate-changed", &server.url, false);
        State { firmware: Some("Kindle 5.19.2".into()), ..Default::default() }
            .save(&fixture.config.state_file)
            .unwrap();

        let report = fixture.run_opts(Some("Kindle 5.20.0"), false);

        assert!(report.frozen, "{report:?}");
        assert_eq!(report.downloaded, 0);
        // What was trusted is what is on file, not what the device says now.
        assert_eq!(fixture.fingerprint().as_deref(), Some("Kindle 5.19.2"));
    }

    #[test]
    fn losing_state_json_does_not_re_record_the_firmware() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("fw-state-lost", &server.url, false);
        assert_eq!(fixture.run_opts(Some("Kindle 5.19.2"), false).downloaded, 1);
        fs::remove_file(&fixture.config.state_file).unwrap();
        fs::remove_file(fixture.config.state_file.with_extension("json.bak")).ok();

        // A firmware update happened while the state was gone: still frozen.
        let report = fixture.run_opts(Some("Kindle 5.20.0"), false);
        assert!(report.frozen, "{:?}", report.errors);
        assert_eq!(fixture.fingerprint().as_deref(), Some("Kindle 5.19.2"));
    }

    #[test]
    fn a_missing_fingerprint_file_with_delivered_books_freezes_the_pass_and_says_why() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("fw-lost", &server.url, false);
        let path = fixture.book("Book.azw3");
        fixture.track("a", &path);
        // Another book is wanted: nothing may be written until accepted.
        let report = fixture.run_opts(Some("Kindle 5.19.2"), false);
        assert!(report.frozen);
        assert_eq!(report.downloaded, 0);
        assert!(report.errors[0].contains("fingerprint lost"), "{:?}", report.errors);
        assert!(report.errors[0].contains("accept-firmware"));
        assert_eq!(fixture.fingerprint(), None, "a lost fingerprint is never silently re-recorded");
        let text = crate::lastsync::render(&fixture.config, &Ok(report), None, "now", "test");
        assert!(text.contains("error: firmware fingerprint lost"), "{text}");
        let status = server.last_body("POST", STATUS_URL);
        assert!(status["sync"]["error_messages"][0].as_str().unwrap().contains("accept-firmware"));
        assert!(status.get("books").is_none());

        // `accept-firmware` writes the file; the next pass works.
        crate::state::write_firmware_file(&guard::firmware_file(&fixture.config), "Kindle 5.19.2").unwrap();
        let report = fixture.run_opts(Some("Kindle 5.19.2"), false);
        assert!(!report.frozen && report.errors.is_empty(), "{:?}", report.errors);
    }

    #[test]
    fn an_unreadable_firmware_with_a_missing_file_is_not_held_against_the_device() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("fw-unreadable", &server.url, false);
        let path = fixture.book("Book.azw3");
        fixture.track("a", &path);
        // Nothing to compare (as in 0.3.0): the pass runs, nothing is recorded.
        let report = fixture.run_opts(None, false);
        assert!(!report.frozen);
        assert_eq!(fixture.fingerprint(), None);
    }

    #[test]
    fn a_first_pass_with_errors_that_delivered_a_book_still_records_the_firmware() {
        // Otherwise the next pass would find books but no fingerprint and
        // freeze itself as "lost".
        let manifest = serde_json::json!({
            "version": 4,
            "generated_at": unix_now(),
            "items": [
                {"id": "a", "title": "T", "format": "azw3", "filename": "Book.azw3",
                 "size": BOOK_BYTES.len(), "sha256": sha256_hex(BOOK_BYTES),
                 "url": "/api/v1/books/a/file"},
                {"id": "b", "title": "U", "format": "azw3", "filename": "Other.azw3",
                 "size": 5, "sha256": sha256_hex(b"12345"),
                 "url": "/api/v1/books/b/file"}
            ],
            "status_url": STATUS_URL
        });
        let server = TestServer::start(move |request| match request.path.as_str() {
            "/api/v1/manifest" => json(manifest.clone()),
            "/api/v1/books/a/file" => (200, BOOK_BYTES.to_vec()),
            "/api/v1/books/b/file" => (500, b"nope".to_vec()),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("fw-partial", &server.url, false);
        let report = fixture.run_opts(Some("Kindle 5.19.2"), false);
        assert_eq!((report.downloaded, report.errors.len()), (1, 1));
        assert_eq!(fixture.fingerprint().as_deref(), Some("Kindle 5.19.2"));
        let again = fixture.run_opts(Some("Kindle 5.19.2"), false);
        assert!(!again.frozen);
    }

    #[test]
    fn a_changed_firmware_refuses_every_write_until_accepted() {
        let mut manifest = one_book_manifest();
        manifest["removals"] = serde_json::json!([
            {"id": "x", "filename": "Old.azw3", "ack_url": "/api/v1/removals/1/ack"}
        ]);
        let server = serve(manifest);
        let fixture = Fixture::new("fw-changed", &server.url, false);
        fs::write(fixture.docs().join("Old.azw3"), b"keep me").unwrap();
        crate::state::write_firmware_file(&guard::firmware_file(&fixture.config), "Kindle 5.19.2").unwrap();

        let report = fixture.run_opts(Some("Kindle 5.20.0"), false);

        assert_eq!(report.downloaded + report.removed, 0);
        assert_eq!(fixture.names(), vec!["Old.azw3"]);
        assert_eq!(server.count("POST", "/api/v1/removals"), 0);
        let status = server.last_body("POST", STATUS_URL);
        assert_eq!(status["sync"]["errors"], 1);
        assert!(status["sync"]["error_messages"][0].as_str().unwrap().contains("accept-firmware"));
        // Unreadable firmware against a recorded one is a mismatch too.
        assert_eq!(fixture.run_opts(None, false).downloaded, 0);

        // The same firmware passes again.
        assert_eq!(fixture.run_opts(Some("Kindle 5.19.2"), false).downloaded, 1);
    }

    #[test]
    fn disabled_removals_are_skipped_not_errors() {
        let put_status = Arc::new(AtomicU16::new(200));
        let server = removal_server(removal_manifest("a", "Gone.azw3"), put_status);
        let mut fixture = Fixture::new("removals-off", &server.url, false);
        fixture.config.removals = false;
        let book = fixture.book("Gone.azw3");
        fixture.track("a", &book);

        let report = fixture.run();

        assert!(report.errors.is_empty());
        assert_eq!(report.removed, 0);
        assert!(book.exists());
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
        assert_eq!(report.skipped, vec![("a".to_string(), Skip::RemovalsOff)]);
        let status = server.last_body("POST", STATUS_URL);
        assert_eq!(status["sync"]["skipped"][0]["reason"], "removals_off");
        assert_eq!(status["features"]["removals"], false);
    }

    /// A tracked, outdated book with a local sidecar: the pass re-downloads
    /// it and then has reading state to push.
    fn stale_book_with_sidecar(fixture: &Fixture) {
        let book = fixture.book("Book.azw3");
        fixture.track("a", &book);
    }

    #[test]
    fn sdr_push_switch_gates_the_upload() {
        for (push, expected) in [(true, 1), (false, 0)] {
            let server = serve(one_book_manifest());
            let mut fixture = Fixture::new("sdr-push", &server.url, false);
            fixture.config.sdr_push = push;
            stale_book_with_sidecar(&fixture);
            let report = fixture.run();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), expected);
        }
    }

    #[test]
    fn sdr_apply_switch_gates_the_restore_and_records_a_skip() {
        let mut manifest = one_book_manifest();
        manifest["items"][0]["reading_state"] = serde_json::json!({"mtime": 4_000_000_000u64});
        for (apply, fetched) in [(false, 0), (true, 1)] {
            let server = serve(manifest.clone());
            let mut fixture = Fixture::new("sdr-apply", &server.url, false);
            fixture.config.sdr_apply = apply;
            let report = fixture.run();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), fetched);
            assert_eq!(
                report.skipped.contains(&("a".to_string(), Skip::SdrApplyOff)),
                !apply
            );
        }
    }

    #[test]
    fn clippings_switch_gates_the_upload() {
        let mut manifest = one_book_manifest();
        manifest["clippings_url"] = serde_json::json!("/api/v1/clippings");
        for (on, expected) in [(true, 1), (false, 0)] {
            let server = serve(manifest.clone());
            let mut fixture = Fixture::new("clippings", &server.url, false);
            fixture.config.clippings = on;
            fs::write(&fixture.config.clippings_path, b"highlight").unwrap();
            fixture.run();
            assert_eq!(server.count("PUT", "/api/v1/clippings"), expected);
        }
    }

    const VOCABULARY_URL: &str = "/api/v1/vocabulary";

    /// A Folio that takes looked-up words, with `status` as its answer to them,
    /// and a Kindle that sends them, one looked up just now.
    fn words(tag: &str, status: &Arc<AtomicU16>) -> (TestServer, Fixture) {
        let mut manifest = one_book_manifest();
        manifest["vocabulary_url"] = serde_json::json!(VOCABULARY_URL);
        manifest["clippings_url"] = serde_json::json!("/api/v1/clippings");
        let status = Arc::clone(status);
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => (200, BOOK_BYTES.to_vec()),
            ("GET", "/api/v1/books/a/reading_state") => (404, br#"{"error":"none"}"#.to_vec()),
            ("PUT", p) if p.contains("reading_state") => put_reply(200, request),
            ("PUT", VOCABULARY_URL) => (
                status.load(Ordering::SeqCst),
                br#"{"new":1,"waiting":1}"#.to_vec(),
            ),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let mut fixture = Fixture::new(tag, &server.url, false);
        fixture.config.vocabulary = true;
        fixture.config.vocabulary_path = fixture.root.join("vocab.db");
        look_up(&fixture, b"SQLite: harbour", 1_900_000_100);
        (server, fixture)
    }

    /// The Kindle's vocabulary file is these bytes now.
    fn look_up(fixture: &Fixture, bytes: &[u8], mtime: u64) {
        fs::write(&fixture.config.vocabulary_path, bytes).unwrap();
        filetime_set(&fixture.config.vocabulary_path, mtime).unwrap();
    }

    fn words_sent(server: &TestServer) -> Vec<Vec<u8>> {
        let requests = server.requests.lock().unwrap();
        requests
            .iter()
            .filter(|r| r.method == "PUT" && r.path == VOCABULARY_URL)
            .map(|r| r.body.clone())
            .collect()
    }

    #[test]
    fn looked_up_words_go_out_only_with_the_switch_on_and_a_folio_that_takes_them() {
        let (server, mut fixture) = words("words-off", &ok_puts());
        fixture.config.vocabulary = false;
        assert!(fixture.run().errors.is_empty());
        assert!(words_sent(&server).is_empty());
        assert_eq!(server.last_body("POST", STATUS_URL)["features"]["vocabulary"], false);

        // The same Kindle with an older Folio.
        let older = serve(one_book_manifest());
        fixture.config.server_url = older.url.clone();
        fixture.config.vocabulary = true;
        assert!(fixture.run().errors.is_empty());
        assert_eq!(older.count("PUT", ""), 0);
        assert_eq!(older.last_body("POST", STATUS_URL)["features"]["vocabulary"], true);
    }

    #[test]
    fn looked_up_words_are_sent_as_they_are_once_and_again_after_a_change() {
        let (server, fixture) = words("words-once", &ok_puts());
        for _ in 0..2 {
            assert!(fixture.run().errors.is_empty());
            assert_eq!(words_sent(&server), [b"SQLite: harbour"]);
        }
        look_up(&fixture, b"SQLite: harbour, wharf", 1_900_000_200);
        for _ in 0..2 {
            assert!(fixture.run().errors.is_empty());
            assert_eq!(words_sent(&server)[1..], [b"SQLite: harbour, wharf"]);
        }
    }

    #[test]
    fn looked_up_words_wait_while_the_kindle_is_writing_them() {
        for suffix in ["journal", "wal"] {
            let (server, fixture) = words(&format!("words-{suffix}"), &ok_puts());
            let beside = fixture.root.join(format!("vocab.db-{suffix}"));
            fs::write(&beside, b"half a word").unwrap();
            assert!(fixture.run().errors.is_empty());
            assert!(words_sent(&server).is_empty(), "{suffix}");
            // SQLite may leave it there, empty.
            fs::write(&beside, b"").unwrap();
            fixture.run();
            assert_eq!(words_sent(&server).len(), 1, "{suffix}");
        }
    }

    #[test]
    fn a_vocabulary_that_is_empty_or_over_10_mib_is_not_sent_until_it_changes() {
        let (server, fixture) = words("words-size", &ok_puts());
        for bytes in [0, 10 * 1024 * 1024 + 1] {
            let file = fs::File::create(&fixture.config.vocabulary_path).unwrap();
            file.set_len(bytes).unwrap();
            filetime_set(&fixture.config.vocabulary_path, 1_900_000_100 + bytes).unwrap();
            assert!(fixture.run().errors.is_empty());
            // Noted, so that not every pass says it again.
            assert_eq!(vocabulary::plan(&fixture.config, &fixture.state()), vocabulary::Plan::Nothing);
        }
        assert!(words_sent(&server).is_empty());
        look_up(&fixture, b"SQLite: wharf", 2_000_000_000);
        fixture.run();
        assert_eq!(words_sent(&server), [b"SQLite: wharf"]);
    }

    #[test]
    fn refused_words_are_no_error_of_the_pass_and_are_not_sent_again_until_they_change() {
        for refusal in [404, 413, 422] {
            let (server, fixture) = words(&format!("words-{refusal}"), &Arc::new(AtomicU16::new(refusal)));
            let lost = fixture.book("Lost.azw3");
            fixture.track("lost", &lost);
            for _ in 0..2 {
                let report = fixture.run();
                assert!(report.errors.is_empty(), "{refusal}: {:?}", report.errors);
                assert_eq!(words_sent(&server).len(), 1, "{refusal}");
                // Only a pass without errors may tell an orphan.
                assert!(fixture.state().books["lost"].orphan, "{refusal}");
            }
            look_up(&fixture, b"SQLite: wharf", 1_900_000_200);
            fixture.run();
            assert_eq!(words_sent(&server).len(), 2, "{refusal}");
        }
    }

    #[test]
    fn words_folio_could_not_take_now_are_sent_by_the_next_pass() {
        for trouble in [429, 503] {
            let status = Arc::new(AtomicU16::new(trouble));
            let (server, fixture) = words(&format!("words-{trouble}"), &status);
            let report = fixture.run();
            assert_eq!(report.errors.len(), 1, "{trouble}: {:?}", report.errors);
            assert!(report.errors[0].starts_with("vocabulary: "), "{:?}", report.errors);
            let tried = words_sent(&server).len();
            status.store(200, Ordering::SeqCst);
            assert!(fixture.run().errors.is_empty(), "{trouble}");
            assert_eq!(words_sent(&server).len(), tried + 1, "{trouble}");
        }
    }

    /// Folio finds the reader of a word by the reading states it has.
    #[test]
    fn looked_up_words_go_after_the_sidecars_of_the_pass() {
        let (server, fixture) = words("words-order", &ok_puts());
        current_book(&fixture, Some(1_900_000_100), |_| {});
        fs::write(&fixture.config.clippings_path, b"highlight").unwrap();
        assert!(fixture.run().errors.is_empty());
        let requests = server.requests.lock().unwrap();
        let puts: Vec<&str> =
            requests.iter().filter(|r| r.method == "PUT").map(|r| r.path.as_str()).collect();
        assert_eq!(puts, ["/api/v1/books/a/reading_state", "/api/v1/clippings", VOCABULARY_URL]);
    }

    #[test]
    fn thumbnails_switch_gates_the_cover_install() {
        let mut manifest = one_book_manifest();
        manifest["items"][0]["thumbnail"] =
            serde_json::json!({"url": "/api/v1/thumb", "filename": "thumb.jpg"});
        for (on, expected) in [(true, 1), (false, 0)] {
            let server = serve(manifest.clone());
            let mut fixture = Fixture::new("thumbs", &server.url, false);
            fixture.config.thumbnails = on;
            fs::create_dir_all(&fixture.config.thumbnail_dir).unwrap();
            fixture.run();
            assert_eq!(server.count("GET", "/api/v1/thumb"), expected);
            assert_eq!(fixture.config.thumbnail_dir.join("thumb.jpg").exists(), on);
        }
    }

    #[test]
    fn lipc_switch_gates_every_spawn_through_a_whole_pass() {
        let mut manifest = one_book_manifest();
        manifest["items"][0]["reading_state"] = serde_json::json!({"mtime": 4_000_000_000u64});
        // Off: a download, an apply attempt, nothing spawned.
        let server = serve(manifest.clone());
        let fixture = Fixture::new("lipc-off", &server.url, false);
        let before = lipc::SPAWNS.with(|n| n.get());
        assert_eq!(fixture.run().downloaded, 1);
        assert_eq!(lipc::SPAWNS.with(|n| n.get()), before);

        // On: the same pass asks the firmware to rescan.
        let server = serve(manifest);
        let mut fixture = Fixture::new("lipc-on", &server.url, false);
        fixture.config.lipc = true;
        let before = lipc::SPAWNS.with(|n| n.get());
        assert_eq!(fixture.run().downloaded, 1);
        assert!(lipc::SPAWNS.with(|n| n.get()) > before);
    }

    #[test]
    fn low_space_skips_the_download_with_a_reason_and_no_error() {
        let server = serve(one_book_manifest());
        let mut fixture = Fixture::new("low-space", &server.url, false);
        fixture.config.min_free_mb = u64::MAX / 2; // never satisfiable
        let report = fixture.run();
        assert!(report.errors.is_empty());
        assert_eq!(report.downloaded, 0);
        assert!(fixture.names().is_empty());
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0);
        assert_eq!(report.skipped, vec![("a".to_string(), Skip::LowSpace)]);
        assert_eq!(
            server.last_body("POST", STATUS_URL)["sync"]["skipped"][0]["reason"],
            "low_space"
        );
    }

    #[test]
    fn has_room_is_fail_closed_and_counts_reclaimable_bytes() {
        let fixture = Fixture::new("has-room", "http://127.0.0.1:1", false);
        let mut config = fixture.config.clone();
        config.min_free_mb = 0;
        let dir = fixture.docs();
        let free = device::free_bytes(dir).expect("statvfs on the fixture dir");
        let need = free.saturating_add(100 * 1024 * 1024);
        assert!(!has_room(&config, dir, need, 0));
        assert!(has_room(&config, dir, need, 1024 * 1024 * 1024)); // old file's bytes come back
        assert!(has_room(&config, dir, 1, 0));
        config.min_free_mb = u64::MAX / 2;
        assert!(!has_room(&config, dir, 1, 0));
        // statvfs impossible (no existing ancestor): no room.
        assert!(!has_room(&fixture.config, Path::new("relative-and-missing"), 1, 0));
    }

    #[test]
    fn a_failed_delete_is_neither_acked_nor_pruned() {
        let put_status = Arc::new(AtomicU16::new(200));
        let server = removal_server(removal_manifest("a", "Stuck.azw3"), put_status);
        let fixture = Fixture::new("removal-fails", &server.url, false);
        // remove_file on a non-empty directory fails with something other
        // than NotFound.
        let stuck = fixture.docs().join("Stuck.azw3");
        fs::create_dir_all(&stuck).unwrap();
        fs::write(stuck.join("inside"), b"x").unwrap();
        State {
            books: [("a".to_string(), BookState { path: stuck.clone(), ..Default::default() })].into(),
            ..Default::default()
        }
        .save(&fixture.config.state_file)
        .unwrap();

        let report = fixture.run();

        assert_eq!(report.removed, 0);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
        assert!(fixture.state().books.contains_key("a"));
        assert!(stuck.exists());
    }

    #[test]
    fn an_already_absent_book_still_counts_as_removed_and_is_acked() {
        let put_status = Arc::new(AtomicU16::new(200));
        let server = removal_server(removal_manifest("a", "Gone.azw3"), put_status);
        let fixture = Fixture::new("removal-absent", &server.url, false);
        let report = fixture.run();
        assert_eq!(report.removed, 1);
        assert!(report.errors.is_empty());
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 1);
    }

    #[test]
    fn a_removal_never_deletes_a_name_the_same_manifest_delivers() {
        let mut manifest = one_book_manifest();
        manifest["removals"] = serde_json::json!([
            {"id": "old", "filename": "Book.azw3", "ack_url": "/api/v1/removals/1/ack"}
        ]);
        let server = serve(manifest);
        let fixture = Fixture::new("removal-collision", &server.url, false);
        let report = fixture.run();
        assert_eq!(report.downloaded, 1);
        assert_eq!(report.removed, 0);
        assert!(fixture.docs().join("Book.azw3").exists());
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
        assert!(report.skipped.contains(&("old".to_string(), Skip::FilenameCollision)));
    }

    #[test]
    fn two_items_with_one_filename_download_only_the_first() {
        let mut manifest = one_book_manifest();
        let mut second = manifest["items"][0].clone();
        second["id"] = serde_json::json!("b");
        manifest["items"].as_array_mut().unwrap().push(second);
        let server = serve(manifest);
        let fixture = Fixture::new("item-collision", &server.url, false);
        let report = fixture.run();
        assert_eq!(report.downloaded, 1);
        assert_eq!(report.skipped, vec![("b".to_string(), Skip::FilenameCollision)]);
        assert!(report.errors.is_empty());
    }

    #[test]
    fn a_far_off_clock_holds_back_only_the_apply_and_reports_the_skew() {
        let mut manifest = one_book_manifest();
        manifest["generated_at"] = serde_json::json!(1_000_000_000);
        manifest["items"][0]["reading_state"] = serde_json::json!({"mtime": 4_000_000_000u64});
        let server = serve(manifest);
        let fixture = Fixture::new("clock-skew", &server.url, false);
        stale_book_with_sidecar(&fixture);
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        // The push does not depend on the clocks agreeing...
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        // ...the server's newer bundle is neither fetched nor applied.
        assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), 0);
        assert_eq!(report.applied_states, 0);
        assert!(report.skipped.contains(&("a".to_string(), Skip::ClockSkew)));
        assert_eq!(fixture.state().books["a"].applied_sdr_mtime, 0);
        let status = server.last_body("POST", STATUS_URL);
        assert!(status["clock_skew_secs"].as_i64().unwrap() > CLOCK_SKEW_LIMIT_SECS);
    }

    #[test]
    fn the_status_report_carries_the_contract_fields() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("status-fields", &server.url, false);
        // A tracked book the server no longer lists.
        let lost = fixture.book("Lost.azw3");
        fixture.track("lost", &lost);
        fixture.run();

        let status = server.last_body("POST", STATUS_URL);
        assert_eq!(status["paused"], false);
        assert!(status["clock_skew_secs"].as_i64().unwrap().abs() <= 5);
        let features = status["features"].as_object().unwrap();
        for key in [
            "sdr_push", "sdr_apply", "removals", "thumbnails", "lipc", "clippings",
            "auto_download", "hardening", "catalog", "fullscreen", "vocabulary",
        ] {
            assert!(features[key].is_boolean(), "features.{key}");
        }
        assert_eq!(status["orphans"], serde_json::json!([{"id": "lost", "filename": "Lost.azw3"}]));
        assert!(status["sync"]["errors"].is_number());
        assert!(status["sync"]["error_messages"].is_array());
        assert!(status["sync"]["skipped"].is_array());
    }

    /// Folio keeps the last address it has when the key is missing, so a Kindle
    /// without one has to say so.
    #[test]
    fn the_status_report_has_the_address_or_says_that_there_is_none() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("status-address", &server.url, false);
        device::LAN_ADDRESS.set(Some(std::net::Ipv4Addr::new(192, 168, 1, 37)));
        fixture.run();
        assert_eq!(server.last_body("POST", STATUS_URL)["lan_address"], "192.168.1.37");
        device::LAN_ADDRESS.set(None);
        fixture.run();
        let status = server.last_body("POST", STATUS_URL);
        assert_eq!(status.as_object().unwrap().get("lan_address"), Some(&serde_json::Value::Null));
    }

    #[test]
    fn a_book_the_server_forgot_is_flagged_an_orphan_and_never_deleted() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("orphan-flag", &server.url, false);
        let lost = fixture.book("Lost.azw3");
        fixture.track("lost", &lost);

        let report = fixture.run();

        assert_eq!(report.orphans, vec![Orphan { id: "lost".into(), filename: "Lost.azw3".into() }]);
        let state = fixture.state();
        assert!(state.books["lost"].orphan);
        assert!(!state.books["a"].orphan);
        assert!(lost.exists(), "an orphan's file is never deleted");
        assert!(sdr::sdr_dir_for(&lost).exists());
        // Reported as an orphan AND still in `books`: the server reads a
        // missing id as "gone from the device" and closes its delivery.
        let status = server.last_body("POST", STATUS_URL);
        let mut ids: Vec<&str> =
            status["books"].as_array().unwrap().iter().filter_map(|b| b["id"].as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec!["a", "lost"]);
        assert_eq!(status["orphans"][0]["id"], "lost");
    }

    #[test]
    fn an_orphan_listed_again_stops_being_one() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("orphan-back", &server.url, false);
        let book = fixture.book("Book.azw3");
        fixture.track("a", &book);
        let mut state = fixture.state();
        state.books.get_mut("a").unwrap().orphan = true;
        state.save(&fixture.config.state_file).unwrap();

        let report = fixture.run();

        assert!(report.orphans.is_empty());
        assert!(!fixture.state().books["a"].orphan);
    }

    #[test]
    fn a_pass_with_errors_or_a_paused_manifest_flags_nothing() {
        let mut manifest = one_book_manifest();
        manifest["items"][0]["filename"] = "../escape.azw3".into(); // an error
        let server = serve(manifest);
        let fixture = Fixture::new("orphan-errors", &server.url, false);
        let lost = fixture.book("Lost.azw3");
        fixture.track("lost", &lost);
        assert!(!fixture.run().errors.is_empty());
        assert!(!fixture.state().books["lost"].orphan);

        let mut paused = one_book_manifest();
        paused["paused"] = true.into();
        let server = serve(paused);
        let fixture = Fixture::new("orphan-paused", &server.url, false);
        let lost = fixture.book("Lost.azw3");
        fixture.track("lost", &lost);
        fixture.run();
        assert!(!fixture.state().books["lost"].orphan);
    }

    #[test]
    fn stale_partials_nothing_claims_are_swept_after_a_day_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("kindled-sweep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for name in [
            ".Gone.azw3.kindled-part",  // ours, unclaimed
            ".Wanted.azw3.kindled-part", // ours, claimed by an item
            "Gone.part",                // an old-style name: not recognisable, kept
            ".hidden-user-file",
            "Book.azw3",
        ] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        let claimed: HashSet<PathBuf> = [dir.join(".Wanted.azw3.kindled-part")].into();

        // Fresh: kept even though unclaimed.
        assert_eq!(sweep_partials(&dir, &claimed, PARTIAL_MAX_AGE), 0);
        // "Old enough" (zero age limit stands in for 24 h).
        assert_eq!(sweep_partials(&dir, &claimed, Duration::ZERO), 1);

        let mut left: Vec<String> =
            fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, vec![".Wanted.azw3.kindled-part", ".hidden-user-file", "Book.azw3", "Gone.part"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pass_leaves_the_partial_of_a_listed_item_alone() {
        // An unlisted fresh partial and the listed item's own one both
        // survive a pass (only 24 h old unclaimed ones go).
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("partial-pass", &server.url, false);
        fs::write(fixture.docs().join(".Other.azw3.kindled-part"), b"x").unwrap();
        fixture.run();
        assert!(fixture.names().contains(&".Other.azw3.kindled-part".to_string()));
        assert!(fixture.names().contains(&"Book.azw3".to_string()));
        assert!(!fixture.names().iter().any(|n| n == ".Book.azw3.kindled-part"));
    }

    #[test]
    fn an_aborted_pass_still_reports_to_the_server() {
        // A state file that cannot be saved (its directory is gone) aborts
        // the pass — the status POST carrying the reason goes out first.
        let server = serve(one_book_manifest());
        let mut fixture = Fixture::new("abort-report", &server.url, false);
        fixture.config.state_file = fixture.root.join("missing-dir").join("state.json");
        let options = PassOptions {
            lock_paths: fixture.lock_paths.clone(),
            sdr_lock_paths: sdr_locks(&fixture.lock_paths),
            firmware: None,
            check_userstore: false,
            stop_hook: None,
            root_dev: None,
            foreground: browser_in_front(),
        };
        let result = run_pass(&fixture.config, &options);
        assert!(result.is_err());
        let status = server.last_body("POST", STATUS_URL);
        let messages = status["sync"]["error_messages"].as_array().unwrap();
        assert!(messages[0].as_str().unwrap().starts_with("pass aborted"), "{messages:?}");
    }

    #[test]
    fn status_payload_caps_messages_skips_and_orphans() {
        let config = Config::defaults("http://h:1", Path::new("/x"), Path::new("/x/d"));
        let mut report = SyncReport::default();
        for n in 0..15 {
            report.errors.push(format!("{n}-{}", "é".repeat(400)));
        }
        for n in 0..70 {
            report.skipped.push((format!("b{n}"), Skip::LowSpace));
            report.orphans.push(Orphan { id: format!("o{n}"), filename: "f".into() });
        }
        let payload = status_payload(
            &config,
            &DeviceInfo::default(),
            &State::default(),
            &report,
            ReaderStatus::default(),
            5,
            Some(-7),
        );
        assert_eq!(payload["sync"]["errors"], 15); // the integer count is not capped
        let messages = payload["sync"]["error_messages"].as_array().unwrap();
        assert_eq!(messages.len(), 10);
        assert!(messages.iter().all(|m| m.as_str().unwrap().chars().count() <= 300));
        assert_eq!(payload["sync"]["skipped"].as_array().unwrap().len(), 50);
        assert_eq!(payload["orphans"].as_array().unwrap().len(), 50);
        assert_eq!(payload["clock_skew_secs"], -7);
    }

    #[test]
    fn skip_reasons_use_the_contract_spelling() {
        let all = [
            (Skip::LowSpace, "low_space"),
            (Skip::AutoDownloadOff, "auto_download_off"),
            (Skip::RemovalsOff, "removals_off"),
            (Skip::SdrApplyOff, "sdr_apply_off"),
            (Skip::FilenameCollision, "filename_collision"),
            (Skip::BookInUse, "book_in_use"),
            (Skip::ClockSkew, "clock_skew"),
            (Skip::UnsafePath, "unsafe_path"),
            (Skip::TooLarge, "too_large"),
        ];
        for (skip, text) in all {
            assert_eq!(skip.as_str(), text);
        }
    }

    #[test]
    fn auto_download_off_is_recorded_as_a_skip() {
        let server = serve(one_book_manifest());
        let mut fixture = Fixture::new("auto-off", &server.url, false);
        fixture.config.auto_download = false;
        let report = fixture.run();
        assert!(report.errors.is_empty());
        assert_eq!(report.skipped, vec![("a".to_string(), Skip::AutoDownloadOff)]);
    }

    #[test]
    fn reading_state_plan_follows_the_switches() {
        let fixture = Fixture::new("rs-plan", "http://127.0.0.1:1", false);
        let book = BookState::default();
        let sdr_dir = fixture.docs().join("B.sdr");
        fs::create_dir_all(&sdr_dir).unwrap();
        fs::write(sdr_dir.join("p.mbp1"), b"x").unwrap();
        let local = sdr::latest_mtime(&sdr_dir).unwrap();

        let plan = reading_state_plan(&fixture.config, &book, &sdr_dir, None, true, None);
        assert_eq!(plan.push, Some(local));
        assert_eq!(plan.apply, None);

        let mut off = fixture.config.clone();
        off.sdr_push = false;
        assert_eq!(reading_state_plan(&off, &book, &sdr_dir, None, true, None).push, None);

        let newer = Some(local + 100);
        let plan = reading_state_plan(&fixture.config, &book, &sdr_dir, newer, true, None);
        // A newer server copy no longer holds the local push back.
        assert_eq!((plan.push, plan.apply), (Some(local), newer));
        off = fixture.config.clone();
        off.sdr_apply = false;
        let plan = reading_state_plan(&off, &book, &sdr_dir, newer, true, None);
        assert_eq!((plan.apply, plan.skipped), (None, vec![Skip::SdrApplyOff]));

        let plan = reading_state_plan(&fixture.config, &book, &sdr_dir, newer, false, None);
        // A skewed clock holds back the apply only; the push is unaffected.
        assert_eq!(plan.apply, None);
        assert_eq!(plan.skipped, vec![Skip::ClockSkew]);
        assert_eq!(plan.push, Some(local));
    }

    #[cfg(not(feature = "hardening"))]
    #[test]
    fn without_the_hardening_feature_the_flag_changes_nothing() {
        let mut manifest = one_book_manifest();
        manifest["device_settings"] =
            serde_json::json!({"modern_reader": true, "freeze_experiments": true});
        let server = serve(manifest);
        let fixture = Fixture::new("no-hardening-feature", &server.url, true);
        let report = fixture.run();
        assert!(report.errors.is_empty());
        let status = server.last_body("POST", STATUS_URL);
        assert_eq!(status["reader_mode"], "unknown");
        assert_eq!(status["experiments_frozen"], false);
        assert_eq!(status["features"]["hardening"], false);
    }

    #[test]
    fn the_manifest_and_every_request_refuse_to_follow_redirects() {
        // A 3xx for the manifest is a (retried, transient) error, and the
        // target it names is never contacted.
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let location = format!("http://{}/api/v1/manifest", target.local_addr().unwrap());
        let redirector = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", redirector.local_addr().unwrap());
        thread::spawn(move || {
            for stream in redirector.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = read_request(&mut stream);
                let head = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
            }
        });
        let fixture = Fixture::new("redirect", &url, false);
        let client = Client::new(&fixture.config);
        let error = client.queue_version().unwrap_err().to_string();
        assert!(error.contains("redirect"), "{error}");
        assert!(client.healthz().is_err());
        assert!(client.post_json("/x", &serde_json::json!({})).is_err());
        assert!(client.fetch_reading_state("a", None).is_err());
        assert!(matches!(
            target.accept().map_err(|e| e.kind()),
            Err(std::io::ErrorKind::WouldBlock)
        ));
    }
    // ---- sync correctness: push/apply matrix, two phases, collisions ----

    /// A tracked, up-to-date `Book.azw3` (so no download is planned) whose
    /// sidecar mtime is pinned to `local`. Returns the book path.
    fn current_book(fixture: &Fixture, local: Option<u64>, edit: impl FnOnce(&mut BookState)) -> PathBuf {
        let path = fixture.docs().join("Book.azw3");
        fs::write(&path, BOOK_BYTES).unwrap();
        let sdr_dir = sdr::sdr_dir_for(&path);
        if let Some(mtime) = local {
            fs::create_dir_all(&sdr_dir).unwrap();
            fs::write(sdr_dir.join("position.mbp1"), b"local-progress").unwrap();
            set_dir_mtimes(&sdr_dir, mtime);
        }
        let mut book = BookState {
            path: path.clone(),
            sha256: sha256_hex(BOOK_BYTES),
            ..Default::default()
        };
        edit(&mut book);
        if book.sha256 != sha256_hex(BOOK_BYTES) {
            // An older edition than the manifest's.
            fs::write(&path, b"previous edition").unwrap();
        }
        let mut state = State::load(&fixture.config.state_file);
        state.books.insert("a".into(), book);
        state.save(&fixture.config.state_file).unwrap();
        path
    }

    /// A bundle holding `position.mbp1 = content`.
    fn bundle_with(fixture: &Fixture, content: &[u8]) -> Vec<u8> {
        let dir = fixture.root.join("server-side.sdr");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("position.mbp1"), content).unwrap();
        sdr::pack(&dir, sdr::MAX_BUNDLE_BYTES).unwrap().unwrap()
    }

    fn manifest_with_server_state(mtime: Option<u64>) -> serde_json::Value {
        let mut manifest = one_book_manifest();
        if let Some(mtime) = mtime {
            manifest["items"][0]["reading_state"] = serde_json::json!({ "mtime": mtime });
        }
        manifest
    }

    /// Serves the manifest, the book, the server's bundle for GET
    /// reading_state (404 when `bundle` is `None`) and confirms every PUT
    /// with `put_status` (see `put_reply`).
    fn rs_server(
        manifest: serde_json::Value,
        bundle: Option<Vec<u8>>,
        put_status: Arc<AtomicU16>,
    ) -> TestServer {
        TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => (200, BOOK_BYTES.to_vec()),
            ("GET", "/api/v1/books/a/reading_state") => match &bundle {
                Some(bytes) => (200, bytes.clone()),
                None => (404, br#"{"error":"none"}"#.to_vec()),
            },
            ("PUT", p) if p.contains("reading_state") => {
                put_reply(put_status.load(Ordering::SeqCst), request)
            }
            _ => (200, br#"{"ok":true}"#.to_vec()),
        })
    }

    fn ok_puts() -> Arc<AtomicU16> {
        Arc::new(AtomicU16::new(200))
    }

    fn sidecar_text(path: &Path) -> String {
        fs::read_to_string(sdr::sdr_dir_for(path).join("position.mbp1")).unwrap()
    }

    fn backups(fixture: &Fixture) -> Vec<String> {
        fixture.names().into_iter().filter(|n| n.contains(".sdr.bak-")).collect()
    }

    #[test]
    fn local_newer_than_the_server_is_pushed_once_and_never_applied() {
        let (local, server_mtime) = (1_900_000_200u64, 1_900_000_100u64);
        let server = rs_server(manifest_with_server_state(Some(server_mtime)), None, ok_puts());
        let fixture = Fixture::new("rs-local-newer", &server.url, false);
        let book = current_book(&fixture, Some(local), |_| {});

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), 0);
        assert_eq!(fixture.state().books["a"].pushed_sdr_mtime, local);
        assert_eq!(sidecar_text(&book), "local-progress");

        // Second pass: nothing left to do.
        fixture.run();
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), 0);
    }

    #[test]
    fn server_newer_pushes_the_local_state_first_then_applies_without_ping_pong() {
        let (local, server_mtime) = (1_900_000_100u64, 1_900_000_900u64);
        let probe = Fixture::new("rs-server-newer-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"server-progress");
        let server = rs_server(manifest_with_server_state(Some(server_mtime)), Some(bundle), ok_puts());
        let fixture = Fixture::new("rs-server-newer", &server.url, false);
        let book = current_book(&fixture, Some(local), |_| {});

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        // Local state was not thrown away unseen: it went up first...
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        let requests = server.requests.lock().unwrap().clone();
        let put_at = requests.iter().position(|r| r.method == "PUT").unwrap();
        let get_at = requests
            .iter()
            .position(|r| r.method == "GET" && r.path.ends_with("/reading_state"))
            .unwrap();
        assert!(put_at < get_at, "push precedes apply");
        // ...and the server's state replaced it, with a backup of the old.
        assert_eq!(sidecar_text(&book), "server-progress");
        assert_eq!(backups(&fixture).len(), 1);
        assert_eq!(sdr::latest_mtime(&sdr::sdr_dir_for(&book)), Some(server_mtime));
        let watermarks = fixture.state().books["a"].clone();
        assert_eq!((watermarks.pushed_sdr_mtime, watermarks.applied_sdr_mtime), (local, server_mtime));
        assert_eq!((report.pushed_states, report.applied_states), (1, 1));

        // No ping-pong: the restored copy is not sent back, not fetched again.
        let report = fixture.run();
        assert!(report.errors.is_empty());
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(backups(&fixture).len(), 1);
    }

    #[test]
    fn equal_our_own_and_already_applied_states_cause_no_traffic() {
        // (local, server, pushed, applied) — each is a state that is settled.
        let cases = [
            (1_900_000_100u64, 1_900_000_100u64, 1_900_000_100u64, 0u64), // equal, already pushed
            (1_900_000_100, 1_900_000_900, 1_900_000_900, 0),             // the server holds our own bundle
            (1_900_000_900, 1_900_000_900, 0, 1_900_000_900),             // already applied
        ];
        for (n, (local, server_mtime, pushed, applied)) in cases.into_iter().enumerate() {
            let server = rs_server(manifest_with_server_state(Some(server_mtime)), None, ok_puts());
            let fixture = Fixture::new(&format!("rs-settled-{n}"), &server.url, false);
            current_book(&fixture, Some(local), |book| {
                book.pushed_sdr_mtime = pushed;
                book.applied_sdr_mtime = applied;
            });
            let report = fixture.run();
            assert!(report.errors.is_empty(), "{n}: {:?}", report.errors);
            assert_eq!(server.count("PUT", ""), 0, "case {n}");
            assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), 0, "case {n}");
            assert!(backups(&fixture).is_empty(), "case {n}");
        }
    }

    #[test]
    fn a_404_for_the_server_bundle_applies_nothing_and_is_no_error() {
        let (local, server_mtime) = (1_900_000_100u64, 1_900_000_900u64);
        let server = rs_server(manifest_with_server_state(Some(server_mtime)), None, ok_puts());
        let fixture = Fixture::new("rs-get-404", &server.url, false);
        let book = current_book(&fixture, Some(local), |_| {});

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(sidecar_text(&book), "local-progress");
        assert!(backups(&fixture).is_empty());
        assert_eq!(fixture.state().books["a"].applied_sdr_mtime, 0);
        assert_eq!(report.applied_states, 0);
    }

    #[test]
    fn a_corrupt_bundle_is_an_error_that_leaves_the_sidecar_alone_but_does_not_stop_the_push() {
        let (local, server_mtime) = (1_900_000_100u64, 1_900_000_900u64);
        let server = rs_server(
            manifest_with_server_state(Some(server_mtime)),
            Some(b"this is not a gzip tarball".to_vec()),
            ok_puts(),
        );
        let fixture = Fixture::new("rs-corrupt", &server.url, false);
        let book = current_book(&fixture, Some(local), |_| {});

        let report = fixture.run();
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert_eq!(sidecar_text(&book), "local-progress");
        assert!(backups(&fixture).is_empty());
        let watermarks = fixture.state().books["a"].clone();
        assert_eq!((watermarks.pushed_sdr_mtime, watermarks.applied_sdr_mtime), (local, 0));
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(report.applied_states, 0);

        // Retried (not pushed again) on the next pass.
        fixture.run();
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), 2);
    }

    #[test]
    fn a_failed_push_holds_back_the_apply() {
        let (local, server_mtime) = (1_900_000_100u64, 1_900_000_900u64);
        let probe = Fixture::new("rs-push-fails-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"server-progress");
        let server = rs_server(
            manifest_with_server_state(Some(server_mtime)),
            Some(bundle),
            Arc::new(AtomicU16::new(503)),
        );
        let fixture = Fixture::new("rs-push-fails", &server.url, false);
        let book = current_book(&fixture, Some(local), |_| {});

        // The apply moves the local sidecar to a backup that the next apply
        // prunes: state the server never received must not go that way.
        let report = fixture.run();
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert_eq!(sidecar_text(&book), "local-progress");
        assert!(backups(&fixture).is_empty());
        assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), 0);
        let watermarks = fixture.state().books["a"].clone();
        assert_eq!((watermarks.pushed_sdr_mtime, watermarks.applied_sdr_mtime), (0, 0));
    }

    #[test]
    fn a_book_in_use_still_pushes_but_defers_the_apply() {
        let now = unix_now() as u64;
        let server_mtime = now + 1_000;
        let server = rs_server(manifest_with_server_state(Some(server_mtime)), None, ok_puts());
        let mut fixture = Fixture::new("rs-in-use", &server.url, false);
        fixture.config.book_in_use_secs = 300;
        let book = current_book(&fixture, Some(now - 10), |_| {});

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), 0);
        assert!(report.skipped.contains(&("a".to_string(), Skip::BookInUse)));
        assert_eq!(sidecar_text(&book), "local-progress");

        // Closed for a while: the deferred apply goes ahead.
        set_dir_mtimes(&sdr::sdr_dir_for(&book), now - 1_000);
        fixture.config.book_in_use_secs = 300;
        let report = fixture.run();
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), 1);
    }

    #[test]
    fn a_book_in_use_is_neither_replaced_nor_removed_yet() {
        let now = unix_now() as u64;
        // Replacement: the manifest has a new sha for a tracked, open book.
        let server = rs_server(one_book_manifest(), None, ok_puts());
        let mut fixture = Fixture::new("in-use-replace", &server.url, false);
        fixture.config.book_in_use_secs = 300;
        let book = current_book(&fixture, Some(now - 5), |book| book.sha256 = "old".into());
        let report = fixture.run();
        assert_eq!(report.downloaded, 0);
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0);
        assert!(report.skipped.contains(&("a".to_string(), Skip::BookInUse)));
        assert_eq!(fs::read(&book).unwrap(), b"previous edition");
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1); // state still goes up

        // Removal.
        let server = removal_server(removal_manifest("a", "Book.azw3"), ok_puts());
        let mut fixture = Fixture::new("in-use-remove", &server.url, false);
        fixture.config.book_in_use_secs = 300;
        let book = current_book(&fixture, Some(now - 5), |_| {});
        let report = fixture.run();
        assert_eq!(report.removed, 0);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(book.exists());
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(fixture.state().books["a"].pushed_sdr_mtime, now - 5);
        assert!(report.skipped.contains(&("a".to_string(), Skip::BookInUse)));
    }

    #[test]
    fn a_push_is_only_believed_when_the_server_confirms_the_exact_bytes() {
        for (n, reply) in [
            serde_json::json!({}),
            serde_json::json!({"ok": false}),
            serde_json::json!({"ok": true}),
            serde_json::json!({"ok": true, "sha256": "00"}),
        ]
        .into_iter()
        .enumerate()
        {
            let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/v1/manifest") => json(manifest_with_server_state(None)),
                ("PUT", _) => json(reply.clone()),
                _ => (200, br#"{"ok":true}"#.to_vec()),
            });
            let fixture = Fixture::new(&format!("rs-unconfirmed-{n}"), &server.url, false);
            current_book(&fixture, Some(1_900_000_100), |_| {});
            let report = fixture.run();
            assert_eq!(report.errors.len(), 1, "case {n}: {:?}", report.errors);
            assert_eq!(fixture.state().books["a"].pushed_sdr_mtime, 0, "case {n}");
            assert_eq!(report.pushed_states, 0, "case {n}");
        }
    }

    #[test]
    fn a_definitively_rejected_push_is_not_repacked_until_the_sidecar_changes() {
        let server = rs_server(manifest_with_server_state(None), None, Arc::new(AtomicU16::new(413)));
        let fixture = Fixture::new("rs-rejected", &server.url, false);
        let book = current_book(&fixture, Some(1_900_000_100), |_| {});

        assert_eq!(fixture.run().errors.len(), 1);
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(fixture.state().books["a"].rejected_sdr_mtime, 1_900_000_100);

        // Later passes stay quiet: no new PUT, no error.
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);

        // The reader writes again: one more attempt.
        set_dir_mtimes(&sdr::sdr_dir_for(&book), 1_900_000_500);
        fixture.run();
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 2);
    }

    #[test]
    fn a_retryable_push_failure_is_retried_every_pass() {
        let put_status = Arc::new(AtomicU16::new(503));
        let server = rs_server(manifest_with_server_state(None), None, Arc::clone(&put_status));
        let fixture = Fixture::new("rs-retry", &server.url, false);
        current_book(&fixture, Some(1_900_000_100), |_| {});
        assert_eq!(fixture.run().errors.len(), 1);
        assert_eq!(fixture.state().books["a"].rejected_sdr_mtime, 0);
        put_status.store(200, Ordering::SeqCst);
        assert!(fixture.run().errors.is_empty());
        assert_eq!(fixture.state().books["a"].pushed_sdr_mtime, 1_900_000_100);
    }

    #[test]
    fn a_sidecar_over_the_bundle_cap_is_skipped_as_too_large_and_not_retried() {
        let server = rs_server(manifest_with_server_state(None), None, ok_puts());
        let fixture = Fixture::new("rs-too-large", &server.url, false);
        let book = current_book(&fixture, Some(1_900_000_100), |_| {});
        // Incompressible bytes, so the bundle really is over the cap.
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let noise: Vec<u8> = (0..sdr::MAX_BUNDLE_BYTES + 1024 * 1024)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 24) as u8
            })
            .collect();
        let sdr_dir = sdr::sdr_dir_for(&book);
        fs::write(sdr_dir.join("huge.mbs"), noise).unwrap();
        set_dir_mtimes(&sdr_dir, 1_900_000_100);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(server.count("PUT", ""), 0);
        assert!(report.skipped.contains(&("a".to_string(), Skip::TooLarge)));
        assert_eq!(fixture.state().books["a"].rejected_sdr_mtime, 1_900_000_100);
        let status = server.last_body("POST", STATUS_URL);
        assert_eq!(status["sync"]["skipped"][0]["reason"], "too_large");

        // Still too large, still not packed again: the skip is remembered.
        let report = fixture.run();
        assert!(report.skipped.contains(&("a".to_string(), Skip::TooLarge)));
        assert_eq!(server.count("PUT", ""), 0);
    }

    #[test]
    fn a_sidecar_that_changed_while_being_packed_is_not_pushed() {
        let server = rs_server(manifest_with_server_state(None), None, ok_puts());
        let fixture = Fixture::new("rs-changed", &server.url, false);
        let book = current_book(&fixture, Some(1_900_000_100), |_| {});
        let client = Client::new(&fixture.config);
        let sdr_dir = sdr::sdr_dir_for(&book);
        let options = fixture.options();
        let halt = Halt::new(&fixture.config, &options);
        let push = |local| {
            push_sidecar(&fixture.config, &client, &halt, "a", &sdr_dir, local, Whose::Live(None), "")
                .unwrap()
        };

        // `local` was read before the pack; the files now say otherwise.
        let outcome = push(1_900_000_050);
        assert!(matches!(outcome, PushOutcome::Changed));
        assert_eq!(server.count("PUT", ""), 0);
        let outcome = push(1_900_000_100);
        assert!(matches!(outcome, PushOutcome::Pushed));
        assert_eq!(server.count("PUT", ""), 1);
    }

    #[test]
    fn a_server_bundle_declaring_more_than_the_free_space_allows_is_not_applied() {
        let (local, server_mtime) = (1_900_000_100u64, 1_900_000_900u64);
        let probe = Fixture::new("rs-budget-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"server-progress");
        let server = rs_server(manifest_with_server_state(Some(server_mtime)), Some(bundle), ok_puts());
        let mut fixture = Fixture::new("rs-budget", &server.url, false);
        fixture.config.min_free_mb = u64::MAX / 2; // no room for anything
        let book = current_book(&fixture, Some(local), |_| {});

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(server.count("GET", "/api/v1/books/a/reading_state"), 0);
        assert!(report.skipped.contains(&("a".to_string(), Skip::LowSpace)));
        assert_eq!(sidecar_text(&book), "local-progress");
    }

    // ---- two phases ----

    #[test]
    fn a_deferred_download_never_skips_the_reading_state_sync() {
        for (n, switch) in ["auto_download_off", "low_space"].into_iter().enumerate() {
            let server = rs_server(one_book_manifest(), None, ok_puts());
            let mut fixture = Fixture::new(&format!("deferred-{n}"), &server.url, false);
            if n == 0 {
                fixture.config.auto_download = false;
            } else {
                fixture.config.min_free_mb = u64::MAX / 2;
            }
            // Tracked, but the manifest now carries a different sha.
            let book = current_book(&fixture, Some(1_900_000_100), |b| b.sha256 = "old".into());

            let report = fixture.run();
            assert!(report.errors.is_empty(), "{switch}: {:?}", report.errors);
            assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0, "{switch}");
            assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1, "{switch}");
            assert_eq!(fs::read(&book).unwrap(), b"previous edition");
            assert!(report.skipped.iter().any(|(id, _)| id == "a"), "{switch}");
        }
    }

    #[test]
    fn reading_state_goes_up_before_a_replacement_is_downloaded() {
        let server = rs_server(one_book_manifest(), None, ok_puts());
        let fixture = Fixture::new("phase-order", &server.url, false);
        current_book(&fixture, Some(1_900_000_100), |b| b.sha256 = "old".into());

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.downloaded, 1);
        let requests = server.requests.lock().unwrap().clone();
        let put_at = requests.iter().position(|r| r.method == "PUT").unwrap();
        let file_at = requests.iter().position(|r| r.path == "/api/v1/books/a/file").unwrap();
        assert!(put_at < file_at, "phase 1 (reading state) precedes phase 2 (download)");
        // One status report, and it is the last request.
        assert_eq!(server.count("POST", STATUS_URL), 1);
        assert_eq!(requests.last().unwrap().path, STATUS_URL);
    }

    #[test]
    fn a_new_book_gets_its_reading_state_applied_after_the_download() {
        let probe = Fixture::new("new-book-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"server-progress");
        let server = rs_server(manifest_with_server_state(Some(1_900_000_900)), Some(bundle), ok_puts());
        let fixture = Fixture::new("new-book-state", &server.url, false);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!((report.downloaded, report.applied_states), (1, 1));
        assert_eq!(sidecar_text(&fixture.docs().join("Book.azw3")), "server-progress");
    }

    #[test]
    fn a_book_the_user_deleted_is_downloaded_again_on_purpose() {
        let server = rs_server(one_book_manifest(), None, ok_puts());
        let fixture = Fixture::new("deleted-by-user", &server.url, false);
        let book = current_book(&fixture, None, |_| {});
        fs::remove_file(&book).unwrap();

        let report = fixture.run();
        assert_eq!(report.downloaded, 1);
        assert_eq!(fs::read(&book).unwrap(), BOOK_BYTES);
    }

    // ---- collisions ----

    fn two_item_manifest(first: &str, second: &str) -> serde_json::Value {
        let mut manifest = one_book_manifest();
        manifest["items"][0]["filename"] = serde_json::json!(first);
        let mut other = manifest["items"][0].clone();
        other["id"] = serde_json::json!("b");
        other["filename"] = serde_json::json!(second);
        other["url"] = serde_json::json!("/api/v1/books/b/file");
        manifest["items"].as_array_mut().unwrap().push(other);
        manifest
    }

    fn book_server(manifest: serde_json::Value) -> TestServer {
        TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") | ("GET", "/api/v1/books/b/file") => {
                (200, BOOK_BYTES.to_vec())
            }
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        })
    }

    #[test]
    fn items_sharing_a_sidecar_stem_or_a_name_in_another_case_are_not_both_synced() {
        for (n, (first, second)) in [
            ("Book.azw3", "Book.mobi"),   // same Book.sdr / Book.part
            ("Book.azw3", "BOOK.AZW3"),   // same file on a case-insensitive filesystem
        ]
        .into_iter()
        .enumerate()
        {
            let server = book_server(two_item_manifest(first, second));
            let fixture = Fixture::new(&format!("collide-{n}"), &server.url, false);
            let report = fixture.run();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(report.downloaded, 1, "case {n}");
            assert_eq!(server.count("GET", "/api/v1/books/b/file"), 0, "case {n}");
            assert_eq!(report.skipped, vec![("b".to_string(), Skip::FilenameCollision)]);
            assert_eq!(fixture.names(), vec![first.to_string()]);
            assert!(!fixture.state().books.contains_key("b"));
        }
    }

    #[test]
    fn a_new_item_never_lands_on_a_tracked_book_the_manifest_no_longer_lists() {
        let mut manifest = one_book_manifest();
        manifest["items"][0]["id"] = serde_json::json!("b");
        manifest["items"][0]["url"] = serde_json::json!("/api/v1/books/b/file");
        let server = book_server(manifest);
        let fixture = Fixture::new("collide-orphan", &server.url, false);
        // An older book "a" lives at Book.azw3 and is no longer in the manifest.
        let orphan = current_book(&fixture, Some(1_900_000_100), |b| b.sha256 = "x".into());
        fs::write(&orphan, b"the orphan's own bytes").unwrap();

        let report = fixture.run();
        assert_eq!(report.downloaded, 0);
        assert_eq!(report.skipped, vec![("b".to_string(), Skip::FilenameCollision)]);
        assert_eq!(fs::read(&orphan).unwrap(), b"the orphan's own bytes");
        assert_eq!(sidecar_text(&orphan), "local-progress");
        assert_eq!(report.orphans.len(), 1);
    }

    fn manifest_for_b() -> serde_json::Value {
        let mut manifest = one_book_manifest();
        manifest["items"][0]["id"] = serde_json::json!("b");
        manifest["items"][0]["url"] = serde_json::json!("/api/v1/books/b/file");
        manifest
    }

    #[test]
    fn a_tracked_orphan_that_is_the_new_items_book_is_re_adopted_under_the_new_id() {
        let server = book_server(manifest_for_b());
        let fixture = Fixture::new("readopt", &server.url, false);
        let orphan = current_book(&fixture, Some(1_900_000_100), |book| {
            book.orphan = true;
            book.pushed_sdr_mtime = 1_900_000_100;
            book.thumbnail_filename = Some("cover.jpg".into());
        });
        let before = fs::metadata(&orphan).unwrap().modified().unwrap();

        let dry = crate::plan::plan_lines(&fixture.config, None).unwrap();
        assert!(dry.iter().any(|line| line.contains("re-adopt as item b")), "{dry:?}");
        assert!(dry.iter().all(|line| !line.contains("filename_collision")), "{dry:?}");
        assert!(fixture.state().books.contains_key("a"), "the dry run must not move anything");

        let report = fixture.run();

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!((report.downloaded, report.adopted, report.removed), (0, 1, 0));
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(server.count("GET", "/api/v1/books/b/file"), 0);
        // The file and its sidecar were not touched.
        assert_eq!(fs::read(&orphan).unwrap(), BOOK_BYTES);
        assert_eq!(fs::metadata(&orphan).unwrap().modified().unwrap(), before);
        assert_eq!(sidecar_text(&orphan), "local-progress");
        // The state entry moved; the cover record travelled with it.
        let state = fixture.state();
        assert!(!state.books.contains_key("a"));
        let book = &state.books["b"];
        assert_eq!(book.path, orphan);
        assert!(!book.orphan);
        assert_eq!(book.thumbnail_filename.as_deref(), Some("cover.jpg"));
        // The server knows nothing of the new id yet: the sidecar goes up to it.
        assert_eq!(report.pushed_states, 1);
        assert!(report.orphans.is_empty());
    }

    #[test]
    fn only_an_exact_orphan_is_re_adopted_everything_else_stays_a_collision() {
        let server = book_server(manifest_for_b());
        let fixture = Fixture::new("readopt-not", &server.url, false);

        // Recorded sha matches, but the file on disk is not those bytes.
        let orphan = current_book(&fixture, None, |book| book.orphan = true);
        fs::write(&orphan, b"same-length-xxx").unwrap();
        let report = fixture.run();
        assert_eq!(report.skipped, vec![("b".to_string(), Skip::FilenameCollision)]);
        assert_eq!(fs::read(&orphan).unwrap(), b"same-length-xxx");
        assert!(fixture.state().books.contains_key("a"));

        // The file is right but the state's sha is another edition.
        fs::write(&orphan, BOOK_BYTES).unwrap();
        let mut state = fixture.state();
        state.books.get_mut("a").unwrap().sha256 = "other".into();
        state.save(&fixture.config.state_file).unwrap();
        let report = fixture.run();
        assert_eq!(report.skipped, vec![("b".to_string(), Skip::FilenameCollision)]);

        // An orphan that is not (yet) flagged is not touched either.
        let mut state = fixture.state();
        let book = state.books.get_mut("a").unwrap();
        book.sha256 = sha256_hex(BOOK_BYTES);
        book.orphan = false;
        state.save(&fixture.config.state_file).unwrap();
        // (The pass itself flags it again after it ran to the end.)
        let report = fixture.run();
        assert_eq!(report.skipped, vec![("b".to_string(), Skip::FilenameCollision)]);
        assert_eq!(report.downloaded + report.adopted, 0);
        assert!(fixture.state().books.contains_key("a"));
    }

    fn manifest_of(value: serde_json::Value) -> Manifest {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn an_orphan_under_another_filename_is_not_re_adopted_for_the_same_bytes() {
        // Right sha, right bytes, but the item wants a different name.
        let mut value = manifest_for_b();
        value["items"][0]["filename"] = serde_json::json!("Elsewhere.azw3");
        let fixture = Fixture::new("readopt-name", "http://127.0.0.1:1", false);
        current_book(&fixture, None, |book| book.orphan = true);
        // The wanted name holds the right bytes too (an untracked copy), so
        // only the orphan's own path tells the two apart.
        fs::write(fixture.docs().join("Elsewhere.azw3"), BOOK_BYTES).unwrap();
        let state = fixture.state();
        assert!(readoptions(&fixture.config, &manifest_of(value), &state).is_empty());
        // Control: with the name the orphan holds it is handed over.
        let found = readoptions(&fixture.config, &manifest_of(manifest_for_b()), &state);
        assert_eq!(found, vec![("a".to_string(), "b".to_string())]);
    }

    #[test]
    fn an_item_that_already_has_its_own_state_entry_is_never_overwritten_by_an_orphan() {
        let fixture = Fixture::new("readopt-own", "http://127.0.0.1:1", false);
        current_book(&fixture, None, |book| book.orphan = true);
        let own = fixture.docs().join("Own.azw3");
        fs::write(&own, b"x").unwrap();
        let mut state = fixture.state();
        state.books.insert("b".into(), BookState { path: own, sha256: "own".into(), ..Default::default() });
        assert!(readoptions(&fixture.config, &manifest_of(manifest_for_b()), &state).is_empty());
    }

    #[test]
    fn an_orphan_is_handed_to_one_item_only() {
        let manifest = serde_json::json!({
            "version": 4,
            "generated_at": unix_now(),
            "items": [
                {"id": "b", "title": "B", "format": "azw3", "filename": "Book.azw3",
                 "size": BOOK_BYTES.len(), "sha256": sha256_hex(BOOK_BYTES), "url": "/api/v1/books/b/file"},
                {"id": "c", "title": "C", "format": "azw3", "filename": "Book.azw3",
                 "size": BOOK_BYTES.len(), "sha256": sha256_hex(BOOK_BYTES), "url": "/api/v1/books/c/file"},
            ],
            "status_url": STATUS_URL,
        });
        let server = book_server(manifest);
        let fixture = Fixture::new("readopt-once", &server.url, false);
        current_book(&fixture, None, |book| book.orphan = true);
        let report = fixture.run();
        assert_eq!(report.adopted, 1);
        let state = fixture.state();
        assert!(state.books.contains_key("b") && !state.books.contains_key("c"));
        assert_eq!(report.skipped, vec![("c".to_string(), Skip::FilenameCollision)]);
    }

    #[test]
    fn a_removal_sharing_a_sidecar_stem_with_a_delivered_book_touches_nothing() {
        let mut manifest = one_book_manifest();
        manifest["removals"] = serde_json::json!([
            {"id": "old", "filename": "Book.mobi", "ack_url": "/api/v1/removals/1/ack"}
        ]);
        let server = book_server(manifest);
        let fixture = Fixture::new("collide-removal", &server.url, false);
        let report = fixture.run();
        assert_eq!(report.downloaded, 1);
        assert_eq!(report.removed, 0);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
        assert!(report.skipped.contains(&("old".to_string(), Skip::FilenameCollision)));
        assert!(fixture.docs().join("Book.azw3").exists());
    }

    // ---- adoption and state loss ----

    #[test]
    fn a_file_already_there_with_the_right_bytes_is_adopted_without_touching_anything() {
        // No status report here: its device probe is the one allowed lipc use.
        let mut manifest = one_book_manifest();
        manifest.as_object_mut().unwrap().remove("status_url");
        let server = rs_server(manifest, None, ok_puts());
        let mut fixture = Fixture::new("adopt", &server.url, false);
        fixture.config.lipc = true; // would spawn on a download or delete
        let path = fixture.docs().join("Book.azw3");
        fs::write(&path, BOOK_BYTES).unwrap();
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        let spawns = lipc::SPAWNS.with(|n| n.get());

        let report = fixture.run();

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!((report.adopted, report.downloaded), (1, 0));
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0);
        assert_eq!(lipc::SPAWNS.with(|n| n.get()), spawns);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
        let book = fixture.state().books["a"].clone();
        assert_eq!((book.path.clone(), book.sha256.clone()), (path, sha256_hex(BOOK_BYTES)));
    }

    #[test]
    fn a_same_sized_file_with_other_bytes_is_not_adopted() {
        let server = rs_server(one_book_manifest(), None, ok_puts());
        let fixture = Fixture::new("no-adopt", &server.url, false);
        let path = fixture.docs().join("Book.azw3");
        fs::write(&path, vec![b'x'; BOOK_BYTES.len()]).unwrap();

        let report = fixture.run();
        assert_eq!((report.adopted, report.downloaded), (0, 1));
        assert_eq!(fs::read(&path).unwrap(), BOOK_BYTES);
    }

    #[test]
    fn adoption_needs_neither_auto_download_nor_free_space() {
        let server = rs_server(one_book_manifest(), None, ok_puts());
        let mut fixture = Fixture::new("adopt-switches", &server.url, false);
        fixture.config.auto_download = false;
        fixture.config.min_free_mb = u64::MAX / 2;
        fs::write(fixture.docs().join("Book.azw3"), BOOK_BYTES).unwrap();
        assert_eq!(fixture.run().adopted, 1);
    }

    #[test]
    fn a_removal_with_an_unknown_id_pushes_the_sidecar_first_and_a_failure_keeps_it() {
        let put_status = Arc::new(AtomicU16::new(403));
        let server = removal_server(removal_manifest("unknown", "Gone.azw3"), Arc::clone(&put_status));
        let fixture = Fixture::new("removal-unknown-push", &server.url, false);
        fixture.book("Gone.azw3");

        let report = fixture.run();
        assert_eq!((report.removed, report.errors.len()), (0, 1));
        assert_eq!(fixture.names(), vec!["Gone.azw3", "Gone.sdr"]);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);

        // Accepted next time: the push happened, then the delete and ack.
        put_status.store(200, Ordering::SeqCst);
        assert_eq!(fixture.run().removed, 1);
        assert!(fixture.names().is_empty());

        // The API's own 404 still means "book unknown": nothing to save.
        let put_status = Arc::new(AtomicU16::new(404));
        let server = removal_server(removal_manifest("unknown", "Gone.azw3"), put_status);
        let fixture = Fixture::new("removal-unknown-404", &server.url, false);
        fixture.book("Gone.azw3");
        assert_eq!(fixture.run().removed, 1);
        assert!(fixture.names().is_empty());
    }

    // ---- 2xx answers must confirm ----

    #[test]
    fn a_removal_ack_without_ok_true_is_an_error_and_the_next_pass_acks_again() {
        let acked = Arc::new(AtomicU16::new(0));
        let flag = Arc::clone(&acked);
        let manifest = removal_manifest("a", "Gone.azw3");
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("POST", "/api/v1/removals/1/ack") if flag.load(Ordering::SeqCst) == 0 => {
                (200, b"<html>captive portal</html>".to_vec())
            }
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("ack-unconfirmed", &server.url, false);
        let book = fixture.book("Gone.azw3");
        fixture.track("a", &book);

        let report = fixture.run();
        assert_eq!((report.removed, report.errors.len()), (0, 1));
        assert!(fixture.state().books.contains_key("a")); // not pruned until acked

        acked.store(1, Ordering::SeqCst);
        let report = fixture.run();
        assert_eq!(report.removed, 1);
        assert!(!fixture.state().books.contains_key("a"));
    }

    #[test]
    fn a_status_answer_without_ok_true_is_an_error_of_the_client() {
        let server = TestServer::start(|_| (200, br#"{"fine":"yes"}"#.to_vec()));
        let fixture = Fixture::new("status-unconfirmed", &server.url, false);
        let client = Client::new(&fixture.config);
        assert!(matches!(
            client.post_json("/x", &serde_json::json!({})),
            Err(ApiError::Unconfirmed(_))
        ));
        let server = TestServer::start(|_| (200, br#"{"ok":true,"low_space":true,"evictions_pending":2}"#.to_vec()));
        let fixture = Fixture::new("status-confirmed", &server.url, false);
        let answer = Client::new(&fixture.config).post_json("/x", &serde_json::json!({})).unwrap();
        log_status_answer(&answer); // reads low_space / evictions_pending without choking
    }

    // ---- size caps ----

    #[test]
    fn oversized_manifest_and_cover_bodies_are_refused() {
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => (200, vec![b' '; 9 * 1024 * 1024]),
            _ => (200, vec![0u8; 5 * 1024 * 1024]),
        });
        let fixture = Fixture::new("caps", &server.url, false);
        let client = Client::new(&fixture.config);
        assert!(matches!(client.manifest(), Err(ApiError::TooLarge(_))));
        assert!(matches!(client.download_bytes("/cover"), Err(ApiError::TooLarge(_))));
    }

    #[test]
    fn only_a_definitive_4xx_counts_as_a_rejection() {
        let status = |code: i32| ApiError::Status(code, "u".into());
        for code in [400, 409, 413, 422] {
            assert!(status(code).is_definitive_rejection(), "{code}");
        }
        // 401/403 are about the token or a proxy, not about these bytes.
        for code in [401, 403, 404, 408, 429, 500, 503] {
            assert!(!status(code).is_definitive_rejection(), "{code}");
        }
        assert!(!ApiError::Http("reset".into()).is_definitive_rejection());
    }

    // ---- whole-tree guarantees ------------------------------------------

    fn long_ago() -> std::time::SystemTime {
        std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000)
    }

    /// What one path looked like: kind, size, mtime (ns), content hash.
    #[derive(Debug, PartialEq, Eq, Clone)]
    struct Entry {
        dir: bool,
        len: u64,
        mtime: u128,
        sha: String,
    }

    /// Every path under `root` (relative, `/`-separated) with its facts.
    fn tree(root: &Path) -> std::collections::BTreeMap<String, Entry> {
        fn walk(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, Entry>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).unwrap();
                let relative = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                let mtime = meta
                    .modified()
                    .unwrap()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let sha = if meta.is_file() { sha256_hex(&fs::read(&path).unwrap()) } else { String::new() };
                out.insert(relative, Entry { dir: meta.is_dir(), len: meta.len(), mtime, sha });
                if meta.is_dir() {
                    walk(root, &path, out);
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    /// Moves every file and directory under `root` to the distant past, so
    /// any later write shows as a changed mtime.
    fn age_everything(root: &Path) {
        for entry in fs::read_dir(root).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                age_everything(&path);
            }
            fs::File::open(&path).unwrap().set_modified(long_ago()).unwrap();
        }
        fs::File::open(root).unwrap().set_modified(long_ago()).unwrap();
    }

    /// A device-like fixture for the tree tests: a tracked, current book
    /// with a sidecar the server has newer state for, a book the server
    /// asks to remove, a new book with a cover, a cover cache, a clippings
    /// file. Every mtime is in the past.
    fn busy_device(fixture: &Fixture) -> serde_json::Value {
        let keep = fixture.docs().join("Keep.azw3");
        fs::write(&keep, BOOK_BYTES).unwrap();
        let sdr_dir = sdr::sdr_dir_for(&keep);
        fs::create_dir_all(&sdr_dir).unwrap();
        fs::write(sdr_dir.join("position.mbp1"), b"local-progress").unwrap();
        set_dir_mtimes(&sdr_dir, 1_000_000_100);
        let gone = fixture.docs().join("Gone.azw3");
        fs::write(&gone, b"evict me").unwrap();
        fs::create_dir_all(&fixture.config.thumbnail_dir).unwrap();
        fs::write(fixture.config.thumbnail_dir.join("old-cover.jpg"), b"jpg").unwrap();
        fs::write(&fixture.config.clippings_path, b"highlights").unwrap();

        let mut state = State::default();
        state.books.insert(
            "k".into(),
            BookState { path: keep, sha256: sha256_hex(BOOK_BYTES), ..Default::default() },
        );
        state.books.insert(
            "r".into(),
            BookState { path: gone, sha256: "x".into(), ..Default::default() },
        );
        state.save(&fixture.config.state_file).unwrap();

        let entry = |id: &str, filename: &str| {
            serde_json::json!({
                "id": id, "title": id, "format": "azw3", "filename": filename,
                "size": BOOK_BYTES.len(), "sha256": sha256_hex(BOOK_BYTES),
                "url": format!("/api/v1/books/{id}/file"),
            })
        };
        let mut keep_item = entry("k", "Keep.azw3");
        keep_item["reading_state"] = serde_json::json!({"mtime": 1_900_000_000u64});
        let mut new_item = entry("n", "New.azw3");
        new_item["thumbnail"] = serde_json::json!({"url": "/api/v1/thumb", "filename": "n.jpg"});
        serde_json::json!({
            "version": 4,
            "items": [keep_item, new_item],
            "removals": [{"id": "r", "filename": "Gone.azw3", "thumbnail_filename": "old-cover.jpg",
                          "ack_url": "/api/v1/removals/1/ack"}],
            "clippings_url": "/api/v1/clippings",
            "status_url": STATUS_URL,
        })
    }

    fn busy_server(fixture: &Fixture, manifest: serde_json::Value) -> TestServer {
        let bundle = bundle_with(fixture, b"server-progress");
        TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/k/file") | ("GET", "/api/v1/books/n/file") => {
                (200, BOOK_BYTES.to_vec())
            }
            ("GET", "/api/v1/books/k/reading_state") => (200, bundle.clone()),
            ("GET", "/api/v1/thumb") => (200, b"jpg".to_vec()),
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        })
    }

    /// A pass with the pass lock outside the compared tree (on the device
    /// it lives on tmpfs, never in the userstore).
    fn lock_outside(fixture: &mut Fixture, tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kindled-lockdir-{tag}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fixture.lock_paths = vec![dir.join("kindled.lock")];
        dir
    }

    #[test]
    fn a_pass_with_every_switch_at_its_default_writes_only_books_state_and_log() {
        let mut fixture = Fixture::new("conservative", "http://127.0.0.1:1", false);
        // The shipped defaults, not the fixture's "everything on".
        fixture.config = Config {
            api_token: "tok".into(),
            thumbnail_dir: fixture.config.thumbnail_dir.clone(),
            clippings_path: fixture.config.clippings_path.clone(),
            book_in_use_secs: 0,
            ..Config::defaults("http://127.0.0.1:1", &fixture.root, fixture.docs())
        };
        assert!(fixture.config.auto_download && fixture.config.sdr_push && fixture.config.clippings);
        assert!(!fixture.config.sdr_apply && !fixture.config.removals);
        assert!(!fixture.config.thumbnails && !fixture.config.lipc && !fixture.config.hardening);
        let manifest = busy_device(&fixture);
        let server = busy_server(&fixture, manifest);
        fixture.config.server_url = server.url.clone();
        let lock_dir = lock_outside(&mut fixture, "conservative");
        age_everything(&fixture.root);
        let before = tree(&fixture.root);
        let spawns = lipc::SPAWNS.with(|n| n.get());

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let after = tree(&fixture.root);

        // Exactly the work these defaults allow happened...
        assert_eq!(report.downloaded, 1);
        assert!(report.clippings_pushed);
        assert_eq!(server.count("PUT", "/api/v1/books/k/reading_state"), 1);
        // ...and nothing the switches forbid.
        assert_eq!(server.count("GET", "/api/v1/books/k/reading_state"), 0);
        assert_eq!(server.count("GET", "/api/v1/thumb"), 0);
        assert_eq!(server.count("POST", "/api/v1/removals"), 0);
        assert_eq!(lipc::SPAWNS.with(|n| n.get()), spawns);

        let is_log_or_state = |path: &str| {
            matches!(path, "state.json" | "state.json.bak" | "last-sync.txt")
                || path.starts_with("kindled.log")
        };
        let mut touched = vec![];
        for (path, entry) in &after {
            match before.get(path) {
                None => touched.push(path.clone()),
                // Directories change mtime whenever an entry is added.
                Some(old) if old.dir && entry.dir => {}
                Some(old) if old != entry => touched.push(path.clone()),
                Some(_) => {}
            }
        }
        for path in before.keys() {
            assert!(after.contains_key(path), "{path} disappeared");
        }
        touched.retain(|path| !is_log_or_state(path));
        assert_eq!(touched, vec!["docs/New.azw3".to_string()], "unexpected writes: {touched:?}");
        fs::remove_dir_all(lock_dir).ok();
    }

    #[test]
    fn a_dry_run_and_a_doctor_run_change_nothing_and_spawn_nothing() {
        // HOME=0 is the default and must stay pinned, HOME=1 is the new surface.
        readonly_commands_change_nothing(false);
        readonly_commands_change_nothing(true);
    }

    fn readonly_commands_change_nothing(home: bool) {
        let mut fixture = Fixture::new(
            if home { "readonly-cmds-home" } else { "readonly-cmds-off" },
            "http://127.0.0.1:1",
            false,
        );
        // The most dangerous configuration there is: every switch on.
        fixture.config.sdr_apply = true;
        fixture.config.removals = true;
        fixture.config.thumbnails = true;
        fixture.config.lipc = true;
        fixture.config.hardening = true;
        // Folio Home too: the dry-run prints its cache line and doctor its rows.
        fixture.config.home = home;
        let manifest = busy_device(&fixture);
        let server = busy_server(&fixture, manifest);
        fixture.config.server_url = server.url.clone();
        fs::write(&fixture.config.config_path, "SERVER_URL=http://h:1\n").unwrap();
        // A lipc/chattr/iptables stand-in on PATH that would leave a mark.
        let bin = std::env::temp_dir().join(format!("kindled-fakebin-{}", std::process::id()));
        fs::create_dir_all(&bin).unwrap();
        let mark = bin.join("was-run");
        for name in ["lipc-set-prop", "lipc-get-prop", "lipc-wait-event", "chattr", "iptables", "grep"] {
            let script = bin.join(name);
            fs::write(&script, format!("#!/bin/sh\ntouch {}\n", mark.display())).unwrap();
            fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var_os("PATH");
        // The device has delivered books before, so its fingerprint is on record.
        crate::state::write_firmware_file(&guard::firmware_file(&fixture.config), "Kindle 5.19.2").unwrap();
        age_everything(&fixture.root);
        let before = tree(&fixture.root);
        let spawns = lipc::SPAWNS.with(|n| n.get());

        let plan = crate::plan::plan_lines(&fixture.config, Some("Kindle 5.19.2")).unwrap();
        assert!(plan.iter().any(|line| line.contains("New.azw3")), "{plan:?}");

        let manifest = Client::new(&fixture.config).manifest().map_err(|e| e.to_string());
        let env = crate::doctor::Env {
            firmware: Some("Kindle 5.19.2".into()),
            mounts: String::new(),
            machine: "armv7l".into(),
            path_dirs: vec![bin.clone()],
            root_dev: None,
            hosts: String::new(),
        };
        let found = crate::doctor::checks(&fixture.config, &env, Some(&manifest));
        assert!(!found.is_empty());
        let offline = crate::doctor::checks(&fixture.config, &env, None);
        assert!(!offline.is_empty());
        // HOME=0: no Home row beyond the one "off" line (no hosts, runtime,
        // cache or launcher probing).
        let home_rows = found.iter().filter(|c| c.label.starts_with("home")).count();
        if home {
            assert!(home_rows > 1);
        } else {
            assert_eq!(home_rows, 1);
        }

        assert_eq!(tree(&fixture.root), before, "a read-only command wrote something");
        assert!(!mark.exists(), "a process was started");
        assert_eq!(lipc::SPAWNS.with(|n| n.get()), spawns);
        // Only reads happened on the server side: GET manifest, nothing else.
        assert_eq!(server.requests.lock().unwrap().iter().filter(|r| r.method != "GET").count(), 0);
        assert_eq!(std::env::var_os("PATH"), old_path);
        fs::remove_dir_all(bin).ok();
    }

    // ---- review fixes: mid-pass stops, orphans, collisions, space ----

    const OTHER_BYTES: &[u8] = b"other-bytes";

    fn second_item(id: &str, filename: &str, bytes: &[u8]) -> serde_json::Value {
        serde_json::json!({
            "id": id, "title": id, "format": "azw3", "filename": filename,
            "size": bytes.len(), "sha256": sha256_hex(bytes),
            "url": format!("/api/v1/books/{id}/file"),
        })
    }

    fn pause_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("kindled-e2e-{tag}-{}", std::process::id())).join("PAUSE")
    }

    fn run_with_hook(
        fixture: &Fixture,
        hook: impl Fn() -> bool + Send + Sync + 'static,
    ) -> SyncReport {
        let options = PassOptions {
            lock_paths: fixture.lock_paths.clone(),
            sdr_lock_paths: sdr_locks(&fixture.lock_paths),
            firmware: None,
            check_userstore: false,
            stop_hook: Some(Arc::new(hook)),
            root_dev: None,
            foreground: browser_in_front(),
        };
        run_pass(&fixture.config, &options).unwrap()
    }

    #[test]
    fn a_pause_file_created_mid_pass_stops_downloads_removals_and_acks() {
        let pause = pause_path("pause-mid");
        let mut manifest = one_book_manifest();
        manifest["items"].as_array_mut().unwrap().push(second_item("b", "Other.azw3", OTHER_BYTES));
        manifest["removals"] = serde_json::json!([
            {"id": "r", "filename": "Gone.azw3", "ack_url": "/api/v1/removals/1/ack"}
        ]);
        // The PAUSE file appears while the first book is being served.
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => {
                fs::write(&pause, b"").unwrap();
                (200, BOOK_BYTES.to_vec())
            }
            ("GET", "/api/v1/books/b/file") => (200, OTHER_BYTES.to_vec()),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("pause-mid", &server.url, false);
        let gone = fixture.docs().join("Gone.azw3");
        fs::write(&gone, b"bytes").unwrap();

        let report = fixture.run();

        assert!(report.halted, "the pass must report that it stopped early");
        assert_eq!((report.downloaded, report.removed), (0, 0));
        assert_eq!(server.count("GET", "/api/v1/books/b/file"), 0, "the second book is not fetched");
        assert!(gone.exists(), "the removal target is untouched");
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
        assert_eq!(server.count("POST", STATUS_URL), 0, "a stopped pass sends no report");
        assert!(!fixture.names().contains(&"Book.azw3".to_string()), "nothing placed after the pause");
    }

    #[test]
    fn a_pause_file_created_during_the_final_push_stops_the_removal_before_the_delete() {
        let pause = pause_path("pause-removal");
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(removal_manifest("r", "Gone.azw3")),
            ("PUT", _) => {
                fs::write(&pause, b"").unwrap();
                put_reply(200, request)
            }
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("pause-removal", &server.url, false);
        let gone = fixture.book("Gone.azw3");
        fixture.track("r", &gone);

        let report = fixture.run();

        assert!(report.halted);
        assert_eq!(report.removed, 0);
        assert!(gone.exists() && sdr::sdr_dir_for(&gone).exists());
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0, "nothing is acked");
        assert!(fixture.state().books.contains_key("r"));
    }

    #[test]
    fn a_stop_after_the_download_leaves_the_old_book_in_place() {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let served = Arc::clone(&flag);
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(one_book_manifest()),
            ("GET", "/api/v1/books/a/file") => {
                served.store(true, Ordering::SeqCst);
                (200, BOOK_BYTES.to_vec())
            }
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("stop-after-download", &server.url, false);
        let book = fixture.book("Book.azw3");
        fixture.track("a", &book);

        let report = run_with_hook(&fixture, move || flag.load(Ordering::SeqCst));

        assert!(report.interrupted);
        assert_eq!(fs::read(&book).unwrap(), b"book", "the replaced file is not touched");
        assert!(fixture.names().contains(&".Book.azw3.kindled-part".to_string()), "the verified partial stays");
        assert_eq!(server.count("POST", STATUS_URL), 0);
    }

    #[test]
    fn a_stop_before_anything_starts_does_nothing() {
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("stop-at-start", &server.url, false);
        let report = run_with_hook(&fixture, || true);
        assert!(report.interrupted);
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0);
        assert_eq!(server.count("POST", STATUS_URL), 0);
    }

    #[test]
    fn an_orphan_is_still_reported_in_books_so_the_server_keeps_its_delivery() {
        // A transient omission (the server's library mount was away): the
        // book is flagged an orphan, but it IS on the device.
        let server = serve(serde_json::json!({"version": 4, "items": [], "status_url": STATUS_URL}));
        let fixture = Fixture::new("omitted-once", &server.url, false);
        let book = fixture.book("Delivered.azw3");
        fixture.track("a", &book);
        let first = fixture.run();
        assert_eq!(first.orphans.len(), 1);
        // State was loaded clean in the second pass.
        fixture.run();
        let status = server.last_body("POST", STATUS_URL);
        let ids: Vec<&str> =
            status["books"].as_array().unwrap().iter().filter_map(|b| b["id"].as_str()).collect();
        assert_eq!(ids, vec!["a"]);
        assert_eq!(status["orphans"][0]["id"], "a");
    }

    #[test]
    fn the_orphan_flag_is_cleared_when_listed_again_even_if_the_pass_has_errors() {
        let mut manifest = one_book_manifest();
        manifest["items"].as_array_mut().unwrap().push(second_item("u", "../escape.azw3", OTHER_BYTES));
        let server = serve(manifest);
        let fixture = Fixture::new("orphan-cleared", &server.url, false);
        let book = fixture.book("Book.azw3");
        fs::write(&book, BOOK_BYTES).unwrap();
        fixture.track("a", &book);
        let mut state = fixture.state();
        state.books.get_mut("a").unwrap().orphan = true;
        state.books.get_mut("a").unwrap().sha256 = sha256_hex(BOOK_BYTES);
        state.save(&fixture.config.state_file).unwrap();

        let report = fixture.run();

        assert!(!report.errors.is_empty(), "the unsafe item is an error");
        assert!(!fixture.state().books["a"].orphan, "listed again: no longer an orphan");
    }

    #[test]
    fn books_is_sent_only_by_a_normal_pass_that_started_from_a_clean_state() {
        // Paused by the server.
        let mut manifest = one_book_manifest();
        manifest["paused"] = serde_json::json!(true);
        let server = serve(manifest);
        let fixture = Fixture::new("books-paused", &server.url, false);
        let book = fixture.book("Book.azw3");
        fixture.track("a", &book);
        fixture.run();
        assert!(server.last_body("POST", STATUS_URL).get("books").is_none());

        // Frozen (unknown manifest version).
        let mut manifest = one_book_manifest();
        manifest["version"] = serde_json::json!(9);
        let server = serve(manifest);
        let fixture = Fixture::new("books-frozen", &server.url, false);
        fixture.run();
        assert!(server.last_body("POST", STATUS_URL).get("books").is_none());

        // A normal pass with no state.json yet: not a complete picture.
        let server = serve(one_book_manifest());
        let fixture = Fixture::new("books-blank", &server.url, false);
        let report = fixture.run();
        assert_eq!(report.downloaded, 1);
        assert!(server.last_body("POST", STATUS_URL).get("books").is_none());
        // The next pass starts from the state the first one saved.
        fixture.run();
        assert_eq!(server.last_body("POST", STATUS_URL)["books"][0]["id"], "a");
    }

    #[test]
    fn a_listed_item_never_overwrites_the_file_another_tracked_book_still_holds() {
        // X (sorts first) wants Book.azw3; Y still holds it under an
        // unchanged sha and is itself listed under a suffixed name.
        let mut manifest = one_book_manifest();
        manifest["items"] = serde_json::json!([
            second_item("x", "Book.azw3", OTHER_BYTES),
            second_item("y", "Book [yyyyyy].azw3", BOOK_BYTES),
        ]);
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/x/file") => (200, OTHER_BYTES.to_vec()),
            ("GET", "/api/v1/books/y/file") => (200, BOOK_BYTES.to_vec()),
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("held-collision", &server.url, false);
        let held = fixture.docs().join("Book.azw3");
        fs::write(&held, BOOK_BYTES).unwrap();
        let mut state = State::default();
        state.books.insert(
            "y".into(),
            BookState { path: held.clone(), sha256: sha256_hex(BOOK_BYTES), ..Default::default() },
        );
        state.save(&fixture.config.state_file).unwrap();

        let report = fixture.run();

        assert_eq!(fs::read(&held).unwrap(), BOOK_BYTES, "Y's file is untouched");
        assert!(report.skipped.contains(&("x".to_string(), Skip::FilenameCollision)), "{:?}", report.skipped);
        assert_eq!(server.count("GET", "/api/v1/books/x/file"), 0);
        assert_eq!(fixture.state().books["y"].path, held);
    }

    #[test]
    fn with_removals_off_a_rename_deletes_nothing_and_downloads_nothing() {
        let server = rename_server("New.mobi", ok_puts());
        let mut fixture = Fixture::new("rename-removals-off", &server.url, false);
        fixture.config.removals = false;
        fixture.config.sdr_push = false;
        let old = fixture.book("Old.azw3");
        fixture.track("a", &old);
        fs::create_dir_all(fixture.docs().join("Old.sdr.bak-5")).unwrap();

        let report = fixture.run();

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(fixture.names(), vec!["Old.azw3", "Old.sdr", "Old.sdr.bak-5"]);
        assert!(report.skipped.contains(&("a".to_string(), Skip::RemovalsOff)));
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0);
        assert_eq!(report.downloaded, 0);
    }

    #[test]
    fn a_stem_change_with_sdr_push_off_keeps_a_sidecar_that_holds_state() {
        let server = rename_server("New.mobi", ok_puts());
        let mut fixture = Fixture::new("rename-push-off", &server.url, false);
        fixture.config.sdr_push = false;
        let old = fixture.book("Old.azw3");
        fixture.track("a", &old);

        let report = fixture.run();

        assert_eq!(report.downloaded, 1);
        assert_eq!(fixture.names(), vec!["New.mobi", "Old.sdr"], "the sidecar is not deleted unsaved");
    }

    #[test]
    fn a_failing_download_does_not_starve_the_push_of_a_book_changing_stem() {
        let manifest = serde_json::json!({
            "version": 4,
            "items": [{"id": "a", "title": "T", "format": "mobi", "filename": "New.mobi",
                       "size": 5, "sha256": sha256_hex(b"new!!"), "url": "/api/v1/books/a/file"}],
            "status_url": STATUS_URL,
        });
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => (404, br#"{"error":"gone"}"#.to_vec()),
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("rename-download-fails", &server.url, false);
        let old = fixture.book("Old.azw3");
        fixture.track("a", &old);

        let report = fixture.run();

        assert_eq!(report.errors.len(), 1);
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert!(fixture.state().books["a"].pushed_sdr_mtime > 0);
    }

    #[test]
    fn after_a_stem_change_the_state_pushed_from_the_old_sidecar_is_restored_next_to_the_new_file() {
        const NEW_BYTES: &[u8] = b"new-book-bytes";
        let probe = Fixture::new("stem-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"carried-progress");
        let old_local = 1_700_000_000u64;
        let manifest = serde_json::json!({
            "version": 4, "generated_at": unix_now(),
            "items": [{
                "id": "a", "title": "T", "format": "mobi", "filename": "New.mobi",
                "size": NEW_BYTES.len(), "sha256": sha256_hex(NEW_BYTES),
                "url": "/api/v1/books/a/file",
                // The newest state on the server is this device's own push.
                "reading_state": {"mtime": old_local},
            }],
            "status_url": STATUS_URL,
        });
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => (200, NEW_BYTES.to_vec()),
            ("GET", "/api/v1/books/a/reading_state") => (200, bundle.clone()),
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("stem-restore", &server.url, false);
        let old = fixture.book("Old.azw3");
        set_dir_mtimes(&sdr::sdr_dir_for(&old), old_local);
        fixture.track("a", &old);

        let report = fixture.run();

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(fixture.names(), vec!["New.mobi", "New.sdr"]);
        assert_eq!(sidecar_text(&fixture.docs().join("New.mobi")), "carried-progress");
    }

    #[test]
    fn a_server_bundle_that_is_not_the_one_the_manifest_announced_is_not_unpacked() {
        let probe = Fixture::new("sha-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"server-progress");
        let mut manifest = manifest_with_server_state(Some(1_900_000_900));
        manifest["items"][0]["reading_state"]["sha256"] = serde_json::json!("00".repeat(32));
        let server = rs_server(manifest, Some(bundle.clone()), ok_puts());
        let fixture = Fixture::new("sha-mismatch", &server.url, false);
        let book = current_book(&fixture, Some(1_900_000_100), |_| {});
        fixture.run();
        assert_eq!(sidecar_text(&book), "local-progress");

        let mut manifest = manifest_with_server_state(Some(1_900_000_900));
        manifest["items"][0]["reading_state"]["sha256"] = serde_json::json!(sha256_hex(&bundle));
        let server = rs_server(manifest, Some(bundle), ok_puts());
        let fixture = Fixture::new("sha-match", &server.url, false);
        let book = current_book(&fixture, Some(1_900_000_100), |_| {});
        fixture.run();
        assert_eq!(sidecar_text(&book), "server-progress");
    }

    #[test]
    fn a_removal_deletes_only_the_cover_this_daemon_installed_for_that_book() {
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(serde_json::json!({
                "version": 4, "items": [], "status_url": STATUS_URL,
                "removals": [{"id": "r", "filename": "Gone.azw3", "thumbnail_filename": "someone-else.jpg",
                              "ack_url": "/api/v1/removals/1/ack"}],
            })),
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let mut fixture = Fixture::new("removal-cover", &server.url, false);
        fixture.config.thumbnails = true;
        let covers = fixture.root.join("thumbs");
        fs::create_dir_all(&covers).unwrap();
        fixture.config.thumbnail_dir = covers.clone();
        fs::write(covers.join("someone-else.jpg"), b"another book's cover").unwrap();
        fs::write(covers.join("ours.jpg"), b"jpg").unwrap();
        let gone = fixture.book("Gone.azw3");
        fixture.track("r", &gone);
        let mut state = fixture.state();
        let book = state.books.get_mut("r").unwrap();
        book.thumbnail_filename = Some("ours.jpg".into());
        book.thumbnail_size = 3;
        state.save(&fixture.config.state_file).unwrap();

        let report = fixture.run();

        assert_eq!(report.removed, 1);
        assert!(covers.join("someone-else.jpg").exists(), "a name from the manifest is not trusted");
        assert!(!covers.join("ours.jpg").exists(), "the recorded cover goes with the book");
    }

    #[test]
    fn a_partial_counts_toward_the_room_a_download_needs() {
        let dir = std::env::temp_dir().join(format!("kindled-room-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut config = Config::defaults("http://h:1", &dir, &dir);
        config.book_in_use_secs = 0;
        let mut wanted = item("a", "bb", None);
        wanted.size = 10 * 1024 * 1024;
        let path = dir.join("T.azw3");
        let reserve_leaving = |config: &mut Config, mib: u64| {
            // Free space as it is NOW (the partial already occupies its
            // bytes), minus a reserve that leaves about `mib` MiB usable.
            let free = device::free_bytes(&dir).unwrap();
            config.min_free_mb = free / (1024 * 1024) - mib;
        };

        // 8 MiB of the 10 are on disk; about 3 MiB are usable: the 2 MiB
        // still missing fit, the whole 10 would not.
        fs::write(api::partial_path(&path), vec![0u8; 8 * 1024 * 1024]).unwrap();
        reserve_leaving(&mut config, 3);
        assert_eq!(
            download_plan(&config, None, &wanted, &path),
            DownloadPlan::Download { replaces: false }
        );
        // A partial longer than the item is dropped by the download: it
        // counts for nothing, so all 10 MiB are needed.
        fs::write(api::partial_path(&path), vec![0u8; 12 * 1024 * 1024]).unwrap();
        reserve_leaving(&mut config, 3);
        assert_eq!(download_plan(&config, None, &wanted, &path), DownloadPlan::Skip(Skip::LowSpace));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replacing_a_book_does_not_count_the_old_file_as_free_space() {
        let dir = std::env::temp_dir().join(format!("kindled-room2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut config = Config::defaults("http://h:1", &dir, &dir);
        config.book_in_use_secs = 0;
        let path = dir.join("T.azw3");
        // The old edition, sparse and big so that other tests writing to the
        // same filesystem in parallel cannot move the free-space figure
        // across the margin below.
        let big: u64 = 256 * 1024 * 1024;
        // One byte longer than the item so that adoption does not hash it.
        fs::File::create(&path).unwrap().set_len(big + 1).unwrap();
        let free = device::free_bytes(&dir).unwrap();
        config.min_free_mb = free / (1024 * 1024) - 128; // ~128 MiB usable now
        let mut wanted = item("a", "new", None);
        wanted.size = big;
        let old = BookState { path: path.clone(), sha256: "old".into(), ..Default::default() };
        // The old 256 MiB are only freed AFTER the new file is complete, so
        // 256 MiB of new bytes do not fit into ~128 MiB.
        assert_eq!(
            download_plan(&config, Some(&old), &wanted, &path),
            DownloadPlan::Skip(Skip::LowSpace)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_deferred_download_for_lack_of_room_drops_its_own_partial() {
        let server = serve(one_book_manifest());
        let mut fixture = Fixture::new("room-partial", &server.url, false);
        fixture.config.min_free_mb = u64::MAX / 2; // never satisfiable
        let part = api::partial_path(&fixture.docs().join("Book.azw3"));
        fs::write(&part, b"book").unwrap();
        let report = fixture.run();
        assert!(report.skipped.contains(&("a".to_string(), Skip::LowSpace)));
        assert!(!part.exists());
    }

    #[test]
    fn a_sidecar_dated_far_in_the_future_does_not_hold_a_book_in_use() {
        let mut fixture = Fixture::new("future-sidecar", "http://127.0.0.1:1", false);
        fixture.config.book_in_use_secs = 300;
        let now = unix_now() as u64;
        assert!(recently_modified(&fixture.config, Some(now - 10)));
        assert!(recently_modified(&fixture.config, Some(now + 5)), "clock jitter still counts");
        assert!(!recently_modified(&fixture.config, Some(now - 3_000)));
        assert!(!recently_modified(&fixture.config, Some(now + 30 * 86_400)));
        fixture.config.book_in_use_secs = 0;
        assert!(!recently_modified(&fixture.config, Some(now)));
    }

    #[test]
    fn the_clock_skew_limit_is_120_seconds_and_an_unknown_skew_is_not_trusted() {
        assert!(clock_ok(Some(0)));
        assert!(clock_ok(Some(120)));
        assert!(clock_ok(Some(-120)));
        assert!(!clock_ok(Some(121)));
        assert!(!clock_ok(Some(-121)));
        assert!(!clock_ok(None));
    }

    #[test]
    fn a_paused_or_frozen_pass_says_so_for_the_daemon() {
        let mut manifest = one_book_manifest();
        manifest["paused"] = serde_json::json!(true);
        let server = serve(manifest);
        let fixture = Fixture::new("flag-paused", &server.url, false);
        let report = fixture.run();
        assert!(report.paused && !report.frozen);

        let mut manifest = one_book_manifest();
        manifest["version"] = serde_json::json!(5);
        let server = serve(manifest);
        let fixture = Fixture::new("flag-frozen", &server.url, false);
        let report = fixture.run();
        assert!(report.frozen && !report.paused);
    }

    // ---- second review pass: every safe-point check has a test that needs it ----

    fn run_halting(
        fixture: &Fixture,
        hook: impl Fn() -> bool + Send + Sync + 'static,
        root_dev: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    ) -> Result<SyncReport, ApiError> {
        let options = PassOptions {
            lock_paths: fixture.lock_paths.clone(),
            sdr_lock_paths: sdr_locks(&fixture.lock_paths),
            firmware: None,
            check_userstore: root_dev.is_some(),
            stop_hook: Some(Arc::new(hook)),
            root_dev,
            foreground: browser_in_front(),
        };
        run_pass(&fixture.config, &options)
    }

    #[test]
    fn a_pause_during_a_big_download_starts_no_further_request() {
        let big: Vec<u8> = (0..5 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        let mut manifest = one_book_manifest();
        manifest["items"][0]["size"] = serde_json::json!(big.len());
        manifest["items"][0]["sha256"] = serde_json::json!(sha256_hex(&big));
        let pause = pause_path("pause-big");
        let served = big.clone();
        // Always 200: the first (ranged) request is answered whole, which
        // would send the daemon into the one-request fallback.
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => {
                fs::write(&pause, b"").unwrap();
                (200, served.clone())
            }
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("pause-big", &server.url, false);

        let report = fixture.run();

        assert!(report.halted);
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 1, "a request was started after PAUSE");
        assert!(!fixture.names().contains(&"Book.azw3".to_string()));
    }

    #[test]
    fn a_pause_during_the_cover_download_writes_no_cover() {
        let mut manifest = one_book_manifest();
        manifest["items"][0]["thumbnail"] =
            serde_json::json!({"url": "/api/v1/thumb", "filename": "thumb.jpg"});
        let pause = pause_path("pause-cover");
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/thumb") => {
                fs::write(&pause, b"").unwrap();
                (200, b"jpg".to_vec())
            }
            ("GET", "/api/v1/books/a/reading_state") => (404, br#"{"error":"none"}"#.to_vec()),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("pause-cover", &server.url, false);
        fs::create_dir_all(&fixture.config.thumbnail_dir).unwrap();
        current_book(&fixture, None, |_| {});

        let report = fixture.run();

        assert!(report.halted);
        assert_eq!(server.count("GET", "/api/v1/thumb"), 1);
        assert!(!fixture.config.thumbnail_dir.join("thumb.jpg").exists());
    }

    #[test]
    fn a_pause_during_a_reading_state_push_stops_the_next_book_and_the_clippings() {
        let pause = pause_path("pause-light");
        let mut manifest = two_item_manifest("One.azw3", "Two.azw3");
        manifest["clippings_url"] = serde_json::json!("/api/v1/clippings");
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("PUT", p) if p.contains("reading_state") => {
                fs::write(&pause, b"").unwrap();
                put_reply(200, request)
            }
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("pause-light", &server.url, false);
        fs::write(&fixture.config.clippings_path, b"highlight").unwrap();
        for (id, name) in [("a", "One.azw3"), ("b", "Two.azw3")] {
            let path = fixture.docs().join(name);
            fs::write(&path, BOOK_BYTES).unwrap();
            fs::create_dir_all(sdr::sdr_dir_for(&path)).unwrap();
            fs::write(sdr::sdr_dir_for(&path).join("position.mbp1"), b"p").unwrap();
            let mut state = State::load(&fixture.config.state_file);
            state.books.insert(
                id.into(),
                BookState { path, sha256: sha256_hex(BOOK_BYTES), ..Default::default() },
            );
            state.save(&fixture.config.state_file).unwrap();
        }

        let report = fixture.run();

        assert!(report.halted);
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 1);
        assert_eq!(server.count("PUT", "/api/v1/books/b/reading_state"), 0, "the next book was not started");
        assert_eq!(server.count("PUT", "/api/v1/clippings"), 0);
    }

    #[test]
    fn a_pause_during_the_server_state_fetch_leaves_the_sidecar_unchanged() {
        let pause = pause_path("pause-unpack");
        let probe = Fixture::new("pause-unpack-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"server-progress");
        let manifest = manifest_with_server_state(Some(1_900_000_900));
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/reading_state") => {
                fs::write(&pause, b"").unwrap();
                (200, bundle.clone())
            }
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("pause-unpack", &server.url, false);
        let book = current_book(&fixture, Some(1_900_000_100), |_| {});

        let report = fixture.run();

        assert!(report.halted);
        assert_eq!(sidecar_text(&book), "local-progress");
        assert!(backups(&fixture).is_empty());
        assert_eq!(report.applied_states, 0);
    }

    #[test]
    fn a_stop_after_the_delete_gives_no_removal_ack() {
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(removal_manifest("r", "Gone.azw3")),
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("stop-before-ack", &server.url, false);
        let gone = fixture.book("Gone.azw3");
        fixture.track("r", &gone);
        let watched = gone.clone();

        // The userstore "vanishes" right after the delete.
        let report = run_halting(&fixture, move || !watched.exists(), None).unwrap();

        assert_eq!(report.removed, 0);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0, "acked a delete nobody verified");
        assert!(fixture.state().books.contains_key("r"));
    }

    #[test]
    fn a_cover_of_another_size_survives_the_removal_of_its_book() {
        for (cover_len, survives) in [(7usize, true), (3, false)] {
            let server = removal_server(removal_manifest("r", "Gone.azw3"), ok_puts());
            let fixture = Fixture::new(&format!("cover-size-{cover_len}"), &server.url, false);
            fs::create_dir_all(&fixture.config.thumbnail_dir).unwrap();
            let cover = fixture.config.thumbnail_dir.join("c.jpg");
            fs::write(&cover, vec![0u8; cover_len]).unwrap(); // not ours when 7: we wrote 3 bytes
            let gone = fixture.book("Gone.azw3");
            fixture.track("r", &gone);
            let mut state = fixture.state();
            let book = state.books.get_mut("r").unwrap();
            book.thumbnail_filename = Some("c.jpg".into());
            book.thumbnail_size = 3;
            state.save(&fixture.config.state_file).unwrap();

            let report = fixture.run();

            assert_eq!(report.removed, 1, "{:?}", report.errors);
            assert_eq!(cover.exists(), survives, "cover of {cover_len} bytes");
        }
    }

    #[test]
    fn replacing_a_book_without_lipc_never_deletes_the_old_file_first() {
        let fixture = Fixture::new("place-over", "http://127.0.0.1:1", false);
        let destination = fixture.docs().join("Book.azw3");
        fs::write(&destination, b"old edition").unwrap();
        // No partial to rename: the placement fails. The old file must still
        // be there (a delete-then-rename would have lost it).
        let missing_part = fixture.docs().join(".Book.azw3.kindled-part");
        assert!(!fixture.config.lipc);
        assert!(place_part(&fixture.config, &missing_part, &destination).is_err());
        assert_eq!(fs::read(&destination).unwrap(), b"old edition");

        // And with a partial it is replaced in one step.
        fs::write(&missing_part, b"new edition").unwrap();
        place_part(&fixture.config, &missing_part, &destination).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"new edition");
        assert!(!missing_part.exists());
    }

    #[test]
    fn the_userstore_vanishing_mid_pass_is_a_quiet_halt_even_with_unsaved_state() {
        // Phase 1 pushes a sidecar (a watermark changes), then the userstore
        // "disappears" before the state is saved: the save fails, the guard
        // fires. That is a halt, not a failed pass.
        let gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&gone);
        let manifest = manifest_with_server_state(None);
        let state_dir_cell: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let cell = Arc::clone(&state_dir_cell);
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("PUT", p) if p.contains("reading_state") => {
                flag.store(true, Ordering::SeqCst);
                if let Some(dir) = cell.lock().unwrap().as_ref() {
                    fs::remove_dir_all(dir).ok();
                }
                put_reply(200, request)
            }
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let mut fixture = Fixture::new("guard-mid", &server.url, false);
        let state_dir = fixture.root.join("state-dir");
        fs::create_dir_all(&state_dir).unwrap();
        fixture.config.state_file = state_dir.join("state.json");
        fs::write(&fixture.config.config_path, "SERVER_URL=http://h:1\n").unwrap();
        current_book(&fixture, Some(1_900_000_100), |_| {});
        *state_dir_cell.lock().unwrap() = Some(state_dir);
        let tmp_dev = guard::device_of(&fixture.root).unwrap();
        // Some other device is `/` until the push, the test directory's own
        // after it, as when the mount drops.
        let seen = Arc::clone(&gone);
        let root_dev: Arc<dyn Fn() -> u64 + Send + Sync> =
            Arc::new(move || if seen.load(Ordering::SeqCst) { tmp_dev } else { u64::MAX });

        let report = run_halting(&fixture, || false, Some(root_dev)).expect("a guard halt is not an error");

        assert!(report.halted, "{report:?}");
        assert!(report.errors.is_empty(), "{:?}", report.errors);
    }

    // ---- Folio Home cache ----

    const COVER_BYTES: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 1, 2, 3, 4];

    fn home_manifest() -> serde_json::Value {
        let mut manifest = one_book_manifest();
        manifest["items"][0]["home"] = serde_json::json!({
            "progress_percent": 42.0,
            "last_read_at": 1_700_000_000,
            "cover": {
                "url": "/api/v1/books/a/home_cover",
                "sha256": sha256_hex(COVER_BYTES),
                "size": COVER_BYTES.len(),
            },
        });
        manifest
    }

    fn home_server(manifest: serde_json::Value) -> TestServer {
        TestServer::start(
            move |request| match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/v1/manifest") => json(manifest.clone()),
                ("GET", "/api/v1/books/a/file") => (200, BOOK_BYTES.to_vec()),
                ("GET", "/api/v1/books/a/home_cover") => (200, COVER_BYTES.to_vec()),
                ("GET", "/api/v1/books/a/reading_state") => (404, br#"{"error":"none"}"#.to_vec()),
                ("PUT", p) if p.contains("reading_state") => put_reply(200, request),
                _ => (200, br#"{"ok":true}"#.to_vec()),
            },
        )
    }

    fn tree_names(root: &Path) -> std::collections::BTreeSet<String> {
        tree(root).into_keys().collect()
    }

    #[test]
    fn home_on_adds_only_the_cache_files_to_an_ordinary_pass() {
        let server = home_server(home_manifest());
        let off = Fixture::new("home-off", &server.url, false);
        assert_eq!(off.run().downloaded, 1);
        let without = tree_names(&off.root);

        let mut on = Fixture::new("home-on", &server.url, false);
        on.config.home = true;
        assert_eq!(on.run().downloaded, 1);
        let with = tree_names(&on.root);

        let extra: Vec<&String> = with.difference(&without).collect();
        let sha = sha256_hex(COVER_BYTES);
        let expected = [
            "home".to_string(),
            "home/covers".to_string(),
            format!("home/covers/{sha}.jpg"),
            "home/library.json".to_string(),
        ];
        assert_eq!(extra, expected.iter().collect::<Vec<_>>());
        assert!(
            without.difference(&with).next().is_none(),
            "HOME=1 removed something"
        );
        assert_eq!(
            fs::read(on.root.join("home/covers").join(format!("{sha}.jpg"))).unwrap(),
            COVER_BYTES
        );
        let library: serde_json::Value =
            serde_json::from_slice(&fs::read(on.root.join("home/library.json")).unwrap()).unwrap();
        assert_eq!(library["books"]["a"]["cover"], sha.as_str());
        assert_eq!(library["books"]["a"]["title"], "T");

        // A second pass changes nothing and fetches nothing.
        let before = tree(&on.root);
        let covers = server.count("GET", "/api/v1/books/a/home_cover");
        on.run();
        assert_eq!(server.count("GET", "/api/v1/books/a/home_cover"), covers);
        assert_eq!(
            tree(&on.root)
                .into_iter()
                .filter(|(k, _)| k.starts_with("home"))
                .collect::<Vec<_>>(),
            before
                .into_iter()
                .filter(|(k, _)| k.starts_with("home"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn paused_frozen_and_halted_passes_create_no_home_cache() {
        // Local PAUSE.
        let server = home_server(home_manifest());
        let mut fixture = Fixture::new("home-local-pause", &server.url, false);
        fixture.config.home = true;
        fs::write(fixture.config.base_dir.join("PAUSE"), b"").unwrap();
        fixture.run();
        assert!(!fixture.root.join("home").exists());

        // Server pause.
        let mut manifest = home_manifest();
        manifest["paused"] = serde_json::json!(true);
        let server = home_server(manifest);
        let mut fixture = Fixture::new("home-server-pause", &server.url, false);
        fixture.config.home = true;
        assert!(fixture.run().paused);
        assert!(!fixture.root.join("home").exists());

        // Frozen (an unsupported manifest version).
        let mut manifest = home_manifest();
        manifest["version"] = serde_json::json!(5);
        let server = home_server(manifest);
        let mut fixture = Fixture::new("home-frozen", &server.url, false);
        fixture.config.home = true;
        assert!(fixture.run().frozen);
        assert!(!fixture.root.join("home").exists());

        // The userstore guard.
        let server = home_server(home_manifest());
        let mut fixture = Fixture::new("home-guard", &server.url, false);
        fixture.config.home = true;
        assert!(fixture.run_opts(None, true).skipped_guard);
        assert!(!fixture.root.join("home").exists());
    }

    #[test]
    fn the_status_report_features_carry_home() {
        let mut config = Config::defaults("http://h:1", Path::new("/x"), Path::new("/x/d"));
        assert_eq!(features(&config)["home"], false);
        assert_eq!(features(&config)["children"], false);
        config.home = true;
        assert_eq!(features(&config)["home"], true);
        // The website warns while a Kindle does not say this.
        assert_eq!(features(&config)["children"], true);
    }

    #[test]
    fn the_status_report_features_carry_catalog() {
        let mut config = Config::defaults("http://h:1", Path::new("/x"), Path::new("/x/d"));
        assert_eq!(features(&config)["catalog"], false);
        config.catalog = true;
        assert_eq!(features(&config)["catalog"], true);
    }

    #[test]
    fn the_download_hash_is_nonzero_and_depends_on_the_id() {
        assert_ne!(id_hash(""), 0);
        assert_ne!(id_hash("a"), id_hash("b"));
        assert_eq!(id_hash("e7b5786676cad3a14fd9"), id_hash("e7b5786676cad3a14fd9"));
    }

    #[test]
    fn the_download_mark_is_set_for_a_download_and_cleared_right_after_it() {
        let id = "dl-mark-test";
        let mut manifest = one_book_manifest();
        manifest["items"] = serde_json::json!([second_item(id, "Mark.azw3", BOOK_BYTES)]);
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/dl-mark-test/file") => (200, BOOK_BYTES.to_vec()),
            ("GET", p) if p.contains("reading_state") => (404, br#"{"error":"none"}"#.to_vec()),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = Fixture::new("dl-mark", &server.url, false);
        let seen = Arc::new(Mutex::new(Vec::<u64>::new()));
        let probe = Arc::clone(&seen);
        // The stop hook is asked before the request (the mark is set), and
        // once more at the safe point right after the download (cleared).
        let report = run_with_hook(&fixture, move || {
            probe.lock().unwrap().push(DL_ID_HASH.load(AtomicOrdering::SeqCst));
            false
        });
        assert_eq!(report.downloaded, 1, "{report:?}");
        let seen = seen.lock().unwrap();
        let mark = id_hash(id);
        let last = seen
            .iter()
            .rposition(|value| *value == mark)
            .unwrap_or_else(|| panic!("the mark was never set: {seen:?}"));
        assert_eq!(seen.get(last + 1), Some(&0), "not cleared right after: {seen:?}");
    }

    // ---- reader positions ----

    #[test]
    fn the_status_report_features_carry_positions() {
        let mut config = Config::defaults("http://h:1", Path::new("/x"), Path::new("/x/d"));
        assert_eq!(features(&config)["positions"], false);
        config.positions = true;
        assert_eq!(features(&config)["positions"], true);
    }

    #[test]
    fn the_status_report_says_whether_full_screen_is_switched_on() {
        let mut config = Config::defaults("http://h:1", Path::new("/x"), Path::new("/x/d"));
        assert_eq!(features(&config)["fullscreen"], false);
        config.fullscreen = true;
        assert_eq!(features(&config)["fullscreen"], true);
    }

    /// Writes the slot of book `id`.
    fn slot(fixture: &Fixture, id: &str, json: &str) {
        let dir = positions::book_dir(&fixture.config, id).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(positions::SLOT_FILE), json).unwrap();
    }

    fn slot_text(fixture: &Fixture, id: &str) -> String {
        fs::read_to_string(positions::slot_file(&fixture.config, id).unwrap()).unwrap()
    }

    /// A sidecar put aside for `reader` of book `id`: `position.mbp1 = text`,
    /// its mtime pinned to `mtime`.
    fn put_aside(fixture: &Fixture, id: &str, reader: &str, text: &str, mtime: u64) -> PathBuf {
        let dir = positions::stash_dir(&fixture.config, id, reader).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("position.mbp1"), text).unwrap();
        set_dir_mtimes(&dir, mtime);
        dir
    }

    /// The reading-state uploads the server got, in order: the reader named
    /// in `X-Reader-Id` and the position inside the bundle.
    fn uploads(fixture: &Fixture, server: &TestServer) -> Vec<(Option<String>, String)> {
        let requests = server.requests.lock().unwrap().clone();
        let scratch = fixture.root.join("uploaded.sdr");
        requests
            .iter()
            .filter(|r| r.method == "PUT" && r.path.contains("reading_state"))
            .map(|request| {
                let _ = fs::remove_dir_all(&scratch);
                sdr::unpack(&request.body, &scratch).unwrap();
                let text = fs::read_to_string(scratch.join("position.mbp1")).unwrap();
                let _ = fs::remove_dir_all(&scratch);
                (request.reader.clone(), text)
            })
            .collect()
    }

    fn named(reader: &str, text: &str) -> (Option<String>, String) {
        (Some(reader.to_string()), text.to_string())
    }

    /// The readers the bundle of book `a` was asked for, in order.
    fn fetches(server: &TestServer) -> Vec<Option<String>> {
        let requests = server.requests.lock().unwrap();
        requests
            .iter()
            .filter(|r| r.method == "GET" && r.path.ends_with("/reading_state"))
            .map(|r| r.reader.clone())
            .collect()
    }

    /// Like `rs_server`, with the reader of each request in view: the bundle
    /// a GET gets and the status a PUT gets both depend on who is named.
    fn readers_server(
        manifest: serde_json::Value,
        bundle_for: impl Fn(Option<&str>) -> Option<Vec<u8>> + Send + 'static,
        put_status_for: impl Fn(Option<&str>) -> u16 + Send + 'static,
    ) -> TestServer {
        TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", p) if p.ends_with("/file") => (200, BOOK_BYTES.to_vec()),
            ("GET", p) if p.ends_with("/reading_state") => {
                match bundle_for(request.reader.as_deref()) {
                    Some(bytes) => (200, bytes),
                    None => (404, br#"{"error":"no reading state"}"#.to_vec()),
                }
            }
            ("PUT", p) if p.contains("reading_state") => {
                match put_status_for(request.reader.as_deref()) {
                    422 => (422, br#"{"error":"unknown reader"}"#.to_vec()),
                    status => put_reply(status, request),
                }
            }
            _ => (200, br#"{"ok":true}"#.to_vec()),
        })
    }

    fn accepting(manifest: serde_json::Value) -> TestServer {
        readers_server(manifest, |_| None, |_| 200)
    }

    #[test]
    fn a_book_with_a_holder_is_pushed_under_the_holders_name_and_one_without_is_pushed_as_before() {
        let local = 1_900_000_100u64;
        let server = accepting(manifest_with_server_state(None));
        let fixture = Fixture::new("pos-holder", &server.url, false);
        // The switch is off: a book that has a holder is the holder's all the same.
        assert!(!fixture.config.positions);
        current_book(&fixture, Some(local), |_| {});
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"2"}"#);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(uploads(&fixture, &server), [named("2", "local-progress")]);
        let book = fixture.state().books["a"].clone();
        assert_eq!((book.live_reader.as_deref(), book.pushed_sdr_mtime), (Some("2"), local));
        assert!(book.slots.is_empty());
        fixture.run();
        assert_eq!(uploads(&fixture, &server).len(), 1, "pushed once");

        // No slot: no name, nothing under positions, and a state file
        // without the members 0.6.1 does not know.
        let server = accepting(manifest_with_server_state(None));
        let fixture = Fixture::new("pos-no-holder", &server.url, false);
        current_book(&fixture, Some(local), |_| {});
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(uploads(&fixture, &server), [(None, "local-progress".to_string())]);
        assert!(!positions::root(&fixture.config).exists());
        let state = fs::read_to_string(&fixture.config.state_file).unwrap();
        assert!(!state.contains("live_reader") && !state.contains("slots"), "{state}");
    }

    #[test]
    fn a_sidecar_put_aside_with_unpushed_changes_is_pushed_under_its_readers_name_exactly_once() {
        let (live, aside) = (1_900_000_300u64, 1_900_000_200u64);
        let server = accepting(manifest_with_server_state(None));
        let fixture = Fixture::new("pos-aside", &server.url, false);
        // Serena holds the book and her sidecar is on the server already;
        // Nicola's was put aside with a page the server has not seen.
        current_book(&fixture, Some(live), |book| {
            book.live_reader = Some("2".into());
            book.pushed_sdr_mtime = live;
            book.slots.insert("1".into(), Marks { pushed_sdr_mtime: 1_900_000_100, ..Marks::default() });
        });
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Book"}}"#);
        let nicolas = put_aside(&fixture, "a", "1", "nicola-progress", aside);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.pushed_states, 1);
        assert_eq!(uploads(&fixture, &server), [named("1", "nicola-progress")]);
        let book = fixture.state().books["a"].clone();
        assert_eq!(book.slots["1"].pushed_sdr_mtime, aside);
        assert_eq!((book.live_reader.as_deref(), book.pushed_sdr_mtime), (Some("2"), live));
        // The directory put aside is only read.
        assert_eq!(fs::read_to_string(nicolas.join("position.mbp1")).unwrap(), "nicola-progress");
        assert_eq!(sdr::latest_mtime(&nicolas), Some(aside));

        // Exactly once.
        fixture.run();
        fixture.run();
        assert_eq!(uploads(&fixture, &server).len(), 1);
    }

    #[test]
    fn two_swaps_between_two_passes_move_the_marks_with_their_sidecars() {
        let (nicola, serena, elmer) = (1_900_000_100u64, 1_900_000_200u64, 1_900_000_300u64);
        let server = accepting(manifest_with_server_state(None));
        let fixture = Fixture::new("pos-two-swaps", &server.url, false);
        // At the last pass Nicola held the book and his sidecar was pushed.
        // Since then Serena opened it and read, then Elmer did.
        current_book(&fixture, Some(elmer), |book| {
            book.live_reader = Some("1".into());
            book.pushed_sdr_mtime = nicola;
        });
        fs::write(fixture.docs().join("Book.sdr").join("position.mbp1"), b"elmer-progress").unwrap();
        set_dir_mtimes(&fixture.docs().join("Book.sdr"), elmer);
        slot(&fixture, "a", r#"{"version":1,"holder":"3","first":"1","stems":{"1":"Book","2":"Book"}}"#);
        put_aside(&fixture, "a", "1", "nicola-progress", nicola);
        put_aside(&fixture, "a", "2", "serena-progress", serena);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        // Nicola's went up before the swaps and is not sent again; the two
        // the server has not seen go up, each under its reader's name.
        assert_eq!(
            uploads(&fixture, &server),
            [named("3", "elmer-progress"), named("2", "serena-progress")]
        );
        let book = fixture.state().books["a"].clone();
        assert_eq!((book.live_reader.as_deref(), book.pushed_sdr_mtime), (Some("3"), elmer));
        assert_eq!(book.slots["1"].pushed_sdr_mtime, nicola);
        assert_eq!(book.slots["2"].pushed_sdr_mtime, serena);

        fixture.run();
        assert_eq!(uploads(&fixture, &server).len(), 2);
    }

    #[test]
    fn a_swap_between_the_plan_and_the_packing_sends_nothing_under_the_wrong_name() {
        let local = 1_900_000_100u64;
        let server = accepting(manifest_with_server_state(None));
        let fixture = Fixture::new("pos-moved", &server.url, false);
        let book = current_book(&fixture, Some(local), |_| {});
        let live = sdr::sdr_dir_for(&book);
        let client = Client::new(&fixture.config);
        let options = fixture.options();
        let halt = Halt::new(&fixture.config, &options);
        let push = |dir: &Path, whose| {
            push_sidecar(&fixture.config, &client, &halt, "a", dir, local, whose, "").unwrap()
        };

        // The push was planned while Nicola held the book (or while nobody
        // did); by the time it is packed Serena has opened it.
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Book"}}"#);
        assert!(matches!(push(&live, Whose::Live(Some("1"))), PushOutcome::Moved));
        assert!(matches!(push(&live, Whose::Live(None)), PushOutcome::Moved));
        // Planned as Serena's sidecar put aside; it is the live one again.
        let serenas = positions::stash_dir(&fixture.config, "a", "2").unwrap();
        assert!(matches!(push(&serenas, Whose::Aside("2")), PushOutcome::Moved));
        // A swap that is not finished is nobody's to pack.
        slot(&fixture, "a", r#"{"version":1,"holder":"2","swap":{"from":"2","to":"1"}}"#);
        assert!(matches!(push(&live, Whose::Live(Some("2"))), PushOutcome::Moved));
        assert!(uploads(&fixture, &server).is_empty());

        // The holder the push was planned for still holds it: it goes up.
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"1"}"#);
        assert!(matches!(push(&live, Whose::Live(Some("2"))), PushOutcome::Pushed));
        assert_eq!(uploads(&fixture, &server), [named("2", "local-progress")]);
    }

    #[test]
    fn a_reader_the_server_does_not_know_is_refused_for_good_until_the_sidecar_changes() {
        let (live, aside) = (1_900_000_300u64, 1_900_000_200u64);
        let server = readers_server(
            manifest_with_server_state(None),
            |_| None,
            |reader| if reader == Some("9") { 422 } else { 200 },
        );
        let fixture = Fixture::new("pos-422", &server.url, false);
        current_book(&fixture, Some(live), |book| book.live_reader = Some("2".into()));
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"2","stems":{"9":"Book"}}"#);
        let gone = put_aside(&fixture, "a", "9", "a-deleted-readers-progress", aside);

        let report = fixture.run();
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(report.errors[0].contains("422"), "{:?}", report.errors);
        // The holder's own push is not held up by it.
        assert_eq!(report.pushed_states, 1);
        let book = fixture.state().books["a"].clone();
        assert_eq!(book.pushed_sdr_mtime, live);
        assert_eq!(book.slots["9"].rejected_sdr_mtime, aside);
        assert_eq!(book.slots["9"].pushed_sdr_mtime, 0);

        // Not asked again, and the sidecar stays where it is.
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(server.count("PUT", ""), 2);
        assert!(gone.join("position.mbp1").exists());
    }

    /// The manifest of the one book with these states per reader (and
    /// `unnamed` as the owner's `reading_state`).
    fn manifest_with_states(unnamed: Option<u64>, states: &[(&str, u64, &[u8])]) -> serde_json::Value {
        let mut manifest = manifest_with_server_state(unnamed);
        let mut by_reader = serde_json::Map::new();
        for (reader, mtime, bundle) in states {
            by_reader.insert(
                (*reader).to_string(),
                serde_json::json!({"mtime": mtime, "sha256": sha256_hex(bundle), "size": bundle.len(), "device_id": 7}),
            );
        }
        manifest["items"][0]["reading_states"] = serde_json::Value::Object(by_reader);
        manifest
    }

    #[test]
    fn the_holders_own_state_is_what_is_applied_and_it_is_fetched_under_their_name() {
        let (local, serenas, owners) = (1_900_000_100u64, 1_900_000_500u64, 1_900_000_900u64);
        let probe = Fixture::new("pos-apply-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"serena-on-her-other-kindle");
        let served = bundle.clone();
        // The owner's state is newer still, and it is not what Serena gets.
        let server = readers_server(
            manifest_with_states(Some(owners), &[("2", serenas, &bundle)]),
            move |reader| (reader == Some("2")).then(|| served.clone()),
            |_| 200,
        );
        let fixture = Fixture::new("pos-apply", &server.url, false);
        let book = current_book(&fixture, Some(local), |book| {
            book.live_reader = Some("2".into());
            book.pushed_sdr_mtime = local;
        });
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Book"}}"#);
        let nicolas = put_aside(&fixture, "a", "1", "nicola-progress", 1_900_000_050);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(fetches(&server), [Some("2".to_string())]);
        assert_eq!(sidecar_text(&book), "serena-on-her-other-kindle");
        assert_eq!(fixture.state().books["a"].applied_sdr_mtime, serenas);
        assert_eq!(report.applied_states, 1);
        // Nicola's, put aside, is pushed and never written to.
        assert_eq!(uploads(&fixture, &server), [named("1", "nicola-progress")]);
        assert_eq!(fs::read_to_string(nicolas.join("position.mbp1")).unwrap(), "nicola-progress");

        // Settled: no second fetch, nothing bounces back.
        let report = fixture.run();
        assert!(report.errors.is_empty());
        assert_eq!(fetches(&server).len(), 1);
        assert_eq!(uploads(&fixture, &server).len(), 1);
    }

    #[test]
    fn a_holder_without_a_state_of_their_own_gets_nothing_applied_and_a_sidecar_put_aside_never_does() {
        let (local, nicolas_server, owners) = (1_900_000_100u64, 1_900_000_800u64, 1_900_000_900u64);
        let probe = Fixture::new("pos-no-apply-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"nicola-on-his-other-kindle");
        let served = bundle.clone();
        // The server has newer state for Nicola (the owner), under his name
        // and as the unnamed one; Serena, who holds the book, has none.
        let server = readers_server(
            manifest_with_states(Some(owners), &[("1", nicolas_server, &bundle)]),
            move |_| Some(served.clone()),
            |_| 200,
        );
        let fixture = Fixture::new("pos-no-apply", &server.url, false);
        let book = current_book(&fixture, Some(local), |book| {
            book.live_reader = Some("2".into());
            book.pushed_sdr_mtime = local;
            book.slots.insert("1".into(), Marks { pushed_sdr_mtime: 1_900_000_050, ..Marks::default() });
        });
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Book"}}"#);
        let nicolas = put_aside(&fixture, "a", "1", "nicola-progress", 1_900_000_050);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(fetches(&server).is_empty(), "{:?}", fetches(&server));
        assert_eq!(report.applied_states, 0);
        assert_eq!(sidecar_text(&book), "local-progress");
        assert_eq!(fs::read_to_string(nicolas.join("position.mbp1")).unwrap(), "nicola-progress");
        assert_eq!(sdr::latest_mtime(&nicolas), Some(1_900_000_050));
        assert!(backups(&fixture).is_empty());
    }

    #[test]
    fn an_unfinished_swap_is_settled_before_the_pass_pushes_anything() {
        let local = 1_900_000_100u64;
        let server = accepting(manifest_with_server_state(None));
        let fixture = Fixture::new("pos-unfinished", &server.url, false);
        let book = current_book(&fixture, Some(local), |book| book.pushed_sdr_mtime = 1_900_000_050);
        // Serena was opening Nicola's book when the daemon died: his sidecar
        // is aside already, the slot still names him.
        let live = sdr::sdr_dir_for(&book);
        slot(
            &fixture,
            "a",
            r#"{"version":1,"holder":"1","first":"1","stems":{"1":"Book"},"swap":{"from":"1","to":"2"}}"#,
        );
        let aside = positions::stash_dir(&fixture.config, "a", "1").unwrap();
        fs::rename(&live, &aside).unwrap();

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(slot_text(&fixture, "a"), r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Book"}}"#);
        // His page reaches the server under his name, not as the holder's.
        assert_eq!(uploads(&fixture, &server), [named("1", "local-progress")]);
        let book = fixture.state().books["a"].clone();
        assert_eq!(book.live_reader.as_deref(), Some("2"));
        assert_eq!((book.pushed_sdr_mtime, book.slots["1"].pushed_sdr_mtime), (0, local));
        assert!(!live.exists());
    }

    #[test]
    fn a_pass_leaves_an_unfinished_swap_as_it_is_while_a_book_is_open_in_the_reader() {
        let local = 1_900_000_100u64;
        let server = accepting(manifest_with_server_state(None));
        let fixture = Fixture::new("pos-unfinished-open", &server.url, false);
        let book = current_book(&fixture, Some(local), |book| book.pushed_sdr_mtime = 1_900_000_050);
        // Serena was opening Nicola's book when the daemon died: his sidecar
        // is aside already, the slot still names him.
        let unfinished =
            r#"{"version":1,"holder":"1","first":"1","stems":{"1":"Book"},"swap":{"from":"1","to":"2"}}"#;
        slot(&fixture, "a", unfinished);
        let aside = positions::stash_dir(&fixture.config, "a", "1").unwrap();
        fs::rename(sdr::sdr_dir_for(&book), &aside).unwrap();
        let pass = |front: Option<&'static str>| {
            let options = PassOptions {
                foreground: Some(Arc::new(move || front.map(str::to_string))),
                ..fixture.options()
            };
            run_pass(&fixture.config, &options).unwrap()
        };

        // The reader is in front (a book opened from the Kindle's own
        // library): nothing is moved and nothing of this book is pushed,
        // and that is no error.
        let report = pass(Some(lipc::APP_READER));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(slot_text(&fixture, "a"), unfinished);
        assert_eq!(server.count("PUT", ""), 0);
        // appmgrd does not say: it waits as well, and the pass says so.
        let report = pass(None);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(report.errors[0].contains("appmgrd"), "{:?}", report.errors);
        assert_eq!(slot_text(&fixture, "a"), unfinished);
        assert_eq!(server.count("PUT", ""), 0);

        // Back on Folio Home: the swap is finished and his page goes up.
        let report = pass(Some(lipc::APP_BROWSER));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(positions::current(&fixture.config, "a").unwrap().holder.as_deref(), Some("2"));
        assert_eq!(uploads(&fixture, &server), [named("1", "local-progress")]);
    }

    #[test]
    fn a_slot_this_kindled_cannot_read_leaves_the_books_reading_state_alone() {
        let (local, server_mtime) = (1_900_000_100u64, 1_900_000_900u64);
        let probe = Fixture::new("pos-unreadable-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"server-progress");
        let server = readers_server(
            manifest_with_server_state(Some(server_mtime)),
            move |_| Some(bundle.clone()),
            |_| 200,
        );
        let fixture = Fixture::new("pos-unreadable", &server.url, false);
        let book = current_book(&fixture, Some(local), |_| {});
        let later = r#"{"version":2,"holder":"2","something":"a later kindled wrote"}"#;
        slot(&fixture, "a", later);

        let report = fixture.run();
        // Whose the live sidecar is cannot be told: it is neither pushed
        // (under whose name?) nor replaced, and the pass says so.
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(report.errors[0].contains("cannot be read"), "{:?}", report.errors);
        assert_eq!(server.count("PUT", ""), 0);
        assert!(fetches(&server).is_empty());
        assert_eq!(sidecar_text(&book), "local-progress");
        assert_eq!(slot_text(&fixture, "a"), later);
    }

    /// A book the server asks to remove, held by Serena, with Nicola's
    /// sidecar put aside. Returns that directory.
    fn removal_with_a_sidecar_put_aside(fixture: &Fixture) -> PathBuf {
        let book = fixture.book("Book.azw3");
        fixture.track("a", &book);
        slot(fixture, "a", r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Book"}}"#);
        put_aside(fixture, "a", "1", "nicola-progress", 1_900_000_100)
    }

    #[test]
    fn a_removal_pushes_every_sidecar_put_aside_first_and_takes_the_books_directory_with_it() {
        let server = accepting(removal_manifest("a", "Book.azw3"));
        let fixture = Fixture::new("pos-removal", &server.url, false);
        removal_with_a_sidecar_put_aside(&fixture);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.removed, 1);
        // Both went up, each under its reader's name, before the ack.
        assert_eq!(uploads(&fixture, &server), [named("2", "progress"), named("1", "nicola-progress")]);
        let requests = server.requests.lock().unwrap().clone();
        let last_put = requests.iter().rposition(|r| r.method == "PUT").unwrap();
        let ack = requests.iter().position(|r| r.path == "/api/v1/removals/1/ack").unwrap();
        assert!(last_put < ack);
        // The book, its sidecar and everything put aside for it are gone.
        assert!(fixture.names().is_empty());
        assert!(!positions::book_dir(&fixture.config, "a").unwrap().exists());
        assert!(!fixture.state().books.contains_key("a"));
    }

    #[test]
    fn a_removal_keeps_everything_when_the_final_push_of_a_sidecar_put_aside_fails() {
        let nicola_refused = Arc::new(AtomicU16::new(403));
        let status = Arc::clone(&nicola_refused);
        let server = readers_server(
            removal_manifest("a", "Book.azw3"),
            |_| None,
            move |reader| if reader == Some("1") { status.load(Ordering::SeqCst) } else { 200 },
        );
        let fixture = Fixture::new("pos-removal-fails", &server.url, false);
        let nicolas = removal_with_a_sidecar_put_aside(&fixture);
        let slot_before = slot_text(&fixture, "a");

        let report = fixture.run();
        assert_eq!(report.removed, 0);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        // The live sidecar went up, and still nothing was deleted: not the
        // book, not its sidecar, not the one put aside, not the slot.
        assert_eq!(fixture.names(), vec!["Book.azw3", "Book.sdr"]);
        assert_eq!(fs::read_to_string(nicolas.join("position.mbp1")).unwrap(), "nicola-progress");
        assert_eq!(slot_text(&fixture, "a"), slot_before);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
        assert!(fixture.state().books.contains_key("a"));

        // Next pass the server takes it: the removal completes, and the
        // live sidecar, which had reached the server, is not sent again.
        nicola_refused.store(200, Ordering::SeqCst);
        assert_eq!(fixture.run().removed, 1);
        assert!(fixture.names().is_empty());
        assert!(!positions::book_dir(&fixture.config, "a").unwrap().exists());
        let sent: Vec<Option<String>> = uploads(&fixture, &server).into_iter().map(|(reader, _)| reader).collect();
        assert_eq!(sent.iter().filter(|reader| reader.as_deref() == Some("2")).count(), 1);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 1);
    }

    #[test]
    fn a_removal_is_not_held_up_by_a_sidecar_put_aside_for_a_reader_the_server_no_longer_knows() {
        // Nicola was deleted in Folio: the server answers his sidecar with
        // its own 422 "unknown reader", and always will.
        let server = readers_server(
            removal_manifest("a", "Book.azw3"),
            |_| None,
            |reader| if reader == Some("1") { 422 } else { 200 },
        );
        let fixture = Fixture::new("pos-removal-unknown", &server.url, false);
        removal_with_a_sidecar_put_aside(&fixture);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.removed, 1);
        // Both were offered; the holder's was taken, and the book went with
        // everything put aside for it.
        let offered: Vec<Option<String>> =
            uploads(&fixture, &server).into_iter().map(|(reader, _)| reader).collect();
        assert_eq!(offered, [Some("2".to_string()), Some("1".to_string())]);
        assert!(fixture.names().is_empty());
        assert!(!positions::book_dir(&fixture.config, "a").unwrap().exists());
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 1);
        assert!(!fixture.state().books.contains_key("a"));
    }

    #[test]
    fn a_422_that_is_not_the_servers_unknown_reader_still_keeps_everything_at_a_removal() {
        let manifest = removal_manifest("a", "Book.azw3");
        // The same status with another reason: a bundle the server cannot read.
        let server = TestServer::start(move |request| {
            match (request.method.as_str(), request.path.as_str(), request.reader.as_deref()) {
                ("GET", "/api/v1/manifest", _) => json(manifest.clone()),
                ("PUT", _, Some("1")) => (422, br#"{"error":"invalid bundle"}"#.to_vec()),
                ("PUT", _, _) => put_reply(200, request),
                _ => (200, br#"{"ok":true}"#.to_vec()),
            }
        });
        let fixture = Fixture::new("pos-removal-422", &server.url, false);
        let nicolas = removal_with_a_sidecar_put_aside(&fixture);

        let report = fixture.run();
        assert_eq!(report.removed, 0);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert_eq!(fixture.names(), vec!["Book.azw3", "Book.sdr"]);
        assert_eq!(fs::read_to_string(nicolas.join("position.mbp1")).unwrap(), "nicola-progress");
        assert!(positions::slot_file(&fixture.config, "a").unwrap().exists());
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
        assert!(fixture.state().books.contains_key("a"));
    }

    #[test]
    fn a_new_file_stem_discards_the_live_sidecar_only_and_leaves_the_ones_put_aside() {
        let server = rename_server("New.mobi", Arc::new(AtomicU16::new(200)));
        let fixture = Fixture::new("pos-rename", &server.url, false);
        let old = fixture.book("Old.azw3");
        fixture.track("a", &old);
        let slot_before = r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Old"}}"#;
        slot(&fixture, "a", slot_before);
        let nicolas = put_aside(&fixture, "a", "1", "nicola-progress", 1_900_000_100);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.downloaded, 1);
        // Nicola's, put aside, is pushed as on any pass; the holder's went
        // up under her name before it went away with the old file.
        assert_eq!(uploads(&fixture, &server), [named("1", "nicola-progress"), named("2", "progress")]);
        assert_eq!(fixture.names(), vec!["New.mobi"]);
        // What is put aside waits under its old stem for Nicola to open the
        // book; the swap renames its files then.
        assert_eq!(fs::read_to_string(nicolas.join("position.mbp1")).unwrap(), "nicola-progress");
        assert_eq!(slot_text(&fixture, "a"), slot_before);
        let book = fixture.state().books["a"].clone();
        assert_eq!(book.live_reader.as_deref(), Some("2"));
        assert_eq!(book.slots["1"].pushed_sdr_mtime, 1_900_000_100);
    }

    #[test]
    fn a_re_adopted_book_takes_its_reader_positions_to_its_new_id() {
        let server = book_server(manifest_for_b());
        let fixture = Fixture::new("pos-readopt", &server.url, false);
        current_book(&fixture, Some(1_900_000_300), |book| {
            book.orphan = true;
            book.live_reader = Some("2".into());
            book.pushed_sdr_mtime = 1_900_000_300;
            book.slots.insert("1".into(), Marks { pushed_sdr_mtime: 1_900_000_100, ..Marks::default() });
        });
        let slot_before = r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Book"}}"#;
        slot(&fixture, "a", slot_before);
        put_aside(&fixture, "a", "1", "nicola-progress", 1_900_000_100);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.adopted, 1);
        // The directory moved with the state entry.
        assert!(!positions::book_dir(&fixture.config, "a").unwrap().exists());
        assert_eq!(slot_text(&fixture, "b"), slot_before);
        let nicolas = positions::stash_dir(&fixture.config, "b", "1").unwrap();
        assert_eq!(fs::read_to_string(nicolas.join("position.mbp1")).unwrap(), "nicola-progress");
        // The server knows nothing of the new id: every reader's sidecar
        // goes up to it, under their own name.
        let requests = server.requests.lock().unwrap().clone();
        let puts: Vec<&Request> = requests.iter().filter(|r| r.method == "PUT").collect();
        assert!(puts.iter().all(|r| r.path == "/api/v1/books/b/reading_state"), "{puts:?}");
        assert_eq!(uploads(&fixture, &server), [named("2", "local-progress"), named("1", "nicola-progress")]);
        let book = fixture.state().books["b"].clone();
        assert_eq!(book.live_reader.as_deref(), Some("2"));
        assert_eq!((book.pushed_sdr_mtime, book.slots["1"].pushed_sdr_mtime), (1_900_000_300, 1_900_000_100));
    }

    /// The one-book manifest with two readers, the book owned by `owner`,
    /// and a second, shared book `s` that is on the device already.
    fn manifest_with_an_owned_and_a_shared_book(owner: &str) -> serde_json::Value {
        let mut manifest = manifest_with_server_state(None);
        manifest["readers"] = serde_json::json!([
            {"id": "1", "name": "Nicola"}, {"id": "2", "name": "Serena"}
        ]);
        manifest["items"][0]["home"] = serde_json::json!({"reader": owner});
        manifest["items"].as_array_mut().unwrap().push(second_item("s", "Shared.azw3", BOOK_BYTES));
        manifest
    }

    /// The device for it: both books tracked and current, each with a
    /// sidecar, reader positions switched on as `positions` says.
    fn owned_and_shared(tag: &str, url: &str, positions: bool) -> Fixture {
        let mut fixture = Fixture::new(tag, url, false);
        (fixture.config.positions, fixture.config.home, fixture.config.lipc) = (positions, true, true);
        current_book(&fixture, Some(1_900_000_100), |_| {});
        let shared = fixture.book("Shared.azw3");
        fs::write(&shared, BOOK_BYTES).unwrap();
        set_dir_mtimes(&sdr::sdr_dir_for(&shared), 1_900_000_200);
        let mut state = fixture.state();
        state.books.insert(
            "s".into(),
            BookState { path: shared, sha256: sha256_hex(BOOK_BYTES), ..Default::default() },
        );
        state.save(&fixture.config.state_file).unwrap();
        fixture
    }

    #[test]
    fn with_reader_positions_in_force_a_pass_names_the_owner_of_an_owned_book_as_its_holder() {
        let server = accepting(manifest_with_an_owned_and_a_shared_book("2"));
        let mut fixture = owned_and_shared("pos-name-owner", &server.url, true);
        let sidecars = |fixture: &Fixture| {
            let book = fixture.docs().join("Book.sdr");
            let shared = fixture.docs().join("Shared.sdr");
            (sdr::latest_mtime(&book), sdr::latest_mtime(&shared), fixture.names())
        };
        let before = sidecars(&fixture);

        // The dry-run says so and writes nothing.
        let dry = crate::plan::plan_lines(&fixture.config, None).unwrap().join("\n");
        assert!(dry.contains("reader 2 (the owner) is named holder of the live sidecar"), "{dry}");
        assert!(dry.contains("sidecar: push local reading state of reader 2 (mtime 1900000100)"), "{dry}");
        assert!(dry.contains("sidecar: push local reading state (mtime 1900000200)"), "{dry}");
        assert!(!positions::root(&fixture.config).exists());

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        // Only the slot was written: nothing moved, and the shared book,
        // which is nobody's until somebody opens it, got none.
        assert_eq!(slot_text(&fixture, "a"), r#"{"version":1,"holder":"2","first":"2"}"#);
        assert!(!positions::book_dir(&fixture.config, "s").unwrap().exists());
        assert_eq!(sidecars(&fixture), before);
        // Her sidecar goes up under her name, the shared one without any.
        let mut sent = uploads(&fixture, &server);
        sent.sort();
        assert_eq!(sent, [(None, "progress".to_string()), named("2", "local-progress")]);
        let state = fixture.state();
        assert_eq!(state.books["a"].live_reader.as_deref(), Some("2"));
        assert_eq!(state.books["s"].live_reader, None);

        // The book is given to Nicola ("Make it mine"): the bookmark that
        // was there stays Serena's.
        let server = accepting(manifest_with_an_owned_and_a_shared_book("1"));
        fixture.config.server_url = server.url.clone();
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(slot_text(&fixture, "a"), r#"{"version":1,"holder":"2","first":"2"}"#);
        assert_eq!(fixture.state().books["a"].live_reader.as_deref(), Some("2"));
        assert!(uploads(&fixture, &server).is_empty());
    }

    #[test]
    fn with_reader_positions_off_or_not_in_force_a_pass_writes_nothing_under_positions() {
        // Switched off, with two readers.
        let server = accepting(manifest_with_an_owned_and_a_shared_book("2"));
        let fixture = owned_and_shared("pos-name-off", &server.url, false);
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!positions::root(&fixture.config).exists());
        let mut sent = uploads(&fixture, &server);
        sent.sort();
        assert_eq!(sent, [(None, "local-progress".to_string()), (None, "progress".to_string())]);
        let state = fs::read_to_string(&fixture.config.state_file).unwrap();
        assert!(!state.contains("live_reader") && !state.contains("slots"), "{state}");

        // Switched on, but one reader is no reader profiles at all; and
        // with two, not without LIPC (Folio Home could not open a book).
        for (tag, readers, lipc) in [("pos-name-one", 1, true), ("pos-name-nolipc", 2, false)] {
            let mut manifest = manifest_with_an_owned_and_a_shared_book("1");
            manifest["readers"].as_array_mut().unwrap().truncate(readers);
            let server = accepting(manifest);
            let mut fixture = owned_and_shared(tag, &server.url, true);
            fixture.config.lipc = lipc;
            let report = fixture.run();
            assert!(report.errors.is_empty(), "{tag}: {:?}", report.errors);
            assert!(!positions::root(&fixture.config).exists(), "{tag}");
            assert!(uploads(&fixture, &server).iter().all(|(reader, _)| reader.is_none()), "{tag}");
        }
    }

    #[test]
    fn the_reader_positions_of_an_orphan_are_left_exactly_as_they_are() {
        // The manifest lists neither the book nor a removal of it.
        let mut manifest = one_book_manifest();
        manifest["items"] = serde_json::json!([]);
        let server = accepting(manifest);
        let fixture = Fixture::new("pos-orphan", &server.url, false);
        current_book(&fixture, Some(1_900_000_300), |book| book.orphan = true);
        let slot_before = r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Book"}}"#;
        slot(&fixture, "a", slot_before);
        let nicolas = put_aside(&fixture, "a", "1", "nicola-progress", 1_900_000_100);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.orphans.len(), 1);
        assert_eq!(server.count("PUT", ""), 0);
        assert_eq!(slot_text(&fixture, "a"), slot_before);
        assert_eq!(sdr::latest_mtime(&nicolas), Some(1_900_000_100));
        assert_eq!(fixture.names(), vec!["Book.azw3", "Book.sdr"]);
    }

    // ---- reader positions: a replacement under a new file name ----

    use crate::positions::{Held, Refusal, SwapOptions};
    use std::sync::OnceLock;

    const RENAMED_BYTES: &[u8] = b"new-book-bytes";

    /// Book `a`, on the device as `Old.azw3`, is `New.mobi` on the server
    /// now. Each upload is answered by who it names. `download` runs when
    /// the new file is asked for, while the old one and its sidecar are
    /// still on the device, and says how that request ends.
    fn renaming_server(
        put_status_for: impl Fn(Option<&str>) -> u16 + Send + 'static,
        download: impl Fn() -> u16 + Send + 'static,
    ) -> TestServer {
        let manifest = renamed_manifest();
        TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", "/api/v1/books/a/file") => match download() {
                200 => (200, RENAMED_BYTES.to_vec()),
                status => (status, Vec::new()),
            },
            ("PUT", p) if p.contains("reading_state") => {
                match put_status_for(request.reader.as_deref()) {
                    422 => (422, br#"{"error":"unknown reader"}"#.to_vec()),
                    status => put_reply(status, request),
                }
            }
            _ => (200, br#"{"ok":true}"#.to_vec()),
        })
    }

    /// The manifest `renaming_server` serves.
    fn renamed_manifest() -> serde_json::Value {
        serde_json::json!({
            "version": 4,
            "items": [{
                "id": "a", "title": "T", "format": "mobi", "filename": "New.mobi",
                "size": RENAMED_BYTES.len(), "sha256": sha256_hex(RENAMED_BYTES),
                "url": "/api/v1/books/a/file",
            }],
            "status_url": STATUS_URL,
        })
    }

    /// `Old.azw3` as book `a`, held by Serena (reader 2) with her sidecar
    /// beside it, and Nicola's (reader 1) put aside with a page the server
    /// has not seen. Returns the book and Nicola's directory.
    fn old_book_held_by_serena(fixture: &Fixture) -> (PathBuf, PathBuf) {
        let old = fixture.book("Old.azw3");
        fixture.track("a", &old);
        set_dir_mtimes(&sdr::sdr_dir_for(&old), 1_900_000_300);
        slot(fixture, "a", r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Old"}}"#);
        let nicolas = put_aside(fixture, "a", "1", "nicola-progress", 1_900_000_100);
        (old, nicolas)
    }

    /// What a swap of Folio Home works with in these tests: the browser in
    /// front, the pass's own sidecar lock, and no pass replacing the book.
    /// (The mark of a replacement is one per process, and the passes of
    /// other tests replace their own book `a` side by side with this one.)
    fn home_options(lock_paths: &[PathBuf]) -> SwapOptions {
        SwapOptions {
            lock_paths: sdr_locks(lock_paths),
            foreground: browser_in_front(),
            replacing: Some(Arc::new(|| false)),
            ..SwapOptions::real()
        }
    }

    /// Folio Home opening book `a` for `reader`: the real swap.
    fn open_from_home(
        config: &Config,
        lock_paths: &[PathBuf],
        book: &Path,
        reader: &str,
        owner: Option<&str>,
    ) -> Result<Held, Refusal> {
        positions::hold(config, &home_options(lock_paths), &|| false, "a", book, reader, owner)
    }

    #[test]
    fn a_book_being_replaced_under_a_new_file_name_is_not_opened_from_folio_home_meanwhile() {
        let device: Arc<OnceLock<(Config, Vec<PathBuf>, PathBuf)>> = Arc::new(OnceLock::new());
        let taps = Arc::new(Mutex::new(Vec::new()));
        let (seen, tapped) = (Arc::clone(&device), Arc::clone(&taps));
        // While the new file comes down, Nicola taps the book on Folio Home.
        // That swap reads the mark of the pass itself, which runs in this
        // process as the daemon's does.
        let server = renaming_server(
            |_| 200,
            move || {
                let (config, locks, old) = seen.get().unwrap();
                let options = SwapOptions { replacing: None, ..home_options(locks) };
                let tap = positions::hold(config, &options, &|| false, "a", old, "1", Some("1"));
                tapped.lock().unwrap().push(tap);
                200
            },
        );
        let fixture = Fixture::new("pos-replace-open", &server.url, false);
        let (old, nicolas) = old_book_held_by_serena(&fixture);
        let slot_before = slot_text(&fixture, "a");
        device.set((fixture.config.clone(), fixture.lock_paths.clone(), old)).unwrap();

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.downloaded, 1);
        // The tap was refused with "still being saved": nothing was swapped
        // under the pass.
        let taps = taps.lock().unwrap().clone();
        assert!(!taps.is_empty());
        assert!(taps.iter().all(|tap| *tap == Err(Refusal::Saving)), "{taps:?}");
        // So the replacement ended as it does without a tap: Serena's
        // sidecar reached the server and went with the old file, Nicola's
        // waits where it was.
        assert_eq!(fixture.names(), vec!["New.mobi"]);
        assert_eq!(slot_text(&fixture, "a"), slot_before);
        assert_eq!(fs::read_to_string(nicolas.join("position.mbp1")).unwrap(), "nicola-progress");
        let mut sent = uploads(&fixture, &server);
        sent.sort();
        assert_eq!(sent, [named("1", "nicola-progress"), named("2", "progress")]);
        assert_eq!(fixture.state().books["a"].live_reader.as_deref(), Some("2"));

        // Once the replacement is done the same tap swaps.
        let new = fixture.docs().join("New.mobi");
        assert_eq!(
            open_from_home(&fixture.config, &fixture.lock_paths, &new, "1", Some("1")),
            Ok(Held::Swapped)
        );
        assert_eq!(
            fs::read_to_string(fixture.docs().join("New.sdr").join("position.mbp1")).unwrap(),
            "nicola-progress"
        );
    }

    #[test]
    fn a_book_opened_between_the_plan_of_its_replacement_and_the_replacement_waits_as_in_use() {
        let server = renaming_server(|_| 200, || 200);
        let mut fixture = Fixture::new("pos-replace-opened", &server.url, false);
        fixture.config.book_in_use_secs = 300;
        let (old, _) = old_book_held_by_serena(&fixture);
        age_slot(&fixture, 1_000);
        let manifest = manifest_of(renamed_manifest());
        let item = &manifest.items[0];
        let destination = fixture.docs().join("New.mobi");
        let mut state = fixture.state();
        // The pass has decided to replace the book: nothing says it is open.
        assert_eq!(
            download_plan(&fixture.config, state.books.get("a"), item, &destination),
            DownloadPlan::Download { replaces: false }
        );
        // Then Nicola opens it from Folio Home, before the pass has marked
        // the book as being replaced.
        assert_eq!(
            open_from_home(&fixture.config, &fixture.lock_paths, &old, "1", Some("1")),
            Ok(Held::Swapped)
        );

        let client = Client::new(&fixture.config);
        let options = fixture.options();
        let halt = Halt::new(&fixture.config, &options);
        let mut report = SyncReport::default();
        let known = state.books.get("a").cloned();
        let replaced = download_item(
            &fixture.config, &client, &halt, &mut state, item, &[], &destination, known, &mut report,
        );
        // The book he is reading is left as it is: no download, nothing
        // deleted, and the pass says why without an error.
        assert!(matches!(replaced, Err(ApiError::Interrupted)), "{replaced:?}");
        assert!(report.skipped.contains(&("a".to_string(), Skip::BookInUse)), "{:?}", report.skipped);
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0);
        assert_eq!(fixture.names(), vec!["Old.azw3", "Old.sdr"]);
        assert_eq!(sidecar_text(&old), "nicola-progress");

        // Once the book is no longer in use it is replaced, and the sidecar
        // that goes with the old file is his, pushed under his name.
        age_slot(&fixture, 1_000);
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.downloaded, 1);
        assert_eq!(fixture.names(), vec!["New.mobi"]);
        let mut sent = uploads(&fixture, &server);
        sent.sort();
        assert_eq!(sent, [named("1", "nicola-progress"), named("2", "progress")]);
    }

    #[test]
    fn a_holder_who_changed_while_a_book_was_replaced_finds_their_sidecar_under_the_new_file_name() {
        let device: Arc<OnceLock<(Config, PathBuf)>> = Arc::new(OnceLock::new());
        let seen = Arc::clone(&device);
        // While the new file comes down the book changes hands behind this
        // pass's back, as a Folio Home in another kindled process would do
        // it (the daemon's own is refused): Serena's sidecar goes aside,
        // Nicola's comes back beside the old file, the slot names him.
        let server = renaming_server(
            |_| 200,
            move || {
                let (config, old) = seen.get().unwrap();
                let live = sdr::sdr_dir_for(old);
                let nicolas = positions::stash_dir(config, "a", "1").unwrap();
                if nicolas.exists() {
                    fs::rename(&live, positions::stash_dir(config, "a", "2").unwrap()).unwrap();
                    fs::rename(&nicolas, &live).unwrap();
                    fs::write(
                        positions::slot_file(config, "a").unwrap(),
                        r#"{"version":1,"holder":"1","first":"1","stems":{"2":"Old"}}"#,
                    )
                    .unwrap();
                }
                200
            },
        );
        let fixture = Fixture::new("pos-replace-swapped", &server.url, false);
        let (old, nicolas) = old_book_held_by_serena(&fixture);
        // A file of his sidecar that is named after the book, as the
        // reader's own are.
        fs::write(nicolas.join("Old.azw3f"), b"nicola-krds").unwrap();
        set_dir_mtimes(&nicolas, 1_900_000_100);
        device.set((fixture.config.clone(), old)).unwrap();

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.downloaded, 1);
        // Nicola holds the book: his sidecar is beside the new file under
        // the new name, whole, and nothing is left under the old one.
        assert_eq!(fixture.names(), vec!["New.mobi", "New.sdr"]);
        let live = fixture.docs().join("New.sdr");
        assert_eq!(fs::read_to_string(live.join("position.mbp1")).unwrap(), "nicola-progress");
        assert_eq!(fs::read(live.join("New.azw3f")).unwrap(), b"nicola-krds");
        assert!(!live.join("Old.azw3f").exists());
        assert_eq!(sdr::latest_mtime(&live), Some(1_900_000_100));
        // Serena's is put aside, whole.
        let serenas = positions::stash_dir(&fixture.config, "a", "2").unwrap();
        assert_eq!(fs::read_to_string(serenas.join("position.mbp1")).unwrap(), "progress");
        assert_eq!(
            slot_text(&fixture, "a"),
            r#"{"version":1,"holder":"1","first":"1","stems":{"2":"Old"}}"#
        );
        // Each reader's page reached the server once, under their own name.
        let mut sent = uploads(&fixture, &server);
        sent.sort();
        assert_eq!(sent, [named("1", "nicola-progress"), named("2", "progress")]);

        // The next pass finds the book as any other Nicola holds.
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(uploads(&fixture, &server).len(), 2);
        let book = fixture.state().books["a"].clone();
        assert_eq!(book.path, fixture.docs().join("New.mobi"));
        assert_eq!(book.live_reader.as_deref(), Some("1"));
        assert_eq!(fixture.names(), vec!["New.mobi", "New.sdr"]);
    }

    #[test]
    fn a_replacement_under_a_new_file_name_is_not_held_up_by_readers_the_server_no_longer_knows() {
        // Serena, who holds the book, was deleted in Folio, and so was
        // reader 9, whose sidecar is put aside: the server answers both
        // with its own 422 "unknown reader", and always will.
        let server = renaming_server(
            |reader| if matches!(reader, Some("2" | "9")) { 422 } else { 200 },
            || 200,
        );
        let fixture = Fixture::new("pos-replace-unknown", &server.url, false);
        let old = fixture.book("Old.azw3");
        fixture.track("a", &old);
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"2","stems":{"9":"Old"}}"#);
        let gone = put_aside(&fixture, "a", "9", "a-deleted-readers-progress", 1_900_000_100);

        let report = fixture.run();
        assert_eq!(report.downloaded, 1, "{:?}", report.errors);
        assert_eq!(fixture.names(), vec!["New.mobi"]);
        assert_eq!(fixture.state().books["a"].path, fixture.docs().join("New.mobi"));
        // The sidecar put aside is not discarded by a new file name: it
        // stays, refused until it changes, as on any pass.
        assert!(gone.join("position.mbp1").exists());
        assert!(report.errors.iter().all(|error| error.contains("422")), "{:?}", report.errors);
        let offered = server.count("PUT", "");
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(server.count("PUT", ""), offered, "neither is offered again");
    }

    #[test]
    fn a_sidecar_put_aside_is_pushed_although_the_replacement_of_its_book_keeps_failing() {
        // The new file cannot be had.
        let server = renaming_server(|_| 200, || 403);
        let fixture = Fixture::new("pos-replace-fails", &server.url, false);
        let (old, _) = old_book_held_by_serena(&fixture);

        let report = fixture.run();
        assert_eq!(report.downloaded, 0);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(old.exists() && sdr::sdr_dir_for(&old).exists());
        // Nicola's page, put aside, went up all the same, and Serena's live
        // one as before every replacement.
        let mut sent = uploads(&fixture, &server);
        sent.sort();
        assert_eq!(sent, [named("1", "nicola-progress"), named("2", "progress")]);
        assert_eq!(fixture.state().books["a"].slots["1"].pushed_sdr_mtime, 1_900_000_100);

        // And neither is sent again while the download keeps failing.
        fixture.run();
        assert_eq!(uploads(&fixture, &server).len(), 2);
    }

    // ---- reader positions: a book just opened from Folio Home is in use ----

    /// Makes the slot of book `a` look written `secs` ago.
    fn age_slot(fixture: &Fixture, secs: u64) {
        let file = positions::slot_file(&fixture.config, "a").unwrap();
        filetime_set(&file, unix_now() as u64 - secs).unwrap();
    }

    #[test]
    fn the_state_of_a_reader_is_not_applied_onto_the_book_folio_home_just_opened_for_them() {
        let now = unix_now() as u64;
        let (nicolas, serenas, elsewhere) = (now - 30_000, now - 20_000, now - 10_000);
        let probe = Fixture::new("pos-opened-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"nicola-on-his-other-kindle");
        let served = bundle.clone();
        // Nicola read on another Kindle since his sidecar was put aside here.
        let server = readers_server(
            manifest_with_states(None, &[("1", elsewhere, &bundle)]),
            move |reader| (reader == Some("1")).then(|| served.clone()),
            |_| 200,
        );
        let mut fixture = Fixture::new("pos-opened", &server.url, false);
        fixture.config.book_in_use_secs = 300;
        let book = current_book(&fixture, Some(serenas), |book| {
            book.live_reader = Some("2".into());
            book.pushed_sdr_mtime = serenas;
            book.slots.insert("1".into(), Marks { pushed_sdr_mtime: nicolas, ..Marks::default() });
        });
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Book"}}"#);
        put_aside(&fixture, "a", "1", "nicola-progress", nicolas);

        // He opens it from Folio Home: his sidecar is back beside the book,
        // old as it was put aside, and the reader is loading it. The pass
        // the swap wakes must not write the newer state under the reader.
        assert_eq!(
            open_from_home(&fixture.config, &fixture.lock_paths, &book, "1", Some("1")),
            Ok(Held::Swapped)
        );
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(fetches(&server).is_empty(), "{:?}", fetches(&server));
        assert!(report.skipped.contains(&("a".to_string(), Skip::BookInUse)), "{:?}", report.skipped);
        assert_eq!(sidecar_text(&book), "nicola-progress");
        assert!(backups(&fixture).is_empty());

        // Opened long enough ago (and not written since): it is applied.
        age_slot(&fixture, 1_000);
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(fetches(&server), [Some("1".to_string())]);
        assert_eq!(sidecar_text(&book), "nicola-on-his-other-kindle");
    }

    #[test]
    fn a_book_folio_home_just_opened_is_neither_replaced_nor_removed_yet() {
        let read = unix_now() as u64 - 20_000;
        // Replacement: a new edition of Nicola's book, which Serena opens
        // for the first time (his sidecar goes aside, she has none yet).
        let server = rs_server(one_book_manifest(), None, ok_puts());
        let mut fixture = Fixture::new("pos-opened-replace", &server.url, false);
        fixture.config.book_in_use_secs = 300;
        let book = current_book(&fixture, Some(read), |book| book.sha256 = "old".into());
        assert_eq!(
            open_from_home(&fixture.config, &fixture.lock_paths, &book, "2", Some("1")),
            Ok(Held::Swapped)
        );
        let report = fixture.run();
        assert_eq!(report.downloaded, 0);
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 0);
        assert!(report.skipped.contains(&("a".to_string(), Skip::BookInUse)), "{:?}", report.skipped);
        assert_eq!(fs::read(&book).unwrap(), b"previous edition");
        age_slot(&fixture, 1_000);
        assert_eq!(fixture.run().downloaded, 1);

        // Removal: Nicola opens his own book, the first naming of a holder.
        let server = removal_server(removal_manifest("a", "Book.azw3"), ok_puts());
        let mut fixture = Fixture::new("pos-opened-remove", &server.url, false);
        fixture.config.book_in_use_secs = 300;
        let book = current_book(&fixture, Some(read), |_| {});
        assert_eq!(
            open_from_home(&fixture.config, &fixture.lock_paths, &book, "1", Some("1")),
            Ok(Held::Named)
        );
        let report = fixture.run();
        assert_eq!(report.removed, 0);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(book.exists());
        assert!(report.skipped.contains(&("a".to_string(), Skip::BookInUse)), "{:?}", report.skipped);
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 0);
        // His reading state still goes up meanwhile, under his name.
        assert_eq!(uploads(&fixture, &server), [named("1", "local-progress")]);
        age_slot(&fixture, 1_000);
        assert_eq!(fixture.run().removed, 1);
        assert!(!book.exists());
    }

    #[test]
    fn the_slot_a_pass_writes_for_a_books_owner_does_not_make_the_book_look_in_use() {
        let elsewhere = 1_900_000_900u64;
        let probe = Fixture::new("pos-named-bundle", "http://127.0.0.1:1", false);
        let bundle = bundle_with(&probe, b"serena-on-her-other-kindle");
        let served = bundle.clone();
        let mut manifest = manifest_with_an_owned_and_a_shared_book("2");
        manifest["items"][0]["reading_states"] = serde_json::json!({"2": {
            "mtime": elsewhere, "sha256": sha256_hex(&bundle), "size": bundle.len(), "device_id": 7
        }});
        let server = readers_server(
            manifest,
            move |reader| (reader == Some("2")).then(|| served.clone()),
            |_| 200,
        );
        let mut fixture = owned_and_shared("pos-named-not-in-use", &server.url, true);
        fixture.config.book_in_use_secs = 300;

        // The pass names Serena holder of her book and, having opened
        // nothing, applies her newer state in the same pass.
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(slot_text(&fixture, "a"), r#"{"version":1,"holder":"2","first":"2"}"#);
        assert!(!report.skipped.contains(&("a".to_string(), Skip::BookInUse)), "{:?}", report.skipped);
        assert_eq!(report.applied_states, 1);
        assert_eq!(sidecar_text(&fixture.docs().join("Book.azw3")), "serena-on-her-other-kindle");
    }

    // ---- reader positions: readers the server no longer knows, and a rollback ----

    #[test]
    fn a_removal_is_not_held_up_by_a_holder_the_server_no_longer_knows() {
        // Serena, who holds the book, was deleted in Folio.
        let server = readers_server(
            removal_manifest("a", "Book.azw3"),
            |_| None,
            |reader| if reader == Some("2") { 422 } else { 200 },
        );
        let fixture = Fixture::new("pos-removal-unknown-holder", &server.url, false);
        removal_with_a_sidecar_put_aside(&fixture);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.removed, 1);
        // Both were offered once; Nicola's was taken, and the book went
        // with everything kept for it.
        let offered: Vec<Option<String>> =
            uploads(&fixture, &server).into_iter().map(|(reader, _)| reader).collect();
        assert_eq!(offered, [Some("2".to_string()), Some("1".to_string())]);
        assert!(fixture.names().is_empty());
        assert!(!positions::book_dir(&fixture.config, "a").unwrap().exists());
        assert_eq!(server.count("POST", "/api/v1/removals/1/ack"), 1);
    }

    #[test]
    fn back_from_a_rollback_to_0_6_1_every_sidecar_goes_up_once_more_under_its_readers_name() {
        let (live, aside) = (1_900_000_300u64, 1_900_000_200u64);
        let server = accepting(manifest_with_server_state(None));
        let fixture = Fixture::new("pos-rollback", &server.url, false);
        // What 0.6.1 leaves in state.json: the four marks of the sidecar
        // beside the book, which it pushed without a name while Serena held
        // the book, and nothing of `live_reader` or `slots`.
        current_book(&fixture, Some(live), |book| book.pushed_sdr_mtime = live);
        let state = fs::read_to_string(&fixture.config.state_file).unwrap();
        assert!(!state.contains("live_reader") && !state.contains("slots"), "{state}");
        // What it never looked at: the slot, and Nicola's sidecar put aside
        // with a page that may or may not have reached the server.
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Book"}}"#);
        put_aside(&fixture, "a", "1", "nicola-progress", aside);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        // Whose the marks were cannot be told any more: both go up again,
        // each under its reader's name.
        let mut sent = uploads(&fixture, &server);
        sent.sort();
        assert_eq!(sent, [named("1", "nicola-progress"), named("2", "local-progress")]);
        let book = fixture.state().books["a"].clone();
        assert_eq!((book.live_reader.as_deref(), book.pushed_sdr_mtime), (Some("2"), live));
        assert_eq!(book.slots["1"].pushed_sdr_mtime, aside);

        // Once.
        fixture.run();
        assert_eq!(uploads(&fixture, &server).len(), 2);
    }

    #[test]
    fn swaps_racing_the_packing_of_uploads_never_put_a_readers_bytes_under_another_name() {
        use std::sync::atomic::AtomicBool;
        // Both sidecars carry the same mtime: only the look at the holder
        // under the sidecar lock can tell whose bytes a bundle holds.
        let mtime = 1_900_000_100u64;
        let server = accepting(manifest_with_server_state(None));
        let fixture = Fixture::new("pos-race", &server.url, false);
        let book = current_book(&fixture, Some(mtime), |_| {});
        let live = sdr::sdr_dir_for(&book);
        fs::write(live.join("position.mbp1"), b"reader-1").unwrap();
        set_dir_mtimes(&live, mtime);
        slot(&fixture, "a", r#"{"version":1,"holder":"1","first":"1","stems":{"2":"Book"}}"#);
        put_aside(&fixture, "a", "2", "reader-2", mtime);

        let stop = AtomicBool::new(false);
        let swaps = thread::scope(|scope| {
            // Folio Home: the two readers open the book in turn, as fast as
            // the swap goes.
            let home = scope.spawn(|| {
                let mut swaps = 0u32;
                let mut reader = "2";
                while !stop.load(Ordering::SeqCst) {
                    let opened =
                        open_from_home(&fixture.config, &fixture.lock_paths, &book, reader, Some("1"));
                    assert_eq!(opened, Ok(Held::Swapped));
                    swaps += 1;
                    reader = if reader == "1" { "2" } else { "1" };
                }
                swaps
            });
            // The pass: plan from who holds what, then pack and upload.
            let client = Client::new(&fixture.config);
            let options = fixture.options();
            let halt = Halt::new(&fixture.config, &options);
            for _ in 0..150 {
                let Some(seen) = positions::current(&fixture.config, "a") else {
                    continue;
                };
                let whose = Whose::Live(seen.holder.as_deref());
                push_sidecar(&fixture.config, &client, &halt, "a", &live, mtime, whose, "").unwrap();
                for (reader, _) in &seen.aside {
                    let dir = positions::stash_dir(&fixture.config, "a", reader).unwrap();
                    let whose = Whose::Aside(reader);
                    push_sidecar(&fixture.config, &client, &halt, "a", &dir, mtime, whose, "").unwrap();
                }
            }
            stop.store(true, Ordering::SeqCst);
            home.join().unwrap()
        });

        let sent = uploads(&fixture, &server);
        assert!(swaps > 1 && !sent.is_empty(), "{swaps} swaps, {} uploads", sent.len());
        for (reader, text) in sent {
            assert_eq!(Some(text), reader.map(|reader| format!("reader-{reader}")));
        }
    }

    // ---- a book delivered again gets its page back (RESUME=1) ----

    #[test]
    fn the_status_report_says_whether_resume_is_switched_on() {
        let mut config = Config::defaults("http://h:1", Path::new("/x"), Path::new("/x/d"));
        assert_eq!(features(&config)["resume"], false);
        config.resume = true;
        assert_eq!(features(&config)["resume"], true);
    }

    const LEFT: u64 = 1_790_000_000;

    /// The bundle of a sidecar named after `stem`, left on `page`, with
    /// `whose` highlights in it.
    fn page_bundle(tag: &str, stem: &str, page: u64, whose: &str) -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!("kindled-bundle-{tag}-{whose}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{stem}.azw3f")), crate::krds::samples::left_on(page, LEFT as i64)).unwrap();
        fs::write(dir.join(format!("{stem}.azw3r")), format!("{whose}'s highlights")).unwrap();
        let bundle = sdr::pack(&dir, sdr::MAX_BUNDLE_BYTES).unwrap().unwrap();
        fs::remove_dir_all(&dir).unwrap();
        bundle
    }

    fn summary(bundle: &[u8], mtime: u64) -> serde_json::Value {
        serde_json::json!({ "mtime": mtime, "sha256": sha256_hex(bundle) })
    }

    /// Book `a` on its way to a Kindle of Nicola (1) and Serena (2): it is
    /// `owner`'s, and both have read it.
    fn again(owner: Option<&str>, nicolas: &[u8], serenas: &[u8]) -> serde_json::Value {
        let mut manifest = one_book_manifest();
        manifest["readers"] = serde_json::json!([
            {"id": "1", "name": "Nicola"}, {"id": "2", "name": "Serena"}
        ]);
        let item = &mut manifest["items"][0];
        item["home"] = serde_json::json!({ "reader": owner });
        item["reading_state"] = summary(nicolas, LEFT);
        item["reading_states"] = serde_json::json!({
            "1": summary(nicolas, LEFT), "2": summary(serenas, LEFT + 60)
        });
        manifest
    }

    /// Only what restoring needs is on: `SDR_APPLY` stays off.
    fn restoring(tag: &str, url: &str, positions: bool) -> Fixture {
        let mut fixture = Fixture::new(tag, url, false);
        fixture.config.sdr_apply = false;
        fixture.config.resume = true;
        fixture.config.positions = positions;
        fixture.config.home = positions;
        fixture.config.lipc = positions;
        fixture
    }

    /// The page and the highlights in a sidecar whose files are named after
    /// `Book`.
    fn page_in(dir: &Path) -> (Option<u64>, String) {
        let page = fs::read(dir.join("Book.azw3f")).ok();
        (
            page.and_then(|bytes| crate::krds::position(&bytes)),
            fs::read_to_string(dir.join("Book.azw3r")).unwrap_or_default(),
        )
    }

    #[test]
    fn a_book_delivered_again_has_its_page_and_highlights_before_it_can_be_opened() {
        let nicolas = page_bundle("both", "Book", 31_000, "Nicola");
        // The book was called something else when she read it.
        let serenas = page_bundle("both", "Wharf -- old", 12_000, "Serena");
        let manifest = again(Some("1"), &nicolas, &serenas);
        let silent = Arc::new(AtomicU16::new(500));
        let status = Arc::clone(&silent);
        let server = TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("GET", p) if p.ends_with("/file") => (200, BOOK_BYTES.to_vec()),
            ("GET", p) if p.ends_with("/reading_state") => match request.reader.as_deref() {
                Some("1") => (200, nicolas.clone()),
                Some("2") => (status.load(Ordering::SeqCst), serenas.clone()),
                _ => (404, br#"{"error":"no reading state"}"#.to_vec()),
            },
            ("PUT", _) => put_reply(200, request),
            _ => (200, br#"{"ok":true}"#.to_vec()),
        });
        let fixture = restoring("again", &server.url, true);

        // The server fails before everything is back: the book is not placed.
        let report = fixture.run();
        assert_eq!((report.downloaded, report.errors.len()), (0, 1), "{:?}", report.errors);
        assert!(!fixture.docs().join("Book.azw3").exists());
        assert!(fixture.names().contains(&".Book.azw3.kindled-part".to_string()));

        // The next pass goes on from there.
        silent.store(200, Ordering::SeqCst);
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.downloaded, 1);
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 1, "not downloaded twice");
        let live = fixture.docs().join("Book.sdr");
        let aside = positions::stash_dir(&fixture.config, "a", "2").unwrap();
        assert_eq!(page_in(&live), (Some(31_000), "Nicola's highlights".into()));
        assert_eq!(page_in(&aside), (Some(12_000), "Serena's highlights".into()));
        assert_eq!(
            slot_text(&fixture, "a"),
            r#"{"version":1,"holder":"1","first":"1","stems":{"2":"Book"}}"#
        );
        assert_eq!(positions::opened_at(&fixture.config, "a"), Some(0), "nobody opened it");
        // Made beside the book, so the userstore renames it back there.
        assert!(!sdr::birthplace::marked(&aside));
        assert_eq!(fixture.names(), ["Book.azw3", "Book.sdr"]);

        // They carry the server's date: nothing is sent back, now or later.
        assert_eq!(sdr::latest_mtime(&live), Some(LEFT));
        assert_eq!(sdr::latest_mtime(&aside), Some(LEFT + 60));
        fixture.run();
        assert_eq!(server.count("PUT", "/api/v1/books/a/reading_state"), 0);
        // Serena opens it and is on her page.
        let book = fixture.docs().join("Book.azw3");
        let options = home_options(&fixture.lock_paths);
        let held = positions::hold(&fixture.config, &options, &|| false, "a", &book, "2", Some("1"));
        assert_eq!(held, Ok(Held::Swapped));
        assert_eq!(page_in(&live), (Some(12_000), "Serena's highlights".into()));
        // And Nicola again, on his.
        let held = positions::hold(&fixture.config, &options, &|| false, "a", &book, "1", Some("1"));
        assert_eq!(held, Ok(Held::Swapped));
        assert_eq!(page_in(&live), (Some(31_000), "Nicola's highlights".into()));
        assert_eq!(page_in(&aside), (Some(12_000), "Serena's highlights".into()));
    }

    #[test]
    fn without_reader_positions_the_books_one_state_comes_back() {
        let nicolas = page_bundle("one", "Book", 31_000, "Nicola");
        let manifest = again(Some("1"), &nicolas, &nicolas);
        let server = readers_server(
            manifest,
            move |reader| reader.is_none().then(|| nicolas.clone()),
            |_| 200,
        );
        let fixture = restoring("again-one", &server.url, false);
        let report = fixture.run();
        assert!(report.errors.is_empty() && report.skipped.is_empty(), "{report:?}");
        assert_eq!(page_in(&fixture.docs().join("Book.sdr")).0, Some(31_000));
        assert_eq!(fetches(&server), [None]);
        assert!(!positions::root(&fixture.config).exists());
        assert_eq!(uploads_made(&server), 0);
    }

    fn uploads_made(server: &TestServer) -> usize {
        server.count("PUT", "/api/v1/books/a/reading_state")
    }

    #[test]
    fn a_bundle_that_is_damaged_or_no_sidecar_of_this_firmware_is_not_restored() {
        // Without the position file it is another firmware's sidecar.
        let foreign = {
            let dir = std::env::temp_dir().join(format!("kindled-foreign-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("Book.mbp1"), b"old").unwrap();
            let bundle = sdr::pack(&dir, sdr::MAX_BUNDLE_BYTES).unwrap().unwrap();
            fs::remove_dir_all(&dir).unwrap();
            bundle
        };
        for (case, sent) in [("no position file", foreign), ("not a bundle", b"junk".to_vec())] {
            let mut manifest = again(None, &sent, &sent);
            manifest["readers"] = serde_json::json!([]);
            let server = readers_server(manifest, move |_| Some(sent.clone()), |_| 200);
            let fixture = restoring("again-foreign", &server.url, false);
            let report = fixture.run();
            assert!(report.errors.is_empty(), "{case}: {:?}", report.errors);
            // The book is there without a sidecar, and nothing else is.
            assert_eq!((report.downloaded, report.applied_states), (1, 0), "{case}");
            assert_eq!(fixture.names(), ["Book.azw3"], "{case}");
        }
    }

    #[test]
    fn a_bundle_that_is_newer_than_the_manifest_waits_for_the_next_pass() {
        let announced = page_bundle("stale", "Book", 12_000, "Nicola");
        let newest = page_bundle("newest", "Book", 31_000, "Nicola");
        let mut manifest = again(None, &announced, &announced);
        manifest["readers"] = serde_json::json!([]);
        let server = readers_server(manifest, move |_| Some(newest.clone()), |_| 200);
        let fixture = restoring("again-newer", &server.url, false);
        let report = fixture.run();
        assert_eq!((report.downloaded, report.errors.len()), (0, 1), "{:?}", report.errors);
        assert_eq!(fixture.names(), [".Book.azw3.kindled-part"]);
    }

    #[test]
    fn a_disk_that_does_not_take_a_reading_state_holds_the_book_back_until_it_does() {
        // Root writes whatever the mode of a directory says.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let bundles = [page_bundle("disk", "Book", 31_000, "Nicola"), page_bundle("disk", "Book", 12_000, "Serena")];
        let manifest = again(Some("1"), &bundles[0], &bundles[1]);
        let server = readers_server(
            manifest,
            move |reader| Some(bundles[usize::from(reader == Some("2"))].clone()),
            |_| 200,
        );
        let mut fixture = restoring("again-disk", &server.url, true);
        slot(&fixture, "a", r#"{"version":1,"holder":"1","first":"1"}"#);
        let kept = positions::book_dir(&fixture.config, "a").unwrap();
        let mode = |mode| fs::set_permissions(&kept, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o555);
        let report = fixture.run();
        mode(0o755);
        assert_eq!((report.downloaded, report.errors.len()), (0, 1), "{:?}", report.errors);
        assert!(!fixture.docs().join("Book.azw3").exists(), "nobody opens it without her page");

        // No room: the same bundle is as good as ever.
        let sent = page_bundle("room", "Book", 12_000, "Serena");
        let reserve = std::mem::replace(&mut fixture.config.min_free_mb, u64::MAX / 2);
        let item = manifest_of(again(Some("1"), &sent, &sent)).items.remove(0);
        let wanted = Restore { reader: Some("2".into()), live: false, mtime: LEFT, sha256: None };
        let options = fixture.options();
        let halt = Halt::new(&fixture.config, &options);
        let book = fixture.docs().join("Book.azw3");
        let placed = place_restore(&fixture.config, &halt, &item, &book, &wanted, &sent);
        assert!(matches!(placed, Err(ApiError::Io(_))), "{placed:?}");
        fixture.config.min_free_mb = reserve;

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.downloaded, 1);
        let aside = positions::stash_dir(&fixture.config, "a", "2").unwrap();
        assert_eq!(page_in(&fixture.docs().join("Book.sdr")).0, Some(31_000));
        assert_eq!(page_in(&aside), (Some(12_000), "Serena's highlights".into()));
    }

    #[test]
    fn a_restored_sidecar_does_not_hide_what_the_reader_before_has_not_sent_yet() {
        let serenas = page_bundle("marks", "Book", 12_000, "Serena");
        let manifest = again(None, b"his older one", &serenas);
        let sent = serenas.clone();
        let server = readers_server(
            manifest,
            move |reader| (reader == Some("2")).then(|| sent.clone()),
            |_| 200,
        );
        let fixture = restoring("again-marks", &server.url, true);
        // Offline Nicola read, then Serena opened the book; then its file was
        // deleted on the Kindle. No pass has run since.
        let book = current_book(&fixture, None, |book| {
            book.live_reader = Some("1".into());
            book.pushed_sdr_mtime = LEFT - 500;
        });
        fs::remove_file(book).unwrap();
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Book"}}"#);
        // Hers on Folio is later than his here.
        put_aside(&fixture, "a", "1", "his unsent page", LEFT + 30);

        for _ in 0..2 {
            let report = fixture.run();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
        }
        assert_eq!(page_in(&fixture.docs().join("Book.sdr")).0, Some(12_000));
        assert_eq!(uploads(&fixture, &server), [named("1", "his unsent page")]);
        let book = fixture.state().books["a"].clone();
        assert_eq!((book.live_reader.as_deref(), book.applied_sdr_mtime), (Some("2"), LEFT + 60));
        assert_eq!(book.slots["1"].pushed_sdr_mtime, LEFT + 30);
    }

    #[test]
    fn the_indexers_empty_folder_keeps_no_reading_state_from_coming_back_and_is_never_sent() {
        let bundles = [page_bundle("folder", "Book", 31_000, "Nicola"), page_bundle("folder", "Book", 12_000, "Serena")];
        let manifest = again(Some("1"), &bundles[0], &bundles[1]);
        let server = readers_server(
            manifest,
            move |reader| Some(bundles[usize::from(reader == Some("2"))].clone()),
            |_| 200,
        );
        let fixture = restoring("again-folder", &server.url, true);
        let live = fixture.docs().join("Book.sdr");
        let aside = positions::stash_dir(&fixture.config, "a", "2").unwrap();
        slot(&fixture, "a", r#"{"version":1,"holder":"1","first":"1"}"#);
        for dir in [&live, &aside] {
            fs::create_dir_all(dir).unwrap();
        }
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!((report.downloaded, report.applied_states), (1, 2));
        assert_eq!(page_in(&live), (Some(31_000), "Nicola's highlights".into()));
        assert_eq!(page_in(&aside), (Some(12_000), "Serena's highlights".into()));
        assert_eq!(fixture.names(), ["Book.azw3", "Book.sdr"], "no backup of an empty folder");

        // A book nobody has opened, with the folders alone.
        for dir in [&live, &aside] {
            fs::remove_dir_all(dir).unwrap();
            fs::create_dir(dir).unwrap();
        }
        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(uploads_made(&server), 0);
    }

    #[test]
    fn a_book_that_never_left_is_not_restored_and_with_resume_off_nothing_is() {
        let bundle = page_bundle("off", "Book", 31_000, "Nicola");
        let sent = bundle.clone();
        let server = readers_server(again(Some("1"), &bundle, &bundle), move |_| Some(sent.clone()), |_| 200);
        let mut fixture = restoring("again-off", &server.url, true);
        fixture.config.resume = false;
        let report = fixture.run();
        assert_eq!(report.downloaded, 1);
        assert!(fetches(&server).is_empty());
        assert_eq!(fixture.names(), ["Book.azw3"]);
        // Switched on later, for a book that is there: its next open is its
        // first, as ever.
        fixture.config.resume = true;
        fixture.run();
        assert!(fetches(&server).is_empty());
    }

    #[test]
    fn restoring_takes_only_what_is_not_there_and_knows_whose_it_is() {
        let fixture = restoring("again-plan", "http://127.0.0.1:1", true);
        let destination = fixture.docs().join("Book.azw3");
        let plan = |owner: Option<&str>| -> Vec<(Option<String>, bool)> {
            let manifest = manifest_of(again(owner, b"n", b"s"));
            restore_plan(&fixture.config, &manifest.readers, &manifest.items[0], None, &destination)
                .into_iter()
                .map(|wanted| (wanted.reader, wanted.live))
                .collect()
        };
        let of = |reader: &str, live: bool| (Some(reader.to_string()), live);
        assert_eq!(plan(Some("1")), [of("1", true), of("2", false)]);
        assert_eq!(plan(Some("2")), [of("1", false), of("2", true)]);
        // A shared book: whoever read it last holds it, so the other finds
        // theirs too.
        assert_eq!(plan(None), [of("1", false), of("2", true)]);
        // Somebody held it when its file went away.
        slot(&fixture, "a", r#"{"version":1,"holder":"1"}"#);
        assert_eq!(plan(None), [of("1", true), of("2", false)]);
        let aside = put_aside(&fixture, "a", "2", "hers", LEFT);
        assert_eq!(plan(None), [of("1", true)]);
        fs::create_dir_all(fixture.docs().join("Book.sdr")).unwrap();
        fs::write(fixture.docs().join("Book.sdr/Book.azw3r"), b"highlights").unwrap();
        assert!(plan(None).is_empty());
        // A live sidecar of a shared book nobody holds: nobody knows whose.
        fs::remove_dir_all(&aside).unwrap();
        fs::remove_file(positions::slot_file(&fixture.config, "a").unwrap()).unwrap();
        assert!(plan(None).is_empty());
        // An unfinished swap is settled first.
        slot(&fixture, "a", r#"{"version":1,"holder":"1","swap":{"from":"1","to":"2"}}"#);
        assert!(plan(Some("1")).is_empty());
    }

    /// `Old.azw3` as book `a` with a sidecar the server has not seen yet, on a
    /// Kindle where it is to become `Book.mobi`. Returns the old book.
    fn old_book_on(fixture: &Fixture, page: u64, at: u64) -> PathBuf {
        let old = fixture.docs().join("Old.azw3");
        fs::write(&old, b"old").unwrap();
        let live = sdr::sdr_dir_for(&old);
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("Old.azw3f"), crate::krds::samples::left_on(page, at as i64)).unwrap();
        fs::write(live.join("Old.azw3r"), "her highlights").unwrap();
        set_dir_mtimes(&live, at);
        fixture.track("a", &old);
        old
    }

    /// The manifest that renames it. It was made before the pass, so the
    /// server's newest state is not the one this pass uploads.
    fn renaming(states: serde_json::Value) -> serde_json::Value {
        let older = page_bundle("renaming", "Old", 7_000, "her older");
        let mut manifest = again(None, &older, &older);
        manifest["items"][0]["filename"] = serde_json::json!("Book.mobi");
        manifest["items"][0]["reading_states"] = states;
        manifest
    }

    #[test]
    fn a_book_replaced_under_a_new_file_name_keeps_the_page_and_highlights_uploaded_just_now() {
        for (case, positions) in [("held", true), ("one-state", false)] {
            let older = page_bundle("renaming", "Old", 7_000, "her older");
            let states = serde_json::json!({ "2": summary(&older, LEFT) });
            let server = readers_server(renaming(states), move |_| Some(older.clone()), |_| 200);
            let fixture = restoring(&format!("rename-{case}"), &server.url, positions);
            let old = old_book_on(&fixture, 48_000, LEFT + 500);
            if positions {
                slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"2"}"#);
            }

            let report = fixture.run();
            assert!(report.errors.is_empty(), "{case}: {:?}", report.errors);
            assert_eq!((report.downloaded, uploads_made(&server)), (1, 1), "{case}");
            assert!(!old.exists() && !sdr::sdr_dir_for(&old).exists(), "{case}");
            assert_eq!(fixture.names(), ["Book.mobi", "Book.sdr"], "{case}");
            let new = fixture.docs().join("Book.sdr");
            assert_eq!(page_in(&new), (Some(48_000), "her highlights".into()), "{case}");
            // The server has it: it is not sent a second time.
            assert_eq!(sdr::latest_mtime(&new), Some(LEFT + 500), "{case}");
            assert_eq!(fixture.state().books["a"].pushed_sdr_mtime, LEFT + 500, "{case}");
            fixture.run();
            assert_eq!(uploads_made(&server), 1, "{case}");
        }
    }

    #[test]
    fn a_renamed_book_takes_its_sidecar_along_also_when_the_server_names_no_state_of_the_reader() {
        let server = accepting(renaming(serde_json::json!({})));
        let mut fixture = restoring("rename-first", &server.url, true);
        // Nothing is uploaded, so the old sidecar is not deleted either.
        fixture.config.sdr_push = false;
        old_book_on(&fixture, 48_000, LEFT + 500);
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"2"}"#);
        // What a pass that was cut short left under the new name.
        let new = fixture.docs().join("Book.sdr");
        fs::create_dir_all(&new).unwrap();
        fs::write(new.join("Book.azw3f"), crate::krds::samples::left_on(3_000, LEFT as i64)).unwrap();
        set_dir_mtimes(&new, LEFT);

        let report = fixture.run();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(page_in(&new), (Some(48_000), "her highlights".into()));
        assert!(fixture.docs().join("Old.sdr").exists());
    }

    #[test]
    fn a_sidecar_that_cannot_go_along_keeps_the_old_book_where_it_is() {
        // Root writes and renames whatever a mode says; a link is refused.
        let server = accepting(renaming(serde_json::json!({})));
        let mut fixture = restoring("rename-refused", &server.url, true);
        fixture.config.sdr_push = false;
        let old = old_book_on(&fixture, 48_000, LEFT + 500);
        slot(&fixture, "a", r#"{"version":1,"holder":"2","first":"2"}"#);
        std::os::unix::fs::symlink("/etc/hostname", sdr::sdr_dir_for(&old).join("odd")).unwrap();
        set_dir_mtimes(&sdr::sdr_dir_for(&old), LEFT + 500);

        let report = fixture.run();
        assert_eq!((report.downloaded, report.errors.len()), (0, 1), "{:?}", report.errors);
        assert!(old.exists() && !fixture.docs().join("Book.mobi").exists());
        assert_eq!(fixture.state().books["a"].path, old);
    }

    mod places {
        include!("places_tests.rs");
    }
}
