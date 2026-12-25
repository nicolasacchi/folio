//! Reader positions: one sidecar per reader per book (`POSITIONS=1`).
//!
//! The Kindle keeps ONE `<stem>.sdr` beside a book: the page it was left on,
//! its highlights and its notes. With several readers on one Kindle (reader
//! profiles) that is one bookmark for everybody. With reader positions each
//! reader has their own: the sidecar beside the book (the *live* one) belongs
//! to the reader who opened the book last from Folio Home, its *holder*, and
//! every other reader's sidecar is put aside, whole, under the base directory:
//!
//! ```text
//! <base>/positions/<book id>/slot.json      who holds the live sidecar
//! <base>/positions/<book id>/<reader id>/   that reader's sidecar, put aside
//!                                           (what was inside <stem>.sdr)
//! ```
//!
//! A book nobody has opened from Folio Home since reader positions were
//! switched on has no directory here and no holder: its live sidecar is its
//! owner's (a shared book's is nobody's until somebody opens it).
//!
//! This module holds the layout, the read side and the only code that moves
//! a sidecar between the two places:
//!
//!   * [`hold`] is the swap. It runs on the Folio Home thread when a book is
//!     opened there by a reader who is not its holder, and nowhere else: a
//!     book opened from the Kindle's own library is read on whatever sidecar
//!     is live.
//!   * [`settled`] is what a sync pass asks before it touches a book's
//!     sidecars, and [`recover_all`] what the daemon runs once at its start:
//!     both finish or undo a swap that was cut short (see [`settle`] for the
//!     table), once the book is at rest.
//!   * [`follow_rename`] takes a live sidecar along to the book's new file
//!     name, for the one replacement during which the book changed hands.
//!   * [`edit_live`] is the way in for the one change that is made INSIDE a
//!     sidecar: with `RESUME=1` the page in the holder's position file
//!     (resume.rs), right before Folio Home opens the book for them.
//!   * `KEEP_PLACES=1` changes the pages, underlines and notes in every
//!     sidecar of a book whose file is replaced (places.rs), and keeps the
//!     files from before and its plan in the book's directory here, also for
//!     a book without a slot.
//!   * [`restore_aside`] puts a reader's sidecar aside that came from the
//!     server, with `RESUME=1` and a book that is delivered again.
//!
//! A live sidecar is only ever moved while the book is at rest: the reader
//! application is not in front and the sidecar was not written a moment ago.
//! The slot file's mtime is the moment Folio Home last opened the book for a
//! reader ([`opened_at`]); a pass leaves a book alone for a while after it.
//!
//! The rules of every write here: under the sidecar lock (`lock.rs`); the
//! local pause and the userstore are checked again right before; sidecars
//! are only ever renamed, never deleted, and what is in them stays as it is
//! but for the page [`edit_live`] is for and the places of a replaced book;
//! nothing is created outside
//! `<base>/positions` but that one file, and the base directory itself is
//! never created. Only a removal of the book deletes its directory here
//! ([`remove_book`]), after every sidecar in it reached the server.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::arithmetic_side_effects,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented
    )
)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::api;
use crate::config::Config;
use crate::home_page;
use crate::lipc;
use crate::lock::{self, SdrLock};
use crate::sdr;
use crate::state::{self, State};

/// `<base>/positions`.
pub const DIR: &str = "positions";
/// `<base>/positions/<book id>/slot.json`.
pub const SLOT_FILE: &str = "slot.json";
/// The only `Slot::version` this build reads; a file with another one is
/// treated as absent by the read side and is never overwritten.
pub const SLOT_VERSION: u32 = 1;
/// A slot file is a few hundred bytes; anything larger is not ours.
const MAX_SLOT_BYTES: u64 = 64 * 1024;
/// A sidecar written less than this many seconds ago may still be the
/// reader's own work in progress: it is not moved (measured on the
/// Paperwhite 12: the reader writes it within the second in which it leaves
/// the screen, and nothing after).
const REST_SECS: i64 = 2;
/// How long a swap waits for the live sidecar to come to rest, the question
/// to appmgrd included.
const REST_WAIT: Duration = Duration::from_secs(3);
const REST_STEP: Duration = Duration::from_millis(100);
/// How long a swap waits for the sidecar lock (a pass holds it while it
/// packs or unpacks one sidecar).
const LOCK_WAIT: Duration = Duration::from_secs(2);
/// How long the recovery at daemon start waits for the sidecar lock.
const RECOVER_LOCK_WAIT: Duration = Duration::from_secs(10);
/// How long a pass step or the daemon's start waits for appmgrd to say
/// which application is in front, before an unfinished swap is settled.
const RECOVER_APP_WAIT: Duration = Duration::from_secs(5);
/// A directory whose owner cannot be told is renamed to
/// `<name>.kept-<unix seconds>` inside the book's directory: never a reader
/// id, so nothing reads it as anybody's sidecar and nothing pushes it.
const KEPT_INFIX: &str = ".kept-";

/// Who holds a book's live sidecar. Replaced atomically (tmp + fsync +
/// rename), so a reader never sees half of one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    pub version: u32,
    /// The reader the live sidecar belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    /// The reader who was given the sidecar that existed before this book had
    /// reader positions (its owner, or for a shared book the first reader who
    /// opened it). Written once; the sync marks of that sidecar are theirs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<String>,
    /// The book's file stem when a reader's sidecar was put aside, by reader:
    /// the files inside are named after it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stems: BTreeMap<String, String>,
    /// A swap that was started and has not been finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap: Option<Swap>,
}

/// The live sidecar goes to `from`'s directory (nowhere when there was no
/// holder and no sidecar), then `to`'s comes back as the live one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Swap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub to: String,
}

/// Are reader positions in force? The switch is on, Folio Home can open books
/// (`HOME=1`, `LIPC=1`) and People is on (`readers` = how many readers the
/// cache holds; fewer than two is no reader profiles at all).
pub fn in_force(config: &Config, readers: usize) -> bool {
    config.positions && config.home && config.lipc && readers >= 2
}

/// `<base>/positions`.
pub fn root(config: &Config) -> PathBuf {
    config.base_dir.join(DIR)
}

/// `<base>/positions/<book id>`; `None` for an id that is not a plain name.
pub fn book_dir(config: &Config, book_id: &str) -> Option<PathBuf> {
    home_page::valid_id(book_id).then(|| root(config).join(book_id))
}

/// Where `reader`'s sidecar of `book_id` is put aside; `None` unless both ids
/// are well formed.
pub fn stash_dir(config: &Config, book_id: &str, reader: &str) -> Option<PathBuf> {
    let dir = book_dir(config, book_id)?;
    api::valid_reader_id(reader).then(|| dir.join(reader))
}

/// `<base>/positions/<book id>/slot.json`.
pub fn slot_file(config: &Config, book_id: &str) -> Option<PathBuf> {
    Some(book_dir(config, book_id)?.join(SLOT_FILE))
}

/// The book's slot. `None` when there is none, it cannot be read, it is not a
/// regular file of a plausible size, or it is of another version.
pub fn read_slot(config: &Config, book_id: &str) -> Option<Slot> {
    let path = slot_file(config, book_id)?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SLOT_BYTES {
        return None;
    }
    let slot: Slot = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
    (slot.version == SLOT_VERSION).then_some(slot)
}

/// What this Kindle holds of one book, reader by reader.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Local {
    /// Whose the live sidecar is; `None` while the book has no slot.
    pub holder: Option<String>,
    /// The readers whose sidecar is put aside, each with the newest content
    /// mtime inside it (unix seconds; `None` for an empty one), by reader id.
    pub stashed: Vec<(String, Option<u64>)>,
}

impl Local {
    /// Has `reader` a bookmark of their own in this book on this Kindle?
    /// (What the pages ask to tell the books a reader has started.)
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn has(&self, reader: &str) -> bool {
        self.holder.as_deref() == Some(reader) || self.stashed.iter().any(|(id, _)| id == reader)
    }
}

/// Reads what is on disk for `book_id`. No lock is taken: the slot file is
/// replaced atomically and a directory that is being moved is either seen or
/// not. Symbolic links are never followed.
pub fn local(config: &Config, book_id: &str) -> Local {
    Local {
        holder: read_slot(config, book_id).and_then(|slot| slot.holder),
        stashed: stashed(config, book_id),
    }
}

/// How a book's slot file reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotState {
    /// There is none: the book has no holder.
    Absent,
    Present(Slot),
    /// Something is there that this build cannot read (another version, a
    /// damaged file, a link). Whose the live sidecar is cannot be told, so
    /// nothing is swapped, pushed, applied or deleted for this book, and
    /// the file is never overwritten.
    Unreadable,
}

pub fn slot_state(config: &Config, book_id: &str) -> SlotState {
    let Some(path) = slot_file(config, book_id) else {
        return SlotState::Absent;
    };
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => SlotState::Absent,
        Err(_) => SlotState::Unreadable,
        Ok(_) => read_slot(config, book_id).map_or(SlotState::Unreadable, SlotState::Present),
    }
}

/// When Folio Home last opened `book_id` for a reader (unix seconds): the
/// mtime of its slot file, which a swap and the first naming of a holder at
/// an open leave at the moment of the write. A slot written without an open
/// (a pass naming a book's owner, a recovery) is stamped with the epoch, so
/// it reads as "long ago". `None` without a slot file.
pub fn opened_at(config: &Config, book_id: &str) -> Option<u64> {
    let meta = fs::symlink_metadata(slot_file(config, book_id)?).ok()?;
    let modified = meta.is_file().then(|| meta.modified().ok()).flatten()?;
    Some(modified.duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs()))
}

/// The books whose slot file is there and cannot be read by this build
/// (`SlotState::Unreadable`), with the file's path, by book id. Such a book
/// is not opened from Folio Home and its sidecars are not pushed, applied to
/// or removed until the file is put right by hand.
pub fn unreadable_slots(config: &Config) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(root(config)) else {
        return Vec::new();
    };
    let mut found: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|id| slot_state(config, id) == SlotState::Unreadable)
        .filter_map(|id| slot_file(config, &id).map(|path| (id, path)))
        .collect();
    found.sort();
    found
}

/// What a pass step works from: whose the live sidecar is and which
/// sidecars are put aside, with no swap in between.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seen {
    /// Whose the live sidecar is; `None` while the book has no slot.
    pub holder: Option<String>,
    /// `Slot::first`: whose the sync marks of a book without `live_reader`
    /// are.
    pub first: Option<String>,
    /// The sidecars put aside, by reader id, each with its newest content
    /// mtime. The holder's own is never among them.
    pub aside: Vec<(String, Option<u64>)>,
}

fn seen_of(config: &Config, book_id: &str, slot: Option<&Slot>) -> Seen {
    let holder = slot.and_then(|slot| slot.holder.clone());
    let mut aside = stashed(config, book_id);
    // A directory under the holder's own name beside a live sidecar is not
    // a sidecar put aside by a swap; it is left where it is.
    aside.retain(|(reader, _)| Some(reader) != holder.as_ref());
    Seen {
        holder,
        first: slot.and_then(|slot| slot.first.clone()),
        aside,
    }
}

/// The book as it is right now, without a lock: `None` while a swap is
/// unfinished or the slot cannot be read. A pass step that holds the
/// sidecar lock compares it with what it planned from.
pub fn current(config: &Config, book_id: &str) -> Option<Seen> {
    match slot_state(config, book_id) {
        SlotState::Absent => Some(seen_of(config, book_id, None)),
        SlotState::Present(slot) if slot.swap.is_none() => {
            Some(seen_of(config, book_id, Some(&slot)))
        }
        SlotState::Present(_) | SlotState::Unreadable => None,
    }
}

/// Where `reader`'s own sidecar of the book is right now, and the stem its
/// files are named after: beside the book when they hold it (and while nobody
/// does, when `owner` is them or nobody), else put aside. `Ok(None)`: they
/// have none on this Kindle ([`sidecar_there`]). An error when that cannot be told: a swap is
/// unfinished, the slot cannot be read, or something else is in the place of
/// a sidecar. Nothing is locked and nothing is written; [`hold`] looks again.
pub fn own_sidecar(
    config: &Config,
    book_id: &str,
    book_path: &Path,
    reader: &str,
    owner: Option<&str>,
) -> io::Result<Option<(PathBuf, String)>> {
    let book = Book::new(config, book_id, book_path)
        .ok_or_else(|| other(format!("{} is not a book of ours", book_path.display())))?;
    let slot = match slot_state(config, book_id) {
        SlotState::Absent => None,
        SlotState::Present(slot) if slot.swap.is_none() => Some(slot),
        SlotState::Present(_) => return Err(other(format!("a swap of {book_id} is unfinished"))),
        SlotState::Unreadable => return Err(other(format!("the slot of {book_id} cannot be read"))),
    };
    let holder = slot.as_ref().and_then(|slot| slot.holder.as_deref());
    let owner = owner.filter(|owner| api::valid_reader_id(owner));
    let (dir, stem) = if holder.or(owner).unwrap_or(reader) == reader {
        (book.live, book.stem)
    } else {
        let stem = slot.as_ref().and_then(|slot| slot.stems.get(reader).cloned());
        (book.stash(reader)?, stem.unwrap_or(book.stem))
    };
    Ok(sidecar_there(&dir)?.then_some((dir, stem)))
}

/// The readers whose sidecar of `book_id` is put aside, with the newest
/// content mtime of each. Symbolic links are never followed, and an empty
/// directory is nobody's sidecar.
fn stashed(config: &Config, book_id: &str) -> Vec<(String, Option<u64>)> {
    let mut found = Vec::new();
    let Some(entries) = book_dir(config, book_id).and_then(|dir| fs::read_dir(dir).ok()) else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let dir = entry.path();
        if api::valid_reader_id(&name) && is_real_dir(&dir) && !sdr::is_empty_dir(&dir) {
            let mtime = sdr::latest_mtime(&dir);
            found.push((name, mtime));
        }
    }
    found.sort();
    found
}

/// How many books on this Kindle have more than one bookmark: a holder and
/// at least one sidecar put aside, or two put aside.
pub fn books_with_several(config: &Config) -> usize {
    let Ok(entries) = fs::read_dir(root(config)) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|id| {
            let local = local(config, id);
            let aside = local
                .stashed
                .iter()
                .filter(|(reader, _)| Some(reader) != local.holder.as_ref())
                .count();
            aside.saturating_add(usize::from(local.holder.is_some())) >= 2
        })
        .count()
}

// ---- the write side ----------------------------------------------------------------

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

pub(crate) fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// A real directory, never a link to one.
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// Is there a directory at `path`? `Ok(true)` for a real directory and
/// `Ok(false)` when nothing is there. Anything else is an error, and never
/// "there is none": a link or a file in a sidecar's place is not moved as
/// one, and a path that cannot be examined says nothing about what is
/// behind it.
fn dir_there(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(other(format!("{} is not a directory", path.display()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Is there a sidecar at `path`: a directory ([`dir_there`]) with something
/// in it? An empty one is the indexer's (`sdr::is_empty_dir`), and its reader
/// has nothing here.
pub(crate) fn sidecar_there(path: &Path) -> io::Result<bool> {
    Ok(dir_there(path)? && sdr::has_content(path)?)
}

fn other(message: String) -> io::Error {
    io::Error::other(message)
}

/// `path` as a real directory: created (one level, never its parents) when
/// nothing is there, refused when something else is.
pub(crate) fn real_dir_or_create(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(other(format!("{} is not a directory", path.display()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => match fs::create_dir(path) {
            // Somebody else made it at this moment.
            Err(_) if is_real_dir(path) => Ok(()),
            made => made,
        },
        Err(error) => Err(error),
    }
}

/// `<base>/positions/<book id>`, created when missing. The base directory is
/// `kindled init`'s: when it is gone (the userstore is not mounted) nothing
/// is built in its place.
pub(crate) fn ensure_book_dir(config: &Config, book_id: &str) -> io::Result<PathBuf> {
    if !config.base_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} does not exist; not creating it", config.base_dir.display()),
        ));
    }
    let dir = book_dir(config, book_id)
        .ok_or_else(|| other(format!("{book_id:?} is not a book id")))?;
    real_dir_or_create(&root(config))?;
    real_dir_or_create(&dir)?;
    Ok(dir)
}

/// What a write of the slot file says about the book, through the file's
/// mtime (see [`opened_at`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stamp {
    /// Folio Home is opening the book: the mtime is the moment of the write.
    Opened,
    /// Nothing is being opened (a pass names the book's owner, a swap cut
    /// short is settled): the mtime is the epoch.
    Unopened,
    /// Nothing is being opened and it says when that last was: the mtime is
    /// this one.
    Since(std::time::SystemTime),
}

/// Replaces the book's slot: a temporary file beside it (`O_NOFOLLOW`),
/// fsync, rename. Never through a link at the slot's name.
fn write_slot(config: &Config, book_id: &str, slot: &Slot, stamp: Stamp) -> io::Result<()> {
    let dir = ensure_book_dir(config, book_id)?;
    let path = dir.join(SLOT_FILE);
    if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return Err(other(format!("{} is not a plain file", path.display())));
    }
    let tmp = dir.join(format!("{SLOT_FILE}.tmp"));
    let mut file = state::create_nofollow(&tmp)?;
    file.write_all(&serde_json::to_vec(slot)?)?;
    file.sync_all()?;
    let date = match stamp {
        Stamp::Opened => None,
        Stamp::Unopened => Some(std::time::UNIX_EPOCH),
        Stamp::Since(opened) => Some(opened),
    };
    if let Some(date) = date {
        // After the bytes are on disk, so that no later flush of them moves
        // the date again. A stamp that cannot be set, or that a power cut
        // loses, costs a pass one wait of BOOK_IN_USE_SECS on this book and
        // nothing else.
        if let Err(error) = state::set_file_time(&file, date) {
            logln!("positions: could not stamp the slot of {book_id} as unopened ({error})");
        }
    }
    drop(file);
    state::rename_beside(&tmp, &path)
}

/// One tracked book as the write side needs it: its id, its live sidecar
/// and the stem the files inside that sidecar are named after.
struct Book<'a> {
    config: &'a Config,
    id: &'a str,
    live: PathBuf,
    stem: String,
}

impl<'a> Book<'a> {
    /// `None` unless the id is a plain name and the book sits directly in
    /// the documents folder under a name that has a stem: a sidecar is never
    /// moved through a path that state.json could have pointed elsewhere.
    fn new(config: &'a Config, id: &'a str, path: &Path) -> Option<Book<'a>> {
        book_dir(config, id)?;
        if path.parent() != Some(config.document_dir.as_path()) {
            return None;
        }
        let stem = path.file_stem()?.to_str()?.to_string();
        Some(Book {
            config,
            id,
            live: sdr::sdr_dir_for(path),
            stem,
        })
    }

    fn stash(&self, reader: &str) -> io::Result<PathBuf> {
        stash_dir(self.config, self.id, reader)
            .ok_or_else(|| other(format!("{reader:?} is not a reader id")))
    }

    /// Renames `path` (the live sidecar, or a directory under a reader's
    /// name) to a name inside the book's directory that is nobody's.
    fn keep(&self, path: &Path, label: &str) -> io::Result<PathBuf> {
        let dir = ensure_book_dir(self.config, self.id)?;
        let now = unix_now();
        for attempt in 0..100u32 {
            let name = if attempt == 0 {
                format!("{label}{KEPT_INFIX}{now}")
            } else {
                format!("{label}{KEPT_INFIX}{now}-{attempt}")
            };
            let target = dir.join(name);
            if !exists(&target) {
                sdr::move_dir(path, &target)?;
                return Ok(target);
            }
        }
        Err(other(format!("no free name to keep {} under", path.display())))
    }
}

/// Renames the files of a sidecar that came back under another stem than the
/// book has now (the server renamed the file while the sidecar was put
/// aside): `<old>.<rest>` becomes `<new>.<rest>`. Only plain files directly
/// inside, never onto an existing name, and a name that already follows the
/// new stem is left alone, so running it twice changes nothing. A file that
/// cannot be renamed is logged and left: the reader then starts that part of
/// the sidecar afresh, and nothing is lost.
pub(crate) fn rename_stem(dir: &Path, old: &str, new: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let old_dot = format!("{old}.");
    let new_dot = format!("{new}.");
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(&old_dot) else {
            continue;
        };
        if new_dot.starts_with(&old_dot) && name.starts_with(&new_dot) {
            continue;
        }
        let source = entry.path();
        if !fs::symlink_metadata(&source).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        let target = dir.join(format!("{new_dot}{rest}"));
        if exists(&target) {
            logln!("positions: {} already exists; {name} keeps its old name", target.display());
            continue;
        }
        if let Err(error) = state::rename_beside(&source, &target) {
            logln!("positions: could not rename {} ({error})", source.display());
        }
    }
}

/// Finishes or undoes an unfinished swap, from what is on disk. The caller
/// holds the sidecar lock and has checked the pause and the userstore.
///
/// A swap `H -> X` is three steps after its record is written: the live
/// sidecar goes to `<H>/`, `<X>/` comes back as the live one, the slot names
/// X. `stems` in the record says which of the two there were to move: `H`
/// is in it when there was a live sidecar, `X` when X had one put aside.
/// With `A` = `<H>/` exists, `L` = the live sidecar exists (an empty directory
/// is none: the indexer makes one at any moment), `B` = `<X>/` exists:
///
/// | A | L | B | record        | this is                         | done                              |
/// |---|---|---|---------------|---------------------------------|-----------------------------------|
/// | - | L | B | H             | nothing moved yet               | undone: H holds, nothing moves    |
/// | - | L | - | H, not X      | nothing moved yet               | undone: H holds, nothing moves    |
/// | - | - | B | any           | nothing moved yet (no H's live) | undone: H holds, `<X>/` stays     |
/// | - | - | - | any           | there was nothing to move       | undone: H holds                   |
/// | A | - | B | any           | H's is aside, X's not back yet  | finished: `<X>/` -> live, X holds |
/// | A | - | - | any           | H's is aside, X had none        | finished: X holds, no live        |
/// | A | L | - | X             | both renames done               | finished: X holds                 |
/// | - | L | - | X, not H      | X's came back, H had none       | finished: X holds                 |
/// | A | L | B | any           | a live sidecar nobody moved     | live kept aside, then row 5       |
/// | A | L | - | not X         | a live sidecar nobody moved     | live kept aside, then row 6       |
/// | - | L | B | not H         | a live sidecar nobody moved     | live kept aside, then row 3       |
/// | A | L | B | X, `L` = `B`  | X's was copied, not yet removed | `<X>/` removed, X holds           |
/// | - | L | B | X, not H, `=` | the same, H had none            | `<X>/` removed, X holds           |
/// | - | L | - | both, neither | H's or X's: cannot be told      | live kept aside, then row 4       |
///
/// The last two rows come before those of the same shape: a sidecar that cannot
/// be renamed is copied (`sdr::move_dir`), and `=` means the same files with
/// the same bytes.
///
/// "Kept aside" is the rule for a state that no crash of a swap produces
/// (the reader wrote a new sidecar in between, or somebody moved files by
/// hand): the live sidecar is renamed to `live.kept-<unix seconds>` in the
/// book's directory, where no reader owns it and nothing deletes it short of
/// the book's removal, and a line in the log says so. A finished swap also
/// renames the files of X's sidecar when the book's stem changed meanwhile.
///
/// Only a real directory is a sidecar here: a link, a file or a path that
/// cannot be examined in one of the three places is an error, and the swap
/// stays unfinished. The caller has made sure the book is at rest (the
/// reader is not in front, the live sidecar was not written a moment ago):
/// what the reader writes next would otherwise land in the sidecar that was
/// just moved into the live place. `stamp` is what the slot written at the
/// end says about the book being opened.
fn settle(book: &Book, mut slot: Slot, stamp: Stamp) -> io::Result<Slot> {
    let Some(swap) = slot.swap.clone() else {
        return Ok(slot);
    };
    let back = book.stash(&swap.to)?;
    let aside = match &swap.from {
        Some(from) => Some(book.stash(from)?),
        None => None,
    };
    let from = swap.from.as_deref();
    let a = match &aside {
        Some(aside) => dir_there(aside)?,
        None => false,
    };
    let b = dir_there(&back)?;
    let had_live = from.is_some_and(|from| slot.stems.contains_key(from));
    let had_back = slot.stems.contains_key(&swap.to);

    // Whose is the live sidecar?
    let mut live_is_froms = false;
    let mut live_is_tos = false;
    if sidecar_there(&book.live)? {
        let came_back = had_back && (a || !had_live);
        let copied = b && came_back && sdr::same_content(&book.live, &back)?;
        if copied {
            sdr::discard(&back)?;
        }
        live_is_froms = !a && had_live && (b || !had_back);
        live_is_tos = came_back && (copied || !b);
        if !live_is_froms && !live_is_tos {
            let kept = book.keep(&book.live, "live")?;
            logln!(
                "positions: the unfinished swap of {} left a live sidecar that cannot be told \
                 to be reader {}'s or reader {}'s; it is kept as {}",
                book.id,
                from.unwrap_or("-"),
                swap.to,
                kept.display()
            );
        }
    }

    let finish = if live_is_froms {
        false
    } else if live_is_tos {
        true
    } else if a {
        if b {
            sdr::move_dir(&back, &book.live)?;
        }
        true
    } else {
        false
    };
    if finish {
        if let Some(old) = slot.stems.get(&swap.to).filter(|old| **old != book.stem) {
            rename_stem(&book.live, old, &book.stem);
        }
        slot.stems.remove(&swap.to);
        if let (Some(from), false) = (from, a) {
            slot.stems.remove(from);
        }
        slot.holder = Some(swap.to.clone());
    } else if let Some(from) = from {
        slot.stems.remove(from);
        if !b {
            slot.stems.remove(&swap.to);
        }
    }
    slot.swap = None;
    write_slot(book.config, book.id, &slot, stamp)?;
    logln!(
        "positions: the unfinished swap of {} (reader {} -> reader {}) was {}",
        book.id,
        from.unwrap_or("-"),
        swap.to,
        if finish { "finished" } else { "undone" }
    );
    Ok(slot)
}

/// The slot as a swap `from -> to` records itself before anything moves.
/// `stems` says what there is to move, so that a swap cut short can be told
/// apart from one that had nothing to move (see [`settle`]): `from` is in it
/// exactly when there is a live sidecar to put aside (under the stem the
/// book has now), `to` exactly when `to` has one put aside (under the stem
/// it was put aside with).
fn recorded(mut slot: Slot, stem: &str, from: &str, to: &str, has_live: bool, has_back: bool) -> Slot {
    if has_live {
        slot.stems.insert(from.to_string(), stem.to_string());
    } else {
        slot.stems.remove(from);
    }
    if has_back {
        slot.stems.entry(to.to_string()).or_insert_with(|| stem.to_string());
    } else {
        slot.stems.remove(to);
    }
    slot.swap = Some(Swap {
        from: Some(from.to_string()),
        to: to.to_string(),
    });
    slot
}

/// The swap itself (contract 6.2.4), under the sidecar lock: the record,
/// the two moves, the stem fix-up, the slot. A step that fails takes back
/// what was done before it when it can; what it cannot take back stays
/// recorded for [`settle`].
fn swap(book: &Book, slot: Slot, from: &str, to: &str) -> io::Result<()> {
    let aside = book.stash(from)?;
    let back = book.stash(to)?;
    // An error is not "there is none": a reader whose sidecar could not be
    // looked at would start the book at its beginning, and the next swap
    // would put their real one out of the way.
    let has_live = sidecar_there(&book.live)?;
    let has_back = sidecar_there(&back)?;
    // An empty directory under a reader's name is no sidecar, and must not
    // look like one that was moved there if this swap is cut short.
    for theirs in [&aside, &back] {
        sdr::clear_empty(theirs);
        sdr::clear_discarded(theirs);
    }
    // Something already sits where the holder's sidecar is about to go: it
    // is not the holder's (theirs is the live one) and it is nobody else's.
    if has_live && exists(&aside) {
        let kept = book.keep(&aside, from)?;
        logln!(
            "positions: {} existed although reader {from} holds the live sidecar of {}; \
             it is kept as {}",
            aside.display(),
            book.id,
            kept.display()
        );
    }

    let mut slot = recorded(slot, &book.stem, from, to, has_live, has_back);
    write_slot(book.config, book.id, &slot, Stamp::Opened)?;

    let take_back = |mut slot: Slot, moved: bool| {
        if moved && sdr::move_dir(&aside, &book.live).is_err() {
            return; // the record stays: `settle` finishes from here
        }
        slot.swap = None;
        slot.stems.remove(from);
        if let Err(error) = write_slot(book.config, book.id, &slot, Stamp::Opened) {
            logln!("positions: could not clear the swap record of {} ({error})", book.id);
        }
    };
    if has_live {
        if let Err(error) = sdr::move_dir(&book.live, &aside) {
            take_back(slot, false);
            return Err(error);
        }
    }
    if has_back {
        if let Err(error) = sdr::move_dir(&back, &book.live) {
            take_back(slot, has_live);
            return Err(error);
        }
        if let Some(old) = slot.stems.get(to).filter(|old| **old != book.stem) {
            rename_stem(&book.live, old, &book.stem);
        }
    }
    slot.stems.remove(to);
    slot.holder = Some(to.to_string());
    slot.swap = None;
    write_slot(book.config, book.id, &slot, Stamp::Opened)
}

/// What a swap needs from the device, injectable for tests.
pub struct SwapOptions {
    pub lock_paths: Vec<PathBuf>,
    /// The candidates of the pass lock, for a tap on a book whose replacement
    /// was cut short (places.rs).
    pub pass_lock_paths: Vec<PathBuf>,
    /// Tests only: stands in for appmgrd's `activeApp`.
    pub foreground: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    /// How long to wait for the live sidecar to come to rest.
    pub rest_wait: Duration,
    /// How long to wait for the sidecar lock.
    pub lock_wait: Duration,
    /// Tests only: stands in for the mark of the pass that is replacing a
    /// book's file under a new name (`sync::being_replaced`).
    pub replacing: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl SwapOptions {
    pub fn real() -> SwapOptions {
        SwapOptions {
            lock_paths: lock::sdr_paths(),
            pass_lock_paths: lock::default_paths(),
            foreground: None,
            rest_wait: REST_WAIT,
            lock_wait: LOCK_WAIT,
            replacing: None,
        }
    }

    /// Is a pass replacing this book's file under a new name right now?
    fn replacing(&self, book_id: &str) -> bool {
        match &self.replacing {
            Some(stand_in) => stand_in(),
            None => crate::sync::being_replaced(book_id),
        }
    }

    pub(crate) fn foreground(&self, config: &Config, bound: Duration) -> Option<String> {
        match &self.foreground {
            Some(stand_in) => stand_in(),
            None => lipc::active_app_within(config, bound),
        }
    }
}

/// Why a book is not opened under reader positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The live sidecar is not at rest (the reader is in front, it was
    /// written a moment ago), a pass is working on it, or a pass is
    /// replacing the book's file under a new name: try again.
    Saving,
    /// The local pause or the userstore guard, seen right before the write.
    Paused,
    /// Anything else that kept the swap from being done; the log says what.
    Failed,
}

/// What [`hold`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    /// The reader already held the live sidecar: nothing was written.
    Already,
    /// The book had no slot and its live sidecar is this reader's (their own
    /// book, or a shared one nobody had opened): only the slot was written.
    Named,
    /// The live sidecar was put aside for its holder and this reader's came
    /// back (or there is none yet: the book starts at the beginning). Also
    /// when a swap cut short earlier was settled on the way.
    Swapped,
}

/// Has the live sidecar been left alone for `REST_SECS`? Waits for that
/// until `wait` has passed since `started`. No sidecar is at rest, and so
/// is one stamped in the future (a clock that was wrong, another device's
/// state): no reader is writing that.
fn at_rest(live: &Path, started: Instant, wait: Duration) -> bool {
    loop {
        let quiet = sdr::latest_mtime(live).is_none_or(|mtime| {
            let age = unix_now().saturating_sub(i64::try_from(mtime).unwrap_or(i64::MAX));
            !(0..REST_SECS).contains(&age)
        });
        if quiet {
            return true;
        }
        if started.elapsed() >= wait {
            return false;
        }
        std::thread::sleep(REST_STEP);
    }
}

/// Is the book closed, so that its live sidecar may be touched? The reader
/// application is not in front, and the sidecar was not written a moment ago.
fn closed(config: &Config, options: &SwapOptions, book: &Book) -> Result<(), Refusal> {
    let started = Instant::now();
    match options.foreground(config, options.rest_wait) {
        Some(app) if app == lipc::APP_READER => return Err(Refusal::Saving),
        Some(_) => {}
        None => {
            logln!(
                "positions: appmgrd did not say which app is in front; the sidecar of \
                 {} is not touched",
                book.id
            );
            return Err(Refusal::Failed);
        }
    }
    if at_rest(&book.live, started, options.rest_wait) {
        Ok(())
    } else {
        Err(Refusal::Saving)
    }
}

/// The sidecar lock, for as long as the file stays open.
fn locked(options: &SwapOptions) -> Result<fs::File, Refusal> {
    match lock::acquire_sdr(&options.lock_paths, options.lock_wait) {
        SdrLock::Held(file) => Ok(file),
        SdrLock::Busy => Err(Refusal::Saving),
        SdrLock::Unavailable => {
            logln!("positions: no usable sidecar lock file (/var/run, /tmp); nothing is touched");
            Err(Refusal::Failed)
        }
    }
}

/// Makes `reader` the holder of the live sidecar of the book at `book_path`
/// before Folio Home opens it for them (contract 6.2). `owner` is the book's
/// owner as the cache knows it, `None` for a shared book; `halted` is the
/// check of the local pause and the userstore guard, asked again under the
/// lock. On `Err` nothing of this reader's is live and the book must not be
/// opened: it would be read on somebody else's bookmark.
///
/// A book a pass of this daemon is replacing under a new file name
/// (`sync::being_replaced`) is refused for every reader, its holder too: the
/// sidecar beside the old file is being saved and goes with that file, so a
/// sidecar swapped in now would be left behind under the old name, and what
/// the holder read now would be deleted. The pass sets its mark before it
/// reads the holder under the sidecar lock, and the mark is read here under
/// that lock again before anything is written: the two cannot both go
/// ahead.
pub fn hold(
    config: &Config,
    options: &SwapOptions,
    halted: &dyn Fn() -> bool,
    book_id: &str,
    book_path: &Path,
    reader: &str,
    owner: Option<&str>,
) -> Result<Held, Refusal> {
    let Some(book) = Book::new(config, book_id, book_path) else {
        return Err(Refusal::Failed);
    };
    if !api::valid_reader_id(reader) {
        return Err(Refusal::Failed);
    }
    let owner = owner.filter(|owner| api::valid_reader_id(owner));
    let unreadable = || {
        logln!(
            "positions: the slot of {book_id} cannot be read by this kindled; its sidecars are \
             left alone and the book is not opened from Folio Home"
        );
        Refusal::Failed
    };
    let failed = |what: &str, error: io::Error| {
        logln!("positions: {what} of {book_id} for reader {reader} failed: {error}");
        Refusal::Failed
    };
    if options.replacing(book_id) {
        return Err(Refusal::Saving);
    }

    // The common open: the reader holds the book already. No lock, no write.
    let moves = match slot_state(config, book_id) {
        SlotState::Unreadable => return Err(unreadable()),
        SlotState::Present(slot)
            if slot.swap.is_none() && slot.holder.as_deref() == Some(reader) =>
        {
            return Ok(Held::Already);
        }
        SlotState::Present(_) => true,
        SlotState::Absent => owner.is_some_and(|owner| owner != reader),
    };
    if moves {
        // The live sidecar must be at rest before it is moved.
        closed(config, options, &book)?;
    }

    let _lock = locked(options)?;
    if halted() {
        return Err(Refusal::Paused);
    }
    // Asked again now that the lock is held: see above. A replacement or a
    // removal that ended meanwhile took the file with it.
    if options.replacing(book_id) || !exists(book_path) {
        return Err(Refusal::Saving);
    }
    let mut settled_now = false;
    let (mut slot, mut unwritten) = match slot_state(config, book_id) {
        SlotState::Unreadable => return Err(unreadable()),
        SlotState::Present(slot) => {
            settled_now = slot.swap.is_some();
            if settled_now && !moves {
                // The swap record appeared between the two looks at the
                // slot: nobody checked that the book is at rest.
                return Err(Refusal::Saving);
            }
            let slot = settle(&book, slot, Stamp::Opened)
                .map_err(|error| failed("finishing the earlier swap", error))?;
            (slot, false)
        }
        SlotState::Absent => (
            Slot {
                version: SLOT_VERSION,
                ..Slot::default()
            },
            true,
        ),
    };
    // Whose the live sidecar is now: the slot's holder, and without one the
    // book's owner (a shared book's first reader takes what is there).
    let from = match slot.holder.clone() {
        Some(holder) => holder,
        None => {
            let from = owner.unwrap_or(reader).to_string();
            slot.holder = Some(from.clone());
            slot.first.get_or_insert_with(|| from.clone());
            unwritten = true;
            from
        }
    };
    if from == reader {
        if !unwritten {
            // An earlier swap that was finished just now may have put a
            // sidecar aside: that is a swap to whoever syncs it.
            return Ok(if settled_now { Held::Swapped } else { Held::Already });
        }
        return write_slot(config, book_id, &slot, Stamp::Opened)
            .map(|()| Held::Named)
            .map_err(|error| failed("writing the slot", error));
    }
    if !moves {
        // The book changed hands between the two looks at its slot, so the
        // sidecar that would be moved was never checked for being at rest.
        return Err(Refusal::Saving);
    }
    swap(&book, slot, &from, reader)
        .map(|()| Held::Swapped)
        .map_err(|error| failed("the swap", error))
}

/// A live sidecar as [`edit_live`] hands it to its edit.
pub struct Live {
    /// `<stem>.sdr`; there is none yet when the holder has not opened the
    /// book on this Kindle.
    pub dir: PathBuf,
    pub stem: String,
    /// `<base>/positions/<book id>`, for what the edit keeps.
    pub kept: PathBuf,
}

/// Runs `edit` on the live sidecar of a book that `reader` holds, right
/// before Folio Home opens it for them. The conditions are those of a swap
/// ([`hold`]): the book is closed, no pass is replacing its file, the sidecar
/// lock is held, and the pause and the userstore are looked at under it. The
/// slot is dated first, so that a pass leaves the book alone from here on; a
/// slot that cannot be written ends it with nothing changed. The edit itself
/// must change the sidecar in one step, its last.
pub fn edit_live(
    config: &Config,
    options: &SwapOptions,
    halted: &dyn Fn() -> bool,
    book_id: &str,
    book_path: &Path,
    reader: &str,
    edit: &dyn Fn(&Live) -> io::Result<()>,
) -> Result<(), Refusal> {
    let Some(book) = Book::new(config, book_id, book_path) else {
        return Err(Refusal::Failed);
    };
    if options.replacing(book_id) {
        return Err(Refusal::Saving);
    }
    closed(config, options, &book)?;
    let _lock = locked(options)?;
    if halted() {
        return Err(Refusal::Paused);
    }
    if options.replacing(book_id) || !exists(book_path) {
        return Err(Refusal::Saving);
    }
    let slot = match slot_state(config, book_id) {
        SlotState::Present(slot)
            if slot.swap.is_none() && slot.holder.as_deref() == Some(reader) =>
        {
            slot
        }
        // It changed hands since it was made this reader's.
        _ => return Err(Refusal::Saving),
    };
    write_slot(config, book_id, &slot, Stamp::Opened)
        .and_then(|()| ensure_book_dir(config, book_id))
        .and_then(|kept| edit(&Live { dir: book.live, stem: book.stem, kept }))
        .map_err(|error| {
            logln!("positions: the page of {book_id} for reader {reader} was not set: {error}");
            Refusal::Failed
        })
}

/// Puts a sidecar aside for `reader` that the server had, while the book's
/// file is not there yet: `unpack` makes the directory it is given, with its
/// files named after `stem`. `Ok(false)`, and nothing is done, unless the book
/// has a holder who is somebody else and `reader` has nothing here. The caller
/// holds the sidecar lock and has checked the pause and the userstore.
pub fn restore_aside(
    config: &Config,
    book_id: &str,
    reader: &str,
    stem: &str,
    unpack: &dyn Fn(&Path) -> io::Result<()>,
) -> io::Result<bool> {
    let SlotState::Present(mut slot) = slot_state(config, book_id) else {
        return Ok(false);
    };
    let Some(dir) = stash_dir(config, book_id, reader) else {
        return Ok(false);
    };
    let theirs = slot.holder.as_deref().is_none_or(|holder| holder == reader);
    if slot.swap.is_some() || theirs || (exists(&dir) && !sdr::is_empty_dir(&dir)) {
        return Ok(false);
    }
    unpack(&dir)?;
    slot.stems.insert(reader.to_string(), stem.to_string());
    let opened = Duration::from_secs(opened_at(config, book_id).unwrap_or(0));
    let opened = std::time::UNIX_EPOCH.checked_add(opened).unwrap_or(std::time::UNIX_EPOCH);
    write_slot(config, book_id, &slot, Stamp::Since(opened)).map(|()| true)
}

/// What a pass step on a book starts with: an unfinished swap is finished
/// or undone first (under the sidecar lock, unless `halted` says the pause
/// or the userstore guard forbids writing), then the holder and the
/// sidecars put aside are read. `Err` when that cannot be done or the slot
/// cannot be read: the step then leaves the book's sidecars alone.
///
/// An unfinished swap waits while the book may be open in the reader:
/// `foreground` (appmgrd's `activeApp`) names the reader application, or
/// the live sidecar was written within the last `REST_SECS`. Both come back
/// as `ErrorKind::Interrupted`, which is no fault: the next step on the
/// book tries again. When `foreground` cannot say, the swap waits as well,
/// and that is an error the pass reports.
pub fn settled(
    config: &Config,
    lock_paths: &[PathBuf],
    lock_wait: Duration,
    halted: &dyn Fn() -> bool,
    foreground: &dyn Fn(Duration) -> Option<String>,
    book_id: &str,
    book_path: &Path,
) -> io::Result<Seen> {
    let unreadable = || {
        other(format!(
            "the slot of {book_id} under {} cannot be read by this kindled; its reading state \
             is left alone",
            root(config).display()
        ))
    };
    match slot_state(config, book_id) {
        SlotState::Absent => return Ok(seen_of(config, book_id, None)),
        SlotState::Present(slot) if slot.swap.is_none() => {
            return Ok(seen_of(config, book_id, Some(&slot)))
        }
        SlotState::Present(_) => {}
        SlotState::Unreadable => return Err(unreadable()),
    }
    let book = Book::new(config, book_id, book_path).ok_or_else(|| {
        other(format!(
            "{} is not directly in the documents folder; the unfinished swap of {book_id} is \
             left as it is",
            book_path.display()
        ))
    })?;
    let waits = |why: &str| {
        logln!("positions: the unfinished swap of {book_id} waits: {why}");
        io::Error::new(
            io::ErrorKind::Interrupted,
            format!("the unfinished swap of {book_id} waits: {why}"),
        )
    };
    // Asked before the lock is taken: the answer is another process's, and
    // the lock is never held across one.
    match foreground(RECOVER_APP_WAIT) {
        Some(app) if app == lipc::APP_READER => return Err(waits("a book is open in the reader")),
        Some(_) => {}
        None => {
            return Err(other(format!(
                "appmgrd did not say which app is in front (it needs LIPC=1); the unfinished \
                 swap of {book_id} waits and its reading state is left alone"
            )))
        }
    }
    let _lock = match lock::acquire_sdr(lock_paths, lock_wait) {
        SdrLock::Held(file) => file,
        SdrLock::Busy => {
            return Err(other(format!(
                "the sidecar lock is busy; the unfinished swap of {book_id} waits"
            )))
        }
        SdrLock::Unavailable => {
            return Err(other("no usable sidecar lock file (/var/run, /tmp)".to_string()))
        }
    };
    if halted() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("paused; the unfinished swap of {book_id} waits"),
        ));
    }
    match slot_state(config, book_id) {
        SlotState::Absent => Ok(seen_of(config, book_id, None)),
        SlotState::Present(slot) if slot.swap.is_none() => {
            Ok(seen_of(config, book_id, Some(&slot)))
        }
        SlotState::Present(slot) => {
            if !at_rest(&book.live, Instant::now(), Duration::ZERO) {
                return Err(waits("its sidecar was written a moment ago"));
            }
            let slot = settle(&book, slot, Stamp::Unopened)?;
            Ok(seen_of(config, book_id, Some(&slot)))
        }
        SlotState::Unreadable => Err(unreadable()),
    }
}

/// Gives a book that has no slot yet the slot `{holder: owner, first:
/// owner}`: the sidecar beside it is its owner's, and from now on it stays
/// that reader's whoever the book is given to later. A pass does this for
/// every owned book once reader positions are in force; nothing is moved
/// and nothing else is written. `Ok(false)`: the book has a slot already
/// (whatever it says, and whether or not this build can read it).
pub fn name_owner(
    config: &Config,
    lock_paths: &[PathBuf],
    lock_wait: Duration,
    halted: &dyn Fn() -> bool,
    book_id: &str,
    owner: &str,
) -> io::Result<bool> {
    if slot_state(config, book_id) != SlotState::Absent {
        return Ok(false);
    }
    if book_dir(config, book_id).is_none() || !api::valid_reader_id(owner) {
        return Ok(false);
    }
    let _lock = match lock::acquire_sdr(lock_paths, lock_wait) {
        SdrLock::Held(file) => file,
        SdrLock::Busy => return Err(other(format!("the sidecar lock is busy; {book_id} gets its slot later"))),
        SdrLock::Unavailable => {
            return Err(other("no usable sidecar lock file (/var/run, /tmp)".to_string()))
        }
    };
    // Folio Home may have opened the book in the meantime.
    if halted() || slot_state(config, book_id) != SlotState::Absent {
        return Ok(false);
    }
    let slot = Slot {
        version: SLOT_VERSION,
        holder: Some(owner.to_string()),
        first: Some(owner.to_string()),
        ..Slot::default()
    };
    // Nothing is opened by this: the book must not look in use for it.
    write_slot(config, book_id, &slot, Stamp::Unopened).map(|()| true)
}

/// At daemon start, before Folio Home answers: every unfinished swap is
/// finished or undone. Only books the state tracks (their path says where
/// the live sidecar is); anything else under `<base>/positions` is left as
/// it is. Without a positions directory this reads one directory and does
/// nothing. A swap of a book that may be open in the reader, or while
/// appmgrd does not yet say which app is in front (`foreground`), is left
/// unfinished: the next swap or pass step on that book settles it.
///
/// Then the same for the places of a book whose replacement was cut short
/// (places.rs).
pub fn recover_all(
    config: &Config,
    lock_paths: &[PathBuf],
    halted: &dyn Fn() -> bool,
    foreground: &dyn Fn(Duration) -> Option<String>,
) {
    let Ok(entries) = fs::read_dir(root(config)) else {
        return;
    };
    let mut state: Option<State> = None;
    for entry in entries.flatten() {
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        if !matches!(slot_state(config, &id), SlotState::Present(slot) if slot.swap.is_some()) {
            continue;
        }
        let state = state.get_or_insert_with(|| {
            State::read_quiet(&config.state_file)
                .or_else(|| State::read_quiet(&state::backup_path(&config.state_file)))
                .unwrap_or_default()
        });
        let Some(tracked) = state.books.get(&id) else {
            logln!("positions: the unfinished swap of {id} is left alone: the book is not tracked");
            continue;
        };
        let outcome = settled(
            config,
            lock_paths,
            RECOVER_LOCK_WAIT,
            halted,
            foreground,
            &id,
            &tracked.path,
        );
        match outcome {
            // A swap that waits for the book to be at rest said so itself.
            Err(error) if error.kind() != io::ErrorKind::Interrupted => {
                logln!("positions: {error}");
            }
            _ => {}
        }
    }
    crate::sync::places::recover_now(config, &lock::default_paths(), lock_paths, halted, foreground);
}

/// A book's live sidecar follows the book to its new file name:
/// `<old stem>.sdr` becomes `<new stem>.sdr`, and the files inside that are
/// named after the old stem are renamed with it. For the one replacement
/// that cannot discard the old sidecar: the book changed hands while its
/// new file came down, so what sits beside the old file is the new holder's
/// and was never pushed. Renames only. `Ok(false)`: there is no sidecar to
/// take along, or something already sits under the new name, which is never
/// overwritten (the old one then stays where it is). The caller holds the
/// sidecar lock; both files sit directly in the documents folder.
pub fn follow_rename(config: &Config, old_book: &Path, new_book: &Path) -> io::Result<bool> {
    let directly_in_documents =
        |path: &Path| path.parent() == Some(config.document_dir.as_path());
    let stem = |path: &Path| path.file_stem().and_then(|stem| stem.to_str()).map(str::to_string);
    let (Some(old_stem), Some(new_stem)) = (stem(old_book), stem(new_book)) else {
        return Err(other(format!("{} has no file stem", new_book.display())));
    };
    if !directly_in_documents(old_book) || !directly_in_documents(new_book) {
        return Err(other(format!(
            "{} is not directly in the documents folder",
            new_book.display()
        )));
    }
    let (old, new) = (sdr::sdr_dir_for(old_book), sdr::sdr_dir_for(new_book));
    if !sidecar_there(&old)? || (exists(&new) && !sdr::is_empty_dir(&new)) {
        return Ok(false);
    }
    sdr::move_dir(&old, &new)?;
    rename_stem(&new, &old_stem, &new_stem);
    Ok(true)
}

/// Removes everything this Kindle keeps of `book_id` under
/// `<base>/positions`, with the book itself. "Already absent" is success.
/// The caller holds the sidecar lock and has pushed every sidecar in it.
pub fn remove_book(config: &Config, book_id: &str) -> io::Result<()> {
    let Some(dir) = book_dir(config, book_id) else {
        return Ok(());
    };
    match fs::remove_dir_all(&dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// A book re-adopted under a new id takes its directory along: the slot and
/// the sidecars put aside are that book's whatever the server calls it now.
/// Nothing to move is success; a directory already under the new id is not
/// (two books' sidecars are never merged). The caller holds the sidecar
/// lock.
pub fn move_book(config: &Config, old_id: &str, new_id: &str) -> io::Result<()> {
    let Some(old) = book_dir(config, old_id).filter(|dir| exists(dir)) else {
        return Ok(());
    };
    let new = book_dir(config, new_id)
        .ok_or_else(|| other(format!("{new_id:?} is not a book id")))?;
    if exists(&new) {
        return Err(other(format!("{} already exists", new.display())));
    }
    fs::rename(old, new)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOK: &str = "6e3eb1c5bcf3cea062bb";

    fn config(tag: &str) -> Config {
        let base = std::env::temp_dir().join(format!("kindled-positions-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        Config::defaults("https://folio.example.test", &base, &base.join("documents"))
    }

    fn write_slot(config: &Config, json: &str) {
        let dir = book_dir(config, BOOK).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(SLOT_FILE), json).unwrap();
    }

    #[test]
    fn the_layout_is_under_the_base_directory_and_refuses_ids_that_are_not_plain_names() {
        let config = config("layout");
        let dir = book_dir(&config, BOOK).unwrap();
        assert_eq!(dir, config.base_dir.join("positions").join(BOOK));
        assert_eq!(stash_dir(&config, BOOK, "2").unwrap(), dir.join("2"));
        assert_eq!(slot_file(&config, BOOK).unwrap(), dir.join("slot.json"));
        for bad in ["", "..", "a/b", "../x", "a.b"] {
            assert!(book_dir(&config, bad).is_none(), "{bad:?}");
        }
        for bad in ["", "x", "1/2", "..", "1234567890", "slot.json"] {
            assert!(stash_dir(&config, BOOK, bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn in_force_needs_the_switch_home_lipc_and_two_readers() {
        let mut config = config("force");
        (config.positions, config.home, config.lipc) = (true, true, true);
        assert!(in_force(&config, 2));
        assert!(!in_force(&config, 1));
        for off in 0..3 {
            let mut one_off = config.clone();
            match off {
                0 => one_off.positions = false,
                1 => one_off.home = false,
                _ => one_off.lipc = false,
            }
            assert!(!in_force(&one_off, 4), "switch {off}");
        }
    }

    #[test]
    fn a_book_without_a_slot_has_no_holder_and_nothing_put_aside() {
        let config = config("none");
        assert_eq!(read_slot(&config, BOOK), None);
        assert_eq!(local(&config, BOOK), Local::default());
        assert!(!local(&config, BOOK).has("1"));
    }

    #[test]
    fn the_holder_and_the_sidecars_put_aside_are_read_back() {
        let config = config("read");
        write_slot(
            &config,
            r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Wharf -- Serafina Saltmarshes"}}"#,
        );
        let aside = stash_dir(&config, BOOK, "1").unwrap();
        fs::create_dir_all(&aside).unwrap();
        fs::write(aside.join("Wharf -- Serafina Saltmarshes.azw3f"), b"x").unwrap();
        // Neither a reader's directory: a file, and a name that is not an id.
        fs::write(book_dir(&config, BOOK).unwrap().join("3"), b"").unwrap();
        fs::create_dir_all(book_dir(&config, BOOK).unwrap().join("1.old")).unwrap();

        let slot = read_slot(&config, BOOK).unwrap();
        assert_eq!(slot.holder.as_deref(), Some("2"));
        assert_eq!(slot.first.as_deref(), Some("1"));
        assert_eq!(slot.swap, None);

        let local = local(&config, BOOK);
        assert_eq!(local.holder.as_deref(), Some("2"));
        assert_eq!(local.stashed.len(), 1);
        assert_eq!(local.stashed[0].0, "1");
        assert!(local.stashed[0].1.is_some());
        assert!(local.has("1") && local.has("2") && !local.has("3"));
    }

    #[test]
    fn a_slot_of_another_version_or_that_is_not_a_plain_file_is_no_slot() {
        let config = config("version");
        write_slot(&config, r#"{"version":2,"holder":"2"}"#);
        assert_eq!(read_slot(&config, BOOK), None);
        write_slot(&config, "not json");
        assert_eq!(read_slot(&config, BOOK), None);

        let file = slot_file(&config, BOOK).unwrap();
        fs::remove_file(&file).unwrap();
        let elsewhere = config.base_dir.join("elsewhere.json");
        fs::write(&elsewhere, r#"{"version":1,"holder":"2"}"#).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
        assert_eq!(read_slot(&config, BOOK), None);
        assert!(Path::new(&elsewhere).exists());
    }

    // ---- the write side ----

    use std::time::SystemTime;

    const STEM: &str = "Wharf -- Serafina Saltmarshes";

    /// A Kindle in a temp directory: the base directory and the documents
    /// folder side by side, one book in it, the browser in front. The
    /// sidecar lock lives outside, so the tree under `root` only changes
    /// when a swap changes it.
    struct Device {
        root: PathBuf,
        config: Config,
        options: SwapOptions,
        book: PathBuf,
    }

    impl Device {
        fn new(tag: &str) -> Device {
            let root = std::env::temp_dir()
                .join(format!("kindled-positions-dev-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let (base, docs) = (root.join("base"), root.join("docs"));
            fs::create_dir_all(&base).unwrap();
            fs::create_dir_all(&docs).unwrap();
            let config = Config::defaults("https://folio.example.test", &base, &docs);
            let book = docs.join(format!("{STEM}.azw3"));
            fs::write(&book, b"book").unwrap();
            let options = SwapOptions {
                lock_paths: vec![root.with_extension("lock")],
                foreground: Some(Arc::new(|| Some(lipc::APP_BROWSER.to_string()))),
                ..SwapOptions::real()
            };
            Device { root, config, options, book }
        }

        fn live(&self) -> PathBuf {
            sdr::sdr_dir_for(&self.book)
        }

        fn aside(&self, reader: &str) -> PathBuf {
            stash_dir(&self.config, BOOK, reader).unwrap()
        }

        fn slot(&self) -> Slot {
            read_slot(&self.config, BOOK).unwrap()
        }

        fn slot_text(&self) -> String {
            fs::read_to_string(slot_file(&self.config, BOOK).unwrap()).unwrap()
        }

        fn hold(&self, reader: &str, owner: Option<&str>) -> Result<Held, Refusal> {
            hold(&self.config, &self.options, &|| false, BOOK, &self.book, reader, owner)
        }

        /// What appmgrd says of the app in front, as the swap is told it.
        fn foreground(&self) -> Option<String> {
            self.options.foreground.as_ref().and_then(|stand_in| stand_in())
        }

        fn settled(&self) -> io::Result<Seen> {
            let wait = Duration::from_secs(1);
            settled(
                &self.config,
                &self.options.lock_paths,
                wait,
                &|| false,
                &|_| self.foreground(),
                BOOK,
                &self.book,
            )
        }

        /// Makes the state track the book, as the daemon's start needs it.
        fn track(&self) {
            let mut state = State::default();
            state.books.insert(
                BOOK.into(),
                state::BookState { path: self.book.clone(), sha256: "aa".into(), ..Default::default() },
            );
            state.save(&self.config.state_file).unwrap();
        }

        /// The daemon's start.
        fn recover(&self) {
            recover_all(&self.config, &self.options.lock_paths, &|| false, &|_| self.foreground());
        }

        /// The names in the book's directory under `positions`.
        fn kept(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(book_dir(&self.config, BOOK).unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.contains(KEPT_INFIX))
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.root.with_extension("lock"));
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn set_mtime(path: &Path, when: SystemTime) {
        fs::File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
    }

    /// A sidecar as the reader leaves it: the two KRDS files named after the
    /// stem, `whose` in their bytes, last written `age` seconds ago.
    fn sidecar(dir: &Path, stem: &str, whose: &str, age: u64) {
        fs::create_dir_all(dir).unwrap();
        for (ext, earlier) in [("azw3f", 0), ("azw3r", 5)] {
            let file = dir.join(format!("{stem}.{ext}"));
            fs::write(&file, format!("{whose}'s {ext}")).unwrap();
            set_mtime(&file, SystemTime::now() - Duration::from_secs(age + earlier));
        }
    }

    /// Whose sidecar `dir` is, going by the bytes [`sidecar`] wrote.
    fn whose(dir: &Path) -> Option<String> {
        let text = fs::read_to_string(dir.join(format!("{STEM}.azw3f"))).ok()?;
        text.strip_suffix("'s azw3f").map(str::to_string)
    }

    /// The files of a directory: name -> (bytes, mtime).
    fn files(dir: &Path) -> BTreeMap<String, (Vec<u8>, SystemTime)> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let mtime = entry.metadata().unwrap().modified().unwrap();
                (entry.file_name().into_string().unwrap(), (fs::read(entry.path()).unwrap(), mtime))
            })
            .collect()
    }

    /// Everything under `root`: relative path -> (bytes of a file, mtime).
    /// A directory that does not exist holds nothing.
    fn tree(root: &Path) -> BTreeMap<String, (Option<Vec<u8>>, SystemTime)> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, (Option<Vec<u8>>, SystemTime)>) {
            let Ok(entries) = fs::read_dir(dir) else { return };
            for entry in entries.flatten() {
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).unwrap();
                let bytes = meta.is_file().then(|| fs::read(&path).unwrap());
                let name = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                out.insert(name, (bytes, meta.modified().unwrap()));
                if meta.is_dir() {
                    walk(root, &path, out);
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    #[test]
    fn a_reader_opening_a_book_another_holds_gets_their_own_sidecar_back_and_the_holders_is_put_aside_whole() {
        let device = Device::new("swap");
        sidecar(&device.live(), STEM, "Serena", 3600);
        sidecar(&device.aside("1"), STEM, "Nicola", 86_400);
        write_slot(
            &device.config,
            &format!(r#"{{"version":1,"holder":"2","first":"1","stems":{{"1":"{STEM}"}}}}"#),
        );
        let (serenas, nicolas) = (files(&device.live()), files(&device.aside("1")));

        // Nicola opens the book Serena holds.
        assert_eq!(device.hold("1", Some("1")), Ok(Held::Swapped));
        // Byte for byte and mtime for mtime: Serena's under her directory,
        // Nicola's beside the book.
        assert_eq!(files(&device.aside("2")), serenas);
        assert_eq!(files(&device.live()), nicolas);
        assert!(!device.aside("1").exists());
        assert_eq!(
            device.slot_text(),
            format!(r#"{{"version":1,"holder":"1","first":"1","stems":{{"2":"{STEM}"}}}}"#)
        );
        assert_eq!(local(&device.config, BOOK).holder.as_deref(), Some("1"));

        // Opening it again as Nicola moves and writes nothing.
        let settled = tree(&device.root);
        assert_eq!(device.hold("1", Some("1")), Ok(Held::Already));
        assert_eq!(tree(&device.root), settled);

        // And Serena finds her page again.
        assert_eq!(device.hold("2", Some("1")), Ok(Held::Swapped));
        assert_eq!(files(&device.live()), serenas);
        assert_eq!(files(&device.aside("1")), nicolas);
        assert!(device.kept().is_empty());
    }

    #[test]
    fn a_reader_who_has_no_sidecar_yet_finds_the_book_at_its_beginning() {
        let device = Device::new("no-sidecar");
        sidecar(&device.live(), STEM, "Nicola", 3600);
        let nicolas = files(&device.live());

        // The book is Nicola's and nobody opened it under reader positions;
        // Serena opens it.
        assert_eq!(device.hold("2", Some("1")), Ok(Held::Swapped));
        assert!(!device.live().exists(), "the reader starts a new sidecar itself");
        assert_eq!(files(&device.aside("1")), nicolas);
        assert_eq!(
            device.slot_text(),
            format!(r#"{{"version":1,"holder":"2","first":"1","stems":{{"1":"{STEM}"}}}}"#)
        );

        // Serena read nothing (no sidecar was written); Nicola comes back.
        assert_eq!(device.hold("1", Some("1")), Ok(Held::Swapped));
        assert_eq!(files(&device.live()), nicolas);
        assert!(!device.aside("1").exists() && !device.aside("2").exists());
        assert_eq!(device.slot_text(), r#"{"version":1,"holder":"1","first":"1"}"#);
    }

    #[test]
    fn the_empty_folder_the_indexer_makes_is_nobodys_sidecar() {
        // A book that was just delivered: Nicola's, opened by nobody.
        let device = Device::new("indexer");
        fs::create_dir(device.live()).unwrap();
        let own = |reader: &str| {
            own_sidecar(&device.config, BOOK, &device.book, reader, Some("1")).unwrap()
        };
        assert_eq!(own("1"), None);
        // Serena opens it first: nothing is put aside for him.
        assert_eq!(device.hold("2", Some("1")), Ok(Held::Swapped));
        assert_eq!(device.slot_text(), r#"{"version":1,"holder":"2","first":"1"}"#);
        assert!(!device.aside("1").exists());
        assert_eq!((own("1"), own("2")), (None, None));
        assert!(stashed(&device.config, BOOK).is_empty());

        // She reads. Under his name is an empty folder all the same: it is not
        // his sidecar either, and it does not keep hers from going aside.
        sidecar(&device.live(), STEM, "Serena", 3600);
        fs::create_dir(device.aside("1")).unwrap();
        assert_eq!(own("1"), None);
        assert!(stashed(&device.config, BOOK).is_empty());
        assert_eq!(books_with_several(&device.config), 0);
        assert_eq!(device.hold("1", Some("1")), Ok(Held::Swapped));
        assert_eq!(whose(&device.aside("2")).as_deref(), Some("Serena"));
        assert!(!device.live().exists() && !device.aside("1").exists());

        // The indexer looks again: her sidecar takes the place of its folder.
        fs::create_dir(device.live()).unwrap();
        fs::create_dir(device.aside("1")).unwrap();
        assert_eq!(device.hold("2", Some("1")), Ok(Held::Swapped));
        assert_eq!(whose(&device.live()).as_deref(), Some("Serena"));
        assert!(!device.aside("1").exists() && !device.aside("2").exists());
        assert!(device.kept().is_empty(), "nothing was in the way");
    }

    #[test]
    fn a_swap_cut_short_is_settled_the_same_when_the_indexer_made_its_folder_meanwhile() {
        for (had_live, had_back, step) in [
            (true, true, 1),
            (true, false, 1),
            (false, true, 0),
            (false, false, 0),
        ] {
            let case = format!("live {had_live}, back {had_back}, step {step}");
            let [plain, indexed] = [false, true].map(|folder| {
                let device = Device::new(if folder { "cut-indexer" } else { "cut-plain" });
                cut_short(&device, had_live, had_back, step);
                assert!(!device.live().exists(), "{case}");
                if folder {
                    fs::create_dir(device.live()).unwrap();
                }
                let holder = device.settled().unwrap().holder;
                let whose = [device.live(), device.aside("1"), device.aside("2")].map(|dir| whose(&dir));
                assert!(device.kept().is_empty(), "{case}");
                (holder, whose, device.slot_text())
            });
            assert_eq!(plain, indexed, "{case}");
        }
    }

    #[test]
    fn a_sidecar_made_outside_the_documents_comes_back_whole_and_moves_freely_from_then_on() {
        let device = Device::new("outside");
        sidecar(&device.live(), STEM, "Nicola", 3600);
        let hers = device.aside("2");
        sidecar(&hers, STEM, "Serena", 7200);
        fs::create_dir(hers.join("deep")).unwrap();
        fs::write(hers.join("deep/more"), b"more").unwrap();
        sdr::birthplace::mark(&hers).unwrap();
        // What a cut left of an earlier one.
        fs::create_dir(hers.with_file_name("2.gone")).unwrap();
        let files_in = |dir: &Path| {
            let mut found = tree(dir);
            found.retain(|_, (bytes, _)| bytes.is_some());
            found
        };
        let (nicolas, serenas) = (files_in(&device.live()), files_in(&hers));
        write_slot(&device.config, &format!(r#"{{"version":1,"holder":"1","first":"1","stems":{{"2":"{STEM}"}}}}"#));

        for (reader, live, aside) in
            [("2", &serenas, &nicolas), ("1", &nicolas, &serenas), ("2", &serenas, &nicolas)]
        {
            assert_eq!(device.hold(reader, Some("1")), Ok(Held::Swapped));
            let other = if reader == "1" { "2" } else { "1" };
            assert_eq!(&files_in(&device.live()), live, "bytes and dates");
            assert_eq!(&files_in(&device.aside(other)), aside);
            assert!(!sdr::birthplace::marked(&device.live()));
        }
        let names = |dir: &Path| {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(&device.config.document_dir), [format!("{STEM}.azw3"), format!("{STEM}.sdr")]);
        assert_eq!(names(&book_dir(&device.config, BOOK).unwrap()), ["1", "slot.json"]);
    }

    #[test]
    fn a_sidecar_that_can_be_neither_renamed_nor_copied_leaves_the_book_with_its_holder() {
        let device = Device::new("outside-link");
        sidecar(&device.live(), STEM, "Nicola", 3600);
        let hers = device.aside("2");
        sidecar(&hers, STEM, "Serena", 7200);
        std::os::unix::fs::symlink(&device.book, hers.join("odd")).unwrap();
        sdr::birthplace::mark(&hers).unwrap();
        write_slot(&device.config, r#"{"version":1,"holder":"1","first":"1"}"#);
        let documents = tree(&device.config.document_dir);
        assert_eq!(device.hold("2", Some("1")), Err(Refusal::Failed));
        assert_eq!(tree(&device.config.document_dir), documents);
        assert_eq!((whose(&hers).as_deref(), device.slot().swap), (Some("Serena"), None));
        assert_eq!(device.slot().holder.as_deref(), Some("1"));
    }

    #[test]
    fn a_cut_between_the_copy_and_the_removal_of_its_original_shows_the_reader_their_own_pages() {
        for had_live in [true, false] {
            for read_on in [false, true] {
                let case = format!("live={had_live} read_on={read_on}");
                let device = Device::new(&format!("copy-{}{}", u8::from(had_live), u8::from(read_on)));
                cut_short(&device, had_live, true, 1);
                sidecar(&device.live(), STEM, "Serena", 7200);
                if read_on {
                    // Something wrote to the copy since: it is kept, as ever.
                    let new = device.live().join("new");
                    fs::write(&new, b"new").unwrap();
                    set_mtime(&new, SystemTime::now() - Duration::from_secs(60));
                }
                device.settled().expect(&case);
                assert_eq!(device.slot().swap, None, "{case}");
                // Without his the swap starts over: hers is where it was.
                let holder = if had_live || !read_on { "2" } else { "1" };
                assert_eq!(device.slot().holder.as_deref(), Some(holder), "{case}");
                let hers = if holder == "2" { device.live() } else { device.aside("2") };
                assert_eq!(whose(&hers).as_deref(), Some("Serena"), "{case}");
                assert_eq!(holder == "2", !device.aside("2").exists(), "{case}");
                assert_eq!(whose(&device.aside("1")).as_deref(), had_live.then_some("Nicola"), "{case}");
                assert_eq!(device.kept().len(), usize::from(read_on), "{case}");
            }
        }
    }

    #[test]
    fn a_sidecar_follows_a_new_file_name_into_the_indexers_folder() {
        let device = Device::new("follow-indexer");
        sidecar(&device.live(), STEM, "Nicola", 3600);
        let new = device.book.with_file_name("New.azw3");
        fs::create_dir(sdr::sdr_dir_for(&new)).unwrap();
        assert!(follow_rename(&device.config, &device.book, &new).unwrap());
        assert!(sdr::sdr_dir_for(&new).join("New.azw3f").exists());
        assert!(!device.live().exists());
    }

    #[test]
    fn the_first_open_by_the_owner_writes_the_slot_and_nothing_else() {
        let device = Device::new("owner-first");
        sidecar(&device.live(), STEM, "Nicola", 3600);
        let documents = tree(&device.config.document_dir);

        assert_eq!(device.hold("1", Some("1")), Ok(Held::Named));
        assert_eq!(tree(&device.config.document_dir), documents);
        assert_eq!(device.slot_text(), r#"{"version":1,"holder":"1","first":"1"}"#);
        let under_positions: Vec<String> = tree(&root(&device.config)).into_keys().collect();
        assert_eq!(under_positions, [BOOK.to_string(), format!("{BOOK}/slot.json")]);

        // The second open is the common one: nothing at all is written.
        let after = tree(&device.root);
        assert_eq!(device.hold("1", Some("1")), Ok(Held::Already));
        assert_eq!(tree(&device.root), after);
    }

    #[test]
    fn the_first_reader_of_a_shared_book_takes_the_sidecar_that_is_there() {
        let device = Device::new("shared");
        sidecar(&device.live(), STEM, "whoever read it", 3600);
        let there = files(&device.live());

        // Nobody owns it: Serena opens it first and what is there is hers.
        assert_eq!(device.hold("2", None), Ok(Held::Named));
        assert_eq!(files(&device.live()), there);
        assert_eq!(device.slot_text(), r#"{"version":1,"holder":"2","first":"2"}"#);

        // Nicola opens it next: hers is put aside, he starts at the beginning.
        assert_eq!(device.hold("1", None), Ok(Held::Swapped));
        assert_eq!(files(&device.aside("2")), there);
        assert!(!device.live().exists());
        assert_eq!(device.slot().first.as_deref(), Some("2"));
    }

    #[test]
    fn a_swap_that_cannot_be_done_is_refused_and_moves_nothing() {
        // Each case: what stands in the way, and what the page is told.
        type Obstacle = fn(&mut Device) -> Box<dyn Fn() -> bool>;
        let cases: [(&str, Obstacle, Refusal); 7] = [
            (
                "reader-in-front",
                |device| {
                    device.options.foreground =
                        Some(Arc::new(|| Some(lipc::APP_READER.to_string())));
                    Box::new(|| false)
                },
                Refusal::Saving,
            ),
            (
                "written-a-second-ago",
                |device| {
                    sidecar(&device.live(), STEM, "Nicola", 1);
                    device.options.rest_wait = Duration::ZERO;
                    Box::new(|| false)
                },
                Refusal::Saving,
            ),
            (
                "lock-held",
                |device| {
                    device.options.lock_wait = Duration::from_millis(100);
                    let held = lock::acquire_sdr(&device.options.lock_paths, Duration::ZERO);
                    assert!(matches!(held, SdrLock::Held(_)));
                    // The lock is kept by the closure for as long as the case runs.
                    Box::new(move || {
                        let _ = &held;
                        false
                    })
                },
                Refusal::Saving,
            ),
            (
                "pause-appearing",
                |device| {
                    let pause = crate::guard::pause_file(&device.config);
                    // The gate was open when the request came in; the file is
                    // there by the time the sidecar would be moved.
                    Box::new(move || {
                        fs::write(&pause, b"").unwrap();
                        true
                    })
                },
                Refusal::Paused,
            ),
            (
                "appmgrd-silent",
                |device| {
                    device.options.foreground = Some(Arc::new(|| None));
                    Box::new(|| false)
                },
                Refusal::Failed,
            ),
            (
                "slot-of-another-version",
                |device| {
                    write_slot(&device.config, r#"{"version":2,"holder":"1","later":true}"#);
                    Box::new(|| false)
                },
                Refusal::Failed,
            ),
            (
                "lock-unavailable",
                |device| {
                    device.options.lock_paths = vec![device.root.join("no-such-dir").join("x.lock")];
                    Box::new(|| false)
                },
                Refusal::Failed,
            ),
        ];
        for (tag, obstacle, refusal) in cases {
            let mut device = Device::new(&format!("refuse-{tag}"));
            sidecar(&device.live(), STEM, "Nicola", 3600);
            let halted = obstacle(&mut device);
            let documents = tree(&device.config.document_dir);
            let positions = tree(&root(&device.config));

            // Serena opens Nicola's book.
            let outcome =
                hold(&device.config, &device.options, &*halted, BOOK, &device.book, "2", Some("1"));
            assert_eq!(outcome, Err(refusal), "{tag}");
            assert_eq!(tree(&device.config.document_dir), documents, "{tag}");
            assert_eq!(tree(&root(&device.config)), positions, "{tag}");
            assert_eq!(whose(&device.live()).as_deref(), Some("Nicola"), "{tag}");
        }
    }

    #[test]
    fn without_the_base_directory_nothing_is_moved_and_nothing_is_built_in_its_place() {
        let device = Device::new("no-base");
        sidecar(&device.live(), STEM, "Nicola", 3600);
        let documents = tree(&device.config.document_dir);
        // The userstore went away under the daemon.
        fs::rename(&device.config.base_dir, device.root.join("elsewhere")).unwrap();

        assert_eq!(device.hold("2", Some("1")), Err(Refusal::Failed));
        assert_eq!(device.hold("1", Some("1")), Err(Refusal::Failed), "not even the slot");
        assert!(!device.config.base_dir.exists());
        assert_eq!(tree(&device.config.document_dir), documents);
    }

    #[test]
    fn a_sidecar_the_reader_just_wrote_is_waited_for_and_one_from_the_future_is_at_rest() {
        // Written a second ago: at rest a second later, within the wait.
        let device = Device::new("rest-wait");
        sidecar(&device.live(), STEM, "Nicola", 1);
        let started = Instant::now();
        assert_eq!(device.hold("2", Some("1")), Ok(Held::Swapped));
        assert!(started.elapsed() < REST_WAIT, "{:?}", started.elapsed());
        assert_eq!(whose(&device.aside("1")).as_deref(), Some("Nicola"));

        // Stamped by a clock that was ahead: no reader is writing that, and
        // waiting for the wall clock to catch up would refuse the book for days.
        let mut device = Device::new("rest-future");
        device.options.rest_wait = Duration::ZERO;
        sidecar(&device.live(), STEM, "Nicola", 0);
        for entry in fs::read_dir(device.live()).unwrap() {
            set_mtime(&entry.unwrap().path(), SystemTime::now() + Duration::from_secs(86_400));
        }
        assert_eq!(device.hold("2", Some("1")), Ok(Held::Swapped));
    }

    /// Lays the book out as a swap from reader 1 (Nicola) to reader 2
    /// (Serena) leaves it when it is cut short after `step` of its steps
    /// (0: the record is written; 1: the live sidecar is put aside; 2: the
    /// other one came back), for a holder with or without a live sidecar
    /// and a reader with or without one put aside.
    fn cut_short(device: &Device, had_live: bool, had_back: bool, step: u8) {
        let mut before = Slot {
            version: SLOT_VERSION,
            holder: Some("1".into()),
            first: Some("1".into()),
            ..Slot::default()
        };
        if had_live {
            sidecar(&device.live(), STEM, "Nicola", 3600);
        }
        if had_back {
            sidecar(&device.aside("2"), STEM, "Serena", 7200);
            before.stems.insert("2".into(), STEM.into());
        }
        let record = recorded(before, STEM, "1", "2", had_live, had_back);
        super::write_slot(&device.config, BOOK, &record, Stamp::Opened).unwrap();
        if step >= 1 && had_live {
            fs::rename(device.live(), device.aside("1")).unwrap();
        }
        if step >= 2 && had_back {
            fs::rename(device.aside("2"), device.live()).unwrap();
        }
    }

    #[test]
    fn a_swap_cut_short_at_any_step_is_finished_or_undone_and_every_sidecar_stays_its_readers() {
        for had_live in [true, false] {
            for had_back in [true, false] {
                for step in 0..=2u8 {
                    let case = format!("live={had_live} back={had_back} step={step}");
                    let device = Device::new(&format!(
                        "crash-{}{}{step}",
                        u8::from(had_live),
                        u8::from(had_back)
                    ));
                    cut_short(&device, had_live, had_back, step);

                    let seen = device.settled().expect(&case);
                    let slot = device.slot();
                    assert_eq!(slot.swap, None, "{case}");
                    // Undone while nothing had moved; finished once the
                    // holder's sidecar was aside or the other one was back.
                    let moved = (had_live && step >= 1) || (had_back && step == 2);
                    let holder = if moved { "2" } else { "1" };
                    assert_eq!(slot.holder.as_deref(), Some(holder), "{case}");
                    assert_eq!(seen.holder.as_deref(), Some(holder), "{case}");
                    // Each reader's sidecar is the live one when they hold
                    // the book and put aside when they do not: never lost,
                    // never in the other's place.
                    for (reader, name, had) in [("1", "Nicola", had_live), ("2", "Serena", had_back)] {
                        let place =
                            if reader == holder { device.live() } else { device.aside(reader) };
                        assert_eq!(whose(&place).as_deref(), had.then_some(name), "{case}: {reader}");
                        // `stems` names exactly the sidecars put aside.
                        assert_eq!(
                            slot.stems.contains_key(reader),
                            had && reader != holder,
                            "{case}: {reader}"
                        );
                    }
                    let other = if holder == "1" { "2" } else { "1" };
                    assert!(!device.aside(holder).exists(), "{case}");
                    assert_eq!(seen.aside.len(), usize::from(device.aside(other).exists()), "{case}");
                    assert!(device.kept().is_empty(), "{case}");

                    // Settled is settled: asking again changes nothing.
                    let after = tree(&device.root);
                    assert_eq!(device.settled().expect(&case), seen, "{case}");
                    assert_eq!(tree(&device.root), after, "{case}");
                }
            }
        }
    }

    #[test]
    fn a_state_no_crash_produces_keeps_every_directory_and_gives_the_stray_sidecar_to_nobody() {
        // (holder had a live sidecar, reader had one aside, steps done, what
        // happened behind the daemon's back, who holds the book afterwards).
        let cases = [
            (true, true, 1, "written", "2"),  // both aside, and a live one
            (true, false, 1, "written", "2"), // the holder's aside, and a live one
            (false, true, 0, "written", "1"), // nothing moved, and a live one nobody had
            (false, false, 0, "written", "1"),
            (true, true, 0, "aside-gone", "1"), // the live one is the holder's or the reader's
        ];
        for (n, (had_live, had_back, step, event, holder)) in cases.into_iter().enumerate() {
            let device = Device::new(&format!("stray-{n}"));
            cut_short(&device, had_live, had_back, step);
            let stray = match event {
                // The book was opened from the Kindle's own library: the
                // reader wrote a sidecar where there was none.
                "written" => {
                    sidecar(&device.live(), STEM, "Somebody", 60);
                    "Somebody"
                }
                // A directory put aside was deleted by hand.
                _ => {
                    fs::remove_dir_all(device.aside("2")).unwrap();
                    "Nicola"
                }
            };

            let seen = device.settled().unwrap();
            assert_eq!(seen.holder.as_deref(), Some(holder), "case {n}");
            assert_eq!(device.slot().swap, None, "case {n}");
            // The sidecar whose reader cannot be told is nobody's now, and
            // whole.
            let kept = device.kept();
            assert_eq!(kept.len(), 1, "case {n}: {kept:?}");
            assert!(kept[0].starts_with("live.kept-"), "case {n}: {kept:?}");
            let kept_dir = book_dir(&device.config, BOOK).unwrap().join(&kept[0]);
            assert_eq!(whose(&kept_dir).as_deref(), Some(stray), "case {n}");
            assert!(seen.aside.iter().all(|(reader, _)| api::valid_reader_id(reader)));
            // What was labelled stays its reader's.
            if had_live && step >= 1 {
                assert_eq!(whose(&device.aside("1")).as_deref(), Some("Nicola"), "case {n}");
            }
            if had_back && event == "written" {
                let place = if holder == "2" { device.live() } else { device.aside("2") };
                assert_eq!(whose(&place).as_deref(), Some("Serena"), "case {n}");
            } else {
                assert!(!device.live().exists(), "case {n}");
            }
        }
    }

    #[test]
    fn an_unfinished_swap_waits_while_the_book_may_be_open_in_the_reader() {
        // (what is known of the device, how long ago the live sidecar was written)
        let cases: [(&str, Option<&str>, u64); 3] = [
            ("reader-in-front", Some(lipc::APP_READER), 3600),
            ("just-written", Some(lipc::APP_BROWSER), 0),
            ("appmgrd-silent", None, 3600),
        ];
        for (tag, front, age) in cases {
            let mut device = Device::new(&format!("wait-{tag}"));
            // Serena was opening Nicola's book when the daemon died: his
            // sidecar is aside, hers is not back. Then the book was opened
            // from the Kindle's own library, and the reader wrote a sidecar.
            cut_short(&device, true, true, 1);
            sidecar(&device.live(), STEM, "whoever reads now", age);
            device.track();
            device.options.foreground =
                Some(Arc::new(move || front.map(str::to_string)));
            let before = tree(&device.root);

            // Neither a pass step nor the daemon's start moves anything.
            assert!(device.settled().is_err(), "{tag}");
            device.recover();
            assert_eq!(tree(&device.root), before, "{tag}");
            assert!(device.slot().swap.is_some(), "{tag}");

            // The book is closed and its sidecar at rest: now it is settled.
            device.options.foreground = Some(Arc::new(|| Some(lipc::APP_BROWSER.to_string())));
            sidecar(&device.live(), STEM, "whoever reads now", 60);
            assert_eq!(device.settled().expect(tag).holder.as_deref(), Some("2"), "{tag}");
            assert_eq!(whose(&device.live()).as_deref(), Some("Serena"), "{tag}");
        }
    }

    #[test]
    fn a_book_whose_file_a_pass_is_replacing_is_refused_for_every_reader_and_nothing_moves() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut device = Device::new("replacing");
        sidecar(&device.live(), STEM, "Nicola", 3600);
        write_slot(&device.config, r#"{"version":1,"holder":"1","first":"1"}"#);
        let before = tree(&device.root);

        // The pass set its mark before the tap: neither Serena nor Nicola,
        // who holds the book, gets it opened.
        device.options.replacing = Some(Arc::new(|| true));
        assert_eq!(device.hold("2", Some("1")), Err(Refusal::Saving));
        assert_eq!(device.hold("1", Some("1")), Err(Refusal::Saving));
        assert_eq!(tree(&device.root), before);

        // The pass set it while the swap was waiting for the book to be at
        // rest and for the lock: the look under the lock still refuses.
        let looks = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&looks);
        device.options.replacing =
            Some(Arc::new(move || counted.fetch_add(1, Ordering::SeqCst) >= 1));
        assert_eq!(device.hold("2", Some("1")), Err(Refusal::Saving));
        assert_eq!(looks.load(Ordering::SeqCst), 2);
        assert_eq!(tree(&device.root), before);

        // The replacement is done: the same tap swaps.
        device.options.replacing = Some(Arc::new(|| false));
        assert_eq!(device.hold("2", Some("1")), Ok(Held::Swapped));
    }

    #[test]
    fn recovery_never_moves_a_link_into_the_live_place() {
        let device = Device::new("link-back");
        cut_short(&device, true, true, 1);
        // Where Serena's sidecar was put aside there is a link now.
        let elsewhere = device.root.join("elsewhere");
        fs::rename(device.aside("2"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, device.aside("2")).unwrap();
        let before = tree(&device.root);

        assert!(device.settled().is_err());
        assert_eq!(tree(&device.root), before);
        assert!(fs::symlink_metadata(device.live()).is_err(), "nothing is live");
        assert!(device.slot().swap.is_some(), "the swap stays unfinished");
        assert_eq!(whose(&device.aside("1")).as_deref(), Some("Nicola"));
    }

    #[test]
    fn only_a_real_directory_is_a_sidecar_and_a_path_that_cannot_be_examined_is_not_an_absent_one() {
        let device = Device::new("dir-there");
        sidecar(&device.live(), STEM, "Nicola", 3600);
        assert!(dir_there(&device.live()).unwrap());
        assert!(!dir_there(&device.aside("2")).unwrap(), "nothing there");
        // A file, and a link to a real sidecar: neither is one.
        let link = device.root.join("link.sdr");
        std::os::unix::fs::symlink(device.live(), &link).unwrap();
        assert!(dir_there(&device.book).is_err());
        assert!(dir_there(&link).is_err());
        // Beneath something that is not a directory nothing can be looked
        // at: that is an error, never "the reader has none".
        assert!(dir_there(&device.book.join("2")).is_err());
    }

    #[test]
    fn the_slot_file_tells_an_open_from_a_write_that_opened_nothing() {
        let now = u64::try_from(unix_now()).unwrap();
        // Folio Home opens Nicola's book for him, then for Serena: both
        // times the slot carries the moment.
        let device = Device::new("stamp");
        sidecar(&device.live(), STEM, "Nicola", 3600);
        assert_eq!(opened_at(&device.config, BOOK), None, "no slot, never opened");
        assert_eq!(device.hold("1", Some("1")), Ok(Held::Named));
        assert!(opened_at(&device.config, BOOK).unwrap() >= now);
        set_mtime(&slot_file(&device.config, BOOK).unwrap(), SystemTime::UNIX_EPOCH);
        assert_eq!(device.hold("2", Some("1")), Ok(Held::Swapped));
        assert!(opened_at(&device.config, BOOK).unwrap() >= now);

        // A pass naming the owner, and a recovery, open nothing.
        let device = Device::new("stamp-named");
        let named =
            name_owner(&device.config, &device.options.lock_paths, Duration::ZERO, &|| false, BOOK, "1");
        assert!(named.unwrap());
        assert_eq!(opened_at(&device.config, BOOK), Some(0));
        let device = Device::new("stamp-settled");
        cut_short(&device, true, true, 1);
        assert!(opened_at(&device.config, BOOK).unwrap() >= now, "the swap that was cut short");
        device.settled().unwrap();
        assert_eq!(opened_at(&device.config, BOOK), Some(0));
    }

    #[test]
    fn a_directory_in_the_holders_place_is_kept_aside_and_not_overwritten_by_a_swap() {
        let device = Device::new("holder-dir");
        sidecar(&device.live(), STEM, "Serena", 3600);
        // Left behind by hand under the holder's own name.
        sidecar(&device.aside("2"), STEM, "an old copy", 86_400);
        write_slot(&device.config, r#"{"version":1,"holder":"2","first":"1"}"#);
        assert_eq!(device.settled().unwrap().aside, [], "it is not a sidecar put aside");

        assert_eq!(device.hold("1", Some("1")), Ok(Held::Swapped));
        assert_eq!(whose(&device.aside("2")).as_deref(), Some("Serena"));
        let kept = device.kept();
        assert_eq!(kept.len(), 1);
        assert!(kept[0].starts_with("2.kept-"), "{kept:?}");
        let kept_dir = book_dir(&device.config, BOOK).unwrap().join(&kept[0]);
        assert_eq!(whose(&kept_dir).as_deref(), Some("an old copy"));
    }

    #[test]
    fn the_daemon_settles_unfinished_swaps_of_tracked_books_at_its_start_and_nothing_else() {
        let device = Device::new("start");
        cut_short(&device, true, true, 1);
        // Another book with an unfinished swap that the state does not track.
        let other = root(&device.config).join("untracked");
        fs::create_dir_all(&other).unwrap();
        let record = r#"{"version":1,"holder":"1","swap":{"from":"1","to":"2"}}"#;
        fs::write(other.join(SLOT_FILE), record).unwrap();
        let mut state = State::default();
        state.books.insert(
            BOOK.into(),
            state::BookState { path: device.book.clone(), sha256: "aa".into(), ..Default::default() },
        );
        state.save(&device.config.state_file).unwrap();

        // Paused: nothing is touched.
        let before = tree(&device.root);
        let browser = |_: Duration| Some(lipc::APP_BROWSER.to_string());
        recover_all(&device.config, &device.options.lock_paths, &|| true, &browser);
        assert_eq!(tree(&device.root), before);

        device.recover();
        assert_eq!(device.slot().swap, None);
        assert_eq!(device.slot().holder.as_deref(), Some("2"));
        assert_eq!(whose(&device.live()).as_deref(), Some("Serena"));
        assert_eq!(whose(&device.aside("1")).as_deref(), Some("Nicola"));
        assert_eq!(fs::read_to_string(other.join(SLOT_FILE)).unwrap(), record);

        // A Kindle that never had reader positions: nothing is read into
        // being, not even the directory or the lock file.
        let plain = Device::new("start-plain");
        let before = tree(&plain.root);
        plain.recover();
        assert_eq!(tree(&plain.root), before);
        assert!(!plain.options.lock_paths[0].exists());
    }

    #[test]
    fn a_sidecar_that_comes_back_after_the_book_was_renamed_has_its_files_renamed_with_it() {
        // Nicola's sidecar was put aside when the file was still "Wharf.azw3".
        let device = Device::new("stem");
        sidecar(&device.live(), STEM, "Serena", 3600);
        sidecar(&device.aside("1"), "Wharf", "Nicola", 86_400);
        fs::write(device.aside("1").join("notes.txt"), b"not named after the book").unwrap();
        write_slot(&device.config, r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Wharf"}}"#);
        let before = files(&device.aside("1"));

        assert_eq!(device.hold("1", Some("1")), Ok(Held::Swapped));
        let after = files(&device.live());
        let names: Vec<String> = after.keys().cloned().collect();
        assert_eq!(names, [format!("{STEM}.azw3f"), format!("{STEM}.azw3r"), "notes.txt".to_string()]);
        // The same bytes with the same mtimes, under the names the reader
        // looks for.
        for ext in ["azw3f", "azw3r"] {
            assert_eq!(after[&format!("{STEM}.{ext}")], before[&format!("Wharf.{ext}")]);
        }
        assert_eq!(after["notes.txt"], before["notes.txt"]);
        assert_eq!(
            device.slot_text(),
            format!(r#"{{"version":1,"holder":"1","first":"1","stems":{{"2":"{STEM}"}}}}"#)
        );

        // A swap cut short after both renames, before the files were
        // renamed: finishing it renames them, once.
        let device = Device::new("stem-crash");
        sidecar(&device.live(), "Wharf", "Nicola", 86_400);
        sidecar(&device.aside("2"), STEM, "Serena", 3600);
        write_slot(
            &device.config,
            &format!(
                r#"{{"version":1,"holder":"2","first":"1","stems":{{"1":"Wharf","2":"{STEM}"}},"swap":{{"from":"2","to":"1"}}}}"#
            ),
        );
        assert_eq!(device.settled().unwrap().holder.as_deref(), Some("1"));
        assert_eq!(whose(&device.live()).as_deref(), Some("Nicola"));
        let names: Vec<String> = files(&device.live()).into_keys().collect();
        assert_eq!(names, [format!("{STEM}.azw3f"), format!("{STEM}.azw3r")]);
    }

    #[test]
    fn renaming_to_a_stem_that_extends_the_old_one_is_done_once_however_often_it_runs() {
        let device = Device::new("stem-twice");
        let dir = device.root.join("sidecar");
        sidecar(&dir, "Wharf", "Nicola", 60);
        for _ in 0..2 {
            rename_stem(&dir, "Wharf", "Wharf.2nd");
            let names: Vec<String> = files(&dir).into_keys().collect();
            assert_eq!(names, ["Wharf.2nd.azw3f", "Wharf.2nd.azw3r"]);
        }
        // And back to the shorter one.
        rename_stem(&dir, "Wharf.2nd", "Wharf");
        let names: Vec<String> = files(&dir).into_keys().collect();
        assert_eq!(names, ["Wharf.azw3f", "Wharf.azw3r"]);
    }

    #[test]
    fn the_books_with_more_than_one_bookmark_are_counted() {
        let device = Device::new("count");
        assert_eq!(books_with_several(&device.config), 0, "no positions directory at all");
        // Held, nothing put aside: one bookmark.
        write_slot(&device.config, r#"{"version":1,"holder":"1","first":"1"}"#);
        assert_eq!(books_with_several(&device.config), 0);
        // Held by one, another put aside: two.
        sidecar(&device.aside("2"), STEM, "Serena", 60);
        assert_eq!(books_with_several(&device.config), 1);
        // A second book with two put aside and a kept directory.
        let second = root(&device.config).join("second");
        for name in ["1", "2", "live.kept-1766400000"] {
            sidecar(&second.join(name), STEM, "Serena", 60);
        }
        assert_eq!(books_with_several(&device.config), 2);
    }
}
