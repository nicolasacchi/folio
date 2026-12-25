//! `.sdr` sidecar handling: the Kindle stores reading position and
//! annotations in `<book>.sdr/` next to the book file. Bundles are tar.gz
//! archives of that directory, exchanged with the server.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;

use crate::state;

/// `/x/Foo.azw3` -> `/x/Foo.sdr`
pub fn sdr_dir_for(book_path: &Path) -> PathBuf {
    book_path.with_extension("sdr")
}

/// A real sidecar is two levels deep; this is far beyond that and far below
/// any stack (the Home thread runs on 256 KiB).
const MAX_DEPTH: usize = 8;

/// The name under which kindled writes a new file into a sidecar, before it
/// takes the place of the old one (`state::rename_beside`: the two have to be
/// in one directory). It is no content of the sidecar. A cut can leave one:
/// it is not dated, packed or moved with the sidecar.
pub const PART_FILE: &str = ".kindled-part";

fn clear_part(dir: &Path) {
    let _ = fs::remove_file(dir.join(PART_FILE));
}

/// Newest content mtime (unix seconds) of any file inside the sidecar,
/// or None when the directory is missing or empty. Directories deeper than
/// `MAX_DEPTH` (a planted tree, a symlink loop) are not entered.
pub fn latest_mtime(dir: &Path) -> Option<u64> {
    latest_mtime_at(dir, 0)
}

fn latest_mtime_at(dir: &Path, depth: usize) -> Option<u64> {
    let mut newest = None;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        if entry.file_name() == PART_FILE {
            continue;
        }
        let path = entry.path();
        let mtime = if path.is_dir() {
            if depth >= MAX_DEPTH {
                None
            } else {
                latest_mtime_at(&path, depth + 1)
            }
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

/// A real directory with nothing in it. In a sidecar's place that is no
/// sidecar: the Kindle's indexer makes an empty `<stem>.sdr` beside every new
/// book, some seconds after the file arrives, before anybody has opened it.
pub fn is_empty_dir(path: &Path) -> bool {
    is_real_dir(path) && has_content(path).is_ok_and(|content| !content)
}

/// Writes the file `target` in one step: its bytes lie complete, on disk and
/// dated under [`PART_FILE`] beside it before one rename puts them in its
/// place. A cut leaves the old file or the new one, never a part of it.
pub fn replace_file(target: &Path, bytes: &[u8], date: Option<SystemTime>) -> io::Result<()> {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let part = dir.join(PART_FILE);
    let write = || {
        let mut file = state::create_nofollow(&part)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        if let Some(date) = date {
            // After the bytes: a later flush of them would move it again.
            state::set_file_time(&file, date)?;
        }
        drop(file);
        state::rename_beside(&part, target)
    };
    write().inspect_err(|_| clear_part(dir))?;
    sync_dir(dir);
    Ok(())
}

/// Is there anything in the directory `dir`, a [`PART_FILE`] apart?
pub fn has_content(dir: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        if entry?.file_name() != PART_FILE {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Takes such a directory out of the way. What has something in it stays,
/// also when that came in a moment ago.
pub fn clear_empty(path: &Path) {
    if is_empty_dir(path) {
        clear_part(path);
        let _ = fs::remove_dir(path);
    }
}

/// Moves the sidecar `from` to `to`, where at most an empty directory is.
///
/// The Kindle's userstore renames nothing into the documents folder that was
/// not made in there, file or directory, and says EXDEV: the folder has a
/// project of its own for its disk quota. What was made in it may leave and
/// come back. A sidecar that was made elsewhere is therefore copied
/// ([`copy_dir`]), after which it is one that was made there.
pub fn move_dir(from: &Path, to: &Path) -> io::Result<()> {
    clear_part(from);
    match rename_onto_empty(from, to) {
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => copy_dir(from, to),
        moved => moved,
    }
}

/// The empty directory is removed first, since not every filesystem renames a
/// directory over another, and again when the indexer makes one in between.
fn rename_onto_empty(from: &Path, to: &Path) -> io::Result<()> {
    clear_empty(to);
    let moved = rename_dir(from, to);
    if moved.is_ok() || !is_empty_dir(to) {
        return moved;
    }
    clear_empty(to);
    rename_dir(from, to)
}

fn rename_dir(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if birthplace::refuses(from, to) {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    }
    fs::rename(from, to)
}

fn create_dir(path: &Path) -> io::Result<()> {
    fs::create_dir(path)?;
    #[cfg(test)]
    birthplace::note(path)?;
    Ok(())
}

/// [`move_dir`] by a copy beside `to`, complete and on disk before it takes
/// its place. Then `from` goes in one step. A cut before the copy is in place
/// leaves a scratch directory ([`sweep_stale_scratch`]); one between the two
/// steps leaves the sidecar in both places, the same in each, which
/// `positions::settle` knows. On an error `from` is as it was and `to` is not
/// there.
fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    let scratch = scratch_path(to);
    let copied = create_dir(&scratch)
        .and_then(|()| copy_tree(from, &scratch, 0))
        .and_then(|()| sync_tree(&scratch))
        .and_then(|()| rename_onto_empty(&scratch, to));
    if copied.is_ok() {
        sync_dir(to.parent().unwrap_or_else(|| Path::new(".")));
    }
    let done = copied.and_then(|()| {
        discard(from).inspect_err(|_| {
            let _ = fs::rename(to, &scratch);
        })
    });
    if done.is_err() {
        let _ = fs::remove_dir_all(&scratch);
    }
    done
}

/// Copies plain files with their dates, and directories, into the directory
/// `to`. A link or anything else in there is an error, as for [`pack`].
fn copy_tree(from: &Path, to: &Path, depth: usize) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() && depth < MAX_DEPTH {
            create_dir(&target)?;
            copy_tree(&source, &target, depth + 1)?;
        } else if kind.is_file() {
            let mut file = open_nofollow(&source)?;
            let date = file.metadata()?.modified()?;
            let mut copy = state::create_nofollow(&target)?;
            io::copy(&mut file, &mut copy)?;
            // The date after the bytes: a later flush would move it again.
            copy.sync_all()?;
            state::set_file_time(&copy, date)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is no plain file; the sidecar is not copied", source.display()),
            ));
        }
    }
    Ok(())
}

fn open_nofollow(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)
}

/// Do two sidecars hold the same files with the same bytes? Anything but plain
/// files and directories in one of them, or a tree that is too deep, is "no".
pub fn same_content(one: &Path, other: &Path) -> io::Result<bool> {
    same_content_at(one, other, 0)
}

fn same_content_at(one: &Path, other: &Path, depth: usize) -> io::Result<bool> {
    let names = |dir: &Path| -> io::Result<std::collections::BTreeSet<_>> {
        fs::read_dir(dir)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .filter(|name| !name.as_ref().is_ok_and(|name| name == PART_FILE))
            .collect()
    };
    let listed = names(one)?;
    if listed != names(other)? {
        return Ok(false);
    }
    for name in listed {
        let (left, right) = (one.join(&name), other.join(&name));
        let (kind, twin) = (fs::symlink_metadata(&left)?, fs::symlink_metadata(&right)?);
        let same = if kind.is_dir() && twin.is_dir() && depth < MAX_DEPTH {
            same_content_at(&left, &right, depth + 1)?
        } else {
            kind.is_file()
                && twin.is_file()
                && kind.len() == twin.len()
                && fs::read(&left)? == fs::read(&right)?
        };
        if !same {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Where [`discard`] puts a sidecar before it deletes it. As a name under
/// `positions` it is no reader's.
fn discarded(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(".gone");
    dir.with_file_name(name)
}

/// Deletes a sidecar in one step: a cut never leaves a part of it in its
/// place. What is left under the other name goes with [`clear_discarded`].
pub fn discard(dir: &Path) -> io::Result<()> {
    clear_discarded(dir);
    fs::rename(dir, discarded(dir))?;
    clear_discarded(dir);
    Ok(())
}

/// Removes what a cut left of a [`discard`] of `dir`.
pub fn clear_discarded(dir: &Path) {
    let _ = fs::remove_dir_all(discarded(dir));
}

/// The tests run where a rename goes anywhere. This is the rule of the
/// Kindle's userstore for them: a directory made under a `positions` directory
/// carries a mark (the sticky bit, which moves with it and is not copied), and
/// is not renamed to a place outside.
#[cfg(test)]
pub(crate) mod birthplace {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const MARK: u32 = 0o1000;

    fn outside(path: &Path) -> bool {
        path.components().any(|part| part.as_os_str() == "positions")
    }

    pub(super) fn note(dir: &Path) -> io::Result<()> {
        if outside(dir) {
            mark(dir)?;
        }
        Ok(())
    }

    pub(crate) fn mark(dir: &Path) -> io::Result<()> {
        let mode = fs::metadata(dir)?.permissions().mode();
        fs::set_permissions(dir, fs::Permissions::from_mode(mode | MARK))
    }

    pub(crate) fn marked(dir: &Path) -> bool {
        fs::metadata(dir).is_ok_and(|meta| meta.permissions().mode() & MARK != 0)
    }

    pub(super) fn refuses(from: &Path, to: &Path) -> bool {
        marked(from) && !outside(to)
    }
}

/// Largest bundle the server accepts (and the largest one we upload or
/// fetch): 20 MiB.
pub const MAX_BUNDLE_BYTES: usize = 20 * 1024 * 1024;

/// Largest total size a restored bundle may declare, whatever the free space.
pub const MAX_UNPACKED_BYTES: u64 = 64 * 1024 * 1024;

/// Error planted in the encoder's output when the bundle outgrows its cap.
#[derive(Debug)]
struct CapExceeded;

impl std::fmt::Display for CapExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bundle larger than the cap")
    }
}

impl std::error::Error for CapExceeded {}

/// A `Vec` sink that refuses to grow past `cap` bytes.
struct CappedVec {
    buf: Vec<u8>,
    cap: usize,
}

impl io::Write for CappedVec {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len() + data.len() > self.cap {
            return Err(io::Error::other(CapExceeded));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The first symbolic link found anywhere inside `dir`, if any.
fn find_link(dir: &Path) -> Option<PathBuf> {
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let kind = fs::symlink_metadata(&path).ok()?.file_type();
        if kind.is_symlink() {
            return Some(path);
        }
        if kind.is_dir() {
            if let Some(found) = find_link(&path) {
                return Some(found);
            }
        }
    }
    None
}

/// Tars and gzips the sidecar directory. Entry paths are relative to the
/// directory itself, so bundles restore cleanly next to any book file.
/// `Ok(None)` means the compressed bundle would exceed `max_bytes`: packing
/// stops there, so memory use is bounded by the cap. The caller holds the
/// sidecar lock, so a [`PART_FILE`] is what a cut left, and goes.
pub fn pack(dir: &Path, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    clear_part(dir);
    if let Some(link) = find_link(dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is a link inside the sidecar; not uploading it", link.display()),
        ));
    }
    let encoder = GzEncoder::new(CappedVec { buf: Vec::new(), cap: max_bytes }, Compression::default());
    let mut archive = tar::Builder::new(encoder);
    // A link inside a sidecar is archived as a link, never followed: the
    // upload must not carry whatever a planted link points at.
    archive.follow_symlinks(false);
    let packed = archive
        .append_dir_all(".", dir)
        .and_then(|()| archive.into_inner())
        .and_then(|encoder| encoder.finish());
    match packed {
        Ok(sink) => Ok(Some(sink.buf)),
        Err(error) if error.get_ref().is_some_and(|inner| inner.is::<CapExceeded>()) => Ok(None),
        Err(error) => Err(error),
    }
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
#[cfg(test)]
pub fn unpack(bundle: &[u8], dir: &Path) -> io::Result<Option<PathBuf>> {
    unpack_limited(bundle, dir, MAX_UNPACKED_BYTES)
}

/// [`unpack`], refusing a bundle that declares more than `max_unpacked`
/// bytes in total (the caller passes the free space minus its reserve).
pub fn unpack_limited(
    bundle: &[u8],
    dir: &Path,
    max_unpacked: u64,
) -> io::Result<Option<PathBuf>> {
    unpack_prepared(bundle, dir, dir, max_unpacked, &|_| Ok(()))
}

/// [`unpack_limited`], with `prepare` run on the unpacked files before they
/// become the sidecar. When it fails, nothing of the bundle stays. The files
/// are on disk before the rename: a sidecar that was there may go right after
/// it, and a power cut must not leave empty files as the only copy.
///
/// The files are unpacked beside `live`, the book's sidecar, which is `dir`
/// itself unless `dir` is a reader's place under `positions`: a sidecar that
/// is made there could not be renamed back beside the book ([`move_dir`]).
pub fn unpack_prepared(
    bundle: &[u8],
    dir: &Path,
    live: &Path,
    max_unpacked: u64,
    prepare: &dyn Fn(&Path) -> io::Result<()>,
) -> io::Result<Option<PathBuf>> {
    validate_bundle(bundle, max_unpacked).map_err(|error| {
        logln!("sdr unpack for {} rejected: {error}", dir.display());
        error
    })?;

    // Never `create_dir_all`: if the userstore went away since the caller
    // looked, that would rebuild DOCUMENT_DIR on whatever lies under the
    // mount point. The parent is the folder the book lives in; it exists or
    // there is nothing to restore next to.
    let parent = dir.parent().unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} does not exist; not creating it", parent.display()),
        ));
    }
    let scratch = scratch_path(live);
    // A stale scratch dir from a previous killed attempt would collide.
    let _ = fs::remove_dir_all(&scratch);
    create_dir(&scratch)?;

    if let Err(error) =
        // Once more after `prepare`, for the names and dates it gave. The
        // bytes go first, so that no later flush of them moves a date.
        unpack_into(bundle, &scratch, max_unpacked)
            .and_then(|()| sync_tree(&scratch))
            .and_then(|()| prepare(&scratch))
            .and_then(|()| sync_tree(&scratch))
    {
        let _ = fs::remove_dir_all(&scratch);
        logln!(
            "sdr unpack for {} failed ({error}); leaving existing sidecar untouched",
            dir.display()
        );
        return Err(error);
    }

    let backup = if dir.exists() && !is_empty_dir(dir) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let backup = dir.with_extension(format!("sdr{BACKUP_INFIX}{stamp}"));
        if let Err(error) = move_dir(dir, &backup) {
            let _ = fs::remove_dir_all(&scratch);
            return Err(error);
        }
        Some(backup)
    } else {
        None
    };

    if let Err(error) = move_dir(&scratch, dir) {
        // Put the original back so a failed swap doesn't lose it.
        if let Some(backup) = &backup {
            let _ = move_dir(backup, dir);
        }
        let _ = fs::remove_dir_all(&scratch);
        return Err(error);
    }
    sync_dir(parent);

    Ok(backup)
}

/// Every file under `dir` is on disk after this, and its directories too.
fn sync_tree(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_tree(&entry.path())?;
        } else {
            fs::File::open(entry.path())?.sync_all()?;
        }
    }
    sync_dir(dir);
    Ok(())
}

/// The names in `dir`. Not every filesystem can do this for a directory, and
/// one that cannot writes them with the files.
pub(crate) fn sync_dir(dir: &Path) {
    let _ = fs::File::open(dir).and_then(|dir| dir.sync_all());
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

/// How much of the decompressed stream is ever read: the budget plus room
/// for tar's own headers and padding. A gzip bomb is cut off here, during
/// the scan as much as during the unpack.
fn read_limit(max_unpacked: u64) -> u64 {
    max_unpacked.saturating_mul(2).saturating_add(1024 * 1024)
}

fn open_archive(bundle: &[u8], max_unpacked: u64) -> tar::Archive<io::Take<GzDecoder<&[u8]>>> {
    tar::Archive::new(GzDecoder::new(bundle).take(read_limit(max_unpacked)))
}

/// Extracts entry by entry (each already vetted by [`validate_bundle`]),
/// counting the bytes the entries really carry and stopping past the budget
/// — the budget is enforced while writing, not only by the pre-scan.
fn unpack_into(bundle: &[u8], scratch: &Path, max_unpacked: u64) -> io::Result<()> {
    let mut archive = open_archive(bundle, max_unpacked);
    let mut written: u64 = 0;
    for entry in archive.entries()? {
        let mut entry = entry?;
        written = written.saturating_add(entry.size());
        if written > max_unpacked {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bundle carries more than {max_unpacked} bytes uncompressed"),
            ));
        }
        if !entry.unpack_in(scratch)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bundle entry would land outside the sidecar directory",
            ));
        }
    }
    Ok(())
}

/// Pre-scans every entry in the bundle before extraction: rejects a total
/// size over `max_unpacked` (the EFFECTIVE size — a PAX `size` record
/// overrides the ustar field, and tar extracts by the former), absolute
/// paths, any `..` component (tar-slip), and anything that is not a plain
/// file or directory: a `.sdr` sidecar has no legitimate use for links,
/// devices or sparse files. `tar` itself already skips `..`/absolute
/// entries on unpack (see its crate-level `# Security` docs), but that's
/// "silently drop the bad entry and keep going" — this is a fail-closed
/// check that rejects the whole bundle instead, before anything is written
/// to disk. Returns the bytes it declares.
fn validate_bundle(bundle: &[u8], max_unpacked: u64) -> io::Result<u64> {
    let mut archive = open_archive(bundle, max_unpacked);
    let entries = archive.entries()?;
    let mut declared: u64 = 0;
    for entry in entries {
        let entry = entry?;
        declared = declared.saturating_add(entry.size());
        if declared > max_unpacked {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bundle declares more than {max_unpacked} bytes uncompressed"),
            ));
        }
        let path = entry.path()?;
        if !is_contained_relative_path(&path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bundle entry escapes the sidecar directory: {}", path.display()),
            ));
        }
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir() || kind.is_contiguous()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bundle contains an unexpected entry type: {}", path.display()),
            ));
        }
    }
    Ok(declared)
}

/// How many bytes `bundle` unpacks to. An error is the bundle's own fault,
/// whatever this Kindle has room for: it is damaged, over
/// [`MAX_UNPACKED_BYTES`], or holds what no sidecar holds.
pub fn unpacked_size(bundle: &[u8]) -> io::Result<u64> {
    validate_bundle(bundle, MAX_UNPACKED_BYTES)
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
    fn a_file_that_cannot_be_brought_to_disk_leaves_the_sidecar_as_it_was() {
        use std::os::unix::fs::PermissionsExt;
        // Root opens a file whatever its mode says.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = temp_dir("sync");
        let sdr = root.join("Book.sdr");
        fs::create_dir_all(sdr.join("deep")).unwrap();
        fs::write(sdr.join("deep/Book.azw3r"), b"theirs").unwrap();
        let bundle = pack(&sdr, MAX_BUNDLE_BYTES).unwrap().unwrap();
        fs::write(sdr.join("deep/Book.azw3r"), b"ours").unwrap();
        let unpacked = unpack_prepared(&bundle, &sdr, &sdr, MAX_UNPACKED_BYTES, &|files| {
            // Out of reach for the sync that has to come before the rename.
            fs::set_permissions(files.join("deep/Book.azw3r"), fs::Permissions::from_mode(0o000))
        });
        assert_eq!(unpacked.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(sdr.join("deep/Book.azw3r")).unwrap(), b"ours");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1, "no scratch and no backup");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_empty_folder_the_indexer_made_gives_way_to_a_sidecar_and_is_no_backup() {
        let root = temp_dir("indexer");
        let (sdr, new) = (root.join("Book.sdr"), root.join("New.sdr"));
        fs::create_dir_all(&sdr).unwrap();
        fs::write(sdr.join("Book.azw3f"), b"page").unwrap();
        let bundle = pack(&sdr, MAX_BUNDLE_BYTES).unwrap().unwrap();
        for early in [true, false] {
            if early {
                fs::create_dir(&new).unwrap();
            }
            let backup = unpack_prepared(&bundle, &new, &new, MAX_UNPACKED_BYTES, &|_| {
                // Or it is made while the bundle is being unpacked.
                if early { Ok(()) } else { fs::create_dir(&new) }
            });
            assert_eq!(backup.unwrap(), None);
            assert_eq!(fs::read(new.join("Book.azw3f")).unwrap(), b"page");
            fs::remove_dir_all(&new).unwrap();
        }
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

        // Something in it is a sidecar, which nothing is moved onto.
        fs::create_dir(&new).unwrap();
        fs::write(new.join("Book.azw3r"), b"highlights").unwrap();
        assert!(move_dir(&sdr, &new).is_err());
        assert!(sdr.join("Book.azw3f").exists() && new.join("Book.azw3r").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_part_a_cut_left_in_a_sidecar_is_never_taken_for_its_content() {
        let root = temp_dir("part");
        let (sdr, moved) = (root.join("Book.sdr"), root.join("2"));
        fs::create_dir(&sdr).unwrap();
        fs::write(sdr.join(PART_FILE), b"half a page").unwrap();
        // Alone it does not make the folder a sidecar.
        assert_eq!(latest_mtime(&sdr), None);
        assert!(is_empty_dir(&sdr));
        clear_empty(&sdr);
        assert!(!sdr.exists());

        fs::create_dir(&sdr).unwrap();
        let old = SystemTime::now() - Duration::from_secs(3600);
        fs::write(sdr.join("Book.azw3f"), b"page").unwrap();
        fs::File::options().write(true).open(sdr.join("Book.azw3f")).unwrap().set_modified(old).unwrap();
        let dated = latest_mtime(&sdr);
        fs::write(sdr.join(PART_FILE), b"half a page").unwrap();
        assert_eq!(latest_mtime(&sdr), dated);
        move_dir(&sdr, &moved).unwrap();
        assert!(!moved.join(PART_FILE).exists());
        fs::write(moved.join(PART_FILE), b"half a page").unwrap();
        let bundle = pack(&moved, MAX_BUNDLE_BYTES).unwrap().unwrap();
        unpack(&bundle, &sdr).unwrap();
        let names: Vec<_> = fs::read_dir(&sdr).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, ["Book.azw3f"]);
        fs::remove_dir_all(&root).unwrap();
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

        let bundle = pack(&sdr, MAX_BUNDLE_BYTES).unwrap().unwrap();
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

    #[test]
    fn latest_mtime_does_not_follow_a_deep_tree_or_a_symlink_loop() {
        let root = temp_dir("mtime-deep");
        // 200 levels, a file only at the bottom: past the depth limit, so unseen.
        let mut deep = root.clone();
        for _ in 0..200 {
            deep = deep.join("d");
        }
        // Path length limits may stop the build early; whatever exists is fine.
        let _ = fs::create_dir_all(&deep);
        let _ = fs::write(deep.join("file.mbs"), b"x");
        assert_eq!(latest_mtime(&root), None);
        // A symlink loop terminates too.
        let looped = temp_dir("mtime-loop");
        std::os::unix::fs::symlink(&looped, looped.join("self")).unwrap();
        assert_eq!(latest_mtime(&looped), None);
        // A file within the limit is still found.
        fs::write(looped.join("a.mbs"), b"x").unwrap();
        assert!(latest_mtime(&looped).unwrap() > 0);
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&looped).unwrap();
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
    fn link_entries_in_a_bundle_are_rejected_and_the_sidecar_is_untouched() {
        for (tag, kind) in [("symlink", tar::EntryType::Symlink), ("hardlink", tar::EntryType::Link)] {
            let root = temp_dir(&format!("tar-{tag}"));
            let sdr = root.join("Book.sdr");
            fs::create_dir_all(&sdr).unwrap();
            fs::write(sdr.join("Book.mbp1"), b"original").unwrap();

            let encoder = GzEncoder::new(Vec::new(), Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(0);
            header.set_mode(0o644);
            builder.append_link(&mut header, "link", "/etc/passwd").unwrap();
            let bundle = builder.into_inner().unwrap().finish().unwrap();

            let error = unpack(&bundle, &sdr).unwrap_err();
            assert!(error.to_string().contains("unexpected entry type"), "{tag}: {error}");
            assert_eq!(fs::read(sdr.join("Book.mbp1")).unwrap(), b"original");
            assert_eq!(fs::read_dir(&root).unwrap().count(), 1, "{tag}: leftovers");
            fs::remove_dir_all(&root).unwrap();
        }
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

        let good = pack(&sdr, MAX_BUNDLE_BYTES).unwrap().unwrap();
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
        let bundle = pack(&sdr, MAX_BUNDLE_BYTES).unwrap().unwrap();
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

    #[test]
    fn pack_stops_at_its_cap_instead_of_buffering_everything() {
        let root = temp_dir("pack-cap");
        let sdr = root.join("Big.sdr");
        fs::create_dir_all(&sdr).unwrap();
        // Incompressible-ish bytes so the compressed size stays large.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let noise: Vec<u8> = (0..200_000)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 24) as u8
            })
            .collect();
        fs::write(sdr.join("Big.mbs"), &noise).unwrap();

        assert!(pack(&sdr, 10_000).unwrap().is_none());
        let bundle = pack(&sdr, MAX_BUNDLE_BYTES).unwrap().expect("fits");
        assert!(bundle.len() > 10_000);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unpack_refuses_a_bundle_declaring_more_than_the_limit() {
        let root = temp_dir("unpack-limit");
        let sdr = root.join("Book.sdr");
        fs::create_dir_all(&sdr).unwrap();
        fs::write(sdr.join("Book.mbs"), vec![0u8; 100_000]).unwrap(); // compresses to ~nothing
        let bundle = pack(&sdr, MAX_BUNDLE_BYTES).unwrap().unwrap();
        assert!(bundle.len() < 10_000);

        let target = root.join("Restored.sdr");
        let error = unpack_limited(&bundle, &target, 50_000).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!target.exists(), "nothing is written for a refused bundle");
        assert!(unpack_limited(&bundle, &target, 200_000).is_ok());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unpack_never_builds_a_missing_parent_tree() {
        // The userstore went away between the caller's check and the unpack:
        // only the mount point is left. Nothing may be created beneath it.
        let root = temp_dir("unpack-no-parent");
        let sdr = root.join("source.sdr");
        fs::create_dir_all(&sdr).unwrap();
        fs::write(sdr.join("Book.mbs"), b"x").unwrap();
        let bundle = pack(&sdr, MAX_BUNDLE_BYTES).unwrap().unwrap();

        let target = root.join("documents").join("PrivateCloud").join("Book.sdr");
        let error = unpack_limited(&bundle, &target, MAX_UNPACKED_BYTES).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!root.join("documents").exists(), "no directory may be created");
        fs::remove_dir_all(&root).unwrap();
    }

    /// A tar.gz whose single entry says `size 0` in its ustar header but
    /// carries a PAX `size` record of `pax_size` bytes, followed by that many
    /// zero bytes: tar extracts by the PAX size.
    fn pax_size_bundle(pax_size: usize) -> Vec<u8> {
        use std::io::Write;
        let mut builder = tar::Builder::new(Vec::new());
        builder
            .append_pax_extensions([("size", pax_size.to_string().as_bytes())])
            .unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_path("big.bin").unwrap();
        header.set_size(0);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder.append(&header, io::empty()).unwrap();
        builder.get_mut().write_all(&vec![0u8; pax_size]).unwrap();
        let tar_bytes = builder.into_inner().unwrap();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&tar_bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn a_pax_size_record_cannot_smuggle_past_the_unpack_budget() {
        let root = temp_dir("unpack-pax");
        let bundle = pax_size_bundle(1024 * 1024);
        let target = root.join("Book.sdr");

        let error = unpack_limited(&bundle, &target, 1024).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        assert!(!target.exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0, "no scratch dir left behind");
        // The same bundle is fine with a budget that covers it.
        assert!(unpack_limited(&bundle, &target, 2 * 1024 * 1024).is_ok());
        assert_eq!(fs::metadata(target.join("big.bin")).unwrap().len(), 1024 * 1024);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_sidecar_with_a_link_in_it_is_not_packed() {
        let root = temp_dir("pack-link");
        let sdr = root.join("Book.sdr");
        fs::create_dir_all(&sdr).unwrap();
        fs::write(root.join("secret.txt"), b"not a sidecar file").unwrap();
        std::os::unix::fs::symlink(root.join("secret.txt"), sdr.join("planted")).unwrap();
        assert!(pack(&sdr, MAX_BUNDLE_BYTES).is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
