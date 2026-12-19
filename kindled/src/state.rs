//! Local sync state, persisted as JSON next to the config. Writes are
//! atomic (tmp + fsync + rename) because the Kindle can lose power
//! mid-write.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// Keyed by the server's book public id.
    #[serde(default)]
    pub books: HashMap<String, BookState>,
    /// Unix mtime of the My Clippings.txt we last uploaded.
    #[serde(default)]
    pub clippings_pushed_mtime: u64,
    /// LEGACY (kindled <= 0.3.0 kept the firmware fingerprint here). It is
    /// only read, once, to migrate it into `firmware.accepted` (see
    /// `read_firmware_file`); nothing writes it any more and it disappears
    /// from the next save after the migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct BookState {
    /// Absolute path of the downloaded book file.
    pub path: PathBuf,
    pub sha256: String,
    /// Unix mtime of the newest local `.sdr` content we pushed.
    #[serde(default)]
    pub pushed_sdr_mtime: u64,
    /// Server bundle mtime we last applied locally.
    #[serde(default)]
    pub applied_sdr_mtime: u64,
    /// Thumbnail we installed into the firmware cache (name + size, so a
    /// scanner-regenerated placeholder is detected by the size change).
    #[serde(default)]
    pub thumbnail_filename: Option<String>,
    #[serde(default)]
    pub thumbnail_size: u64,
    /// Sidecar mtime whose upload the server definitively refused (a 4xx
    /// other than 404/408/429, or a bundle over the client-side cap). Not
    /// retried until the sidecar changes again. 0 = none.
    #[serde(default)]
    pub rejected_sdr_mtime: u64,
    /// The refusal above was our own size cap (reported as `too_large`).
    #[serde(default)]
    pub rejected_too_large: bool,
    /// The last complete, successful pass found this book in neither the
    /// manifest's items nor its removals. Orphans are reported to the
    /// server and left alone: no fast-poll wake-ups, and their files are
    /// never deleted automatically.
    #[serde(default)]
    pub orphan: bool,
}

impl State {
    /// Loads sync state, falling back through primary -> backup -> default
    /// so a corrupt or truncated `state.json` (e.g. power loss mid-write on
    /// an older kindled that didn't keep a `.bak`, or filesystem
    /// corruption) doesn't silently forget every downloaded book and
    /// un-acked removal. Any fallback below the primary file is loud on
    /// stderr, since it means the daemon is about to re-check/re-download
    /// books it thinks it already has, or retry removals it may have
    /// already applied.
    pub fn load(path: &Path) -> State {
        Self::load_checked(path).0
    }

    /// The primary file only: no backup fallback, no stderr noise. For the
    /// read-only commands (`doctor`).
    pub fn read_quiet(path: &Path) -> Option<State> {
        Self::try_load(path).ok()
    }

    /// `load`, plus whether the state came straight from the primary file.
    /// `false` (backup or blank fallback) tells the caller that what it
    /// holds is NOT what `state.json` contains, so it must be saved.
    pub fn load_checked(path: &Path) -> (State, bool) {
        match Self::try_load(path) {
            Ok(state) => return (state, true),
            Err(error) => {
                logln!(
                    "WARNING: state file {} is missing or corrupt ({error}); trying backup",
                    path.display()
                );
            }
        }

        let backup = backup_path(path);
        match Self::try_load(&backup) {
            Ok(state) => {
                logln!("WARNING: recovered sync state from backup {}", backup.display());
                (state, false)
            }
            Err(error) => {
                logln!(
                    "WARNING: backup state file {} is also missing or corrupt ({error}); \
                     starting from a blank state (books will be re-checked and any \
                     un-acked removals retried)",
                    backup.display()
                );
                (State::default(), false)
            }
        }
    }

    fn try_load(path: &Path) -> Result<State, String> {
        let bytes = fs::read(path).map_err(|e| e.to_string())?;
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    }

    /// Writes the new state via a temp file + atomic rename (the Kindle can
    /// lose power mid-write). The temp file is fsynced before the rename —
    /// without that the rename can reach the disk before the data does and
    /// a power cut leaves an empty `state.json`. Before the swap, the file
    /// that's about to be replaced is copied to `state.json.bak`, so a bad
    /// save still leaves the previous, known-good generation on disk for
    /// `load` to fall back to. A primary that no longer parses is NOT
    /// copied: it would overwrite the one good generation `load` just
    /// recovered from.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        // No `create_dir_all`: the base directory is created by `kindled
        // init` only. If it is gone (userstore not mounted) the save fails
        // instead of building a tree on the rootfs.
        if Self::try_load(path).is_ok() {
            let backup = backup_path(path);
            if let Err(error) = fs::copy(path, &backup) {
                logln!(
                    "WARNING: could not refresh state backup {}: {error}",
                    backup.display()
                );
            }
        }

        let tmp = path.with_extension("json.tmp");
        let mut file = create_nofollow(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    }
}

/// Creates (or truncates) `path` for writing without following a symbolic
/// link at that name: a planted link must not get our bytes written through
/// it to whatever it points at. Used for every temp file the daemon writes
/// on the userstore.
pub fn create_nofollow(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// The firmware fingerprint lives in its own file next to the config, so
/// losing or rewriting `state.json` cannot silently re-record it.
pub const FIRMWARE_FILE: &str = "firmware.accepted";

/// `Ok(None)`: no such file. `Err`: it exists but cannot be trusted (a
/// symlink, unreadable, empty, not UTF-8) — callers fail closed.
pub fn read_firmware_file(path: &Path) -> Result<Option<String>, String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{} is unreadable ({error})", path.display())),
    };
    let mut text = String::new();
    // A fingerprint is one short line; never slurp an arbitrary file.
    (&mut file)
        .take(4096)
        .read_to_string(&mut text)
        .map_err(|error| format!("{} is unreadable ({error})", path.display()))?;
    // Only the line terminator goes: the value must round-trip exactly (a
    // firmware string ending in a space is compared as written). A line of
    // nothing but whitespace is still "empty".
    match text.lines().next().filter(|line| !line.trim().is_empty()) {
        Some(line) => Ok(Some(line.to_string())),
        None => Err(format!("{} is empty", path.display())),
    }
}

/// Writes the fingerprint atomically (temp file in the same directory,
/// `O_NOFOLLOW`, fsync, rename). Never creates a directory: a missing base
/// directory is an error, not a reason to build one.
pub fn write_firmware_file(path: &Path, firmware: &str) -> io::Result<()> {
    let tmp = path.with_extension("accepted.tmp");
    let mut file = create_nofollow(&tmp)?;
    file.write_all(firmware.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)
}

fn backup_path(path: &Path) -> PathBuf {
    path.with_extension("json.bak")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_through_disk() {
        let dir = std::env::temp_dir().join(format!("kindled-state-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");

        let mut state = State::default();
        state.books.insert(
            "abc".into(),
            BookState {
                path: PathBuf::from("/mnt/us/documents/PrivateCloud/x.azw3"),
                sha256: "ff".into(),
                pushed_sdr_mtime: 5,
                applied_sdr_mtime: 0,
                ..Default::default()
            },
        );
        state.save(&path).unwrap();

        let loaded = State::load(&path);
        assert_eq!(loaded.books["abc"].pushed_sdr_mtime, 5);
        assert_eq!(loaded.books["abc"].sha256, "ff");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_or_corrupt_file_yields_default() {
        assert!(State::load(Path::new("/nonexistent/state.json")).books.is_empty());
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kindled-state-{tag}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn corrupt_primary_falls_back_to_backup() {
        let dir = temp_dir("corrupt-primary");
        let path = dir.join("state.json");
        let backup = backup_path(&path);

        let good = State { clippings_pushed_mtime: 7, ..Default::default() };
        fs::write(&backup, serde_json::to_vec_pretty(&good).unwrap()).unwrap();
        fs::write(&path, b"{ not valid json at all").unwrap();

        let loaded = State::load(&path);
        assert_eq!(loaded.clippings_pushed_mtime, 7);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn both_primary_and_backup_corrupt_yields_default() {
        let dir = temp_dir("both-corrupt");
        let path = dir.join("state.json");
        let backup = backup_path(&path);

        fs::write(&path, b"not json").unwrap();
        fs::write(&backup, b"also not json").unwrap();

        let loaded = State::load(&path);
        assert!(loaded.books.is_empty());
        assert_eq!(loaded.clippings_pushed_mtime, 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn normal_save_keeps_a_backup_of_the_previous_generation() {
        let dir = temp_dir("keeps-backup");
        let path = dir.join("state.json");
        let backup = backup_path(&path);

        let mut state = State { clippings_pushed_mtime: 1, ..Default::default() };
        state.save(&path).unwrap();
        assert!(!backup.exists()); // nothing to back up yet on the first save

        state.clippings_pushed_mtime = 2;
        state.save(&path).unwrap();
        assert!(backup.exists());

        // The backup holds the *previous* generation, the primary the new one.
        assert_eq!(State::load(&path).clippings_pushed_mtime, 2);
        assert_eq!(State::try_load(&backup).unwrap().clippings_pushed_mtime, 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_does_not_overwrite_the_backup_with_a_corrupt_primary() {
        let dir = temp_dir("corrupt-not-copied");
        let path = dir.join("state.json");
        let backup = backup_path(&path);

        let good = State { clippings_pushed_mtime: 7, ..Default::default() };
        fs::write(&backup, serde_json::to_vec_pretty(&good).unwrap()).unwrap();
        fs::write(&path, b"{ truncated").unwrap();

        let mut recovered = State::load(&path);
        recovered.clippings_pushed_mtime = 8;
        recovered.save(&path).unwrap();

        // The good generation survived the save; the primary is the new one.
        assert_eq!(State::try_load(&backup).unwrap().clippings_pushed_mtime, 7);
        assert_eq!(State::try_load(&path).unwrap().clippings_pushed_mtime, 8);
        assert!(!path.with_extension("json.tmp").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_never_creates_a_missing_base_directory() {
        let dir = temp_dir("no-mkdir");
        let base = dir.join("privatecloud-not-mounted");
        let path = base.join("state.json");
        assert!(State::default().save(&path).is_err());
        assert!(!base.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_fingerprint_file_roundtrips_and_never_creates_a_directory() {
        let dir = temp_dir("fp-file");
        let path = dir.join(FIRMWARE_FILE);
        assert_eq!(read_firmware_file(&path), Ok(None));
        write_firmware_file(&path, "Kindle 5.19.2").unwrap();
        assert_eq!(read_firmware_file(&path), Ok(Some("Kindle 5.19.2".into())));
        assert!(!dir.join("firmware.accepted.tmp").exists());
        write_firmware_file(&path, "Kindle 5.20.0").unwrap();
        assert_eq!(read_firmware_file(&path), Ok(Some("Kindle 5.20.0".into())));

        // No parent: an error, and nothing is built.
        let missing = dir.join("not-mounted").join(FIRMWARE_FILE);
        assert!(write_firmware_file(&missing, "x").is_err());
        assert!(!dir.join("not-mounted").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_symlinked_or_empty_fingerprint_file_is_an_error_not_an_absence() {
        let dir = temp_dir("fp-symlink");
        let target = dir.join("elsewhere");
        fs::write(&target, "Kindle 9.9\n").unwrap();
        let path = dir.join(FIRMWARE_FILE);
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(read_firmware_file(&path).is_err());
        // Writing replaces the link itself and never writes through it.
        write_firmware_file(&path, "Kindle 5.19.2").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "Kindle 9.9\n");
        assert_eq!(read_firmware_file(&path), Ok(Some("Kindle 5.19.2".into())));

        fs::write(&path, "\n  \n").unwrap();
        assert!(read_firmware_file(&path).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_legacy_firmware_field_is_read_but_no_longer_written() {
        let dir = temp_dir("fp-legacy");
        let path = dir.join("state.json");
        fs::write(&path, br#"{"books":{}, "firmware": "Kindle 5.19.2"}"#).unwrap();
        let state = State::load(&path);
        assert_eq!(state.firmware.as_deref(), Some("Kindle 5.19.2"));
        State { firmware: None, ..state }.save(&path).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("firmware"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn firmware_fingerprint_roundtrips_and_old_files_lack_it() {
        let dir = temp_dir("fingerprint");
        let path = dir.join("state.json");
        fs::write(&path, br#"{"books":{}, "clippings_pushed_mtime": 3}"#).unwrap();
        assert_eq!(State::load(&path).firmware, None);

        let state = State { firmware: Some("Kindle 5.19.2".into()), ..Default::default() };
        state.save(&path).unwrap();
        assert_eq!(State::load(&path).firmware.as_deref(), Some("Kindle 5.19.2"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_fingerprint_with_a_trailing_space_round_trips_exactly() {
        let dir = std::env::temp_dir().join(format!("kindled-fwspace-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("firmware.accepted");
        write_firmware_file(&path, "Kindle 5.19.2 ").unwrap();
        assert_eq!(read_firmware_file(&path).unwrap().as_deref(), Some("Kindle 5.19.2 "));
        // A whitespace-only first line is still an empty file.
        fs::write(&path, b"  \n").unwrap();
        assert!(read_firmware_file(&path).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
