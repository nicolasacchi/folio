//! One reconciliation pass: mirror the server manifest into the local
//! documents folder and exchange `.sdr` reading state.
//!
//! Reading-state policy (from the capture research): latest content mtime
//! wins across devices, local sidecars are backed up before overwrite,
//! and our own uploads are never re-applied (they can't be newer than the
//! local sidecar that produced them).

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::api::{ApiError, Client, DeviceSettings, ManifestItem, Removal};
use crate::config::Config;
use crate::hardening::{self, ReaderStatus};
use crate::lock::{self, PassLock};
use crate::state::{BookState, State};
use crate::{device, lipc, sdr};

/// Extra headroom (beyond the item's own size) required before starting a
/// download: the `.sdr` sidecar, catalog bookkeeping, and other books mid-
/// sync all draw down the same filesystem.
const DOWNLOAD_MARGIN_BYTES: u64 = 20 * 1024 * 1024;

/// `sdr::unpack` scratch directories older than this were left behind by a
/// killed process and get swept at the start of a pass.
const SCRATCH_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// Joins `name` onto `base`, but only when `name` is a single ordinary path
/// component: not absolute, not empty, no `/` separators, and not `.`/`..`.
/// The server hands us filenames it expects us to trust; this is the
/// defense-in-depth check that stops a malicious or buggy manifest from
/// writing (or deleting) outside `base` via an absolute path or a `../`
/// traversal. Returns `None` — never a path outside `base` — on rejection.
fn contained_join(base: &Path, name: &str) -> Option<PathBuf> {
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
fn is_contained(base: &Path, path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| contained_join(base, name))
        .is_some_and(|joined| joined == path)
}

#[derive(Debug, Default)]
pub struct SyncReport {
    /// Another kindled process held the pass lock; nothing was done.
    pub skipped_locked: bool,
    pub downloaded: u32,
    pub pushed_states: u32,
    pub applied_states: u32,
    pub removed: u32,
    pub clippings_pushed: bool,
    pub errors: Vec<String>,
}

pub fn run(config: &Config) -> Result<SyncReport, ApiError> {
    run_with_lock(config, &lock::default_paths())
}

/// `run`, with the lock file candidates injected (tests).
fn run_with_lock(config: &Config, lock_paths: &[PathBuf]) -> Result<SyncReport, ApiError> {
    // Held until this function returns. Taken before anything else: a pass
    // that can't have the lock must not read, write or delete anything.
    let _pass_lock = match lock::acquire(lock_paths) {
        PassLock::Held(file) => Some(file),
        PassLock::Busy => {
            eprintln!("another sync is running; skipping this pass");
            return Ok(SyncReport { skipped_locked: true, ..SyncReport::default() });
        }
        PassLock::Unavailable => None,
    };

    let started = Instant::now();
    let swept = sdr::sweep_stale_scratch(&config.document_dir, SCRATCH_MAX_AGE);
    if swept > 0 {
        eprintln!("removed {swept} stale sidecar scratch dir(s)");
    }

    let client = Client::new(config);
    let manifest = client.manifest()?;
    let (mut state, loaded_clean) = State::load_checked(&config.state_file);
    // What state.json holds right now. `None` = unknown (the primary file
    // was missing or corrupt), which forces the first save.
    let mut saved = loaded_clean.then(|| state.clone());
    let mut report = SyncReport::default();

    for item in &manifest.items {
        if let Err(error) = sync_item(config, &client, &mut state, item, &mut report) {
            report
                .errors
                .push(format!("{} ({}): {error}", item.title, item.id));
        }
        // Persist after every item that changed something; the Kindle may
        // sleep or lose wifi.
        save_if_changed(&state, &mut saved, &config.state_file)?;
    }

    for removal in &manifest.removals {
        match process_removal(config, &client, &mut state, removal) {
            Ok(()) => report.removed += 1,
            Err(error) => report
                .errors
                .push(format!("removal {} ({}): {error}", removal.filename, removal.id)),
        }
        save_if_changed(&state, &mut saved, &config.state_file)?;
    }

    if let Some(url) = &manifest.clippings_url {
        match push_clippings(config, &client, &mut state, url) {
            Ok(pushed) => report.clippings_pushed = pushed,
            Err(error) => report.errors.push(format!("clippings: {error}")),
        }
    }
    // Covers the clippings watermark, and a state that was recovered from
    // the backup (or started blank) but saw no change this pass.
    save_if_changed(&state, &mut saved, &config.state_file)?;

    // Reader/experiment policy: the one step that reaches outside the
    // userstore. It runs only when the device opted in AND the server sent
    // a policy (see `reader_policy`); otherwise nothing is touched —
    // neither applied nor reverted — and the status says "unknown". When it
    // does run it goes before the report so the status reflects reality.
    let reader = match reader_policy(config, manifest.device_settings) {
        Some(policy) => hardening::reconcile(policy),
        None => ReaderStatus::default(),
    };

    // Telemetry last, so the report covers this whole pass. Best-effort:
    // an old server without the endpoint must not fail the sync.
    if let Some(url) = &manifest.status_url {
        if let Err(error) = post_status(config, &client, &state, &report, started, url, reader) {
            eprintln!("status report failed: {error}");
        }
    }

    Ok(report)
}

/// The policy to hand to `hardening::reconcile`, or `None` for "leave the
/// device alone". Both gates must be open: `HARDENING=1` in the device's
/// own config, and a `device_settings` object in the manifest. The server
/// alone can never switch this on.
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

/// Uploads `sdr_dir` when it holds reading state newer than both
/// watermarks — the last chance before the sidecar is deleted. Returns the
/// pushed mtime, or `None` when there was nothing to push.
///
/// A 404 means the server no longer knows this book/delivery: nothing can
/// be saved there, so it is logged and treated as "nothing to push". Any
/// other failure is returned and the caller must NOT delete the sidecar.
fn push_before_discard(
    client: &Client,
    book_id: &str,
    sdr_dir: &Path,
    book_state: &BookState,
) -> Result<Option<u64>, ApiError> {
    let Some(local) = sdr::latest_mtime(sdr_dir) else {
        return Ok(None);
    };
    if local <= book_state.pushed_sdr_mtime || local <= book_state.applied_sdr_mtime {
        return Ok(None);
    }
    let bundle = sdr::pack(sdr_dir)?;
    match client.push_reading_state(book_id, bundle, local) {
        Ok(()) => Ok(Some(local)),
        Err(error) if error.is_not_found() => {
            eprintln!(
                "server no longer accepts reading state for {book_id} (404); \
                 discarding {} without a final push",
                sdr_dir.display()
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Delete a book (plus sidecar and any installed thumbnail) at the
/// server's request, then ack so the delivery row is closed out. Newer
/// local reading state is pushed first — finishing position survives the
/// eviction on the server.
fn process_removal(
    config: &Config,
    client: &Client,
    state: &mut State,
    removal: &Removal,
) -> Result<(), ApiError> {
    // Delete what we actually put on disk: the path recorded at download
    // time (the server may have renamed the deliverable since), as long as
    // it is a plain file inside DOCUMENT_DIR. Unknown id, or a recorded
    // path that fails the containment check: fall back to the manifest's
    // filename — the delete is never skipped just because state.json has
    // no entry.
    let recorded = state
        .books
        .get(&removal.id)
        .map(|book| book.path.clone())
        .filter(|path| is_contained(&config.document_dir, path));
    let Some(path) =
        recorded.or_else(|| contained_join(&config.document_dir, &removal.filename))
    else {
        eprintln!(
            "refusing removal for unsafe filename {:?} (must be a plain name under {})",
            removal.filename,
            config.document_dir.display()
        );
        return Err(ApiError::UnsafePath(removal.filename.clone()));
    };
    let sdr_dir = sdr::sdr_dir_for(&path);

    if let Some(book_state) = state.books.get(&removal.id) {
        // Any failure but a 404 aborts here, before anything is deleted;
        // the removal stays in the manifest and is retried next pass.
        push_before_discard(client, &removal.id, &sdr_dir, book_state)?;
    }

    fs::remove_file(&path).ok(); // may already be gone
    fs::remove_dir_all(&sdr_dir).ok();
    sdr::remove_backups(&sdr_dir);
    if let Some(thumbnail) = &removal.thumbnail_filename {
        match contained_join(&config.thumbnail_dir, thumbnail) {
            Some(thumbnail_path) => {
                fs::remove_file(thumbnail_path).ok();
            }
            None => eprintln!(
                "refusing to remove unsafe thumbnail filename {:?} (must be a plain name under {})",
                thumbnail,
                config.thumbnail_dir.display()
            ),
        }
    }
    lipc::refresh_file(&path); // drop the catalog row

    client.post_json(&removal.ack_url, &serde_json::json!({}))?;
    state.books.remove(&removal.id);
    if let Some(reason) = &removal.reason {
        eprintln!("removed {} ({reason})", removal.filename);
    } else {
        eprintln!("removed {}", removal.filename);
    }
    Ok(())
}

/// Upload My Clippings.txt when it changed since the last push.
fn push_clippings(
    config: &Config,
    client: &Client,
    state: &mut State,
    url: &str,
) -> Result<bool, ApiError> {
    const MAX_CLIPPINGS_BYTES: u64 = 10 * 1024 * 1024;

    let Ok(meta) = fs::metadata(&config.clippings_path) else {
        return Ok(false); // no highlights yet
    };
    if meta.len() == 0 || meta.len() > MAX_CLIPPINGS_BYTES {
        return Ok(false);
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if mtime <= state.clippings_pushed_mtime {
        return Ok(false);
    }

    let body = fs::read(&config.clippings_path)?;
    client.put_clippings(url, body)?;
    state.clippings_pushed_mtime = mtime;
    Ok(true)
}

/// POST storage/battery/firmware telemetry, the pass report, and the list
/// of books actually present on disk (the server reconciles deliveries
/// against it).
fn post_status(
    config: &Config,
    client: &Client,
    state: &State,
    report: &SyncReport,
    started: Instant,
    url: &str,
    reader: ReaderStatus,
) -> Result<(), ApiError> {
    let info = device::collect(&config.document_dir);
    let books: Vec<serde_json::Value> = state
        .books
        .iter()
        .filter(|(_, book)| book.path.exists())
        .map(|(id, book)| {
            let size = fs::metadata(&book.path).map(|m| m.len()).unwrap_or(0);
            serde_json::json!({ "id": id, "size": size })
        })
        .collect();

    let payload = serde_json::json!({
        "free_bytes": info.free_bytes,
        "total_bytes": info.total_bytes,
        "battery_percent": info.battery_percent,
        "firmware_version": info.firmware_version,
        "serial": info.serial,
        "kindled_version": crate::version(),
        "reader_mode": reader.reader_mode,
        "experiments_frozen": reader.experiments_frozen,
        "sync": {
            "downloaded": report.downloaded,
            "sdr_pushed": report.pushed_states,
            "sdr_applied": report.applied_states,
            "removed": report.removed,
            "errors": report.errors.len(),
            "duration_ms": started.elapsed().as_millis() as u64,
        },
        "books": books,
    });
    client.post_json(url, &payload)
}

fn sync_item(
    config: &Config,
    client: &Client,
    state: &mut State,
    item: &ManifestItem,
    report: &mut SyncReport,
) -> Result<(), ApiError> {
    let book_state = state.books.get(&item.id).cloned();

    // Download the book when it's new, changed on the server, or the local
    // file vanished. Formats never overwrite each other: filename comes
    // from the manifest.
    let Some(destination) = contained_join(&config.document_dir, &item.filename) else {
        eprintln!(
            "refusing to sync unsafe filename {:?} for {:?} (must be a plain name under {})",
            item.filename,
            item.title,
            config.document_dir.display()
        );
        return Err(ApiError::UnsafePath(item.filename.clone()));
    };
    let needs_download = match &book_state {
        Some(existing) => existing.sha256 != item.sha256 || !existing.path.exists(),
        None => true,
    };

    if needs_download {
        if !config.auto_download {
            return Ok(());
        }
        if let Some(free) = device::free_bytes(&config.document_dir) {
            let required = item.size.saturating_add(DOWNLOAD_MARGIN_BYTES);
            if free < required {
                eprintln!(
                    "skipping {} ({} bytes + {} margin needed, only {} free on {})",
                    item.title,
                    item.size,
                    DOWNLOAD_MARGIN_BYTES,
                    free,
                    config.document_dir.display()
                );
                return Ok(());
            }
        }
        eprintln!("downloading {} -> {}", item.title, destination.display());
        let part = client.download_book_part(item, &destination)?;

        // The server may rename a deliverable (e.g. container change,
        // azw3 → joint mobi); the old file is cleared out below so the
        // Library doesn't show the book twice. A different stem means a
        // different `.sdr` sidecar, and the old one goes too — so push any
        // reading state it holds that the server hasn't seen FIRST. If that
        // push fails (other than 404) stop here: the old file and sidecar
        // stay, the verified `.part` stays, and the next pass retries
        // without downloading again.
        let mut carried = book_state.clone().unwrap_or_default();
        let stale_path = book_state
            .as_ref()
            .map(|previous| previous.path.clone())
            .filter(|old| *old != destination && old.exists())
            // Only ever delete through a recorded path that is a plain
            // file inside DOCUMENT_DIR.
            .filter(|old| is_contained(&config.document_dir, old));
        let stale_sdr = stale_path
            .as_ref()
            .map(|old| sdr::sdr_dir_for(old))
            .filter(|old_sdr| *old_sdr != sdr::sdr_dir_for(&destination));
        if let Some(old_sdr) = &stale_sdr {
            match push_before_discard(client, &item.id, old_sdr, &carried) {
                Ok(Some(pushed)) => {
                    carried.pushed_sdr_mtime = pushed;
                    report.pushed_states += 1;
                }
                Ok(None) => {}
                Err(error) => {
                    eprintln!(
                        "keeping {} (its reading state could not be pushed); \
                         {} will be replaced on a later pass",
                        old_sdr.display(),
                        item.title
                    );
                    return Err(error);
                }
            }
        }

        if destination.exists() {
            // Replacing in place keeps stale catalog metadata (the scanner
            // does not re-read an existing row's file) — drop the row
            // first, then place the new bytes. The `.sdr` sidecar stays,
            // so the reading position survives the swap.
            fs::remove_file(&destination)?;
            lipc::refresh_file(&destination);
            thread::sleep(Duration::from_millis(1500));
        }
        fs::rename(&part, &destination)?;
        lipc::refresh_file(&destination);
        report.downloaded += 1;
        state.books.insert(
            item.id.clone(),
            BookState {
                path: destination.clone(),
                sha256: item.sha256.clone(),
                ..carried
            },
        );

        // Same-stem renames share the same `.sdr` sidecar, so the reading
        // position carries over untouched and only the old file goes.
        if let Some(old_path) = &stale_path {
            fs::remove_file(old_path).ok();
            if let Some(old_sdr) = &stale_sdr {
                fs::remove_dir_all(old_sdr).ok();
                sdr::remove_backups(old_sdr);
            }
            lipc::refresh_file(old_path);
        }
    }

    if let Err(error) = install_thumbnail(config, client, state, item) {
        // Cosmetic; never fail the book sync over it.
        eprintln!("thumbnail for {} failed: {error}", item.title);
    }

    sync_reading_state(client, state, item, report)
}

/// Fallback cover path for files that still carry a store identity: put
/// the server-rendered cover into the firmware's thumbnail cache under the
/// EXTH-derived name. A rescan regenerates the firmware's placeholder (the
/// size change betrays it), so re-install whenever the size differs from
/// what we wrote.
fn install_thumbnail(
    config: &Config,
    client: &Client,
    state: &mut State,
    item: &ManifestItem,
) -> Result<(), ApiError> {
    let Some(thumbnail) = &item.thumbnail else {
        return Ok(());
    };
    if !config.thumbnail_dir.is_dir() {
        return Ok(()); // not on a Kindle
    }
    let Some(book_state) = state.books.get(&item.id).cloned() else {
        return Ok(()); // book not downloaded yet
    };

    let Some(destination) = contained_join(&config.thumbnail_dir, &thumbnail.filename) else {
        eprintln!(
            "refusing unsafe thumbnail filename {:?} for {:?} (must be a plain name under {})",
            thumbnail.filename,
            item.title,
            config.thumbnail_dir.display()
        );
        return Err(ApiError::UnsafePath(thumbnail.filename.clone()));
    };
    let current_size = fs::metadata(&destination).map(|m| m.len()).ok();
    let ours = book_state.thumbnail_filename.as_deref() == Some(thumbnail.filename.as_str())
        && current_size == Some(book_state.thumbnail_size);
    if ours {
        return Ok(());
    }

    let bytes = client.download_bytes(&thumbnail.url)?;
    let size = bytes.len() as u64;
    let part = destination.with_extension("part");
    fs::write(&part, &bytes)?;
    fs::rename(&part, &destination)?;
    state.books.entry(item.id.clone()).and_modify(|book| {
        book.thumbnail_filename = Some(thumbnail.filename.clone());
        book.thumbnail_size = size;
    });
    Ok(())
}

fn sync_reading_state(
    client: &Client,
    state: &mut State,
    item: &ManifestItem,
    report: &mut SyncReport,
) -> Result<(), ApiError> {
    let Some(book_state) = state.books.get(&item.id).cloned() else {
        return Ok(());
    };

    let sdr_dir = sdr::sdr_dir_for(&book_state.path);
    let local_mtime = sdr::latest_mtime(&sdr_dir);
    let server_mtime = item.reading_state.as_ref().map(|s| s.mtime);

    // Push: local sidecar changed since our last upload and is not older
    // than what the server already has. A sidecar we just restored from the
    // server carries the applied mtime and must not bounce back.
    if let Some(local) = local_mtime {
        let already_pushed = local <= book_state.pushed_sdr_mtime;
        let is_applied_copy = local <= book_state.applied_sdr_mtime;
        let server_is_newer = server_mtime.is_some_and(|server| server > local);
        if !already_pushed && !is_applied_copy && !server_is_newer {
            let bundle = sdr::pack(&sdr_dir)?;
            client.push_reading_state(&item.id, bundle, local)?;
            report.pushed_states += 1;
            state
                .books
                .entry(item.id.clone())
                .and_modify(|b| b.pushed_sdr_mtime = local);
        }
    }

    // Apply: server has strictly newer state than anything local, and we
    // have not applied that exact version yet.
    if let Some(server) = server_mtime {
        let newer_than_local = local_mtime.is_none_or(|local| server > local);
        let not_applied_yet = server > book_state.applied_sdr_mtime;
        let not_our_own = server > book_state.pushed_sdr_mtime;
        if newer_than_local && not_applied_yet && not_our_own {
            if let Some(bundle) = client.fetch_reading_state(&item.id)? {
                let backup = sdr::unpack(&bundle, &sdr_dir)?;
                if let Some(backup) = backup {
                    eprintln!("local sidecar backed up to {}", backup.display());
                    // One backup per book is the safety net; older ones
                    // only eat userstore space.
                    sdr::prune_backups(&sdr_dir, &backup);
                }
                set_dir_mtimes(&sdr_dir, server);
                lipc::trigger_catalog_update();
                report.applied_states += 1;
                state
                    .books
                    .entry(item.id.clone())
                    .and_modify(|b| b.applied_sdr_mtime = server);
            }
        }
    }

    Ok(())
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
        let _ = filetime_set(&path, unix_secs);
    }
    let _ = filetime_set(dir, unix_secs);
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
            reading_state: state_mtime.map(|mtime| crate::api::ReadingStateSummary { mtime }),
        }
    }

    #[test]
    fn download_decision_covers_new_changed_and_missing() {
        let mut state = State::default();

        // Unknown book -> download.
        assert!(!state.books.contains_key("a"));

        // Known with same sha and existing file -> no download.
        let dir = std::env::temp_dir().join(format!("kindled-sync-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("T.azw3");
        fs::write(&path, b"x").unwrap();
        state.books.insert(
            "a".into(),
            BookState { path: path.clone(), sha256: "aa".into(), ..Default::default() },
        );
        let existing = state.books.get("a").unwrap();
        assert!(existing.sha256 == item("a", "aa", None).sha256 && existing.path.exists());

        // Changed sha -> download again.
        assert!(existing.sha256 != item("a", "bb", None).sha256);

        // Missing file -> download again.
        fs::remove_file(&path).unwrap();
        let existing = state.books.get("a").unwrap();
        assert!(!existing.path.exists());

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
            let config = Config {
                server_url: server_url.to_string(),
                api_token: "tok".into(),
                document_dir: docs,
                state_file: root.join("state.json"),
                poll_interval_secs: 300,
                fast_poll_secs: 30,
                auto_download: true,
                thumbnail_dir: root.join("no-thumbnails"),
                clippings_path: root.join("no-clippings.txt"),
                hardening,
            };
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
            "removals": [{"id": id, "filename": filename, "ack_url": "/api/v1/removals/1/ack"}],
            "status_url": STATUS_URL,
        })
    }

    /// Manifest + ack + status always succeed; reading-state PUTs answer
    /// with whatever `put_status` currently holds.
    /// A reading-state PUT answer. A 404 carries the JSON error body the
    /// Folio API renders — the only kind of 404 the daemon reads as "the
    /// server no longer knows this book".
    fn put_reply(status: u16) -> (u16, Vec<u8>) {
        let body: &[u8] = if status == 404 { br#"{"error":"book not found"}"# } else { b"" };
        (status, body.to_vec())
    }

    fn removal_server(manifest: serde_json::Value, put_status: Arc<AtomicU16>) -> TestServer {
        TestServer::start(move |request| match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/manifest") => json(manifest.clone()),
            ("PUT", _) => put_reply(put_status.load(Ordering::SeqCst)),
            _ => (200, b"{}".to_vec()),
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
        let mut manifest = serde_json::json!({"items": [], "status_url": STATUS_URL});
        if let Some(settings) = settings {
            manifest["device_settings"] = settings;
        }
        manifest
    }

    fn var_local_names(scratch: &Scratch) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&scratch.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn hardening_off_touches_nothing_in_var_local_whatever_the_server_sends() {
        let var_local = Scratch::new("e2e-off");

        // The server asks for everything: nothing is created.
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(Some(
                serde_json::json!({"modern_reader": true, "freeze_experiments": true}),
            ))),
            _ => (200, b"{}".to_vec()),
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
            _ => (200, b"{}".to_vec()),
        });
        let fixture = Fixture::new("hard-off-revert", &server.url, false);
        fixture.run();
        assert_eq!(
            var_local_names(&var_local),
            vec!["ENABLE_KPPREADER", "kindleforeink_weblabs.json"]
        );
        assert_eq!(server.last_body("POST", STATUS_URL)["reader_mode"], "unknown");
    }

    #[test]
    fn hardening_on_without_device_settings_touches_nothing() {
        let var_local = Scratch::new("e2e-on-absent");
        fs::write(var_local.dir.join("ENABLE_KPPREADER"), b"").unwrap();

        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(None)),
            _ => (200, b"{}".to_vec()),
        });
        let fixture = Fixture::new("hard-on-absent", &server.url, true);
        fixture.run();

        // Not removed (an all-false default policy would have removed it).
        assert_eq!(var_local_names(&var_local), vec!["ENABLE_KPPREADER"]);
        assert_eq!(server.last_body("POST", STATUS_URL)["reader_mode"], "unknown");
    }

    #[test]
    fn hardening_on_with_device_settings_follows_the_server_policy() {
        let var_local = Scratch::new("e2e-on");
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(Some(
                serde_json::json!({"modern_reader": true, "freeze_experiments": false}),
            ))),
            _ => (200, b"{}".to_vec()),
        });
        let fixture = Fixture::new("hard-on", &server.url, true);
        fixture.run();

        assert!(var_local.dir.join("ENABLE_KPPREADER").exists());
        assert_eq!(server.last_body("POST", STATUS_URL)["reader_mode"], "kpp_pending");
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
    fn a_pass_proceeds_when_no_lock_file_can_be_opened() {
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(None)),
            _ => (200, b"{}".to_vec()),
        });
        let fixture = Fixture::new("lock-none", &server.url, false);
        let unopenable = vec![fixture.root.join("missing").join("kindled.lock")];
        let report = run_with_lock(&fixture.config, &unopenable).unwrap();
        assert!(!report.skipped_locked);
        assert_eq!(server.count("GET", "/api/v1/manifest"), 1);
    }

    #[test]
    fn an_unchanged_pass_does_not_rewrite_state() {
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(None)),
            _ => (200, b"{}".to_vec()),
        });
        let fixture = Fixture::new("no-rewrite", &server.url, false);
        let book = fixture.book("Book.azw3");
        fixture.track("a", &book);
        let backup = fixture.config.state_file.with_extension("json.bak");
        assert!(!backup.exists());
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
            _ => (200, b"{}".to_vec()),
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
        // No watermarks to compare against, so nothing is pushed.
        assert_eq!(server.count("PUT", ""), 0);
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
                _ => (200, b"{}".to_vec()),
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
            ("PUT", _) => put_reply(put_status.load(Ordering::SeqCst)),
            _ => (200, b"{}".to_vec()),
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

        // Push rejected: the old book and its sidecar stay; the verified
        // download waits as `.part`; state still points at the old file.
        let report = fixture.run();
        assert_eq!(report.downloaded, 0);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(fixture.names(), vec!["New.part", "Old.azw3", "Old.sdr", "Old.sdr.bak-5"]);
        assert!(old_sdr.join("position.mbp1").exists());
        assert_eq!(fixture.state().books["a"].path, old);
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 1);

        // Next pass the push goes through: only now is the old sidecar
        // (and its backup) removed — and the book is not downloaded again.
        put_status.store(200, Ordering::SeqCst);
        let report = fixture.run();
        assert_eq!(report.downloaded, 1);
        assert_eq!(report.pushed_states, 1);
        assert!(report.errors.is_empty());
        assert_eq!(fixture.names(), vec!["New.mobi"]);
        assert_eq!(server.count("GET", "/api/v1/books/a/file"), 1);
        let state = fixture.state();
        assert_eq!(state.books["a"].path, fixture.docs().join("New.mobi"));
        assert_eq!(state.books["a"].pushed_sdr_mtime, unpushed);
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
    fn a_pass_sweeps_stale_scratch_dirs_but_leaves_fresh_ones() {
        let server = TestServer::start(|request| match request.path.as_str() {
            "/api/v1/manifest" => json(settings_manifest(None)),
            _ => (200, b"{}".to_vec()),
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
}
