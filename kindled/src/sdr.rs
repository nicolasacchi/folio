//! `.sdr` sidecar handling: the Kindle stores reading position and
//! annotations in `<book>.sdr/` next to the book file. Bundles are tar.gz
//! archives of that directory, exchanged with the server.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;

/// `/x/Foo.azw3` -> `/x/Foo.sdr`
pub fn sdr_dir_for(book_path: &Path) -> PathBuf {
    book_path.with_extension("sdr")
}

/// Newest content mtime (unix seconds) of any file inside the sidecar,
/// or None when the directory is missing or empty.
pub fn latest_mtime(dir: &Path) -> Option<u64> {
    let mut newest = None;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let mtime = if path.is_dir() {
            latest_mtime(&path)
        } else {
            entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
        };
        if let Some(mtime) = mtime {
            newest = Some(newest.map_or(mtime, |n: u64| n.max(mtime)));
        }
    }
    newest
}

/// Tars and gzips the sidecar directory. Entry paths are relative to the
/// directory itself, so bundles restore cleanly next to any book file.
pub fn pack(dir: &Path) -> io::Result<Vec<u8>> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut archive = tar::Builder::new(encoder);
    archive.append_dir_all(".", dir)?;
    archive.into_inner()?.finish()
}

/// Restores a bundle into the sidecar directory, atomically. The bundle is
/// first validated (every entry must be a plain file/dir path that stays
/// inside the sidecar — see [`validate_bundle`]) and unpacked into a scratch
/// directory *beside* `dir` on the same filesystem; only once that fully
/// succeeds does the existing directory (if any) get moved to
/// `<dir>.bak-<unix-ts>` and the scratch directory get renamed into place.
/// A single `rename` is atomic on the same filesystem, so a reader (or a
/// process crash) never observes a half-unpacked sidecar, and any failure —
/// a corrupt/truncated bundle, a tar-slip entry, a mid-unpack I/O error —
/// leaves the existing sidecar completely untouched. The conflict policy is
/// latest-wins but never destroy local state without a backup.
pub fn unpack(bundle: &[u8], dir: &Path) -> io::Result<Option<PathBuf>> {
    validate_bundle(bundle).map_err(|error| {
        eprintln!("sdr unpack for {} rejected: {error}", dir.display());
        error
    })?;

    let parent = dir.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let scratch = scratch_path(dir);
    // A stale scratch dir from a previous killed attempt would collide.
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch)?;

    if let Err(error) = unpack_into(bundle, &scratch) {
        let _ = fs::remove_dir_all(&scratch);
        eprintln!(
            "sdr unpack for {} failed ({error}); leaving existing sidecar untouched",
            dir.display()
        );
        return Err(error);
    }

    let backup = if dir.exists() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let backup = dir.with_extension(format!("sdr{BACKUP_INFIX}{stamp}"));
        if let Err(error) = fs::rename(dir, &backup) {
            let _ = fs::remove_dir_all(&scratch);
            return Err(error);
        }
        Some(backup)
    } else {
        None
    };

    if let Err(error) = fs::rename(&scratch, dir) {
        // Put the original back so a failed swap doesn't lose it.
        if let Some(backup) = &backup {
            let _ = fs::rename(backup, dir);
        }
        let _ = fs::remove_dir_all(&scratch);
        return Err(error);
    }

    Ok(backup)
}

/// Infix of the backup directories [`unpack`] leaves beside a sidecar:
/// `<stem>.sdr` -> `<stem>.sdr.bak-<unix-secs>`.
const BACKUP_INFIX: &str = ".bak-";
/// Infix of [`unpack`]'s scratch directories:
/// `.<stem>.sdr.unpack-<pid>-<nanos>`.
const SCRATCH_INFIX: &str = ".unpack-";

fn is_ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// A real directory (never a symlink, never a file) — the only kind of
/// entry the cleanup below is allowed to remove.
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

/// Every `<sidecar-name>.bak-<digits>` directory sitting beside `sdr_dir`,
/// with its timestamp. Anchored on the exact name [`unpack`] generates for
/// THIS sidecar: the sidecar itself, another book's sidecar or backups, and
/// anything whose suffix isn't purely digits can never match.
fn backups_of(sdr_dir: &Path) -> Vec<(u64, PathBuf)> {
    let mut found = Vec::new();
    let Some(name) = sdr_dir.file_name().and_then(|n| n.to_str()) else {
        return found;
    };
    if !name.ends_with(".sdr") || name.len() <= ".sdr".len() {
        return found;
    }
    let Some(parent) = sdr_dir.parent() else {
        return found;
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return found;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(stamp) = file_name
            .to_str()
            .and_then(|n| n.strip_prefix(name))
            .and_then(|rest| rest.strip_prefix(BACKUP_INFIX))
            .filter(|stamp| is_ascii_digits(stamp))
            .and_then(|stamp| stamp.parse::<u64>().ok())
        else {
            continue;
        };
        let path = entry.path();
        if is_real_dir(&path) {
            found.push((stamp, path));
        }
    }
    found
}

/// Deletes every backup of `sdr_dir` except `keep` (the one a restore just
/// made), so repeated restores don't pile up copies on the userstore.
/// Keyed on the path, not the timestamp in the name: a Kindle clock that
/// jumped backwards must not get the fresh backup deleted in favour of an
/// older one. Returns how many were removed.
pub fn prune_backups(sdr_dir: &Path, keep: &Path) -> usize {
    let mut backups = backups_of(sdr_dir);
    backups.retain(|(_, path)| path != keep);
    remove_all(backups)
}

/// Deletes every backup of `sdr_dir` — for when the book itself is evicted.
pub fn remove_backups(sdr_dir: &Path) -> usize {
    remove_all(backups_of(sdr_dir))
}

fn remove_all(backups: Vec<(u64, PathBuf)>) -> usize {
    backups
        .into_iter()
        .filter(|(_, path)| fs::remove_dir_all(path).is_ok())
        .count()
}

/// `.<stem>.sdr.unpack-<pid>-<nanos>` — exactly what [`unpack`] names its
/// scratch directory, nothing looser.
fn is_scratch_name(name: &str) -> bool {
    let Some((head, tail)) = name.rsplit_once(SCRATCH_INFIX) else {
        return false;
    };
    let Some((pid, nanos)) = tail.split_once('-') else {
        return false;
    };
    head.starts_with('.')
        && head.ends_with(".sdr")
        && head.len() > ".sdr".len()
        && is_ascii_digits(pid)
        && is_ascii_digits(nanos)
}

/// Removes [`unpack`] scratch directories directly inside `dir` that a
/// killed process left behind. Only ones untouched for `max_age`, so a
/// restore in progress is never swept away. Returns how many were removed.
pub fn sweep_stale_scratch(dir: &Path, max_age: Duration) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        if !file_name.to_str().is_some_and(is_scratch_name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        // A clock that reads earlier than the mtime (elapsed error) counts
        // as "fresh": leave it.
        let stale = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > max_age);
        if stale && fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Where [`unpack`] stages a restore for `dir`: a hidden sibling named
/// `.<sidecar-name>.unpack-<pid>-<nanos>`. [`sweep_stale_scratch`] matches
/// exactly this shape.
fn scratch_path(dir: &Path) -> PathBuf {
    let parent = dir.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(
        ".{}{SCRATCH_INFIX}{}-{}",
        dir.file_name().and_then(|n| n.to_str()).unwrap_or("sdr"),
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos(),
    ))
}

fn unpack_into(bundle: &[u8], scratch: &Path) -> io::Result<()> {
    let mut archive = tar::Archive::new(GzDecoder::new(bundle));
    archive.unpack(scratch)
}

/// Pre-scans every entry in the bundle before extraction: rejects absolute
/// paths, any `..` component (tar-slip), and any symlink/hardlink entry
/// (a `.sdr` sidecar is plain files and directories only — a link entry has
/// no legitimate use here and, if followed later, could point outside the
/// sidecar). `tar` itself already skips `..`/absolute entries on unpack
/// (see its crate-level `# Security` docs), but that's "silently drop the
/// bad entry and keep going" — this is a fail-closed check that rejects the
/// whole bundle instead, before anything is written to disk.
fn validate_bundle(bundle: &[u8]) -> io::Result<()> {
    let mut archive = tar::Archive::new(GzDecoder::new(bundle));
    let entries = archive.entries()?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path()?;
        if !is_contained_relative_path(&path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bundle entry escapes the sidecar directory: {}", path.display()),
            ));
        }
        let kind = entry.header().entry_type();
        if kind.is_symlink() || kind.is_hard_link() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bundle contains an unexpected link entry: {}", path.display()),
            ));
        }
    }
    Ok(())
}

/// A relative path with no `..`/root/prefix component — i.e. one that,
/// joined onto any base directory, cannot climb above it.
fn is_contained_relative_path(path: &Path) -> bool {
    if path.is_absolute() {
        return false;
    }
    path.components()
        .all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kindled-sdr-{tag}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn maps_book_path_to_sdr_dir() {
        assert_eq!(
            sdr_dir_for(Path::new("/mnt/us/documents/PrivateCloud/Foo.azw3")),
            Path::new("/mnt/us/documents/PrivateCloud/Foo.sdr")
        );
    }

    #[test]
    fn packs_and_unpacks_a_sidecar_roundtrip() {
        let root = temp_dir("roundtrip");
        let sdr = root.join("Book.sdr");
        fs::create_dir_all(&sdr).unwrap();
        fs::write(sdr.join("Book.mbp1"), b"progress-bytes").unwrap();
        fs::write(sdr.join("Book.mbs"), b"more-state").unwrap();

        let bundle = pack(&sdr).unwrap();
        assert!(!bundle.is_empty());

        // Restore into a fresh location.
        let restored = root.join("Restored.sdr");
        let backup = unpack(&bundle, &restored).unwrap();
        assert!(backup.is_none());
        assert_eq!(fs::read(restored.join("Book.mbp1")).unwrap(), b"progress-bytes");
        assert_eq!(fs::read(restored.join("Book.mbs")).unwrap(), b"more-state");

        // Restoring over an existing dir backs it up first.
        fs::write(restored.join("local-only.txt"), b"x").unwrap();
        let backup = unpack(&bundle, &restored).unwrap().expect("backup created");
        assert!(backup.exists());
        assert!(fs::read(backup.join("local-only.txt")).is_ok());
        assert!(!restored.join("local-only.txt").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn latest_mtime_none_for_missing_dir() {
        assert_eq!(latest_mtime(Path::new("/nonexistent-sdr-dir")), None);
    }

    #[test]
    fn latest_mtime_sees_nested_files() {
        let root = temp_dir("mtime");
        let nested = root.join("inner");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("file.mbs"), b"x").unwrap();
        assert!(latest_mtime(&root).unwrap() > 0);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Builds a tar.gz with entries at exactly the raw names given, bypassing
    /// `tar::Header::set_path`'s own `..`/absolute-path validation (which a
    /// real attacker's tool — not this crate — would not apply either) so
    /// the test can exercise `validate_bundle`'s guard.
    fn build_raw_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for &(name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            let raw = header.as_old_mut();
            let name_bytes = name.as_bytes();
            raw.name[..name_bytes.len()].copy_from_slice(name_bytes);
            header.set_cksum();
            builder.append(&header, data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn tar_slip_parent_dir_entry_is_rejected_and_sidecar_untouched() {
        let root = temp_dir("tarslip-parent");
        let sdr = root.join("Book.sdr");
        fs::create_dir_all(&sdr).unwrap();
        fs::write(sdr.join("Book.mbp1"), b"original").unwrap();

        let malicious = build_raw_tar_gz(&[("../evil.txt", b"pwned")]);
        assert!(unpack(&malicious, &sdr).is_err());

        // Existing sidecar content is untouched, and nothing escaped into
        // the parent directory.
        assert_eq!(fs::read(sdr.join("Book.mbp1")).unwrap(), b"original");
        assert!(!root.join("evil.txt").exists());
        // No leftover scratch or backup directories.
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1); // just Book.sdr

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn tar_slip_absolute_path_entry_is_rejected() {
        let root = temp_dir("tarslip-abs");
        let sdr = root.join("Book.sdr");

        let malicious = build_raw_tar_gz(&[("/etc/evil.txt", b"pwned")]);
        assert!(unpack(&malicious, &sdr).is_err());
        assert!(!sdr.exists()); // never created

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn truncated_bundle_is_rejected_and_existing_sidecar_untouched() {
        let root = temp_dir("truncated");
        let sdr = root.join("Book.sdr");
        fs::create_dir_all(&sdr).unwrap();
        fs::write(sdr.join("Book.mbp1"), b"original").unwrap();

        let good = pack(&sdr).unwrap();
        let truncated = &good[..good.len() / 2];
        assert!(unpack(truncated, &sdr).is_err());

        // A corrupt/partial bundle must never touch the existing sidecar.
        assert_eq!(fs::read(sdr.join("Book.mbp1")).unwrap(), b"original");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1); // just Book.sdr

        fs::remove_dir_all(&root).unwrap();
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn dir_with_file(path: &Path) {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("data"), b"x").unwrap();
    }

    fn age_dir(path: &Path, age: Duration) {
        fs::File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    #[test]
    fn backup_names_match_what_unpack_generates() {
        // Guards the anchoring: if unpack's naming ever changes, this fails
        // instead of the cleanup silently matching nothing (or worse).
        let root = temp_dir("backup-name");
        let sdr = root.join("My.Book v2.sdr");
        dir_with_file(&sdr);
        let bundle = pack(&sdr).unwrap();
        let backup = unpack(&bundle, &sdr).unwrap().expect("backup created");

        let found = backups_of(&sdr);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, backup);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn prune_backups_keeps_the_named_backup_even_if_its_timestamp_is_older() {
        let root = temp_dir("prune-clock");
        let sdr = root.join("Book.sdr");
        for name in ["Book.sdr", "Book.sdr.bak-900", "Book.sdr.bak-100"] {
            dir_with_file(&root.join(name));
        }

        // The clock jumped backwards: the backup just made is bak-100.
        assert_eq!(prune_backups(&sdr, &root.join("Book.sdr.bak-100")), 1);
        assert_eq!(names_in(&root), vec!["Book.sdr", "Book.sdr.bak-100"]);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn prune_backups_keeps_only_the_newest_and_nothing_else_is_touched() {
        let root = temp_dir("prune");
        let sdr = root.join("Book.sdr");
        for name in [
            "Book.sdr",               // the live sidecar
            "Book.sdr.bak-100",       // old backup -> removed
            "Book.sdr.bak-300",       // newest backup -> kept
            "Book.sdr.bak-200",       // old backup -> removed
            "Book.sdr.bak-",          // no timestamp
            "Book.sdr.bak-12x",       // not purely digits
            "Book.sdr.bak-100.keep",  // trailing junk
            "Book.sdr.backup",        // different suffix
            "Book 2.sdr",             // another book's sidecar
            "Book 2.sdr.bak-50",      // another book's backup
            "Other.sdr.bak-1",        // another book's backup
            "xBook.sdr.bak-1",        // only a suffix match on our name
        ] {
            dir_with_file(&root.join(name));
        }
        fs::write(root.join("Book.azw3"), b"book").unwrap();
        // A plain FILE that happens to carry a backup name is not ours.
        fs::write(root.join("Book.sdr.bak-999"), b"user file").unwrap();

        assert_eq!(prune_backups(&sdr, &root.join("Book.sdr.bak-300")), 2);
        assert_eq!(
            names_in(&root),
            vec![
                "Book 2.sdr",
                "Book 2.sdr.bak-50",
                "Book.azw3",
                "Book.sdr",
                "Book.sdr.backup",
                "Book.sdr.bak-",
                "Book.sdr.bak-100.keep",
                "Book.sdr.bak-12x",
                "Book.sdr.bak-300",
                "Book.sdr.bak-999",
                "Other.sdr.bak-1",
                "xBook.sdr.bak-1",
            ]
        );
        // Idempotent: a second pass has nothing left to do.
        assert_eq!(prune_backups(&sdr, &root.join("Book.sdr.bak-300")), 0);
        assert!(sdr.join("data").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn remove_backups_takes_all_of_this_books_backups_only() {
        let root = temp_dir("remove-backups");
        let sdr = root.join("Book.sdr");
        for name in ["Book.sdr", "Book.sdr.bak-1", "Book.sdr.bak-2", "Book 2.sdr", "Book 2.sdr.bak-9"] {
            dir_with_file(&root.join(name));
        }

        assert_eq!(remove_backups(&sdr), 2);
        assert_eq!(names_in(&root), vec!["Book 2.sdr", "Book 2.sdr.bak-9", "Book.sdr"]);

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn backup_cleanup_never_follows_a_symlink() {
        let root = temp_dir("backup-symlink");
        let sdr = root.join("Book.sdr");
        dir_with_file(&sdr);
        let precious = root.join("precious");
        dir_with_file(&precious);
        std::os::unix::fs::symlink(&precious, root.join("Book.sdr.bak-5")).unwrap();

        assert_eq!(remove_backups(&sdr), 0);
        assert!(precious.join("data").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn backup_cleanup_ignores_paths_that_are_not_a_sidecar() {
        let root = temp_dir("backup-not-sdr");
        dir_with_file(&root.join("Book.azw3.bak-1"));
        dir_with_file(&root.join(".sdr.bak-1"));
        assert_eq!(remove_backups(&root.join("Book.azw3")), 0);
        assert_eq!(remove_backups(&root.join(".sdr")), 0);
        assert_eq!(remove_backups(Path::new("/")), 0);
        assert_eq!(names_in(&root), vec![".sdr.bak-1", "Book.azw3.bak-1"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn scratch_name_pattern_is_exact() {
        assert!(is_scratch_name(".Book.sdr.unpack-123-456789"));
        assert!(is_scratch_name(".My.Book v2.sdr.unpack-1-2"));

        assert!(!is_scratch_name("Book.sdr"));
        assert!(!is_scratch_name(".Book.sdr"));
        assert!(!is_scratch_name("Book.sdr.unpack-123-456")); // not hidden
        assert!(!is_scratch_name(".Book.sdr.unpack-123")); // one number only
        assert!(!is_scratch_name(".Book.sdr.unpack-abc-456"));
        assert!(!is_scratch_name(".Book.sdr.unpack-123-456.txt"));
        assert!(!is_scratch_name(".Book.unpack-123-456")); // not a sidecar
        assert!(!is_scratch_name(".sdr.unpack-123-456")); // empty stem
        assert!(!is_scratch_name(".Book.sdr.bak-123"));
        assert!(!is_scratch_name(".unpack-1-2"));
        assert!(!is_scratch_name(""));
    }

    #[test]
    fn sweep_removes_only_old_scratch_dirs() {
        let root = temp_dir("sweep");
        let hour = Duration::from_secs(3600);
        let old = hour * 2;

        let stale = root.join(".Book.sdr.unpack-11-22");
        let fresh = root.join(".Book.sdr.unpack-33-44");
        dir_with_file(&stale);
        dir_with_file(&fresh);
        age_dir(&stale, old);

        // Old, but none of these is a scratch dir of ours.
        for name in ["Book.sdr", "Book.sdr.bak-1", ".hidden", ".Book.unpack-1-2", "Book.sdr.unpack-1-2"] {
            let path = root.join(name);
            dir_with_file(&path);
            age_dir(&path, old);
        }
        fs::write(root.join("Book.azw3"), b"book").unwrap();
        // A plain file with a scratch name is left alone too.
        let file = root.join(".File.sdr.unpack-5-6");
        fs::write(&file, b"x").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(SystemTime::now() - old)
            .unwrap();

        assert_eq!(sweep_stale_scratch(&root, hour), 1);
        assert_eq!(
            names_in(&root),
            vec![
                ".Book.sdr.unpack-33-44",
                ".Book.unpack-1-2",
                ".File.sdr.unpack-5-6",
                ".hidden",
                "Book.azw3",
                "Book.sdr",
                "Book.sdr.bak-1",
                "Book.sdr.unpack-1-2",
            ]
        );
        assert!(root.join("Book.sdr").join("data").exists());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sweep_is_quiet_on_a_missing_dir() {
        assert_eq!(sweep_stale_scratch(Path::new("/nonexistent-kindled-docs"), Duration::ZERO), 0);
    }

    #[test]
    fn scratch_names_match_what_unpack_generates() {
        let scratch = scratch_path(Path::new("/docs/My.Book v2.sdr"));
        assert_eq!(scratch.parent(), Some(Path::new("/docs")));
        let name = scratch.file_name().unwrap().to_str().unwrap().to_string();
        assert!(is_scratch_name(&name));
    }
}
