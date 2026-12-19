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

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::api::{self, ApiError, Client, DeviceSettings, Manifest, ManifestItem, Removal};
use crate::config::Config;
use crate::device::{self, DeviceInfo};
use crate::guard::{self, FirmwareGate};
use crate::hardening::{self, ReaderStatus};
use crate::lock::{self, PassLock};
use crate::state::{BookState, State};
use sha2::Digest;

use crate::{lastsync, lipc, sdr, signals};

/// `sdr::unpack` scratch directories older than this were left behind by a
/// killed process and get swept at the start of a pass.
const SCRATCH_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// A partial download (`api::partial_path`) that no manifest item claims
/// any more and that has not been written for this long is deleted.
const PARTIAL_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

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
}

impl PassOptions {
    pub fn real() -> PassOptions {
        PassOptions {
            lock_paths: lock::default_paths(),
            firmware: device::firmware_version(),
            check_userstore: true,
            stop_hook: None,
            root_dev: None,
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
    check_userstore: bool,
    hook: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
    root_dev: Option<&'a (dyn Fn() -> u64 + Send + Sync)>,
}

impl Halt<'_> {
    fn userstore(&self) -> Result<(), String> {
        match self.root_dev {
            Some(root_dev) => guard::userstore_check_against(self.config, root_dev()),
            None => guard::userstore_check(self.config),
        }
    }
}

impl<'a> Halt<'a> {
    fn new(config: &'a Config, options: &'a PassOptions) -> Halt<'a> {
        Halt {
            config,
            check_userstore: options.check_userstore,
            hook: options.stop_hook.as_deref(),
            root_dev: options.root_dev.as_deref(),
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
    let client = Client::new(config);
    let manifest = client.manifest()?;
    let (mut state, loaded_clean) = State::load_checked(&config.state_file);
    // What state.json holds right now. `None` = unknown (the primary file
    // was missing or corrupt), which forces the first save.
    let mut saved = loaded_clean.then(|| state.clone());
    let mut report = SyncReport::default();
    let halt = Halt::new(config, options);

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
/// (`push_before_discard`) — phase 1 has nothing to add.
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
        logln!(
            "re-adopting the orphaned book {orphan_id} as {item_id}: same name, size and sha256, \
             nothing downloaded or deleted"
        );
        report.adopted += u32::from(apply_readoption(state, &orphan_id, &item_id));
    }

    let clashes = collisions(config, manifest, state);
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
        if !present || leaves_its_sidecar(config, state, item) {
            continue;
        }
        synced.insert(item.id.as_str());
        match finish_item(config, client, halt, state, item, report, apply_ok) {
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
        let result = place_item(config, client, halt, state, item, report).and_then(|placed| {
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
/// to it on this pass. Returns false when the orphan is gone.
fn apply_readoption(state: &mut State, orphan_id: &str, item_id: &str) -> bool {
    let Some(mut book) = state.books.remove(orphan_id) else {
        return false;
    };
    book.orphan = false;
    book.pushed_sdr_mtime = 0;
    book.applied_sdr_mtime = 0;
    book.rejected_sdr_mtime = 0;
    book.rejected_too_large = false;
    state.books.insert(item_id.to_string(), book);
    true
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
    save_if_changed(state, saved, &config.state_file)
}

/// Room for `need` more bytes on the filesystem holding `dir` while still
/// leaving MIN_FREE_MB free. `reclaim` is what replacing an existing file
/// gives back. Fail-closed: a failing statvfs means no room.
fn has_room(config: &Config, dir: &Path, need: u64, reclaim: u64) -> bool {
    let Some(free) = guard::nearest_existing(dir).and_then(|d| device::free_bytes(&d)) else {
        return false;
    };
    free.saturating_add(reclaim) >= need.saturating_add(config.min_free_bytes())
}

/// Uploads `sdr_dir` when it holds reading state newer than both
/// watermarks — the last chance before the sidecar is deleted. Returns the
/// pushed mtime, or `None` when there was nothing to push (or SDR_PUSH is
/// off).
///
/// A 404 means the server no longer knows this book/delivery: nothing can
/// be saved there, so it is logged and treated as "nothing to push". Any
/// other failure is returned and the caller must NOT delete the sidecar —
/// including a sidecar over the bundle cap and one that changed while it
/// was being packed: the retry comes next pass.
fn push_before_discard(
    config: &Config,
    client: &Client,
    book_id: &str,
    sdr_dir: &Path,
    book_state: &BookState,
) -> Result<Option<u64>, ApiError> {
    if !config.sdr_push {
        return Ok(None);
    }
    let Some(local) = sdr::latest_mtime(sdr_dir) else {
        return Ok(None);
    };
    if local <= book_state.pushed_sdr_mtime || local <= book_state.applied_sdr_mtime {
        return Ok(None);
    }
    let Some(bundle) = sdr::pack(sdr_dir, sdr::MAX_BUNDLE_BYTES)? else {
        return Err(ApiError::TooLarge(format!(
            "{} is over the {} byte bundle cap, so its reading state cannot be saved first",
            sdr_dir.display(),
            sdr::MAX_BUNDLE_BYTES
        )));
    };
    if sdr::latest_mtime(sdr_dir) != Some(local) {
        return Err(ApiError::Io(std::io::Error::other(format!(
            "{} changed while it was being packed",
            sdr_dir.display()
        ))));
    }
    match client.push_reading_state(book_id, &bundle, local) {
        Ok(()) => Ok(Some(local)),
        Err(error) if error.is_not_found() => {
            logln!(
                "server no longer accepts reading state for {book_id} (404); \
                 discarding {} without a final push",
                sdr_dir.display()
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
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

/// Delete a book (plus sidecar and any installed thumbnail) at the
/// server's request, then ack so the delivery row is closed out. Newer
/// local reading state is pushed first — finishing position survives the
/// eviction on the server.
///
/// The ack and the state pruning happen only when the book file AND its
/// sidecar are really gone ("already absent" counts; a failed delete does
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

    // An id the state does not know (state.json lost, or the book was never
    // ours): still try the final push, against default watermarks, so
    // reading state that never reached the server is not deleted with the
    // sidecar.
    let book_state = state.books.get(&removal.id).cloned().unwrap_or_default();

    if book_in_use(config, &sdr_dir) {
        // Open in the reader, as far as we can tell: leave it, but get its
        // reading state to the server.
        logln!(
            "not removing {}: its reading state changed within the last {}s (book in use); \
             will retry",
            path.display(),
            config.book_in_use_secs
        );
        match push_before_discard(config, client, &removal.id, &sdr_dir, &book_state) {
            Ok(Some(pushed)) => {
                report.pushed_states += 1;
                if let Some(book) = state.books.get_mut(&removal.id) {
                    book.pushed_sdr_mtime = pushed;
                }
            }
            Ok(None) => {}
            Err(error) => logln!("push of the in-use book's state failed: {error}"),
        }
        report.skip(&removal.id, Skip::BookInUse);
        return Ok(false);
    }

    // Any failure but a 404 aborts here, before anything is deleted; the
    // removal stays in the manifest and is retried next pass.
    push_before_discard(config, client, &removal.id, &sdr_dir, &book_state)?;

    // Last safe point before anything is deleted. The push above can take a
    // while; a vanished userstore would turn every delete below into
    // "already gone", and the ack would then close a delivery whose file is
    // still on the device.
    if halt.now() {
        return Err(ApiError::Interrupted);
    }
    remove_file_strict(&path)?;
    remove_dir_strict(&sdr_dir)?;
    sdr::remove_backups(&sdr_dir);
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
    if still_there(&path) || still_there(&sdr_dir) {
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

/// The mtime of My Clippings.txt when it should be uploaded now (exists,
/// non-empty, not oversized, newer than the last upload). Shared with the
/// dry-run.
pub fn clippings_pending(config: &Config, state: &State) -> Option<u64> {
    const MAX_CLIPPINGS_BYTES: u64 = 10 * 1024 * 1024;

    let meta = fs::metadata(&config.clippings_path).ok()?; // no highlights yet
    if meta.len() == 0 || meta.len() > MAX_CLIPPINGS_BYTES {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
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
        "auto_download": config.auto_download,
        "hardening": config.hardening && hardening::COMPILED,
    })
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
    // Swapping a file out from under the reader: wait while it looks open.
    let old_path = book_state.map(|book| book.path.as_path());
    let touches_existing = destination.exists() || old_path.is_some_and(Path::exists);
    if touches_existing
        && (book_in_use(config, &sdr::sdr_dir_for(destination))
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

/// `clock_trusted = false` only holds back the APPLY of a remote bundle:
/// pushing the local sidecar does not depend on the clocks agreeing.
pub fn reading_state_plan(
    config: &Config,
    book: &BookState,
    sdr_dir: &Path,
    server_mtime: Option<u64>,
    clock_trusted: bool,
) -> ReadingStatePlan {
    let local_mtime = sdr::latest_mtime(sdr_dir);
    let mut plan = ReadingStatePlan::default();

    // Push: local sidecar changed since our last upload. A sidecar we just
    // restored from the server carries the applied mtime and must not bounce
    // back. A newer server copy does not hold the push back: ours lands in
    // this device's own slot on the server and changes nothing about which
    // state wins — it only makes sure it is not lost when the apply below
    // replaces the local files.
    if let (Some(local), true) = (local_mtime, config.sdr_push) {
        let already_pushed = local <= book.pushed_sdr_mtime;
        let is_applied_copy = local <= book.applied_sdr_mtime;
        if !already_pushed && !is_applied_copy {
            if book.rejected_sdr_mtime != 0 && local <= book.rejected_sdr_mtime {
                plan.rejected = true;
                if book.rejected_too_large {
                    plan.skipped.push(Skip::TooLarge);
                }
            } else {
                plan.push = Some(local);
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
            } else if recently_modified(config, local_mtime) {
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
fn place_item(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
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
            state.books.insert(
                item.id.clone(),
                BookState {
                    path: destination,
                    sha256: item.sha256.clone(),
                    ..book_state.unwrap_or_default()
                },
            );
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
            download_item(config, client, halt, state, item, &destination, book_state, report)?;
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

#[allow(clippy::too_many_arguments)]
fn download_item(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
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
    if let Some(old_sdr) = &discard_sdr {
        match push_before_discard(config, client, &item.id, old_sdr, &carried) {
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
        // The sidecar a server state was restored into is about to go; the
        // new stem starts without one. Both watermarks restart too: the
        // newest server state may be this device's own push (just made), and
        // it has to be restorable next to the new file.
        carried.applied_sdr_mtime = 0;
        carried.pushed_sdr_mtime = 0;
    }

    let part = client.download_book_part_halting(item, destination, &|| halt.now())?;

    // Safe point: nothing has been deleted yet. A stop request, a PAUSE file
    // or a vanished userstore leaves the verified partial for the next pass.
    if halt.now() {
        return Err(ApiError::Interrupted);
    }

    place_part(config, &part, destination)?;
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
            fs::remove_dir_all(old_sdr).ok();
            sdr::remove_backups(old_sdr);
        }
        lipc::refresh_file(config, old_path);
    }
    Ok(())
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
}

/// Packs and uploads the sidecar whose newest content mtime is `local`.
fn push_sidecar(
    client: &Client,
    book_id: &str,
    sdr_dir: &Path,
    local: u64,
) -> Result<PushOutcome, ApiError> {
    let Some(bundle) = sdr::pack(sdr_dir, sdr::MAX_BUNDLE_BYTES)? else {
        return Ok(PushOutcome::TooLarge);
    };
    // A write that landed while we were packing makes the snapshot suspect,
    // and `local` stale: advance no watermark on it.
    if sdr::latest_mtime(sdr_dir) != Some(local) {
        return Ok(PushOutcome::Changed);
    }
    match client.push_reading_state(book_id, &bundle, local) {
        Ok(()) => Ok(PushOutcome::Pushed),
        Err(ApiError::TooLarge(_)) => Ok(PushOutcome::TooLarge),
        Err(error) => Err(error),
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
fn sync_reading_state(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
    report: &mut SyncReport,
    apply_ok: bool,
) -> Result<(), ApiError> {
    let Some(book_state) = state.books.get(&item.id).cloned() else {
        return Ok(());
    };

    let sdr_dir = sdr::sdr_dir_for(&book_state.path);
    let server_mtime = item.reading_state.as_ref().map(|s| s.mtime);
    let plan = reading_state_plan(config, &book_state, &sdr_dir, server_mtime, apply_ok);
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
        let outcome = push_sidecar(client, &item.id, &sdr_dir, local);
        let book = state.books.get_mut(&item.id).expect("tracked above");
        match outcome {
            Ok(PushOutcome::Pushed) => {
                report.pushed_states += 1;
                book.pushed_sdr_mtime = local;
                book.rejected_sdr_mtime = 0;
                book.rejected_too_large = false;
                unsaved_local = false;
            }
            Ok(PushOutcome::Changed) => logln!(
                "reading state of {:?} changed while it was being packed; will push next pass",
                item.title
            ),
            Ok(PushOutcome::TooLarge) => {
                logln!(
                    "reading state of {:?} is over {} bytes; not uploading it until it changes",
                    item.title,
                    sdr::MAX_BUNDLE_BYTES
                );
                book.rejected_sdr_mtime = local;
                book.rejected_too_large = true;
                report.skip(&item.id, Skip::TooLarge);
            }
            Err(error) => {
                if error.is_definitive_rejection() {
                    logln!(
                        "server refused the reading state of {:?} ({error}); not retrying until \
                         the sidecar changes",
                        item.title
                    );
                    book.rejected_sdr_mtime = local;
                    book.rejected_too_large = false;
                }
                note(error);
            }
        }
    }

    if let (Some(_), true) = (plan.apply, unsaved_local) {
        logln!(
            "not applying the server's reading state of {:?} yet: the local state could not be \
             uploaded first",
            item.title
        );
    } else if let Some(server) = plan.apply {
        match apply_server_state(config, client, halt, item, &sdr_dir, server, report) {
            Ok(true) => {
                state
                    .books
                    .entry(item.id.clone())
                    .and_modify(|b| b.applied_sdr_mtime = server);
            }
            Ok(false) => {}
            Err(error) => note(error),
        }
    }

    first_error.map_or(Ok(()), Err)
}

/// Fetches the server's bundle for `item` and restores it over `sdr_dir`
/// (the old sidecar is kept as a backup). `Ok(true)` when it was applied.
fn apply_server_state(
    config: &Config,
    client: &Client,
    halt: &Halt,
    item: &ManifestItem,
    sdr_dir: &Path,
    server: u64,
    report: &mut SyncReport,
) -> Result<bool, ApiError> {
    // The unpack writes next to the book; keep MIN_FREE_MB free.
    let budget = match unpack_budget(config) {
        Some(budget) if budget > 0 => budget,
        _ => {
            report.skip(&item.id, Skip::LowSpace);
            return Ok(false);
        }
    };
    let bundle = match client.fetch_reading_state(&item.id) {
        Ok(Some(bundle)) => bundle,
        Ok(None) => return Ok(false), // the server has nothing after all
        Err(ApiError::TooLarge(what)) => {
            logln!("not applying the reading state of {:?}: {what}", item.title);
            report.skip(&item.id, Skip::TooLarge);
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    // What the manifest promised is what gets written into the reader's
    // sidecar: a bundle that changed in between (another device pushed) is
    // not unpacked; the next pass sees the new manifest.
    if let Some(promised) = item.reading_state.as_ref().and_then(|s| s.sha256.as_deref()) {
        let actual = api::hex(&sha2::Sha256::digest(&bundle));
        if !promised.eq_ignore_ascii_case(&actual) {
            logln!(
                "not applying the reading state of {:?}: the bundle's sha256 is not the one \
                 the manifest announced; will retry next pass",
                item.title
            );
            return Ok(false);
        }
    }
    // Last safe point before the sidecar is swapped.
    if halt.now() {
        return Err(ApiError::Interrupted);
    }
    let backup = sdr::unpack_limited(&bundle, sdr_dir, budget)?;
    if let Some(backup) = backup {
        logln!("local sidecar backed up to {}", backup.display());
        // One backup per book is the safety net; older ones
        // only eat userstore space.
        sdr::prune_backups(sdr_dir, &backup);
    }
    set_dir_mtimes(sdr_dir, server);
    lipc::trigger_catalog_update(config);
    report.applied_states += 1;
    Ok(true)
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

/// Minimal utimensat wrapper via std: rewrite the file's mtime by touching
/// through File::set_modified (stable since 1.75).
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
        Ok(file) => file.set_modified(time),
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
        }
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
    }

    struct TestServer {
        url: String,
        requests: Arc<Mutex<Vec<Request>>>,
    }

    impl TestServer {
        /// Serves `handler(request) -> (status, body)` on a loopback port
        /// until the test process exits.
        fn start(handler: impl Fn(&Request) -> (u16, Vec<u8>) + Send + 'static) -> TestServer {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&requests);
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let Some(request) = read_request(&mut stream) else { continue };
                    let (status, body) = handler(&request);
                    log.lock().unwrap().push(request);
                    let head = format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
        let length = lines
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = raw[header_end..].to_vec();
        while body.len() < length {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        Some(Request { method, path, body })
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

        /// One pass with explicit options (firmware, guard).
        fn run_opts(&self, firmware: Option<&str>, check_userstore: bool) -> SyncReport {
            let options = PassOptions {
                lock_paths: self.lock_paths.clone(),
                firmware: firmware.map(str::to_string),
                check_userstore,
                stop_hook: None,
                root_dev: None,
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
            firmware: Some(firmware.to_string()),
            check_userstore: root_dev.is_some(),
            stop_hook: None,
            root_dev,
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
            "auto_download", "hardening",
        ] {
            assert!(features[key].is_boolean(), "features.{key}");
        }
        assert_eq!(status["orphans"], serde_json::json!([{"id": "lost", "filename": "Lost.azw3"}]));
        assert!(status["sync"]["errors"].is_number());
        assert!(status["sync"]["error_messages"].is_array());
        assert!(status["sync"]["skipped"].is_array());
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
            firmware: None,
            check_userstore: false,
            stop_hook: None,
            root_dev: None,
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

        let plan = reading_state_plan(&fixture.config, &book, &sdr_dir, None, true);
        assert_eq!(plan.push, Some(local));
        assert_eq!(plan.apply, None);

        let mut off = fixture.config.clone();
        off.sdr_push = false;
        assert_eq!(reading_state_plan(&off, &book, &sdr_dir, None, true).push, None);

        let newer = Some(local + 100);
        let plan = reading_state_plan(&fixture.config, &book, &sdr_dir, newer, true);
        // A newer server copy no longer holds the local push back.
        assert_eq!((plan.push, plan.apply), (Some(local), newer));
        off = fixture.config.clone();
        off.sdr_apply = false;
        let plan = reading_state_plan(&off, &book, &sdr_dir, newer, true);
        assert_eq!((plan.apply, plan.skipped), (None, vec![Skip::SdrApplyOff]));

        let plan = reading_state_plan(&fixture.config, &book, &sdr_dir, newer, false);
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
        assert!(client.fetch_reading_state("a").is_err());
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

        // `local` was read before the pack; the files now say otherwise.
        let outcome = push_sidecar(&client, "a", &sdr_dir, 1_900_000_050).unwrap();
        assert!(matches!(outcome, PushOutcome::Changed));
        assert_eq!(server.count("PUT", ""), 0);
        let outcome = push_sidecar(&client, "a", &sdr_dir, 1_900_000_100).unwrap();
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
        let mut fixture = Fixture::new("readonly-cmds", "http://127.0.0.1:1", false);
        // The most dangerous configuration there is: every switch on.
        fixture.config.sdr_apply = true;
        fixture.config.removals = true;
        fixture.config.thumbnails = true;
        fixture.config.lipc = true;
        fixture.config.hardening = true;
        let manifest = busy_device(&fixture);
        let server = busy_server(&fixture, manifest);
        fixture.config.server_url = server.url.clone();
        fs::write(&fixture.config.config_path, "SERVER_URL=http://h:1\n").unwrap();
        // A lipc/chattr/iptables stand-in on PATH that would leave a mark.
        let bin = std::env::temp_dir().join(format!("kindled-fakebin-{}", std::process::id()));
        fs::create_dir_all(&bin).unwrap();
        let mark = bin.join("was-run");
        for name in ["lipc-set-prop", "lipc-get-prop", "chattr", "iptables", "grep"] {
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
        };
        let found = crate::doctor::checks(&fixture.config, &env, Some(&manifest));
        assert!(!found.is_empty());
        let offline = crate::doctor::checks(&fixture.config, &env, None);
        assert!(!offline.is_empty());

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
            firmware: None,
            check_userstore: false,
            stop_hook: Some(Arc::new(hook)),
            root_dev: None,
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
            firmware: None,
            check_userstore: root_dev.is_some(),
            stop_hook: Some(Arc::new(hook)),
            root_dev,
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
}
